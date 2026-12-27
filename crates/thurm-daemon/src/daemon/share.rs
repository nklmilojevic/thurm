//! Scoped ephemeral pane/workspace sharing (`CAP_SHARE`) and live peer presence (`CAP_PRESENCE`).
//!
//! # Security & Lock Ordering Invariants
//!
//! - Raw share secrets are generated from `/dev/urandom`, returned once in
//!   [`Response::ShareCreated`], and never stored, logged, or re-emitted. Only
//!   `SHA-256("thurm-share-v1:" || secret)` is retained and verified in constant time
//!   ([`ct_eq_32`]).
//! - `ShareRegistry` (`Daemon::shares`) and `PresenceRegistry` (`Daemon::presence`) are leaf-level
//!   registries: callers NEVER acquire `panes`, `pane.state`, `layout`, or `clients` while holding
//!   `shares` or `presence`.
//! - `Client::share_allowed_panes` is a strict leaf lock so `Client::send` and direct pane push
//!   paths can check pane membership safely while `pane.state` or `clients` is held.
//! - `Daemon::share_permits_pane` runs BEFORE `Daemon::pane` / `Daemon::with_pane` on every
//!   pane-targeted RPC and fails closed uniformly with `"not allowed for this share"`, preventing
//!   pane-ID existence oracles.

use std::collections::{HashMap, HashSet};
use std::io::Read as _;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use parking_lot::Mutex;
use sha2::{Digest as _, Sha256};
use thurm_proto::layout::Workspace;
use thurm_proto::{
    Layout, LayoutNode, MAX_ACTIVE_SHARES, MAX_PEERS_PER_SHARE, MAX_PRESENCE_PER_PANE, PaneId,
    PeerPresence, Request, Response, ServerMessage, ShareControlRequest, ShareInfo, ShareMode,
    ShareScope, ShareSessionState, TabLayout, WallOrigin, WindowLayout, ct_eq_32,
    validate_control_reason, validate_share_id, validate_share_label, validate_share_secret,
    validate_share_ttl,
};
use zeroize::Zeroizing;

use super::{Client, Daemon};

const SHARE_TOKEN_DOMAIN: &[u8] = b"thurm-share-v1:";
const SHARE_AUTH_ERROR: &str = "invalid or expired share token";
const SHARE_SCOPE_ERROR: &str = "not allowed for this share";
const SHARE_PENDING_ERROR: &str = "share authentication required";
const SHARE_READ_ONLY_ERROR: &str = "share is read-only";
const MAX_DISPLAY_BYTES: usize = 64;

fn csprng_bytes<const N: usize>() -> Result<[u8; N], String> {
    let mut buf = [0u8; N];
    let mut f = std::fs::File::open("/dev/urandom")
        .map_err(|e| format!("failed to open /dev/urandom: {e}"))?;
    f.read_exact(&mut buf)
        .map_err(|e| format!("failed to read /dev/urandom: {e}"))?;
    Ok(buf)
}

fn generate_share_id() -> Result<String, String> {
    let bytes = csprng_bytes::<16>()?;
    let id = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes);
    validate_share_id(&id).map_err(|e| e.to_owned())?;
    Ok(id)
}

fn generate_share_secret() -> Result<Zeroizing<String>, String> {
    let bytes = Zeroizing::new(csprng_bytes::<32>()?);
    let secret = Zeroizing::new(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(*bytes));
    validate_share_secret(&secret).map_err(|e| e.to_owned())?;
    Ok(secret)
}

fn hash_share_secret(secret: &str) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(SHARE_TOKEN_DOMAIN);
    hasher.update(secret.as_bytes());
    hasher.finalize().into()
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

fn is_unsafe_display_scalar(c: char) -> bool {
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

fn sanitize_display(raw: &str, fallback: &str, max_bytes: usize) -> String {
    let normalized = raw.replace("\r\n", " ").replace(['\r', '\n'], " ");
    let cleaned: String = normalized
        .chars()
        .filter(|&c| !is_unsafe_display_scalar(c))
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        return fallback.to_owned();
    }
    if trimmed.len() <= max_bytes {
        return trimmed.to_owned();
    }
    let mut end = max_bytes;
    while end > 0 && !trimmed.is_char_boundary(end) {
        end -= 1;
    }
    let slice = trimmed[..end].trim_end();
    if slice.is_empty() {
        fallback.to_owned()
    } else {
        slice.to_owned()
    }
}

fn client_display_and_node(client: &Client) -> (String, Option<String>) {
    let principal = client.principal.lock().clone();
    let client_name = client.name.lock().clone();
    let raw_display = principal
        .as_ref()
        .map(|p| p.display.as_str())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(client_name.as_str());
    let display = sanitize_display(raw_display, "Guest", MAX_DISPLAY_BYTES);
    let node = principal
        .and_then(|p| p.node)
        .map(|n| sanitize_display(&n, "", MAX_DISPLAY_BYTES))
        .filter(|n| !n.is_empty());
    (display, node)
}

struct ShareEntry {
    id: String,
    token_hash: [u8; 32],
    scope: ShareScope,
    mode: ShareMode,
    label: Option<String>,
    created_at_ms: u64,
    expires_at: Instant,
    expires_at_ms: u64,
    revoked: bool,
    peers: HashSet<u64>,
    interactive_peers: HashSet<u64>,
    pending_controls: HashMap<u64, ShareControlRequest>,
}

impl ShareEntry {
    fn is_expired(&self, now: Instant) -> bool {
        self.revoked || self.expires_at <= now
    }

    fn to_info(&self) -> ShareInfo {
        let mut pending: Vec<ShareControlRequest> =
            self.pending_controls.values().cloned().collect();
        pending.sort_by_key(|r| r.request_id);
        ShareInfo {
            id: self.id.clone(),
            scope: self.scope,
            mode: self.mode,
            label: self.label.clone(),
            created_at_ms: self.created_at_ms,
            expires_at_ms: self.expires_at_ms,
            peer_count: self.peers.len() as u32,
            pending_control_requests: pending,
        }
    }
}

struct ShareState {
    shares: HashMap<String, ShareEntry>,
    next_control_request_id: u64,
}

impl Default for ShareState {
    fn default() -> Self {
        Self {
            shares: HashMap::new(),
            next_control_request_id: 1,
        }
    }
}

pub(super) type RevokedSharePeers = Vec<(String, Vec<u64>)>;

#[derive(Debug)]
pub(super) struct SweepSnapshot {
    pub(super) expired: RevokedSharePeers,
    pub(super) active_ids: Vec<String>,
}

pub(super) struct CreateShareOutcome {
    pub(super) share: ShareInfo,
    pub(super) secret: String,
    pub(super) sweep: SweepSnapshot,
}

pub(super) struct AuthSuccess {
    pub(super) share_id: String,
    pub(super) scope: ShareScope,
    pub(super) interactive: bool,
    pub(super) expires_at_ms: u64,
    pub(super) sweep: SweepSnapshot,
}

#[derive(Debug)]
pub(super) struct AuthFailure {
    pub(super) error: String,
    pub(super) sweep: SweepSnapshot,
}

#[derive(Default)]
pub(super) struct ShareRegistry {
    inner: Mutex<ShareState>,
}

impl ShareRegistry {
    fn sweep_expired_locked(state: &mut ShareState, now: Instant) -> SweepSnapshot {
        let mut expired = Vec::new();
        let expired_ids: Vec<String> = state
            .shares
            .iter()
            .filter(|(_, entry)| entry.is_expired(now))
            .map(|(id, _)| id.clone())
            .collect();
        for id in expired_ids {
            if let Some(mut entry) = state.shares.remove(&id) {
                entry.revoked = true;
                let mut peers: Vec<u64> = entry.peers.into_iter().collect();
                peers.sort_unstable();
                expired.push((id, peers));
            }
        }
        expired.sort_by(|a, b| a.0.cmp(&b.0));
        let mut active_ids: Vec<String> = state.shares.keys().cloned().collect();
        active_ids.sort();
        SweepSnapshot {
            expired,
            active_ids,
        }
    }

    pub(super) fn sweep_expired(&self, now: Instant) -> SweepSnapshot {
        let mut state = self.inner.lock();
        Self::sweep_expired_locked(&mut state, now)
    }

