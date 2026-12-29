//! Declarative command lenses registry and bounded per-pane LRU cache.
//!
//! Locking discipline:
//! - `Ext::lenses` is a leaf lock: never acquire `Daemon::clients`, `Daemon::panes`, or
//!   `pane.state` while holding it.
//! - Lens parsing (built-in and Lua plugin dispatch) ALWAYS runs outside `pane.state`.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::time::Instant;

use thurm_lens::BUILTIN_LENSES;
use thurm_proto::PaneId;
use thurm_proto::ext::{
    LENS_MAX_DEFS_PER_PLUGIN, LENS_MAX_VIEWS_PER_PANE, LensClearedNotice, LensDef, LensInfo,
    LensRenderParams, LensView, validate_lens_def, validate_lens_render_params,
    validate_lens_view,
};

use super::widgets::TokenBucket;

struct PluginLensRecord {
    owner_client_id: u64,
    source: String,
    def: LensDef,
}

#[derive(Default)]
struct PaneLensCache {
    views: HashMap<u64, LensView>,
    /// LRU order: front = oldest, back = most recently used.
    lru: VecDeque<u64>,
}

impl PaneLensCache {
    fn insert(&mut self, view: LensView) {
        let id = view.block_id;
        self.lru.retain(|&x| x != id);
        if !self.views.contains_key(&id)
            && self.views.len() >= LENS_MAX_VIEWS_PER_PANE
            && let Some(oldest) = self.lru.pop_front()
        {
            self.views.remove(&oldest);
        }
        self.views.insert(id, view);
        self.lru.push_back(id);
    }

    fn get_one(&mut self, block_id: u64) -> Option<LensView> {
        let view = self.views.get(&block_id)?.clone();
        self.lru.retain(|&x| x != block_id);
        self.lru.push_back(block_id);
        Some(view)
    }

    fn get_all(&self) -> Vec<LensView> {
        let mut out: Vec<LensView> = self.views.values().cloned().collect();
        out.sort_by_key(|v| v.block_id);
        out
    }

    fn remove_block(&mut self, block_id: u64) -> bool {
        self.lru.retain(|&x| x != block_id);
        self.views.remove(&block_id).is_some()
    }
}

pub(super) struct MatchedPluginLens {
    pub(super) owner_client_id: u64,
    pub(super) lens_id: String,
}

/// Maximum number of distinct panes retained in the lens cache.
const LENS_MAX_CACHED_PANES: usize = 256;

/// Maximum pending plugin-lens parse dispatches tracked concurrently.
const LENS_MAX_PENDING_PARSES: usize = 256;

struct PendingParse {
    owner_client_id: u64,
    lens_id: String,
    exit_code: Option<i32>,
    #[allow(dead_code)]
    dispatched_at: Instant,
}

#[derive(Default)]
pub(super) struct LensRegistry {
    /// Plugin lens definitions keyed by `(owner_client_id, lens_id)`.
    defs: BTreeMap<(u64, String), PluginLensRecord>,
    /// Bounded LRU cache of parsed lens views per pane.
    panes: HashMap<PaneId, PaneLensCache>,
    /// Pane LRU order: front = oldest, back = most recently used.
    pane_lru: VecDeque<PaneId>,
    /// Pending authorized plugin-lens dispatches keyed by `(pane, block_id)`.
    pending: HashMap<(PaneId, u64), PendingParse>,
    /// Pending dispatch LRU order: front = oldest, back = most recently used.
    pending_lru: VecDeque<(PaneId, u64)>,
    rate_limits: HashMap<u64, TokenBucket>,
    seq: u64,
}

impl LensRegistry {
    fn next_seq(&mut self) -> u64 {
        self.seq = self.seq.saturating_add(1);
        self.seq
    }

    fn touch_pane_lru(&mut self, pane: PaneId) {
        self.pane_lru.retain(|&p| p != pane);
        if !self.panes.contains_key(&pane)
            && self.panes.len() >= LENS_MAX_CACHED_PANES
            && let Some(oldest) = self.pane_lru.pop_front()
        {
            self.panes.remove(&oldest);
        }
        self.pane_lru.push_back(pane);
    }

    pub(super) fn record_pending(
        &mut self,
        pane: PaneId,
        block_id: u64,
        owner_client_id: u64,
        lens_id: String,
        exit_code: Option<i32>,
        now: Instant,
    ) {
        let key = (pane, block_id);
        self.pending_lru.retain(|&k| k != key);
        if !self.pending.contains_key(&key)
            && self.pending.len() >= LENS_MAX_PENDING_PARSES
            && let Some(oldest) = self.pending_lru.pop_front()
        {
            self.pending.remove(&oldest);
        }
        self.pending.insert(
            key,
            PendingParse {
                owner_client_id,
                lens_id,
                exit_code,
                dispatched_at: now,
            },
        );
        self.pending_lru.push_back(key);
    }

