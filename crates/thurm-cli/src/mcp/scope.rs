//! Fail-closed workspace, pane, todo-list, and URL authorization for `thurm mcp`.

use std::collections::HashSet;
use std::fmt;
use std::sync::Mutex;

use serde_json::{Value, json};
use thurm_client::{Client, ClientError};
use thurm_proto::{
    ENV_PANE_ID, Layout, PaneId, Request, Response, TabLayout, TodoListKey, WindowLayout,
};

use super::McpArgs;

/// Maximum UTF-8 byte length accepted by `browser_open` for a URL.
pub(crate) const MAX_BROWSER_URL_BYTES: usize = 8192;

/// Active authorization boundary for an MCP session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ScopeMode {
    /// Pinned to a single local workspace (`ws.host.is_none() && ws.id != 0`).
    Workspace { id: u64, name: String },
    /// Pinned strictly to `anchor` plus child panes spawned via `pane_split` in this session.
    PaneScoped {
        anchor: PaneId,
        anchor_ws: Option<u64>,
    },
    /// Explicit `--allow-all-workspaces` opt-in.
    AllWorkspaces,
}

/// Typed authorization / resolution errors raised by scope checks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ScopeError {
    /// Invalid or missing parameters (maps to JSON-RPC `-32602`).
    InvalidParams(String),
    /// Target pane, workspace, or named todo list is outside the authorized scope.
    ForbiddenWorkspace(String),
    /// Target pane does not exist on the daemon.
    PaneNotFound(PaneId),
    /// Missing or invalid daemon state required to resolve the requested scope.
    InvalidState(String),
    /// Underlying daemon transport or unexpected response error.
    DaemonError(String),
}

impl fmt::Display for ScopeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidParams(msg)
            | Self::ForbiddenWorkspace(msg)
            | Self::InvalidState(msg)
            | Self::DaemonError(msg) => f.write_str(msg),
            Self::PaneNotFound(pane) => write!(f, "pane {pane} not found"),
        }
    }
}

impl std::error::Error for ScopeError {}

/// Holds the immutable session scope alongside the bounded set of panes spawned in this session.
pub(crate) struct AuthorizedScope {
    pub(super) delegation: Option<super::delegation::Grant>,
    pub(crate) mode: ScopeMode,
    /// Only `Some` when explicit `--pane` was passed, or implicit local `$THURM_PANE_ID` was used.
    /// `None` for `--workspace`, `--allow-all-workspaces`, and `--remote` without `--pane`.
    pub(crate) anchor_pane: Option<PaneId>,
    pub(crate) allowed_todo_lists: HashSet<String>,
    /// Child panes spawned by `pane_split` during this MCP session (usable before `GetLayout`
    /// saves). Never locked across `Client::request`.
    session_panes: Mutex<HashSet<PaneId>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Placement {
    NotInLayout,
    LocalWorkspace(u64),
    Quick,
    UnassignedWindow(usize),
    RemoteWorkspace,
}

impl AuthorizedScope {
    /// Validates and collects `--todo-list` names into normalized `TodoListKey::Named` strings.
    pub(crate) fn validate_todo_lists(raw: &[String]) -> Result<HashSet<String>, ScopeError> {
        let mut set = HashSet::with_capacity(raw.len());
        for name in raw {
            match TodoListKey::named(name).map_err(ScopeError::InvalidParams)? {
                TodoListKey::Named(norm) => {
                    set.insert(norm);
                }
                TodoListKey::Pane(_) => unreachable!(),
            }
        }
        Ok(set)
    }

    /// Resolves the fail-closed session scope against the connected daemon.
    pub(crate) fn resolve(
        client: &Client,
        args: &McpArgs,
        remote: bool,
        env_pane_id: Option<&str>,
    ) -> Result<Self, ScopeError> {
        let allowed_todo_lists = Self::validate_todo_lists(&args.todo_list)?;

        if args.allow_all_workspaces {
            return Ok(Self {
                mode: ScopeMode::AllWorkspaces,
                anchor_pane: None,
                allowed_todo_lists,
                delegation: None,
                session_panes: Mutex::new(HashSet::new()),
            });
        }

        match (&args.workspace, args.pane) {
            (Some(ws_spec), Some(pane)) => {
                let layout = fetch_layout(client)?.ok_or_else(|| {
                    ScopeError::InvalidState(
                        "cannot resolve --workspace: daemon returned no layout".into(),
                    )
                })?;
                let _ = resolve_workspace(&layout, ws_spec)?;
                verify_pane_exists(client, pane)?;
                Self::resolve_from_parts(
                    Some(ws_spec),
                    Some(pane),
                    false,
                    remote,
                    None,
                    allowed_todo_lists,
                    Some(&layout),
                    true,
                )
            }
            (Some(ws_spec), None) => {
                let layout = fetch_layout(client)?.ok_or_else(|| {
                    ScopeError::InvalidState(
                        "cannot resolve --workspace: daemon returned no layout".into(),
                    )
                })?;
                // Never read `$THURM_PANE_ID` when `--workspace` is specified without `--pane`.
                Self::resolve_from_parts(
                    Some(ws_spec),
                    None,
                    false,
                    remote,
                    None,
                    allowed_todo_lists,
                    Some(&layout),
                    false,
                )
            }
            (None, Some(pane)) => {
                verify_pane_exists(client, pane)?;
                let layout = fetch_layout(client)?;
                Self::resolve_from_parts(
                    None,
                    Some(pane),
                    false,
                    remote,
                    None,
                    allowed_todo_lists,
                    layout.as_ref(),
                    true,
                )
            }
            (None, None) => {
                if remote {
                    return Err(ScopeError::InvalidParams(format!(
                        "--remote requires --pane, --workspace, or --allow-all-workspaces \
                         (${ENV_PANE_ID} refers to the local daemon)"
                    )));
                }
                let pane = parse_env_pane_id(env_pane_id)?;
                verify_pane_exists(client, pane)?;
                let layout = fetch_layout(client)?;
                Self::resolve_from_parts(
                    None,
                    None,
                    false,
                    false,
                    Some(pane),
                    allowed_todo_lists,
                    layout.as_ref(),
                    true,
                )
            }
        }
    }

