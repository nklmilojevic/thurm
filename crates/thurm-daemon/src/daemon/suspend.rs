//! Idle terminal parking and transparent wake for detached panes.
//!
//! Lock ordering: `pane.wake_lock` is strictly ordered BEFORE `pane.state`, and neither lock is
//! ever held across compression, AES-256-GCM encryption/decryption, or disk I/O.

use super::*;

/// Minimum primary scrollback lines required before parking an idle pane's scrollback to disk.
pub(super) const MIN_SUSPEND_SCROLLBACK_ROWS: usize = 16;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SuspendedScrollback {
    pub(crate) file_name: String,
    pub(crate) sealed_bytes: u64,
}

#[derive(Debug, Default)]
pub(crate) enum SuspendState {
    #[default]
    Active,
    /// Snapshot captured under `pane.state`; compressing/encrypting off-lock.
    Suspending,
    /// In-memory scrollback freed; encrypted scrollback lives in `SealStore`.
    Suspended(SuspendedScrollback),
}

pub(super) struct SuspendJob {
    pane: Arc<Pane>,
    epoch: u64,
    snap: thurm_term::ScrollbackSnapshot,
}

impl PaneState {
    pub(super) fn note_activity(&mut self) {
        self.last_activity = Instant::now();
        self.suspend_epoch = self.suspend_epoch.wrapping_add(1);
    }

    pub(super) fn take_suspended_file(&mut self) -> Option<String> {
        match std::mem::replace(&mut self.suspend, SuspendState::Active) {
            SuspendState::Suspended(s) => Some(s.file_name),
            SuspendState::Suspending | SuspendState::Active => None,
        }
    }
}

impl Daemon {
    pub(super) fn remove_sealed_file(&self, file_name: Option<String>) {
        if let (Some(name), Some(store)) = (file_name, &self.seal_store) {
            store.remove(&name);
        }
    }

    pub(super) fn prepare_idle_suspend_job(
        &self,
        pane: &Arc<Pane>,
        idle_suspend_secs: u64,
        min_rows: usize,
    ) -> Option<SuspendJob> {
        if idle_suspend_secs == 0 || self.seal_store.is_none() {
            return None;
        }
        if self.shutting_down.load(Ordering::Acquire)
            || self.stopping.load(Ordering::Relaxed)
            || self.handing_over.load(Ordering::Acquire)
        {
            return None;
        }
        let mut st = pane.state.lock();
        if st.is_hidden()
            || !st.info.alive
            || !st.subscribers.is_empty()
            || st.terminal_attachment.is_some()
            || !matches!(st.suspend, SuspendState::Active)
            || st.last_activity.elapsed() < Duration::from_secs(idle_suspend_secs)
        {
            return None;
        }
        let snap = st.term.capture_scrollback_snapshot(min_rows)?;
        let epoch = st.suspend_epoch;
        st.suspend = SuspendState::Suspending;
        Some(SuspendJob {
            pane: Arc::clone(pane),
            epoch,
            snap,
        })
    }

    pub(super) fn run_idle_suspend_job(&self, job: SuspendJob) {
        let Some(store) = &self.seal_store else {
            self.abort_suspending(&job.pane);
            return;
        };
        let plaintext = job.snap.serialize();
        let sealed = store.seal(job.pane.id, &plaintext);
        drop(plaintext);

        let (file_name, sealed_bytes) = match sealed {
            Ok(res) => res,
            Err(e) => {
                log::warn!("pane {}: failed to seal idle scrollback: {e}", job.pane.id);
                self.abort_suspending(&job.pane);
                return;
            }
        };

        let discard_stale = {
            let mut st = job.pane.state.lock();
            let still_eligible = !self.shutting_down.load(Ordering::Acquire)
                && !self.stopping.load(Ordering::Relaxed)
                && !self.handing_over.load(Ordering::Acquire)
                && !st.is_hidden()
                && st.info.alive
                && st.subscribers.is_empty()
                && st.terminal_attachment.is_none()
                && matches!(st.suspend, SuspendState::Suspending)
                && st.suspend_epoch == job.epoch;
            if still_eligible {
                st.term.discard_scrollback();
                st.suspend = SuspendState::Suspended(SuspendedScrollback {
                    file_name: file_name.clone(),
                    sealed_bytes,
                });
                st.compress_done = true;
                false
            } else {
                if matches!(st.suspend, SuspendState::Suspending) {
                    st.suspend = SuspendState::Active;
                }
                true
            }
        };
        if discard_stale {
            store.remove(&file_name);
        }
    }

