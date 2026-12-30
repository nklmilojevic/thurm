//! Wire protocol between `thurmd` (the session daemon that owns every PTY) and its clients:
//! the macOS app (through `thurm-ffi`) and the `thurm` control CLI.
//!
//! Transport is a Unix domain socket carrying length-prefixed postcard messages
//! (see [`codec`]). Clients send [`Envelope`]s, the daemon answers with
//! [`ServerMessage::Response`] carrying the same id and pushes unsolicited
//! [`ServerMessage::Event`]s.

pub mod bytes;
pub mod codec;
pub mod ext;
pub mod host_book;
pub mod layout;
pub mod share;
pub mod stream;
pub mod tailnet;
pub mod template;
pub mod todo;

use serde::{Deserialize, Serialize};

pub use host_book::{
    DISCOVER_MAX_PEERS, DiscoveredPeer, HOST_BOOK_ID_MAX_BYTES, HOST_BOOK_MAX_HOST_KEYS,
    HOST_BOOK_MAX_RECORDS, HOST_BOOK_MAX_TAILNET_URLS, HOST_BOOK_NAME_MAX_BYTES,
    HOST_BOOK_PATCH_SIGN_DOMAIN, HOST_BOOK_SIGN_DOMAIN, HostBookPatch, HostBookWriterInfo,
    PeerProbeStatus, SignedHostBook, SyncedHostRecord, TailnetDiscoverOptions, TrustedWriter,
    canonical_host_book_bytes, canonical_host_book_patch_bytes, normalize_record,
    validate_host_book_patch, validate_signed_host_book, validate_synced_host_record,
    validate_trusted_writer,
};
pub use layout::{
    FloatingBrowser, FloatingPane, Layout, LayoutNode, SplitDir, TabLayout, WallOrigin,
    WindowLayout,
};
pub use share::{
    DEFAULT_SHARE_TTL_SECS, MAX_ACTIVE_SHARES, MAX_CONTROL_REASON_BYTES, MAX_PEERS_PER_SHARE,
    MAX_PRESENCE_PER_PANE, MAX_SHARE_LABEL_BYTES, MAX_SHARE_TTL_SECS, MIN_SHARE_TTL_SECS,
    PeerPresence, SHARE_ID_LEN, SHARE_SECRET_LEN, ShareControlRequest, ShareInfo, ShareMode,
    ShareScope, ShareSessionState, ct_eq_32, validate_control_reason, validate_share_id,
    validate_share_label, validate_share_secret, validate_share_ttl,
};
pub use tailnet::{
    IngressPreamble, IrohPeerInfo, IrohRevokeOutcome, IrohStatus, Principal, PrincipalKind,
    TailscaleStatus,
};
pub use todo::{
    TODO_MAX_GROUPS, TODO_MAX_ITEMS, TODO_MAX_LISTS, TODO_MAX_NAME_BYTES, TODO_MAX_TEXT_BYTES,
    TODO_MAX_TITLE_BYTES, TodoGroup, TodoItem, TodoList, TodoListKey, TodoOp, TodoStatus,
    TodoSummary,
};

/// Bumped whenever the wire format changes incompatibly.
///
/// Compatibility within a version: new `Request`, `Response` and `Event` variants go at the end
/// of their enums (postcard encodes the variant index). A daemon answers a request it doesn't
/// know with an error and keeps the connection; a client skips a message it can't decode.
/// Fields cannot be added: postcard has no field tags, so a peer without the field fails on a
/// message with it (and the other way round), `#[serde(default)]` or not. Carry new data in a
/// new variant instead. Anything else (removing or reordering variants or fields) bumps this.
pub const PROTOCOL_VERSION: u32 = 18;

/// The oldest peer this build still talks to. Apps and hosts update on different schedules (the
/// iOS app through App Review), so a bump that keeps the rules above working for older peers
/// leaves this alone; features newer than it are gated on [`CAPABILITIES`].
pub const MIN_COMPATIBLE_PROTOCOL: u32 = 18;

/// Whether a peer speaking `version` can talk to this build. The newer side decides: a daemon
/// accepts any client from [`MIN_COMPATIBLE_PROTOCOL`] up (even newer than itself), and a client
/// checks the daemon's version in the `Hello` answer.
pub fn protocol_compatible(version: u32) -> bool {
    version >= MIN_COMPATIBLE_PROTOCOL
}

/// Whether a daemon that answered `Hello` with `version` and `capabilities` can be talked to.
/// Protocol 18 builds from before [`CAP_ACTIVE_SIZE`] send a [`PaneInfo`] without its `program`
/// field, which this build cannot decode.
pub fn hello_compatible(version: u32, capabilities: &[String]) -> bool {
    protocol_compatible(version) && capabilities.iter().any(|c| c == CAP_ACTIVE_SIZE)
}

/// A desktop can reject a layout before making changes when it has no window.
/// The daemon can then try another desktop client.
pub const LAYOUT_NO_WINDOW: &str = "no Thurm window is open";

/// Daemons speaking this protocol or later replace themselves in place on SIGUSR2 (see
/// `thurm_client::upgrade_daemon`), keeping every pane's process running.
pub const HOT_UPGRADE_PROTOCOL: u32 = 13;

/// Identifies the exact build: release builds set `THURM_BUILD` (e.g. `0.2.0+412.3fa1c2e`), so a
/// daemon left running from an older build is told apart from the app's own.
pub const BUILD: &str = match option_env!("THURM_BUILD") {
    Some(b) => b,
    None => env!("CARGO_PKG_VERSION"),
};

/// What this build supports beyond [`PROTOCOL_VERSION`], exchanged in `Hello` so a later
/// version can accept older peers by capability instead of by exact version.
pub const CAPABILITIES: &[&str] = &[
    "hello-capabilities",
    "temp-file",
    "remote-layout",
    CAP_ACTIVE_SIZE,
    "push",
    "pane-read",
    CAP_TAILSCALE,
    CAP_UI_LAYOUT,
    CAP_AGENT_WALL,
    CAP_FLOATING,
    CAP_FLOATING_NEW,
    CAP_FLOATING_PLACE,
    CAP_FLOATING_MINIMIZE,
    CAP_PANE_OWNER,
    CAP_PATH_SEARCH,
    CAP_EXT,
    CAP_STREAMS,
    CAP_PORTS,
    CAP_DIAL_AT,
    CAP_TRANSFER,
    CAP_CLIP_QUERY,
    CAP_COPY,
    CAP_DAEMON_ID,
    CAP_PROGRAM_RESUME,
    CAP_GIT_DIFF,
    CAP_AGENT_STREAM,
    CAP_DELTA_ATTACH,
    CAP_CLIP_SPOOL,
    CAP_PUSH_RULES,
    CAP_PUSH_START,
    CAP_UI_WINDOW,
    CAP_LAYOUT_SYNC,
    CAP_GIT_DIFF_SCOPES,
    CAP_PERMISSION_ACTIONS,
    CAP_AGENT_INTERRUPT,
    CAP_TODO,
    CAP_IDEMPOTENCY,
    CAP_UNDO_CLOSE,
    CAP_PROGRAM_RESUME_V2,
    CAP_AGENT_MEDIA,
    CAP_AGENT_POLICY,
    CAP_TAILNET_DISCOVER,
    CAP_HOST_BOOK_SYNC,
    CAP_NVIM_LAYOUT,
    CAP_NVIM_OPEN,
    CAP_REPLAY,
    CAP_SHARE,
    CAP_PRESENCE,
    CAP_AGENT_LAUNCHER,
    CAP_TRANSFER_CWD,
    CAP_HOOK_DECISION,
    CAP_IOS_BUILDS,
];

/// The daemon accepts `SearchPaths` and returns `PathMatches` only for that request.
pub const CAP_PATH_SEARCH: &str = "path-search";

/// The daemon answers [`Request::Ext`], the extension API (see [`ext`]): actions, plugins,
/// scripts. A client that says it decodes [`Event::Ext`].
pub const CAP_EXT: &str = "ext";

/// The daemon carries byte streams on a second connection ([`stream`]): it answers
/// [`Request::DialBegin`] and takes [`Request::StreamOpen`].
pub const CAP_STREAMS: &str = "streams";

/// The daemon answers [`Request::Ports`]: the TCP ports the programs in its panes listen on.
pub const CAP_PORTS: &str = "ports";

/// The daemon answers [`Request::DialAt`]: a stream to one loopback address of its choosing.
pub const CAP_DIAL_AT: &str = "dial-at";

/// Sent only by a client that wants [`Event::PortsChanged`] (the Mac app's connections to remote
/// hosts, `thurm remote forward`): while one is connected, the daemon watches its panes' ports.
/// Not in [`CAPABILITIES`], so other clients don't start that watch.
pub const CAP_PORT_EVENTS: &str = "port-events";
/// Sent alongside [`CAP_PORT_EVENTS`] by a client that decodes [`Event::PortsChangedV2`] carrying
/// [`PortEntryV2`] (optional wildcard `v6_only` reachability). Not in [`CAPABILITIES`], so other
/// clients don't start port watching; older daemons ignore it and keep sending
/// [`Event::PortsChanged`].
pub const CAP_PORT_EVENTS_V2: &str = "port-events-v2";
/// The daemon takes files on streams and sends its files back: it answers
/// [`Request::UploadBegin`] and [`Request::DownloadBegin`]. Implies [`CAP_STREAMS`].
pub const CAP_TRANSFER: &str = "transfer";

/// The daemon accepts CWD-targeted and recursive folder uploads via [`Request::UploadBeginCwd`].
/// Implies [`CAP_TRANSFER`].
pub const CAP_TRANSFER_CWD: &str = "transfer-cwd";

/// The daemon copies files to and from paths its caller names: it answers [`Request::CopyTo`]
/// and [`Request::CopyFrom`] (`thurm cp`). Implies [`CAP_STREAMS`].
pub const CAP_COPY: &str = "copy";

/// The daemon answers [`Request::DaemonId`]: an identifier it keeps across restarts, so a client
/// can tell that two addresses reach the same daemon.
pub const CAP_DAEMON_ID: &str = "daemon-id";

/// The daemon supports the Program Resume Protocol (OSC 7577) and answers
/// [`Request::ResumeRecords`].
pub const CAP_PROGRAM_RESUME: &str = "program-resume";

/// The daemon answers [`Request::GitDiff`] with [`Response::GitDiff`].
pub const CAP_GIT_DIFF: &str = "git-diff";

/// The daemon answers [`Request::GitDiffScoped`] with [`Response::GitDiff`] and
/// [`Request::GitCommits`] with [`Response::GitCommits`].
pub const CAP_GIT_DIFF_SCOPES: &str = "git-diff-scopes";

/// The daemon answers [`Request::AnswerPermissionWith`] for extended permission prompt actions
/// (allow once, allow for session, deny, deny with reason).
pub const CAP_PERMISSION_ACTIONS: &str = "permission-actions";

/// The daemon answers [`Request::InterruptAgent`] to interrupt a currently working agent with
/// its native interrupt key sequence.
pub const CAP_AGENT_INTERRUPT: &str = "agent-interrupt";

/// Native interactive todo checklists: [`Request::TodoListAll`], [`Request::TodoGet`],
/// [`Request::TodoSet`], [`Request::TodoMutate`], [`Request::TodoClear`],
/// [`Event::TodoChanged`], and [`UiCommand::TodoInspector`].
pub const CAP_TODO: &str = "todo";

/// The daemon answers [`Request::CreatePaneIdempotent`] with caller-scoped idempotency
/// deduplication and emits [`Event::EventDropped`] on bounded outbound queue overflow.
pub const CAP_IDEMPOTENCY: &str = "idempotency";

/// The daemon answers [`Request::ClosePaneUndoable`], [`Request::ClosePanesUndoable`], and
/// [`Request::UndoClose`] with bounded, caller-scoped TTL quarantine for recently closed panes.
pub const CAP_UNDO_CLOSE: &str = "undo_close";

/// The daemon supports Program Resume v2 flag rewriting, env allowlists, and foreground detection,
/// and answers [`Request::ResumeRecordsV2`] with [`Response::ResumeRecordsV2`].
pub const CAP_PROGRAM_RESUME_V2: &str = "program-resume-v2";

/// Maximum quarantine TTL (in seconds) accepted by [`Request::ClosePaneUndoable`] and
/// [`Request::ClosePanesUndoable`].
pub const MAX_UNDOABLE_FOR_SECS: u32 = 600;

/// Maximum number of panes accepted in a single [`Request::ClosePanesUndoable`] batch.
pub const MAX_UNDO_GROUP_PANES: usize = 32;

/// Maximum byte length of a caller-supplied [`Request::CreatePaneIdempotent::idempotency_key`].
pub const IDEMPOTENCY_KEY_MAX_BYTES: usize = 128;

/// Validates a caller-supplied idempotency key.
///
/// Rejects empty or whitespace-only keys, keys exceeding [`IDEMPOTENCY_KEY_MAX_BYTES`] bytes,
/// and keys containing control characters or Unicode line/paragraph separators.
pub fn validate_idempotency_key(key: &str) -> Result<(), &'static str> {
    if key.trim().is_empty() {
        return Err("idempotency_key must not be empty or whitespace-only");
    }
    if key.len() > IDEMPOTENCY_KEY_MAX_BYTES {
        return Err("idempotency_key must not exceed 128 bytes");
    }
    if key
        .chars()
        .any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))
    {
        return Err("idempotency_key must not contain control characters");
    }
    Ok(())
}

/// The daemon answers [`Request::SubscribeAgent`], [`Request::UnsubscribeAgent`] and
/// [`Request::AgentStreamPage`], and pushes [`Event::AgentStream`] deltas for subscribed panes.
pub const CAP_AGENT_STREAM: &str = "agent-stream";

/// The daemon answers [`Request::SubscribeAgentV2`], [`Request::AgentStreamPageV2`], and
/// [`Request::ReadAgentMedia`], and pushes [`Event::AgentStreamV2`] deltas carrying safe raster
/// [`AgentMediaRef`] attachments for subscribed panes.
pub const CAP_AGENT_MEDIA: &str = "agent-media";

/// The daemon answers [`Request::ListAgentLaunchOptions`] and [`Request::LaunchAgentPane`] for
/// safe, server-resolved in-chat agent launching.
pub const CAP_AGENT_LAUNCHER: &str = "agent-launcher";

/// Maximum ASCII byte length accepted for [`Request::LaunchAgentPane::model`].
pub const AGENT_LAUNCH_MODEL_MAX_BYTES: usize = 128;

/// Maximum UTF-8 byte length accepted for [`Request::LaunchAgentPane::initial_prompt`] after
/// newline normalization.
pub const AGENT_LAUNCH_INITIAL_PROMPT_MAX_BYTES: usize = 64 * 1024;

/// Validates a caller-supplied agent model identifier for [`Request::LaunchAgentPane`].
///
/// Requires a non-empty ASCII string of at most [`AGENT_LAUNCH_MODEL_MAX_BYTES`] bytes using only
/// `[A-Za-z0-9._:/@-]` and never starting with `'-'`.
pub fn validate_agent_launch_model(model: &str) -> Result<&str, &'static str> {
    if model.is_empty() {
        return Err("model must not be empty");
    }
    if model.len() > AGENT_LAUNCH_MODEL_MAX_BYTES {
        return Err("model must not exceed 128 bytes");
    }
    if model.starts_with('-') {
        return Err("model must not start with '-'");
    }
    if !model.bytes().all(|b| {
        b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'/' | b'@' | b'-')
    }) {
        return Err("model contains invalid characters");
    }
    Ok(model)
}

/// Validates and normalizes an optional initial prompt for [`Request::LaunchAgentPane`].
///
/// Normalizes `\r\n` and `\r` to `\n`, rejects NUL and other control characters except `\n` and
/// `\t`, enforces [`AGENT_LAUNCH_INITIAL_PROMPT_MAX_BYTES`], and maps empty/whitespace-only
/// prompts to `Ok(None)`.
pub fn sanitize_agent_initial_prompt(prompt: &str) -> Result<Option<String>, &'static str> {
    if prompt.len() > AGENT_LAUNCH_INITIAL_PROMPT_MAX_BYTES * 2 {
        return Err("initial_prompt exceeds 64 KiB limit");
    }
    let normalized = prompt.replace("\r\n", "\n").replace('\r', "\n");
    if normalized
        .chars()
        .any(|c| c.is_control() && !matches!(c, '\n' | '\t'))
    {
        return Err("initial_prompt must not contain control characters other than newline or tab");
    }
    if normalized.len() > AGENT_LAUNCH_INITIAL_PROMPT_MAX_BYTES {
        return Err("initial_prompt exceeds 64 KiB limit");
    }
    if normalized.trim().is_empty() {
        return Ok(None);
    }
    Ok(Some(normalized))
}

/// Maximum byte size accepted for a single agent media raster image (`24 MiB`).
pub const AGENT_MEDIA_MAX_BYTES: usize = 24 * 1024 * 1024;
/// Maximum total in-memory inline media bytes cached per pane (`32 MiB`).
pub const AGENT_MEDIA_CACHE_MAX_BYTES: usize = 32 * 1024 * 1024;
/// Default chunk size when [`Request::ReadAgentMedia::max_bytes`] is `0` (`256 KiB`).
pub const AGENT_MEDIA_CHUNK_DEFAULT: u32 = 256 * 1024;
/// Maximum chunk size returned by [`Request::ReadAgentMedia`] (`960 KiB`, safely under `codec::MAX_MESSAGE`).
pub const AGENT_MEDIA_CHUNK_MAX: u32 = 960 * 1024;
/// Strict allowlist of safe raster MIME types for [`AgentMediaRef`] and [`Request::ReadAgentMedia`].
pub const AGENT_MEDIA_ALLOWED_MIMES: &[&str] = &[
    "image/png",
    "image/jpeg",
    "image/webp",
    "image/gif",
    "image/heic",
];

/// The daemon retains a bounded per-pane output ring and answers [`Request::SubscribeSince`]
/// with [`Event::AttachDelta`] sequence anchors and missed-byte deltas when still retained,
/// falling back seamlessly to [`Event::Attach`] otherwise.
pub const CAP_DELTA_ATTACH: &str = "delta-attach";

/// How a [`Request::DownloadBegin`] error for a path with nothing at it ends, so a client can
/// tell "not there" from every other failure.
pub const DOWNLOAD_NOT_FOUND: &str = "no such file";

/// Sent only by an app that shows what plugins ask for ([`ext::UiRequest`]: a toast, a picker,
/// a text field, a confirmation) and answers with [`ext::method::UI_REPLY`]. The daemon takes
/// it only from a desktop UI (`ui`, not a phone) of its own user on its own socket, and when
/// it runs from an app bundle, only from that bundle's app (by the peer's pid): a tailnet
/// caller, another user or another program saying so never gets those questions.
pub const CAP_EXT_UI: &str = "ext-ui";

/// Sent only by an app that opens forwards for plugins ([`ext::UiRequest::ForwardOpen`] and
/// [`ext::UiRequest::ForwardClose`]) and reports its forwards ([`ext::method::FORWARDS_REPORT`]).
/// Taken only from a client the daemon takes [`CAP_EXT_UI`] from.
pub const CAP_EXT_FORWARDS: &str = "ext-forwards";

/// Sent only by a trusted [`CAP_MOBILE`] client (keeping `Hello.ui = false`) that opts in to
/// receiving [`ext::UiRequest::{Toast, Pick, Input, Confirm}`] and [`ext::notice::UI_CANCEL`],
/// and replying via [`ext::method::UI_REPLY`]. Intentionally omitted from [`CAPABILITIES`].
pub const CAP_MOBILE_EXT_UI: &str = "mobile-ext-ui";

/// Sent only by a trusted [`CAP_MOBILE`] client with [`CAP_MOBILE_EXT_UI`] and stream
/// forwarding support that opts in to servicing [`ext::UiRequest::{ForwardOpen, ForwardClose}`]
/// and reporting via [`ext::method::FORWARDS_REPORT`] / [`ext::method::PORTS_REPORT`] when no
/// desktop [`CAP_EXT_FORWARDS`] app is connected. Intentionally omitted from [`CAPABILITIES`].
pub const CAP_MOBILE_EXT_FORWARDS: &str = "mobile-ext-forwards";

/// Sent only by a trusted remote desktop UI client (`Hello.ui = true`, [`CAP_PASSIVE_UI`]) that
/// opts in to running installed actions ([`ext::method::ACTIONS_RUN`]), receiving
/// [`ext::UiRequest::{Toast, Pick, Input, Confirm}`] and [`ext::notice::UI_CANCEL`], replying via
/// [`ext::method::UI_REPLY`], and receiving [`Event::Ui`] placement commands for panes opened by
/// actions it invoked. While no desktop app on the daemon's machine has a window open and it is
/// the only such client connected, it also carries out [`Request::Ui`] commands (`thurm new-tab`
/// on that host shows there) and satisfies [`Request::CheckUi`]. Intentionally omitted from [`CAPABILITIES`].
pub const CAP_REMOTE_EXT_UI: &str = "remote-ext-ui";

/// Sent by a client (such as the web UI) that receives [`ext::notice::UI_WIDGETS_CHANGED`] and
/// invokes declarative plugin panel buttons via [`ext::method::UI_PANEL_ACTION`] without
/// claiming [`CAP_MOBILE_EXT_UI`] modal prompt routing. Intentionally omitted from
/// [`CAPABILITIES`].
pub const CAP_WIDGET_ACTIONS: &str = "widget-actions";

/// The pane takes the size of the client that used it last (see the daemon's `active_size`)
/// instead of the last `Resize`.
pub const CAP_ACTIVE_SIZE: &str = "active-size";

/// The daemon serves over Tailscale (see [`tailnet`]): it answers the `Tailscale*` requests and
/// `Whoami`, and reports `TailscaleStatusChanged`.
pub const CAP_TAILSCALE: &str = "tailscale";

/// The daemon answers [`Request::TailnetDiscover`] with [`Response::TailnetDiscovered`] to
/// enumerate and safely probe netmap peers on the tailnet.
pub const CAP_TAILNET_DISCOVER: &str = "tailnet-discover";

/// The daemon supports signed host-book synchronization: [`Request::HostBookGet`],
/// [`Request::HostBookSyncPush`], [`Request::HostBookTrustWriter`],
/// [`Request::HostBookUntrustWriter`], [`Response::HostBook`], and [`Event::HostBookUpdated`].
pub const CAP_HOST_BOOK_SYNC: &str = "host-book-sync";

/// The daemon records bounded, secret-redacted per-pane terminal replays and answers
/// [`Request::ExportReplay`] with [`Response::ReplayCast`].
pub const CAP_REPLAY: &str = "replay";

/// The daemon supports scoped ephemeral pane/workspace sharing: [`Request::CreateShare`],
/// [`Request::ListShares`], [`Request::RevokeShare`], [`Request::AuthenticateShare`],
/// [`Request::RequestShareControl`], [`Request::AnswerShareControl`], [`Request::ShareStatus`],
/// [`Response::ShareCreated`], [`Response::Shares`], [`Response::ShareSession`],
/// [`Event::ShareControlRequested`], [`Event::ShareControlUpdated`], and [`Event::ShareRevoked`].
pub const CAP_SHARE: &str = "share";

/// The daemon tracks and broadcasts per-pane peer presence cursors via
/// [`Request::UpdatePresence`] and [`Event::PanePresence`].
pub const CAP_PRESENCE: &str = "presence";

/// The UI carries out [`UiCommand::Open`], [`UiCommand::Zoom`], [`UiCommand::MovePane`] and
/// [`UiCommand::SwapPanes`]; the daemon refuses them with [`UI_TOO_OLD`] when no open UI does.
pub const CAP_UI_LAYOUT: &str = "ui-layout";

/// The UI carries out [`UiCommand::AgentWall`].
pub const CAP_AGENT_WALL: &str = "agent-wall";

/// The UI carries out [`UiCommand::Float`].
pub const CAP_FLOATING: &str = "floating-panes";

/// The UI carries out [`UiCommand::OpenFloating`].
pub const CAP_FLOATING_NEW: &str = "floating-new";

/// The UI carries out [`UiCommand::OpenFloatingAt`] and [`UiCommand::PlaceFloating`].
pub const CAP_FLOATING_PLACE: &str = "floating-place";

/// The UI carries out [`UiCommand::OpenFloatingMinimized`] and [`UiCommand::MinimizeFloating`].
pub const CAP_FLOATING_MINIMIZE: &str = "floating-minimize";

/// The daemon's answer to a [`UiCommand`] that no open UI understands.
pub const UI_TOO_OLD: &str = "the Thurm app is too old for this; update it";

/// Sent only by the iOS app: it gets notifications like a desktop UI, but takes no UI commands
/// and does not count as an open window.
pub const CAP_MOBILE: &str = "mobile";

/// Sent by a remote-workspace tunnel that mirrors pane state, notifications, ports, and clipboard
/// events for a remote daemon without owning or persisting layouts on that daemon. The daemon
/// still delivers events to the client, while `ApplyLayout` ignores it, and `CheckUi`,
/// `Request::Ui`, and `layout_ui` ignore it unless it is the only trusted [`CAP_REMOTE_EXT_UI`]
/// client connected and no desktop app on the daemon's machine has a window open.
pub const CAP_PASSIVE_UI: &str = "passive-ui";

/// The daemon accepts [`Request::SetUiWindow`] so a desktop client can report whether it
/// currently has at least one regular open window.
pub const CAP_UI_WINDOW: &str = "ui-window";

/// The daemon tracks a monotonic layout revision and answers [`Request::GetLayoutVersioned`] and
/// [`Request::SetLayoutIfMatch`] for conflict-free layout synchronization.
pub const CAP_LAYOUT_SYNC: &str = "layout-sync";

/// Sent only by the iOS app, besides [`CAP_MOBILE`]: it shows a pane full-screen and pages
/// between panes, so a pane it sizes keeps that size against other clients' `Resize` until it
/// lets go (see the daemon's `active_size`). The web client, showing splits, does not send it.
pub const CAP_PANE_PAGER: &str = "pane-pager";

/// The daemon takes [`Request::OwnPanes`] and [`Request::DisownPanes`]: a client claims the
/// panes it shows, and they keep its size against other clients' `Resize` until it lets go or
/// another client really uses them. A client that sends it gets [`Event::SizeOwner`] for the
/// panes it subscribes to.
pub const CAP_PANE_OWNER: &str = "pane-owner";

/// Sent only by `thurm events`: besides the events every client gets, it gets the [`PaneInfo`]
/// changes that come from a pane's output (prompt, cwd, progress), which otherwise go only to
/// UI clients.
pub const CAP_STATE_EVENTS: &str = "state-events";

/// The client accepts `PaneActivity` events and responses in place of `PaneInfo`.
/// Older daemons ignore this capability and send the original messages.
pub const CAP_AGENT_ACTIVITY: &str = "agent-activity";

/// The client accepts `PaneTitles` events and responses in place of `PaneInfo` / `PaneActivity`,
/// preserving `shell_title` alongside generated agent topics.
pub const CAP_PANE_TITLES: &str = "pane-titles";

/// The client accepts `PaneIdentity` events and responses in place of `PaneInfo` /
/// `PaneActivity` / `PaneTitles`, carrying a non-reused per-pane `uid` alongside
/// `updated_at_ms` and `shell_title`.
pub const CAP_PANE_UID: &str = "pane-uid";

/// The client accepts `PaneStatus` events and responses in place of `PaneInfo` /
/// `PaneActivity` / `PaneTitles` / `PaneIdentity`, carrying `status_since_ms` alongside
/// `updated_at_ms`, `shell_title`, and optional non-reused per-pane `uid`.
pub const CAP_AGENT_STATUS_SINCE: &str = "agent-status-since";

/// Maximum UTF-8 byte length of a per-pane session identity (`PaneIdentity::uid`).
pub const MAX_PANE_UID_BYTES: usize = 64;

/// Validates a non-reused per-pane session identifier (`[0-9A-Za-z_-]`, 1..=64 bytes).
pub fn is_valid_pane_uid(uid: &str) -> bool {
    let bytes = uid.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= MAX_PANE_UID_BYTES
        && bytes
            .iter()
            .all(|&b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// The daemon answers [`Request::GetPendingPrompt`] with [`Response::PendingPrompt`], and sends
/// [`Event::NotifyPrompt`] (carrying the optional verbatim permission request) in place of
/// [`Event::Notify`] to clients that advertise this capability. Older clients receive
/// [`Event::Notify`]; older daemons ignore this capability and send [`Event::Notify`].
pub const CAP_PENDING_PROMPT: &str = "pending-prompt";

/// The daemon evaluates declarative `[agents.policy]` rules on agent permission prompts,
/// answers [`Request::GetPolicyAudit`], [`Request::ClearPolicyAudit`], and
/// [`Request::GetPendingPromptV2`], and pushes [`Event::NotifyPromptV2`] and
/// [`Event::PolicyAuditAdded`].
pub const CAP_AGENT_POLICY: &str = "agent-policy";

/// The desktop UI carries out Neovim-driven layout synchronization commands
/// ([`UiCommand::MoveToNewTab`], [`UiCommand::ResizeSplit`], and [`UiCommand::MovePaneToEdge`]).
pub const CAP_NVIM_LAYOUT: &str = "nvim-layout";

/// The daemon answers [`Request::NvimRegister`], [`Request::NvimSplit`], and
/// [`Request::NvimOpen`], and pushes [`Event::NvimSplit`] and [`Event::NvimOpen`] to the
/// registered `thurm-nvim` session owner.
pub const CAP_NVIM_OPEN: &str = "nvim-open";

/// Maximum UTF-8 byte length accepted for [`Request::NvimOpen::path`] and [`Request::NvimOpen::cwd`].
pub const MAX_NVIM_OPEN_PATH_BYTES: usize = 4096;

fn is_nvim_open_format_scalar(c: char) -> bool {
    matches!(
        c,
        '\u{00AD}'
            | '\u{0600}'..='\u{0605}'
            | '\u{061C}'
            | '\u{06DD}'
            | '\u{070F}'
            | '\u{0890}'..='\u{0891}'
            | '\u{08E2}'
            | '\u{180E}'
            | '\u{200B}'..='\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2060}'..='\u{2064}'
            | '\u{2066}'..='\u{206F}'
            | '\u{FEFF}'
            | '\u{FFF9}'..='\u{FFFB}'
            | '\u{110BD}'
            | '\u{110CD}'
            | '\u{13430}'..='\u{1343F}'
            | '\u{1BCA0}'..='\u{1BCA3}'
            | '\u{1D173}'..='\u{1D17A}'
            | '\u{E0001}'
            | '\u{E0020}'..='\u{E007F}'
    )
}

/// Validates a file path for [`Request::NvimOpen`].
///
/// Rejects empty strings, paths exceeding [`MAX_NVIM_OPEN_PATH_BYTES`] bytes, NUL bytes,
/// Unicode control characters, Unicode line/paragraph separators (`\u{2028}`, `\u{2029}`),
/// and Unicode Format scalars.
pub fn validate_nvim_open_path(path: &str) -> Result<(), &'static str> {
    if path.is_empty() {
        return Err("path must not be empty");
    }
    if path.len() > MAX_NVIM_OPEN_PATH_BYTES {
        return Err("path exceeds 4096 bytes");
    }
    if path.chars().any(|c| {
        c == '\0'
            || c.is_control()
            || matches!(c, '\u{2028}' | '\u{2029}')
            || is_nvim_open_format_scalar(c)
    }) {
        return Err("path contains forbidden control or format characters");
    }
    Ok(())
}

/// Validates an optional working directory for [`Request::NvimOpen`].
///
/// Enforces all [`validate_nvim_open_path`] checks and requires `cwd` to be absolute
/// (`/…`) or home-relative (`~` or `~/…`).
pub fn validate_nvim_open_cwd(cwd: &str) -> Result<(), &'static str> {
    validate_nvim_open_path(cwd)?;
    if !(cwd.starts_with('/') || cwd == "~" || cwd.starts_with("~/")) {
        return Err("cwd must be absolute or start with ~/");
    }
    Ok(())
}

/// Sent only by remote clients (the iOS app over ssh or the tailnet, the web client): the daemon
/// deflates the events it sends them, as [`Event::Compressed`] (see [`codec::encode_frame`]).
pub const CAP_DEFLATE: &str = "deflate";

/// Remote clients supporting v2 compression (`512 B` threshold, [`Response::Compressed`],
/// and chunked [`Event::AttachChunk`] for large attachments).
pub const CAP_DEFLATE_V2: &str = "deflate-v2";