    /// Pure scope construction after daemon queries (`PaneInfo` / `GetLayout`) have completed.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn resolve_from_parts(
        workspace: Option<&str>,
        explicit_pane: Option<PaneId>,
        allow_all_workspaces: bool,
        remote: bool,
        implicit_env_pane: Option<PaneId>,
        allowed_todo_lists: HashSet<String>,
        layout: Option<&Layout>,
        pane_verified_exists: bool,
    ) -> Result<Self, ScopeError> {
        if allow_all_workspaces {
            return Ok(Self {
                mode: ScopeMode::AllWorkspaces,
                anchor_pane: None,
                allowed_todo_lists,
                delegation: None,
                session_panes: Mutex::new(HashSet::new()),
            });
        }

        match (workspace, explicit_pane) {
            (Some(ws_spec), Some(pane)) => {
                if !pane_verified_exists {
                    return Err(ScopeError::PaneNotFound(pane));
                }
                let layout = layout.ok_or_else(|| {
                    ScopeError::InvalidState(
                        "cannot resolve --workspace: daemon returned no layout".into(),
                    )
                })?;
                let (ws_id, ws_name) = resolve_workspace(layout, ws_spec)?;
                let members = workspace_panes(layout, ws_id);
                if !members.contains(&pane) {
                    return Err(ScopeError::ForbiddenWorkspace(format!(
                        "pane {pane} does not belong to local workspace {ws_id} ({ws_name:?})"
                    )));
                }
                Ok(Self {
                    mode: ScopeMode::PaneScoped {
                        anchor: pane,
                        anchor_ws: Some(ws_id),
                    },
                    anchor_pane: Some(pane),
                    allowed_todo_lists,
                    delegation: None,
                    session_panes: Mutex::new(HashSet::new()),
                })
            }
            (Some(ws_spec), None) => {
                let layout = layout.ok_or_else(|| {
                    ScopeError::InvalidState(
                        "cannot resolve --workspace: daemon returned no layout".into(),
                    )
                })?;
                let (ws_id, ws_name) = resolve_workspace(layout, ws_spec)?;
                Ok(Self {
                    mode: ScopeMode::Workspace {
                        id: ws_id,
                        name: ws_name,
                    },
                    // Explicitly None when `--workspace` is passed without `--pane`.
                    anchor_pane: None,
                    allowed_todo_lists,
                    delegation: None,
                    session_panes: Mutex::new(HashSet::new()),
                })
            }
            (None, Some(pane)) => {
                if !pane_verified_exists {
                    return Err(ScopeError::PaneNotFound(pane));
                }
                let anchor_ws = layout.and_then(|l| local_pane_workspace(l, pane).map(|(id, _)| id));
                Ok(Self {
                    mode: ScopeMode::PaneScoped {
                        anchor: pane,
                        anchor_ws,
                    },
                    anchor_pane: Some(pane),
                    allowed_todo_lists,
                    delegation: None,
                    session_panes: Mutex::new(HashSet::new()),
                })
            }
            (None, None) => {
                if remote {
                    return Err(ScopeError::InvalidParams(format!(
                        "--remote requires --pane, --workspace, or --allow-all-workspaces \
                         (${ENV_PANE_ID} refers to the local daemon)"
                    )));
                }
                let pane = implicit_env_pane.ok_or_else(|| {
                    ScopeError::InvalidParams(format!(
                        "no scope specified and ${ENV_PANE_ID} is missing or invalid; \
                         pass --pane, --workspace, or --allow-all-workspaces"
                    ))
                })?;
                if !pane_verified_exists {
                    return Err(ScopeError::PaneNotFound(pane));
                }
                if let Some((ws_id, ws_name)) = layout.and_then(|l| local_pane_workspace(l, pane)) {
                    Ok(Self {
                        mode: ScopeMode::Workspace {
                            id: ws_id,
                            name: ws_name,
                        },
                        anchor_pane: Some(pane),
                        allowed_todo_lists,
                        delegation: None,
                        session_panes: Mutex::new(HashSet::new()),
                    })
                } else {
                    // Fail closed to single-pane scope when layout is absent or pane is not in
                    // any local workspace (e.g. headless daemon, quick terminal, workspace == 0).
                    Ok(Self {
                        mode: ScopeMode::PaneScoped {
                            anchor: pane,
                            anchor_ws: None,
                        },
                        anchor_pane: Some(pane),
                        allowed_todo_lists,
                        delegation: None,
                        session_panes: Mutex::new(HashSet::new()),
                    })
                }
            }
        }
    }

    /// Resolves an optional `pane` argument against `self.anchor_pane` (never falls back to
    /// `$THURM_PANE_ID`).
    pub(crate) fn resolve_target_pane(&self, pane: Option<PaneId>) -> Result<PaneId, ScopeError> {
        pane.or(self.anchor_pane).ok_or_else(|| {
            ScopeError::InvalidParams("'pane' is required when no anchor pane is active".into())
        })
    }

    /// Resolves a todo target from `(pane, list)` without reading `$THURM_TODO_LIST` or
    /// `$THURM_PANE_ID`.
    pub(crate) fn resolve_todo_key(
        &self,
        pane: Option<PaneId>,
        list: Option<&str>,
    ) -> Result<TodoListKey, ScopeError> {
        if pane.is_some() && list.is_some() {
            return Err(ScopeError::InvalidParams(
                "'pane' and 'list' are mutually exclusive".into(),
            ));
        }
        if let Some(name) = list {
            return TodoListKey::named(name).map_err(ScopeError::InvalidParams);
        }
        if let Some(id) = pane {
            return Ok(TodoListKey::Pane(id));
        }
        self.anchor_pane.map(TodoListKey::Pane).ok_or_else(|| {
            ScopeError::InvalidParams(
                "'pane' or 'list' is required when no anchor pane is active".into(),
            )
        })
    }

    /// Records a child pane created by `pane_split` in this session so it is usable before the
    /// GUI saves the updated layout.
    pub(crate) fn register_session_pane(&self, pane: PaneId) {
        if !matches!(self.mode, ScopeMode::AllWorkspaces) {
            let mut guard = self
                .session_panes
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            guard.insert(pane);
        }
    }

    /// Evicts a pane from `session_panes` (e.g. immediately on `pane_close`).
    pub(crate) fn evict_session_pane(&self, pane: PaneId) {
        let mut guard = self
            .session_panes
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard.remove(&pane);
    }