    fn abort_suspending(&self, pane: &Arc<Pane>) {
        let mut st = pane.state.lock();
        if matches!(st.suspend, SuspendState::Suspending) {
            st.suspend = SuspendState::Active;
        }
    }

    /// Checks whether `pane` is eligible for idle parking and schedules off-lock compression +
    /// encryption onto `suspend_pool`.
    pub(super) fn try_queue_idle_suspend(
        self: &Arc<Self>,
        pane: &Arc<Pane>,
        idle_suspend_secs: u64,
    ) {
        let Some(job) =
            self.prepare_idle_suspend_job(pane, idle_suspend_secs, MIN_SUSPEND_SCROLLBACK_ROWS)
        else {
            return;
        };
        let daemon = Arc::clone(self);
        let pane_for_err = Arc::clone(&job.pane);
        if let Err(e) = self.suspend_pool.try_submit(move || {
            daemon.run_idle_suspend_job(job);
        }) {
            log::debug!("pane {}: idle suspend skipped ({e})", pane_for_err.id);
            self.abort_suspending(&pane_for_err);
        }
    }

    /// Transparently wakes `pane` if its scrollback is currently suspended, holding `pane.wake_lock`
    /// for single-flight deduplication and performing all disk/crypto work outside `pane.state`.
    pub(super) fn wake_pane(&self, pane: &Arc<Pane>) {
        let _wake_guard = pane.wake_lock.lock();
        let file_name = {
            let mut st = pane.state.lock();
            match &st.suspend {
                SuspendState::Active => return,
                SuspendState::Suspending => {
                    st.note_activity();
                    st.suspend = SuspendState::Active;
                    return;
                }
                SuspendState::Suspended(s) => s.file_name.clone(),
            }
        };
        let unsealed = self.seal_store.as_ref().map(|store| store.unseal(&file_name));
        let mut remove_file = false;
        {
            let mut st = pane.state.lock();
            if matches!(&st.suspend, SuspendState::Suspended(s) if s.file_name == file_name) {
                remove_file = true;
                if !st.closed {
                    match unsealed {
                        Some(Ok(plaintext)) => {
                            if let Err(err) = st.term.restore_scrollback(&plaintext) {
                                log::warn!(
                                    "pane {}: corrupt suspended scrollback ({file_name}): {err}; continuing with live screen",
                                    pane.id
                                );
                            } else {
                                st.invalidate_ring();
                            }
                        }
                        Some(Err(err)) => {
                            log::warn!(
                                "pane {}: failed to unseal suspended scrollback ({file_name}): {err}; continuing with live screen",
                                pane.id
                            );
                        }
                        None => {
                            log::warn!(
                                "pane {}: seal store unavailable while waking {file_name}; continuing with live screen",
                                pane.id
                            );
                        }
                    }
                }
                st.suspend = SuspendState::Active;
                st.note_activity();
            }
        }
        if remove_file && let Some(store) = &self.seal_store {
            store.remove(&file_name);
        }
    }