/// The daemon takes [`Request::ClipboardSet`], [`Request::ClipboardGet`] and
/// [`Request::ClipboardClear`] from clipboard tools in its panes. A client that says it answers
/// [`Event::ClipboardQuery`] and [`Event::ClipboardWrite`] with [`Request::ClipboardAnswer`]; the
/// daemon asks only desktop UIs (`ui`, not a phone).
pub const CAP_CLIP_QUERY: &str = "clip-query";

/// The clipboard types [`Request::ClipboardGet`] reads.
pub const CLIP_TEXT: &str = "text/plain";
pub const CLIP_PNG: &str = "image/png";
/// Not a type: [`Request::ClipboardGet`] with it answers the types the clipboard holds now, one
/// per line.
pub const CLIP_TARGETS: &str = "TARGETS";
/// The most [`Request::ClipboardSet`] and [`Request::ClipboardAnswer`] carry.
pub const CLIP_MAX: usize = 32 * 1024 * 1024;
/// The daemon spools terminal clipboard copies ([`Event::ClipboardSpoolReady`]) and serves
/// chunked reads via [`Request::ClipboardReadChunk`] / [`Response::ClipboardChunk`].
pub const CAP_CLIP_SPOOL: &str = "clip-spool";
/// Sent by a mobile client ([`CAP_MOBILE`]) that opts into clipboard copy delivery
/// ([`Event::ClipboardStore`], [`Event::ClipboardSpoolReady`]), OSC 52 read replies
/// ([`Event::ClipboardRequest`], [`Request::ClipboardReply`]), and clipboard tool queries/writes
/// ([`Event::ClipboardQuery`], [`Event::ClipboardWrite`], [`Request::ClipboardAnswer`]) while
/// keeping `Hello.ui = false`. Intentionally omitted from [`CAPABILITIES`].
pub const CAP_MOBILE_CLIPBOARD: &str = "mobile-clipboard";
/// Payloads up to this byte length are delivered inline in [`Event::ClipboardSpoolReady`].
pub const CLIP_SPOOL_INLINE_MAX: usize = 48 * 1024;
/// Default chunk size when [`Request::ClipboardReadChunk::max_bytes`] is `0`.
pub const CLIP_SPOOL_CHUNK_DEFAULT: u32 = 48 * 1024;
/// Maximum chunk size returned by [`Request::ClipboardReadChunk`].
pub const CLIP_SPOOL_CHUNK_MAX: u32 = 960 * 1024;
/// Maximum payload size retained per spooled clipboard blob (`16 MiB`).
pub const CLIP_SPOOL_MAX_BYTES: usize = 16 * 1024 * 1024;
/// The clipboard tools `thurm` stands in for when run under their name.
pub const CLIP_TOOLS: &[&str] = &["pbcopy", "pbpaste", "xclip", "xsel", "wl-copy", "wl-paste"];
/// The editor CLI tool `thurm` stands in for when run under its name (`zed PATH`).
pub const ZED_TOOL: &str = "zed";
/// Where `thurm remote doctor` links [`CLIP_TOOLS`] and [`ZED_TOOL`] to `thurm`, under the home directory.
pub const CLIP_SHIMS_DIR: &str = ".local/share/thurm/shims";

/// The daemon accepts [`Request::SetPushRules`] to store per-device alert filters and
/// Push-to-Start Live Activity opt-in for a registered push device.
pub const CAP_PUSH_RULES: &str = "push-rules";

/// The daemon triggers Push-to-Start Live Activities (`event: "start"`) when an unfollowed
/// agent becomes active on a device that opted in via [`Request::SetPushRules`].
pub const CAP_PUSH_START: &str = "push-start";

/// The desktop UI carries out browser preview surfaces (`UiCommand::BrowserOpen`,
/// `UiCommand::BrowserNavigate`, `UiCommand::BrowserClose`, and `ext::UiRequest::Browser*`).
/// Desktop-only: intentionally omitted from [`CAPABILITIES`].
pub const CAP_BROWSER: &str = "browser";

/// The desktop UI carries out `ext::UiRequest::Open` with an `app` target (e.g. `app: "zed"`).
/// Desktop-only: intentionally omitted from [`CAPABILITIES`].
pub const CAP_EXT_OPEN_APP: &str = "ext-open-app";

/// The daemon's Git probe queries `rev-parse --show-toplevel` separately and strips only Git's
/// single trailing `\n` output delimiter so `GitInfo.root` preserves path whitespace verbatim.
/// Daemon-advertised: intentionally omitted from shared [`CAPABILITIES`].
pub const CAP_EXACT_GIT_ROOT: &str = "exact-git-root";

/// The daemon's `acp.cancel` handler accepts an optional boolean `pause_queue` parameter
/// (default `false`); when `true`, queued follow-up prompts are discarded atomically before
/// cancelling so `PromptCompleted` cannot drain them after explicit Stop.
/// Daemon-advertised: intentionally omitted from shared [`CAPABILITIES`].
pub const CAP_ACP_STOP_QUEUE: &str = "acp-stop-queue";

/// The daemon accepts [`Request::AgentHookWithDecision`] and answers [`Response::HookDecision`]
/// when `[agents.policy]` auto-allows or auto-denies a synchronous permission hook (such as
/// Claude Code's `PermissionRequest`), letting the hook apply the decision natively without
/// injecting PTY keystrokes before the prompt UI mounts.
pub const CAP_HOOK_DECISION: &str = "hook-decision";

/// The daemon keeps signed iOS builds and serves their install pages ([`Request::IosBuilds`]).
pub const CAP_IOS_BUILDS: &str = "ios-builds";

/// The client understands `plugin_block` layout nodes and floating plugin blocks.
/// Clients without this capability receive a legacy projection without plugin block surfaces
/// so older typed decoders do not reject the layout.
pub const CAP_PLUGIN_BLOCK_LAYOUT: &str = "plugin-block-layout";

/// The client preserves unrecognized future layout node types and unknown `floating_order`
/// references without rejecting the layout or dropping them on write. Clients without this
/// capability receive layouts with unknown nodes projected out and cannot overwrite a layout
/// that contains them.
pub const CAP_OPAQUE_LAYOUT_NODES: &str = "opaque-layout-nodes";

/// Maximum UTF-8 byte length accepted for a browser preview URL.
pub const MAX_BROWSER_URL_BYTES: usize = 8192;

/// Maximum ASCII byte length accepted for a browser surface identifier.
pub const MAX_BROWSER_ID_BYTES: usize = 64;

fn is_unsafe_browser_format_scalar(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{0600}'..='\u{0605}'
                | '\u{061C}'
                | '\u{200B}'..='\u{200F}'
                | '\u{2028}'..='\u{202E}'
                | '\u{2060}'..='\u{206F}'
                | '\u{FEFF}'
        )
}

/// Validates a browser surface identifier: 1..=64 ASCII `[A-Za-z0-9_-]`.
pub fn validate_browser_id(id: &str) -> Result<(), String> {
    if id.is_empty() || id.len() > MAX_BROWSER_ID_BYTES {
        return Err(format!(
            "browser id must be 1..={MAX_BROWSER_ID_BYTES} bytes"
        ));
    }
    if !id
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err("browser id must contain only ASCII [A-Za-z0-9_-]".into());
    }
    Ok(())
}

fn is_ipv4_numeric_part(part: &str) -> bool {
    if let Some(hex) = part.strip_prefix("0x").or_else(|| part.strip_prefix("0X")) {
        !hex.is_empty() && hex.bytes().all(|b| b.is_ascii_hexdigit())
    } else {
        !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit())
    }
}

fn is_canonical_ipv4_part(part: &str) -> bool {
    (part == "0" || (!part.starts_with('0') && !part.is_empty()))
        && part.bytes().all(|b| b.is_ascii_digit())
        && part.parse::<u8>().is_ok()
}

fn validate_browser_authority(authority: &str) -> Result<(), String> {
    if authority.is_empty() {
        return Err("browser URL must include a host".into());
    }
    if authority.contains('@') {
        return Err("browser URL must not contain userinfo".into());
    }
    if authority.contains('\\') || authority.contains('%') {
        return Err("browser URL host contains invalid characters".into());
    }
    let (host, port) = if authority.starts_with('[') {
        let Some(close) = authority.find(']') else {
            return Err("browser URL has an unclosed IPv6 host".into());
        };
        let inner = &authority[1..close];
        if inner.parse::<std::net::Ipv6Addr>().is_err() {
            return Err("browser URL has an invalid IPv6 host".into());
        }
        let rest = &authority[close + 1..];
        let port = if rest.is_empty() {
            None
        } else {
            Some(
                rest.strip_prefix(':')
                    .ok_or_else(|| "browser URL has invalid characters after IPv6 host".to_owned())?,
            )
        };
        (inner, port)
    } else {
        if authority.contains('[') || authority.contains(']') {
            return Err("browser URL host has stray brackets".into());
        }
        match authority.split_once(':') {
            Some((h, p)) => {
                if p.contains(':') {
                    return Err("browser URL host has invalid port separator".into());
                }
                (h, Some(p))
            }
            None => (authority, None),
        }
    };
    if let Some(port_str) = port
        && (port_str.is_empty()
            || !port_str.bytes().all(|b| b.is_ascii_digit())
            || port_str.parse::<u16>().ok().filter(|&p| p >= 1).is_none())
    {
        return Err("browser URL port must be 1..=65535".into());
    }
    if host.is_empty() {
        return Err("browser URL must include a non-empty host".into());
    }
    if !authority.starts_with('[') {
        let trimmed = host.strip_suffix('.').unwrap_or(host);
        if trimmed.is_empty() {
            return Err("browser URL must include a non-empty host".into());
        }
        let parts: Vec<&str> = trimmed.split('.').collect();
        if parts.iter().any(|p| p.is_empty()) {
            return Err("browser URL host contains an empty label".into());
        }
        if trimmed.bytes().any(|b| {
            matches!(
                b,
                b'<' | b'>' | b'"' | b'`' | b'^' | b'{' | b'}' | b'|' | b';' | b','
            )
        }) {
            return Err("browser URL host contains invalid characters".into());
        }
        if (1..=4).contains(&parts.len()) && parts.iter().all(|p| is_ipv4_numeric_part(p)) {
            let is_canonical = !host.ends_with('.')
                && parts.len() == 4
                && parts.iter().all(|p| is_canonical_ipv4_part(p));
            if !is_canonical {
                return Err("browser URL non-canonical IPv4 host is not allowed".into());
            }
        }
    }
    Ok(())
}

/// Validates and normalizes a browser preview URL:
/// - non-empty, `<= MAX_BROWSER_URL_BYTES`
/// - rejects whitespace, control chars, line/paragraph separators, and format/bidi scalars
/// - percent-decodes valid `%XX` sequences and rejects decoded ASCII control bytes and decoded
///   format/bidi/line-separator scalars (e.g. `%E2%80%AE`, `%D8%9C`)
/// - requires `http://` or `https://` only, normalized to lowercase scheme
/// - rejects `userinfo@`, requires valid host (`[ipv6]` or hostname/canonical IPv4) and `1..=65535` port.
pub fn validate_browser_url(raw: &str) -> Result<String, String> {
    if raw.is_empty() || raw.len() > MAX_BROWSER_URL_BYTES {
        return Err(format!(
            "browser URL must be 1..={MAX_BROWSER_URL_BYTES} bytes"
        ));
    }
    if raw
        .chars()
        .any(|c| c.is_whitespace() || is_unsafe_browser_format_scalar(c))
    {
        return Err("browser URL must not contain whitespace, control, or bidi characters".into());
    }
    let bytes = raw.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3])
            && let Ok(val) = u8::from_str_radix(hex, 16)
        {
            if val < 0x20 || val == 0x7F {
                return Err(
                    "browser URL must not contain percent-encoded control characters".into(),
                );
            }
            decoded.push(val);
            i += 3;
            continue;
        }
        decoded.push(bytes[i]);
        i += 1;
    }
    let decoded_str = String::from_utf8_lossy(&decoded);
    if decoded_str.chars().any(is_unsafe_browser_format_scalar) {
        return Err(
            "browser URL must not contain percent-encoded control, format, or bidi scalars".into(),
        );
    }
    let Some((scheme, after)) = raw.split_once("://") else {
        return Err("browser URL must use http:// or https://".into());
    };
    let scheme_lower = if scheme.eq_ignore_ascii_case("http") {
        "http"
    } else if scheme.eq_ignore_ascii_case("https") {
        "https"
    } else {
        return Err("browser URL scheme must be http or https".into());
    };
    let end = after.find(['/', '?', '#']).unwrap_or(after.len());
    let authority = &after[..end];
    validate_browser_authority(authority)?;
    Ok(format!("{scheme_lower}://{after}"))
}
/// Environment variable with that directory, in panes that have it first on `PATH`: the shell
/// integration keeps it there.
pub const ENV_CLIP_SHIMS: &str = "THURM_CLIP_SHIMS";

/// Environment variable exported into every pane with the pane's id.
pub const ENV_PANE_ID: &str = "THURM_PANE_ID";
/// Environment variable exported into every pane with the daemon socket path.
pub const ENV_SOCKET: &str = "THURM_SOCKET";
/// Per-pane random token for the Program Resume Protocol (OSC 7577), set when the pane is
/// created by a daemon not running as root (absent there, and in panes adopted from a daemon
/// that predates OSC 7577).
pub const ENV_OSC7577_TOKEN: &str = "OSC7577_TOKEN";

pub type PaneId = u64;
pub type ImageId = u32;

/// Client → daemon request with a correlation id.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Envelope {
    pub id: u64,
    pub request: Request,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub enum Request {
    /// Must be the first request on a connection.
    Hello {
        client: String,
        version: u32,
        ui: bool,
        /// The client's [`CAPABILITIES`]. Last field: daemons of protocol 13 decode the rest of
        /// the Hello and answer with their version.
        #[serde(default)]
        capabilities: Vec<String>,
    },
    CreatePane(CreatePane),
    /// Kill the pane's process group and forget the pane.
    ClosePane {
        pane: PaneId,
    },
    ListPanes,
    PaneInfo {
        pane: PaneId,
    },
    Resize {
        pane: PaneId,
        size: PaneSize,
    },
    /// Raw bytes written to the PTY.
    Input {
        pane: PaneId,
        data: Vec<u8>,
    },
    /// Text pasted by the user; wrapped in bracketed-paste markers when the app asked for it.
    Paste {
        pane: PaneId,
        text: String,
    },
    /// A key event; encoded by the daemon using the pane's current keyboard mode.
    Key {
        pane: PaneId,
        key: KeyEvent,
    },
    /// A mouse event; reported to the app or turned into a selection.
    Mouse {
        pane: PaneId,
        event: MouseEvent,
    },
    /// Mouse wheel / trackpad scrolling, in whole lines (positive = up).
    Wheel {
        pane: PaneId,
        lines: i32,
        col: u16,
        row: u16,
        mods: u8,
    },
    /// Scroll the viewport through the scrollback.
    Scroll {
        pane: PaneId,
        scroll: ScrollCmd,
    },
    Focus {
        pane: PaneId,
        focused: bool,
    },
    Subscribe {
        pane: PaneId,
    },
    Unsubscribe {
        pane: PaneId,
    },
    Selection {
        pane: PaneId,
        op: SelectionOp,
    },
    /// Returns [`Response::Text`] with the current selection (empty when none).
    CopySelection {
        pane: PaneId,
    },
    /// Search the scrollback. `None` clears the search.
    Search {
        pane: PaneId,
        query: Option<String>,
        direction: SearchDirection,
    },
    Capture {
        pane: PaneId,
        opts: CaptureOpts,
    },
    Wait {
        pane: PaneId,
        until: WaitCondition,
        timeout_ms: Option<u64>,
    },
    /// Store the GUI layout (JSON encoded [`Layout`]).
    SetLayout {
        json: String,
    },
    /// Returns [`Response::Layout`].
    GetLayout,
    /// Broadcast a UI command to every connected UI client.
    Ui(UiCommand),
    /// Answer to [`Event::ClipboardRequest`].
    ClipboardReply {
        pane: PaneId,
        text: String,
    },
    ClearScrollback {
        pane: PaneId,
    },
    /// Clear the screen and the scrollback, keeping the prompt (Cmd+K).
    ClearScreen {
        pane: PaneId,
    },
    Reset {
        pane: PaneId,
    },
    ReloadConfig,
    /// Persist a snapshot to disk now.
    SaveSnapshot,
    Shutdown {
        kill_panes: bool,
    },
    /// Returns the agent launch presets from the config.
    ListAgentPresets,
    /// An agent hook fired inside `pane` (`thurm agent-hook`). `event` is one of
    /// session-start, prompt-submit, notification, permission-prompt, tool-complete, stop,
    /// session-end.
    AgentHook {
        pane: PaneId,
        agent: String,
        event: String,
        session_id: Option<String>,
        message: Option<String>,
        /// The agent's session transcript (Claude Code), read for the session's title.
        transcript_path: Option<String>,
        /// Process group of the hook command: the agent's, whatever runs in the foreground
        /// by the time the request arrives.
        pgrp: Option<u32>,
    },
    /// What happened in the pane's last finished command, from the on-device model
    /// (`ai.explain`). Answers `Text`.
    Explain {
        pane: PaneId,
    },
    /// The GUI's system appearance; picks the theme when `colors.theme` follows it.
    SetAppearance {
        dark: bool,
    },
    /// Write `colors.theme` (a name or `light:NAME,dark:NAME`) to the config file and reload.
    SetTheme {
        spec: String,
    },
    /// Tab completion for the command line being typed at the pane's shell prompt (needs shell
    /// integration). Returns [`Response::Completions`].
    Complete {
        pane: PaneId,
    },
    /// Returns [`Response::Processes`]: every pane's process tree with listening ports, or
    /// only `pane`'s.
    Processes {
        pane: Option<PaneId>,
    },
    /// Write one setting (`key` = "section.name", `value` = TOML literal) and reload.
    SetSetting {
        key: String,
        value: String,
    },
    /// Answer the agent's permission prompt `prompt` (from [`Event::Notify`]): approve with
    /// its default choice or decline. Fails when that prompt is no longer the one showing.
    AnswerPermission {
        pane: PaneId,
        prompt: u64,
        allow: bool,
    },
    /// Write `data` to a new 0600 file named after `name` in the daemon's runtime directory and
    /// answer its path as [`Response::Text`] (an image pasted into a remote pane goes over as
    /// bytes, and the program gets a path it can read).
    WriteTempFile {
        name: String,
        #[serde(with = "bytes")]
        data: Vec<u8>,
    },
    /// Check that a desktop client can open a layout.
    CheckUi,
    /// Acquire exclusive input and resize control, then subscribe to the pane.
    AttachTerminal {
        pane: PaneId,
        size: PaneSize,
    },
    /// Release terminal control and restore the previous pane size.
    DetachTerminal {
        pane: PaneId,
    },
    /// Explain the process and rules used to detect an agent.
    AgentExplain {
        pane: PaneId,
    },
    /// Report an agent state from its current process instance.
    AgentReport {
        pane: PaneId,
        report: AgentReport,
    },
    /// End reporting for this process instance. The sequence must increase.
    AgentRelease {
        pane: PaneId,
        owner_pid: u32,
        instance: String,
        sequence: u64,
    },
    /// Submit one prompt to the current agent. Returns `Response::AgentPrompt`.
    AgentPrompt {
        pane: PaneId,
        text: String,
        wait: bool,
        timeout_ms: u64,
    },
    /// Open a tab and wait for the selected desktop client to confirm installation.
    ApplyLayout {
        json: String,
        timeout_ms: u64,
    },
    /// Complete a layout request. Only the selected desktop client can reply.
    LayoutApplied {
        request_id: u64,
        error: Option<String>,
    },
    /// Transfer pane ownership to the selected desktop before it installs the tab.
    CommitLayout {
        request_id: u64,
    },
    /// The iOS app asks for this daemon's agent notices on its lock screen: they are posted to
    /// `relay` for `device`, signed with `secret` (HMAC-SHA256). `host` is what the app calls
    /// this daemon, sent back so a notification action reaches it; `name` names the device.
    /// Registering the same device again replaces it.
    RegisterPushDevice {
        device: String,
        relay: String,
        secret: String,
        host: String,
        name: String,
    },
    /// Stops the notices for `device`.
    UnregisterPushDevice {
        device: String,
    },
    /// The Mac revoked the phone `name` (as its device key's comment names it, `thurm-ios:<name>`,
    /// spaces as dashes): forget its push devices, and drop every phone's connection (which key a
    /// connection came in with is unknown here; the others reconnect, the revoked one cannot).
    RevokePhone {
        name: String,
    },
    /// The iOS app shows `pane`'s agent in a Live Activity: post its state changes for
    /// `device` (registered with [`Request::RegisterPushDevice`]) with the activity's push
    /// `token`, until the agent leaves, the pane closes, or [`Request::UnfollowAgent`].
    FollowAgent {
        device: String,
        pane: PaneId,
        token: String,
    },
    UnfollowAgent {
        device: String,
        pane: PaneId,
    },
    /// Nothing; answers Ok. The iOS app sends it while open, so the daemon can tell a phone
    /// that went away without closing its connection (see `MOBILE_SILENCE`).
    Ping,
    /// The state of serving over Tailscale.
    TailscaleStatus,
    /// Serve over the tailnet as an embedded node. Idempotent and runtime-only: the config's
    /// `[tailscale]` decides again at the next start. A node enabled for the first time starts
    /// Tailscale's sign-in (`auth_url` in the status) unless `auth_key` enrolls it; a rejected
    /// key falls back to the sign-in. An enrolled node ignores `auth_key` and `advertise_tags`.
    TailscaleEnable {
        /// The node's name on the tailnet; `None` keeps the configured one.
        hostname: Option<String>,
        /// Admit any tailnet member, not only the account that enrolled the node. Required with
        /// `advertise_tags`: a tagged node has no owner to admit.
        allow_tailnet_members: bool,
        /// ACL tags (`tag:name`) to enroll with; the key or account must be allowed them.
        advertise_tags: Vec<String>,
        auth_key: Option<String>,
    },
    /// Stop serving over the tailnet: tailnet connections close, sessions keep running, and the
    /// node stays signed in, so the next enable needs no sign-in. Idempotent.
    TailscaleDisable,
    /// Ask Tailscale for a sign-in link for the enabled node.
    TailscaleLogin,
    /// Sign the node out and forget it. A failed logout leaves the node running.
    TailscaleLogout,
    /// Rename the enabled node without signing in again; `hostname` is one DNS label.
    TailscaleRename {
        hostname: String,
    },
    /// Who this connection is: a local peer or a tailnet caller.
    Whoami,
    /// Run the config's `[[commands]]` entry `name`, with `pane` (the focused one) in its
    /// environment and as its working directory. Answers once the command has started.
    RunCommand {
        name: String,
        pane: Option<PaneId>,
    },
    /// The panes that had keyboard focus in a UI, most recent first. Answers
    /// [`Response::FocusHistory`].
    FocusHistory,
    /// Terminal modes of a pane that [`PaneInfo`] leaves out. Answers [`Response::PaneModes`].
    PaneModes {
        pane: PaneId,
    },
    /// Claim `panes` for this client ([`CAP_PANE_OWNER`]): they take its size (a pane it has
    /// not sized yet, with its first `Resize`), and keep it against other clients' `Resize`
    /// until it lets go ([`Request::DisownPanes`], leaving the pane or the host) or another
    /// client really uses them (input, focus). Panes that are gone or have a terminal attached
    /// are skipped, and a pane named twice counts once. At most 1024 panes. Answers Ok.
    OwnPanes {
        panes: Vec<PaneId>,
        #[serde(default)]
        mode: OwnMode,
    },
    /// Let go of `panes` (all the panes this client holds when empty): each one it holds goes to
    /// the client that asked for it ([`OwnMode::Request`]), or else to the one that used it
    /// last. Stops asking for the others. At most 1024 panes. Answers Ok.
    DisownPanes {
        #[serde(default)]
        panes: Vec<PaneId>,
    },
    /// Search files and folders on the pane's host. Requires `CAP_PATH_SEARCH`.
    SearchPaths {
        pane: PaneId,
        query: String,
    },
    /// A method of the extension API ([`ext::method`]) with its parameters as JSON (empty for
    /// none). Answers [`Response::Text`] with the result as JSON. Requires [`CAP_EXT`].
    Ext {
        method: String,
        params: String,
    },
    /// Reserve a stream to TCP `port` on the daemon's host, loopback only (`127.0.0.1`, then
    /// `[::1]`). Answers [`Response::Ticket`] for [`Request::StreamOpen`]. Requires
    /// [`CAP_STREAMS`].
    DialBegin {
        port: u16,
    },
    /// Valid only as the first request after `Hello` on a new connection: turns it into the
    /// stream `ticket` reserved, for the principal that reserved it. Answers Ok, after which
    /// both sides send only [`stream::StreamFrame`]s. A ticket is used up by any attempt.
    StreamOpen {
        ticket: String,
    },
    /// The ports `pane`'s programs listen on (`None`: every pane's). Answers
    /// [`Response::Ports`]. Requires [`CAP_PORTS`].
    Ports {
        pane: Option<PaneId>,
    },
    /// [`Request::DialBegin`] to `port` on the loopback address `at` only (`Any`: as
    /// `DialBegin`). Requires [`CAP_DIAL_AT`].
    DialAt {
        port: u16,
        at: stream::Loopback,
    },
    /// Reserve a stream that writes a file of exactly `size` bytes onto the daemon's host for
    /// `pane`, under the daemon's state directory. Of `name` only the last component is kept. Once
    /// every file of `batch` (or this one alone) has landed, the daemon pastes their paths into
    /// the pane and closes each stream `Ok`; if one fails, the batch is deleted, nothing is
    /// typed, and every stream closes with the error. Answers [`Response::Ticket`]. Requires
    /// [`CAP_TRANSFER`].
    UploadBegin {
        pane: PaneId,
        name: String,
        size: u64,
        batch: Option<UploadBatch>,
    },
    /// Reserve a stream that sends the regular file at `path` on the daemon's host: relative to
    /// the pane's working directory, `~` for the home directory. With `if_version` equal to the
    /// file's version, answers `not_modified` and no ticket. Answers [`Response::Download`].
    /// Requires [`CAP_TRANSFER`].
    DownloadBegin {
        pane: PaneId,
        path: String,
        if_version: Option<String>,
    },
    /// A clipboard tool in `pane` copies `text` (at most [`CLIP_MAX`] bytes): the daemon hands it
    /// to the desktop UI that last focused the pane ([`Event::ClipboardWrite`]) and answers Ok
    /// once that UI took it, or an error when it refused or said nothing for 30 s. Requires
    /// [`CAP_CLIP_QUERY`].
    ClipboardSet {
        pane: PaneId,
        text: String,
    },
    /// A clipboard tool in `pane` pastes: the daemon asks the desktop UI that last focused the
    /// pane ([`Event::ClipboardQuery`]) and answers [`Response::ClipboardData`] with what it
    /// gives, or an error when it refuses or says nothing for 30 s. `mime` is [`CLIP_TEXT`],
    /// [`CLIP_PNG`] or [`CLIP_TARGETS`]. Requires [`CAP_CLIP_QUERY`].
    ClipboardGet {
        pane: PaneId,
        mime: String,
    },
    /// A UI's answer to [`Event::ClipboardQuery`] `id`: the clipboard's contents in the type it
    /// asked for (at most [`CLIP_MAX`] bytes), or `None` for a refusal or nothing of that type.
    /// To [`Event::ClipboardWrite`] `id`: `Some` (empty) once done, `None` when refused.
    ClipboardAnswer {
        id: u64,
        #[serde(with = "bytes::option")]
        data: Option<Vec<u8>>,
    },
    /// A clipboard tool in `pane` empties the clipboard (`xsel --clear`, `wl-copy --clear`): as
    /// [`Request::ClipboardSet`], with nothing to store. Requires [`CAP_CLIP_QUERY`].
    ClipboardClear {
        pane: PaneId,
    },
    /// Reserve a stream that writes a file of exactly `size` bytes at `path` on the daemon's
    /// host: `~` is the home directory of the daemon's user, and a relative path is under it. A
    /// `path` that is a directory (or ends with `/`, which must be one) takes the file as
    /// `name`, of which only the last component is kept. The folder it goes in must be there.
    /// The file is written beside its place and moved there once whole, with the permission
    /// bits `mode`; one already there is replaced only with `replace`, and only a regular file
    /// is. The stream closes `Ok` once the file is in place. Answers [`Response::CopyTicket`].
    /// Requires [`CAP_COPY`].
    CopyTo {
        path: String,
        name: String,
        size: u64,
        mode: u32,
        replace: bool,
    },
    /// Reserve a stream that sends the regular file at `path` on the daemon's host, read as
    /// [`Request::CopyTo`] reads its own; a file larger than one `CopyTo` takes is refused.
    /// Answers [`Response::Download`]. Requires [`CAP_COPY`].
    CopyFrom {
        path: String,
    },
    /// The daemon's identifier ([`Response::Text`]), the same across its restarts and
    /// upgrades. Requires [`CAP_DAEMON_ID`].
    DaemonId,
    /// The pane's current untouched permission prompt, if any (with its verbatim request text
    /// when the agent provided one). Answers [`Response::PendingPrompt`]. Requires
    /// [`CAP_PENDING_PROMPT`].
    GetPendingPrompt {
        pane: PaneId,
    },
    /// Program Resume Protocol (OSC 7577) records held for `pane`, or every pane when `None`.
    /// Answers [`Response::ResumeRecords`]. Requires [`CAP_PROGRAM_RESUME`].
    ResumeRecords {
        pane: Option<PaneId>,
    },
    /// Redeems the unexpired, single-use ticket a restored pane got for its saved program
    /// (OSC 7577), for a local peer of the daemon's own user: the command to run, as JSON in
    /// [`Response::Text`]. Holding the ticket is what authorizes it; the caller's executable
    /// is not checked. `thurmd --exec-resume` sends it.
    TakeResume {
        ticket: String,
    },
    /// Working-tree git diff for `pane`'s directory (bounded, safe git flags). Answers
    /// [`Response::GitDiff`]. Requires [`CAP_GIT_DIFF`].
    GitDiff {
        pane: PaneId,
    },
    /// Subscribe to structured transcript updates for the coding agent running in `pane`, and
    /// return the latest `limit` items ([`Response::AgentStream`]). Does not claim terminal
    /// resize ownership (`OwnPanes`). Requires [`CAP_AGENT_STREAM`].
    SubscribeAgent {
        pane: PaneId,
        #[serde(default)]
        limit: Option<u32>,
    },
    /// Stop receiving [`Event::AgentStream`] updates for `pane`. Answers Ok.
    UnsubscribeAgent {
        pane: PaneId,
    },
    /// Fetch older transcript items before `before_seq` (or latest when `None`). Answers
    /// [`Response::AgentStream`]. Requires [`CAP_AGENT_STREAM`].
    AgentStreamPage {
        pane: PaneId,
        #[serde(default)]
        before_seq: Option<u64>,
        #[serde(default)]
        limit: Option<u32>,
    },
    /// Subscribe to `pane` resuming from output stream sequence `since_seq` if still retained
    /// in the daemon's output ring; falls back seamlessly to [`Event::Attach`] when unavailable.
    /// Requires [`CAP_DELTA_ATTACH`].
    SubscribeSince {
        pane: PaneId,
        since_seq: u64,
    },
    /// Read a byte chunk of a spooled clipboard payload ([`Event::ClipboardSpoolReady`]).
    /// `max_bytes == 0` defaults to [`CLIP_SPOOL_CHUNK_DEFAULT`] (48 KiB) and clamps to
    /// [`CLIP_SPOOL_CHUNK_MAX`] (960 KiB). Requires [`CAP_CLIP_SPOOL`].
    ClipboardReadChunk {
        pane: PaneId,
        id: u64,
        offset: u64,
        max_bytes: u32,
    },
    /// Set per-device alert notification filters and Push-to-Start Live Activity preference on
    /// this host for an already-registered `device`. Requires [`CAP_PUSH_RULES`].
    SetPushRules {
        device: String,
        rules: PushRules,
    },
    /// Report whether an active desktop UI client currently has at least one regular open window.
    /// Requires [`CAP_UI_WINDOW`].
    SetUiWindow {
        open: bool,
    },
    /// Return the current sanitized layout along with its monotonic revision counter.
    /// Requires [`CAP_LAYOUT_SYNC`].
    GetLayoutVersioned,
    /// Atomically replace the stored layout only when the daemon's current revision matches
    /// `expected_rev`. Answers [`Response::LayoutUpdate`]. Requires [`CAP_LAYOUT_SYNC`].
    SetLayoutIfMatch {
        json: String,
        expected_rev: u64,
    },
    /// Git diff for `pane`'s directory restricted to `scope` (working tree, staged, unstaged, or
    /// a single commit). Answers [`Response::GitDiff`]. Requires [`CAP_GIT_DIFF_SCOPES`].
    GitDiffScoped {
        pane: PaneId,
        scope: GitDiffScope,
    },
    /// Recent commits in `pane`'s git repository (bounded). Answers [`Response::GitCommits`].
    /// Requires [`CAP_GIT_DIFF_SCOPES`].
    GitCommits {
        pane: PaneId,
        #[serde(default)]
        limit: Option<u32>,
    },
    /// Answer an agent's active permission prompt with an extended action (such as session
    /// approval or denial with a reason). Answers Ok, or returns an error if the prompt is
    /// gone, attached, or does not support the requested action.
    /// Requires [`CAP_PERMISSION_ACTIONS`].
    AnswerPermissionWith {
        pane: PaneId,
        prompt: u64,
        action: PermissionAction,
    },
    /// Interrupt a currently working agent in `pane` using that agent's native interrupt key
    /// sequence (e.g. Escape or Ctrl-C). Answers Ok, or returns an error if the pane is
    /// attached or no working agent is active. Requires [`CAP_AGENT_INTERRUPT`].
    InterruptAgent {
        pane: PaneId,
    },
    /// Return every non-empty todo checklist stored on this daemon. Answers
    /// [`Response::TodoLists`]. Requires [`CAP_TODO`].
    TodoListAll,
    /// Return one todo checklist, or `None` when empty/absent. Answers [`Response::TodoList`].
    /// Requires [`CAP_TODO`].
    TodoGet {
        list: TodoListKey,
    },
    /// Replace a todo checklist in full (normalizing IDs and bounds). Passing empty `groups`
    /// clears the list. Answers [`Response::TodoList`]. Requires [`CAP_TODO`].
    TodoSet {
        list: TodoListKey,
        groups: Vec<TodoGroup>,
        #[serde(default)]
        next_id: Option<u64>,
    },
    /// Apply one atomic mutation to a todo checklist. Answers [`Response::TodoMutated`].
    /// Requires [`CAP_TODO`].
    TodoMutate {
        list: TodoListKey,
        op: TodoOp,
    },
    /// Delete a todo checklist. Answers [`Response::Ok`]. Requires [`CAP_TODO`].
    TodoClear {
        list: TodoListKey,
    },
    /// Create a pane idempotently using an optional caller-supplied `idempotency_key`
    /// ([`CAP_IDEMPOTENCY`]). Answers [`Response::PaneCreated`].
    ///
    /// Note: [`CreatePane`] keeps its fixed 8-field postcard wire layout so older clients and
    /// daemons remain wire-compatible across the protocol window.
    CreatePaneIdempotent {
        pane: CreatePane,
        #[serde(default)]
        idempotency_key: Option<String>,
    },
    /// Close `pane` and retain its live PTY and terminal state in bounded daemon-side TTL
    /// quarantine for up to `undoable_for_secs` (`0` performs a normal immediate close;
    /// values above [`MAX_UNDOABLE_FOR_SECS`] are rejected). Requires [`CAP_UNDO_CLOSE`].
    ClosePaneUndoable {
        pane: PaneId,
        undoable_for_secs: u32,
    },
    /// Atomically close `panes` as a single undoable group (e.g. a multi-pane tab) and retain
    /// them in bounded daemon-side TTL quarantine for up to `undoable_for_secs` (`0` performs a
    /// normal immediate close; values above [`MAX_UNDOABLE_FOR_SECS`] are rejected). Rejects
    /// empty lists, lists exceeding [`MAX_UNDO_GROUP_PANES`], and duplicate pane IDs.
    /// Requires [`CAP_UNDO_CLOSE`].
    ClosePanesUndoable {
        panes: Vec<PaneId>,
        undoable_for_secs: u32,
    },
    /// Restore the caller's most recently closed undoable pane or pane group from quarantine.
    /// Answers [`Response::UndoRestored`], or an error when nothing undoable remains for the
    /// caller's identity scope. Requires [`CAP_UNDO_CLOSE`].
    UndoClose,
    /// Program Resume v2 records held for `pane`, or every pane when `None`.
    /// Answers [`Response::ResumeRecordsV2`]. Requires [`CAP_PROGRAM_RESUME_V2`].
    ResumeRecordsV2 {
        pane: Option<PaneId>,
    },
    /// Subscribe to structured v2 transcript updates (carrying [`AgentMediaRef`] attachments) for
    /// `pane`, returning the latest `limit` items ([`Response::AgentStreamV2`]). Does not claim
    /// terminal resize ownership (`OwnPanes`). Requires [`CAP_AGENT_MEDIA`].
    SubscribeAgentV2 {
        pane: PaneId,
        #[serde(default)]
        limit: Option<u32>,
    },
    /// Fetch older v2 transcript items before `before_seq` (or latest when `None`). Answers
    /// [`Response::AgentStreamV2`]. Requires [`CAP_AGENT_MEDIA`].
    AgentStreamPageV2 {
        pane: PaneId,
        #[serde(default)]
        before_seq: Option<u64>,
        #[serde(default)]
        limit: Option<u32>,
    },
    /// Read a byte chunk of an [`AgentMediaRef`] registered for `pane` by its 64-char SHA-256 hex
    /// `id`. `max_bytes == 0` defaults to [`AGENT_MEDIA_CHUNK_DEFAULT`] and clamps to
    /// [`AGENT_MEDIA_CHUNK_MAX`]. Answers [`Response::AgentMediaChunk`]. Requires [`CAP_AGENT_MEDIA`].
    ReadAgentMedia {
        pane: PaneId,
        id: String,
        offset: u64,
        max_bytes: u32,
    },
    /// Query recorded `[agents.policy]` permission evaluation decisions (local peer only).
    /// Answers [`Response::PolicyAudit`]. Requires [`CAP_AGENT_POLICY`].
    GetPolicyAudit(PolicyAuditQuery),
    /// Clear all recorded `[agents.policy]` permission audit entries (local peer only).
    /// Answers [`Response::Ok`]. Requires [`CAP_AGENT_POLICY`].
    ClearPolicyAudit,
    /// The pane's current untouched permission prompt with policy escalation metadata, if any.
    /// Answers [`Response::PendingPromptV2`]. Requires [`CAP_AGENT_POLICY`].
    GetPendingPromptV2 {
        pane: PaneId,
    },
    /// Enumerate and safely probe tailnet peers for Thurm daemons (local peer only).
    /// Answers [`Response::TailnetDiscovered`]. Requires [`CAP_TAILNET_DISCOVER`].
    TailnetDiscover(TailnetDiscoverOptions),
    /// Return the daemon's signed host-book snapshot (authorized local/SSH/owner connections only).
    /// Answers [`Response::HostBook`]. Requires [`CAP_HOST_BOOK_SYNC`].
    HostBookGet,
    /// Apply a signed patch from a trusted writer device to the daemon's host book.
    /// Answers [`Response::HostBook`]. Requires [`CAP_HOST_BOOK_SYNC`].
    HostBookSyncPush(HostBookPatch),
    /// Authorize a paired device's P-256 public key to push host-book patches (local peer only).
    /// Answers [`Response::Ok`]. Requires [`CAP_HOST_BOOK_SYNC`].
    HostBookTrustWriter {
        writer: TrustedWriter,
    },
    /// Revoke a paired device's P-256 public key from pushing host-book patches (local peer only).
    /// Answers [`Response::Ok`]. Requires [`CAP_HOST_BOOK_SYNC`].
    HostBookUntrustWriter {
        pubkey: String,
    },
    /// List currently trusted paired device host-book writers (local peer only).
    /// Answers [`Response::HostBookWriters`]. Requires [`CAP_HOST_BOOK_SYNC`].
    HostBookListWriters,
    /// Registers the caller connection as the active `thurm-nvim` session owner for `panes`.
    /// Requires a verified local peer with [`CAP_NVIM_OPEN`]. Answers [`Response::Ok`].
    NvimRegister {
        panes: Vec<PaneId>,
    },
    /// Asks the `thurm-nvim` session owning `pane` to create a Neovim split in `dir`.
    /// Answers [`Response::Ok`], or an error when no active session owns `pane`.
    NvimSplit {
        pane: PaneId,
        dir: SplitDir,
    },
    /// Asks the `thurm-nvim` session owning `pane` to open `path` (at optional 1-based `line`)
    /// in a new Neovim split in `dir`, optionally resolving relative paths against `cwd`.
    /// Answers [`Response::Ok`], or an error when no active session owns `pane`.
    NvimOpen {
        pane: PaneId,
        path: String,
        line: Option<u32>,
        dir: SplitDir,
        cwd: Option<String>,
    },
    /// Export the pane's bounded, secret-redacted session replay in asciicast v2 (`.cast`) format.
    /// Local owner callers only. Answers [`Response::ReplayCast`]. Requires [`CAP_REPLAY`].
    ExportReplay {
        pane: PaneId,
    },
    /// Create a scoped ephemeral share token (local peer only).
    /// Answers [`Response::ShareCreated`]. Requires [`CAP_SHARE`].
    CreateShare {
        scope: ShareScope,
        mode: ShareMode,
        ttl_secs: u32,
        #[serde(default)]
        label: Option<String>,
    },
    /// List active shares and their pending control requests (local peer only).
    /// Answers [`Response::Shares`]. Requires [`CAP_SHARE`].
    ListShares,
    /// Revoke one active share by `share_id`, or all active shares when `None` (local peer only).
    /// Answers [`Response::Ok`]. Requires [`CAP_SHARE`].
    RevokeShare {
        #[serde(default)]
        share_id: Option<String>,
    },
    /// Authenticate a share connection using its `share_id` and raw `secret`.
    /// Answers [`Response::ShareSession`]. Requires [`CAP_SHARE`].
    AuthenticateShare {
        share_id: String,
        secret: String,
    },
    /// Request a per-connection keyboard control upgrade on a read-only share.
    /// Answers [`Response::ShareSession`]. Requires [`CAP_SHARE`].
    RequestShareControl {
        #[serde(default)]
        reason: Option<String>,
    },
    /// Approve or deny a pending guest keyboard-control request (local peer only).
    /// Answers [`Response::Ok`]. Requires [`CAP_SHARE`].
    AnswerShareControl {
        request_id: u64,
        allow: bool,
    },
    /// Query this connection's share session state.
    /// Answers [`Response::ShareSession`]. Requires [`CAP_SHARE`].
    ShareStatus,
    /// Report this client's active cursor position in `pane` (`col`/`row` `None` clears cursor).
    /// Answers [`Response::Ok`]. Requires [`CAP_PRESENCE`].
    UpdatePresence {
        pane: PaneId,
        #[serde(default)]
        col: Option<u16>,
        #[serde(default)]
        row: Option<u16>,
    },
    /// Status of the daemon's Iroh peer-to-peer QUIC listener. Local-only.
    /// Answers [`Response::IrohStatus`].
    IrohStatus,
    /// Authorize a paired Iroh peer (`name`, `endpoint_id`) on this daemon. Local-only.
    /// Answers [`Response::IrohStatus`].
    IrohAuthorizePeer {
        name: String,
        endpoint_id: String,
    },
    /// Revoke paired Iroh peer(s) matching `name` on this daemon. Local-only.
    /// Answers [`Response::IrohRevokeOutcome`].
    IrohRevokePeer { name: String },
    /// Retired wire slot (index 137) previously used by managed chat.
    /// Kept so future protocol version 18 requests cannot reuse tag 137.
    #[doc(hidden)]
    RetiredManagedChat { payload: String },
    /// Retired wire slot (index 138) previously used by `AgentHistory`.
    /// Kept so future protocol version 18 requests cannot reuse tag 138.
    #[doc(hidden)]
    RetiredAgentHistory {
        pane: PaneId,
        before_seq: Option<u64>,
        limit: Option<u32>,
    },
    /// List safe, server-resolved agent launch options available on this host.
    /// Answers [`Response::AgentLaunchOptions`]. Requires [`CAP_AGENT_LAUNCHER`].
    ListAgentLaunchOptions,
    /// Launch a coding agent in a new PTY pane using server-resolved presets, allowlisted flags,
    /// and optional best-effort background dispatch of `initial_prompt`.
    /// Answers [`Response::PaneCreated`]; the pane creation response does not confirm that the
    /// prompt was delivered. Requires [`CAP_AGENT_LAUNCHER`].
    LaunchAgentPane {
        preset: String,
        #[serde(default)]
        cwd: Option<String>,
        #[serde(default)]
        inherit_cwd_from: Option<PaneId>,
        #[serde(default)]
        size: PaneSize,
        #[serde(default)]
        model: Option<String>,
        #[serde(default)]
        mode: AgentLaunchMode,
        #[serde(default)]
        initial_prompt: Option<String>,
        #[serde(default)]
        idempotency_key: Option<String>,
    },
    /// Like [`Request::UploadBegin`], targeting the pane's working directory directly without
    /// overwriting existing files or directories, and supporting recursive folder trees.
    /// Answers [`Response::Ticket`]. Requires [`CAP_TRANSFER_CWD`].
    UploadBeginCwd {
        pane: PaneId,
        name: String,
        size: u64,
        batch: Option<UploadBatch>,
        #[serde(default)]
        destination: UploadDestination,
        #[serde(default)]
        entry_kind: UploadEntryKind,
        #[serde(default)]
        mode: Option<u32>,
        /// Groups entries belonging to the same top-level dropped source (every file and
        /// directory inside one dropped folder shares a `root_index`, while distinct top-level
        /// sources use distinct indices). The daemon allocates one collision-free root per index
        /// and pastes completed top-level paths in ascending `root_index` order. When omitted,
        /// defaults to the entry's `batch.index` (or `0` when sent outside a batch).
        #[serde(default)]
        root_index: Option<u32>,
    },
    /// Like [`Request::AgentHook`], for synchronous permission hooks (such as Claude Code's
    /// `PermissionRequest`) that can apply an allow/deny policy decision natively on stdout
    /// without PTY keystroke injection. Answers [`Response::HookDecision`] when `[agents.policy]`
    /// auto-allows or auto-denies, or [`Response::Ok`] to fall through to interactive approval.
    /// Local verified peers only. Requires [`CAP_HOOK_DECISION`].
    AgentHookWithDecision {
        pane: PaneId,
        agent: String,
        event: String,
        session_id: Option<String>,
        message: Option<String>,
        transcript_path: Option<String>,
        pgrp: Option<u32>,
        /// Working directory reported by the tool/hook payload (used for policy evaluation instead
        /// of the pane shell's cached cwd).
        #[serde(default)]
        cwd: Option<String>,
    },
    /// Publishes, lists or removes the signed iOS builds this daemon serves to phones. Answers
    /// [`Response::IosBuilds`]. Local verified peers only. Requires [`CAP_IOS_BUILDS`].
    IosBuilds(IosBuildsRequest),
}