    pub(super) fn create(
        &self,
        scope: ShareScope,
        mode: ShareMode,
        ttl_secs: u32,
        label: Option<String>,
        now: Instant,
    ) -> Result<CreateShareOutcome, String> {
        let ttl_secs = validate_share_ttl(ttl_secs).map_err(str::to_owned)?;
        let label = match label {
            Some(l) => Some(validate_share_label(&l).map_err(str::to_owned)?),
            None => None,
        };
        let expires_at = now
            .checked_add(Duration::from_secs(u64::from(ttl_secs)))
            .ok_or_else(|| "share ttl overflow".to_owned())?;
        let created_at_ms = now_unix_ms();
        let expires_at_ms = created_at_ms.saturating_add(u64::from(ttl_secs).saturating_mul(1000));

        let secret = generate_share_secret()?;
        let token_hash = hash_share_secret(&secret);

        let mut state = self.inner.lock();
        let early_sweep = Self::sweep_expired_locked(&mut state, now);
        if state.shares.len() >= MAX_ACTIVE_SHARES {
            return Err(format!(
                "maximum active shares ({MAX_ACTIVE_SHARES}) reached"
            ));
        }

        let mut share_id = generate_share_id()?;
        while state.shares.contains_key(&share_id) {
            share_id = generate_share_id()?;
        }

        let entry = ShareEntry {
            id: share_id.clone(),
            token_hash,
            scope,
            mode,
            label,
            created_at_ms,
            expires_at,
            expires_at_ms,
            revoked: false,
            peers: HashSet::new(),
            interactive_peers: HashSet::new(),
            pending_controls: HashMap::new(),
        };
        let info = entry.to_info();
        state.shares.insert(share_id, entry);
        let mut active_ids: Vec<String> = state.shares.keys().cloned().collect();
        active_ids.sort();
        Ok(CreateShareOutcome {
            share: info,
            secret: (*secret).clone(),
            sweep: SweepSnapshot {
                expired: early_sweep.expired,
                active_ids,
            },
        })
    }

    pub(super) fn list(&self, now: Instant) -> (Vec<ShareInfo>, SweepSnapshot) {
        let mut state = self.inner.lock();
        let sweep = Self::sweep_expired_locked(&mut state, now);
        let mut list: Vec<ShareInfo> = state.shares.values().map(ShareEntry::to_info).collect();
        list.sort_by(|a, b| a.created_at_ms.cmp(&b.created_at_ms).then(a.id.cmp(&b.id)));
        (list, sweep)
    }

    pub(super) fn revoke(
        &self,
        share_id: Option<&str>,
        now: Instant,
    ) -> Result<SweepSnapshot, String> {
        let mut state = self.inner.lock();
        let mut revoked = Self::sweep_expired_locked(&mut state, now).expired;
        match share_id {
            Some(id) => {
                if validate_share_id(id).is_err() {
                    return Err(format!("no such share: {id}"));
                }
                let Some(mut entry) = state.shares.remove(id) else {
                    return Err(format!("no such share: {id}"));
                };
                entry.revoked = true;
                let mut peers: Vec<u64> = entry.peers.into_iter().collect();
                peers.sort_unstable();
                revoked.push((id.to_owned(), peers));
            }
            None => {
                let mut all: Vec<(String, ShareEntry)> = state.shares.drain().collect();
                all.sort_by(|a, b| a.0.cmp(&b.0));
                for (id, mut entry) in all {
                    entry.revoked = true;
                    let mut peers: Vec<u64> = entry.peers.into_iter().collect();
                    peers.sort_unstable();
                    revoked.push((id, peers));
                }
            }
        }
        let mut active_ids: Vec<String> = state.shares.keys().cloned().collect();
        active_ids.sort();
        Ok(SweepSnapshot {
            expired: revoked,
            active_ids,
        })
    }

    pub(super) fn authenticate(
        &self,
        expected_share_id: Option<&str>,
        share_id: &str,
        secret: &str,
        peer_id: u64,
        now: Instant,
    ) -> Result<AuthSuccess, AuthFailure> {
        let candidate_hash = hash_share_secret(secret);
        let id_valid = validate_share_id(share_id).is_ok();
        let secret_valid = validate_share_secret(secret).is_ok();
        let expected_ok = expected_share_id.is_none_or(|exp| exp == share_id);
        let dummy_hash = [0u8; 32];

        let mut state = self.inner.lock();
        let sweep = Self::sweep_expired_locked(&mut state, now);

        let Some(entry) = state.shares.get_mut(share_id) else {
            let _ = ct_eq_32(&candidate_hash, &dummy_hash);
            return Err(AuthFailure {
                error: SHARE_AUTH_ERROR.to_owned(),
                sweep,
            });
        };
        let hash_match = ct_eq_32(&candidate_hash, &entry.token_hash);
        if !id_valid || !secret_valid || !expected_ok || entry.is_expired(now) || !hash_match {
            return Err(AuthFailure {
                error: SHARE_AUTH_ERROR.to_owned(),
                sweep,
            });
        }
        if !entry.peers.contains(&peer_id) && entry.peers.len() >= MAX_PEERS_PER_SHARE {
            return Err(AuthFailure {
                error: format!("share peer limit ({MAX_PEERS_PER_SHARE}) reached"),
                sweep,
            });
        }
        entry.peers.insert(peer_id);
        let interactive =
            entry.mode == ShareMode::Interactive || entry.interactive_peers.contains(&peer_id);
        Ok(AuthSuccess {
            share_id: entry.id.clone(),
            scope: entry.scope,
            interactive,
            expires_at_ms: entry.expires_at_ms,
            sweep,
        })
    }

    pub(super) fn is_share_active(&self, share_id: &str, now: Instant) -> bool {
        let state = self.inner.lock();
        state
            .shares
            .get(share_id)
            .is_some_and(|e| !e.is_expired(now))
    }

    pub(super) fn has_pending_control(&self, share_id: &str, peer_id: u64, now: Instant) -> bool {
        let state = self.inner.lock();
        state
            .shares
            .get(share_id)
            .filter(|e| !e.is_expired(now))
            .is_some_and(|e| {
                e.pending_controls
                    .values()
                    .any(|req| req.peer_id == peer_id)
            })
    }

    pub(super) fn request_control(
        &self,
        share_id: &str,
        peer_id: u64,
        peer_display: String,
        peer_node: Option<String>,
        reason: Option<String>,
        now: Instant,
    ) -> Result<ShareControlRequest, String> {
        let reason = match reason {
            Some(r) => Some(validate_control_reason(&r).map_err(str::to_owned)?),
            None => None,
        };
        let mut state = self.inner.lock();
        let req_id = state.next_control_request_id;
        let req = {
            let Some(entry) = state.shares.get_mut(share_id) else {
                return Err(SHARE_AUTH_ERROR.to_owned());
            };
            if entry.is_expired(now) || !entry.peers.contains(&peer_id) {
                return Err(SHARE_AUTH_ERROR.to_owned());
            }
            if entry
                .pending_controls
                .values()
                .any(|req| req.peer_id == peer_id)
            {
                return Err("keyboard control request already pending".to_owned());
            }
            if entry.pending_controls.len() >= MAX_PEERS_PER_SHARE {
                return Err("too many pending control requests".to_owned());
            }
            let req = ShareControlRequest {
                request_id: req_id,
                share_id: entry.id.clone(),
                peer_id,
                peer_display,
                peer_node,
                reason,
                scope: entry.scope,
                requested_at_ms: now_unix_ms(),
            };
            entry.pending_controls.insert(req_id, req.clone());
            req
        };
        state.next_control_request_id = req_id.saturating_add(1);
        Ok(req)
    }

    pub(super) fn answer_control(
        &self,
        request_id: u64,
        allow: bool,
        now: Instant,
    ) -> Result<(String, u64), String> {
        let mut state = self.inner.lock();
        let mut found_share_id: Option<String> = None;
        for (id, entry) in &state.shares {
            if entry.pending_controls.contains_key(&request_id) {
                found_share_id = Some(id.clone());
                break;
            }
        }
        let Some(share_id) = found_share_id else {
            return Err("unknown or expired control request".to_owned());
        };
        let entry = state.shares.get_mut(&share_id).expect("checked");
        let req = entry
            .pending_controls
            .remove(&request_id)
            .expect("checked");
        if entry.is_expired(now) {
            return Err(SHARE_AUTH_ERROR.to_owned());
        }
        if !entry.peers.contains(&req.peer_id) {
            return Err("peer is no longer connected".to_owned());
        }
        if allow {
            entry.interactive_peers.insert(req.peer_id);
        }
        Ok((share_id, req.peer_id))
    }

    pub(super) fn remove_peer(&self, peer_id: u64) {
        let mut state = self.inner.lock();
        for entry in state.shares.values_mut() {
            entry.peers.remove(&peer_id);
            entry.interactive_peers.remove(&peer_id);
            entry
                .pending_controls
                .retain(|_, req| req.peer_id != peer_id);
        }
    }
}

#[derive(Default)]
pub(super) struct PresenceRegistry {
    by_pane: HashMap<PaneId, HashMap<u64, PeerPresence>>,
}

impl PresenceRegistry {
    fn sorted_list(map: &HashMap<u64, PeerPresence>) -> Vec<PeerPresence> {
        let mut peers: Vec<PeerPresence> = map.values().cloned().collect();
        peers.sort_by_key(|p| p.peer_id);
        peers
    }

    pub(super) fn upsert(
        &mut self,
        pane: PaneId,
        entry: PeerPresence,
    ) -> Result<Vec<PeerPresence>, String> {
        let map = self.by_pane.entry(pane).or_default();
        if !map.contains_key(&entry.peer_id) && map.len() >= MAX_PRESENCE_PER_PANE {
            return Err(format!(
                "pane presence limit ({MAX_PRESENCE_PER_PANE}) reached"
            ));
        }
        map.insert(entry.peer_id, entry);
        Ok(Self::sorted_list(map))
    }