    fn take_rate_token(&mut self, client_id: u64, now: Instant) -> Result<(), String> {
        let bucket = self
            .rate_limits
            .entry(client_id)
            .or_insert_with(|| TokenBucket::new(now));
        bucket
            .take(now)
            .map_err(|_| "lens update rate limit exceeded".into())
    }

    pub(super) fn define(
        &mut self,
        client_id: u64,
        source: String,
        def: LensDef,
        global_enabled: bool,
        disabled: &[String],
        now: Instant,
    ) -> Result<LensInfo, String> {
        self.take_rate_token(client_id, now)?;
        validate_lens_def(&def)?;
        let key = (client_id, def.id.clone());
        if !self.defs.contains_key(&key) {
            let owned = self
                .defs
                .keys()
                .filter(|(owner, _)| *owner == client_id)
                .count();
            if owned >= LENS_MAX_DEFS_PER_PLUGIN {
                return Err(format!(
                    "plugin already registered the maximum of {LENS_MAX_DEFS_PER_PLUGIN} lenses"
                ));
            }
        }
        let enabled = global_enabled && !disabled.iter().any(|d| d == &def.id);
        let info = LensInfo {
            id: def.id.clone(),
            source: source.clone(),
            title: def.title.clone(),
            icon: def.icon.clone(),
            patterns: def.patterns.clone(),
            builtin: false,
            enabled,
        };
        self.defs.insert(
            key,
            PluginLensRecord {
                owner_client_id: client_id,
                source,
                def,
            },
        );
        Ok(info)
    }

    pub(super) fn undefine(&mut self, client_id: u64, id: &str) -> bool {
        self.pending
            .retain(|_, p| !(p.owner_client_id == client_id && p.lens_id == id));
        self.pending_lru.retain(|k| self.pending.contains_key(k));
        self.defs.remove(&(client_id, id.to_owned())).is_some()
    }

    pub(super) fn client_gone(&mut self, client_id: u64) {
        self.defs.retain(|(owner, _), _| *owner != client_id);
        self.pending.retain(|_, p| p.owner_client_id != client_id);
        self.pending_lru.retain(|k| self.pending.contains_key(k));
        self.rate_limits.remove(&client_id);
    }

    pub(super) fn list(&self, global_enabled: bool, disabled: &[String]) -> Vec<LensInfo> {
        let mut out = Vec::with_capacity(BUILTIN_LENSES.len() + self.defs.len());
        for b in BUILTIN_LENSES {
            let enabled = global_enabled && !disabled.iter().any(|d| d == b.id);
            out.push(LensInfo {
                id: b.id.to_owned(),
                source: "builtin".to_owned(),
                title: b.title.to_owned(),
                icon: None,
                patterns: b.patterns.iter().map(|s| (*s).to_owned()).collect(),
                builtin: true,
                enabled,
            });
        }
        let mut plugin_entries: Vec<&PluginLensRecord> = self.defs.values().collect();
        plugin_entries.sort_by(|a, b| {
            b.def
                .priority
                .cmp(&a.def.priority)
                .then_with(|| a.def.id.cmp(&b.def.id))
                .then_with(|| a.source.cmp(&b.source))
        });
        for rec in plugin_entries {
            let enabled = global_enabled && !disabled.iter().any(|d| d == &rec.def.id);
            out.push(LensInfo {
                id: rec.def.id.clone(),
                source: rec.source.clone(),
                title: rec.def.title.clone(),
                icon: rec.def.icon.clone(),
                patterns: rec.def.patterns.clone(),
                builtin: false,
                enabled,
            });
        }
        out
    }

    /// Finds the highest-priority enabled plugin lens matching `normalized_line`.
    /// Ties break deterministically by `lens_id`, then `source`, then `owner_client_id`.
    pub(super) fn match_plugin(
        &self,
        normalized_line: &str,
        disabled: &[String],
    ) -> Option<MatchedPluginLens> {
        self.defs
            .values()
            .filter(|rec| {
                !disabled.iter().any(|d| d == &rec.def.id)
                    && rec
                        .def
                        .patterns
                        .iter()
                        .any(|pat| thurm_lens::match_glob(pat, normalized_line))
            })
            .min_by(|a, b| {
                b.def
                    .priority
                    .cmp(&a.def.priority)
                    .then_with(|| a.def.id.cmp(&b.def.id))
                    .then_with(|| a.source.cmp(&b.source))
                    .then_with(|| a.owner_client_id.cmp(&b.owner_client_id))
            })
            .map(|rec| MatchedPluginLens {
                owner_client_id: rec.owner_client_id,
                lens_id: rec.def.id.clone(),
            })
    }

    pub(super) fn store_builtin(&mut self, mut view: LensView) -> Result<LensView, String> {
        validate_lens_view(&view)?;
        view.updated_seq = self.next_seq();
        self.touch_pane_lru(view.pane);
        self.panes
            .entry(view.pane)
            .or_default()
            .insert(view.clone());
        Ok(view)
    }