    /// Wakes every currently parked pane (used before in-place upgrade `handoff`).
    pub(crate) fn wake_all_suspended_panes(&self) {
        for pane in self.all_panes() {
            let needs_wake = {
                let mut st = pane.state.lock();
                match &st.suspend {
                    SuspendState::Active => false,
                    SuspendState::Suspending => {
                        st.note_activity();
                        st.suspend = SuspendState::Active;
                        false
                    }
                    SuspendState::Suspended(_) => true,
                }
            };
            if needs_wake {
                self.wake_pane(&pane);
            }
        }
    }

    /// Runs `f` on `pane` after ensuring its scrollback is awake and cancelling any in-flight
    /// suspend; bumps `last_activity` and `suspend_epoch`.
    pub(super) fn with_awake_pane<T>(
        &self,
        id: PaneId,
        f: impl FnOnce(&Arc<Pane>, &mut PaneState) -> T,
    ) -> Result<T, String> {
        let mut f = Some(f);
        loop {
            let pane = self.pane(id).ok_or_else(|| format!("no such pane: {id}"))?;
            {
                let mut st = pane.state.lock();
                if st.is_hidden() {
                    return Err(format!("no such pane: {id}"));
                }
                match &st.suspend {
                    SuspendState::Active => {
                        st.note_activity();
                        return Ok((f.take().expect("called once"))(&pane, &mut st));
                    }
                    SuspendState::Suspending => {
                        st.note_activity();
                        st.suspend = SuspendState::Active;
                        return Ok((f.take().expect("called once"))(&pane, &mut st));
                    }
                    SuspendState::Suspended(_) => {}
                }
            }
            self.wake_pane(&pane);
        }
    }

    /// Captures screen or scrollback text, waking a parked pane only when scrollback is requested.
    pub(super) fn capture_pane(
        &self,
        id: PaneId,
        opts: &thurm_proto::CaptureOpts,
    ) -> Result<String, String> {
        loop {
            let pane = self.pane(id).ok_or_else(|| format!("no such pane: {id}"))?;
            {
                let mut st = pane.state.lock();
                if st.is_hidden() {
                    return Err(format!("no such pane: {id}"));
                }
                let screen_rows = st.term.size().rows as usize;
                let needs_scrollback =
                    opts.scrollback || opts.lines.is_some_and(|n| n as usize > screen_rows);
                if !needs_scrollback {
                    return Ok(st.term.capture(opts));
                }
                match &st.suspend {
                    SuspendState::Active => {
                        st.note_activity();
                        return Ok(st.term.capture(opts));
                    }
                    SuspendState::Suspending => {
                        st.note_activity();
                        st.suspend = SuspendState::Active;
                        return Ok(st.term.capture(opts));
                    }
                    SuspendState::Suspended(_) => {}
                }
            }
            self.wake_pane(&pane);
        }
    }

    /// Test helper: synchronously parks all currently eligible idle panes using configured
    /// `idle_suspend_secs` without waiting for the 500ms monitor loop.
    #[cfg(test)]
    pub(super) fn park_idle_panes_now(&self) {
        let idle_suspend_secs = self.config.read().session.idle_suspend_secs;
        for pane in self.all_panes() {
            if let Some(job) =
                self.prepare_idle_suspend_job(&pane, idle_suspend_secs, MIN_SUSPEND_SCROLLBACK_ROWS)
            {
                self.run_idle_suspend_job(job);
            }
        }
    }

    #[cfg(test)]
    pub(super) fn backdate_pane_activity(&self, pane: PaneId, ago: Duration) {
        if let Some(p) = self.pane(pane) {
            let mut st = p.state.lock();
            st.last_activity = Instant::now() - ago;
        }
    }

    #[cfg(test)]
    pub(super) fn suspended_file_of(&self, pane: PaneId) -> Option<PathBuf> {
        let store = self.seal_store.as_ref()?;
        let p = self.pane(pane)?;
        let st = p.state.lock();
        match &st.suspend {
            SuspendState::Suspended(s) => Some(store.dir().join(&s.file_name)),
            _ => None,
        }
    }
}