    pub(super) fn remove_peer_from_pane(
        &mut self,
        pane: PaneId,
        peer_id: u64,
    ) -> Option<Vec<PeerPresence>> {
        let map = self.by_pane.get_mut(&pane)?;
        map.remove(&peer_id)?;
        let peers = Self::sorted_list(map);
        if map.is_empty() {
            self.by_pane.remove(&pane);
        }
        Some(peers)
    }

    pub(super) fn remove_peer_all(&mut self, peer_id: u64) -> Vec<(PaneId, Vec<PeerPresence>)> {
        let mut changed = Vec::new();
        let pane_ids: Vec<PaneId> = self.by_pane.keys().copied().collect();
        for pane in pane_ids {
            if let Some(peers) = self.remove_peer_from_pane(pane, peer_id) {
                changed.push((pane, peers));
            }
        }
        changed.sort_by_key(|(pane, _)| *pane);
        changed
    }

    pub(super) fn update_peer_interactive(
        &mut self,
        peer_id: u64,
        interactive: bool,
    ) -> Vec<(PaneId, Vec<PeerPresence>)> {
        let mut changed = Vec::new();
        for (&pane, map) in &mut self.by_pane {
            if let Some(entry) = map.get_mut(&peer_id)
                && entry.interactive != interactive
            {
                entry.interactive = interactive;
                changed.push((pane, Self::sorted_list(map)));
            }
        }
        changed.sort_by_key(|(pane, _)| *pane);
        changed
    }

    pub(super) fn remove_pane(&mut self, pane: PaneId) {
        self.by_pane.remove(&pane);
    }
}

fn strip_non_local_panes(node: LayoutNode, allowed: &HashSet<PaneId>) -> Option<LayoutNode> {
    match node {
        LayoutNode::Pane { id, host: None } => {
            allowed.contains(&id).then_some(LayoutNode::local(id))
        }
        LayoutNode::Pane { .. }
        | LayoutNode::Browser { .. }
        | LayoutNode::PluginBlock { .. }
        | LayoutNode::Unknown(_) => None,
        LayoutNode::Split {
            dir,
            ratio,
            first,
            second,
        } => match (
            strip_non_local_panes(*first, allowed),
            strip_non_local_panes(*second, allowed),
        ) {
            (Some(a), Some(b)) => Some(LayoutNode::Split {
                dir,
                ratio,
                first: Box::new(a),
                second: Box::new(b),
            }),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        },
    }
}

fn filter_workspace_tab(mut t: TabLayout, allowed: &HashSet<PaneId>) -> Option<TabLayout> {
    t.handoff = None;
    t.floating_browsers.clear();
    t.focused_browser = None;
    t.zoomed_browser = None;
    t.floating_plugin_blocks.clear();
    t.floating_order
        .retain(|r| matches!(r, thurm_proto::layout::FloatingSurfaceRef::Pane { host: None, id } if allowed.contains(id)));
    t.focused_plugin_block = None;
    t.focused_plugin_block_host = None;
    t.zoomed_plugin_block = None;
    t.zoomed_plugin_block_host = None;
    t.floating
        .retain(|f| f.host.is_none() && allowed.contains(&f.id));
    let root = match strip_non_local_panes(t.root, allowed) {
        Some(root) => root,
        None => {
            let f = t.floating.pop()?;
            LayoutNode::local(f.id)
        }
    };
    let mut tiled = Vec::new();
    root.panes(&mut tiled);
    if !tiled.contains(&t.focused) && !t.floating.iter().any(|f| f.id == t.focused) {
        t.focused = tiled.first().copied().unwrap_or(0);
    }
    if t.zoomed.is_some_and(|z| !tiled.contains(&z)) {
        t.zoomed = None;
    }
    t.root = root;
    t.floating_hidden &= !t.floating.is_empty();
    t.wall = t
        .wall
        .take()
        .map(|origins| {
            origins
                .into_iter()
                .filter_map(|o| {
                    let tab = filter_workspace_tab(o.tab, allowed)?;
                    Some(WallOrigin { tab, ..o })
                })
                .collect::<Vec<_>>()
        })
        .filter(|origins| !origins.is_empty());
    Some(t)
}

fn filter_workspace_tabs_with_selected(
    tabs: Vec<TabLayout>,
    selected: usize,
    allowed: &HashSet<PaneId>,
) -> (Vec<TabLayout>, usize) {
    let mut out = Vec::new();
    let mut new_selected = None;
    let mut kept_before = 0usize;
    for (idx, tab) in tabs.into_iter().enumerate() {
        if let Some(filtered) = filter_workspace_tab(tab, allowed) {
            if idx < selected {
                kept_before += 1;
            } else if idx == selected {
                new_selected = Some(out.len());
            }
            out.push(filtered);
        }
    }
    let selected = if out.is_empty() {
        0
    } else {
        new_selected.unwrap_or_else(|| kept_before.min(out.len() - 1))
    };
    (out, selected)
}

fn filter_workspace_layout(layout: &Layout, ws_id: u64, allowed: &HashSet<PaneId>) -> Option<Layout> {
    let ws = layout
        .workspaces
        .iter()
        .find(|w| w.id == ws_id && w.host.is_none())?;
    let mut windows: Vec<WindowLayout> = layout
        .windows
        .iter()
        .filter(|w| w.workspace == ws_id)
        .filter_map(|w| {
            let (tabs, selected_tab) =
                filter_workspace_tabs_with_selected(w.tabs.clone(), w.selected_tab, allowed);
            if tabs.is_empty() {
                return None;
            }
            Some(WindowLayout {
                frame: None,
                tabs,
                selected_tab,
                fullscreen: w.fullscreen,
                workspace: w.workspace,
            })
        })
        .collect();
    let (ws_tabs, ws_selected) =
        filter_workspace_tabs_with_selected(ws.tabs.clone(), ws.selected_tab, allowed);
    let workspaces = if !ws_tabs.is_empty() || !windows.is_empty() {
        vec![Workspace {
            id: ws.id,
            name: ws.name.clone(),
            last_active: ws.last_active,
            tabs: ws_tabs,
            selected_tab: ws_selected,
            host: None,
        }]
    } else {
        windows.clear();
        Vec::new()
    };
    Some(Layout {
        windows,
        workspaces,
        quick: None,
    })
}

fn workspace_local_pane_candidates(layout: &Layout, ws_id: u64) -> Option<HashSet<PaneId>> {
    let ws = layout
        .workspaces
        .iter()
        .find(|w| w.id == ws_id && w.host.is_none())?;
    let mut panes = Vec::new();
    for win in layout.windows.iter().filter(|w| w.workspace == ws_id) {
        for tab in &win.tabs {
            tab.panes(&mut panes);
        }
    }
    for tab in &ws.tabs {
        tab.panes(&mut panes);
    }
    Some(panes.into_iter().collect())
}

impl Client {
    pub(super) fn sanitize_for_share(&self) {
        self.ui.store(false, Ordering::Relaxed);
        self.ui_window.store(false, Ordering::Relaxed);
        self.mobile.store(false, Ordering::Relaxed);
        self.passive_ui.store(false, Ordering::Relaxed);
        self.tailnet_owner.store(false, Ordering::Release);
        self.active_size.store(false, Ordering::Relaxed);
        self.pane_pager.store(false, Ordering::Relaxed);
        self.pane_owner.store(false, Ordering::Relaxed);
        self.state_events.store(false, Ordering::Relaxed);
        self.agent_policy.store(false, Ordering::Relaxed);
        self.ui_layout.store(false, Ordering::Relaxed);
        self.agent_wall.store(false, Ordering::Relaxed);
        self.floating.store(false, Ordering::Relaxed);
        self.floating_new.store(false, Ordering::Relaxed);
        self.floating_place.store(false, Ordering::Relaxed);
        self.floating_minimize.store(false, Ordering::Relaxed);
        self.ext.store(false, Ordering::Relaxed);
        self.ext_ui.store(false, Ordering::Relaxed);
        self.verified_local_app.store(false, Ordering::Relaxed);
        self.ext_forwards.store(false, Ordering::Relaxed);
        self.remote_ext_ui.store(false, Ordering::Relaxed);
        self.widget_actions.store(false, Ordering::Relaxed);
        self.mobile_ext_ui.store(false, Ordering::Relaxed);
        self.mobile_ext_forwards.store(false, Ordering::Relaxed);
        self.port_events.store(false, Ordering::Relaxed);
        self.port_events_v2.store(false, Ordering::Relaxed);
        self.todo.store(false, Ordering::Relaxed);
        self.browser.store(false, Ordering::Relaxed);
        self.ext_open_app.store(false, Ordering::Relaxed);
        self.host_book_sync.store(false, Ordering::Relaxed);
        self.nvim_layout.store(false, Ordering::Relaxed);
        self.nvim_open.store(false, Ordering::Relaxed);
        self.clip_query.store(false, Ordering::Relaxed);
        self.clip_spool.store(false, Ordering::Relaxed);
        self.clip_verified.store(false, Ordering::Relaxed);
        self.mobile_clipboard.store(false, Ordering::Relaxed);
        self.set_supports_event_dropped(false);
    }