/// Allowlisted execution mode for [`Request::LaunchAgentPane`], mapped strictly server-side to
/// fixed CLI flags per provider kind.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum AgentLaunchMode {
    #[default]
    Standard,
    Plan,
    FullAccess,
}

/// One safe agent launch option advertised by [`Request::ListAgentLaunchOptions`].
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct AgentLaunchOption {
    /// Stable provider kind (`"claude"`, `"codex"`, `"agy"`, `"opencode"`, `"pi"`).
    pub kind: String,
    /// Display name (e.g. `"Claude Code"`).
    pub name: String,
    /// Preset identifier accepted by [`Request::LaunchAgentPane::preset`].
    pub preset: String,
    /// Whether the executable was discovered in trusted host tool directories.
    pub available: bool,
    /// Model ID reported by discovery, if known; `None` does not imply the CLI's default.
    #[serde(default)]
    pub default_model: Option<String>,
    /// Curated or host-configured safe model IDs for this provider.
    #[serde(default)]
    pub models: Vec<String>,
    /// Allowlisted launch modes available for this caller and host.
    #[serde(default)]
    pub modes: Vec<AgentLaunchMode>,
}

/// Extended action for [`Request::AnswerPermissionWith`].
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub enum PermissionAction {
    AllowOnce,
    AllowForSession,
    Deny,
    DenyWithReason { reason: String },
}

/// Maximum UTF-8 byte length accepted for [`PermissionAction::DenyWithReason::reason`].
pub const MAX_DENIAL_REASON_BYTES: usize = 4096;

/// Normalizes and validates an agent permission denial reason across CLI, FFI, and daemon.
///
/// Replaces `\r\n`, `\r`, and `\n` with spaces, rejects any remaining control characters,
/// trims leading/trailing Unicode whitespace, and enforces [`MAX_DENIAL_REASON_BYTES`].
pub fn sanitize_denial_reason(reason: &str) -> Result<String, &'static str> {
    let normalized = reason.replace("\r\n", " ").replace(['\r', '\n'], " ");
    if normalized.chars().any(|c| c.is_control()) {
        return Err("invalid denial reason");
    }
    let trimmed = normalized.trim();
    if trimmed.is_empty() {
        return Err("invalid denial reason");
    }
    if trimmed.len() > MAX_DENIAL_REASON_BYTES {
        return Err("denial reason is too long");
    }
    Ok(trimmed.to_owned())
}

/// The most files a batch of [`Request::UploadBegin`] holds (its `count`).
pub const MAX_UPLOAD_BATCH: u32 = 256;

/// Maximum relative path component depth allowed in a folder upload.
pub const MAX_UPLOAD_DEPTH: usize = 32;

/// Maximum byte length of a single path component in an upload.
pub const MAX_UPLOAD_NAME_BYTES: usize = 255;

/// Maximum cumulative bytes across a single CWD upload batch (8 GiB).
pub const MAX_UPLOAD_BATCH_BYTES: u64 = 8 << 30;

/// Where an upload batch writes its files on the daemon's host.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum UploadDestination {
    /// Private daemon drops directory (`<state>/drops/<pane>/<batch>/`).
    #[default]
    Drops,
    /// Directly into the target pane's current working directory without overwriting existing
    /// files or directories.
    PaneCwd,
}

impl UploadDestination {
    pub fn is_drops(&self) -> bool {
        matches!(self, Self::Drops)
    }
}

/// What kind of filesystem entry an [`Request::UploadBegin`] item describes.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum UploadEntryKind {
    #[default]
    File,
    Directory,
}

impl UploadEntryKind {
    pub fn is_file(&self) -> bool {
        matches!(self, Self::File)
    }
}

fn has_unsafe_upload_scalar(s: &str) -> bool {
    s.chars().any(|c| {
        matches!(
            c,
            '\u{0000}'..='\u{001F}'
                | '\u{007F}'..='\u{009F}'
                | '\u{00AD}'
                | '\u{061C}'
                | '\u{180E}'
                | '\u{200B}'..='\u{200F}'
                | '\u{2028}'..='\u{202E}'
                | '\u{2060}'..='\u{2064}'
                | '\u{2066}'..='\u{2069}'
                | '\u{FEFF}'
                | '\u{FFF9}'..='\u{FFFB}'
        )
    })
}

/// Validates a relative POSIX upload path used for direct-to-CWD file and folder uploads.
///
/// Rejects empty paths, leading/trailing/repeated slashes, `.` / `..`, backslashes, NUL bytes,
/// control/invisible-format/line-separator scalars, oversized components, and nesting deeper than
/// [`MAX_UPLOAD_DEPTH`].
pub fn validate_upload_rel_path(path: &str) -> Result<Vec<&str>, String> {
    if path.is_empty() {
        return Err("upload path cannot be empty".into());
    }
    if path.starts_with('/') || path.ends_with('/') {
        return Err(format!("upload path must be relative: {path:?}"));
    }
    if path.contains('\\') {
        return Err(format!("upload path contains unsupported backslash: {path:?}"));
    }
    if has_unsafe_upload_scalar(path) {
        return Err("upload path contains unsafe control or format characters".into());
    }
    let mut parts = Vec::new();
    for seg in path.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." {
            return Err(format!("upload path contains invalid component: {path:?}"));
        }
        if seg.len() > MAX_UPLOAD_NAME_BYTES {
            return Err(format!(
                "upload path component exceeds {MAX_UPLOAD_NAME_BYTES} bytes"
            ));
        }
        parts.push(seg);
        if parts.len() > MAX_UPLOAD_DEPTH {
            return Err(format!(
                "folder nesting exceeds the maximum depth of {MAX_UPLOAD_DEPTH}"
            ));
        }
    }
    Ok(parts)
}

/// Where a file of [`Request::UploadBegin`] goes in a batch: the `index`th of `count` files
/// the client calls `id`. The paths are pasted in `index` order.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct UploadBatch {
    pub id: String,
    pub index: u32,
    pub count: u32,
}

/// The answer to [`Request::DownloadBegin`].
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct DownloadInfo {
    /// For [`Request::StreamOpen`]; `None` when `not_modified`. The stream sends exactly
    /// `size` bytes, then `End`.
    pub ticket: Option<String>,
    /// How long `ticket` stays valid unused.
    pub expires_ms: u32,
    /// The file's name.
    pub name: String,
    /// Its absolute path on the daemon's host.
    pub path: String,
    pub size: u64,
    /// Last modified, milliseconds since the Unix epoch.
    pub modified: u64,
    /// Changes whenever the file does; `None` when it changed a moment ago (it may be being
    /// written), so it is not cached by version.
    pub version: Option<String>,
    /// `if_version` is the file's version: nothing to send.
    pub not_modified: bool,
}

/// Per-host alert notification and Push-to-Start preferences for one registered mobile device.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(default)]
pub struct PushRules {
    /// Master switch: when `false`, no alert pushes (`/v1/push`) are sent to this device.
    pub enabled: bool,
    /// Send alert pushes for permission prompts.
    pub permission: bool,
    /// Send alert pushes when an agent waits for input.
    pub needs_input: bool,
    /// Send alert pushes when an agent finishes a turn.
    pub done: bool,
    /// Send alert pushes when an agent or program fails.
    pub error: bool,
    /// Allow Push-to-Start Live Activities (`event: "start"`) when the app is closed.
    pub push_to_start: bool,
}

impl Default for PushRules {
    fn default() -> Self {
        Self {
            enabled: true,
            permission: true,
            needs_input: true,
            done: true,
            error: true,
            push_to_start: false,
        }
    }
}

impl Request {
    /// A clipboard tool's own request: [`Request::ClipboardGet`], [`Request::ClipboardSet`] or
    /// [`Request::ClipboardClear`].
    pub fn is_clipboard_tool(&self) -> bool {
        matches!(
            self,
            Request::ClipboardGet { .. }
                | Request::ClipboardSet { .. }
                | Request::ClipboardClear { .. }
        )
    }

    /// Carries clipboard contents, up to [`CLIP_MAX`]: a tool's request, or an app's
    /// [`Request::ClipboardAnswer`].
    pub fn carries_clipboard(&self) -> bool {
        self.is_clipboard_tool() || matches!(self, Request::ClipboardAnswer { .. })
    }
}

/// How [`Request::OwnPanes`] treats a pane another client holds.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum OwnMode {
    /// Take it from the other client.
    #[default]
    Take,
    /// Leave it to the other client; when that one lets go, the pane goes to the first client
    /// still connected that asked for it.
    Request,
}

/// A mobile client silent this long is taken for gone: iOS suspends apps without closing their
/// connections, and a pane it had resized must return to the other client's size.
pub const MOBILE_SILENCE: std::time::Duration = std::time::Duration::from_secs(45);

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct CreatePane {
    /// Program and arguments; `None` launches the user's shell.
    pub command: Option<Vec<String>>,
    pub cwd: Option<String>,
    pub env: Vec<(String, String)>,
    pub size: PaneSize,
    /// Start an agent preset by name instead of `command`.
    pub agent_preset: Option<String>,
    /// Inherit cwd from this pane when `cwd` is `None`.
    pub inherit_cwd_from: Option<PaneId>,
    /// Keep the pane open after the process exits.
    pub hold: bool,
    /// Fork the agent session running in this pane (its hooks reported the session id):
    /// the agent's `fork_session` command, in that pane's directory.
    #[serde(default)]
    pub fork_from: Option<PaneId>,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct PaneSize {
    pub cols: u16,
    pub rows: u16,
    pub cell_width: u16,
    pub cell_height: u16,
}

impl Default for PaneSize {
    fn default() -> Self {
        Self {
            cols: 80,
            rows: 24,
            cell_width: 8,
            cell_height: 16,
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub enum ServerMessage {
    Response {
        id: u64,
        result: Result<Response, String>,
    },
    Event(Event),
}

#[derive(Serialize, Deserialize, Clone, Debug)]
// Responses are short-lived and one at a time; boxing PaneInfo would buy nothing.
#[allow(clippy::large_enum_variant)]
pub enum Response {
    Ok,
    Hello {
        version: u32,
        daemon_pid: u32,
        restored: bool,
        /// The daemon's [`BUILD`].
        build: String,
        /// The daemon's [`CAPABILITIES`].
        #[serde(default)]
        capabilities: Vec<String>,
    },
    PaneCreated {
        pane: PaneId,
    },
    Panes(Vec<PaneInfo>),
    PaneInfo(PaneInfo),
    Text(String),
    Layout(Option<String>),
    Wait(WaitOutcome),
    Search {
        found: bool,
    },
    AgentPresets(Vec<AgentPreset>),
    Processes(Vec<PaneProcesses>),
    Completions(Completions),
    AgentExplanation(AgentExplanation),
    AgentPrompt(AgentPromptOutcome),
    LayoutResult(LayoutResult),
    TailscaleStatus(TailscaleStatus),
    Whoami(Principal),
    FocusHistory(Vec<FocusRecord>),
    PaneModes(PaneModes),
    PanesWithActivity(Vec<PaneActivity>),
    PaneActivity(PaneActivity),
    PathMatches(PathMatches),
    /// A reserved stream: `ticket` for [`Request::StreamOpen`], valid for `expires_ms` and
    /// while the connection that reserved it stays open.
    Ticket {
        ticket: String,
        expires_ms: u32,
    },
    Ports(Vec<PanePorts>),
    Download(DownloadInfo),
    /// The clipboard's contents for [`Request::ClipboardGet`].
    ClipboardData {
        #[serde(with = "bytes")]
        data: Vec<u8>,
    },
    /// The answer to [`Request::CopyTo`]: a [`Response::Ticket`], and `path`, where the file
    /// goes on the daemon's host (inside the folder named, under its own name).
    CopyTicket {
        ticket: String,
        expires_ms: u32,
        path: String,
    },
    /// The answer to [`Request::GetPendingPrompt`]: the pane's active untouched permission
    /// prompt, or `None` when none is waiting.
    PendingPrompt(Option<PendingPrompt>),
    /// Program Resume Protocol (OSC 7577) records for one or more panes.
    ResumeRecords(Vec<PaneResumeRecords>),
    /// Working-tree git diff for a pane ([`Request::GitDiff`]).
    GitDiff(GitDiff),
    /// Structured agent transcript page or initial subscription snapshot.
    AgentStream(AgentStreamSnapshot),
    /// A response sent deflated to a client with [`CAP_DEFLATE_V2`].
    Compressed {
        #[serde(with = "bytes")]
        data: Vec<u8>,
    },
    /// Chunk of a spooled clipboard payload for [`Request::ClipboardReadChunk`].
    ClipboardChunk {
        #[serde(with = "bytes")]
        data: Vec<u8>,
        eof: bool,
    },
    /// Sanitized layout JSON and monotonic revision counter for [`Request::GetLayoutVersioned`].
    LayoutVersioned {
        json: Option<String>,
        rev: u64,
    },
    /// Compare-and-swap layout update result for [`Request::SetLayoutIfMatch`].
    LayoutUpdate {
        applied: bool,
        rev: u64,
        json: Option<String>,
    },
    /// Recent commits in a pane's git repository ([`Request::GitCommits`]).
    GitCommits(Vec<GitCommitInfo>),
    /// Pane snapshot with activity timestamp and preserved shell title ([`CAP_PANE_TITLES`]).
    PaneTitles(PaneTitles),
    /// Pane list with activity timestamps and preserved shell titles ([`CAP_PANE_TITLES`]).
    PanesWithTitles(Vec<PaneTitles>),
    /// One todo checklist (or `None` when empty/absent), for [`Request::TodoGet`] / [`Request::TodoSet`].
    TodoList(Option<TodoList>),
    /// All non-empty todo checklists on this daemon, for [`Request::TodoListAll`].
    TodoLists(Vec<TodoList>),
    /// Result of [`Request::TodoMutate`]: the updated list and the created item ID for `AddItem`.
    TodoMutated {
        list: TodoList,
        added_id: Option<u64>,
    },
    /// Restored pane(s) returned by [`Request::UndoClose`].
    UndoRestored {
        panes: Vec<PaneInfo>,
    },
    /// Program Resume v2 records for one or more panes ([`Request::ResumeRecordsV2`]).
    ResumeRecordsV2(Vec<PaneResumeRecordsV2>),
    /// Structured v2 agent transcript page or initial subscription snapshot ([`CAP_AGENT_MEDIA`]).
    AgentStreamV2(AgentStreamV2Snapshot),
    /// Chunk of a raster image read via [`Request::ReadAgentMedia`] ([`CAP_AGENT_MEDIA`]).
    AgentMediaChunk(AgentMediaChunk),
    /// Recorded `[agents.policy]` permission evaluation entries ([`Request::GetPolicyAudit`]).
    PolicyAudit(Vec<PolicyAuditEntry>),
    /// The answer to [`Request::GetPendingPromptV2`]: the pane's active untouched permission
    /// prompt with escalation/rule metadata, or `None` when none is waiting.
    PendingPromptV2(Option<PendingPromptV2>),
    /// Discovered netmap peers and their Thurm probe status ([`Request::TailnetDiscover`]).
    TailnetDiscovered(Vec<DiscoveredPeer>),
    /// Signed host-book snapshot ([`Request::HostBookGet`], [`Request::HostBookSyncPush`]).
    HostBook(SignedHostBook),
    /// Currently trusted host-book writer keys ([`Request::HostBookListWriters`]).
    HostBookWriters(Vec<HostBookWriterInfo>),
    /// Redacted asciicast v2 (`.cast`) recording returned by [`Request::ExportReplay`].
    ReplayCast(ReplayCast),
    /// Newly created share metadata and one-time raw `secret` ([`Request::CreateShare`]).
    ShareCreated {
        share: ShareInfo,
        secret: String,
    },
    /// Active shares on this daemon ([`Request::ListShares`]).
    Shares(Vec<ShareInfo>),
    /// Current connection's share session state ([`Request::AuthenticateShare`],
    /// [`Request::RequestShareControl`], [`Request::ShareStatus`]).
    ShareSession(ShareSessionState),
    /// Status of the daemon's Iroh peer-to-peer QUIC listener ([`Request::IrohStatus`],
    /// [`Request::IrohAuthorizePeer`]).
    IrohStatus(IrohStatus),
    /// Result of revoking paired Iroh peer(s) ([`Request::IrohRevokePeer`]).
    IrohRevokeOutcome(IrohRevokeOutcome),
    /// Retired wire slot (index 56) previously used by managed chat.
    /// Kept so future protocol version 18 responses cannot reuse tag 56.
    #[doc(hidden)]
    RetiredManagedChat { payload: String },
    /// Retired wire slot (index 57) previously used by `AgentHistory`.
    /// Kept so future protocol version 18 responses cannot reuse tag 57.
    #[doc(hidden)]
    RetiredAgentHistory {
        generation: u64,
        snapshot: AgentStreamSnapshot,
    },
    /// Safe, server-resolved agent launch options for the caller
    /// ([`Request::ListAgentLaunchOptions`]).
    AgentLaunchOptions(Vec<AgentLaunchOption>),
    /// Pane snapshot with non-reused per-pane identity, activity timestamp, and preserved shell
    /// title ([`CAP_PANE_UID`]).
    PaneIdentity(PaneIdentity),
    /// Pane list with non-reused per-pane identity, activity timestamps, and preserved shell
    /// titles ([`CAP_PANE_UID`]).
    PanesWithIdentity(Vec<PaneIdentity>),
    /// Restored pane(s) with non-reused per-pane identity, activity timestamps, and preserved
    /// shell titles returned by [`Request::UndoClose`] for [`CAP_PANE_UID`] clients.
    UndoRestoredWithIdentity {
        panes: Vec<PaneIdentity>,
    },
    /// Native allow/deny outcome returned to a synchronous permission hook
    /// ([`Request::AgentHookWithDecision`], [`CAP_HOOK_DECISION`]).
    HookDecision(HookDecision),
    /// Pane snapshot with status episode start timestamp, activity timestamp, preserved shell
    /// title, and optional per-pane identity ([`CAP_AGENT_STATUS_SINCE`]).
    PaneStatus(PaneStatus),
    /// Pane list with status episode start timestamps, activity timestamps, preserved shell
    /// titles, and optional per-pane identity ([`CAP_AGENT_STATUS_SINCE`]).
    PanesWithStatus(Vec<PaneStatus>),
    /// The kept iOS builds after a [`Request::IosBuilds`] ([`CAP_IOS_BUILDS`]).
    IosBuilds(IosBuildList),
}

/// What to do with the iOS builds the daemon keeps ([`Request::IosBuilds`]).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub enum IosBuildsRequest {
    /// Keeps a copy of the IPA at `ipa` as the latest build of its app, replacing the one before.
    Publish {
        /// Absolute path of the IPA on the daemon's machine.
        ipa: String,
        app: IosApp,
        /// The pane to notify about the build.
        pane: Option<PaneId>,
    },
    List,
    Remove {
        bundle_id: String,
    },
}

/// An iOS app as its `Info.plist` and the person who built it describe it.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct IosApp {
    pub bundle_id: String,
    pub name: String,
    /// `CFBundleShortVersionString`.
    pub version: String,
    /// `CFBundleVersion`.
    pub build: String,
    /// What changed, in the words of whoever built it.
    pub note: Option<String>,
    /// The branch and commit it was built from.
    pub source: Option<String>,
}

/// A build the daemon keeps and serves.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct IosBuild {
    pub app: IosApp,
    /// Size of the IPA in bytes.
    pub size: u64,
    /// Unix time in milliseconds.
    pub published_ms: u64,
    /// The install page, on the daemon's loopback; `None` while installs are off.
    pub url: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct IosBuildList {
    /// Why nothing can be published now, such as a missing `[ios] manifest_url`.
    pub problem: Option<String>,
    /// The page that lists every build, on the daemon's loopback; `None` while there is none.
    pub url: Option<String>,
    /// Newest first.
    pub builds: Vec<IosBuild>,
}

/// Native allow/deny decision returned by [`Request::AgentHookWithDecision`].
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum HookDecision {
    Allow,
    Deny {
        #[serde(default)]
        message: Option<String>,
    },
}

/// Redacted asciicast v2 (`.cast`) session recording returned by [`Request::ExportReplay`]
/// ([`CAP_REPLAY`]).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct ReplayCast {
    pub pane: PaneId,
    /// Asciicast v2 NDJSON document (UTF-8).
    pub cast: String,
    /// True when older events were evicted by the bounded ring or export cap.
    pub truncated: bool,
}

/// An agent's untouched permission prompt in a pane, as returned by [`Request::GetPendingPrompt`].
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct PendingPrompt {
    pub pane: PaneId,
    /// Prompt identifier for [`Request::AnswerPermission`].
    pub prompt: u64,
    pub title: String,
    pub body: String,
    /// Exact, un-summarized tool/command request text from the agent hook, when available.
    /// Never populated from generic fallback strings or model paraphrases.
    #[serde(default)]
    pub request: Option<String>,
}

/// An agent's untouched permission prompt with policy escalation metadata, as returned by
/// [`Request::GetPendingPromptV2`] ([`CAP_AGENT_POLICY`]).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct PendingPromptV2 {
    pub pane: PaneId,
    pub prompt: u64,
    pub title: String,
    pub body: String,
    #[serde(default)]
    pub request: Option<String>,
    #[serde(default)]
    pub escalated: bool,
    #[serde(default)]
    pub policy_rule: Option<String>,
}