    pub(super) fn render_from_plugin(
        &mut self,
        client_id: u64,
        params: LensRenderParams,
        pane_alive: bool,
        now: Instant,
    ) -> Result<LensView, String> {
        self.take_rate_token(client_id, now)?;
        validate_lens_render_params(&params)?;
        if !pane_alive {
            return Err(format!("pane {} is not active", params.pane));
        }
        let key = (client_id, params.lens_id.clone());
        let def = self
            .defs
            .get(&key)
            .ok_or_else(|| format!("unknown lens {:?} for this caller", params.lens_id))?;
        let pending_key = (params.pane, params.block_id);
        let Some(pending) = self.pending.get(&pending_key) else {
            return Err("no pending lens parse dispatch for this pane and block".into());
        };
        if pending.owner_client_id != client_id || pending.lens_id != params.lens_id {
            return Err("caller is not authorized to render this pane and block".into());
        }
        let exit_code = pending.exit_code;
        let title = params.title.unwrap_or_else(|| def.def.title.clone());
        let view = LensView {
            pane: params.pane,
            block_id: params.block_id,
            lens_id: params.lens_id,
            title,
            exit_code,
            nodes: params.nodes,
            updated_seq: self.next_seq(),
        };
        validate_lens_view(&view)?;
        self.pending.remove(&pending_key);
        self.pending_lru.retain(|&k| k != pending_key);
        self.touch_pane_lru(view.pane);
        self.panes
            .entry(view.pane)
            .or_default()
            .insert(view.clone());
        Ok(view)
    }

    pub(super) fn get(&mut self, pane: PaneId, block_id: Option<u64>) -> Vec<LensView> {
        if !self.panes.contains_key(&pane) {
            return Vec::new();
        }
        self.touch_pane_lru(pane);
        let Some(cache) = self.panes.get_mut(&pane) else {
            return Vec::new();
        };
        match block_id {
            Some(id) => cache.get_one(id).into_iter().collect(),
            None => cache.get_all(),
        }
    }

    pub(super) fn prune_disabled_pending(&mut self, global_enabled: bool, disabled: &[String]) {
        if !global_enabled {
            self.pending.clear();
            self.pending_lru.clear();
            return;
        }
        self.pending
            .retain(|_, p| !disabled.iter().any(|d| d == &p.lens_id));
        self.pending_lru.retain(|k| self.pending.contains_key(k));
    }

    pub(super) fn clear_pane(&mut self, pane: PaneId) -> Option<LensClearedNotice> {
        let had_pending = self.pending.iter().any(|(&(p, _), _)| p == pane);
        self.pending.retain(|&(p, _), _| p != pane);
        self.pending_lru.retain(|&(p, _)| p != pane);
        self.pane_lru.retain(|&p| p != pane);
        let had_views = self.panes.remove(&pane).is_some();
        if !had_views && !had_pending {
            return None;
        }
        Some(LensClearedNotice {
            pane,
            block_id: None,
            seq: self.next_seq(),
        })
    }

    /// Removes cached views and pending dispatches for blocks not in `surviving_ids`, returning
    /// `LENS_CLEARED` notices for each removed view (or a pane-wide clear if none survive).
    pub(super) fn retain_pane(
        &mut self,
        pane: PaneId,
        surviving_ids: &[u64],
    ) -> Vec<LensClearedNotice> {
        if surviving_ids.is_empty() {
            return self.clear_pane(pane).into_iter().collect();
        }
        let keep: std::collections::HashSet<u64> = surviving_ids.iter().copied().collect();
        self.pending
            .retain(|&(p, bid), _| p != pane || keep.contains(&bid));
        self.pending_lru.retain(|k| self.pending.contains_key(k));
        let Some(cache) = self.panes.get_mut(&pane) else {
            return Vec::new();
        };
        let removed: Vec<u64> = cache
            .views
            .keys()
            .copied()
            .filter(|id| !keep.contains(id))
            .collect();
        if removed.is_empty() {
            return Vec::new();
        }
        for id in &removed {
            cache.remove_block(*id);
        }
        let emptied = cache.views.is_empty();
        if emptied {
            self.panes.remove(&pane);
            self.pane_lru.retain(|&p| p != pane);
            return vec![LensClearedNotice {
                pane,
                block_id: None,
                seq: self.next_seq(),
            }];
        }
        removed
            .into_iter()
            .map(|id| LensClearedNotice {
                pane,
                block_id: Some(id),
                seq: self.next_seq(),
            })
            .collect()
    }

    #[allow(dead_code)]
    pub(super) fn clear_block(&mut self, pane: PaneId, block_id: u64) -> Option<LensClearedNotice> {
        self.pending.remove(&(pane, block_id));
        self.pending_lru.retain(|&k| k != (pane, block_id));
        let cache = self.panes.get_mut(&pane)?;
        if !cache.remove_block(block_id) {
            return None;
        }
        if cache.views.is_empty() {
            self.panes.remove(&pane);
            self.pane_lru.retain(|&p| p != pane);
        }
        Some(LensClearedNotice {
            pane,
            block_id: Some(block_id),
            seq: self.next_seq(),
        })
    }
}