    pub(super) fn share_session_state(&self, control_requested: bool) -> ShareSessionState {
        if !self.is_share_authenticated() {
            return ShareSessionState {
                is_share: false,
                share_id: None,
                peer_id: self.id,
                scope: None,
                interactive: true,
                can_edit_layout: true,
                expires_at_ms: None,
                control_requested: false,
            };
        }
        ShareSessionState {
            is_share: true,
            share_id: self.share_id.lock().clone(),
            peer_id: self.id,
            scope: *self.share_scope.lock(),
            interactive: self.share_is_interactive(),
            can_edit_layout: false,
            expires_at_ms: *self.share_expires_at_ms.lock(),
            control_requested,
        }
    }
}

impl Daemon {
    fn is_live_non_hidden_pane(&self, id: PaneId) -> bool {
        let Some(p) = self.pane(id) else {
            return false;
        };
        let st = p.state.lock();
        !st.is_hidden() && (st.info.alive || st.hold)
    }

    fn compute_allowed_panes_with_layout(
        &self,
        scope: ShareScope,
        layout: Option<&Layout>,
    ) -> HashSet<PaneId> {
        match scope {
            ShareScope::Pane(id) => {
                if self.is_live_non_hidden_pane(id) {
                    [id].into_iter().collect()
                } else {
                    HashSet::new()
                }
            }
            ShareScope::Workspace(ws_id) => {
                let Some(layout) = layout else {
                    return HashSet::new();
                };
                let Some(candidates) = workspace_local_pane_candidates(layout, ws_id) else {
                    return HashSet::new();
                };
                candidates
                    .into_iter()
                    .filter(|&id| self.is_live_non_hidden_pane(id))
                    .collect()
            }
        }
    }

    pub(super) fn compute_allowed_panes_for_scope(&self, scope: ShareScope) -> HashSet<PaneId> {
        match scope {
            ShareScope::Pane(_) => self.compute_allowed_panes_with_layout(scope, None),
            ShareScope::Workspace(_) => {
                let raw = self.layout.lock().json.clone();
                let parsed = raw.and_then(|r| serde_json::from_str::<Layout>(&r).ok());
                self.compute_allowed_panes_with_layout(scope, parsed.as_ref())
            }
        }
    }

    pub(super) fn share_permits_pane(&self, client: &Client, pane: PaneId) -> Result<(), String> {
        if client.share_pending.load(Ordering::Acquire) {
            return Err(SHARE_PENDING_ERROR.to_owned());
        }
        if !client.is_share_authenticated() {
            return Ok(());
        }
        let share_id = client.share_id.lock().clone();
        let active = share_id
            .as_deref()
            .is_some_and(|id| self.shares.is_share_active(id, Instant::now()));
        if !active || !client.share_permits_pane_cached(pane) {
            return Err(SHARE_SCOPE_ERROR.to_owned());
        }
        Ok(())
    }

    /// Server-side authorization gate executed at the very front of `Daemon::handle` and
    /// `Daemon::dispatch`, BEFORE any `self.pane(pane)` lookup or worker-pool dispatch.
    pub(super) fn authorize_share_request(
        &self,
        client: &Client,
        req: &Request,
    ) -> Result<(), String> {
        if client.share_pending.load(Ordering::Acquire) {
            return match req {
                Request::Hello { .. } | Request::AuthenticateShare { .. } | Request::Ping => Ok(()),
                _ => Err(SHARE_PENDING_ERROR.to_owned()),
            };
        }
        if !client.is_share_authenticated() {
            return Ok(());
        }
        let check_read_only_pane = |pane: PaneId| self.share_permits_pane(client, pane);
        let check_interactive_pane = |pane: PaneId| -> Result<(), String> {
            self.share_permits_pane(client, pane)?;
            if !client.share_is_interactive() {
                return Err(SHARE_READ_ONLY_ERROR.to_owned());
            }
            Ok(())
        };
        match req {
            Request::Hello { .. }
            | Request::Ping
            | Request::Whoami
            | Request::ShareStatus
            | Request::RequestShareControl { .. }
            | Request::ListPanes
            | Request::GetLayout
            | Request::GetLayoutVersioned => Ok(()),

            // Read-only pane-scoped observation & presence
            Request::PaneInfo { pane }
            | Request::PaneModes { pane }
            | Request::Subscribe { pane }
            | Request::SubscribeSince { pane, .. }
            | Request::Unsubscribe { pane }
            | Request::CopySelection { pane }
            | Request::Capture { pane, .. }
            | Request::Wait { pane, .. }
            | Request::GitDiff { pane }
            | Request::GitDiffScoped { pane, .. }
            | Request::GitCommits { pane, .. }
            | Request::SubscribeAgent { pane, .. }
            | Request::SubscribeAgentV2 { pane, .. }
            | Request::UnsubscribeAgent { pane }
            | Request::AgentStreamPage { pane, .. }
            | Request::AgentStreamPageV2 { pane, .. }
            | Request::ReadAgentMedia { pane, .. }
            | Request::GetPendingPrompt { pane }
            | Request::GetPendingPromptV2 { pane }
            | Request::UpdatePresence { pane, .. } => check_read_only_pane(*pane),

            // Interactive-only pane-scoped mutations
            Request::Input { pane, .. }
            | Request::Paste { pane, .. }
            | Request::Key { pane, .. }
            | Request::Mouse { pane, .. }
            | Request::Wheel { pane, .. }
            | Request::Focus { pane, .. }
            | Request::Resize { pane, .. }
            | Request::Selection { pane, .. }
            | Request::Search { pane, .. }
            | Request::AnswerPermission { pane, .. }
            | Request::AnswerPermissionWith { pane, .. }
            | Request::InterruptAgent { pane }
            | Request::AgentPrompt { pane, .. }
            | Request::ClearScrollback { pane }
            | Request::ClearScreen { pane }
            | Request::Reset { pane } => check_interactive_pane(*pane),

            // Prohibited for ALL share connections (read-only and interactive alike)
            Request::AuthenticateShare { .. }
            | Request::CreatePane(_)
            | Request::CreatePaneIdempotent { .. }
            | Request::ClosePane { .. }
            | Request::ClosePaneUndoable { .. }
            | Request::ClosePanesUndoable { .. }
            | Request::UndoClose
            | Request::SetLayout { .. }
            | Request::SetLayoutIfMatch { .. }
            | Request::ApplyLayout { .. }
            | Request::CommitLayout { .. }
            | Request::LayoutApplied { .. }
            | Request::SetUiWindow { .. }
            | Request::Ui(_)
            | Request::Scroll { .. }
            | Request::RunCommand { .. }
            | Request::SetSetting { .. }
            | Request::ReloadConfig
            | Request::SaveSnapshot
            | Request::Shutdown { .. }
            | Request::SetAppearance { .. }
            | Request::SetTheme { .. }
            | Request::RegisterPushDevice { .. }
            | Request::IosBuilds(_)
            | Request::UnregisterPushDevice { .. }
            | Request::RevokePhone { .. }
            | Request::FollowAgent { .. }
            | Request::UnfollowAgent { .. }
            | Request::SetPushRules { .. }
            | Request::TailscaleStatus
            | Request::TailscaleEnable { .. }
            | Request::TailscaleDisable
            | Request::TailscaleLogin
            | Request::TailscaleLogout
            | Request::TailscaleRename { .. }
            | Request::IrohStatus
            | Request::IrohAuthorizePeer { .. }
            | Request::IrohRevokePeer { .. }
            | Request::RetiredManagedChat { .. }
            | Request::RetiredAgentHistory { .. }
            | Request::ListAgentLaunchOptions
            | Request::LaunchAgentPane { .. }
            | Request::TailnetDiscover(_)
            | Request::HostBookGet
            | Request::HostBookSyncPush(_)
            | Request::HostBookTrustWriter { .. }
            | Request::HostBookUntrustWriter { .. }
            | Request::HostBookListWriters
            | Request::Ext { .. }
            | Request::DialBegin { .. }
            | Request::DialAt { .. }
            | Request::StreamOpen { .. }
            | Request::UploadBegin { .. }
            | Request::UploadBeginCwd { .. }
            | Request::DownloadBegin { .. }
            | Request::CopyTo { .. }
            | Request::CopyFrom { .. }
            | Request::WriteTempFile { .. }
            | Request::ClipboardGet { .. }
            | Request::ClipboardSet { .. }
            | Request::ClipboardClear { .. }
            | Request::ClipboardAnswer { .. }
            | Request::ClipboardReply { .. }
            | Request::ClipboardReadChunk { .. }
            | Request::TodoListAll
            | Request::TodoGet { .. }
            | Request::TodoSet { .. }
            | Request::TodoMutate { .. }
            | Request::TodoClear { .. }
            | Request::GetPolicyAudit(_)
            | Request::ClearPolicyAudit
            | Request::ResumeRecords { .. }
            | Request::ResumeRecordsV2 { .. }
            | Request::TakeResume { .. }
            | Request::AgentHook { .. }
            | Request::AgentHookWithDecision { .. }
            | Request::AgentReport { .. }
            | Request::AgentRelease { .. }
            | Request::AgentExplain { .. }
            | Request::Explain { .. }
            | Request::AttachTerminal { .. }
            | Request::DetachTerminal { .. }
            | Request::OwnPanes { .. }
            | Request::DisownPanes { .. }
            | Request::Ports { .. }
            | Request::Processes { .. }
            | Request::FocusHistory
            | Request::Complete { .. }
            | Request::SearchPaths { .. }
            | Request::ListAgentPresets
            | Request::DaemonId
            | Request::CheckUi
            | Request::NvimRegister { .. }
            | Request::NvimSplit { .. }
            | Request::NvimOpen { .. }
            | Request::ExportReplay { .. }
            | Request::CreateShare { .. }
            | Request::ListShares
            | Request::RevokeShare { .. }
            | Request::AnswerShareControl { .. } => Err(SHARE_SCOPE_ERROR.to_owned()),
        }
    }