    /// Returns a snapshot copy of currently tracked `session_panes` (for testing/diagnostics).
    #[cfg(test)]
    pub(crate) fn session_panes_snapshot(&self) -> HashSet<PaneId> {
        self.session_panes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Authorizes an operation targeting `pane` BEFORE forwarding any underlying daemon request.
    pub(crate) fn authorize_pane(&self, client: &Client, pane: PaneId) -> Result<(), ScopeError> {
        if matches!(self.mode, ScopeMode::AllWorkspaces) {
            verify_pane_exists(client, pane)?;
            return Ok(());
        }
        let live_panes = fetch_live_panes(client)?;
        let layout = fetch_layout(client)?;
        self.check_pane_with_snapshot(pane, &live_panes, layout.as_ref())
    }

    /// Authorizes an operation targeting `key` BEFORE forwarding any `Todo*` daemon request.
    pub(crate) fn authorize_todo_key(
        &self,
        client: &Client,
        key: &TodoListKey,
    ) -> Result<(), ScopeError> {
        match key {
            TodoListKey::Pane(pane) => self.authorize_pane(client, *pane),
            TodoListKey::Named(name) => {
                key.validate().map_err(ScopeError::InvalidParams)?;
                if !self.is_named_todo_allowed(name) {
                    return Err(ScopeError::ForbiddenWorkspace(format!(
                        "shared todo list {name:?} is not authorized in this scope \
                         (pass --todo-list {name:?} or --allow-all-workspaces)"
                    )));
                }
                Ok(())
            }
        }
    }

    /// Evaluates authorization for `pane` given already-fetched `ListPanes` and `GetLayout`
    /// snapshots. Briefly locks `session_panes`, never across RPCs.
    pub(crate) fn check_pane_with_snapshot(
        &self,
        pane: PaneId,
        live_panes: &HashSet<PaneId>,
        layout: Option<&Layout>,
    ) -> Result<(), ScopeError> {
        if matches!(self.mode, ScopeMode::AllWorkspaces) {
            return if live_panes.contains(&pane) {
                Ok(())
            } else {
                Err(ScopeError::PaneNotFound(pane))
            };
        }

        let allowed = self.is_pane_allowed(pane, live_panes, layout);
        if allowed {
            if live_panes.contains(&pane) {
                Ok(())
            } else {
                Err(ScopeError::PaneNotFound(pane))
            }
        } else if live_panes.contains(&pane)
            || layout.is_some_and(|l| layout_mentions_pane(l, pane))
        {
            Err(ScopeError::ForbiddenWorkspace(format!(
                "pane {pane} is outside the authorized scope"
            )))
        } else {
            Err(ScopeError::PaneNotFound(pane))
        }
    }

    /// Prunes dead/drifted `session_panes` against `(live_panes, layout)` and returns whether
    /// `pane` is currently permitted by this scope.
    pub(crate) fn is_pane_allowed(
        &self,
        pane: PaneId,
        live_panes: &HashSet<PaneId>,
        layout: Option<&Layout>,
    ) -> bool {
        match &self.mode {
            ScopeMode::AllWorkspaces => true,
            ScopeMode::Workspace { id: ws_id, .. } => {
                let mut guard = self
                    .session_panes
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                prune_session_panes(&mut guard, live_panes, layout, |id, l| {
                    matches!(placement_of(l, id), Placement::NotInLayout)
                        || matches!(placement_of(l, id), Placement::LocalWorkspace(w) if w == *ws_id)
                });

                if layout.is_some_and(|l| workspace_panes(l, *ws_id).contains(&pane)) {
                    return true;
                }
                guard.contains(&pane)
            }
            ScopeMode::PaneScoped { anchor, anchor_ws } => {
                let mut guard = self
                    .session_panes
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                prune_session_panes(&mut guard, live_panes, layout, |id, l| {
                    session_pane_valid_for_pane_scoped(id, l, *anchor, *anchor_ws)
                });

                pane == *anchor || guard.contains(&pane)
            }
        }
    }

    /// Returns whether a shared `TodoListKey::Named(name)` checklist is permitted.
    pub(crate) fn is_named_todo_allowed(&self, name: &str) -> bool {
        match self.mode {
            ScopeMode::AllWorkspaces => true,
            ScopeMode::Workspace { .. } | ScopeMode::PaneScoped { .. } => {
                self.allowed_todo_lists.contains(name)
            }
        }
    }

    /// Filters `TodoListAll` results against this scope.
    pub(crate) fn is_todo_key_allowed(
        &self,
        key: &TodoListKey,
        live_panes: &HashSet<PaneId>,
        layout: Option<&Layout>,
    ) -> bool {
        match key {
            TodoListKey::Pane(pane) => {
                if matches!(self.mode, ScopeMode::AllWorkspaces) {
                    true
                } else {
                    live_panes.contains(pane) && self.is_pane_allowed(*pane, live_panes, layout)
                }
            }
            TodoListKey::Named(name) => self.is_named_todo_allowed(name),
        }
    }

    /// Returns a JSON summary of the active scope for `panes_list` and `initialize`.
    pub(crate) fn describe_json(&self) -> Value {
        match &self.mode {
            ScopeMode::Workspace { id, name } => json!({
                "mode": "workspace",
                "workspace_id": id,
                "workspace_name": name,
                "anchor_pane": self.anchor_pane,
            }),
            ScopeMode::PaneScoped { anchor, anchor_ws } => json!({
                "mode": "pane",
                "anchor_pane": anchor,
                "workspace_id": anchor_ws,
            }),
            ScopeMode::AllWorkspaces => json!({
                "mode": "all_workspaces",
                "anchor_pane": self.anchor_pane,
            }),
        }
    }
}

fn session_pane_valid_for_pane_scoped(
    id: PaneId,
    layout: &Layout,
    anchor: PaneId,
    anchor_ws: Option<u64>,
) -> bool {
    match placement_of(layout, id) {
        Placement::NotInLayout => true,
        Placement::LocalWorkspace(w) => anchor_ws == Some(w),
        Placement::Quick | Placement::RemoteWorkspace => false,
        Placement::UnassignedWindow(win_idx) => {
            anchor_ws.is_none()
                && layout
                    .windows
                    .get(win_idx)
                    .is_some_and(|w| window_contains_local_pane(w, anchor))
        }
    }
}

fn prune_session_panes(
    session_panes: &mut HashSet<PaneId>,
    live_panes: &HashSet<PaneId>,
    layout: Option<&Layout>,
    keep_in_layout: impl Fn(PaneId, &Layout) -> bool,
) {
    session_panes.retain(|&id| {
        if !live_panes.contains(&id) {
            return false;
        }
        match layout {
            Some(l) => keep_in_layout(id, l),
            None => true,
        }
    });
}

/// Parses an environment `$THURM_PANE_ID` string into a `PaneId`.
pub(crate) fn parse_env_pane_id(raw: Option<&str>) -> Result<PaneId, ScopeError> {
    raw.map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(|s| s.parse::<PaneId>().ok())
        .ok_or_else(|| {
            ScopeError::InvalidParams(format!(
                "not running inside Thurm (missing or invalid ${ENV_PANE_ID}); \
                 pass --pane, --workspace, or --allow-all-workspaces"
            ))
        })
}

/// Fetches and parses `Request::GetLayout` from the daemon.
pub(crate) fn fetch_layout(client: &Client) -> Result<Option<Layout>, ScopeError> {
    match client.request(Request::GetLayout) {
        Ok(Response::Layout(Some(raw))) => serde_json::from_str::<Layout>(&raw)
            .map(Some)
            .map_err(|e| ScopeError::InvalidState(format!("daemon returned invalid layout JSON: {e}"))),
        Ok(Response::Layout(None)) => Ok(None),
        Ok(other) => Err(ScopeError::DaemonError(format!(
            "unexpected GetLayout response: {other:?}"
        ))),
        Err(e) => Err(ScopeError::DaemonError(e.to_string())),
    }
}

/// Fetches live `PaneId`s from `Request::ListPanes`.
pub(crate) fn fetch_live_panes(client: &Client) -> Result<HashSet<PaneId>, ScopeError> {
    match client.request(Request::ListPanes) {
        Ok(Response::Panes(panes)) => Ok(panes.into_iter().map(|p| p.id).collect()),
        Ok(other) => Err(ScopeError::DaemonError(format!(
            "unexpected ListPanes response: {other:?}"
        ))),
        Err(e) => Err(ScopeError::DaemonError(e.to_string())),
    }
}

fn verify_pane_exists(client: &Client, pane: PaneId) -> Result<(), ScopeError> {
    match client.request(Request::PaneInfo { pane }) {
        Ok(Response::PaneInfo(_)) => Ok(()),
        Ok(other) => Err(ScopeError::DaemonError(format!(
            "unexpected PaneInfo response: {other:?}"
        ))),
        Err(ClientError::Daemon(_)) => Err(ScopeError::PaneNotFound(pane)),
        Err(e) => Err(ScopeError::DaemonError(e.to_string())),
    }
}

/// Unambiguously resolves `--workspace <ID_OR_NAME>` against local workspaces (`host.is_none() &&
/// id != 0`). Fails closed if missing, remote, or ambiguous.
pub(crate) fn resolve_workspace(layout: &Layout, spec: &str) -> Result<(u64, String), ScopeError> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return Err(ScopeError::InvalidParams(
            "workspace identifier cannot be empty".into(),
        ));
    }

    if let Ok(id) = trimmed.parse::<u64>() {
        if id == 0 {
            return Err(ScopeError::ForbiddenWorkspace(
                "workspace 0 is not a valid local workspace".into(),
            ));
        }
        let local_id_matches: Vec<_> = layout
            .workspaces
            .iter()
            .filter(|ws| ws.host.is_none() && ws.id == id)
            .collect();
        if local_id_matches.len() == 1 {
            let ws = local_id_matches[0];
            return Ok((ws.id, ws.name.clone()));
        }
        if local_id_matches.len() > 1 {
            return Err(ScopeError::InvalidState(format!(
                "workspace id {id} is duplicated in layout"
            )));
        }
        if layout
            .workspaces
            .iter()
            .any(|ws| ws.host.is_some() && ws.id == id)
        {
            return Err(ScopeError::ForbiddenWorkspace(format!(
                "workspace {id} is a remote workspace and cannot be used as local scope"
            )));
        }
    }

    let local_name_matches: Vec<_> = layout
        .workspaces
        .iter()
        .filter(|ws| ws.host.is_none() && ws.id != 0 && ws.name == trimmed)
        .collect();
    match local_name_matches.len() {
        1 => {
            let ws = local_name_matches[0];
            Ok((ws.id, ws.name.clone()))
        }
        n if n > 1 => Err(ScopeError::InvalidParams(format!(
            "workspace name {trimmed:?} is ambiguous ({n} local workspaces share this name); pass numeric workspace ID"
        ))),
        _ => {
            if layout
                .workspaces
                .iter()
                .any(|ws| ws.host.is_some() && ws.name == trimmed)
            {
                Err(ScopeError::ForbiddenWorkspace(format!(
                    "workspace {trimmed:?} is a remote workspace and cannot be used as local scope"
                )))
            } else {
                Err(ScopeError::ForbiddenWorkspace(format!(
                    "local workspace {trimmed:?} not found in layout"
                )))
            }
        }
    }
}