/// Decision outcome recorded for a `[agents.policy]` permission evaluation.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PolicyDecisionKind {
    Allow,
    Deny,
    Escalate,
    Ask,
}

/// One recorded `[agents.policy]` permission evaluation decision.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct PolicyAuditEntry {
    pub id: u64,
    pub timestamp_ms: u64,
    pub pane: PaneId,
    pub agent: String,
    pub workspace: Option<String>,
    pub repo_root: Option<String>,
    pub tool: Option<String>,
    pub verbatim_request: Option<String>,
    pub decision: PolicyDecisionKind,
    pub rule_name: Option<String>,
    pub safety_override: Option<String>,
    pub escalated: bool,
}

/// Filter parameters for [`Request::GetPolicyAudit`].
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct PolicyAuditQuery {
    #[serde(default)]
    pub pane: Option<PaneId>,
    #[serde(default)]
    pub decision: Option<PolicyDecisionKind>,
    #[serde(default)]
    pub limit: Option<u32>,
}

/// Program Resume Protocol (OSC 7577) records currently held for one pane.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct PaneResumeRecords {
    pub pane: PaneId,
    pub records: Vec<ResumeRecordInfo>,
}

/// One accepted OSC 7577 resume record, with its current trust evaluation.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct ResumeRecordInfo {
    pub pid: u32,
    pub process_name: String,
    pub argv: Vec<String>,
    pub cwd: Option<String>,
    pub cwd_from_report: bool,
    pub first_process: bool,
    pub reported_at: u64,
    /// Whether this is the pane's current candidate, before trust and restore-time checks.
    pub chosen: bool,
    /// Whether current trust rules allow resuming this record.
    pub trusted: bool,
    /// Name of the matching rule, when trusted under `"rules"` mode.
    pub rule: Option<String>,
    /// Why this record is not currently trusted (e.g. `no_rule`, `wrapped`, `dir_not_allowed`).
    pub untrusted_reason: Option<String>,
}

/// Program Resume v2 records currently held for one pane ([`CAP_PROGRAM_RESUME_V2`]).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct PaneResumeRecordsV2 {
    pub pane: PaneId,
    pub records: Vec<ResumeRecordInfoV2>,
}

/// One accepted Program Resume v2 record, including detection source and allowlisted env keys.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct ResumeRecordInfoV2 {
    pub pid: u32,
    pub process_name: String,
    pub argv: Vec<String>,
    pub cwd: Option<String>,
    pub cwd_from_report: bool,
    pub first_process: bool,
    pub reported_at: u64,
    /// Whether this is the pane's current candidate, before trust and restore-time checks.
    pub chosen: bool,
    /// Whether current trust rules allow resuming this record.
    pub trusted: bool,
    /// Name of the matching rule, when trusted under `"rules"` mode.
    pub rule: Option<String>,
    /// Why this record is not currently trusted (e.g. `no_rule`, `wrapped`, `dir_not_allowed`).
    pub untrusted_reason: Option<String>,
    /// True when synthesized from live foreground process detection (`detect = true`) rather
    /// than an OSC 7577 escape report.
    pub detected: bool,
    /// Names of allowlisted environment variables captured for restoration (values omitted).
    pub env_keys: Vec<String>,
}

/// A pane that had keyboard focus in a UI (the Mac app, the iOS app).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct FocusRecord {
    pub pane: PaneId,
    /// It has focus now (in the active window of a UI that is in front).
    pub focused: bool,
    /// Milliseconds since it last gained focus.
    pub since_ms: u64,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, Default)]
pub struct PaneModes {
    /// A full-screen program (an editor, a pager, `top`) runs on the alternate screen.
    pub alt_screen: bool,
    /// The program asked for mouse reports.
    pub mouse: bool,
    pub bracketed_paste: bool,
    /// The program asked for focus in/out reports.
    pub focus_reports: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct LayoutResult {
    /// Once committed, a timeout must not close panes that the desktop may use.
    pub committed: bool,
    pub error: Option<String>,
}

/// A report is scoped to one process instance in one pane.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct AgentReport {
    pub agent: String,
    pub owner_pid: u32,
    pub instance: String,
    pub sequence: u64,
    pub status: AgentStatus,
    pub session_id: Option<String>,
    pub message: Option<String>,
    /// Complete arguments for this session. No placeholder expansion is done.
    pub resume_argv: Option<Vec<String>>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct AgentExplanation {
    pub pane: PaneId,
    pub state: Option<AgentState>,
    pub foreground: Option<ProcessInfo>,
    pub source: String,
    pub rules: Vec<String>,
    pub screen_tail: String,
    pub idle_ms: u64,
    pub idle_after_ms: u64,
    pub report_instance: Option<String>,
    pub report_sequence: Option<u64>,
    pub report_owner_pid: Option<u32>,
}

#[allow(clippy::large_enum_variant)]
#[derive(Serialize, Deserialize, Clone, Debug)]
pub enum Event {
    /// Start of a subscription (or a re-sync): the pane's complete terminal state, to replay
    /// into a fresh local terminal of `size`. `Output` and `Resized` follow, in order.
    Attach {
        pane: PaneId,
        size: PaneSize,
        #[serde(with = "bytes")]
        state: Vec<u8>,
    },
    /// PTY output for a subscribed pane, to feed the client's local terminal.
    Output {
        pane: PaneId,
        #[serde(with = "bytes")]
        data: Vec<u8>,
    },
    /// The pane was resized at this point of the output stream.
    Resized {
        pane: PaneId,
        size: PaneSize,
    },
    /// A pane's metadata changed (title, cwd, foreground process, agent state...).
    PaneInfo(PaneInfo),
    PaneExited {
        pane: PaneId,
        code: Option<i32>,
    },
    PaneClosed {
        pane: PaneId,
    },
    Bell {
        pane: PaneId,
    },
    /// Desktop notification requested by the program (OSC 9 / 99 / 777) or by agent detection.
    Notify {
        pane: PaneId,
        title: String,
        body: String,
        /// The agent's permission prompt this is about, answerable with
        /// [`Request::AnswerPermission`].
        permission: Option<u64>,
        /// The sound to play (see `[notifications.<state>]`); unset is the default sound.
        /// Always encoded: postcard has no field tags, so a skipped `None` left the message
        /// one byte short and every client failed to decode it.
        #[serde(default)]
        sound: Option<String>,
    },
    /// OSC 52 copy.
    ClipboardStore {
        pane: PaneId,
        text: String,
    },
    /// OSC 52 paste; the UI replies with [`Request::ClipboardReply`].
    ClipboardRequest {
        pane: PaneId,
    },
    Ui(UiCommand),
    ConfigReloaded,
    /// The saved layout changed. Read GetLayout for current state.
    LayoutChanged,
    /// The user read the pane, on some device (focused it or typed in it), after a
    /// notification: its notifications are no longer news anywhere.
    PaneRead {
        pane: PaneId,
    },
    /// Serving over Tailscale changed state (sign-in link, running, error...).
    TailscaleStatusChanged(TailscaleStatus),
    /// An event sent deflated to a client that asked for it ([`CAP_DEFLATE`]): the raw deflate of
    /// the postcard encoding of the `ServerMessage::Event` it stands for. Clients unwrap it with
    /// [`codec::decode_message`], which never yields another `Compressed`.
    Compressed {
        #[serde(with = "bytes")]
        data: Vec<u8>,
    },
    /// Whose size a subscribed pane has now: this client's (`yours`) or another's. Sent only to
    /// clients with [`CAP_PANE_OWNER`], on subscribing and when it changes.
    SizeOwner {
        pane: PaneId,
        yours: bool,
    },
    /// Pane state and its activity time, for clients with `CAP_AGENT_ACTIVITY`.
    PaneActivity(PaneActivity),
    /// Something the extension API has to say ([`ext::notice`]), with its payload as JSON. Sent
    /// only to clients with [`CAP_EXT`].
    Ext {
        name: String,
        payload: String,
    },
    /// The ports `pane`'s programs listen on: the whole list, at most one event a second per
    /// pane. `complete` is false when part of its process tree could not be read. A pane whose
    /// first list is empty and complete sends nothing; one that exits sends an empty complete
    /// list, unless that is all it ever said. Sent only to
    /// clients with [`CAP_PORT_EVENTS`].
    ///
    /// `initial`: a list sent to a client as it joins the watch, one for every pane (empty ones
    /// too), of what was listening already then, not a change: together they are the client's
    /// whole picture. Every later event is a change (`false`), and clients that had joined
    /// before never get an `initial` one.
    PortsChanged {
        pane: PaneId,
        ports: Vec<PortEntry>,
        complete: bool,
        initial: bool,
    },
    /// A clipboard tool in `pane` asks for this Mac's clipboard in `mime` (see
    /// [`Request::ClipboardGet`]); answer with [`Request::ClipboardAnswer`] `id`. Sent only to a
    /// desktop UI with [`CAP_CLIP_QUERY`].
    ClipboardQuery {
        pane: PaneId,
        id: u64,
        mime: String,
    },
    /// A clipboard tool in `pane` copies `text` ([`Request::ClipboardSet`]), or empties the
    /// clipboard when `None` ([`Request::ClipboardClear`], leaving no type at all): the UI does
    /// so if its policy lets the pane's host write its clipboard, and answers with
    /// [`Request::ClipboardAnswer`] `id` either way. Sent only to a desktop UI with
    /// [`CAP_CLIP_QUERY`].
    ClipboardWrite {
        pane: PaneId,
        id: u64,
        text: Option<String>,
    },
    /// Like [`Event::Notify`], carrying the exact un-summarized permission `request` text when
    /// available. Sent only to clients with [`CAP_PENDING_PROMPT`].
    NotifyPrompt {
        pane: PaneId,
        title: String,
        body: String,
        permission: Option<u64>,
        #[serde(default)]
        sound: Option<String>,
        #[serde(default)]
        request: Option<String>,
    },
    /// Structured agent transcript update for a pane subscribed via [`Request::SubscribeAgent`].
    /// Sent only to clients with [`CAP_AGENT_STREAM`].
    AgentStream(AgentStreamDelta),
    /// One chunk of a large [`Event::Attach`] for a client with [`CAP_DEFLATE_V2`].
    AttachChunk {
        pane: PaneId,
        size: PaneSize,
        seq: u32,
        total: u32,
        #[serde(with = "bytes")]
        data: Vec<u8>,
    },
    /// Sequence anchor (when `data` is empty immediately after [`Event::Attach`]) or missed
    /// terminal output delta up to `seq` (in response to [`Request::SubscribeSince`]). Sent only
    /// to clients with [`CAP_DELTA_ATTACH`].
    AttachDelta {
        pane: PaneId,
        seq: u64,
        #[serde(with = "bytes")]
        data: Vec<u8>,
    },
    /// Terminal clipboard copy (OSC 52 / OSC 5522 / `copy_on_select`) for [`CAP_CLIP_SPOOL`]
    /// desktop UIs. Payloads `<= CLIP_SPOOL_INLINE_MAX` carry `inline: Some(text)` with
    /// `id == 0`; larger payloads carry `inline: None` and a spooled blob `id > 0` fetchable
    /// via [`Request::ClipboardReadChunk`].
    ClipboardSpoolReady {
        pane: PaneId,
        id: u64,
        bytes: u64,
        inline: Option<String>,
    },
    /// Pane state, activity time, and preserved shell title, for clients with [`CAP_PANE_TITLES`].
    PaneTitles(PaneTitles),
    /// A todo checklist was created, updated, or cleared (`state: None`). Sent only to clients
    /// with [`CAP_TODO`].
    TodoChanged {
        list: TodoListKey,
        state: Option<TodoList>,
    },
    /// The daemon dropped `count` queued outbound events for this client because its bounded
    /// event queue was full. Clients maintaining cached state should refresh as needed.
    EventDropped {
        count: u64,
    },
    /// Structured v2 agent transcript update for a pane subscribed via [`Request::SubscribeAgentV2`].
    /// Sent only to clients with [`CAP_AGENT_MEDIA`] for V2 subscriptions.
    AgentStreamV2(AgentStreamV2Delta),
    /// Like [`Event::NotifyPrompt`], carrying policy escalation and rule metadata.
    /// Sent only to clients with [`CAP_AGENT_POLICY`].
    NotifyPromptV2 {
        pane: PaneId,
        title: String,
        body: String,
        permission: Option<u64>,
        #[serde(default)]
        sound: Option<String>,
        #[serde(default)]
        request: Option<String>,
        #[serde(default)]
        escalated: bool,
        #[serde(default)]
        policy_rule: Option<String>,
    },
    /// A new `[agents.policy]` audit entry was recorded. Sent only to local UI clients with
    /// [`CAP_AGENT_POLICY`].
    PolicyAuditAdded(PolicyAuditEntry),
    /// The daemon's signed host book was updated. Sent only to host-book-authorized clients with
    /// [`CAP_HOST_BOOK_SYNC`].
    HostBookUpdated(SignedHostBook),
    /// Routed to the registered `thurm-nvim` owner of `pane` for [`Request::NvimSplit`].
    NvimSplit {
        pane: PaneId,
        dir: SplitDir,
    },
    /// Routed to the registered `thurm-nvim` owner of `pane` for [`Request::NvimOpen`].
    NvimOpen {
        pane: PaneId,
        path: String,
        line: Option<u32>,
        dir: SplitDir,
        cwd: Option<String>,
    },
    /// A guest peer on a read-only share requested keyboard control (local peers only).
    ShareControlRequested(ShareControlRequest),
    /// A share peer's keyboard control state was updated.
    ShareControlUpdated {
        share_id: String,
        peer_id: u64,
        interactive: bool,
        approved_by_host: bool,
    },
    /// An active share was revoked or expired.
    ShareRevoked {
        share_id: String,
        reason: String,
    },
    /// Updated live peer presence list for `pane` ([`CAP_PRESENCE`]).
    PanePresence {
        pane: PaneId,
        peers: Vec<PeerPresence>,
    },
    /// Like [`Event::PortsChanged`], carrying [`PortEntryV2`] with optional wildcard socket
    /// reachability (`v6_only`). Sent only to clients with [`CAP_PORT_EVENTS_V2`].
    PortsChangedV2 {
        pane: PaneId,
        ports: Vec<PortEntryV2>,
        complete: bool,
        initial: bool,
    },
    /// Pane snapshot with non-reused per-pane identity, activity timestamp, and preserved shell
    /// title ([`CAP_PANE_UID`]).
    PaneIdentity(PaneIdentity),
    /// Pane snapshot with status episode start timestamp, activity timestamp, preserved shell
    /// title, and optional per-pane identity ([`CAP_AGENT_STATUS_SINCE`]).
    PaneStatus(PaneStatus),
}

/// An extended pane snapshot carrying `status_since_ms` (when the current agent status run
/// began) alongside `PaneInfo`, activity timestamp, preserved `shell_title`, and optional `uid`.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct PaneStatus {
    pub info: PaneInfo,
    pub updated_at_ms: Option<u64>,
    /// Raw terminal/shell title (OSC 0/2) when non-empty, preserved even when
    /// `info.title` carries an agent's generated or renamed `topic`.
    pub shell_title: Option<String>,
    /// Non-reused per-pane identifier when negotiated and available (`CAP_PANE_UID`).
    pub uid: Option<String>,
    /// When the current agent status run began (Unix ms). Stays unchanged across metadata-only
    /// updates (topic, message, turn_ms, first-arriving session_id) and strictly advances on
    /// every new run or status transition.
    pub status_since_ms: Option<u64>,
}

impl PaneStatus {
    pub fn from_info(info: PaneInfo, shell_title: Option<String>, uid: Option<String>) -> Self {
        let updated_at_ms = info.agent.as_ref().and_then(|a| a.updated_at_ms);
        let status_since_ms = info.agent.as_ref().and_then(|a| a.status_since_ms);
        Self {
            info,
            updated_at_ms,
            shell_title,
            uid,
            status_since_ms,
        }
    }
}

/// An extended pane snapshot carrying a non-reused per-pane session identity (`uid`) alongside
/// `PaneInfo`, activity timestamp, and preserved `shell_title`.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct PaneIdentity {
    pub info: PaneInfo,
    pub updated_at_ms: Option<u64>,
    /// Raw terminal/shell title (OSC 0/2) when non-empty, preserved even when
    /// `info.title` carries an agent's generated or renamed `topic`.
    pub shell_title: Option<String>,
    /// Non-reused per-pane identifier preserved across snapshot restore, undo-close, and
    /// in-place daemon upgrade handoff, but newly generated for every fresh pane.
    pub uid: String,
}

impl PaneIdentity {
    pub fn from_info(info: PaneInfo, shell_title: Option<String>, uid: String) -> Self {
        let updated_at_ms = info.agent.as_ref().and_then(|a| a.updated_at_ms);
        Self {
            info,
            updated_at_ms,
            shell_title,
            uid,
        }
    }
}

/// An extended pane snapshot carrying the raw terminal/shell title separately from
/// `info.title` (which may hold a generated agent session topic).
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct PaneTitles {
    pub info: PaneInfo,
    pub updated_at_ms: Option<u64>,
    /// Raw terminal/shell title (OSC 0/2) when non-empty, preserved even when
    /// `info.title` carries an agent's generated or renamed `topic`.
    pub shell_title: Option<String>,
}

impl PaneTitles {
    pub fn from_info(info: PaneInfo, shell_title: Option<String>) -> Self {
        let updated_at_ms = info.agent.as_ref().and_then(|a| a.updated_at_ms);
        Self {
            info,
            updated_at_ms,
            shell_title,
        }
    }
}

/// An extended pane snapshot. The original `PaneInfo` binary format stays unchanged.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct PaneActivity {
    pub info: PaneInfo,
    pub updated_at_ms: Option<u64>,
}

impl From<PaneInfo> for PaneActivity {
    fn from(info: PaneInfo) -> Self {
        let updated_at_ms = info.agent.as_ref().and_then(|a| a.updated_at_ms);
        Self {
            info,
            updated_at_ms,
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct PaneInfo {
    pub id: PaneId,
    pub title: String,
    pub cwd: Option<String>,
    pub pid: Option<u32>,
    pub foreground: Option<ProcessInfo>,
    pub agent: Option<AgentState>,
    pub alive: bool,
    pub exit_code: Option<i32>,
    pub size: PaneSize,
    /// Terminal has echo off with canonical mode on: somebody is typing a password.
    pub password_input: bool,
    /// Shell integration reports the shell sitting at a prompt.
    pub at_prompt: bool,
    pub last_exit_status: Option<i32>,
    /// Milliseconds since the pane last produced output.
    pub idle_ms: u64,
    pub restored: bool,
    /// ConEmu OSC 9;4 progress, while the program reports one.
    pub progress: Option<Progress>,
    /// Git status of the working directory, when it is inside a repository.
    #[serde(default)]
    pub git: Option<GitInfo>,
    /// What the programs in the pane say they are doing (OSC 7501), least recently updated
    /// first.
    #[serde(default)]
    pub programs: Vec<ProgramRecord>,
    /// The known program in the foreground (Neovim, Node), for its icon and name.
    #[serde(default)]
    pub program: Option<ProgramMatch>,
}

/// A foreground process recognized from the `[[programs.define]]` table.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct ProgramMatch {
    /// Stable identifier ("neovim").
    pub id: String,
    /// Display name ("Neovim").
    pub name: String,
    /// A category ("editor"), a mark ("neovim"), or on macOS an SF Symbol name.
    pub icon: String,
    /// The sidebar tile's color, `0xrrggbb` (none: the neutral tile).
    pub color: Option<u32>,
    /// The icon's color on the tile.
    pub ink: Option<u32>,
}

/// One record of the Program Status Protocol (OSC 7501).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct ProgramRecord {
    /// Path of the record (`build/test`); empty for the root record.
    pub id: String,
    pub state: ProgramState,
    /// What the program waits for (blocked records only).
    pub kind: Option<BlockedKind>,
    /// 0-100 (working and blocked records only).
    pub progress: Option<u8>,
    /// Machine-readable program name, as reported or taken from the nearest ancestor.
    pub app: Option<String>,
    /// Short label of the record.
    pub title: Option<String>,
    /// What the record is doing, waiting for, or finished.
    pub message: Option<String>,
    /// The user has seen this done or error record.
    pub seen: bool,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ProgramState {
    Idle,
    Working,
    Done,
    Blocked,
    Error,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum BlockedKind {
    /// Approval to do something.
    Permission,
    /// The user must type an answer.
    Question,
    /// A login, token, or credential.
    Auth,
}

/// Progress reported by the running program (ConEmu OSC 9;4).
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct Progress {
    pub state: ProgressState,
    /// 0-100, when the program gave one.
    pub percent: Option<u8>,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ProgressState {
    Normal,
    Error,
    /// Busy without a known percentage.
    Indeterminate,
    Paused,
}

/// Results for an explicit path search. Existing completion messages keep their wire layout.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct PathMatches {
    pub cwd: String,
    pub items: Vec<CompletionItem>,
    pub truncated: bool,
}

/// Completion candidates for the word before the cursor.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct Completions {
    /// The word being completed (as typed, before the cursor).
    pub word: String,
    pub items: Vec<CompletionItem>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct CompletionItem {
    /// Replacement for `word`.
    pub text: String,
    pub kind: CompletionKind,
    pub description: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompletionKind {
    Command,
    Subcommand,
    Flag,
    Value,
    File,
    Directory,
}

/// Processes running in a pane (its shell and everything below it) and their listening ports.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct PaneProcesses {
    pub pane: PaneId,
    pub processes: Vec<ProcEntry>,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct ProcEntry {
    pub pid: u32,
    pub ppid: u32,
    /// Command line.
    pub command: String,
    /// TCP ports it listens on.
    pub ports: Vec<u16>,
}

/// The ports a pane's programs listen on ([`Request::Ports`]).
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct PanePorts {
    pub pane: PaneId,
    pub ports: Vec<PortEntry>,
    /// False when part of the pane's process tree could not be read.
    pub complete: bool,
}

/// A TCP port a program in a pane listens on.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PortEntry {
    pub port: u16,
    /// The address it listens on: `127.0.0.1`, `::1`, `0.0.0.0`, `::`, or another; empty when
    /// the system did not say.
    pub address: String,
    pub pid: u32,
    /// The listening process's command line.
    pub command: String,
}

/// Extended [`PortEntry`] carrying optional wildcard socket reachability
/// ([`CAP_PORT_EVENTS_V2`]).
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PortEntryV2 {
    pub port: u16,
    /// The address it listens on: `127.0.0.1`, `::1`, `0.0.0.0`, `::`, or another; empty when
    /// the system did not say.
    pub address: String,
    pub pid: u32,
    /// The listening process's command line.
    pub command: String,
    /// For an IPv6 wildcard (`::`) listener, whether `IPV6_V6ONLY` is enabled (`Some(true)` =
    /// IPv6-only, cannot accept IPv4; `Some(false)` = dual-stack, accepts both IPv4 and IPv6;
    /// `None` = unknown or not an IPv6 wildcard).
    /// Always encoded: postcard has no field tags, so `skip_serializing_if` would break wire
    /// decoding when `None`.
    #[serde(default)]
    pub v6_only: Option<bool>,
}

impl From<PortEntry> for PortEntryV2 {
    fn from(entry: PortEntry) -> Self {
        Self {
            port: entry.port,
            address: entry.address,
            pid: entry.pid,
            command: entry.command,
            v6_only: None,
        }
    }
}

impl PortEntryV2 {
    pub fn to_v1(&self) -> PortEntry {
        PortEntry {
            port: self.port,
            address: self.address.clone(),
            pid: self.pid,
            command: self.command.clone(),
        }
    }

    pub fn into_v1(self) -> PortEntry {
        PortEntry {
            port: self.port,
            address: self.address,
            pid: self.pid,
            command: self.command,
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct GitInfo {
    /// Work tree root.
    pub root: String,
    /// Branch, or the short commit when detached.
    pub branch: String,
    /// Lines added / removed versus HEAD (`git diff --numstat HEAD`).
    pub added: u32,
    pub removed: u32,
}

/// Bounded working-tree diff for a pane's git repository ([`Request::GitDiff`]).
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct GitDiff {
    pub root: String,
    pub branch: String,
    pub files: Vec<GitDiffFile>,
    /// True when the response hit size/file caps or custom git filter drivers prevented diffing.
    pub truncated: bool,
}

/// Scope for [`Request::GitDiffScoped`].
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum GitDiffScope {
    /// Tracked working-tree + staged changes vs HEAD plus untracked files (same as `Request::GitDiff`).
    Working,
    /// Staged changes only (`git diff --cached`).
    Staged,
    /// Unstaged working-tree changes vs index plus untracked files.
    Unstaged,
    /// Changes introduced by a single commit (defaults to `HEAD` when `rev` is `None`).
    Commit {
        #[serde(default)]
        rev: Option<String>,
    },
}

/// Maximum UTF-8 byte length accepted for a git commit reference in [`GitDiffScope::Commit`].
pub const MAX_COMMIT_REF_BYTES: usize = 256;

/// Validates and normalizes a git commit reference across CLI, FFI, and daemon.
///
/// Trims leading and trailing whitespace, returning `Ok(None)` when empty. Rejects references
/// exceeding [`MAX_COMMIT_REF_BYTES`], starting with `-`, containing `..`, or containing any
/// control or whitespace character.
pub fn validate_commit_ref(rev: &str) -> Result<Option<String>, &'static str> {
    let target = rev.trim();
    if target.is_empty() {
        return Ok(None);
    }
    if target.len() > MAX_COMMIT_REF_BYTES
        || target.starts_with('-')
        || target.contains("..")
        || target.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return Err("Invalid commit reference.");
    }
    Ok(Some(target.to_owned()))
}

/// Summary of a single git commit returned by [`Request::GitCommits`].
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct GitCommitInfo {
    pub oid: String,
    pub short_oid: String,
    pub summary: String,
    pub author: String,
    pub timestamp: u64,
}

/// File change kind inside [`GitDiffFile`].
///
/// Forward compatibility: postcard cannot decode unknown enum variants, so newer daemons must
/// either map future statuses to [`Self::Other`] for older clients or gate new variants behind
/// a dedicated capability.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum GitFileStatus {
    Modified,
    Added,
    Deleted,
    Renamed,
    Untracked,
    /// Merge or rebase conflict (`UU`, `AA`, `DD`, `AU`, `UA`, `DU`, `UD`).
    Unmerged,
    /// Copied file.
    Copied,
    /// File type changed (e.g. regular file <-> symlink).
    TypeChanged,
    /// Fallback for future git file statuses when speaking to older peers.
    Other,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct GitDiffFile {
    pub path: String,
    pub old_path: Option<String>,
    pub status: GitFileStatus,
    pub added: u32,
    pub removed: u32,
    /// Unified diff patch (empty for binary files or skipped entries), bounded per file.
    pub patch: String,
    pub binary: bool,
    pub truncated: bool,
}

/// Snapshot of a pane's normalized agent transcript ([`Request::SubscribeAgent`] /
/// [`Request::AgentStreamPage`]).
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct AgentStreamSnapshot {
    pub pane: PaneId,
    /// True when the daemon has a structured transcript source for this pane's agent.
    pub supported: bool,
    pub agent_kind: Option<String>,
    pub session_id: Option<String>,
    /// Items in chronological (oldest-first) order.
    pub items: Vec<AgentItem>,
    /// True when older items exist before `items.first().seq`.
    pub has_more: bool,
    /// Total normalized items parsed in this session so far.
    pub total_items: u64,
}

/// Incremental transcript update pushed to [`Request::SubscribeAgent`] subscribers.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct AgentStreamDelta {
    pub pane: PaneId,
    pub supported: bool,
    pub agent_kind: Option<String>,
    pub session_id: Option<String>,
    /// True when the session switched or transcript reset: replace client items with `items`.
    pub reset: bool,
    pub items: Vec<AgentItem>,
    pub has_more: bool,
    pub total_items: u64,
}

/// One normalized timeline entry parsed from an agent's transcript.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct AgentItem {
    /// 1-based monotonic sequence number within the current transcript session.
    ///
    /// Parsers must keep item emission and ordering strictly deterministic for a given
    /// transcript file so pagination (`before_seq`) and on-demand re-reads produce identical
    /// sequence numbers (runtime hints such as `cwd` may only affect display formatting).
    pub seq: u64,
    /// Optional Unix timestamp in milliseconds.
    pub timestamp_ms: Option<u64>,
    pub kind: AgentItemKind,
}

/// Normalized transcript entry kind inside [`AgentItem`].
///
/// Forward compatibility: postcard cannot decode unknown enum variants, so never send a newly
/// added variant to a peer unless gated behind a capability — map it to [`Self::Other`] for
/// older clients.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub enum AgentItemKind {
    User {
        text: String,
    },
    Assistant {
        text: String,
    },
    Thinking {
        text: String,
    },
    ToolCall {
        call_id: String,
        name: String,
        /// Short one-line summary for collapsed display (command, file path, pattern).
        summary: String,
        /// Optional detailed arguments, command body, or unified diff.
        detail: Option<String>,
        /// True when `detail` is a unified diff.
        is_diff: bool,
    },
    ToolResult {
        call_id: String,
        name: Option<String>,
        /// Bounded output preview.
        output: String,
        is_error: bool,
        truncated: bool,
    },
    Notice {
        text: String,
        is_error: bool,
    },
    /// Extensible fallback for future item kinds (e.g. plans, media) when talking to peers
    /// that do not advertise a newer capability.
    Other {
        label: String,
        text: String,
    },
}

/// Safe raster image attachment reference associated with a transcript entry ([`CAP_AGENT_MEDIA`]).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub enum AgentMediaRef {
    /// Inline image extracted from JSONL and stored in the daemon's bounded ephemeral media cache.
    Inline {
        /// Stable SHA-256 hex digest (lowercase, 64 chars) within the pane's media cache.
        id: String,
        /// Validated raster MIME type (`image/png`, `image/jpeg`, `image/webp`, `image/gif`, `image/heic`).
        mime: String,
        width: Option<u32>,
        height: Option<u32>,
        byte_len: u64,
        alt: Option<String>,
    },
    /// Host file path extracted from a user upload/paste prompt or markdown `![alt](path)`.
    Path {
        /// Stable cache/lookup id assigned by `agent_stream` for [`Request::ReadAgentMedia`].
        id: String,
        /// Original/resolved path string (display & `DownloadBegin` / local fallback).
        path: String,
        /// Effective working directory when parsed (for resolving relative paths).
        cwd: Option<String>,
        /// Inferred raster MIME type if known.
        mime: Option<String>,
        alt: Option<String>,
    },
}