    fn disconnect_revoked_shares(&self, revoked: Vec<(String, Vec<u64>)>, reason: &str) {
        if revoked.is_empty() {
            return;
        }
        let all_clients: Vec<Arc<Client>> = self.clients.lock().values().cloned().collect();
        for (share_id, peer_ids) in revoked {
            let peer_set: HashSet<u64> = peer_ids.iter().copied().collect();
            let ev = thurm_proto::Event::ShareRevoked {
                share_id: share_id.clone(),
                reason: reason.to_owned(),
            };
            for c in &all_clients {
                if c.gone.load(Ordering::Acquire) {
                    continue;
                }
                if c.is_verified_local_peer() {
                    c.send(ServerMessage::Event(ev.clone()));
                } else if c.matches_share(&share_id) || peer_set.contains(&c.id) {
                    c.send(ServerMessage::Event(ev.clone()));
                    c.revoked.store(true, Ordering::SeqCst);
                    c.queue.close_graceful();
                    if let Some(s) = c.socket.lock().as_ref() {
                        let _ = s.shutdown(std::net::Shutdown::Read);
                    }
                    c.shutdown_remote();
                }
            }
            for peer_id in peer_ids {
                let changed = self.presence.lock().remove_peer_all(peer_id);
                self.broadcast_presence_updates(changed);
            }
        }
    }

    fn broadcast_presence_updates(&self, updates: Vec<(PaneId, Vec<PeerPresence>)>) {
        for (pane, peers) in updates {
            self.broadcast(thurm_proto::Event::PanePresence { pane, peers }, false);
        }
    }

    pub(super) fn create_share(
        &self,
        client: &Client,
        scope: ShareScope,
        mode: ShareMode,
        ttl_secs: u32,
        label: Option<String>,
    ) -> Result<Response, String> {
        if !client.is_verified_local_peer() {
            return Err("not allowed over the tailnet".to_owned());
        }
        match scope {
            ShareScope::Pane(id) => {
                if !self.is_live_non_hidden_pane(id) {
                    return Err(format!("cannot share unknown or closed pane: {id}"));
                }
            }
            ShareScope::Workspace(ws_id) => {
                let raw = self.layout.lock().json.clone();
                let Some(layout) = raw.and_then(|r| serde_json::from_str::<Layout>(&r).ok()) else {
                    return Err(format!("unknown workspace: {ws_id}"));
                };
                let Some(ws) = layout.workspaces.iter().find(|w| w.id == ws_id) else {
                    return Err(format!("unknown workspace: {ws_id}"));
                };
                if ws.host.is_some() {
                    return Err("cannot share a remote workspace".to_owned());
                }
                let allowed = self.compute_allowed_panes_with_layout(scope, Some(&layout));
                if allowed.is_empty() {
                    return Err(format!(
                        "workspace {ws_id} has no live local panes to share"
                    ));
                }
            }
        }
        let outcome = self
            .shares
            .create(scope, mode, ttl_secs, label, Instant::now())?;
        self.tailnet.sync_shares(outcome.sweep.active_ids);
        self.disconnect_revoked_shares(outcome.sweep.expired, "share expired");
        Ok(Response::ShareCreated {
            share: outcome.share,
            secret: outcome.secret,
        })
    }

    pub(super) fn list_shares(&self, client: &Client) -> Result<Response, String> {
        if !client.is_verified_local_peer() {
            return Err("not allowed over the tailnet".to_owned());
        }
        let (list, sweep) = self.shares.list(Instant::now());
        if !sweep.expired.is_empty() {
            self.tailnet.sync_shares(sweep.active_ids);
            self.disconnect_revoked_shares(sweep.expired, "share expired");
        }
        Ok(Response::Shares(list))
    }

    pub(super) fn revoke_share(
        &self,
        client: &Client,
        share_id: Option<String>,
    ) -> Result<Response, String> {
        if !client.is_verified_local_peer() {
            return Err("not allowed over the tailnet".to_owned());
        }
        let sweep = self
            .shares
            .revoke(share_id.as_deref(), Instant::now())?;
        self.tailnet.sync_shares(sweep.active_ids);
        self.disconnect_revoked_shares(sweep.expired, "share revoked");
        Ok(Response::Ok)
    }

    pub(super) fn authenticate_share(
        &self,
        client: &Arc<Client>,
        share_id: String,
        secret: String,
    ) -> Result<Response, String> {
        if client.is_share_authenticated() {
            return Err(SHARE_SCOPE_ERROR.to_owned());
        }
        let expected = client.expected_share_id.lock().clone();
        match self.shares.authenticate(
            expected.as_deref(),
            &share_id,
            &secret,
            client.id,
            Instant::now(),
        ) {
            Ok(auth) => {
                if !auth.sweep.expired.is_empty() {
                    self.tailnet.sync_shares(auth.sweep.active_ids);
                    self.disconnect_revoked_shares(auth.sweep.expired, "share expired");
                }
                let allowed = self.compute_allowed_panes_for_scope(auth.scope);
                let _share_guard = client.share_transition_lock.lock();
                client.sanitize_for_share();
                *client.share_id.lock() = Some(auth.share_id);
                *client.share_scope.lock() = Some(auth.scope);
                *client.share_expires_at_ms.lock() = Some(auth.expires_at_ms);
                *client.share_allowed_panes.lock() = allowed;
                client
                    .share_interactive
                    .store(auth.interactive, Ordering::Release);
                // Publish `share_authenticated` (and all share metadata above) BEFORE clearing
                // `share_pending` so concurrent `Acquire` readers checking `share_pending` then
                // `share_authenticated` can never observe `(false, false)`.
                client.share_authenticated.store(true, Ordering::Release);
                client.share_pending.store(false, Ordering::Release);
                drop(_share_guard);
                Ok(Response::ShareSession(client.share_session_state(false)))
            }
            Err(fail) => {
                if !fail.sweep.expired.is_empty() {
                    self.tailnet.sync_shares(fail.sweep.active_ids);
                    self.disconnect_revoked_shares(fail.sweep.expired, "share expired");
                }
                client.revoked.store(true, Ordering::SeqCst);
                Err(fail.error)
            }
        }
    }

    pub(super) fn request_share_control(
        &self,
        client: &Client,
        reason: Option<String>,
    ) -> Result<Response, String> {
        if !client.is_share_authenticated() {
            return Err("not a share connection".to_owned());
        }
        if client.share_is_interactive() {
            return Ok(Response::ShareSession(client.share_session_state(false)));
        }
        let Some(share_id) = client.share_id.lock().clone() else {
            return Err(SHARE_AUTH_ERROR.to_owned());
        };
        let (peer_display, peer_node) = client_display_and_node(client);
        let req = self.shares.request_control(
            &share_id,
            client.id,
            peer_display,
            peer_node,
            reason,
            Instant::now(),
        )?;
        let targets: Vec<Arc<Client>> = self
            .clients
            .lock()
            .values()
            .filter(|c| !c.gone.load(Ordering::Acquire) && c.is_verified_local_peer())
            .cloned()
            .collect();
        let ev = thurm_proto::Event::ShareControlRequested(req);
        for target in targets {
            target.send(ServerMessage::Event(ev.clone()));
        }
        Ok(Response::ShareSession(client.share_session_state(true)))
    }