/// Returns all local panes (`host.is_none()`) belonging to local workspace `ws_id` (`ws_id != 0`),
/// defined only when `layout.workspaces` contains a local `Workspace` with `id == ws_id &&
/// host.is_none()`, as the union of `TabLayout::panes` across shown `WindowLayout.tabs` (`win.workspace == ws_id`)
/// and hidden `ws.tabs`. Ignores remote leaves and `TabLayout.wall` backups.
pub(crate) fn workspace_panes(layout: &Layout, ws_id: u64) -> HashSet<PaneId> {
    let mut out = HashSet::new();
    if ws_id == 0 {
        return out;
    }
    let Some(ws) = layout
        .workspaces
        .iter()
        .find(|w| w.id == ws_id && w.host.is_none())
    else {
        return out;
    };

    let mut buf = Vec::new();
    for tab in &ws.tabs {
        tab.panes(&mut buf);
    }
    for win in &layout.windows {
        if win.workspace == ws_id {
            for tab in &win.tabs {
                tab.panes(&mut buf);
            }
        }
    }
    out.extend(buf);
    out
}

/// Finds the local workspace `(id, name)` containing local pane `pane`, ignoring remote leaves,
/// remote workspaces, `quick`, `WindowLayout.workspace == 0`, and `TabLayout.wall` backups.
pub(crate) fn local_pane_workspace(layout: &Layout, pane: PaneId) -> Option<(u64, String)> {
    for ws in &layout.workspaces {
        if ws.host.is_none() && ws.id != 0 && workspace_panes(layout, ws.id).contains(&pane) {
            return Some((ws.id, ws.name.clone()));
        }
    }
    None
}

fn window_contains_local_pane(win: &WindowLayout, pane: PaneId) -> bool {
    let mut buf = Vec::new();
    for tab in &win.tabs {
        tab.panes(&mut buf);
        if buf.contains(&pane) {
            return true;
        }
        buf.clear();
    }
    false
}

/// Determines where `layout` places a local pane `pane` (ignoring remote leaves whose numeric IDs
/// may collide with local panes, and ignoring `TabLayout.wall` backups).
fn placement_of(layout: &Layout, pane: PaneId) -> Placement {
    for ws in &layout.workspaces {
        if ws.host.is_none() && ws.id != 0 && workspace_panes(layout, ws.id).contains(&pane) {
            return Placement::LocalWorkspace(ws.id);
        }
    }

    if let Some(quick) = &layout.quick {
        let mut buf = Vec::new();
        quick.panes(&mut buf);
        if buf.contains(&pane) {
            return Placement::Quick;
        }
    }

    for (idx, win) in layout.windows.iter().enumerate() {
        let known_ws = layout
            .workspaces
            .iter()
            .find(|w| w.id == win.workspace && win.workspace != 0);
        match known_ws {
            Some(ws) if ws.host.is_some() => {
                if window_contains_local_pane(win, pane) {
                    return Placement::RemoteWorkspace;
                }
            }
            Some(_) => {}
            None => {
                if window_contains_local_pane(win, pane) {
                    return Placement::UnassignedWindow(idx);
                }
            }
        }
    }

    for ws in &layout.workspaces {
        if ws.host.is_some() {
            let mut buf = Vec::new();
            for tab in &ws.tabs {
                tab.panes(&mut buf);
            }
            if buf.contains(&pane) {
                return Placement::RemoteWorkspace;
            }
        }
    }

    Placement::NotInLayout
}