/// One normalized timeline entry with optional raster attachments ([`CAP_AGENT_MEDIA`]).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct AgentItemV2 {
    pub seq: u64,
    pub timestamp_ms: Option<u64>,
    pub kind: AgentItemKind,
    pub attachments: Vec<AgentMediaRef>,
}

impl AgentItemV2 {
    /// Projects this v2 item down to a v1 [`AgentItem`] (dropping attachments).
    pub fn into_v1(self) -> AgentItem {
        AgentItem {
            seq: self.seq,
            timestamp_ms: self.timestamp_ms,
            kind: self.kind,
        }
    }
}

/// Snapshot of a pane's normalized v2 agent transcript ([`Request::SubscribeAgentV2`] /
/// [`Request::AgentStreamPageV2`]).
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct AgentStreamV2Snapshot {
    pub pane: PaneId,
    pub supported: bool,
    pub agent_kind: Option<String>,
    pub session_id: Option<String>,
    pub items: Vec<AgentItemV2>,
    pub has_more: bool,
    pub total_items: u64,
}

impl AgentStreamV2Snapshot {
    /// Projects this v2 snapshot down to a v1 [`AgentStreamSnapshot`].
    pub fn into_v1(self) -> AgentStreamSnapshot {
        AgentStreamSnapshot {
            pane: self.pane,
            supported: self.supported,
            agent_kind: self.agent_kind,
            session_id: self.session_id,
            items: self.items.into_iter().map(AgentItemV2::into_v1).collect(),
            has_more: self.has_more,
            total_items: self.total_items,
        }
    }
}

/// Incremental v2 transcript update pushed to [`Request::SubscribeAgentV2`] subscribers.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct AgentStreamV2Delta {
    pub pane: PaneId,
    pub supported: bool,
    pub agent_kind: Option<String>,
    pub session_id: Option<String>,
    pub reset: bool,
    pub items: Vec<AgentItemV2>,
    pub has_more: bool,
    pub total_items: u64,
}

impl AgentStreamV2Delta {
    /// Projects this v2 delta down to a v1 [`AgentStreamDelta`].
    pub fn into_v1(self) -> AgentStreamDelta {
        AgentStreamDelta {
            pane: self.pane,
            supported: self.supported,
            agent_kind: self.agent_kind,
            session_id: self.session_id,
            reset: self.reset,
            items: self.items.into_iter().map(AgentItemV2::into_v1).collect(),
            has_more: self.has_more,
            total_items: self.total_items,
        }
    }
}