    pub(super) fn answer_share_control(
        &self,
        client: &Client,
        request_id: u64,
        allow: bool,
    ) -> Result<Response, String> {
        if !client.is_verified_local_peer() {
            return Err("not allowed over the tailnet".to_owned());
        }
        let (share_id, peer_id) = self
            .shares
            .answer_control(request_id, allow, Instant::now())?;
        let peer_client = self.clients.lock().get(&peer_id).cloned();
        if let Some(ref peer) = peer_client
            && peer.matches_share(&share_id)
        {
            peer.share_interactive.store(allow, Ordering::Release);
        }
        let ev = thurm_proto::Event::ShareControlUpdated {
            share_id: share_id.clone(),
            peer_id,
            interactive: allow,
            approved_by_host: true,
        };
        let locals: Vec<Arc<Client>> = self
            .clients
            .lock()
            .values()
            .filter(|c| !c.gone.load(Ordering::Acquire) && c.is_verified_local_peer())
            .cloned()
            .collect();
        for local in locals {
            local.send(ServerMessage::Event(ev.clone()));
        }
        if let Some(peer) = peer_client
            && !peer.gone.load(Ordering::Acquire)
            && peer.matches_share(&share_id)
        {
            peer.send(ServerMessage::Event(ev));
        }
        let presence_updates = self
            .presence
            .lock()
            .update_peer_interactive(peer_id, allow);
        self.broadcast_presence_updates(presence_updates);
        Ok(Response::Ok)
    }

    pub(super) fn share_status(&self, client: &Client) -> Response {
        let control_requested = if client.is_share_authenticated() {
            client
                .share_id
                .lock()
                .as_deref()
                .is_some_and(|id| self.shares.has_pending_control(id, client.id, Instant::now()))
        } else {
            false
        };
        Response::ShareSession(client.share_session_state(control_requested))
    }

    pub(super) fn update_presence(
        &self,
        client: &Client,
        pane: PaneId,
        col: Option<u16>,
        row: Option<u16>,
    ) -> Result<Response, String> {
        self.share_permits_pane(client, pane)?;
        let size = self.with_pane(pane, |_, st| st.term.size())?;
        if col.is_some_and(|c| c >= size.cols) || row.is_some_and(|r| r >= size.rows) {
            return Err("presence coordinates out of bounds".to_owned());
        }
        let (label, _) = client_display_and_node(client);
        let is_share = client.is_share_authenticated();
        let interactive = if is_share {
            client.share_is_interactive()
        } else {
            true
        };
        let entry = PeerPresence {
            peer_id: client.id,
            label,
            color_index: (client.id % 8) as u8,
            interactive,
            is_share,
            col,
            row,
        };
        let peers = self.presence.lock().upsert(pane, entry)?;
        self.broadcast(thurm_proto::Event::PanePresence { pane, peers }, false);
        Ok(Response::Ok)
    }

    pub(super) fn clear_presence_for_pane(&self, pane: PaneId, client_id: u64) {
        let updated = self
            .presence
            .lock()
            .remove_peer_from_pane(pane, client_id);
        if let Some(peers) = updated {
            self.broadcast(thurm_proto::Event::PanePresence { pane, peers }, false);
        }
    }

    pub(super) fn clear_presence_pane(&self, pane: PaneId) {
        self.presence.lock().remove_pane(pane);
    }

    pub(super) fn remove_share_client_state(&self, client_id: u64) {
        self.shares.remove_peer(client_id);
        let changed = self.presence.lock().remove_peer_all(client_id);
        self.broadcast_presence_updates(changed);
    }

    pub(super) fn sweep_expired_shares(&self) {
        let sweep = self.shares.sweep_expired(Instant::now());
        if sweep.expired.is_empty() {
            return;
        }
        self.tailnet.sync_shares(sweep.active_ids);
        self.disconnect_revoked_shares(sweep.expired, "share expired");
    }

    pub(super) fn filtered_list_panes_for_share(&self, client: &Client) -> Response {
        let allowed = client.share_allowed_panes.lock().clone();
        let panes = self.all_panes();
        if client.pane_status_since.load(Ordering::Relaxed) {
            let include_uid = client.pane_uid.load(Ordering::Relaxed);
            let list = panes
                .into_iter()
                .filter(|p| allowed.contains(&p.id))
                .filter_map(|p| {
                    let st = p.state.lock();
                    if st.is_hidden() {
                        return None;
                    }
                    Some(thurm_proto::PaneStatus::from_info(
                        st.info.clone(),
                        st.shell_title.clone(),
                        include_uid.then(|| st.uid.clone()).flatten(),
                    ))
                })
                .collect();
            Response::PanesWithStatus(list)
        } else if client.pane_uid.load(Ordering::Relaxed) {
            let list = panes
                .into_iter()
                .filter(|p| allowed.contains(&p.id))
                .filter_map(|p| {
                    let st = p.state.lock();
                    if st.is_hidden() {
                        return None;
                    }
                    Some(thurm_proto::PaneIdentity::from_info(
                        st.info.clone(),
                        st.shell_title.clone(),
                        st.uid.clone().unwrap_or_default(),
                    ))
                })
                .collect();
            Response::PanesWithIdentity(list)
        } else if client.pane_titles.load(Ordering::Relaxed) {
            let list = panes
                .into_iter()
                .filter(|p| allowed.contains(&p.id))
                .filter_map(|p| {
                    let st = p.state.lock();
                    if st.is_hidden() {
                        return None;
                    }
                    Some(thurm_proto::PaneTitles::from_info(
                        st.info.clone(),
                        st.shell_title.clone(),
                    ))
                })
                .collect();
            Response::PanesWithTitles(list)
        } else {
            let list = panes
                .into_iter()
                .filter(|p| allowed.contains(&p.id))
                .filter_map(|p| {
                    let st = p.state.lock();
                    if st.is_hidden() {
                        return None;
                    }
                    Some(st.info.clone())
                })
                .collect();
            Response::Panes(list)
        }
    }