/// Checks whether `pane` appears anywhere in `layout` (including remote leaves and `wall`
/// backups) so unauthorized references to them report `FORBIDDEN_WORKSPACE`.
fn layout_mentions_pane(layout: &Layout, pane: PaneId) -> bool {
    let mut tabs = layout
        .windows
        .iter()
        .flat_map(|w| &w.tabs)
        .chain(layout.workspaces.iter().flat_map(|w| &w.tabs))
        .chain(&layout.quick);
    tabs.any(|t| tab_mentions_pane(t, pane))
}

fn tab_mentions_pane(tab: &TabLayout, pane: PaneId) -> bool {
    let mut leaves = Vec::new();
    tab.root.leaves(&mut leaves);
    if leaves.iter().any(|(_, id)| *id == pane) {
        return true;
    }
    if tab.floating.iter().any(|f| f.id == pane) {
        return true;
    }
    if let Some(wall) = &tab.wall
        && wall.iter().any(|origin| tab_mentions_pane(&origin.tab, pane))
    {
        return true;
    }
    false
}

/// Validates a URL for `browser_open`: strictly `http://` or `https://` (case-insensitive) with
/// a non-empty authority/host, `<= 8192` bytes, and no control characters or Unicode
/// line/paragraph separators (`\u{2028}`, `\u{2029}`).
pub(crate) fn validate_browser_url(raw: &str) -> Result<(), String> {
    if raw.is_empty() {
        return Err("url cannot be empty".into());
    }
    if raw.len() > MAX_BROWSER_URL_BYTES {
        return Err(format!(
            "url exceeds maximum length of {MAX_BROWSER_URL_BYTES} bytes"
        ));
    }
    if raw
        .chars()
        .any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))
    {
        return Err("url must not contain control or line-separator characters".into());
    }

    let rest = if raw
        .get(..8)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("https://"))
    {
        &raw[8..]
    } else if raw
        .get(..7)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("http://"))
    {
        &raw[7..]
    } else {
        return Err("url must use http:// or https:// scheme".into());
    };

    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() {
        return Err("url must include a non-empty host".into());
    }
    if authority.chars().any(char::is_whitespace) {
        return Err("url host must not contain whitespace".into());
    }

    let host_port = match authority.rsplit_once('@') {
        Some((_, host_part)) => host_part,
        None => authority,
    };
    if host_port.is_empty() {
        return Err("url must include a non-empty host".into());
    }

    if let Some(after_open) = host_port.strip_prefix('[') {
        let Some((inner, after_close)) = after_open.split_once(']') else {
            return Err("url contains malformed IPv6 host".into());
        };
        if inner.is_empty() {
            return Err("url must include a non-empty host".into());
        }
        if !after_close.is_empty() {
            let Some(port) = after_close.strip_prefix(':') else {
                return Err("url contains invalid host suffix".into());
            };
            if port.is_empty() || !port.chars().all(|c| c.is_ascii_digit()) {
                return Err("url contains invalid port".into());
            }
        }
    } else if let Some((host, port)) = host_port.split_once(':') {
        if host.is_empty() {
            return Err("url must include a non-empty host".into());
        }
        if port.is_empty() || !port.chars().all(|c| c.is_ascii_digit()) {
            return Err("url contains invalid port".into());
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixStream;
    use std::sync::Arc;
    use thurm_proto::layout::Workspace;
    use thurm_proto::{
        Envelope, FloatingPane, LayoutNode, PaneInfo, PaneSize, ServerMessage, SplitDir,
        WallOrigin, codec,
    };

    fn simple_tab(root: LayoutNode, focused: PaneId) -> TabLayout {
        TabLayout {
            title: None,
            root,
            focused,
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
        }
    }

    fn rich_layout() -> Layout {
        // Workspace A (id=1, "alpha"): shown in WindowLayout, panes 1 & 2,
        // plus remote leaf (host="devbox", id=99), plus wall backup (id=98).
        // Workspace B (id=2, "beta"): hidden in Workspace.tabs, panes 3 & 4.
        // Quick terminal: pane 5.
        // Remote workspace (id=3, host="devbox"): pane 6.
        let mut wall_tab = simple_tab(
            LayoutNode::Split {
                dir: SplitDir::Right,
                ratio: 0.5,
                first: Box::new(LayoutNode::local(1)),
                second: Box::new(LayoutNode::local(2)),
            },
            1,
        );
        wall_tab.wall = Some(vec![WallOrigin {
            index: 0,
            after: None,
            tab: simple_tab(LayoutNode::local(98), 98),
        }]);
        let remote_leaf_tab = simple_tab(
            LayoutNode::Pane {
                id: 99,
                host: Some("devbox".into()),
            },
            99,
        );

        Layout {
            windows: vec![WindowLayout {
                frame: None,
                tabs: vec![wall_tab, remote_leaf_tab],
                selected_tab: 0,
                fullscreen: false,
                workspace: 1,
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
                    tabs: vec![simple_tab(
                        LayoutNode::Split {
                            dir: SplitDir::Down,
                            ratio: 0.5,
                            first: Box::new(LayoutNode::local(3)),
                            second: Box::new(LayoutNode::local(4)),
                        },
                        3,
                    )],
                    ..Default::default()
                },
                Workspace {
                    id: 3,
                    name: "devbox".into(),
                    tabs: vec![simple_tab(
                        LayoutNode::Pane {
                            id: 6,
                            host: Some("devbox".into()),
                        },
                        6,
                    )],
                    host: Some("devbox".into()),
                    ..Default::default()
                },
            ],
            quick: Some(simple_tab(LayoutNode::local(5), 5)),
        }
    }

    #[test]
    fn workspace_panes_collects_shown_and_hidden_and_ignores_remote_and_wall() {
        let layout = rich_layout();
        let ws1 = workspace_panes(&layout, 1);
        assert_eq!(ws1, HashSet::from([1, 2]));
        assert!(!ws1.contains(&98), "wall backup must be excluded");
        assert!(!ws1.contains(&99), "remote leaf must be excluded");

        let ws2 = workspace_panes(&layout, 2);
        assert_eq!(ws2, HashSet::from([3, 4]));

        let ws3 = workspace_panes(&layout, 3);
        assert!(ws3.is_empty(), "remote workspace must yield no local panes");
        assert!(workspace_panes(&layout, 0).is_empty());
    }

    #[test]
    fn colliding_remote_leaf_id_does_not_evict_or_confuse_local_pane() {
        let mut layout = rich_layout();
        // Add a remote leaf with colliding numeric ID 1 inside a remote workspace, and also
        // a remote floating pane with ID 2 inside Workspace 1.
        layout.windows[0].tabs[0].floating.push(FloatingPane {
            id: 20,
            host: Some("devbox".into()),
            frame: [0.1, 0.1, 0.3, 0.3],
            zoomed: false,
            cells: None,
            minimized: false,
            chip: None,
        });
        layout.workspaces[2].tabs.push(simple_tab(
            LayoutNode::Pane {
                id: 1,
                host: Some("devbox".into()),
            },
            1,
        ));

        assert_eq!(
            local_pane_workspace(&layout, 1),
            Some((1, "alpha".to_owned()))
        );
        assert_eq!(placement_of(&layout, 1), Placement::LocalWorkspace(1));
        assert!(!workspace_panes(&layout, 1).contains(&20));
    }

    #[test]
    fn workspace_resolution_handles_id_name_ambiguity_and_remote() {
        let mut layout = rich_layout();
        assert_eq!(resolve_workspace(&layout, "1"), Ok((1, "alpha".into())));
        assert_eq!(resolve_workspace(&layout, "alpha"), Ok((1, "alpha".into())));
        assert_eq!(resolve_workspace(&layout, "beta"), Ok((2, "beta".into())));

        // Missing or workspace 0 fails closed.
        assert!(matches!(
            resolve_workspace(&layout, "0"),
            Err(ScopeError::ForbiddenWorkspace(_))
        ));
        assert!(matches!(
            resolve_workspace(&layout, "missing"),
            Err(ScopeError::ForbiddenWorkspace(_))
        ));

        // Remote workspace fails closed by both id and name.
        assert!(matches!(
            resolve_workspace(&layout, "3"),
            Err(ScopeError::ForbiddenWorkspace(_))
        ));
        assert!(matches!(
            resolve_workspace(&layout, "devbox"),
            Err(ScopeError::ForbiddenWorkspace(_))
        ));

        // Duplicate local workspace name is rejected as ambiguous.
        layout.workspaces.push(Workspace {
            id: 4,
            name: "alpha".into(),
            ..Default::default()
        });
        assert!(matches!(
            resolve_workspace(&layout, "alpha"),
            Err(ScopeError::InvalidParams(_))
        ));
    }

    #[test]
    fn anchor_pane_and_scope_resolution_matrix() {
        let layout = rich_layout();

        // Implicit local $THURM_PANE_ID inside workspace 1 -> Workspace(1), anchor_pane = Some(1).
        let s = AuthorizedScope::resolve_from_parts(
            None,
            None,
            false,
            false,
            Some(1),
            HashSet::new(),
            Some(&layout),
            true,
        )
        .unwrap();
        assert_eq!(
            s.mode,
            ScopeMode::Workspace {
                id: 1,
                name: "alpha".into()
            }
        );
        assert_eq!(s.anchor_pane, Some(1));

        // Explicit --workspace alpha -> Workspace(1), anchor_pane = None even if env pane was set.
        let s = AuthorizedScope::resolve_from_parts(
            Some("alpha"),
            None,
            false,
            false,
            Some(3),
            HashSet::new(),
            Some(&layout),
            true,
        )
        .unwrap();
        assert_eq!(
            s.mode,
            ScopeMode::Workspace {
                id: 1,
                name: "alpha".into()
            }
        );
        assert_eq!(s.anchor_pane, None);
        assert!(matches!(
            s.resolve_target_pane(None),
            Err(ScopeError::InvalidParams(_))
        ));
        assert!(matches!(
            s.resolve_todo_key(None, None),
            Err(ScopeError::InvalidParams(_))
        ));

        // Explicit --workspace + --pane in same workspace -> PaneScoped with anchor_ws = Some(1).
        let s = AuthorizedScope::resolve_from_parts(
            Some("alpha"),
            Some(2),
            false,
            false,
            None,
            HashSet::new(),
            Some(&layout),
            true,
        )
        .unwrap();
        assert_eq!(
            s.mode,
            ScopeMode::PaneScoped {
                anchor: 2,
                anchor_ws: Some(1)
            }
        );
        assert_eq!(s.anchor_pane, Some(2));

        // Explicit --workspace + --pane in different workspace -> rejected!
        assert!(matches!(
            AuthorizedScope::resolve_from_parts(
                Some("alpha"),
                Some(3),
                false,
                false,
                None,
                HashSet::new(),
                Some(&layout),
                true,
            ),
            Err(ScopeError::ForbiddenWorkspace(_))
        ));

        // --allow-all-workspaces -> AllWorkspaces, anchor_pane = None.
        let s = AuthorizedScope::resolve_from_parts(
            None,
            None,
            true,
            true,
            Some(1),
            HashSet::new(),
            Some(&layout),
            true,
        )
        .unwrap();
        assert_eq!(s.mode, ScopeMode::AllWorkspaces);
        assert_eq!(s.anchor_pane, None);

        // --remote without explicit scope -> fail closed!
        assert!(matches!(
            AuthorizedScope::resolve_from_parts(
                None,
                None,
                false,
                true,
                Some(1),
                HashSet::new(),
                Some(&layout),
                true,
            ),
            Err(ScopeError::InvalidParams(_))
        ));

        // Missing env pane without flags -> fail closed!
        assert!(matches!(
            AuthorizedScope::resolve_from_parts(
                None,
                None,
                false,
                false,
                None,
                HashSet::new(),
                Some(&layout),
                true,
            ),
            Err(ScopeError::InvalidParams(_))
        ));
    }

    #[test]
    fn headless_and_quick_and_zero_workspace_fallback_to_single_pane_scope() {
        // Headless daemon (GetLayout == None) with $THURM_PANE_ID=2.
        let s = AuthorizedScope::resolve_from_parts(
            None,
            None,
            false,
            false,
            Some(2),
            HashSet::new(),
            None,
            true,
        )
        .unwrap();
        assert_eq!(
            s.mode,
            ScopeMode::PaneScoped {
                anchor: 2,
                anchor_ws: None
            }
        );
        assert_eq!(s.anchor_pane, Some(2));
        let live = HashSet::from([1, 2, 3]);
        assert!(s.check_pane_with_snapshot(2, &live, None).is_ok());
        assert!(matches!(
            s.check_pane_with_snapshot(1, &live, None),
            Err(ScopeError::ForbiddenWorkspace(_))
        ));
        assert!(matches!(
            s.check_pane_with_snapshot(3, &live, None),
            Err(ScopeError::ForbiddenWorkspace(_))
        ));

        // Quick terminal pane 5 -> PaneScoped with anchor_ws = None.
        let layout = rich_layout();
        let s_quick = AuthorizedScope::resolve_from_parts(
            None,
            None,
            false,
            false,
            Some(5),
            HashSet::new(),
            Some(&layout),
            true,
        )
        .unwrap();
        assert_eq!(
            s_quick.mode,
            ScopeMode::PaneScoped {
                anchor: 5,
                anchor_ws: None
            }
        );

        // WindowLayout.workspace == 0 -> PaneScoped with anchor_ws = None.
        let zero_ws_layout = Layout {
            windows: vec![WindowLayout {
                tabs: vec![simple_tab(LayoutNode::local(7), 7)],
                workspace: 0,
                ..Default::default()
            }],
            workspaces: Vec::new(),
            quick: None,
        };
        let s_zero = AuthorizedScope::resolve_from_parts(
            None,
            None,
            false,
            false,
            Some(7),
            HashSet::new(),
            Some(&zero_ws_layout),
            true,
        )
        .unwrap();
        assert_eq!(
            s_zero.mode,
            ScopeMode::PaneScoped {
                anchor: 7,
                anchor_ws: None
            }
        );
    }

    #[test]
    fn workspace_isolation_and_session_pane_drift_and_eviction() {
        let mut layout = rich_layout();
        let live = HashSet::from([1, 2, 3, 4, 5, 10]);

        let scope = AuthorizedScope::resolve_from_parts(
            Some("alpha"),
            None,
            false,
            false,
            None,
            HashSet::new(),
            Some(&layout),
            true,
        )
        .unwrap();

        // Cross-workspace, quick, remote, and wall panes are denied.
        for forbidden in [3, 4, 5, 6, 98, 99] {
            assert!(
                matches!(
                    scope.check_pane_with_snapshot(forbidden, &live, Some(&layout)),
                    Err(ScopeError::ForbiddenWorkspace(_))
                ),
                "pane {forbidden} must be denied"
            );
        }

        // Session-spawned pane 10 works immediately before GetLayout updates.
        scope.register_session_pane(10);
        assert!(scope.check_pane_with_snapshot(10, &live, Some(&layout)).is_ok());

        // If GetLayout places 10 in Workspace B (id=2), deny & evict!
        layout.workspaces[1]
            .tabs
            .push(simple_tab(LayoutNode::local(10), 10));
        assert!(matches!(
            scope.check_pane_with_snapshot(10, &live, Some(&layout)),
            Err(ScopeError::ForbiddenWorkspace(_))
        ));
        assert!(!scope.session_panes_snapshot().contains(&10));

        // Eviction on explicit close.
        scope.register_session_pane(11);
        assert!(scope.session_panes_snapshot().contains(&11));
        scope.evict_session_pane(11);
        assert!(!scope.session_panes_snapshot().contains(&11));

        // Dead pane pruning when absent from ListPanes.
        scope.register_session_pane(12);
        assert!(!scope.is_pane_allowed(12, &live, Some(&layout)));
        assert!(!scope.session_panes_snapshot().contains(&12));
    }

    #[test]
    fn pane_scoped_anchor_ws_drift_check() {
        let mut layout = rich_layout();
        let live = HashSet::from([1, 2, 3, 5, 10, 11]);

        // Anchor 1 in workspace 1 -> child 10 placed in workspace 1 stays allowed.
        let s1 = AuthorizedScope::resolve_from_parts(
            None,
            Some(1),
            false,
            false,
            None,
            HashSet::new(),
            Some(&layout),
            true,
        )
        .unwrap();
        assert_eq!(
            s1.mode,
            ScopeMode::PaneScoped {
                anchor: 1,
                anchor_ws: Some(1)
            }
        );
        // Existing sibling pane 2 in workspace 1 is NOT allowed under PaneScoped!
        assert!(matches!(
            s1.check_pane_with_snapshot(2, &live, Some(&layout)),
            Err(ScopeError::ForbiddenWorkspace(_))
        ));
        s1.register_session_pane(10);
        layout.windows[0]
            .tabs
            .push(simple_tab(LayoutNode::local(10), 10));
        assert!(s1.check_pane_with_snapshot(10, &live, Some(&layout)).is_ok());

        // Child 11 placed in workspace 2 -> denied & evicted.
        s1.register_session_pane(11);
        layout.workspaces[1]
            .tabs
            .push(simple_tab(LayoutNode::local(11), 11));
        assert!(matches!(
            s1.check_pane_with_snapshot(11, &live, Some(&layout)),
            Err(ScopeError::ForbiddenWorkspace(_))
        ));
        assert!(!s1.session_panes_snapshot().contains(&11));

        // Anchor 5 in quick (anchor_ws = None) -> child placed into quick or workspace 1 denied!
        let s5 = AuthorizedScope::resolve_from_parts(
            None,
            Some(5),
            false,
            false,
            None,
            HashSet::new(),
            Some(&layout),
            true,
        )
        .unwrap();
        assert_eq!(
            s5.mode,
            ScopeMode::PaneScoped {
                anchor: 5,
                anchor_ws: None
            }
        );
        s5.register_session_pane(10);
        assert!(matches!(
            s5.check_pane_with_snapshot(10, &live, Some(&layout)),
            Err(ScopeError::ForbiddenWorkspace(_))
        ));
        assert!(!s5.session_panes_snapshot().contains(&10));

        // Child placed in quick is also denied & evicted.
        let mut quick_layout = rich_layout();
        quick_layout.quick = Some(simple_tab(
            LayoutNode::Split {
                dir: SplitDir::Right,
                ratio: 0.5,
                first: Box::new(LayoutNode::local(5)),
                second: Box::new(LayoutNode::local(10)),
            },
            5,
        ));
        s5.register_session_pane(10);
        assert!(matches!(
            s5.check_pane_with_snapshot(10, &live, Some(&quick_layout)),
            Err(ScopeError::ForbiddenWorkspace(_))
        ));
        assert!(!s5.session_panes_snapshot().contains(&10));
    }

    #[test]
    fn todo_list_isolation_and_allowlist() {
        let layout = rich_layout();
        let live = HashSet::from([1, 2, 3, 4]);
        let allowed = AuthorizedScope::validate_todo_lists(&[" sprint ".to_owned()]).unwrap();

        let scoped = AuthorizedScope::resolve_from_parts(
            Some("alpha"),
            None,
            false,
            false,
            None,
            allowed,
            Some(&layout),
            true,
        )
        .unwrap();

        assert!(scoped.is_todo_key_allowed(&TodoListKey::Pane(1), &live, Some(&layout)));
        assert!(!scoped.is_todo_key_allowed(&TodoListKey::Pane(3), &live, Some(&layout)));
        assert!(scoped.is_todo_key_allowed(
            &TodoListKey::Named("sprint".into()),
            &live,
            Some(&layout)
        ));
        assert!(!scoped.is_todo_key_allowed(
            &TodoListKey::Named("secret".into()),
            &live,
            Some(&layout)
        ));
        assert!(matches!(
            scoped.resolve_todo_key(Some(1), Some("sprint")),
            Err(ScopeError::InvalidParams(_))
        ));
        assert!(matches!(
            scoped.resolve_todo_key(None, None),
            Err(ScopeError::InvalidParams(_))
        ));

        let all = AuthorizedScope::resolve_from_parts(
            None,
            None,
            true,
            false,
            None,
            HashSet::new(),
            Some(&layout),
            true,
        )
        .unwrap();
        assert!(all.is_todo_key_allowed(&TodoListKey::Named("secret".into()), &live, Some(&layout)));
        assert!(all.is_todo_key_allowed(&TodoListKey::Pane(3), &live, Some(&layout)));
    }

    #[test]
    fn browser_url_validation() {
        assert!(validate_browser_url("http://localhost:5173").is_ok());
        assert!(validate_browser_url("https://example.com").is_ok());
        assert!(validate_browser_url("HTTPS://Example.COM/a/b?x=1#y").is_ok());
        assert!(validate_browser_url("http://[::1]:8080/app").is_ok());

        for bad in [
            "",
            "file:///etc/passwd",
            "javascript:alert(1)",
            "data:text/html,<script>alert(1)</script>",
            "smb://fileserver/share",
            "http://",
            "https://",
            "https:///path",
            "http://:8080",
            "http://user@",
            "http://[::1]:bad",
            "http://[]",
            "https://example.com\n",
            "https://example.com\r\n",
            "https://example.com/\u{2028}x",
            "https://example.com/\u{2029}x",
            " https://example.com",
            "https://bad host.com",
        ] {
            assert!(validate_browser_url(bad).is_err(), "expected err for {bad:?}");
        }

        let too_long = format!("https://example.com/{}", "a".repeat(MAX_BROWSER_URL_BYTES));
        assert!(validate_browser_url(&too_long).is_err());
    }

    fn fake_client_with_layout(
        panes: Vec<PaneId>,
        layout: Option<Layout>,
    ) -> (Arc<Client>, std::thread::JoinHandle<()>) {
        let (client_sock, mut server_sock) = UnixStream::pair().unwrap();
        let layout_json = layout.map(|l| serde_json::to_string(&l).unwrap());
        let pane_infos: Vec<PaneInfo> = panes
            .into_iter()
            .map(|id| PaneInfo {
                id,
                title: format!("pane-{id}"),
                pid: Some(1000 + id as u32),
                alive: true,
                size: PaneSize::default(),
                at_prompt: true,
                ..Default::default()
            })
            .collect();

        let server = std::thread::spawn(move || {
            while let Ok(Some(env)) = codec::read_message::<_, Envelope>(&mut server_sock) {
                let result = match env.request {
                    Request::Hello { .. } => Ok(Response::Hello {
                        version: thurm_proto::PROTOCOL_VERSION,
                        daemon_pid: std::process::id(),
                        restored: false,
                        build: thurm_proto::BUILD.into(),
                        capabilities: thurm_proto::CAPABILITIES
                            .iter()
                            .map(|c| (*c).to_owned())
                            .collect(),
                    }),
                    Request::ListPanes => Ok(Response::Panes(pane_infos.clone())),
                    Request::PaneInfo { pane } => pane_infos
                        .iter()
                        .find(|p| p.id == pane)
                        .cloned()
                        .map(Response::PaneInfo)
                        .ok_or_else(|| format!("no pane {pane}")),
                    Request::GetLayout => Ok(Response::Layout(layout_json.clone())),
                    other => Err(format!("unexpected request in scope test: {other:?}")),
                };
                if codec::write_message(&mut server_sock, &ServerMessage::Response { id: env.id, result })
                    .is_err()
                {
                    break;
                }
            }
        });

        let client = Client::from_stream(client_sock, "test-mcp", false, &[], |_| {}, || {}).unwrap();
        (client, server)
    }

    #[test]
    fn scope_resolve_and_authorize_over_client_stream() {
        let layout = rich_layout();
        let (client, server) = fake_client_with_layout(vec![1, 2, 3, 4, 5], Some(layout));

        let args = McpArgs {
            workspace: None,
            pane: None,
            allow_all_workspaces: false,
            todo_list: vec!["team".into()],
            http: None,
            token_file: None,
            delegate_from: None,
            delegate_provider: None,
        };
        let scope = AuthorizedScope::resolve(&client, &args, false, Some("1")).unwrap();
        assert_eq!(
            scope.mode,
            ScopeMode::Workspace {
                id: 1,
                name: "alpha".into()
            }
        );
        assert_eq!(scope.anchor_pane, Some(1));
        assert!(scope.authorize_pane(&client, 2).is_ok());
        assert!(matches!(
            scope.authorize_pane(&client, 3),
            Err(ScopeError::ForbiddenWorkspace(_))
        ));
        assert!(matches!(
            scope.authorize_todo_key(&client, &TodoListKey::Named("team".into())),
            Ok(())
        ));
        assert!(matches!(
            scope.authorize_todo_key(&client, &TodoListKey::Named("other".into())),
            Err(ScopeError::ForbiddenWorkspace(_))
        ));
        assert!(matches!(
            scope.authorize_todo_key(&client, &TodoListKey::Pane(3)),
            Err(ScopeError::ForbiddenWorkspace(_))
        ));
        assert_eq!(
            scope.describe_json(),
            json!({
                "mode": "workspace",
                "workspace_id": 1,
                "workspace_name": "alpha",
                "anchor_pane": 1,
            })
        );

        drop(client);
        server.join().unwrap();
    }

    #[test]
    fn describe_json_covers_all_modes() {
        let layout = rich_layout();
        let pane_scope = AuthorizedScope::resolve_from_parts(
            None,
            Some(2),
            false,
            false,
            None,
            HashSet::new(),
            Some(&layout),
            true,
        )
        .unwrap();
        assert_eq!(
            pane_scope.describe_json(),
            json!({
                "mode": "pane",
                "anchor_pane": 2,
                "workspace_id": 1,
            })
        );

        let all_scope = AuthorizedScope::resolve_from_parts(
            None,
            None,
            true,
            false,
            None,
            HashSet::new(),
            Some(&layout),
            true,
        )
        .unwrap();
        assert_eq!(
            all_scope.describe_json(),
            json!({
                "mode": "all_workspaces",
                "anchor_pane": null,
            })
        );
    }
}
