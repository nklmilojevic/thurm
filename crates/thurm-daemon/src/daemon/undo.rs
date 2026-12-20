//! Bounded, caller-scoped TTL quarantine for undoable pane closes.

use std::collections::{HashSet, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use thurm_proto::{PaneId, PaneIdentity};

use super::idempotency::IdempotencyScope;
use super::{Daemon, Pane, pane_title};
use std::sync::atomic::Ordering;

/// Maximum quarantine TTL accepted for undoable closes (10 minutes).
pub(super) const MAX_UNDOABLE_FOR_SECS: u32 = thurm_proto::MAX_UNDOABLE_FOR_SECS;
/// Maximum panes accepted in a single atomic undoable close group.
pub(super) const MAX_UNDO_GROUP_PANES: usize = thurm_proto::MAX_UNDO_GROUP_PANES;
/// Maximum quarantined undo entries retained per verified caller identity scope.
pub(super) const MAX_UNDO_PER_SCOPE: usize = 16;
/// Maximum quarantined undo entries retained globally across all scopes.
pub(super) const MAX_UNDO_GLOBAL: usize = 64;
/// Maximum total quarantined panes retained globally across all entries.
pub(super) const MAX_UNDO_PANES_GLOBAL: usize = 64;

pub(super) struct UndoEntry<P = Arc<Pane>> {
    pub(super) scope: IdempotencyScope,
    pub(super) panes: Vec<P>,
    pub(super) expires_at: Instant,
}

struct QuarantineInner<P> {
    entries: VecDeque<UndoEntry<P>>,
    closed: bool,
}

impl<P> QuarantineInner<P> {
    fn new() -> Self {
        Self {
            entries: VecDeque::new(),
            closed: false,
        }
    }

    fn sweep_expired(&mut self, now: Instant) -> Vec<P> {
        let mut expired = Vec::new();
        let mut i = 0;
        while i < self.entries.len() {
            if self.entries[i].expires_at <= now {
                if let Some(entry) = self.entries.remove(i) {
                    expired.extend(entry.panes);
                }
            } else {
                i += 1;
            }
        }
        expired
    }

    fn scope_count(&self, scope: &IdempotencyScope) -> usize {
        self.entries.iter().filter(|e| &e.scope == scope).count()
    }

    fn total_panes(&self) -> usize {
        self.entries.iter().map(|e| e.panes.len()).sum()
    }

    fn evict_oldest_in_scope(&mut self, scope: &IdempotencyScope) -> Option<UndoEntry<P>> {
        let idx = self.entries.iter().position(|e| &e.scope == scope)?;
        self.entries.remove(idx)
    }
}

pub(super) struct UndoQuarantine<P = Arc<Pane>> {
    inner: Mutex<QuarantineInner<P>>,
    max_per_scope: usize,
    max_global: usize,
    max_panes_global: usize,
}

impl<P> UndoQuarantine<P> {
    pub(super) fn new(max_per_scope: usize, max_global: usize, max_panes_global: usize) -> Self {
        Self {
            inner: Mutex::new(QuarantineInner::new()),
            max_per_scope: max_per_scope.max(1),
            max_global: max_global.max(1),
            max_panes_global: max_panes_global.max(1),
        }
    }

    /// Inserts a quarantined undo entry and returns any expired or capacity-evicted panes so the
    /// caller can finalize them outside the quarantine mutex.
    pub(super) fn push_at(
        &self,
        scope: IdempotencyScope,
        panes: Vec<P>,
        ttl: Duration,
        now: Instant,
    ) -> Vec<P> {
        if panes.is_empty() {
            return Vec::new();
        }
        let Some(expires_at) = now.checked_add(ttl) else {
            let mut evicted = self.sweep_expired_at(now);
            evicted.extend(panes);
            return evicted;
        };
        if panes.len() > self.max_panes_global {
            let mut evicted = self.sweep_expired_at(now);
            evicted.extend(panes);
            return evicted;
        }
        let mut inner = self.inner.lock();
        if inner.closed {
            let mut evicted = inner.sweep_expired(now);
            evicted.extend(panes);
            return evicted;
        }
        let mut evicted = inner.sweep_expired(now);
        while inner.scope_count(&scope) >= self.max_per_scope {
            if let Some(old) = inner.evict_oldest_in_scope(&scope) {
                evicted.extend(old.panes);
            } else {
                break;
            }
        }
        while inner.entries.len() >= self.max_global
            || inner.total_panes().saturating_add(panes.len()) > self.max_panes_global
        {
            if let Some(old) = inner.entries.pop_front() {
                evicted.extend(old.panes);
            } else {
                break;
            }
        }
        inner.entries.push_back(UndoEntry {
            scope,
            panes,
            expires_at,
        });
        evicted
    }

    /// Sweeps expired entries and pops the newest remaining entry for `scope`.
    pub(super) fn pop_latest_for_scope_at(
        &self,
        scope: &IdempotencyScope,
        now: Instant,
    ) -> (Option<UndoEntry<P>>, Vec<P>) {
        let mut inner = self.inner.lock();
        if inner.closed {
            return (None, Vec::new());
        }
        let expired = inner.sweep_expired(now);
        let entry = inner
            .entries
            .iter()
            .rposition(|e| &e.scope == scope)
            .and_then(|idx| inner.entries.remove(idx));
        (entry, expired)
    }

    /// Sweeps all entries whose deadline has elapsed at or before `now`.
    pub(super) fn sweep_expired_at(&self, now: Instant) -> Vec<P> {
        self.inner.lock().sweep_expired(now)
    }

    /// Removes the first pane matching `predicate` and prunes its entry if empty.
    pub(super) fn remove_pane_where(&self, mut predicate: impl FnMut(&P) -> bool) -> Option<P> {
        let mut inner = self.inner.lock();
        for idx in 0..inner.entries.len() {
            if let Some(pos) = inner.entries[idx].panes.iter().position(&mut predicate) {
                let pane = inner.entries[idx].panes.remove(pos);
                if inner.entries[idx].panes.is_empty() {
                    inner.entries.remove(idx);
                }
                return Some(pane);
            }
        }
        None
    }

    /// Evicts and returns all panes scoped to an unauthenticated `Connection(client_id)`.
    pub(super) fn evict_connection(&self, client_id: u64) -> Vec<P> {
        let target = IdempotencyScope::Connection(client_id);
        let mut inner = self.inner.lock();
        let mut evicted = Vec::new();
        let mut i = 0;
        while i < inner.entries.len() {
            if inner.entries[i].scope == target {
                if let Some(entry) = inner.entries.remove(i) {
                    evicted.extend(entry.panes);
                }
            } else {
                i += 1;
            }
        }
        evicted
    }

    /// Drains every quarantined entry and marks the quarantine closed (used on daemon shutdown).
    pub(super) fn drain_all(&self) -> Vec<P> {
        let mut inner = self.inner.lock();
        inner.closed = true;
        inner
            .entries
            .drain(..)
            .flat_map(|e| e.panes.into_iter())
            .collect()
    }

    /// Drains every quarantined entry without permanently closing the quarantine (used before `exec`
    /// in an in-place upgrade so an aborted upgrade leaves the daemon operational).
    pub(super) fn drain_for_upgrade(&self) -> Vec<P> {
        let mut inner = self.inner.lock();
        inner
            .entries
            .drain(..)
            .flat_map(|e| e.panes.into_iter())
            .collect()
    }

    pub(super) fn is_empty(&self) -> bool {
        self.inner.lock().entries.is_empty()
    }

    #[cfg(test)]
    pub(super) fn stats_at(&self, now: Instant) -> (usize, usize) {
        let mut inner = self.inner.lock();
        let _ = inner.sweep_expired(now);
        (inner.entries.len(), inner.total_panes())
    }
}

impl UndoQuarantine<Arc<Pane>> {
    /// Removes a single pane (e.g. whose process exited while in quarantine) and prunes its entry
    /// if no panes remain in it.
    pub(super) fn remove_pane(&self, pane_id: PaneId) -> Option<Arc<Pane>> {
        self.remove_pane_where(|p| p.id == pane_id)
    }

    pub(super) fn contains_pane(&self, pane_id: PaneId) -> bool {
        self.inner
            .lock()
            .entries
            .iter()
            .any(|e| e.panes.iter().any(|p| p.id == pane_id))
    }

    pub(super) fn quarantined_pane_ids(&self) -> HashSet<PaneId> {
        self.inner
            .lock()
            .entries
            .iter()
            .flat_map(|e| e.panes.iter().map(|p| p.id))
            .collect()
    }
}

pub(super) fn validate_undo_secs(secs: u32) -> Result<u32, String> {
    if secs > MAX_UNDOABLE_FOR_SECS {
        return Err(format!(
            "undoable_for_secs ({secs}) exceeds maximum ({MAX_UNDOABLE_FOR_SECS})"
        ));
    }
    Ok(secs)
}

pub(super) fn validate_undo_panes(panes: &[PaneId]) -> Result<(), String> {
    if panes.is_empty() {
        return Err("panes must not be empty".into());
    }
    if panes.len() > MAX_UNDO_GROUP_PANES {
        return Err(format!(
            "too many panes ({} > {MAX_UNDO_GROUP_PANES})",
            panes.len()
        ));
    }
    let mut seen = HashSet::with_capacity(panes.len());
    for &id in panes {
        if !seen.insert(id) {
            return Err(format!("duplicate pane id: {id}"));
        }
    }
    Ok(())
}

impl Daemon {
    /// Atomically removes all `ids` from `self.panes` if every one of them is currently present;
    /// otherwise leaves `self.panes` untouched and returns an error naming the first missing pane.
    fn take_panes_atomic(&self, ids: &[PaneId]) -> Result<Vec<Arc<Pane>>, String> {
        let mut panes = self.panes.lock();
        for &id in ids {
            if !panes.contains_key(&id) {
                return Err(format!("no such pane: {id}"));
            }
        }
        Ok(ids.iter().filter_map(|id| panes.remove(id)).collect())
    }

    /// Finalizes a pane removed from `self.panes` with immediate hangup and client notification.
    pub(super) fn finish_immediate_close(&self, pane: Arc<Pane>) {
        let id = pane.id;
        self.idempotency.invalidate_pane(id);
        self.just_exited.lock().retain(|(p, _)| p.id != id);
        self.resume_tickets.lock().retain(|t| t.pane != id);
        self.session_dirty.store(true, Ordering::Relaxed);
        // Under the pane's lock, as `pane_exited` broadcasts: its exit's PaneInfo comes before
        // PaneClosed or not at all.
        let mut st = pane.state.lock();
        let stale_seal = st.take_suspended_file();
        let stale_persist = st.take_persisted_scrollback();
        st.closed = true;
        st.quarantined = false;
        st.restoring = false;
        st.nvim_owner = None;
        st.agent_subscribers.clear();
        pane.lens_closed.store(true, Ordering::Release);
        pane.lens_quarantined.store(false, Ordering::Release);
        pane.lens_epoch.fetch_add(1, Ordering::Release);
        self.pty_wake_scheduler.cancel(id);
        let unwatch_token = pane.watch_lifecycle.retire();
        st.pty.hangup();
        drop(st);
        self.acp.close_pane_and_notify(self, id);
        self.transcript_watcher.unwatch(id, &unwatch_token);
        self.remove_sealed_file(stale_seal);
        self.remove_persistent_sealed_file(stale_persist);
        let _ = pane.take_pending_meta();
        pane.clip_spool.lock().clear();
        self.clear_pane_lenses(id);
        self.broadcast(thurm_proto::Event::PaneClosed { pane: id }, false);
        if !self.shutting_down.load(Ordering::Acquire) && !self.stopping.load(Ordering::Relaxed) {
            self.remove_pane_todo(id);
        }
        self.state_notify.notify();
        // Spec SHOULD: discard a record when the user closes the terminal on purpose. One save
        // on the monitor's next tick covers every pane of a closed tab.
        self.resume_save_due.store(true, Ordering::Relaxed);
    }

    fn close_panes_immediate(&self, ids: &[PaneId]) -> Result<(), String> {
        let removed = self.take_panes_atomic(ids)?;
        for pane in removed {
            self.finish_immediate_close(pane);
        }
        Ok(())
    }

    /// Finalizes a pane that was already detached/announced as `PaneClosed` when it entered
    /// quarantine, once its TTL expires or it is evicted/drained.
    pub(super) fn finalize_quarantined_pane(&self, pane: Arc<Pane>) {
        let id = pane.id;
        self.resume_tickets.lock().retain(|t| t.pane != id);
        let (stale_seal, stale_persist, unwatch_token) = {
            let mut st = pane.state.lock();
            let stale = st.take_suspended_file();
            let stale_persist = st.take_persisted_scrollback();
            st.closed = true;
            st.quarantined = false;
            st.restoring = false;
            st.nvim_owner = None;
            st.agent_subscribers.clear();
            pane.lens_closed.store(true, Ordering::Release);
            pane.lens_quarantined.store(false, Ordering::Release);
            pane.lens_epoch.fetch_add(1, Ordering::Release);
            self.pty_wake_scheduler.cancel(id);
            let token = pane.watch_lifecycle.retire();
            st.pty.hangup();
            (stale, stale_persist, token)
        };
        self.acp.close_pane_and_notify(self, id);
        self.transcript_watcher.unwatch(id, &unwatch_token);
        self.remove_sealed_file(stale_seal);
        self.remove_persistent_sealed_file(stale_persist);
        let _ = pane.take_pending_meta();
        pane.clip_spool.lock().clear();
        if !self.shutting_down.load(Ordering::Acquire) && !self.stopping.load(Ordering::Relaxed) {
            self.remove_pane_todo(id);
            self.clear_pane_lenses(id);
        }
        self.resume_save_due.store(true, Ordering::Relaxed);
    }

    pub(super) fn finalize_quarantined_panes(&self, panes: Vec<Arc<Pane>>) {
        for pane in panes {
            self.finalize_quarantined_pane(pane);
        }
    }

    pub(super) fn quarantine_panes(
        &self,
        client: &super::Client,
        ids: Vec<PaneId>,
        undoable_for_secs: u32,
    ) -> Result<(), String> {
        self.quarantine_panes_at(client, ids, undoable_for_secs, Instant::now())
    }

    pub(super) fn quarantine_panes_at(
        &self,
        client: &super::Client,
        ids: Vec<PaneId>,
        undoable_for_secs: u32,
        now: Instant,
    ) -> Result<(), String> {
        let secs = validate_undo_secs(undoable_for_secs)?;
        validate_undo_panes(&ids)?;
        if secs == 0
            || self.shutting_down.load(Ordering::Acquire)
            || self.stopping.load(Ordering::Relaxed)
            || self.handing_over.load(Ordering::Acquire)
        {
            return self.close_panes_immediate(&ids);
        }
        let removed = self.take_panes_atomic(&ids)?;
        let mut quarantined = Vec::with_capacity(removed.len());
        for pane in removed {
            let id = pane.id;
            let keep_token = {
                let mut st = pane.state.lock();
                if st.closed || (!st.info.alive && !st.hold) {
                    None
                } else {
                    st.quarantined = true;
                    st.restoring = false;
                    st.quarantine_gen = st.quarantine_gen.wrapping_add(1);
                    pane.lens_quarantined.store(true, Ordering::Release);
                    pane.lens_epoch.fetch_add(1, Ordering::Release);
                    st.note_activity();
                    st.cancel_suspending();
                    st.last_broadcast_shell_title = None;
                    st.subscribers.clear();
                    st.agent_subscribers.clear();
                    self.pty_wake_scheduler.cancel(id);
                    st.terminal_attachment = None;
                    st.attachment_owner_atomic.store(0, Ordering::Release);
                    st.wanted.clear();
                    st.size_owner = None;
                    st.size_owner_atomic.store(0, Ordering::Release);
                    st.size_held_by = None;
                    st.size_claimed_by = None;
                    st.size_requested_by.clear();
                    st.pending_osc52_read = None;
                    st.term.clear_clipboard_load();
                    Some(pane.watch_lifecycle.deactivate())
                }
            };
            let Some(unwatch_token) = keep_token else {
                self.finish_immediate_close(pane);
                continue;
            };
            self.transcript_watcher.unwatch(id, &unwatch_token);
            let _ = pane.take_pending_meta();
            pane.clip_spool.lock().clear();
            self.idempotency.invalidate_pane(id);
            self.just_exited.lock().retain(|(p, _)| p.id != id);
            self.resume_tickets.lock().retain(|t| t.pane != id);
            self.session_dirty.store(true, Ordering::Relaxed);
            self.broadcast(thurm_proto::Event::PaneClosed { pane: id }, false);
            self.state_notify.notify();
            quarantined.push(pane);
        }
        if !quarantined.is_empty() {
            let scope = IdempotencyScope::from_client(client);
            let post_check: Vec<Arc<Pane>> = quarantined.iter().map(Arc::clone).collect();
            let evicted = self.undo_quarantine.push_at(
                scope.clone(),
                quarantined,
                Duration::from_secs(u64::from(secs)),
                now,
            );
            self.finalize_quarantined_panes(evicted);
            if matches!(scope, IdempotencyScope::Connection(_))
                && client.gone.load(Ordering::SeqCst)
            {
                self.evict_undo_for_connection(client.id);
            }
            for pane in post_check {
                let dead_non_held = {
                    let st = pane.state.lock();
                    st.closed || (!st.info.alive && !st.hold)
                };
                if dead_non_held && let Some(p) = self.undo_quarantine.remove_pane(pane.id) {
                    self.finalize_quarantined_pane(p);
                }
            }
        } else {
            self.sweep_expired_undo_quarantine_at(now);
        }
        Ok(())
    }

    pub(super) fn undo_close(&self, client: &super::Client) -> Result<Vec<PaneIdentity>, String> {
        self.undo_close_at(client, Instant::now())
    }

    pub(super) fn undo_close_at(
        &self,
        client: &super::Client,
        now: Instant,
    ) -> Result<Vec<PaneIdentity>, String> {
        if self.shutting_down.load(Ordering::Acquire) || self.stopping.load(Ordering::Relaxed) {
            return Err("daemon is shutting down".into());
        }
        let scope = IdempotencyScope::from_client(client);
        loop {
            let (entry, expired) = self.undo_quarantine.pop_latest_for_scope_at(&scope, now);
            self.finalize_quarantined_panes(expired);
            let Some(entry) = entry else {
                return Err("nothing to undo close".into());
            };
            let engine = self.engine.read().clone();
            let session_titles = self.config.read().agents.session_titles;

            // Step 1: Prepare candidates before inserting into `self.panes`: skip/finalize dead
            // non-held panes, apply config, reset git probes, snapshot `quarantine_gen`, and
            // switch `quarantined = false; restoring = true`.
            let mut prepared: Vec<(Arc<Pane>, u64)> = Vec::with_capacity(entry.panes.len());
            let mut dead = Vec::new();
            for pane in entry.panes {
                let mut st = pane.state.lock();
                if st.closed || (!st.info.alive && !st.hold) {
                    drop(st);
                    dead.push(pane);
                    continue;
                }
                st.term.set_config(engine.clone());
                st.agent.titles = session_titles;
                st.info.idle_ms = st
                    .term
                    .last_output
                    .elapsed()
                    .as_millis()
                    .min(u64::MAX as u128) as u64;
                st.info.title = pane_title(&st, st.info.foreground.as_ref());
                st.git_pending = false;
                st.git_probe = None;
                st.note_activity();
                let expected_gen = st.quarantine_gen;
                st.quarantined = false;
                st.restoring = true;
                drop(st);
                prepared.push((pane, expected_gen));
            }
            self.finalize_quarantined_panes(dead);
            if prepared.is_empty() {
                continue;
            }

            // Step 2: Check shutdown, cancel any queued stale `PaneClosed` while all panes are
            // still absent from `self.panes` (so a post-restore close/exit can never be
            // cancelled), insert into `self.panes`, then re-check shutdown so a concurrent shutdown
            // cannot leave restored panes un-drained.
            if self.shutting_down.load(Ordering::Acquire) || self.stopping.load(Ordering::Relaxed) {
                for (pane, _) in prepared {
                    self.finalize_quarantined_pane(pane);
                }
                return Err("daemon is shutting down".into());
            }
            let prepared_ids: HashSet<PaneId> = prepared.iter().map(|(pane, _)| pane.id).collect();
            {
                let clients = self.clients.lock();
                for c in clients.values() {
                    c.cancel_queued_pane_closed(&prepared_ids);
                }
            }
            {
                let mut panes = self.panes.lock();
                for (pane, _) in &prepared {
                    panes.insert(pane.id, Arc::clone(pane));
                }
            }
            if self.shutting_down.load(Ordering::Acquire) || self.stopping.load(Ordering::Relaxed) {
                {
                    let mut panes = self.panes.lock();
                    for (pane, _) in &prepared {
                        panes.remove(&pane.id);
                    }
                }
                for (pane, _) in prepared {
                    self.finalize_quarantined_pane(pane);
                }
                return Err("daemon is shutting down".into());
            }

            // Step 3: Clear `restoring`, guard against concurrent close/re-quarantine/exit, and
            // broadcast `PaneInfo`.
            let mut restored_infos = Vec::with_capacity(prepared.len());
            for (pane, expected_gen) in prepared {
                let mut st = pane.state.lock();
                if st.closed || st.quarantined || st.quarantine_gen != expected_gen {
                    continue;
                }
                if !st.info.alive && !st.hold {
                    st.restoring = false;
                    drop(st);
                    let removed = { self.panes.lock().remove(&pane.id) };
                    if let Some(p) = removed {
                        self.finish_immediate_close(p);
                    }
                    continue;
                }
                st.restoring = false;
                pane.lens_quarantined.store(false, Ordering::Release);
                st.info.idle_ms = st
                    .term
                    .last_output
                    .elapsed()
                    .as_millis()
                    .min(u64::MAX as u128) as u64;
                st.info.title = pane_title(&st, st.info.foreground.as_ref());
                let identity = PaneIdentity::from_info(
                    st.info.clone(),
                    st.shell_title.clone(),
                    st.uid.clone().unwrap_or_default(),
                );
                self.broadcast_pane_info(&mut st, false);
                drop(st);
                restored_infos.push(identity);
            }

            if restored_infos.is_empty() {
                continue;
            }
            for restored in &restored_infos {
                let key = thurm_proto::TodoListKey::Pane(restored.info.id);
                let list = self.todos.lock().get(&key);
                if let Some(list) = list {
                    self.broadcast_todo_changed(key, Some(list));
                }
            }
            self.session_dirty.store(true, Ordering::Relaxed);
            self.ports.poke();
            self.state_notify.notify();
            return Ok(restored_infos);
        }
    }

    pub(super) fn sweep_expired_undo_quarantine_at(&self, now: Instant) {
        let expired = self.undo_quarantine.sweep_expired_at(now);
        self.finalize_quarantined_panes(expired);
    }

    pub(super) fn evict_undo_for_connection(&self, client_id: u64) {
        let evicted = self.undo_quarantine.evict_connection(client_id);
        self.finalize_quarantined_panes(evicted);
    }

    pub(super) fn drain_undo_quarantine(&self) {
        let drained = self.undo_quarantine.drain_all();
        self.finalize_quarantined_panes(drained);
    }

    /// Drains and synchronously terminates + reaps all quarantined PTYs prior to in-place `exec`
    /// so no orphaned child processes or zombies cross the upgrade boundary.
    pub(crate) fn drain_and_reap_undo_quarantine_for_upgrade(&self) {
        let drained = self.undo_quarantine.drain_for_upgrade();
        let mut handles = Vec::with_capacity(drained.len());
        let mut stale_seals = Vec::with_capacity(drained.len());
        let mut stale_persists = Vec::with_capacity(drained.len());
        for pane in drained {
            let id = pane.id;
            self.resume_tickets.lock().retain(|t| t.pane != id);
            {
                let mut st = pane.state.lock();
                st.closed = true;
                st.quarantined = false;
                st.restoring = false;
                st.nvim_owner = None;
                pane.lens_closed.store(true, Ordering::Release);
                pane.lens_quarantined.store(false, Ordering::Release);
                pane.lens_epoch.fetch_add(1, Ordering::Release);
                if let Some(seal) = st.take_suspended_file() {
                    stale_seals.push(seal);
                }
                if let Some(persist) = st.take_persisted_scrollback() {
                    stale_persists.push(persist);
                }
                if let Some(handle) = st.pty.begin_terminate_sync() {
                    handles.push(handle);
                }
            }
            let _ = pane.take_pending_meta();
            pane.clip_spool.lock().clear();
            self.remove_pane_todo(id);
            self.clear_pane_lenses(id);
            self.resume_save_due.store(true, Ordering::Relaxed);
        }
        for seal in stale_seals {
            self.remove_sealed_file(Some(seal));
        }
        for persist in stale_persists {
            self.remove_persistent_sealed_file(Some(persist));
        }
        crate::pty::Pty::reap_handles_sync(
            handles,
            Duration::from_millis(200),
            Duration::from_secs(1),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validation_enforces_bounds_and_uniqueness() {
        assert_eq!(validate_undo_secs(0).unwrap(), 0);
        assert_eq!(validate_undo_secs(MAX_UNDOABLE_FOR_SECS).unwrap(), 600);
        assert!(validate_undo_secs(MAX_UNDOABLE_FOR_SECS + 1).is_err());

        assert!(validate_undo_panes(&[]).is_err());
        let max_panes: Vec<PaneId> = (1..=MAX_UNDO_GROUP_PANES as u64).collect();
        assert!(validate_undo_panes(&max_panes).is_ok());
        let over_panes: Vec<PaneId> = (1..=(MAX_UNDO_GROUP_PANES as u64 + 1)).collect();
        assert!(validate_undo_panes(&over_panes).is_err());
        assert!(validate_undo_panes(&[1, 2, 1]).is_err());
    }

    #[test]
    fn per_scope_global_and_pane_caps_evict_oldest_cleanly() {
        let base = Instant::now();
        let q: UndoQuarantine<u64> = UndoQuarantine::new(2, 4, 5);
        let a = IdempotencyScope::LocalUid(501);
        let b = IdempotencyScope::LocalUid(502);

        // Scope A pushes 3 entries -> oldest in scope A (pane 1) evicted while scope B stays.
        assert!(
            q.push_at(b.clone(), vec![100], Duration::from_secs(60), base)
                .is_empty()
        );
        assert!(
            q.push_at(a.clone(), vec![1], Duration::from_secs(60), base)
                .is_empty()
        );
        assert!(
            q.push_at(a.clone(), vec![2], Duration::from_secs(60), base)
                .is_empty()
        );
        let evicted = q.push_at(a.clone(), vec![3], Duration::from_secs(60), base);
        assert_eq!(evicted, vec![1]);

        // Global pane cap (5): currently [100], [2], [3] (3 panes). Pushing 4-pane group evicts
        // globally oldest ([100], then [2]) so total panes = 5 <= 5.
        let evicted = q.push_at(
            b.clone(),
            vec![201, 202, 203, 204],
            Duration::from_secs(60),
            base,
        );
        assert_eq!(evicted, vec![100, 2]);
        assert_eq!(q.stats_at(base), (2, 5));

        // LIFO pop per scope.
        let (entry_a, expired) = q.pop_latest_for_scope_at(&a, base);
        assert!(expired.is_empty());
        assert_eq!(entry_a.unwrap().panes, vec![3]);
        let (entry_b, _) = q.pop_latest_for_scope_at(&b, base);
        assert_eq!(entry_b.unwrap().panes, vec![201, 202, 203, 204]);
        assert!(q.is_empty());
    }

    #[test]
    fn ttl_expiry_and_checked_add_overflow_safety() {
        let base = Instant::now();
        let q: UndoQuarantine<u64> = UndoQuarantine::new(16, 64, 64);
        let scope = IdempotencyScope::Connection(7);

        assert!(
            q.push_at(scope.clone(), vec![10, 11], Duration::from_secs(30), base)
                .is_empty()
        );
        assert!(
            q.sweep_expired_at(base + Duration::from_secs(29))
                .is_empty()
        );
        assert_eq!(q.stats_at(base + Duration::from_secs(29)), (1, 2));

        let (popped, expired) = q.pop_latest_for_scope_at(&scope, base + Duration::from_secs(30));
        assert!(popped.is_none());
        assert_eq!(expired, vec![10, 11]);
        assert!(q.is_empty());

        // Duration overflow via checked_add never panics and never stores an immortal entry.
        let overflowed = q.push_at(scope.clone(), vec![99], Duration::MAX, base);
        assert_eq!(overflowed, vec![99]);
        assert!(q.is_empty());

        // After drain_all(), quarantine is marked closed and refuses late pushes.
        assert!(
            q.push_at(scope.clone(), vec![55], Duration::from_secs(60), base)
                .is_empty()
        );
        assert_eq!(q.drain_all(), vec![55]);
        assert_eq!(
            q.push_at(scope.clone(), vec![56], Duration::from_secs(60), base),
            vec![56]
        );
        assert!(q.pop_latest_for_scope_at(&scope, base).0.is_none());
    }

    #[test]
    fn quarantine_expiry_and_shutdown_close_acp_sessions() {
        use std::sync::atomic::AtomicBool;
        use thurm_config::Config;
        use thurm_proto::ext::AcpStartRequest;
        use thurm_proto::{CreatePane, Principal, PrincipalKind};

        let base_dir = std::env::temp_dir().join(format!(
            "thurm-undo-acp-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base_dir);
        std::fs::create_dir_all(&base_dir).unwrap();
        let daemon = Daemon::new(
            Config::default(),
            base_dir.join("daemon.sock"),
            base_dir.join("state"),
            Arc::new(AtomicBool::new(false)),
        );
        let (client, _rx) = daemon.add_client();
        *client.principal.lock() = Some(Principal {
            kind: PrincipalKind::Peer,
            uid: Some(unsafe { libc::getuid() }),
            ..Default::default()
        });

        let start_mock_acp = || {
            let pane_id = daemon
                .create_pane(
                    CreatePane {
                        cwd: Some(base_dir.to_string_lossy().into_owned()),
                        command: Some(vec!["/bin/sh".into(), "-c".into(), "exec sleep 30".into()]),
                        ..CreatePane::default()
                    },
                    None,
                )
                .unwrap();
            let exe = std::env::current_exe().unwrap();
            let mut cmd = std::process::Command::new(exe);
            cmd.args([
                "--exact",
                "acp::tests::daemon_acp_manager_round_trip_permissions_fork_queue_cap_and_eof_cleanup",
                "--nocapture",
            ]);
            cmd.env(crate::acp::tests::DAEMON_MOCK_ENV, "1");
            let agent = thurm_acp::AgentInfo {
                id: "mock".into(),
                name: "Mock ACP".into(),
                cli: None,
                cli_path: None,
                launch: thurm_acp::Launch::Command {
                    program: "/bin/true".into(),
                    args: vec![],
                    env: vec![],
                },
                source: thurm_acp::Source::Custom,
                available: true,
                supports_message_cut: false,
            };
            let req = AcpStartRequest {
                agent: "mock".into(),
                cwd: Some(base_dir.to_string_lossy().into_owned()),
                pane: Some(pane_id),
                ..Default::default()
            };
            daemon
                .acp
                .start_with_command(&daemon, req, agent, base_dir.clone(), cmd)
                .unwrap();
            pane_id
        };

        let now = Instant::now();
        let p_exp = start_mock_acp();
        let p_drain = start_mock_acp();
        let p_live = start_mock_acp();

        // Quarantined ACP session remains alive until TTL expires.
        daemon
            .quarantine_panes_at(&client, vec![p_exp], 30, now)
            .unwrap();
        daemon.sweep_expired_undo_quarantine_at(now + Duration::from_secs(29));
        assert!(daemon.acp.notice_for_pane(p_exp).is_some());

        // TTL expiry finalizes the quarantined pane and closes its ACP session.
        daemon.sweep_expired_undo_quarantine_at(now + Duration::from_secs(30));
        assert!(daemon.acp.notice_for_pane(p_exp).is_none());

        // Shutdown drains quarantined panes and closes remaining live ACP sessions.
        daemon
            .quarantine_panes_at(&client, vec![p_drain], 30, now)
            .unwrap();
        assert!(daemon.acp.notice_for_pane(p_drain).is_some());
        assert!(daemon.acp.notice_for_pane(p_live).is_some());

        daemon.notify_shutdown();
        assert!(daemon.acp.notice_for_pane(p_drain).is_none());
        assert!(daemon.acp.notice_for_pane(p_live).is_none());

        let _ = std::fs::remove_dir_all(&base_dir);
    }
}