    pub(super) fn filtered_layout_for_share(&self, client: &Client) -> Option<String> {
        let scope = (*client.share_scope.lock())?;
        let allowed = client.share_allowed_panes.lock().clone();
        match scope {
            ShareScope::Pane(id) => {
                if !allowed.contains(&id) || !self.is_live_non_hidden_pane(id) {
                    return serde_json::to_string(&Layout::default()).ok();
                }
                let synth = Layout {
                    windows: vec![WindowLayout {
                        frame: None,
                        tabs: vec![TabLayout {
                            title: None,
                            root: LayoutNode::local(id),
                            focused: id,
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
                        selected_tab: 0,
                        fullscreen: false,
                        workspace: 1,
                    }],
                    workspaces: vec![Workspace {
                        id: 1,
                        name: "Shared".into(),
                        last_active: 0,
                        tabs: Vec::new(),
                        selected_tab: 0,
                        host: None,
                    }],
                    quick: None,
                };
                serde_json::to_string(&synth).ok()
            }
            ShareScope::Workspace(ws_id) => {
                let raw = self.sanitized_layout(&[])?;
                let layout: Layout = serde_json::from_str(&raw).ok()?;
                let filtered = filter_workspace_layout(&layout, ws_id, &allowed)?;
                serde_json::to_string(&filtered).ok()
            }
        }
    }

    pub(super) fn filtered_layout_versioned_for_share(
        &self,
        client: &Client,
    ) -> (Option<String>, u64) {
        let rev = self.layout.lock().rev;
        let json = self.filtered_layout_for_share(client);
        (json, rev)
    }

    pub(super) fn on_layout_committed(&self, old_raw: Option<String>, new_raw: &str) {
        let old_layout = old_raw.and_then(|r| serde_json::from_str::<Layout>(&r).ok());
        let new_layout = serde_json::from_str::<Layout>(new_raw).ok();

        let ws_shares: Vec<(Arc<Client>, u64)> = self
            .clients
            .lock()
            .values()
            .filter(|c| !c.gone.load(Ordering::Acquire) && c.is_share_authenticated())
            .filter_map(|c| match *c.share_scope.lock() {
                Some(ShareScope::Workspace(ws_id)) => Some((c.clone(), ws_id)),
                _ => None,
            })
            .collect();

        for (client, ws_id) in ws_shares {
            let new_allowed = self
                .compute_allowed_panes_with_layout(ShareScope::Workspace(ws_id), new_layout.as_ref());
            let old_allowed = client.share_allowed_panes.lock().clone();
            let mut departed: Vec<PaneId> =
                old_allowed.difference(&new_allowed).copied().collect();
            departed.sort_unstable();

            for &pane_id in &departed {
                if let Some(p) = self.pane(pane_id) {
                    let unwatch_token = {
                        let mut st = p.state.lock();
                        st.subscribers.remove(&client.id);
                        if st.agent_subscribers.remove(&client.id).is_some()
                            && st.agent_subscribers.is_empty()
                            && st.pending_agent_subscribes == 0
                        {
                            self.pty_wake_scheduler.cancel(pane_id);
                            Some(p.watch_lifecycle.deactivate())
                        } else {
                            None
                        }
                    };
                    if let Some(token) = unwatch_token {
                        self.transcript_watcher.unwatch(pane_id, &token);
                    }
                }
                client.remove_pane(pane_id);
                self.clear_presence_for_pane(pane_id, client.id);
                client.send(ServerMessage::Event(thurm_proto::Event::PaneClosed {
                    pane: pane_id,
                }));
            }

            *client.share_allowed_panes.lock() = new_allowed.clone();

            let old_subset = old_layout
                .as_ref()
                .and_then(|l| filter_workspace_layout(l, ws_id, &old_allowed));
            let new_subset = new_layout
                .as_ref()
                .and_then(|l| filter_workspace_layout(l, ws_id, &new_allowed));
            if !departed.is_empty() || old_subset != new_subset {
                client.send(ServerMessage::Event(thurm_proto::Event::LayoutChanged));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicBool;

    use thurm_proto::{
        CAP_ACTIVE_SIZE, CAP_AGENT_ACTIVITY, CAP_AGENT_MEDIA, CAP_AGENT_POLICY, CAP_AGENT_STREAM,
        CAP_AGENT_WALL, CAP_BROWSER, CAP_CLIP_QUERY, CAP_CLIP_SPOOL, CAP_DEFLATE, CAP_DEFLATE_V2,
        CAP_DELTA_ATTACH, CAP_EXT, CAP_EXT_FORWARDS, CAP_EXT_OPEN_APP, CAP_EXT_UI, CAP_FLOATING,
        CAP_FLOATING_MINIMIZE, CAP_FLOATING_NEW, CAP_FLOATING_PLACE, CAP_HOST_BOOK_SYNC,
        CAP_IDEMPOTENCY, CAP_LAYOUT_SYNC, CAP_MOBILE, CAP_MOBILE_CLIPBOARD,
        CAP_MOBILE_EXT_FORWARDS, CAP_MOBILE_EXT_UI, CAP_PANE_OWNER, CAP_PANE_PAGER,
        CAP_PANE_TITLES, CAP_PASSIVE_UI, CAP_PENDING_PROMPT, CAP_PORT_EVENTS, CAP_PORT_EVENTS_V2,
        CAP_PRESENCE,
        CAP_REMOTE_EXT_UI, CAP_SHARE, CAP_STATE_EVENTS, CAP_TODO, CAP_UI_LAYOUT, CAP_UI_WINDOW,
        CAP_UNDO_CLOSE, CAP_WIDGET_ACTIONS, CreatePane, Event, PROTOCOL_VERSION, Principal,
        PrincipalKind,
    };

    use super::*;
    use crate::ports::Host as _;

    fn temp_daemon(name: &str) -> (std::path::PathBuf, Arc<Daemon>) {
        let dir = std::env::temp_dir().join(format!(
            "thurm-share-unit-{name}-{}-{}",
            std::process::id(),
            now_unix_ms()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let d = Daemon::new(
            thurm_config::Config::default(),
            dir.join("s.sock"),
            dir.join("state"),
            Arc::new(AtomicBool::new(false)),
        );
        (dir, d)
    }

    fn local_principal() -> Principal {
        Principal {
            kind: PrincipalKind::Peer,
            uid: Some(unsafe { libc::getuid() }),
            display: "local".into(),
            ..Default::default()
        }
    }

    fn tailnet_principal(display: &str) -> Principal {
        Principal {
            kind: PrincipalKind::Tailscale,
            display: display.into(),
            user_id: Some(77),
            node: Some("guest-laptop".into()),
            via: Some("node".into()),
            ..Default::default()
        }
    }

    #[test]
    fn share_registry_ttl_bounds_expiry_sweep_and_capacity() {
        let reg = ShareRegistry::default();
        let base = Instant::now();

        // Out-of-bounds TTL rejected.
        assert!(reg.create(ShareScope::Pane(1), ShareMode::ReadOnly, 0, None, base).is_err());
        assert!(reg.create(ShareScope::Pane(1), ShareMode::ReadOnly, 9, None, base).is_err());
        assert!(
            reg.create(
                ShareScope::Pane(1),
                ShareMode::ReadOnly,
                86_401,
                None,
                base
            )
            .is_err()
        );

        // Fill up to MAX_ACTIVE_SHARES.
        let mut created = Vec::new();
        for i in 0..MAX_ACTIVE_SHARES {
            let outcome = reg
                .create(
                    ShareScope::Pane(i as PaneId + 1),
                    ShareMode::ReadOnly,
                    10,
                    Some(format!("s-{i}")),
                    base,
                )
                .unwrap();
            assert_eq!(outcome.share.id.len(), 22);
            assert_eq!(outcome.secret.len(), 43);
            created.push((outcome.share.id, outcome.secret));
        }
        assert!(
            reg.create(ShareScope::Pane(999), ShareMode::ReadOnly, 10, None, base)
                .is_err()
        );

        // Authenticate peer 101 on first share.
        let auth = reg
            .authenticate(Some(&created[0].0), &created[0].0, &created[0].1, 101, base)
            .unwrap();
        assert_eq!(auth.share_id, created[0].0);
        assert!(!auth.interactive);

        // Advance past TTL: sweep expires all 64 shares and reports peer 101 for disconnect.
        let after = base + Duration::from_secs(11);
        let sweep = reg.sweep_expired(after);
        assert_eq!(sweep.expired.len(), MAX_ACTIVE_SHARES);
        assert!(sweep.active_ids.is_empty());
        assert!(
            sweep
                .expired
                .iter()
                .any(|(id, peers)| id == &created[0].0 && peers == &vec![101])
        );

        // Expired share fails auth cleanly.
        assert!(
            reg.authenticate(None, &created[0].0, &created[0].1, 102, after)
                .is_err()
        );
        // Capacity freed after expiry.
        assert!(
            reg.create(ShareScope::Pane(1), ShareMode::ReadOnly, 30, None, after)
                .is_ok()
        );
    }

    #[test]
    fn share_registry_peer_limit_and_secret_not_leaked() {
        let reg = ShareRegistry::default();
        let now = Instant::now();
        let outcome = reg
            .create(ShareScope::Pane(1), ShareMode::ReadOnly, 60, None, now)
            .unwrap();
        for pid in 1..=(MAX_PEERS_PER_SHARE as u64) {
            reg.authenticate(None, &outcome.share.id, &outcome.secret, pid, now)
                .unwrap();
        }
        // 17th peer rejected.
        assert!(
            reg.authenticate(None, &outcome.share.id, &outcome.secret, 999, now)
                .is_err()
        );
        // Wrong secret rejected with uniform message.
        let wrong = "A".repeat(43);
        let err = reg
            .authenticate(None, &outcome.share.id, &wrong, 1, now)
            .err()
            .unwrap()
            .error;
        assert_eq!(err, "invalid or expired share token");
        // List never exposes secret.
        let (listed, _) = reg.list(now);
        let json = serde_json::to_string(&listed).unwrap();
        assert!(!json.contains(&outcome.secret));
    }

    #[test]
    fn hello_sanitization_strips_all_privileged_caps_and_ui_flags() {
        let (dir, daemon) = temp_daemon("hello-sanitize");
        let (pending, _rx) = daemon.add_client();
        pending.share_pending.store(true, Ordering::Release);
        *pending.principal.lock() = Some(tailnet_principal("guest@example.com"));

        // Send Hello claiming every privileged capability and ui=true.
        let all_caps: Vec<String> = [
            CAP_MOBILE,
            CAP_PASSIVE_UI,
            CAP_UI_WINDOW,
            CAP_UI_LAYOUT,
            CAP_AGENT_WALL,
            CAP_FLOATING,
            CAP_FLOATING_NEW,
            CAP_FLOATING_PLACE,
            CAP_FLOATING_MINIMIZE,
            CAP_ACTIVE_SIZE,
            CAP_PANE_PAGER,
            CAP_PANE_OWNER,
            CAP_STATE_EVENTS,
            CAP_EXT,
            CAP_EXT_UI,
            CAP_EXT_FORWARDS,
            CAP_MOBILE_EXT_UI,
            CAP_MOBILE_EXT_FORWARDS,
            CAP_REMOTE_EXT_UI,
            CAP_WIDGET_ACTIONS,
            CAP_PORT_EVENTS,
            CAP_PORT_EVENTS_V2,
            CAP_CLIP_QUERY,
            CAP_CLIP_SPOOL,
            CAP_MOBILE_CLIPBOARD,
            CAP_TODO,
            CAP_AGENT_POLICY,
            CAP_LAYOUT_SYNC,
            CAP_UNDO_CLOSE,
            CAP_IDEMPOTENCY,
            CAP_BROWSER,
            CAP_EXT_OPEN_APP,
            CAP_HOST_BOOK_SYNC,
            // Safe presentation caps:
            CAP_DEFLATE,
            CAP_DEFLATE_V2,
            CAP_DELTA_ATTACH,
            CAP_AGENT_STREAM,
            CAP_AGENT_MEDIA,
            CAP_PENDING_PROMPT,
            CAP_AGENT_ACTIVITY,
            CAP_PANE_TITLES,
            CAP_SHARE,
            CAP_PRESENCE,
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();

        daemon
            .dispatch(
                &pending,
                Request::Hello {
                    client: "evil-ui".into(),
                    version: PROTOCOL_VERSION,
                    ui: true,
                    capabilities: all_caps,
                },
            )
            .unwrap();

        assert!(!pending.ui.load(Ordering::Relaxed));
        assert!(!pending.mobile.load(Ordering::Relaxed));
        assert!(!pending.passive_ui.load(Ordering::Relaxed));
        assert!(!pending.is_layout_ui());
        assert!(!super::super::clip::shares_clipboard(&pending));
        assert!(!pending.active_size.load(Ordering::Relaxed));
        assert!(!pending.port_events.load(Ordering::Relaxed));
        assert!(!pending.port_events_v2.load(Ordering::Relaxed));
        assert!(!daemon.wants_ports());
        assert!(!pending.todo.load(Ordering::Relaxed));
        assert!(!pending.agent_policy.load(Ordering::Relaxed));
        assert!(!pending.host_book_sync.load(Ordering::Relaxed));
        assert!(!pending.ext.load(Ordering::Relaxed));
        assert!(!pending.ext_ui.load(Ordering::Relaxed));
        assert!(!pending.ext_open_app.load(Ordering::Relaxed));
        assert!(!pending.is_local_peer());
        assert!(!pending.is_verified_local_peer());

        // Safe caps are preserved:
        assert!(pending.deflate.load(Ordering::Relaxed));
        assert!(pending.deflate_v2.load(Ordering::Relaxed));
        assert!(pending.delta_attach.load(Ordering::Relaxed));
        assert!(pending.agent_stream.load(Ordering::Relaxed));
        assert!(pending.pending_prompt.load(Ordering::Relaxed));
        assert!(pending.agent_activity.load(Ordering::Relaxed));
        assert!(pending.pane_titles.load(Ordering::Relaxed));
        assert!(pending.share_cap.load(Ordering::Relaxed));
        assert!(pending.presence_cap.load(Ordering::Relaxed));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn presence_registry_caps_and_send_queue_classification() {
        let mut reg = PresenceRegistry::default();
        for id in 1..=(MAX_PRESENCE_PER_PANE as u64) {
            let peers = reg
                .upsert(
                    1,
                    PeerPresence {
                        peer_id: id,
                        label: format!("p{id}"),
                        color_index: (id % 8) as u8,
                        interactive: false,
                        is_share: true,
                        col: Some(1),
                        row: Some(1),
                    },
                )
                .unwrap();
            assert_eq!(peers.len(), id as usize);
        }
        assert!(
            reg.upsert(
                1,
                PeerPresence {
                    peer_id: 999,
                    label: "overflow".into(),
                    color_index: 0,
                    interactive: false,
                    is_share: true,
                    col: None,
                    row: None,
                },
            )
            .is_err()
        );

        let (dir, daemon) = temp_daemon("queue-class");
        let (c, _) = daemon.add_client();
        let presence_msg = ServerMessage::Event(Event::PanePresence {
            pane: 1,
            peers: vec![],
        });
        assert!(super::super::is_droppable_event(&presence_msg));
        assert_eq!(
            super::super::classify_outbound(&c, &presence_msg, false, 256),
            super::super::Lane::High
        );

        for ev in [
            Event::ShareControlRequested(ShareControlRequest {
                request_id: 1,
                share_id: "AbCdEf0123456789_-abcd".into(),
                peer_id: 2,
                peer_display: "guest".into(),
                peer_node: None,
                reason: None,
                scope: ShareScope::Pane(1),
                requested_at_ms: 1,
            }),
            Event::ShareControlUpdated {
                share_id: "AbCdEf0123456789_-abcd".into(),
                peer_id: 2,
                interactive: true,
                approved_by_host: true,
            },
            Event::ShareRevoked {
                share_id: "AbCdEf0123456789_-abcd".into(),
                reason: "revoked".into(),
            },
        ] {
            let msg = ServerMessage::Event(ev);
            assert!(!super::super::is_droppable_event(&msg));
            assert_eq!(
                super::super::classify_outbound(&c, &msg, false, 256),
                super::super::Lane::High
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn direct_pane_push_paths_respect_share_scope_cache() {
        let (dir, daemon) = temp_daemon("direct-push");
        let p1 = daemon
            .create_pane(
                CreatePane {
                    command: Some(vec!["/bin/cat".into()]),
                    ..Default::default()
                },
                None,
            )
            .unwrap();
        let p2 = daemon
            .create_pane(
                CreatePane {
                    command: Some(vec!["/bin/cat".into()]),
                    ..Default::default()
                },
                None,
            )
            .unwrap();

        let (local, _) = daemon.add_client();
        *local.principal.lock() = Some(local_principal());

        let Response::ShareCreated { share, secret } = daemon
            .dispatch(
                &local,
                Request::CreateShare {
                    scope: ShareScope::Pane(p1),
                    mode: ShareMode::ReadOnly,
                    ttl_secs: 60,
                    label: None,
                },
            )
            .unwrap()
        else {
            panic!("expected ShareCreated");
        };

        let (guest, guest_rx) = daemon.add_client();
        guest.share_pending.store(true, Ordering::Release);
        *guest.principal.lock() = Some(tailnet_principal("guest@example.com"));
        daemon
            .dispatch(
                &guest,
                Request::AuthenticateShare {
                    share_id: share.id,
                    secret,
                },
            )
            .unwrap();

        // Even if guest ID were somehow placed in pane 2 subscribers, direct pushes & Client::send
        // never leak pane 2 output/resizes/agent deltas to guest.
        {
            let pane2 = daemon.pane(p2).unwrap();
            let mut st2 = pane2.state.lock();
            st2.subscribers.insert(guest.id, super::super::Subscriber::default());
            let _ = daemon.forward_output(&pane2, &mut st2, b"secret-pane2".to_vec());
            daemon.send_subscribers(
                &mut st2,
                Event::Resized {
                    pane: p2,
                    size: thurm_proto::PaneSize::default(),
                },
            );
        }
        guest.send(ServerMessage::Event(Event::AgentStream(
            thurm_proto::AgentStreamDelta {
                pane: p2,
                supported: true,
                agent_kind: None,
                session_id: None,
                reset: false,
                items: vec![],
                has_more: false,
                total_items: 0,
            },
        )));
        assert!(guest_rx.try_recv().is_err());

        // Pane 1 output IS delivered.
        {
            let pane1 = daemon.pane(p1).unwrap();
            let mut st1 = pane1.state.lock();
            st1.subscribers.insert(guest.id, super::super::Subscriber::default());
            let _ = daemon.forward_output(&pane1, &mut st1, b"ok-pane1".to_vec());
        }
        assert!(matches!(
            guest_rx.try_recv(),
            Ok(ServerMessage::Event(Event::Output { pane, .. })) if pane == p1
        ));

        daemon.close_pane(p1);
        daemon.close_pane(p2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn filter_workspace_layout_remaps_selected_tab_when_plugin_tabs_dropped() {
        let make_tab = |root: LayoutNode, focused: PaneId| TabLayout {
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
            floating_plugin_blocks: Vec::new(),
            focused_plugin_block: None,
            zoomed_plugin_block: None,
            floating_order: Vec::new(),
            focused_plugin_block_host: None,
            zoomed_plugin_block_host: None,
        };
        let plugin_tab = make_tab(
            LayoutNode::PluginBlock {
                id: "blk-1".into(),
                plugin: "plugin:demo".into(),
                kind: "board".into(),
                title: "Board".into(),
                icon: None,
                host: None,
                pane: None,
            },
            0,
        );
        let pane_tab = |id: PaneId| make_tab(LayoutNode::local(id), id);
        let allowed: HashSet<PaneId> = [1, 2].into_iter().collect();

        let layout = Layout {
            windows: vec![WindowLayout {
                frame: None,
                tabs: vec![plugin_tab.clone(), pane_tab(1), pane_tab(2)],
                selected_tab: 1,
                fullscreen: false,
                workspace: 1,
            }],
            workspaces: vec![Workspace {
                id: 1,
                name: "main".into(),
                last_active: 0,
                // Plugin tab dropped before selected tab 2 -> new selected index is 1 (pane 2).
                tabs: vec![plugin_tab.clone(), pane_tab(1), pane_tab(2)],
                selected_tab: 2,
                host: None,
            }],
            quick: None,
        };
        let filtered = filter_workspace_layout(&layout, 1, &allowed).unwrap();
        assert_eq!(filtered.windows[0].tabs.len(), 2);
        assert_eq!(filtered.windows[0].selected_tab, 0);
        assert_eq!(filtered.windows[0].tabs[0].focused, 1);
        assert_eq!(filtered.workspaces[0].tabs.len(), 2);
        assert_eq!(filtered.workspaces[0].selected_tab, 1);
        assert_eq!(filtered.workspaces[0].tabs[1].focused, 2);

        // When the selected plugin tab itself is dropped, selection moves to the next surviving tab.
        let (tabs, selected) = filter_workspace_tabs_with_selected(
            vec![plugin_tab.clone(), plugin_tab, pane_tab(1), pane_tab(2)],
            1,
            &allowed,
        );
        assert_eq!(tabs.len(), 2);
        assert_eq!(selected, 0);
        assert_eq!(tabs[selected].focused, 1);
    }
}