/// Chunk of a raster image returned by [`Request::ReadAgentMedia`].
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct AgentMediaChunk {
    pub mime: String,
    #[serde(with = "bytes")]
    pub data: Vec<u8>,
    pub total_bytes: u64,
    pub eof: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct ProcessInfo {
    pub pid: u32,
    pub name: String,
    pub argv: Vec<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct AgentState {
    /// Unix milliseconds of the last state change. Sent through `PaneActivity` only.
    #[serde(skip)]
    pub updated_at_ms: Option<u64>,
    /// Unix milliseconds of when the current status (and whether a permission prompt shows)
    /// began: the daemon's own, for the Live Activities it posts. Never sent.
    #[serde(skip)]
    pub status_since_ms: Option<u64>,
    /// Display name, e.g. "Claude Code".
    pub name: String,
    /// Stable identifier, e.g. "claude".
    pub kind: String,
    pub status: AgentStatus,
    /// The agent's own session id, from its hooks (exact resume on restore).
    #[serde(default)]
    pub session_id: Option<String>,
    /// What the agent asked for (hook notification message).
    #[serde(default)]
    pub message: Option<String>,
    /// Duration of the last finished turn, in milliseconds.
    #[serde(default)]
    pub turn_ms: Option<u64>,
    /// Turns finished in this session.
    #[serde(default)]
    pub turns: u32,
    /// Status comes from the agent's hooks rather than from reading the screen.
    #[serde(default)]
    pub hooked: bool,
    /// What the session is about: the title the agent gave it (Claude Code's generated or
    /// `/rename` title). Used as the pane's title.
    #[serde(default)]
    pub topic: Option<String>,
    /// The permission prompt showing, while it can be answered with
    /// [`Request::AnswerPermission`] (hooks only).
    #[serde(default)]
    pub permission: Option<u64>,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum AgentStatus {
    /// Producing output.
    Working,
    /// Quiet, not asking for anything.
    Idle,
    /// Asked for the user's attention (permission prompt, notification).
    NeedsInput,
    /// Finished a turn the user hasn't looked at yet (hooks only); becomes Idle on input.
    Done,
    /// Failed and stopped, and the user hasn't looked yet (program status reports only);
    /// becomes Idle on input.
    Error,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct AgentPreset {
    pub name: String,
    pub command: Vec<String>,
}

// ---------------------------------------------------------------------------------------------
// Frames
// ---------------------------------------------------------------------------------------------

/// Screen contents of a pane. The first frame after `Subscribe` (and after resizes) is `full`;
/// later frames only carry rows that changed since the previous frame sent to that client.
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct Frame {
    pub pane: PaneId,
    pub cols: u16,
    pub rows: u16,
    pub full: bool,
    /// Rows moved down by this many (negative: up) before `lines` apply, because the
    /// scrollback position changed: row `r` shows what row `r - shift` showed before.
    pub shift: i32,
    pub lines: Vec<FrameRow>,
    /// The history line just above the viewport, for smooth (sub-line) scrolling. Sent when it
    /// changed; `None` keeps the previous one.
    pub peek: Option<FrameRow>,
    /// Whether there is a history line above the viewport (`peek` is meaningful).
    pub has_peek: bool,
    pub cursor: CursorState,
    pub display_offset: u32,
    pub history_size: u32,
    /// `thurm_term::TermMode` bits.
    pub modes: u32,
    pub colors: FrameColors,
    /// Hyperlinks referenced by cells in `lines` (`Cell::link` is an index + 1).
    pub links: Vec<String>,
    /// Kitty graphics placements visible in the viewport (complete list every frame).
    pub images: Vec<ImagePlacement>,
    pub title: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct FrameRow {
    pub row: u16,
    pub cells: Vec<Cell>,
    /// Grapheme clusters that don't fit in a single `char`: (column, full cluster text).
    pub clusters: Vec<(u16, String)>,
}

/// A rendered cell. Colors are resolved `0x00RRGGBB`.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Cell {
    pub ch: char,
    pub fg: u32,
    pub bg: u32,
    /// Underline color; `NO_COLOR` means "use fg".
    pub ul: u32,
    pub flags: u16,
    /// Index + 1 into `Frame::links`, 0 when the cell is not a hyperlink.
    pub link: u16,
}

pub const NO_COLOR: u32 = 0xFF00_0000;

pub mod cell_flags {
    pub const BOLD: u16 = 1 << 0;
    pub const ITALIC: u16 = 1 << 1;
    pub const UNDERLINE: u16 = 1 << 2;
    pub const DOUBLE_UNDERLINE: u16 = 1 << 3;
    pub const UNDERCURL: u16 = 1 << 4;
    pub const DOTTED_UNDERLINE: u16 = 1 << 5;
    pub const DASHED_UNDERLINE: u16 = 1 << 6;
    pub const STRIKEOUT: u16 = 1 << 7;
    /// First half of a double-width character.
    pub const WIDE: u16 = 1 << 8;
    /// Second half of a double-width character; draw nothing.
    pub const WIDE_SPACER: u16 = 1 << 9;
    pub const HIDDEN: u16 = 1 << 10;
    pub const SELECTED: u16 = 1 << 11;
    pub const SEARCH_MATCH: u16 = 1 << 12;
    /// Background is the terminal default (the UI may draw it translucent).
    pub const DEFAULT_BG: u16 = 1 << 13;
    pub const DIM: u16 = 1 << 14;
    /// Focused search match.
    pub const SEARCH_FOCUS: u16 = 1 << 15;
    pub const ANY_UNDERLINE: u16 =
        UNDERLINE | DOUBLE_UNDERLINE | UNDERCURL | DOTTED_UNDERLINE | DASHED_UNDERLINE;
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CursorState {
    pub col: u16,
    pub row: u16,
    pub shape: CursorShape,
    pub blinking: bool,
    /// The cursor sits on a wide character.
    pub wide: bool,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CursorShape {
    #[default]
    Block,
    Underline,
    Beam,
    HollowBlock,
    Hidden,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FrameColors {
    pub foreground: u32,
    pub background: u32,
    pub cursor: u32,
    pub cursor_text: u32,
    pub selection_fg: u32,
    pub selection_bg: u32,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct ImagePlacement {
    pub image: ImageId,
    pub placement: u32,
    /// Viewport row of the top-left cell (may be negative when partially scrolled off).
    pub row: i32,
    pub col: i32,
    /// Pixel offset inside the top-left cell.
    pub x_offset: u32,
    pub y_offset: u32,
    /// Source rectangle in image pixels.
    pub src_x: u32,
    pub src_y: u32,
    pub src_w: u32,
    pub src_h: u32,
    /// Destination size in cells.
    pub cols: u32,
    pub rows: u32,
    pub z: i32,
    /// Destination size in pixels, overriding `cols`/`rows` when non-zero (slices of an image
    /// shown through Unicode placeholders).
    #[serde(default)]
    pub dst_w: u32,
    #[serde(default)]
    pub dst_h: u32,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ImageData {
    pub pane: PaneId,
    pub image: ImageId,
    pub width: u32,
    pub height: u32,
    /// Straight (non premultiplied) RGBA8.
    pub rgba: Vec<u8>,
}

// ---------------------------------------------------------------------------------------------
// Input
// ---------------------------------------------------------------------------------------------

/// Modifier bits, using the kitty keyboard protocol's encoding.
pub mod mods {
    pub const SHIFT: u8 = 1;
    pub const ALT: u8 = 2;
    pub const CTRL: u8 = 4;
    pub const SUPER: u8 = 8;
    pub const HYPER: u8 = 16;
    pub const META: u8 = 32;
    pub const CAPS_LOCK: u8 = 64;
    pub const NUM_LOCK: u8 = 128;
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct KeyEvent {
    pub key: Key,
    /// Bitset of [`mods`].
    pub mods: u8,
    pub action: KeyAction,
    /// Text the key produces with the current modifiers and layout ("" for none).
    pub text: String,
    /// The key's base character without modifiers, when it has one (kitty "alternate keys").
    pub shifted: Option<char>,
    /// Base-layout (US) key for non-Latin layouts.
    pub base_layout: Option<char>,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum KeyAction {
    #[default]
    Press,
    Repeat,
    Release,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum Key {
    /// A key producing a character. Holds the *unshifted* lowercase codepoint (e.g. 'a' for
    /// Shift+A, '1' for Shift+1).
    Char(char),
    Named(NamedKey),
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum NamedKey {
    Escape,
    Enter,
    Tab,
    Backspace,
    Insert,
    Delete,
    Left,
    Right,
    Up,
    Down,
    PageUp,
    PageDown,
    Home,
    End,
    CapsLock,
    ScrollLock,
    NumLock,
    PrintScreen,
    Pause,
    Menu,
    /// F1..=F35.
    F(u8),
    Kp0,
    Kp1,
    Kp2,
    Kp3,
    Kp4,
    Kp5,
    Kp6,
    Kp7,
    Kp8,
    Kp9,
    KpDecimal,
    KpDivide,
    KpMultiply,
    KpSubtract,
    KpAdd,
    KpEnter,
    KpEqual,
    KpSeparator,
    KpLeft,
    KpRight,
    KpUp,
    KpDown,
    KpPageUp,
    KpPageDown,
    KpHome,
    KpEnd,
    KpInsert,
    KpDelete,
    KpBegin,
    MediaPlay,
    MediaPause,
    MediaPlayPause,
    MediaStop,
    MediaNext,
    MediaPrev,
    VolumeDown,
    VolumeUp,
    VolumeMute,
    LeftShift,
    LeftControl,
    LeftAlt,
    LeftSuper,
    RightShift,
    RightControl,
    RightAlt,
    RightSuper,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct MouseEvent {
    pub kind: MouseKind,
    pub button: MouseButton,
    /// Viewport cell.
    pub col: u16,
    pub row: u16,
    /// Pointer is on the right half of the cell (selection side).
    pub right_half: bool,
    pub mods: u8,
    /// 1 = single, 2 = double (word), 3 = triple (line) click.
    pub clicks: u8,
    /// Pixel position inside the pane (SGR pixel mouse mode).
    pub x: u32,
    pub y: u32,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum MouseKind {
    Press,
    Release,
    Move,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum MouseButton {
    Left,
    Middle,
    Right,
    Back,
    Forward,
    None,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScrollCmd {
    Lines(i32),
    PageUp,
    PageDown,
    Top,
    Bottom,
    /// Jump to the previous/next shell prompt (OSC 133).
    PrevPrompt,
    NextPrompt,
    /// Scroll so the display offset (lines scrolled back) is exactly this, clamped.
    Offset(u32),
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum SelectionOp {
    /// Start a selection at a viewport cell.
    Start {
        col: u16,
        row: u16,
        right_half: bool,
        kind: SelectionKind,
    },
    Update {
        col: u16,
        row: u16,
        right_half: bool,
    },
    Clear,
    SelectAll,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum SelectionKind {
    Simple,
    Block,
    Word,
    Line,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum SearchDirection {
    Forward,
    Backward,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct CaptureOpts {
    /// Only the last N lines (screen + scrollback). `None` = visible screen only,
    /// unless `scrollback` is set.
    pub lines: Option<u32>,
    pub scrollback: bool,
    /// Keep SGR escape sequences.
    pub ansi: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub enum WaitCondition {
    /// No output for at least `quiet_ms`.
    Idle { quiet_ms: u64 },
    /// Shell integration reports a prompt (the running command finished).
    Prompt,
    /// Process exited.
    Exit,
    /// Regex matches somewhere in the visible screen.
    Match { regex: String },
    /// A detected agent is idle or waiting for input.
    AgentFree,
    /// The agent in the pane has this status (Done/NeedsInput need hooks to be reliable).
    AgentStatus(AgentStatus),
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub enum WaitOutcome {
    Satisfied,
    Timeout,
    Exited { code: Option<i32> },
}

/// Commands the UI executes; sent by the CLI (through the daemon) or generated by the daemon.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub enum UiCommand {
    /// Show an existing pane in a new tab (of the frontmost window, or a new window).
    NewTab {
        pane: PaneId,
        new_window: bool,
    },
    /// Split `target` (or the focused pane) and show `pane` in the new half.
    Split {
        target: Option<PaneId>,
        pane: PaneId,
        dir: SplitDir,
    },
    Focus {
        pane: PaneId,
    },
    /// Give every split of the tab `pane` is in the same space per pane (Equalize Splits).
    Equalize {
        pane: PaneId,
    },
    SetTabTitle {
        pane: PaneId,
        title: Option<String>,
    },
    /// Rename the workspace `pane` is in.
    RenameWorkspace {
        pane: PaneId,
        name: String,
    },
    /// Scroll the pane's viewport (`thurm scroll`); the viewport lives in the app.
    Scroll {
        pane: PaneId,
        scroll: ScrollCmd,
    },
    /// Open this tab layout in a new workspace.
    OpenLayout {
        json: String,
        request_id: u64,
    },
    /// Show an existing pane: split off `target` (or the focused pane) when `split` is set,
    /// else in a new tab, or a new workspace with `new_window`. Needs [`CAP_UI_LAYOUT`].
    Open {
        pane: PaneId,
        split: Option<SplitDir>,
        target: Option<PaneId>,
        new_window: bool,
        /// The new pane's share of the split in percent, 1-99 (default: half, or even with
        /// auto-balance).
        percent: Option<u8>,
        /// Keep the focus, the selected tab and the app where they are.
        background: bool,
    },
    /// Zoom `pane` to fill its tab (`Some(true)`), restore the splits (`Some(false)`), or
    /// toggle. Needs [`CAP_UI_LAYOUT`].
    Zoom {
        pane: PaneId,
        zoom: Option<bool>,
    },
    /// Move `pane` next to `target`, on its `dir` side, keeping its program running; `percent`
    /// is its share of the new split. Works across the tabs of the open window. Needs
    /// [`CAP_UI_LAYOUT`].
    MovePane {
        pane: PaneId,
        target: PaneId,
        dir: SplitDir,
        percent: Option<u8>,
    },
    /// Exchange the places of two panes, in one tab or across tabs. Needs [`CAP_UI_LAYOUT`].
    SwapPanes {
        a: PaneId,
        b: PaneId,
    },
    /// Gather the agents of the tabs of `pane`'s window into one grid tab (`Some(true)`), put
    /// them back in their tabs (`Some(false)`), or toggle. Needs [`CAP_AGENT_WALL`].
    AgentWall {
        pane: PaneId,
        on: Option<bool>,
    },
    /// Float `pane` above its tab's splits (`Some(true)`), dock it back into them
    /// (`Some(false)`), or toggle. Needs [`CAP_FLOATING`].
    Float {
        pane: PaneId,
        on: Option<bool>,
    },
    /// Show an existing pane floating above the splits of `target`'s tab (or the focused
    /// one's). Needs [`CAP_FLOATING_NEW`].
    OpenFloating {
        pane: PaneId,
        target: Option<PaneId>,
        /// Keep the focus, the selected tab and the app where they are.
        background: bool,
    },
    // Postcard encodes a variant by its index: new variants go last, so older peers still
    // decode the ones before them.
    /// [`UiCommand::OpenFloating`] at `place`. With [`FloatPlace::Cells`], on the anchor's tab
    /// (`target` is then the anchor or a pane of its tab). Needs [`CAP_FLOATING_PLACE`].
    OpenFloatingAt {
        pane: PaneId,
        target: Option<PaneId>,
        place: FloatPlace,
        /// Keep the focus, the selected tab and the app where they are.
        background: bool,
    },
    /// Move and resize floating `pane` to `place`, floating it first if it is in the splits.
    /// Needs [`CAP_FLOATING_PLACE`].
    PlaceFloating {
        pane: PaneId,
        place: FloatPlace,
    },
    /// [`UiCommand::OpenFloating`] (at `place`, as [`UiCommand::OpenFloatingAt`]), minimized to
    /// a chip from the start: it never takes the focus, nor brings the app forward. Needs
    /// [`CAP_FLOATING_MINIMIZE`].
    OpenFloatingMinimized {
        pane: PaneId,
        target: Option<PaneId>,
        place: Option<FloatPlace>,
    },
    /// Minimize floating `pane` to a chip (`true`, floating it first if it is in the splits),
    /// or bring it back (`false`), at `place` when given. Neither focuses it. Needs
    /// [`CAP_FLOATING_MINIMIZE`].
    MinimizeFloating {
        pane: PaneId,
        minimized: bool,
        place: Option<FloatPlace>,
    },
    /// Show (`Some(true)`), hide (`Some(false)`), or toggle (`None`) the todo inspector drawer,
    /// optionally targeting `pane` and/or a specific `list` (e.g. a shared named list). Needs
    /// [`CAP_TODO`].
    TodoInspector {
        pane: Option<PaneId>,
        list: Option<TodoListKey>,
        open: Option<bool>,
    },
    /// Open or focus a native `WKWebView` browser preview surface. Needs [`CAP_BROWSER`].
    BrowserOpen {
        id: String,
        url: String,
        target: Option<PaneId>,
        split: Option<SplitDir>,
        float: bool,
        place: Option<FloatPlace>,
        minimized: bool,
        background: bool,
        host: Option<String>,
        pane: Option<PaneId>,
    },
    /// Navigate an existing browser preview surface to `url` (`http`/`https` only). Needs [`CAP_BROWSER`].
    BrowserNavigate {
        id: String,
        url: String,
    },
    /// Close a browser preview surface. Needs [`CAP_BROWSER`].
    BrowserClose {
        id: String,
    },
    /// Move `pane` out of its current split tab into a new tab next to `target`'s tab (or the
    /// current regular window), keeping the running process. Needs [`CAP_NVIM_LAYOUT`].
    MoveToNewTab {
        pane: PaneId,
        target: Option<PaneId>,
        background: bool,
    },
    /// Adjust `pane`'s enclosing split divider along `dir`'s axis. Needs [`CAP_NVIM_LAYOUT`].
    ResizeSplit {
        pane: PaneId,
        dir: SplitDir,
        delta_cells: i16,
        target_cells: Option<u16>,
    },
    /// Move `pane` to the outer `dir` edge of its tab. Needs [`CAP_NVIM_LAYOUT`].
    MovePaneToEdge {
        pane: PaneId,
        dir: SplitDir,
    },
}

/// Where a floating pane goes.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
pub enum FloatPlace {
    /// `[x, y, width, height]` as fractions of the tab's area, from its top left corner (as
    /// [`FloatingPane::frame`]).
    Fraction([f64; 4]),
    /// The card whose terminal is `cols` (at least 2) by `rows` cells, its first cell `col`
    /// cells right of and `row` cells below the first cell of `anchor`; the card goes on
    /// `anchor`'s tab. Either may be negative or past the anchor's edge; the app keeps the card
    /// inside the tab, and keeps its size in cells when the tab is resized.
    Cells {
        anchor: PaneId,
        col: i32,
        row: i32,
        cols: u16,
        rows: u16,
    },
}

impl FloatPlace {
    pub fn anchor(&self) -> Option<PaneId> {
        match self {
            FloatPlace::Cells { anchor, .. } => Some(*anchor),
            FloatPlace::Fraction(_) => None,
        }
    }
}

impl UiCommand {
    /// The existing panes a [`CAP_UI_LAYOUT`] command changes: a UI showing one of them must
    /// know the command.
    pub fn layout_panes(&self) -> Vec<PaneId> {
        match self {
            UiCommand::Open { target, .. } | UiCommand::OpenFloating { target, .. } => {
                target.iter().copied().collect()
            }
            UiCommand::OpenFloatingAt { target, place, .. } => {
                target.iter().copied().chain(place.anchor()).collect()
            }
            UiCommand::PlaceFloating { pane, place } => {
                std::iter::once(*pane).chain(place.anchor()).collect()
            }
            UiCommand::OpenFloatingMinimized { target, place, .. } => target
                .iter()
                .copied()
                .chain(place.and_then(|p| p.anchor()))
                .collect(),
            UiCommand::MinimizeFloating { pane, place, .. } => std::iter::once(*pane)
                .chain(place.and_then(|p| p.anchor()))
                .collect(),
            UiCommand::Zoom { pane, .. } => vec![*pane],
            UiCommand::MovePane { pane, target, .. } => vec![*pane, *target],
            UiCommand::SwapPanes { a, b } => vec![*a, *b],
            UiCommand::AgentWall { pane, .. } => vec![*pane],
            UiCommand::Float { pane, .. } => vec![*pane],
            UiCommand::TodoInspector { pane, .. } => pane.iter().copied().collect(),
            UiCommand::BrowserOpen { target, pane, .. } => {
                [target, pane].into_iter().flatten().copied().collect()
            }
            UiCommand::MoveToNewTab { pane, target, .. } => {
                std::iter::once(*pane).chain(*target).collect()
            }
            UiCommand::ResizeSplit { pane, .. } | UiCommand::MovePaneToEdge { pane, .. } => {
                vec![*pane]
            }
            _ => Vec::new(),
        }
    }

    /// Only UIs with [`CAP_UI_LAYOUT`] carry it out.
    pub fn needs_ui_layout(&self) -> bool {
        matches!(
            self,
            UiCommand::Open { .. }
                | UiCommand::Zoom { .. }
                | UiCommand::MovePane { .. }
                | UiCommand::SwapPanes { .. }
                | UiCommand::AgentWall { .. }
                | UiCommand::Float { .. }
                | UiCommand::OpenFloating { .. }
                | UiCommand::OpenFloatingAt { .. }
                | UiCommand::PlaceFloating { .. }
                | UiCommand::OpenFloatingMinimized { .. }
                | UiCommand::MinimizeFloating { .. }
                | UiCommand::TodoInspector { .. }
                | UiCommand::BrowserOpen { .. }
                | UiCommand::BrowserNavigate { .. }
                | UiCommand::BrowserClose { .. }
                | UiCommand::MoveToNewTab { .. }
                | UiCommand::ResizeSplit { .. }
                | UiCommand::MovePaneToEdge { .. }
        )
    }

    /// Only UIs with [`CAP_NVIM_LAYOUT`] carry it out.
    pub fn needs_nvim_layout(&self) -> bool {
        matches!(
            self,
            UiCommand::MoveToNewTab { .. }
                | UiCommand::ResizeSplit { .. }
                | UiCommand::MovePaneToEdge { .. }
        )
    }

    /// Only UIs with [`CAP_BROWSER`] carry it out.
    pub fn needs_browser(&self) -> bool {
        matches!(
            self,
            UiCommand::BrowserOpen { .. }
                | UiCommand::BrowserNavigate { .. }
                | UiCommand::BrowserClose { .. }
        )
    }

    /// Only UIs with [`CAP_TODO`] carry it out.
    pub fn needs_todo(&self) -> bool {
        matches!(self, UiCommand::TodoInspector { .. })
    }

    /// Only UIs with [`CAP_AGENT_WALL`] carry it out.
    pub fn needs_agent_wall(&self) -> bool {
        matches!(self, UiCommand::AgentWall { .. })
    }

    /// Only UIs with [`CAP_FLOATING`] carry it out.
    pub fn needs_floating(&self) -> bool {
        matches!(self, UiCommand::Float { .. })
    }

    /// Only UIs with [`CAP_FLOATING_NEW`] carry it out.
    pub fn needs_floating_new(&self) -> bool {
        matches!(self, UiCommand::OpenFloating { .. })
    }

    /// Only UIs with [`CAP_FLOATING_PLACE`] carry it out.
    pub fn needs_floating_place(&self) -> bool {
        matches!(
            self,
            UiCommand::OpenFloatingAt { .. } | UiCommand::PlaceFloating { .. }
        )
    }

    /// Only UIs with [`CAP_FLOATING_MINIMIZE`] carry it out.
    pub fn needs_floating_minimize(&self) -> bool {
        matches!(
            self,
            UiCommand::OpenFloatingMinimized { .. } | UiCommand::MinimizeFloating { .. }
        )
    }
}

impl Frame {
    pub fn empty(pane: PaneId) -> Self {
        Frame {
            pane,
            ..Default::default()
        }
    }
}

/// Encode a request envelope as JSON (used by the CLI's `--json` mode and in tests).
pub fn to_json<T: Serialize>(v: &T) -> String {
    serde_json::to_string(v).expect("serializable")
}

/// Result of an agent prompt operation.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum AgentPromptOutcome {
    Submitted,
    Completed,
    NeedsInput,
    Timeout,
    Exited,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn activity_keeps_the_original_agent_wire_format() {
        let mut state: AgentState = serde_json::from_str(
            r#"{"name":"Agent","kind":"test","status":"Working","session_id":null,"message":null}"#,
        )
        .unwrap();
        assert_eq!(state.updated_at_ms, None);
        state.updated_at_ms = Some(1_800_000_000_123);
        state.status_since_ms = Some(1_800_000_000_000);
        // The original fields, followed by another field to detect shifted bytes.
        let old = (
            "Agent",
            "test",
            AgentStatus::Working,
            None::<String>,
            None::<String>,
            None::<u64>,
            0u64,
            false,
            None::<String>,
            None::<u64>,
        );
        let bytes = postcard::to_allocvec(&(state.clone(), 42u64)).unwrap();
        assert_eq!(bytes, postcard::to_allocvec(&(old, 42u64)).unwrap());
        let (decoded, tail): (AgentState, u64) = postcard::from_bytes(&bytes).unwrap();
        assert_eq!(decoded.updated_at_ms, None);
        assert_eq!(decoded.status_since_ms, None);
        assert_eq!(decoded.status, state.status);
        assert_eq!(tail, 42);

        let activity = PaneActivity::from(PaneInfo {
            id: 7,
            agent: Some(state),
            ..Default::default()
        });
        let message = ServerMessage::Event(Event::PaneActivity(activity));
        let bytes = postcard::to_allocvec(&message).unwrap();
        let ServerMessage::Event(Event::PaneActivity(decoded)) =
            codec::decode_message(&bytes).unwrap()
        else {
            panic!("expected activity");
        };
        assert_eq!(decoded.info.id, 7);
        assert_eq!(decoded.updated_at_ms, Some(1_800_000_000_123));
        let json = serde_json::to_value(decoded).unwrap();
        assert_eq!(json["updated_at_ms"], 1_800_000_000_123u64);
        assert_eq!(json["info"]["agent"]["status"], "Working");
    }

    #[test]
    fn own_panes_json() {
        let req: Request =
            serde_json::from_str(r#"{"OwnPanes":{"panes":[3,4],"mode":"Take"}}"#).expect("decodes");
        assert!(
            matches!(&req, Request::OwnPanes { panes, mode: OwnMode::Take } if panes == &[3, 4])
        );
        assert_eq!(
            to_json(&req),
            r#"{"OwnPanes":{"panes":[3,4],"mode":"Take"}}"#
        );

        let req: Request = serde_json::from_str(r#"{"OwnPanes":{"panes":[7],"mode":"Request"}}"#)
            .expect("decodes");
        assert!(
            matches!(&req, Request::OwnPanes { panes, mode: OwnMode::Request } if panes == &[7])
        );
        assert_eq!(
            to_json(&req),
            r#"{"OwnPanes":{"panes":[7],"mode":"Request"}}"#
        );

        let req: Request = serde_json::from_str(r#"{"OwnPanes":{"panes":[5]}}"#).expect("decodes");
        assert!(matches!(&req, Request::OwnPanes { panes, mode: OwnMode::Take } if panes == &[5]));
    }

    #[test]
    fn disown_panes_json() {
        let req: Request =
            serde_json::from_str(r#"{"DisownPanes":{"panes":[]}}"#).expect("decodes");
        assert!(matches!(&req, Request::DisownPanes { panes } if panes.is_empty()));
        assert_eq!(to_json(&req), r#"{"DisownPanes":{"panes":[]}}"#);

        let req: Request = serde_json::from_str(r#"{"DisownPanes":{}}"#).expect("decodes");
        assert!(matches!(&req, Request::DisownPanes { panes } if panes.is_empty()));

        let req: Request =
            serde_json::from_str(r#"{"DisownPanes":{"panes":[2,9]}}"#).expect("decodes");
        assert!(matches!(&req, Request::DisownPanes { panes } if panes == &[2, 9]));
    }

    #[test]
    fn size_owner_json() {
        let ev = Event::SizeOwner {
            pane: 3,
            yours: false,
        };
        assert_eq!(to_json(&ev), r#"{"SizeOwner":{"pane":3,"yours":false}}"#);
        let ev: Event =
            serde_json::from_str(r#"{"SizeOwner":{"pane":3,"yours":true}}"#).expect("decodes");
        assert!(matches!(
            ev,
            Event::SizeOwner {
                pane: 3,
                yours: true
            }
        ));
    }

    #[test]
    fn pane_owner_postcard() {
        let env = Envelope {
            id: 1,
            request: Request::OwnPanes {
                panes: vec![3, 4],
                mode: OwnMode::Request,
            },
        };
        let bytes = postcard::to_allocvec(&env).expect("encodes");
        let back: Envelope = postcard::from_bytes(&bytes).expect("decodes");
        assert!(matches!(
            back.request,
            Request::OwnPanes { panes, mode: OwnMode::Request } if panes == [3, 4]
        ));
        let msg = ServerMessage::Event(Event::SizeOwner {
            pane: 3,
            yours: true,
        });
        let bytes = postcard::to_allocvec(&msg).expect("encodes");
        let back: ServerMessage = postcard::from_bytes(&bytes).expect("decodes");
        assert!(matches!(
            back,
            ServerMessage::Event(Event::SizeOwner {
                pane: 3,
                yours: true
            })
        ));
    }

    #[test]
    fn pending_prompt_postcard_and_json() {
        let req = Request::GetPendingPrompt { pane: 7 };
        assert_eq!(to_json(&req), r#"{"GetPendingPrompt":{"pane":7}}"#);
        let env = Envelope { id: 9, request: req };
        let bytes = postcard::to_allocvec(&env).expect("encodes");
        let back: Envelope = postcard::from_bytes(&bytes).expect("decodes");
        assert!(matches!(
            back.request,
            Request::GetPendingPrompt { pane: 7 }
        ));

        let prompt = PendingPrompt {
            pane: 7,
            prompt: 42,
            title: "Claude Code".into(),
            body: "Bash: rm -rf /tmp/foo".into(),
            request: Some("Bash: rm -rf /tmp/foo".into()),
        };
        let msg = ServerMessage::Response {
            id: 9,
            result: Ok(Response::PendingPrompt(Some(prompt.clone()))),
        };
        let bytes = postcard::to_allocvec(&msg).expect("encodes");
        let back: ServerMessage = postcard::from_bytes(&bytes).expect("decodes");
        assert!(matches!(
            back,
            ServerMessage::Response {
                id: 9,
                result: Ok(Response::PendingPrompt(Some(p)))
            } if p == prompt
        ));

        let ev = ServerMessage::Event(Event::NotifyPrompt {
            pane: 7,
            title: "Claude Code".into(),
            body: "needs permission".into(),
            permission: Some(42),
            sound: Some("Glass".into()),
            request: Some("Bash: git status".into()),
        });
        let bytes = postcard::to_allocvec(&ev).expect("encodes");
        let back: ServerMessage = postcard::from_bytes(&bytes).expect("decodes");
        assert!(matches!(
            back,
            ServerMessage::Event(Event::NotifyPrompt {
                pane: 7,
                permission: Some(42),
                request: Some(r),
                ..
            }) if r == "Bash: git status"
        ));

        // Existing Event::Notify wire encoding must remain byte-for-byte identical to the base
        // protocol so older clients decode notices without breakage.
        const EXPECTED_LEGACY_NOTIFY: &[u8] = &[
            1,  // ServerMessage::Event
            7,  // Event::Notify
            7,  // pane = 7
            11, b'C', b'l', b'a', b'u', b'd', b'e', b' ', b'C', b'o', b'd', b'e',
            16, b'n', b'e', b'e', b'd', b's', b' ', b'p', b'e', b'r', b'm', b'i', b's', b's', b'i',
            b'o', b'n',
            1, 42, // permission = Some(42)
            1, 5, b'G', b'l', b'a', b's', b's', // sound = Some("Glass")
        ];
        let legacy = ServerMessage::Event(Event::Notify {
            pane: 7,
            title: "Claude Code".into(),
            body: "needs permission".into(),
            permission: Some(42),
            sound: Some("Glass".into()),
        });
        let bytes = postcard::to_allocvec(&legacy).expect("encodes");
        assert_eq!(bytes.as_slice(), EXPECTED_LEGACY_NOTIFY);
        let back: ServerMessage = postcard::from_bytes(EXPECTED_LEGACY_NOTIFY).expect("decodes");
        assert!(matches!(
            back,
            ServerMessage::Event(Event::Notify {
                pane: 7,
                ref title,
                ref body,
                permission: Some(42),
                sound: Some(ref s),
            }) if title == "Claude Code" && body == "needs permission" && s == "Glass"
        ));
    }

    #[test]
    fn git_diff_and_agent_stream_postcard_and_json() {
        let req = Request::GitDiff { pane: 4 };
        assert_eq!(to_json(&req), r#"{"GitDiff":{"pane":4}}"#);
        let bytes = postcard::to_allocvec(&Envelope { id: 1, request: req }).expect("encodes");
        let back: Envelope = postcard::from_bytes(&bytes).expect("decodes");
        assert!(matches!(back.request, Request::GitDiff { pane: 4 }));

        let diff = GitDiff {
            root: "/repo".into(),
            branch: "main".into(),
            files: vec![
                GitDiffFile {
                    path: "src/lib.rs".into(),
                    old_path: None,
                    status: GitFileStatus::Modified,
                    added: 3,
                    removed: 1,
                    patch: "@@ -1 +1 @@\n-old\n+new\n".into(),
                    binary: false,
                    truncated: false,
                },
                GitDiffFile {
                    path: "src/conflict.rs".into(),
                    old_path: None,
                    status: GitFileStatus::Unmerged,
                    added: 0,
                    removed: 0,
                    patch: String::new(),
                    binary: false,
                    truncated: false,
                },
                GitDiffFile {
                    path: "src/other.rs".into(),
                    old_path: None,
                    status: GitFileStatus::Other,
                    added: 0,
                    removed: 0,
                    patch: String::new(),
                    binary: false,
                    truncated: false,
                },
            ],
            truncated: false,
        };
        assert!(to_json(&diff).contains(r#""status":"unmerged""#));
        assert!(to_json(&diff).contains(r#""status":"other""#));
        let msg = ServerMessage::Response {
            id: 1,
            result: Ok(Response::GitDiff(diff.clone())),
        };
        let bytes = postcard::to_allocvec(&msg).expect("encodes");
        let back: ServerMessage = postcard::from_bytes(&bytes).expect("decodes");
        assert!(matches!(
            back,
            ServerMessage::Response {
                id: 1,
                result: Ok(Response::GitDiff(d))
            } if d == diff
        ));

        let sub: Request = serde_json::from_str(r#"{"SubscribeAgent":{"pane":9,"limit":50}}"#)
            .expect("decodes json");
        assert!(matches!(
            sub,
            Request::SubscribeAgent {
                pane: 9,
                limit: Some(50)
            }
        ));
        let sub_default: Request =
            serde_json::from_str(r#"{"SubscribeAgent":{"pane":9}}"#).expect("decodes default");
        assert!(matches!(
            sub_default,
            Request::SubscribeAgent {
                pane: 9,
                limit: None
            }
        ));

        let page: Request =
            serde_json::from_str(r#"{"AgentStreamPage":{"pane":9,"before_seq":40,"limit":25}}"#)
                .expect("decodes page");
        let bytes = postcard::to_allocvec(&Envelope { id: 2, request: page }).expect("encodes");
        let back: Envelope = postcard::from_bytes(&bytes).expect("decodes");
        assert!(matches!(
            back.request,
            Request::AgentStreamPage {
                pane: 9,
                before_seq: Some(40),
                limit: Some(25)
            }
        ));

        let item = AgentItem {
            seq: 12,
            timestamp_ms: Some(1_700_000_000_000),
            kind: AgentItemKind::ToolCall {
                call_id: "call_1".into(),
                name: "Edit".into(),
                summary: "src/lib.rs".into(),
                detail: Some("-a\n+b".into()),
                is_diff: true,
            },
        };
        let other_item = AgentItem {
            seq: 13,
            timestamp_ms: None,
            kind: AgentItemKind::Other {
                label: "Plan".into(),
                text: "Step 1".into(),
            },
        };
        let snap = AgentStreamSnapshot {
            pane: 9,
            supported: true,
            agent_kind: Some("claude".into()),
            session_id: Some("sess-1".into()),
            items: vec![item.clone(), other_item],
            has_more: true,
            total_items: 20,
        };
        let msg = ServerMessage::Response {
            id: 2,
            result: Ok(Response::AgentStream(snap.clone())),
        };
        let bytes = postcard::to_allocvec(&msg).expect("encodes");
        let back: ServerMessage = postcard::from_bytes(&bytes).expect("decodes");
        assert!(matches!(
            back,
            ServerMessage::Response {
                id: 2,
                result: Ok(Response::AgentStream(s))
            } if s == snap
        ));

        let delta = AgentStreamDelta {
            pane: 9,
            supported: true,
            agent_kind: Some("claude".into()),
            session_id: Some("sess-1".into()),
            reset: false,
            items: vec![item],
            has_more: false,
            total_items: 21,
        };
        let ev = ServerMessage::Event(Event::AgentStream(delta.clone()));
        let bytes = postcard::to_allocvec(&ev).expect("encodes");
        let back: ServerMessage = postcard::from_bytes(&bytes).expect("decodes");
        assert!(matches!(
            back,
            ServerMessage::Event(Event::AgentStream(d)) if d == delta
        ));
    }

    #[test]
    fn layout_sync_and_ui_window_roundtrips() {
        assert!(!CAPABILITIES.contains(&CAP_PASSIVE_UI));
        assert!(CAPABILITIES.contains(&CAP_UI_WINDOW));
        assert!(CAPABILITIES.contains(&CAP_LAYOUT_SYNC));

        let reqs = [
            Request::SetUiWindow { open: false },
            Request::GetLayoutVersioned,
            Request::SetLayoutIfMatch {
                json: r#"{"windows":[]}"#.into(),
                expected_rev: 7,
            },
        ];
        for (i, req) in reqs.iter().enumerate() {
            let json = serde_json::to_string(req).unwrap();
            let parsed: Request = serde_json::from_str(&json).unwrap();
            let bytes = postcard::to_allocvec(&Envelope {
                id: i as u64 + 1,
                request: parsed,
            })
            .unwrap();
            let back: Envelope = postcard::from_bytes(&bytes).unwrap();
            assert_eq!(serde_json::to_string(&back.request).unwrap(), json);
        }

        let resps = [
            Response::LayoutVersioned {
                json: Some(r#"{"windows":[]}"#.into()),
                rev: 4,
            },
            Response::LayoutVersioned { json: None, rev: 0 },
            Response::LayoutUpdate {
                applied: true,
                rev: 5,
                json: None,
            },
            Response::LayoutUpdate {
                applied: false,
                rev: 6,
                json: Some(r#"{"windows":[]}"#.into()),
            },
        ];
        for (i, resp) in resps.iter().enumerate() {
            let json = serde_json::to_string(resp).unwrap();
            let parsed: Response = serde_json::from_str(&json).unwrap();
            let bytes = postcard::to_allocvec(&ServerMessage::Response {
                id: i as u64 + 1,
                result: Ok(parsed),
            })
            .unwrap();
            let ServerMessage::Response {
                result: Ok(back), ..
            } = postcard::from_bytes(&bytes).unwrap()
            else {
                panic!("expected response");
            };
            assert_eq!(serde_json::to_string(&back).unwrap(), json);
        }
    }

    #[test]
    fn git_diff_scopes_and_commits_postcard_and_json() {
        assert_eq!(CAP_GIT_DIFF_SCOPES, "git-diff-scopes");
        assert!(CAPABILITIES.contains(&CAP_GIT_DIFF_SCOPES));

        let reqs = [
            (
                Request::GitDiffScoped {
                    pane: 4,
                    scope: GitDiffScope::Working,
                },
                r#"{"GitDiffScoped":{"pane":4,"scope":"working"}}"#,
            ),
            (
                Request::GitDiffScoped {
                    pane: 4,
                    scope: GitDiffScope::Staged,
                },
                r#"{"GitDiffScoped":{"pane":4,"scope":"staged"}}"#,
            ),
            (
                Request::GitDiffScoped {
                    pane: 4,
                    scope: GitDiffScope::Unstaged,
                },
                r#"{"GitDiffScoped":{"pane":4,"scope":"unstaged"}}"#,
            ),
            (
                Request::GitDiffScoped {
                    pane: 4,
                    scope: GitDiffScope::Commit { rev: None },
                },
                r#"{"GitDiffScoped":{"pane":4,"scope":{"commit":{"rev":null}}}}"#,
            ),
            (
                Request::GitDiffScoped {
                    pane: 4,
                    scope: GitDiffScope::Commit {
                        rev: Some("HEAD~1".into()),
                    },
                },
                r#"{"GitDiffScoped":{"pane":4,"scope":{"commit":{"rev":"HEAD~1"}}}}"#,
            ),
            (
                Request::GitCommits {
                    pane: 4,
                    limit: Some(15),
                },
                r#"{"GitCommits":{"pane":4,"limit":15}}"#,
            ),
        ];

        for (i, (req, expected_json)) in reqs.iter().enumerate() {
            assert_eq!(to_json(req), *expected_json);
            let parsed: Request = serde_json::from_str(expected_json).expect("decodes json");
            let bytes = postcard::to_allocvec(&Envelope {
                id: i as u64 + 1,
                request: parsed,
            })
            .expect("encodes");
            let back: Envelope = postcard::from_bytes(&bytes).expect("decodes");
            assert_eq!(to_json(&back.request), *expected_json);
        }

        // Default fields in JSON decode cleanly.
        let commit_default: Request =
            serde_json::from_str(r#"{"GitDiffScoped":{"pane":4,"scope":{"commit":{}}}}"#)
                .expect("decodes commit default");
        assert!(matches!(
            commit_default,
            Request::GitDiffScoped {
                pane: 4,
                scope: GitDiffScope::Commit { rev: None }
            }
        ));
        let commits_default: Request =
            serde_json::from_str(r#"{"GitCommits":{"pane":4}}"#).expect("decodes commits default");
        assert!(matches!(
            commits_default,
            Request::GitCommits {
                pane: 4,
                limit: None
            }
        ));

        let resp = ServerMessage::Response {
            id: 7,
            result: Ok(Response::GitCommits(vec![GitCommitInfo {
                oid: "0123456789abcdef0123456789abcdef01234567".into(),
                short_oid: "0123456".into(),
                summary: "feat: initial".into(),
                author: "Author".into(),
                timestamp: 1_700_000_000,
            }])),
        };
        let bytes = postcard::to_allocvec(&resp).expect("encodes");
        let back: ServerMessage = postcard::from_bytes(&bytes).expect("decodes");
        assert_eq!(to_json(&back), to_json(&resp));
    }

    #[test]
    fn pane_titles_postcard_and_json() {
        assert_eq!(CAP_PANE_TITLES, "pane-titles");
        assert!(!CAPABILITIES.contains(&CAP_PANE_TITLES));

        let info = PaneInfo {
            id: 12,
            title: "Fix login bug".into(),
            cwd: Some("/src/app".into()),
            alive: true,
            agent: Some(AgentState {
                updated_at_ms: Some(1_700_000_000_500),
                status_since_ms: None,
                name: "Claude Code".into(),
                kind: "claude".into(),
                status: AgentStatus::Working,
                session_id: None,
                message: None,
                turn_ms: None,
                turns: 1,
                hooked: true,
                permission: None,
                topic: Some("Fix login bug".into()),
            }),
            ..Default::default()
        };
        let pt = PaneTitles::from_info(info, Some("◐ Claude Code".into()));
        assert_eq!(pt.updated_at_ms, Some(1_700_000_000_500));
        assert_eq!(pt.shell_title.as_deref(), Some("◐ Claude Code"));

        let ev = ServerMessage::Event(Event::PaneTitles(pt.clone()));
        let bytes = postcard::to_allocvec(&ev).expect("encodes");
        let back: ServerMessage = postcard::from_bytes(&bytes).expect("decodes");
        assert_eq!(to_json(&back), to_json(&ev));

        let r1 = ServerMessage::Response {
            id: 1,
            result: Ok(Response::PaneTitles(pt.clone())),
        };
        let b1 = postcard::to_allocvec(&r1).expect("encodes");
        let d1: ServerMessage = postcard::from_bytes(&b1).expect("decodes");
        assert_eq!(to_json(&d1), to_json(&r1));

        let r2 = ServerMessage::Response {
            id: 2,
            result: Ok(Response::PanesWithTitles(vec![pt])),
        };
        let b2 = postcard::to_allocvec(&r2).expect("encodes");
        let d2: ServerMessage = postcard::from_bytes(&b2).expect("decodes");
        assert_eq!(to_json(&d2), to_json(&r2));
    }

    #[test]
    fn permission_actions_and_interrupt_postcard_and_json() {
        assert_eq!(CAP_PERMISSION_ACTIONS, "permission-actions");
        assert_eq!(CAP_AGENT_INTERRUPT, "agent-interrupt");
        assert!(CAPABILITIES.contains(&CAP_PERMISSION_ACTIONS));
        assert!(CAPABILITIES.contains(&CAP_AGENT_INTERRUPT));

        assert_eq!(
            sanitize_denial_reason("  line1\r\nline2\nline3\r ").unwrap(),
            "line1 line2 line3"
        );
        assert_eq!(sanitize_denial_reason("\u{00A0}"), Err("invalid denial reason"));
        assert_eq!(
            sanitize_denial_reason(&"a".repeat(MAX_DENIAL_REASON_BYTES + 1)),
            Err("denial reason is too long")
        );
        assert_eq!(validate_commit_ref("  HEAD~1  "), Ok(Some("HEAD~1".into())));
        assert_eq!(validate_commit_ref("  \u{00A0}  "), Ok(None));
        assert_eq!(validate_commit_ref("--flag"), Err("Invalid commit reference."));
        assert_eq!(validate_commit_ref("main..feat"), Err("Invalid commit reference."));
        assert_eq!(validate_commit_ref("HEAD\u{0080}"), Err("Invalid commit reference."));
        assert_eq!(validate_commit_ref("HEAD\u{00A0}1"), Err("Invalid commit reference."));
        assert_eq!(
            validate_commit_ref(&"é".repeat(129)),
            Err("Invalid commit reference.")
        );
        assert_eq!(
            validate_commit_ref(&"a".repeat(MAX_COMMIT_REF_BYTES)),
            Ok(Some("a".repeat(MAX_COMMIT_REF_BYTES)))
        );

        let reqs = [
            (
                Request::AnswerPermissionWith {
                    pane: 7,
                    prompt: 42,
                    action: PermissionAction::AllowOnce,
                },
                r#"{"AnswerPermissionWith":{"pane":7,"prompt":42,"action":"AllowOnce"}}"#,
            ),
            (
                Request::AnswerPermissionWith {
                    pane: 7,
                    prompt: 42,
                    action: PermissionAction::AllowForSession,
                },
                r#"{"AnswerPermissionWith":{"pane":7,"prompt":42,"action":"AllowForSession"}}"#,
            ),
            (
                Request::AnswerPermissionWith {
                    pane: 7,
                    prompt: 42,
                    action: PermissionAction::Deny,
                },
                r#"{"AnswerPermissionWith":{"pane":7,"prompt":42,"action":"Deny"}}"#,
            ),
            (
                Request::AnswerPermissionWith {
                    pane: 7,
                    prompt: 42,
                    action: PermissionAction::DenyWithReason {
                        reason: "use rg".into(),
                    },
                },
                r#"{"AnswerPermissionWith":{"pane":7,"prompt":42,"action":{"DenyWithReason":{"reason":"use rg"}}}}"#,
            ),
            (
                Request::InterruptAgent { pane: 7 },
                r#"{"InterruptAgent":{"pane":7}}"#,
            ),
        ];

        for (i, (req, expected_json)) in reqs.iter().enumerate() {
            assert_eq!(to_json(req), *expected_json);
            let parsed: Request = serde_json::from_str(expected_json).expect("decodes json");
            let bytes = postcard::to_allocvec(&Envelope {
                id: i as u64 + 1,
                request: parsed,
            })
            .expect("encodes");
            let back: Envelope = postcard::from_bytes(&bytes).expect("decodes");
            assert_eq!(to_json(&back.request), *expected_json);
        }
    }

    #[test]
    fn idempotency_and_event_dropped_postcard_and_json() {
        assert_eq!(CAP_IDEMPOTENCY, "idempotency");
        assert!(CAPABILITIES.contains(&CAP_IDEMPOTENCY));

        // Legacy CreatePane wire layout stays frozen (variant index 1, 8 fields).
        let legacy_req = Request::CreatePane(CreatePane::default());
        let legacy_bytes = postcard::to_allocvec(&legacy_req).expect("encodes");
        assert_eq!(legacy_bytes[0], 1);
        let decoded_legacy: Request = postcard::from_bytes(&legacy_bytes).expect("decodes");
        assert!(matches!(decoded_legacy, Request::CreatePane(_)));

        // CreatePaneIdempotent appends after TodoClear (104) at index 105.
        assert_eq!(
            postcard::to_allocvec(&Request::TodoClear {
                list: TodoListKey::Pane(1)
            })
            .unwrap()[0],
            104
        );
        let req_with_key = Request::CreatePaneIdempotent {
            pane: CreatePane {
                cwd: Some("/tmp".into()),
                hold: true,
                ..Default::default()
            },
            idempotency_key: Some("req-abc-123".into()),
        };
        let bytes = postcard::to_allocvec(&Envelope {
            id: 42,
            request: req_with_key,
        })
        .expect("encodes");
        assert_eq!(bytes[1], 105);
        let back: Envelope = postcard::from_bytes(&bytes).expect("decodes");
        assert!(matches!(
            back.request,
            Request::CreatePaneIdempotent {
                ref pane,
                idempotency_key: Some(ref k),
            } if pane.cwd.as_deref() == Some("/tmp") && pane.hold && k == "req-abc-123"
        ));

        // JSON compatibility: omitted idempotency_key defaults to None.
        let json_omitted: Request = serde_json::from_str(
            r#"{"CreatePaneIdempotent":{"pane":{"command":null,"cwd":"/tmp","env":[],"size":{"cols":80,"rows":24,"cell_width":8,"cell_height":16},"agent_preset":null,"inherit_cwd_from":null,"hold":false,"fork_from":null}}}"#,
        )
        .expect("decodes omitted key");
        assert!(matches!(
            json_omitted,
            Request::CreatePaneIdempotent {
                idempotency_key: None,
                ..
            }
        ));
        let bin_omitted = postcard::to_allocvec(&json_omitted).expect("encodes");
        let bin_back: Request = postcard::from_bytes(&bin_omitted).expect("decodes");
        assert!(matches!(
            bin_back,
            Request::CreatePaneIdempotent {
                idempotency_key: None,
                ..
            }
        ));

        // Event::TodoChanged remains index 28; Event::EventDropped appends at index 29.
        assert_eq!(
            postcard::to_allocvec(&Event::TodoChanged {
                list: TodoListKey::Pane(1),
                state: None,
            })
            .unwrap()[0],
            28
        );
        let ev = ServerMessage::Event(Event::EventDropped { count: 17 });
        let ev_bytes = postcard::to_allocvec(&ev).expect("encodes");
        assert_eq!(ev_bytes[1], 29);
        let ev_back: ServerMessage = postcard::from_bytes(&ev_bytes).expect("decodes");
        assert!(matches!(
            ev_back,
            ServerMessage::Event(Event::EventDropped { count: 17 })
        ));
        let ev_json = serde_json::to_string(&ev).expect("json");
        assert_eq!(ev_json, r#"{"Event":{"EventDropped":{"count":17}}}"#);
        let ev_json_back: ServerMessage = serde_json::from_str(&ev_json).expect("decodes json");
        assert!(matches!(
            ev_json_back,
            ServerMessage::Event(Event::EventDropped { count: 17 })
        ));
    }

    #[test]
    fn idempotency_key_validation() {
        assert!(validate_idempotency_key("abc-123_XYZ").is_ok());
        assert!(validate_idempotency_key(&"x".repeat(128)).is_ok());
        assert!(validate_idempotency_key("").is_err());
        assert!(validate_idempotency_key("   \t ").is_err());
        assert!(validate_idempotency_key(&"x".repeat(129)).is_err());
        assert!(validate_idempotency_key("bad\nkey").is_err());
        assert!(validate_idempotency_key("bad\rkey").is_err());
        assert!(validate_idempotency_key("bad\0key").is_err());
        assert!(validate_idempotency_key("bad\x1bkey").is_err());
        assert!(validate_idempotency_key("bad\u{2028}key").is_err());
    }

    #[test]
    fn undo_close_postcard_index_and_json() {
        assert_eq!(CAP_UNDO_CLOSE, "undo_close");
        assert!(CAPABILITIES.contains(&CAP_UNDO_CLOSE));
        assert_eq!(MAX_UNDOABLE_FOR_SECS, 600);
        assert_eq!(MAX_UNDO_GROUP_PANES, 32);

        // Request indices: CreatePaneIdempotent = 105, then ClosePaneUndoable = 106,
        // ClosePanesUndoable = 107, UndoClose = 108.
        assert_eq!(
            postcard::to_allocvec(&Request::CreatePaneIdempotent {
                pane: CreatePane::default(),
                idempotency_key: None,
            })
            .unwrap()[0],
            105
        );
        let reqs = [
            (
                106u8,
                Request::ClosePaneUndoable {
                    pane: 7,
                    undoable_for_secs: 60,
                },
                r#"{"ClosePaneUndoable":{"pane":7,"undoable_for_secs":60}}"#,
            ),
            (
                107u8,
                Request::ClosePanesUndoable {
                    panes: vec![7, 8, 9],
                    undoable_for_secs: 120,
                },
                r#"{"ClosePanesUndoable":{"panes":[7,8,9],"undoable_for_secs":120}}"#,
            ),
            (108u8, Request::UndoClose, r#""UndoClose""#),
        ];
        for (idx, req, expected_json) in reqs {
            assert_eq!(to_json(&req), expected_json);
            let parsed: Request = serde_json::from_str(expected_json).expect("decodes json");
            let env_bytes = postcard::to_allocvec(&Envelope {
                id: 99,
                request: parsed,
            })
            .expect("encodes");
            assert_eq!(env_bytes[1], idx);
            let back: Envelope = postcard::from_bytes(&env_bytes).expect("decodes");
            assert_eq!(to_json(&back.request), expected_json);
        }

        // Response::TodoMutated remains index 40; Response::UndoRestored appends at index 41.
        let todo_mut_idx = postcard::to_allocvec(&Response::TodoMutated {
            list: TodoList {
                list: TodoListKey::Pane(1),
                ..Default::default()
            },
            added_id: None,
        })
        .unwrap()[0];
        assert_eq!(todo_mut_idx, 40);
        let info = PaneInfo {
            id: 7,
            title: "zsh".into(),
            alive: true,
            ..Default::default()
        };
        let resp = ServerMessage::Response {
            id: 99,
            result: Ok(Response::UndoRestored {
                panes: vec![info.clone()],
            }),
        };
        let resp_bytes = postcard::to_allocvec(&resp).expect("encodes");
        let undo_idx = postcard::to_allocvec(&Response::UndoRestored { panes: vec![info] }).unwrap()[0];
        assert_eq!(undo_idx, 41);
        let resp_back: ServerMessage = postcard::from_bytes(&resp_bytes).expect("decodes");
        assert_eq!(to_json(&resp_back), to_json(&resp));
        let resp_json = serde_json::to_string(&resp).expect("json");
        let resp_json_back: ServerMessage = serde_json::from_str(&resp_json).expect("decodes json");
        assert_eq!(to_json(&resp_json_back), to_json(&resp));
    }

    #[test]
    fn program_resume_v2_postcard_index_and_json() {
        assert_eq!(CAP_PROGRAM_RESUME_V2, "program-resume-v2");
        assert!(CAPABILITIES.contains(&CAP_PROGRAM_RESUME_V2));

        // Request::UndoClose remains index 108; Request::ResumeRecordsV2 appends at 109.
        assert_eq!(postcard::to_allocvec(&Request::UndoClose).unwrap()[0], 108);
        let req_v2 = Request::ResumeRecordsV2 { pane: Some(3) };
        let req_v2_bytes = postcard::to_allocvec(&req_v2).unwrap();
        assert_eq!(req_v2_bytes[0], 109);
        assert!(matches!(
            postcard::from_bytes::<Request>(&req_v2_bytes).unwrap(),
            Request::ResumeRecordsV2 { pane: Some(3) }
        ));
        let req_json = r#"{"ResumeRecordsV2":{"pane":3}}"#;
        assert_eq!(to_json(&req_v2), req_json);

        // Response::UndoRestored remains index 41; Response::ResumeRecordsV2 appends at 42.
        assert_eq!(
            postcard::to_allocvec(&Response::UndoRestored { panes: Vec::new() }).unwrap()[0],
            41
        );

        // ResumeRecordInfo v1 layout stays frozen (exactly 11 fields, identical postcard bytes).
        #[derive(Serialize)]
        struct LegacyResumeRecordInfoV1 {
            pid: u32,
            process_name: String,
            argv: Vec<String>,
            cwd: Option<String>,
            cwd_from_report: bool,
            first_process: bool,
            reported_at: u64,
            chosen: bool,
            trusted: bool,
            rule: Option<String>,
            untrusted_reason: Option<String>,
        }
        let legacy = vec![PaneResumeRecords {
            pane: 1,
            records: vec![ResumeRecordInfo {
                pid: 42,
                process_name: "claude".into(),
                argv: vec!["claude".into(), "--resume".into(), "id1".into()],
                cwd: Some("/tmp".into()),
                cwd_from_report: false,
                first_process: false,
                reported_at: 1700000000,
                chosen: true,
                trusted: true,
                rule: Some("claude".into()),
                untrusted_reason: None,
            }],
        }];
        let legacy_shadow = vec![(
            1u64,
            vec![LegacyResumeRecordInfoV1 {
                pid: 42,
                process_name: "claude".into(),
                argv: vec!["claude".into(), "--resume".into(), "id1".into()],
                cwd: Some("/tmp".into()),
                cwd_from_report: false,
                first_process: false,
                reported_at: 1700000000,
                chosen: true,
                trusted: true,
                rule: Some("claude".into()),
                untrusted_reason: None,
            }],
        )];
        let v1_bytes = postcard::to_allocvec(&Response::ResumeRecords(legacy.clone())).unwrap();
        let shadow_bytes = postcard::to_allocvec(&legacy_shadow).unwrap();
        assert_eq!(&v1_bytes[1..], shadow_bytes.as_slice());
        match postcard::from_bytes::<Response>(&v1_bytes).unwrap() {
            Response::ResumeRecords(got) => {
                assert_eq!(to_json(&got), to_json(&legacy));
            }
            other => panic!("unexpected {other:?}"),
        }

        // Response::ResumeRecordsV2 appends at index 42 and round-trips over postcard & JSON.
        let v2 = Response::ResumeRecordsV2(vec![PaneResumeRecordsV2 {
            pane: 1,
            records: vec![ResumeRecordInfoV2 {
                pid: 42,
                process_name: "ssh".into(),
                argv: vec!["ssh".into(), "example.com".into()],
                cwd: Some("/tmp".into()),
                cwd_from_report: false,
                first_process: false,
                reported_at: 1700000000,
                chosen: true,
                trusted: true,
                rule: Some("ssh".into()),
                untrusted_reason: None,
                detected: true,
                env_keys: vec!["LANG".into()],
            }],
        }]);
        let v2_items = match &v2 {
            Response::ResumeRecordsV2(items) => items.clone(),
            _ => unreachable!(),
        };
        let v2_bytes = postcard::to_allocvec(&v2).unwrap();
        assert_eq!(v2_bytes[0], 42);
        match postcard::from_bytes::<Response>(&v2_bytes).unwrap() {
            Response::ResumeRecordsV2(got) => {
                assert_eq!(to_json(&got), to_json(&v2_items));
            }
            other => panic!("unexpected {other:?}"),
        }
        let msg = ServerMessage::Response {
            id: 7,
            result: Ok(v2),
        };
        let msg_json = serde_json::to_string(&msg).unwrap();
        assert_eq!(
            to_json(&serde_json::from_str::<ServerMessage>(&msg_json).unwrap()),
            to_json(&msg)
        );
    }

    #[test]
    fn agent_media_v2_postcard_index_and_json() {
        assert_eq!(CAP_AGENT_MEDIA, "agent-media");
        assert!(CAPABILITIES.contains(&CAP_AGENT_MEDIA));
        assert_eq!(AGENT_MEDIA_MAX_BYTES, 24 * 1024 * 1024);
        assert_eq!(AGENT_MEDIA_CACHE_MAX_BYTES, 32 * 1024 * 1024);
        assert_eq!(AGENT_MEDIA_CHUNK_DEFAULT, 256 * 1024);
        assert_eq!(AGENT_MEDIA_CHUNK_MAX, 960 * 1024);
        assert_eq!(
            AGENT_MEDIA_ALLOWED_MIMES,
            &["image/png", "image/jpeg", "image/webp", "image/gif", "image/heic"]
        );

        // Request::ResumeRecordsV2 stays index 109; new requests append at 110..=112.
        assert_eq!(
            postcard::to_allocvec(&Request::ResumeRecordsV2 { pane: None }).unwrap()[0],
            109
        );
        let reqs = [
            (
                110u8,
                Request::SubscribeAgentV2 {
                    pane: 9,
                    limit: Some(80),
                },
                r#"{"SubscribeAgentV2":{"pane":9,"limit":80}}"#,
            ),
            (
                111u8,
                Request::AgentStreamPageV2 {
                    pane: 9,
                    before_seq: Some(40),
                    limit: Some(25),
                },
                r#"{"AgentStreamPageV2":{"pane":9,"before_seq":40,"limit":25}}"#,
            ),
            (
                112u8,
                Request::ReadAgentMedia {
                    pane: 9,
                    id: "a".repeat(64),
                    offset: 1024,
                    max_bytes: 262_144,
                },
                &format!(
                    r#"{{"ReadAgentMedia":{{"pane":9,"id":"{}","offset":1024,"max_bytes":262144}}}}"#,
                    "a".repeat(64)
                ),
            ),
        ];
        for (idx, req, expected_json) in reqs {
            assert_eq!(to_json(&req), expected_json);
            let parsed: Request = serde_json::from_str(expected_json).unwrap();
            let env_bytes = postcard::to_allocvec(&Envelope {
                id: 55,
                request: parsed,
            })
            .unwrap();
            assert_eq!(env_bytes[1], idx);
            let back: Envelope = postcard::from_bytes(&env_bytes).unwrap();
            assert_eq!(to_json(&back.request), expected_json);
        }

        // JSON defaults for optional limit/before_seq.
        let sub_default: Request =
            serde_json::from_str(r#"{"SubscribeAgentV2":{"pane":4}}"#).unwrap();
        assert!(matches!(
            sub_default,
            Request::SubscribeAgentV2 {
                pane: 4,
                limit: None
            }
        ));
        let page_default: Request =
            serde_json::from_str(r#"{"AgentStreamPageV2":{"pane":4}}"#).unwrap();
        assert!(matches!(
            page_default,
            Request::AgentStreamPageV2 {
                pane: 4,
                before_seq: None,
                limit: None
            }
        ));

        // Response::ResumeRecordsV2 stays index 42; AgentStreamV2 = 43, AgentMediaChunk = 44.
        assert_eq!(
            postcard::to_allocvec(&Response::ResumeRecordsV2(Vec::new())).unwrap()[0],
            42
        );
        let item_v2 = AgentItemV2 {
            seq: 1,
            timestamp_ms: Some(1_700_000_000_000),
            kind: AgentItemKind::User {
                text: "Check screenshot".into(),
            },
            attachments: vec![
                AgentMediaRef::Inline {
                    id: "0".repeat(64),
                    mime: "image/png".into(),
                    width: Some(640),
                    height: Some(480),
                    byte_len: 1234,
                    alt: Some("shot".into()),
                },
                AgentMediaRef::Path {
                    id: "1".repeat(64),
                    path: "/tmp/paste-1.png".into(),
                    cwd: Some("/repo".into()),
                    mime: Some("image/png".into()),
                    alt: None,
                },
            ],
        };
        let snap_v2 = AgentStreamV2Snapshot {
            pane: 9,
            supported: true,
            agent_kind: Some("claude".into()),
            session_id: Some("sess-1".into()),
            items: vec![item_v2.clone()],
            has_more: false,
            total_items: 1,
        };
        let resp_v2 = Response::AgentStreamV2(snap_v2.clone());
        let resp_v2_bytes = postcard::to_allocvec(&resp_v2).unwrap();
        assert_eq!(resp_v2_bytes[0], 43);
        let back_v2: Response = postcard::from_bytes(&resp_v2_bytes).unwrap();
        assert_eq!(to_json(&back_v2), to_json(&resp_v2));
        assert_eq!(snap_v2.clone().into_v1().items.len(), 1);

        let chunk = AgentMediaChunk {
            mime: "image/png".into(),
            data: vec![0x89, b'P', b'N', b'G'],
            total_bytes: 4,
            eof: true,
        };
        let resp_chunk = Response::AgentMediaChunk(chunk.clone());
        let chunk_bytes = postcard::to_allocvec(&resp_chunk).unwrap();
        assert_eq!(chunk_bytes[0], 44);
        let back_chunk: Response = postcard::from_bytes(&chunk_bytes).unwrap();
        assert_eq!(to_json(&back_chunk), to_json(&resp_chunk));

        // Event::EventDropped stays index 29; Event::AgentStreamV2 = 30.
        assert_eq!(
            postcard::to_allocvec(&Event::EventDropped { count: 1 }).unwrap()[0],
            29
        );
        let delta_v2 = AgentStreamV2Delta {
            pane: 9,
            supported: true,
            agent_kind: Some("claude".into()),
            session_id: Some("sess-1".into()),
            reset: false,
            items: vec![item_v2],
            has_more: false,
            total_items: 1,
        };
        let ev_v2 = Event::AgentStreamV2(delta_v2.clone());
        let ev_bytes = postcard::to_allocvec(&ev_v2).unwrap();
        assert_eq!(ev_bytes[0], 30);
        let back_ev: Event = postcard::from_bytes(&ev_bytes).unwrap();
        assert_eq!(to_json(&back_ev), to_json(&ev_v2));
        assert_eq!(delta_v2.into_v1().items.len(), 1);
    }

    #[test]
    fn agent_policy_postcard_index_and_json() {
        assert_eq!(CAP_AGENT_POLICY, "agent-policy");
        assert!(CAPABILITIES.contains(&CAP_AGENT_POLICY));

        // Existing boundary indices stay frozen.
        assert_eq!(
            postcard::to_allocvec(&Request::ReadAgentMedia {
                pane: 1,
                id: "0".into(),
                offset: 0,
                max_bytes: 0,
            })
            .unwrap()[0],
            112
        );
        assert_eq!(
            postcard::to_allocvec(&Response::AgentMediaChunk(AgentMediaChunk {
                mime: "image/png".into(),
                data: Vec::new(),
                total_bytes: 0,
                eof: true,
            }))
            .unwrap()[0],
            44
        );
        assert_eq!(
            postcard::to_allocvec(&Event::AgentStreamV2(AgentStreamV2Delta::default())).unwrap()[0],
            30
        );

        // Request indices 113..=115.
        let reqs = [
            (
                113u8,
                Request::GetPolicyAudit(PolicyAuditQuery {
                    pane: Some(5),
                    decision: Some(PolicyDecisionKind::Escalate),
                    limit: Some(25),
                }),
                r#"{"GetPolicyAudit":{"pane":5,"decision":"escalate","limit":25}}"#,
            ),
            (114u8, Request::ClearPolicyAudit, r#""ClearPolicyAudit""#),
            (
                115u8,
                Request::GetPendingPromptV2 { pane: 5 },
                r#"{"GetPendingPromptV2":{"pane":5}}"#,
            ),
        ];
        for (idx, req, expected_json) in reqs {
            assert_eq!(to_json(&req), expected_json);
            let parsed: Request = serde_json::from_str(expected_json).unwrap();
            let env_bytes = postcard::to_allocvec(&Envelope {
                id: 88,
                request: parsed,
            })
            .unwrap();
            assert_eq!(env_bytes[1], idx);
            let back: Envelope = postcard::from_bytes(&env_bytes).unwrap();
            assert_eq!(to_json(&back.request), expected_json);
        }

        // JSON default for omitted PolicyAuditQuery fields.
        let query_default: Request =
            serde_json::from_str(r#"{"GetPolicyAudit":{}}"#).expect("decodes query default");
        assert!(matches!(
            query_default,
            Request::GetPolicyAudit(PolicyAuditQuery {
                pane: None,
                decision: None,
                limit: None,
            })
        ));

        let entry = PolicyAuditEntry {
            id: 7,
            timestamp_ms: 1_700_000_000_123,
            pane: 5,
            agent: "claude".into(),
            workspace: Some("prod".into()),
            repo_root: Some("/repo".into()),
            tool: Some("Bash".into()),
            verbatim_request: Some("Bash: git status".into()),
            decision: PolicyDecisionKind::Allow,
            rule_name: Some("allow-git-status".into()),
            safety_override: None,
            escalated: false,
        };
        let prompt_v2 = PendingPromptV2 {
            pane: 5,
            prompt: 42,
            title: "Claude Code".into(),
            body: "Bash: rm -rf /tmp/x".into(),
            request: Some("Bash: rm -rf /tmp/x".into()),
            escalated: true,
            policy_rule: Some("escalate-rm".into()),
        };

        // Response indices 45..=46.
        let resp_audit = Response::PolicyAudit(vec![entry.clone()]);
        let audit_bytes = postcard::to_allocvec(&resp_audit).unwrap();
        assert_eq!(audit_bytes[0], 45);
        let back_audit: Response = postcard::from_bytes(&audit_bytes).unwrap();
        assert_eq!(to_json(&back_audit), to_json(&resp_audit));

        let resp_prompt = Response::PendingPromptV2(Some(prompt_v2.clone()));
        let prompt_bytes = postcard::to_allocvec(&resp_prompt).unwrap();
        assert_eq!(prompt_bytes[0], 46);
        let back_prompt: Response = postcard::from_bytes(&prompt_bytes).unwrap();
        assert_eq!(to_json(&back_prompt), to_json(&resp_prompt));

        let prompt_default: PendingPromptV2 = serde_json::from_str(
            r#"{"pane":5,"prompt":42,"title":"Claude","body":"Bash: ls"}"#,
        )
        .unwrap();
        assert_eq!(prompt_default.request, None);
        assert!(!prompt_default.escalated);
        assert_eq!(prompt_default.policy_rule, None);

        // Event indices 31..=32.
        let ev_notify = Event::NotifyPromptV2 {
            pane: 5,
            title: "Claude Code".into(),
            body: "needs permission".into(),
            permission: Some(42),
            sound: Some("Glass".into()),
            request: Some("Bash: rm -rf /".into()),
            escalated: true,
            policy_rule: Some("escalate-destructive".into()),
        };
        let notify_bytes = postcard::to_allocvec(&ev_notify).unwrap();
        assert_eq!(notify_bytes[0], 31);
        let back_notify: Event = postcard::from_bytes(&notify_bytes).unwrap();
        assert_eq!(to_json(&back_notify), to_json(&ev_notify));

        let ev_notify_default: Event = serde_json::from_str(
            r#"{"NotifyPromptV2":{"pane":5,"title":"Claude","body":"Ask","permission":42}}"#,
        )
        .unwrap();
        assert!(matches!(
            ev_notify_default,
            Event::NotifyPromptV2 {
                escalated: false,
                request: None,
                sound: None,
                policy_rule: None,
                ..
            }
        ));

        let ev_audit = Event::PolicyAuditAdded(entry);
        let ev_audit_bytes = postcard::to_allocvec(&ev_audit).unwrap();
        assert_eq!(ev_audit_bytes[0], 32);
        let back_ev_audit: Event = postcard::from_bytes(&ev_audit_bytes).unwrap();
        assert_eq!(to_json(&back_ev_audit), to_json(&ev_audit));
    }

    #[test]
    fn browser_capability_url_id_and_ui_commands() {
        assert_eq!(CAP_BROWSER, "browser");
        assert!(
            !CAPABILITIES.contains(&CAP_BROWSER),
            "CAP_BROWSER is desktop-only and must not appear in shared CAPABILITIES"
        );
        assert_eq!(CAP_EXT_OPEN_APP, "ext-open-app");
        assert!(
            !CAPABILITIES.contains(&CAP_EXT_OPEN_APP),
            "CAP_EXT_OPEN_APP is desktop-only and must not appear in shared CAPABILITIES"
        );

        assert!(validate_browser_id("preview-1_a").is_ok());
        assert!(validate_browser_id(&"a".repeat(MAX_BROWSER_ID_BYTES)).is_ok());
        assert!(validate_browser_id("").is_err());
        assert!(validate_browser_id(&"a".repeat(MAX_BROWSER_ID_BYTES + 1)).is_err());
        assert!(validate_browser_id("bad/id").is_err());
        assert!(validate_browser_id("bad id").is_err());

        // Valid http/https URLs + scheme normalization.
        assert_eq!(
            validate_browser_url("HTTP://localhost:5173/app?a=1#frag").unwrap(),
            "http://localhost:5173/app?a=1#frag"
        );
        assert_eq!(
            validate_browser_url("HTTPS://127.0.0.1:8443/a%20b").unwrap(),
            "https://127.0.0.1:8443/a%20b"
        );
        assert_eq!(
            validate_browser_url("http://[::1]:3000/").unwrap(),
            "http://[::1]:3000/"
        );
        assert_eq!(
            validate_browser_url("http://sub.localhost.:8080").unwrap(),
            "http://sub.localhost.:8080"
        );

        // Rejected schemes, smuggling, userinfo, non-canonical IPv4, bad ports.
        for bad in [
            "",
            "javascript:alert(1)",
            "JavaScript:alert(1)",
            "data:text/html,<script>1</script>",
            "blob:https://example.com/1",
            "about:blank",
            "file:///etc/passwd",
            "applescript://com.apple.scripteditor",
            "osascript:foo",
            "shortcuts://run-shortcut?name=x",
            "smb://host/share",
            "ssh://host",
            "thurm://pair?d=1",
            "http://",
            "http:///path",
            "http://user:pass@localhost:5173",
            "https://trusted.com@evil.com",
            "http://localhost:0",
            "http://localhost:65536",
            "http://localhost:",
            "http://localhost:5173/a\nb",
            "http://localhost:5173/a b",
            "http://localhost:5173/\u{061C}abc",
            "http://localhost:5173/\u{202E}abc",
            "http://localhost:5173/\u{2028}abc",
            "http://localhost:5173/%00",
            "http://localhost:5173/%0a",
            "http://localhost:5173/%7f",
            "http://localhost:5173/%E2%80%AE",
            "http://localhost:5173/%D8%9C",
            "http://localhost:5173/%C2%85",
            "http://2130706433:8080",
            "http://0177.0.0.1:8080",
            "http://0x7f000001:8080",
            "http://127.1:8080",
            "http://127.0.0.01:8080",
            "http://[::1]garbage:80",
            "http://[127.0.0.1]:80",
        ] {
            assert!(validate_browser_url(bad).is_err(), "expected err for {bad:?}");
        }
        assert!(validate_browser_url(&format!("https://example.com/{}", "a".repeat(8200))).is_err());

        // Postcard variant ordering: TodoInspector stays before BrowserOpen..BrowserClose.
        let todo_idx = postcard::to_allocvec(&UiCommand::TodoInspector {
            pane: None,
            list: None,
            open: None,
        })
        .unwrap()[0];
        let open_cmd = UiCommand::BrowserOpen {
            id: "b1".into(),
            url: "http://localhost:5173".into(),
            target: Some(3),
            split: Some(SplitDir::Right),
            float: false,
            place: None,
            minimized: false,
            background: false,
            host: Some("devbox".into()),
            pane: Some(4),
        };
        assert!(open_cmd.needs_browser());
        assert!(open_cmd.needs_ui_layout());
        assert_eq!(open_cmd.layout_panes(), vec![3, 4]);
        let open_bytes = postcard::to_allocvec(&open_cmd).unwrap();
        assert_eq!(open_bytes[0], todo_idx + 1);
        assert_eq!(
            postcard::from_bytes::<UiCommand>(&open_bytes).unwrap(),
            open_cmd
        );

        let nav_cmd = UiCommand::BrowserNavigate {
            id: "b1".into(),
            url: "https://example.com".into(),
        };
        assert!(nav_cmd.needs_browser());
        assert!(nav_cmd.needs_ui_layout());
        assert_eq!(postcard::to_allocvec(&nav_cmd).unwrap()[0], todo_idx + 2);

        let close_cmd = UiCommand::BrowserClose { id: "b1".into() };
        assert!(close_cmd.needs_browser());
        assert!(close_cmd.needs_ui_layout());
        assert_eq!(postcard::to_allocvec(&close_cmd).unwrap()[0], todo_idx + 3);
    }

    #[test]
    fn tailnet_discover_and_host_book_postcard_indices_and_wire_compat() {
        assert_eq!(PROTOCOL_VERSION, 18);
        assert_eq!(MIN_COMPATIBLE_PROTOCOL, 18);
        assert_eq!(CAP_TAILNET_DISCOVER, "tailnet-discover");
        assert_eq!(CAP_HOST_BOOK_SYNC, "host-book-sync");
        assert!(CAPABILITIES.contains(&CAP_TAILNET_DISCOVER));
        assert!(CAPABILITIES.contains(&CAP_HOST_BOOK_SYNC));

        // Existing boundary indices stay frozen.
        assert_eq!(
            postcard::to_allocvec(&Request::GetPendingPromptV2 { pane: 1 }).unwrap()[0],
            115
        );
        assert_eq!(
            postcard::to_allocvec(&Response::PendingPromptV2(None)).unwrap()[0],
            46
        );
        assert_eq!(
            postcard::to_allocvec(&Event::PolicyAuditAdded(PolicyAuditEntry {
                id: 1,
                timestamp_ms: 0,
                pane: 1,
                agent: "claude".into(),
                workspace: None,
                repo_root: None,
                tool: None,
                verbatim_request: None,
                decision: PolicyDecisionKind::Allow,
                rule_name: None,
                safety_override: None,
                escalated: false,
            }))
            .unwrap()[0],
            32
        );

        let record = SyncedHostRecord {
            id: "daemon-abc".into(),
            name: "devbox".into(),
            ssh_host: Some("devbox.tail1234.ts.net".into()),
            ssh_port: Some(22),
            ssh_user: Some("alice".into()),
            ssh_target: Some("devbox".into()),
            ssh_socket: None,
            ssh_host_keys: vec!["SHA256:47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU".into()],
            tailnet_url: Some("wss://devbox.tail1234.ts.net/v1/connect".into()),
            plain_urls: vec!["ws://100.64.0.1:7297/v1/connect".into()],
            daemon_id: Some("daemon-abc".into()),
            icon: Some("server".into()),
            forward_links: true,
            enabled: true,
            rev: 1,
            updated_at_ms: 1_700_000_000_000,
            writer_id: "local".into(),
            deleted: false,
        };
        let book = SignedHostBook {
            book_id: "book-1".into(),
            revision: 2,
            updated_at_ms: 1_700_000_000_000,
            signing_pubkey: "BKPub==".into(),
            signature: "BKSig==".into(),
            records: vec![record.clone()],
        };
        let patch = HostBookPatch {
            book_id: "book-1".into(),
            writer_pubkey: "BKWriter==".into(),
            base_revision: 2,
            records: vec![record],
            signature: "BKSig==".into(),
        };
        let writer = TrustedWriter {
            label: "iPhone".into(),
            pubkey: "BKWriter==".into(),
            added_at_ms: 1_700_000_000_000,
        };

        // Request indices 116..=120.
        let reqs = [
            (
                116u8,
                Request::TailnetDiscover(TailnetDiscoverOptions {
                    include_non_thurm: true,
                    include_offline: false,
                    include_plain: true,
                    timeout_ms: Some(2500),
                }),
            ),
            (117u8, Request::HostBookGet),
            (118u8, Request::HostBookSyncPush(patch)),
            (119u8, Request::HostBookTrustWriter { writer }),
            (
                120u8,
                Request::HostBookUntrustWriter {
                    pubkey: "BKWriter==".into(),
                },
            ),
        ];
        for (idx, req) in reqs {
            let env_bytes = postcard::to_allocvec(&Envelope {
                id: 99,
                request: req.clone(),
            })
            .unwrap();
            assert_eq!(env_bytes[1], idx);
            let back: Envelope = postcard::from_bytes(&env_bytes).unwrap();
            assert_eq!(to_json(&back.request), to_json(&req));
            let json = serde_json::to_string(&req).unwrap();
            let parsed: Request = serde_json::from_str(&json).unwrap();
            assert_eq!(to_json(&parsed), json);
        }

        // Response indices 47..=48.
        let discovered = Response::TailnetDiscovered(vec![DiscoveredPeer {
            name: "devbox".into(),
            dns_name: "devbox.tail1234.ts.net".into(),
            addrs: vec!["100.64.0.1".into()],
            online: true,
            status: PeerProbeStatus::Ready,
            url: Some("wss://devbox.tail1234.ts.net/v1/connect".into()),
            via: Some("node".into()),
            protocol: Some(PROTOCOL_VERSION),
            build: Some("0.37.0".into()),
            daemon_id: Some("daemon-abc".into()),
            already_saved: false,
            detail: None,
        }]);
        let disc_bytes = postcard::to_allocvec(&discovered).unwrap();
        assert_eq!(disc_bytes[0], 47);
        assert_eq!(
            to_json(&postcard::from_bytes::<Response>(&disc_bytes).unwrap()),
            to_json(&discovered)
        );

        let resp_book = Response::HostBook(book.clone());
        let book_bytes = postcard::to_allocvec(&resp_book).unwrap();
        assert_eq!(book_bytes[0], 48);
        assert_eq!(
            to_json(&postcard::from_bytes::<Response>(&book_bytes).unwrap()),
            to_json(&resp_book)
        );

        // Event index 33.
        let ev_book = Event::HostBookUpdated(book);
        let ev_bytes = postcard::to_allocvec(&ev_book).unwrap();
        assert_eq!(ev_bytes[0], 33);
        assert_eq!(
            to_json(&postcard::from_bytes::<Event>(&ev_bytes).unwrap()),
            to_json(&ev_book)
        );

        // Principal (`Response::Whoami(Principal)`) stays unchanged.
        let who = Response::Whoami(Principal {
            kind: PrincipalKind::Tailscale,
            display: "me@example.com".into(),
            uid: None,
            user_id: Some(7),
            login_name: Some("me@example.com".into()),
            node: Some("iphone".into()),
            tags: vec![],
            remote_addr: Some("100.64.0.2:1234".into()),
            via: Some("node".into()),
        });
        let who_bytes = postcard::to_allocvec(&who).unwrap();
        assert_eq!(
            to_json(&postcard::from_bytes::<Response>(&who_bytes).unwrap()),
            to_json(&who)
        );
    }

    #[test]
    fn nvim_layout_and_open_postcard_indices_and_validation() {
        assert_eq!(CAP_NVIM_LAYOUT, "nvim-layout");
        assert_eq!(CAP_NVIM_OPEN, "nvim-open");
        assert!(CAPABILITIES.contains(&CAP_NVIM_LAYOUT));
        assert!(CAPABILITIES.contains(&CAP_NVIM_OPEN));

        // Existing boundary indices stay frozen:
        // Request::GetPendingPromptV2 == 115
        // Event::PolicyAuditAdded == 32
        // UiCommand::BrowserClose == 22 (TodoInspector = 19, BrowserOpen..Close = 20..=22)
        assert_eq!(
            postcard::to_allocvec(&Request::GetPendingPromptV2 { pane: 1 }).unwrap()[0],
            115
        );
        let policy_ev = Event::PolicyAuditAdded(PolicyAuditEntry {
            id: 1,
            timestamp_ms: 1,
            pane: 1,
            agent: "claude".into(),
            workspace: None,
            repo_root: None,
            tool: None,
            verbatim_request: None,
            decision: PolicyDecisionKind::Allow,
            rule_name: None,
            safety_override: None,
            escalated: false,
        });
        assert_eq!(postcard::to_allocvec(&policy_ev).unwrap()[0], 32);
        let browser_close_idx =
            postcard::to_allocvec(&UiCommand::BrowserClose { id: "b".into() }).unwrap()[0];

        let ui_cmds = [
            (
                browser_close_idx + 1,
                UiCommand::MoveToNewTab {
                    pane: 7,
                    target: Some(8),
                    background: true,
                },
                vec![7, 8],
            ),
            (
                browser_close_idx + 2,
                UiCommand::ResizeSplit {
                    pane: 7,
                    dir: SplitDir::Right,
                    delta_cells: -4,
                    target_cells: Some(80),
                },
                vec![7],
            ),
            (
                browser_close_idx + 3,
                UiCommand::MovePaneToEdge {
                    pane: 7,
                    dir: SplitDir::Left,
                },
                vec![7],
            ),
        ];
        for (idx, cmd, panes) in ui_cmds {
            assert!(cmd.needs_ui_layout());
            assert!(cmd.needs_nvim_layout());
            assert_eq!(cmd.layout_panes(), panes);
            let bytes = postcard::to_allocvec(&cmd).unwrap();
            assert_eq!(bytes[0], idx);
            let back: UiCommand = postcard::from_bytes(&bytes).unwrap();
            assert_eq!(back, cmd);
            let json = serde_json::to_string(&cmd).unwrap();
            assert_eq!(serde_json::from_str::<UiCommand>(&json).unwrap(), cmd);
        }

        let reqs = [
            (
                122u8,
                Request::NvimRegister { panes: vec![1, 2, 3] },
                r#"{"NvimRegister":{"panes":[1,2,3]}}"#,
            ),
            (
                123u8,
                Request::NvimSplit {
                    pane: 2,
                    dir: SplitDir::Down,
                },
                r#"{"NvimSplit":{"pane":2,"dir":"down"}}"#,
            ),
            (
                124u8,
                Request::NvimOpen {
                    pane: 2,
                    path: "src/main.rs".into(),
                    line: Some(42),
                    dir: SplitDir::Right,
                    cwd: Some("/tmp/work".into()),
                },
                r#"{"NvimOpen":{"pane":2,"path":"src/main.rs","line":42,"dir":"right","cwd":"/tmp/work"}}"#,
            ),
        ];
        for (idx, req, expected_json) in reqs {
            assert_eq!(to_json(&req), expected_json);
            let parsed: Request = serde_json::from_str(expected_json).unwrap();
            let env_bytes = postcard::to_allocvec(&Envelope {
                id: 99,
                request: parsed,
            })
            .unwrap();
            assert_eq!(env_bytes[1], idx);
            let back: Envelope = postcard::from_bytes(&env_bytes).unwrap();
            assert_eq!(to_json(&back.request), expected_json);
        }

        let ev_split = Event::NvimSplit {
            pane: 2,
            dir: SplitDir::Left,
        };
        let split_bytes = postcard::to_allocvec(&ev_split).unwrap();
        assert_eq!(split_bytes[0], 34);
        assert_eq!(
            to_json(&postcard::from_bytes::<Event>(&split_bytes).unwrap()),
            to_json(&ev_split)
        );

        let ev_open = Event::NvimOpen {
            pane: 2,
            path: "-weird file.rs".into(),
            line: Some(10),
            dir: SplitDir::Right,
            cwd: Some("~/dev".into()),
        };
        let open_bytes = postcard::to_allocvec(&ev_open).unwrap();
        assert_eq!(open_bytes[0], 35);
        assert_eq!(
            to_json(&postcard::from_bytes::<Event>(&open_bytes).unwrap()),
            to_json(&ev_open)
        );

        // validate_nvim_open_path
        for ok in [
            "src/main.rs",
            "/tmp/my file (1).txt",
            "-leading-dash.rs",
            "~/notes/café.md",
            &"a".repeat(MAX_NVIM_OPEN_PATH_BYTES),
        ] {
            assert!(validate_nvim_open_path(ok).is_ok(), "expected ok for {ok:?}");
        }
        let too_long = "a".repeat(MAX_NVIM_OPEN_PATH_BYTES + 1);
        for bad in [
            "",
            too_long.as_str(),
            "a\0b",
            "a\nb",
            "a\rb",
            "a\x1bb",
            "a\x7fb",
            "a\u{0085}b",
            "a\u{0600}b",
            "a\u{200B}b",
            "a\u{202E}b",
            "a\u{2028}b",
            "a\u{2029}b",
            "a\u{FEFF}b",
        ] {
            assert!(
                validate_nvim_open_path(bad).is_err(),
                "expected err for {bad:?}"
            );
        }

        // validate_nvim_open_cwd
        for ok_cwd in ["/", "/tmp/work", "~", "~/dev"] {
            assert!(
                validate_nvim_open_cwd(ok_cwd).is_ok(),
                "expected ok cwd for {ok_cwd:?}"
            );
        }
        for bad_cwd in ["", "foo/bar", "./here", "~user/dir", "/tmp/\u{202E}evil"] {
            assert!(
                validate_nvim_open_cwd(bad_cwd).is_err(),
                "expected err cwd for {bad_cwd:?}"
            );
        }
    }

    #[test]
    fn replay_cast_postcard_indices_and_wire_compat() {
        assert_eq!(PROTOCOL_VERSION, 18);
        assert_eq!(CAP_REPLAY, "replay");
        assert!(CAPABILITIES.contains(&CAP_REPLAY));

        // Existing tail indices stay frozen.
        assert_eq!(
            postcard::to_allocvec(&Request::HostBookListWriters).unwrap()[0],
            121
        );
        assert_eq!(
            postcard::to_allocvec(&Request::NvimOpen {
                pane: 1,
                path: "a".into(),
                line: None,
                dir: SplitDir::Right,
                cwd: None,
            })
            .unwrap()[0],
            124
        );
        assert_eq!(
            postcard::to_allocvec(&Response::HostBookWriters(Vec::new())).unwrap()[0],
            49
        );

        let req = Request::ExportReplay { pane: 42 };
        let env_bytes = postcard::to_allocvec(&Envelope {
            id: 7,
            request: req.clone(),
        })
        .unwrap();
        assert_eq!(env_bytes[1], 125);
        let back: Envelope = postcard::from_bytes(&env_bytes).unwrap();
        assert_eq!(to_json(&back.request), to_json(&req));
        let req_json = serde_json::to_string(&req).unwrap();
        assert_eq!(
            to_json(&serde_json::from_str::<Request>(&req_json).unwrap()),
            req_json
        );

        let cast = ReplayCast {
            pane: 42,
            cast: "{\"version\":2,\"width\":80,\"height\":24}\n[0.1,\"o\",\"hi\"]\n".into(),
            truncated: true,
        };
        let resp = Response::ReplayCast(cast.clone());
        let resp_bytes = postcard::to_allocvec(&resp).unwrap();
        assert_eq!(resp_bytes[0], 50);
        let decoded: Response = postcard::from_bytes(&resp_bytes).unwrap();
        assert_eq!(to_json(&decoded), to_json(&resp));
        let resp_json = serde_json::to_string(&resp).unwrap();
        assert_eq!(
            to_json(&serde_json::from_str::<Response>(&resp_json).unwrap()),
            resp_json
        );
    }

    #[test]
    fn share_and_presence_postcard_indices_and_wire_compat() {
        assert_eq!(CAP_SHARE, "share");
        assert_eq!(CAP_PRESENCE, "presence");
        assert!(CAPABILITIES.contains(&CAP_SHARE));
        assert!(CAPABILITIES.contains(&CAP_PRESENCE));

        // Existing boundary indices stay frozen.
        assert_eq!(
            postcard::to_allocvec(&Request::ExportReplay { pane: 1 }).unwrap()[0],
            125
        );
        assert_eq!(
            postcard::to_allocvec(&Response::ReplayCast(ReplayCast {
                pane: 1,
                cast: String::new(),
                truncated: false,
            }))
            .unwrap()[0],
            50
        );
        assert_eq!(
            postcard::to_allocvec(&Event::NvimOpen {
                pane: 1,
                path: "a".into(),
                line: None,
                dir: SplitDir::Right,
                cwd: None,
            })
            .unwrap()[0],
            35
        );

        let share_id = "AbCdEf0123456789_-abcd".to_owned();
        let secret = "0123456789abcdefghijklmnopqrstuvwxyz_-ABCDE".to_owned();

        // Request indices 126..=133.
        let reqs = [
            (
                126u8,
                Request::CreateShare {
                    scope: ShareScope::Pane(7),
                    mode: ShareMode::ReadOnly,
                    ttl_secs: DEFAULT_SHARE_TTL_SECS,
                    label: Some("pair".into()),
                },
            ),
            (127u8, Request::ListShares),
            (
                128u8,
                Request::RevokeShare {
                    share_id: Some(share_id.clone()),
                },
            ),
            (
                129u8,
                Request::AuthenticateShare {
                    share_id: share_id.clone(),
                    secret: secret.clone(),
                },
            ),
            (
                130u8,
                Request::RequestShareControl {
                    reason: Some("run cargo test".into()),
                },
            ),
            (
                131u8,
                Request::AnswerShareControl {
                    request_id: 42,
                    allow: true,
                },
            ),
            (132u8, Request::ShareStatus),
            (
                133u8,
                Request::UpdatePresence {
                    pane: 7,
                    col: Some(12),
                    row: Some(4),
                },
            ),
        ];
        for (idx, req) in reqs {
            let env_bytes = postcard::to_allocvec(&Envelope {
                id: 10,
                request: req.clone(),
            })
            .unwrap();
            assert_eq!(env_bytes[1], idx);
            let back: Envelope = postcard::from_bytes(&env_bytes).unwrap();
            assert_eq!(to_json(&back.request), to_json(&req));
            let json = serde_json::to_string(&req).unwrap();
            let parsed: Request = serde_json::from_str(&json).unwrap();
            assert_eq!(to_json(&parsed), json);
        }

        let ctrl_req = ShareControlRequest {
            request_id: 42,
            share_id: share_id.clone(),
            peer_id: 9,
            peer_display: "guest@example.com".into(),
            peer_node: Some("laptop".into()),
            reason: Some("run cargo test".into()),
            scope: ShareScope::Workspace(3),
            requested_at_ms: 1_700_000_000_000,
        };
        let info = ShareInfo {
            id: share_id.clone(),
            scope: ShareScope::Pane(7),
            mode: ShareMode::ReadOnly,
            label: Some("pair".into()),
            created_at_ms: 1_700_000_000_000,
            expires_at_ms: 1_700_001_800_000,
            peer_count: 1,
            pending_control_requests: vec![ctrl_req.clone()],
        };
        let session = ShareSessionState {
            is_share: true,
            share_id: Some(share_id.clone()),
            peer_id: 9,
            scope: Some(ShareScope::Pane(7)),
            interactive: false,
            can_edit_layout: false,
            expires_at_ms: Some(1_700_001_800_000),
            control_requested: true,
        };

        // Response indices 51..=53.
        for (idx, resp) in [
            (
                51u8,
                Response::ShareCreated {
                    share: info.clone(),
                    secret,
                },
            ),
            (52u8, Response::Shares(vec![info])),
            (53u8, Response::ShareSession(session)),
        ] {
            let bytes = postcard::to_allocvec(&resp).unwrap();
            assert_eq!(bytes[0], idx);
            let back: Response = postcard::from_bytes(&bytes).unwrap();
            assert_eq!(to_json(&back), to_json(&resp));
        }

        // Event indices 36..=39.
        for (idx, ev) in [
            (36u8, Event::ShareControlRequested(ctrl_req)),
            (
                37u8,
                Event::ShareControlUpdated {
                    share_id: share_id.clone(),
                    peer_id: 9,
                    interactive: true,
                    approved_by_host: true,
                },
            ),
            (
                38u8,
                Event::ShareRevoked {
                    share_id,
                    reason: "revoked by host".into(),
                },
            ),
            (
                39u8,
                Event::PanePresence {
                    pane: 7,
                    peers: vec![PeerPresence {
                        peer_id: 9,
                        label: "guest@example.com".into(),
                        color_index: 2,
                        interactive: false,
                        is_share: true,
                        col: Some(12),
                        row: Some(4),
                    }],
                },
            ),
        ] {
            let bytes = postcard::to_allocvec(&ev).unwrap();
            assert_eq!(bytes[0], idx);
            let back: Event = postcard::from_bytes(&bytes).unwrap();
            assert_eq!(to_json(&back), to_json(&ev));
        }
    }

    #[test]
    fn iroh_rpc_postcard_and_json_roundtrip() {
        fn to_json(v: &impl Serialize) -> String {
            serde_json::to_string(v).unwrap()
        }

        // Pin Postcard variant tags (LEB128 varint for enum indices 134, 135, 136) for wire stability.
        let reqs = [
            (134u32, Request::IrohStatus),
            (
                135u32,
                Request::IrohAuthorizePeer {
                    name: "iphone".into(),
                    endpoint_id:
                        "ae58ff8833241ac82d6ff7611046ed67b5072d142c588d0063e942d9a75502b6".into(),
                },
            ),
            (
                136u32,
                Request::IrohRevokePeer {
                    name: "iphone".into(),
                },
            ),
        ];
        for (expected_tag, req) in reqs {
            let expected_tag_bytes = postcard::to_allocvec(&expected_tag).unwrap();
            let req_bytes = postcard::to_allocvec(&req).unwrap();
            assert_eq!(
                &req_bytes[..expected_tag_bytes.len()],
                expected_tag_bytes.as_slice(),
                "Request Postcard tag changed for index {expected_tag}"
            );
            let env_bytes = postcard::to_allocvec(&Envelope {
                id: 7,
                request: req.clone(),
            })
            .unwrap();
            assert_eq!(
                &env_bytes[1..1 + expected_tag_bytes.len()],
                expected_tag_bytes.as_slice()
            );
            let back: Envelope = postcard::from_bytes(&env_bytes).unwrap();
            assert_eq!(to_json(&back.request), to_json(&req));
            let json = serde_json::to_string(&req).unwrap();
            let parsed: Request = serde_json::from_str(&json).unwrap();
            assert_eq!(to_json(&parsed), json);
        }

        let resp = Response::IrohStatus(IrohStatus {
            enabled: true,
            running: true,
            endpoint_id: Some(
                "ae58ff8833241ac82d6ff7611046ed67b5072d142c588d0063e942d9a75502b6".into(),
            ),
            relay_url: Some("https://relay.example.com".into()),
            paired_peers: vec![IrohPeerInfo {
                name: Some("iphone".into()),
                endpoint_id: "1111111111111111111111111111111111111111111111111111111111111111"
                    .into(),
                source: "paired".into(),
            }],
            error: None,
        });
        let bytes = postcard::to_allocvec(&resp).unwrap();
        assert_eq!(bytes[0], 54u8);
        let back: Response = postcard::from_bytes(&bytes).unwrap();
        assert_eq!(to_json(&back), to_json(&resp));

        let revoke_resp = Response::IrohRevokeOutcome(IrohRevokeOutcome {
            removed_paired: 1,
            revoked_endpoint_ids: Vec::new(),
            still_statically_allowed: vec![
                "1111111111111111111111111111111111111111111111111111111111111111".into(),
            ],
            status: IrohStatus::default(),
        });
        let revoke_bytes = postcard::to_allocvec(&revoke_resp).unwrap();
        assert_eq!(revoke_bytes[0], 55u8);
        let revoke_back: Response = postcard::from_bytes(&revoke_bytes).unwrap();
        assert_eq!(to_json(&revoke_back), to_json(&revoke_resp));
    }

    #[test]
    fn retired_managed_chat_postcard_tags_stay_pinned() {
        assert!(!CAPABILITIES.contains(&"managed-chat-v2"));
        assert!(!CAPABILITIES.contains(&"agent-history-v1"));

        let retired_reqs = [
            (
                137u32,
                Request::RetiredManagedChat {
                    payload: r#"{"op":"list"}"#.into(),
                },
            ),
            (
                138u32,
                Request::RetiredAgentHistory {
                    pane: 7,
                    before_seq: Some(40),
                    limit: Some(20),
                },
            ),
        ];
        for (expected_tag, req) in retired_reqs {
            let expected_tag_bytes = postcard::to_allocvec(&expected_tag).unwrap();
            let req_bytes = postcard::to_allocvec(&req).unwrap();
            assert_eq!(
                &req_bytes[..expected_tag_bytes.len()],
                expected_tag_bytes.as_slice(),
                "Retired Request Postcard tag changed for index {expected_tag}"
            );
            let env_bytes = postcard::to_allocvec(&Envelope {
                id: 9,
                request: req.clone(),
            })
            .unwrap();
            assert_eq!(
                &env_bytes[1..1 + expected_tag_bytes.len()],
                expected_tag_bytes.as_slice()
            );
            let back: Envelope = postcard::from_bytes(&env_bytes).unwrap();
            assert_eq!(
                serde_json::to_string(&back.request).unwrap(),
                serde_json::to_string(&req).unwrap()
            );
        }

        let retired_resps = [
            (
                56u8,
                Response::RetiredManagedChat {
                    payload: "{}".into(),
                },
            ),
            (
                57u8,
                Response::RetiredAgentHistory {
                    generation: 3,
                    snapshot: AgentStreamSnapshot {
                        pane: 7,
                        supported: true,
                        agent_kind: Some("codex".into()),
                        session_id: Some("s1".into()),
                        items: Vec::new(),
                        has_more: false,
                        total_items: 0,
                    },
                },
            ),
        ];
        for (expected_tag, resp) in retired_resps {
            let bytes = postcard::to_allocvec(&resp).unwrap();
            assert_eq!(
                bytes[0], expected_tag,
                "Retired Response Postcard tag changed for index {expected_tag}"
            );
            let back: Response = postcard::from_bytes(&bytes).unwrap();
            assert_eq!(
                serde_json::to_string(&back).unwrap(),
                serde_json::to_string(&resp).unwrap()
            );
        }
    }

    #[test]
    fn agent_launcher_postcard_tags_json_roundtrip_and_validators() {
        assert_eq!(CAP_AGENT_LAUNCHER, "agent-launcher");
        assert!(CAPABILITIES.contains(&CAP_AGENT_LAUNCHER));

        for (mode, expected_json) in [
            (AgentLaunchMode::Standard, "\"standard\""),
            (AgentLaunchMode::Plan, "\"plan\""),
            (AgentLaunchMode::FullAccess, "\"full_access\""),
        ] {
            let j = serde_json::to_string(&mode).unwrap();
            assert_eq!(j, expected_json);
            let parsed: AgentLaunchMode = serde_json::from_str(&j).unwrap();
            assert_eq!(parsed, mode);
        }

        let launch_reqs = [
            (139u32, Request::ListAgentLaunchOptions),
            (
                140u32,
                Request::LaunchAgentPane {
                    preset: "claude".into(),
                    cwd: Some("/tmp/repo".into()),
                    inherit_cwd_from: Some(4),
                    size: PaneSize {
                        cols: 100,
                        rows: 32,
                        cell_width: 8,
                        cell_height: 16,
                    },
                    model: Some("sonnet".into()),
                    mode: AgentLaunchMode::Plan,
                    initial_prompt: Some("Review this patch".into()),
                    idempotency_key: Some("launch-key-1".into()),
                },
            ),
        ];
        for (expected_tag, req) in launch_reqs {
            let expected_tag_bytes = postcard::to_allocvec(&expected_tag).unwrap();
            let req_bytes = postcard::to_allocvec(&req).unwrap();
            assert_eq!(
                &req_bytes[..expected_tag_bytes.len()],
                expected_tag_bytes.as_slice(),
                "Request Postcard tag changed for index {expected_tag}"
            );
            let env_bytes = postcard::to_allocvec(&Envelope {
                id: 11,
                request: req.clone(),
            })
            .unwrap();
            assert_eq!(
                &env_bytes[1..1 + expected_tag_bytes.len()],
                expected_tag_bytes.as_slice()
            );
            let back: Envelope = postcard::from_bytes(&env_bytes).unwrap();
            assert_eq!(
                serde_json::to_string(&back.request).unwrap(),
                serde_json::to_string(&req).unwrap()
            );
            let json = serde_json::to_string(&req).unwrap();
            let parsed: Request = serde_json::from_str(&json).unwrap();
            assert_eq!(serde_json::to_string(&parsed).unwrap(), json);
        }

        let resp = Response::AgentLaunchOptions(vec![AgentLaunchOption {
            kind: "claude".into(),
            name: "Claude Code".into(),
            preset: "claude".into(),
            available: true,
            default_model: None,
            models: vec!["sonnet".into(), "opus".into()],
            modes: vec![AgentLaunchMode::Standard, AgentLaunchMode::Plan],
        }]);
        let resp_bytes = postcard::to_allocvec(&resp).unwrap();
        assert_eq!(resp_bytes[0], 58u8);
        let resp_back: Response = postcard::from_bytes(&resp_bytes).unwrap();
        assert_eq!(
            serde_json::to_string(&resp_back).unwrap(),
            serde_json::to_string(&resp).unwrap()
        );
        let resp_json = serde_json::to_string(&resp).unwrap();
        let resp_parsed: Response = serde_json::from_str(&resp_json).unwrap();
        assert_eq!(serde_json::to_string(&resp_parsed).unwrap(), resp_json);

        // Model validator: accepts valid model IDs, rejects flag injection, whitespace, control, non-ASCII, >128 bytes.
        for ok in [
            "sonnet",
            "gpt-5.4",
            "openai/gpt-4o",
            "anthropic/claude-3.7:high",
            "model_v2@2026-01",
        ] {
            assert_eq!(validate_agent_launch_model(ok), Ok(ok));
        }
        let too_long = "a".repeat(AGENT_LAUNCH_MODEL_MAX_BYTES + 1);
        for bad in [
            "",
            "-m",
            "--exec=sh",
            "sonnet opus",
            "sonnet\n--evil",
            "sonnet\x00",
            "sonnet;sh",
            "sonnet$(id)",
            "modél",
            too_long.as_str(),
        ] {
            assert!(validate_agent_launch_model(bad).is_err(), "expected err for {bad:?}");
        }

        // Initial prompt sanitizer.
        assert_eq!(sanitize_agent_initial_prompt("   \t\r\n  "), Ok(None));
        assert_eq!(
            sanitize_agent_initial_prompt("line 1\r\nline 2\r\tindented"),
            Ok(Some("line 1\nline 2\n\tindented".into()))
        );
        assert!(sanitize_agent_initial_prompt("hi\x00there").is_err());
        assert!(sanitize_agent_initial_prompt("hi\x1b[31mred").is_err());
        let oversized = "x".repeat(AGENT_LAUNCH_INITIAL_PROMPT_MAX_BYTES + 1);
        assert!(sanitize_agent_initial_prompt(&oversized).is_err());
        let oversized_blank = " ".repeat(AGENT_LAUNCH_INITIAL_PROMPT_MAX_BYTES + 1);
        assert!(sanitize_agent_initial_prompt(&oversized_blank).is_err());
        let exact_crlf_blank = "\r\n".repeat(AGENT_LAUNCH_INITIAL_PROMPT_MAX_BYTES);
        assert_eq!(sanitize_agent_initial_prompt(&exact_crlf_blank), Ok(None));
        let exact_crlf_text = format!(
            "{}\r\n",
            "a".repeat(AGENT_LAUNCH_INITIAL_PROMPT_MAX_BYTES - 1)
        );
        assert_eq!(
            sanitize_agent_initial_prompt(&exact_crlf_text)
                .unwrap()
                .unwrap()
                .len(),
            AGENT_LAUNCH_INITIAL_PROMPT_MAX_BYTES
        );
    }

    #[test]
    fn cap_exact_git_root_wire_contract() {
        assert_eq!(CAP_EXACT_GIT_ROOT, "exact-git-root");
        assert!(
            !CAPABILITIES.contains(&CAP_EXACT_GIT_ROOT),
            "CAP_EXACT_GIT_ROOT is daemon-advertised and intentionally omitted from shared CAPABILITIES"
        );
    }

    #[test]
    fn cap_acp_stop_queue_wire_contract() {
        assert_eq!(CAP_ACP_STOP_QUEUE, "acp-stop-queue");
        assert!(
            !CAPABILITIES.contains(&CAP_ACP_STOP_QUEUE),
            "CAP_ACP_STOP_QUEUE is daemon-advertised and intentionally omitted from shared CAPABILITIES"
        );
    }

    #[test]
    fn port_events_v2_postcard_and_json_compat() {
        assert_eq!(CAP_PORT_EVENTS_V2, "port-events-v2");
        assert!(!CAPABILITIES.contains(&CAP_PORT_EVENTS_V2));

        let ev = Event::PortsChangedV2 {
            pane: 9,
            ports: vec![
                PortEntryV2 {
                    port: 8080,
                    address: "::".into(),
                    pid: 42,
                    command: "node".into(),
                    v6_only: Some(true),
                },
                PortEntryV2 {
                    port: 8081,
                    address: "::".into(),
                    pid: 43,
                    command: "python3".into(),
                    v6_only: Some(false),
                },
                PortEntryV2 {
                    port: 8082,
                    address: "127.0.0.1".into(),
                    pid: 44,
                    command: "vite".into(),
                    v6_only: None,
                },
            ],
            complete: true,
            initial: false,
        };
        let bytes = postcard::to_allocvec(&ev).unwrap();
        assert_eq!(bytes[0], 40, "Event::PortsChangedV2 must append at index 40");
        let back: Event = postcard::from_bytes(&bytes).unwrap();
        assert_eq!(
            serde_json::to_value(&back).unwrap(),
            serde_json::to_value(&ev).unwrap()
        );

        // JSON compatibility: v1 JSON without `v6_only` decodes cleanly as `None`.
        let v1_json = r#"{"port":5173,"address":"::","pid":9,"command":"vite"}"#;
        let parsed: PortEntryV2 = serde_json::from_str(v1_json).unwrap();
        assert_eq!(parsed.v6_only, None);
        let roundtrip: PortEntryV2 =
            serde_json::from_str(&serde_json::to_string(&parsed).unwrap()).unwrap();
        assert_eq!(roundtrip, parsed);
        assert_eq!(
            parsed.to_v1(),
            PortEntry {
                port: 5173,
                address: "::".into(),
                pid: 9,
                command: "vite".into(),
            }
        );
    }

    #[test]
    fn upload_begin_wire_compat_and_rel_path_validation() {
        // UploadBeginCwd round-trips over postcard and JSON, advertises CAP_TRANSFER_CWD,
        // and keeps its Postcard enum tag pinned at 141.
        assert!(CAPABILITIES.contains(&CAP_TRANSFER_CWD));
        let req = Request::UploadBeginCwd {
            pane: 1,
            name: "proj/src/main.rs".into(),
            size: 12,
            batch: Some(UploadBatch {
                id: "b1".into(),
                index: 0,
                count: 2,
            }),
            destination: UploadDestination::PaneCwd,
            entry_kind: UploadEntryKind::File,
            mode: Some(0o644),
            root_index: Some(0),
        };
        let expected_tag = postcard::to_allocvec(&141u32).unwrap();
        let encoded = postcard::to_allocvec(&req).unwrap();
        assert_eq!(
            &encoded[..expected_tag.len()],
            expected_tag.as_slice(),
            "Request::UploadBeginCwd Postcard tag must stay 141"
        );
        let decoded: Request = postcard::from_bytes(&encoded).unwrap();
        match decoded {
            Request::UploadBeginCwd {
                pane,
                name,
                size,
                batch,
                destination,
                entry_kind,
                mode,
                root_index,
            } => {
                assert_eq!(pane, 1);
                assert_eq!(name, "proj/src/main.rs");
                assert_eq!(size, 12);
                let batch = batch.expect("batch must round-trip over postcard");
                assert_eq!(batch.id, "b1");
                assert_eq!(batch.index, 0);
                assert_eq!(batch.count, 2);
                assert_eq!(destination, UploadDestination::PaneCwd);
                assert_eq!(entry_kind, UploadEntryKind::File);
                assert_eq!(mode, Some(0o644));
                assert_eq!(root_index, Some(0));
            }
            other => panic!("unexpected variant: {other:?}"),
        }

        // Fixed JSON wire fixture contract.
        let expected_json = concat!(
            r#"{"UploadBeginCwd":{"#,
            r#""pane":1,"#,
            r#""name":"proj/src/main.rs","#,
            r#""size":12,"#,
            r#""batch":{"id":"b1","index":0,"count":2},"#,
            r#""destination":"pane_cwd","#,
            r#""entry_kind":"file","#,
            r#""mode":420,"#,
            r#""root_index":0"#,
            r#"}}"#
        );
        assert_eq!(serde_json::to_string(&req).unwrap(), expected_json);
        let from_json: Request = serde_json::from_str(expected_json).unwrap();
        match from_json {
            Request::UploadBeginCwd {
                pane,
                name,
                size,
                batch,
                destination,
                entry_kind,
                mode,
                root_index,
            } => {
                assert_eq!(pane, 1);
                assert_eq!(name, "proj/src/main.rs");
                assert_eq!(size, 12);
                let batch = batch.expect("batch must round-trip over JSON");
                assert_eq!(batch.id, "b1");
                assert_eq!(batch.index, 0);
                assert_eq!(batch.count, 2);
                assert_eq!(destination, UploadDestination::PaneCwd);
                assert_eq!(entry_kind, UploadEntryKind::File);
                assert_eq!(mode, Some(0o644));
                assert_eq!(root_index, Some(0));
            }
            other => panic!("unexpected JSON variant: {other:?}"),
        }

        // Relative path validation.
        assert_eq!(
            validate_upload_rel_path("dir/sub/file.txt").unwrap(),
            vec!["dir", "sub", "file.txt"]
        );
        assert_eq!(validate_upload_rel_path(".env").unwrap(), vec![".env"]);
        let max_depth = vec!["d"; MAX_UPLOAD_DEPTH].join("/");
        assert!(validate_upload_rel_path(&max_depth).is_ok());
        let too_deep = vec!["d"; MAX_UPLOAD_DEPTH + 1].join("/");
        assert!(validate_upload_rel_path(&too_deep).is_err());
        let long_seg = "a".repeat(MAX_UPLOAD_NAME_BYTES + 1);
        for bad in [
            "",
            "/abs/path",
            "trailing/",
            "a//b",
            ".",
            "..",
            "../escape",
            "a/../b",
            "a/./b",
            "a\\b",
            "a\0b",
            "a\nb",
            "a/\x1b[31mb",
            "a/\u{202E}b",
            "a/\u{200B}b",
            long_seg.as_str(),
        ] {
            assert!(
                validate_upload_rel_path(bad).is_err(),
                "expected rejection for {bad:?}"
            );
        }
    }

    #[test]
    fn pane_identity_wire_compat_and_uid_validation() {
        assert_eq!(CAP_PANE_UID, "pane-uid");
        assert!(
            !CAPABILITIES.contains(&CAP_PANE_UID),
            "CAP_PANE_UID is opt-in and must stay outside shared CAPABILITIES"
        );
        let info = PaneInfo {
            id: 7,
            title: "zsh".into(),
            alive: true,
            ..Default::default()
        };
        let ident = PaneIdentity::from_info(
            info,
            Some("zsh ~/code".into()),
            "0123456789abcdef0123456789abcdef".into(),
        );
        let resp = Response::PaneIdentity(ident.clone());
        let resp_bytes = postcard::to_allocvec(&resp).unwrap();
        assert_eq!(
            resp_bytes[0], 59,
            "Response::PaneIdentity postcard wire tag must stay pinned at 59"
        );
        let Response::PaneIdentity(decoded) = postcard::from_bytes(&resp_bytes).unwrap() else {
            panic!("expected Response::PaneIdentity");
        };
        assert_eq!(decoded.info.id, 7);
        assert_eq!(decoded.shell_title.as_deref(), Some("zsh ~/code"));
        assert_eq!(decoded.uid, "0123456789abcdef0123456789abcdef");

        let list_resp = Response::PanesWithIdentity(vec![ident.clone()]);
        let list_bytes = postcard::to_allocvec(&list_resp).unwrap();
        assert_eq!(
            list_bytes[0], 60,
            "Response::PanesWithIdentity postcard wire tag must stay pinned at 60"
        );
        let Response::PanesWithIdentity(list_decoded) = postcard::from_bytes(&list_bytes).unwrap()
        else {
            panic!("expected Response::PanesWithIdentity");
        };
        assert_eq!(list_decoded.len(), 1);
        assert_eq!(list_decoded[0].uid, "0123456789abcdef0123456789abcdef");

        let undo_resp = Response::UndoRestoredWithIdentity {
            panes: vec![ident.clone()],
        };
        let undo_bytes = postcard::to_allocvec(&undo_resp).unwrap();
        assert_eq!(
            undo_bytes[0], 61,
            "Response::UndoRestoredWithIdentity postcard wire tag must stay pinned at 61"
        );
        let Response::UndoRestoredWithIdentity {
            panes: undo_decoded,
        } = postcard::from_bytes(&undo_bytes).unwrap()
        else {
            panic!("expected Response::UndoRestoredWithIdentity");
        };
        assert_eq!(undo_decoded.len(), 1);
        assert_eq!(undo_decoded[0].info.id, 7);
        assert_eq!(undo_decoded[0].shell_title.as_deref(), Some("zsh ~/code"));
        assert_eq!(undo_decoded[0].uid, "0123456789abcdef0123456789abcdef");
        let undo_json = serde_json::to_value(&undo_resp).unwrap();
        assert_eq!(
            undo_json["UndoRestoredWithIdentity"]["panes"][0]["uid"].as_str(),
            Some("0123456789abcdef0123456789abcdef")
        );

        let ev = Event::PaneIdentity(ident.clone());
        let ev_bytes = postcard::to_allocvec(&ev).unwrap();
        assert_eq!(
            ev_bytes[0], 41,
            "Event::PaneIdentity postcard wire tag must stay pinned at 41"
        );
        let Event::PaneIdentity(ev_decoded) = postcard::from_bytes(&ev_bytes).unwrap() else {
            panic!("expected Event::PaneIdentity");
        };
        assert_eq!(ev_decoded.uid, "0123456789abcdef0123456789abcdef");

        let json_val = serde_json::to_value(&ev).unwrap();
        assert_eq!(
            json_val["PaneIdentity"]["uid"].as_str(),
            Some("0123456789abcdef0123456789abcdef")
        );

        assert!(is_valid_pane_uid("0123456789abcdef0123456789abcdef"));
        assert!(is_valid_pane_uid("pane_1-abc"));
        assert!(!is_valid_pane_uid(""));
        assert!(!is_valid_pane_uid("bad/uid"));
        assert!(!is_valid_pane_uid("bad uid"));
        assert!(!is_valid_pane_uid(&"a".repeat(MAX_PANE_UID_BYTES + 1)));
    }

    #[test]
    fn ios_builds_wire_tags_and_roundtrip() {
        assert_eq!(CAP_IOS_BUILDS, "ios-builds");
        assert!(CAPABILITIES.contains(&CAP_IOS_BUILDS));
        let app = IosApp {
            bundle_id: "com.example.app".into(),
            name: "Example".into(),
            version: "1.2".into(),
            build: "7".into(),
            note: Some("New button".into()),
            source: None,
        };
        let publish = IosBuildsRequest::Publish {
            ipa: "/tmp/app.ipa".into(),
            app: app.clone(),
            pane: Some(3),
        };
        let bytes = postcard::to_stdvec(&Request::IosBuilds(publish.clone())).unwrap();
        assert_eq!(
            postcard::take_from_bytes::<u32>(&bytes).unwrap().0,
            143,
            "Request::IosBuilds postcard tag must stay pinned"
        );
        let Request::IosBuilds(back) = postcard::from_bytes(&bytes).unwrap() else {
            panic!("expected Request::IosBuilds");
        };
        assert_eq!(back, publish);

        let list = IosBuildList {
            problem: None,
            url: Some("http://localhost:1/l/x/".into()),
            builds: vec![IosBuild {
                app,
                size: 9,
                published_ms: 1,
                url: Some("http://localhost:1/b/y/".into()),
            }],
        };
        let bytes = postcard::to_stdvec(&Response::IosBuilds(list.clone())).unwrap();
        assert_eq!(
            postcard::take_from_bytes::<u32>(&bytes).unwrap().0,
            65,
            "Response::IosBuilds postcard tag must stay pinned"
        );
        let Response::IosBuilds(back) = postcard::from_bytes(&bytes).unwrap() else {
            panic!("expected Response::IosBuilds");
        };
        assert_eq!(back, list);
    }

    #[test]
    fn hook_decision_wire_tags_and_roundtrip() {
        assert_eq!(CAP_HOOK_DECISION, "hook-decision");
        assert!(CAPABILITIES.contains(&CAP_HOOK_DECISION));

        let req = Request::AgentHookWithDecision {
            pane: 7,
            agent: "claude".into(),
            event: "permission-prompt".into(),
            session_id: Some("sess-1".into()),
            message: Some("Bash: cargo test".into()),
            transcript_path: None,
            pgrp: Some(1234),
            cwd: Some("/repo/app".into()),
        };
        let bytes = postcard::to_allocvec(&req).unwrap();
        let expected_tag = postcard::to_allocvec(&142u32).unwrap();
        assert!(
            bytes.starts_with(&expected_tag),
            "Request::AgentHookWithDecision Postcard tag must stay pinned at 142"
        );
        let Request::AgentHookWithDecision {
            pane,
            agent,
            event,
            message,
            cwd,
            ..
        } = postcard::from_bytes(&bytes).unwrap()
        else {
            panic!("expected Request::AgentHookWithDecision");
        };
        assert_eq!(pane, 7);
        assert_eq!(agent, "claude");
        assert_eq!(event, "permission-prompt");
        assert_eq!(message.as_deref(), Some("Bash: cargo test"));
        assert_eq!(cwd.as_deref(), Some("/repo/app"));

        let allow = Response::HookDecision(HookDecision::Allow);
        let allow_bytes = postcard::to_allocvec(&allow).unwrap();
        assert_eq!(
            allow_bytes[0], 62,
            "Response::HookDecision postcard wire tag must stay pinned at 62"
        );
        assert!(matches!(
            postcard::from_bytes::<Response>(&allow_bytes).unwrap(),
            Response::HookDecision(HookDecision::Allow)
        ));

        let deny = Response::HookDecision(HookDecision::Deny {
            message: Some("Blocked by policy".into()),
        });
        let deny_bytes = postcard::to_allocvec(&deny).unwrap();
        let Response::HookDecision(HookDecision::Deny { message: reason }) =
            postcard::from_bytes(&deny_bytes).unwrap()
        else {
            panic!("expected HookDecision::Deny");
        };
        assert_eq!(reason.as_deref(), Some("Blocked by policy"));
    }

    #[test]
    fn pane_status_wire_compat_and_cap_name() {
        assert_eq!(CAP_AGENT_STATUS_SINCE, "agent-status-since");
        assert!(
            !CAPABILITIES.contains(&CAP_AGENT_STATUS_SINCE),
            "CAP_AGENT_STATUS_SINCE is opt-in and must stay outside shared CAPABILITIES"
        );
        let info = PaneInfo {
            id: 9,
            title: "claude".into(),
            alive: true,
            agent: Some(AgentState {
                updated_at_ms: Some(1_800_000_000_500),
                status_since_ms: Some(1_800_000_000_100),
                name: "Claude Code".into(),
                kind: "claude".into(),
                status: AgentStatus::NeedsInput,
                session_id: Some("sess-1".into()),
                message: Some("Which option?".into()),
                turn_ms: None,
                turns: 2,
                hooked: true,
                topic: Some("Review".into()),
                permission: None,
            }),
            ..Default::default()
        };
        let status = PaneStatus::from_info(
            info,
            Some("zsh ~/code".into()),
            Some("0123456789abcdef".into()),
        );
        assert_eq!(status.updated_at_ms, Some(1_800_000_000_500));
        assert_eq!(status.status_since_ms, Some(1_800_000_000_100));

        let resp = Response::PaneStatus(status.clone());
        let resp_bytes = postcard::to_allocvec(&resp).unwrap();
        assert_eq!(
            resp_bytes[0], 63,
            "Response::PaneStatus postcard wire tag must stay pinned at 63"
        );
        let Response::PaneStatus(decoded) = postcard::from_bytes(&resp_bytes).unwrap() else {
            panic!("expected Response::PaneStatus");
        };
        assert_eq!(decoded.info.id, 9);
        assert_eq!(decoded.status_since_ms, Some(1_800_000_000_100));
        assert_eq!(decoded.updated_at_ms, Some(1_800_000_000_500));
        assert_eq!(decoded.shell_title.as_deref(), Some("zsh ~/code"));
        assert_eq!(decoded.uid.as_deref(), Some("0123456789abcdef"));

        let list_resp = Response::PanesWithStatus(vec![status.clone()]);
        let list_bytes = postcard::to_allocvec(&list_resp).unwrap();
        assert_eq!(
            list_bytes[0], 64,
            "Response::PanesWithStatus postcard wire tag must stay pinned at 64"
        );
        let Response::PanesWithStatus(list_decoded) = postcard::from_bytes(&list_bytes).unwrap()
        else {
            panic!("expected Response::PanesWithStatus");
        };
        assert_eq!(list_decoded.len(), 1);
        assert_eq!(list_decoded[0].status_since_ms, Some(1_800_000_000_100));

        let ev = Event::PaneStatus(status.clone());
        let ev_bytes = postcard::to_allocvec(&ev).unwrap();
        assert_eq!(
            ev_bytes[0], 42,
            "Event::PaneStatus postcard wire tag must stay pinned at 42"
        );
        let Event::PaneStatus(ev_decoded) = postcard::from_bytes(&ev_bytes).unwrap() else {
            panic!("expected Event::PaneStatus");
        };
        assert_eq!(ev_decoded.status_since_ms, Some(1_800_000_000_100));

        let json_val = serde_json::to_value(&ev).unwrap();
        assert_eq!(
            json_val["PaneStatus"]["status_since_ms"].as_u64(),
            Some(1_800_000_000_100)
        );
        assert_eq!(
            json_val["PaneStatus"]["updated_at_ms"].as_u64(),
            Some(1_800_000_000_500)
        );
        assert!(
            json_val["PaneStatus"]["info"]["agent"]
                .get("status_since_ms")
                .is_none()
        );
    }
}
