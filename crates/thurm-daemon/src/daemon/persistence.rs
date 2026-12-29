//! Session snapshots, in-place upgrade handoff/adoption, restore, user command execution, and temp files.

use super::*;

/// Generates a monotonic non-zero epoch-based layout revision on restore or handoff adoption so
/// a restarted/upgraded daemon never reuses low revisions (e.g. `1`) a stale client might hold.
pub(super) fn next_layout_epoch_rev() -> u64 {
    static LAST_EPOCH_REV: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_micros()
        .min(u64::MAX as u128) as u64;
    let floor = now.max(2);
    let mut prev = LAST_EPOCH_REV.load(Ordering::Relaxed);
    loop {
        let next = floor.max(prev.saturating_add(1));
        match LAST_EPOCH_REV.compare_exchange_weak(
            prev,
            next,
            Ordering::Relaxed,
            Ordering::Relaxed,
        ) {
            Ok(_) => return next,
            Err(actual) => prev = actual,
        }
    }
}

/// Normalizes a saved pane cwd for shared-directory agent-resume ambiguity checks so a symlinked
/// launcher cwd (or macOS `/var`) matches a canonicalized shell/OSC 7 cwd (`/private/var`).
fn resume_cwd_key(cwd: Option<&str>) -> Option<PathBuf> {
    let raw = cwd?;
    let expanded = thurm_config::expand_home(raw);
    Some(std::fs::canonicalize(&expanded).unwrap_or(expanded))
}

/// Whether `exe` is the `thurm` CLI (by name: see [`Client::is_local_cli`]).
pub(super) fn is_cli_executable(exe: &std::path::Path) -> bool {
    exe.file_name().is_some_and(|n| n == "thurm")
}

/// A digest of what decides which programs resume (`resume_programs` and the effective
/// rules): a ticket issued under one policy is not redeemed under another.
pub(crate) fn resume_policy(cfg: &Config) -> String {
    use sha2::Digest;
    let json = serde_json::to_vec(&(
        cfg.session.resume_programs,
        cfg.session.resume_detect_foreground,
        cfg.resume_rules(),
    ))
    .unwrap_or_default();
    sha2::Sha256::digest(&json)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

impl Daemon {
    pub(super) fn schedule_save(self: &Arc<Self>, urgent: bool) {
        if urgent {
            self.session_dirty.store(true, Ordering::Relaxed);
        }
        if self
            .save_queued
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            struct Reset<'a>(&'a AtomicBool);
            impl Drop for Reset<'_> {
                fn drop(&mut self) {
                    self.0.store(false, Ordering::Release);
                }
            }
            let weak = Arc::downgrade(self);
            if self
                .save_pool
                .try_submit(move || {
                    let Some(d) = weak.upgrade() else { return };
                    let _reset = Reset(&d.save_queued);
                    if d.shutting_down.load(Ordering::Acquire) || d.shutdown.load(Ordering::Acquire)
                    {
                        return;
                    }
                    let _ = d.save_session();
                })
                .is_err()
            {
                self.save_queued.store(false, Ordering::Release);
                if urgent {
                    self.resume_save_due.store(true, Ordering::Relaxed);
                }
            }
        } else if urgent {
            self.resume_save_due.store(true, Ordering::Relaxed);
        }
    }

    // -----------------------------------------------------------------------------------------
    // Persistence
    // -----------------------------------------------------------------------------------------

    /// The layout without the panes that are gone, except those in `keep`.
    pub(super) fn sanitized_layout(&self, keep: &[Arc<Pane>]) -> Option<String> {
        let raw = self.layout.lock().json.clone()?;
        self.sanitize_layout_raw(&raw, keep)
    }

    pub(super) fn sanitized_layout_versioned(&self, keep: &[Arc<Pane>]) -> (Option<String>, u64) {
        let (raw, rev) = {
            let store = self.layout.lock();
            (store.json.clone(), store.rev)
        };
        let json = raw.and_then(|r| self.sanitize_layout_raw(&r, keep));
        (json, rev)
    }

    pub(super) fn sanitize_layout_raw(&self, raw: &str, keep: &[Arc<Pane>]) -> Option<String> {
        let mut layout: Layout = serde_json::from_str(raw).ok()?;
        {
            let panes = self.panes.lock();
            layout.retain_panes(&|id| panes.contains_key(&id) || keep.iter().any(|p| p.id == id));
        }
        layout.sanitize_browsers();
        serde_json::to_string(&layout).ok()
    }

    /// [`Daemon::save_session`] for a change that must reach the disk (a resume record that
    /// came or went): the session stays dirty when the write fails, so the next tick retries.
    #[cfg(test)]
    pub(super) fn save_session_now(&self) -> std::io::Result<()> {
        self.session_dirty.store(true, Ordering::Relaxed);
        self.save_session()
    }

    /// Writes the layout and each pane's cwd, command, agent, and (when opted in) encrypted
    /// scrollback handles without waking idle-suspended panes.
    pub fn save_session(&self) -> std::io::Result<()> {
        self.save_session_inner(false, program_resume::is_root())
    }

    #[cfg(test)]
    pub(super) fn save_session_with_root(&self, running_as_root: bool) -> std::io::Result<()> {
        self.save_session_inner(false, running_as_root)
    }

    /// Shutdown/SIGTERM session save: wakes any idle-suspended panes first so their full
    /// scrollback is captured and sealed before exit.
    pub fn save_session_for_shutdown(&self) -> std::io::Result<()> {
        // Shared by the shutdown RPC, termination signals and loss of the socket.
        self.close_launch_admission();
        self.save_session_inner(true, program_resume::is_root())
    }

    fn save_session_inner(
        &self,
        wake_suspended: bool,
        running_as_root: bool,
    ) -> std::io::Result<()> {
        let Some(store) = &self.store else {
            return Ok(());
        };
        if self.loading.load(Ordering::Relaxed) {
            self.session_dirty.store(true, Ordering::Relaxed);
            return Ok(());
        }
        let _saving = self.save_lock.lock();
        let start_epoch = self.persist_scrollback_epoch.load(Ordering::SeqCst);
        if !wake_suspended && !self.stopping.load(Ordering::Relaxed) {
            self.prune_expired_just_exited();
        }
        // Changes from here on (a hook during the save) make the session dirty again.
        let was_dirty = self.session_dirty.swap(false, Ordering::Relaxed);
        let mut panes = Vec::new();
        let teardown = self.teardown_exits();
        let mut saving = self.all_panes();
        for p in &teardown {
            if !saving.iter().any(|s| s.id == p.id) {
                saving.push(p.clone());
            }
        }
        saving.sort_by_key(|p| p.id);
        let (
            resume_mode,
            resume_rules,
            detect_foreground,
            persist_cfg,
            persist_scrollback_encrypted,
            persist_scrollback_ttl_secs,
        ) = {
            let cfg = self.config.read();
            (
                cfg.session.resume_programs,
                cfg.resume_rules(),
                cfg.session.resume_detect_foreground,
                cfg.session.persist,
                cfg.session.persist_scrollback_encrypted,
                cfg.session.persist_scrollback_ttl_secs,
            )
        };
        let persist_sb_active =
            persist_cfg && persist_scrollback_encrypted && persist_scrollback_ttl_secs > 0;
        let persistent_store = if persist_sb_active {
            self.persistent_seal.lock().clone()
        } else {
            None
        };
        let agent_defs = self.agent_defs.read().clone();
        let now_secs = persist::now_secs();
        let mut superseded_files: Vec<String> = Vec::new();
        let mut pending_uid_promotions: Vec<(PaneId, Arc<Pane>, String)> = Vec::new();

        for pane in saving {
            let in_teardown = teardown.iter().any(|p| p.id == pane.id);
            let sealed_scrollback = if let Some(ref pstore) = persistent_store
                && self.persist_scrollback_epoch.load(Ordering::SeqCst) == start_epoch
            {
                self.capture_or_reuse_persistent_scrollback(
                    &pane,
                    pstore,
                    in_teardown,
                    wake_suspended,
                    now_secs,
                    persist_scrollback_ttl_secs,
                    start_epoch,
                    &mut superseded_files,
                )
            } else {
                None
            };

            let mut st = pane.state.lock();
            if st.is_hidden() || (!st.info.alive && !in_teardown) {
                continue;
            }
            let foreground = st.pty.foreground_pgrp();
            let program_resume = if st.direct_launcher_full_access {
                // Never persist OSC 7577 or foreground-detected program_resume records for Full
                // Access direct-launcher panes: `resume_programs = "all"` or `detect = true` rules
                // could persist and replay Full Access bypass flags after host revocation.
                None
            } else {
                let chosen = st.resume.chosen_for_save_with_root(
                    foreground,
                    resume_mode,
                    &resume_rules,
                    detect_foreground,
                    running_as_root,
                );
                if st.direct_launcher {
                    // Discard foreground-detected records (`detect = true`) on direct-launcher
                    // panes so detection rules cannot synthesize `--continue` / `resume --last`
                    // guesses.
                    chosen.filter(|r| !r.detected)
                } else {
                    chosen
                }
            };
            let agent_kind = st.agent.state().map(|a| a.kind.clone());
            let agent_session = st
                .agent
                .state()
                .and(st.agent.session_id())
                .map(str::to_owned);
            // Never persist report-supplied `agent_resume` argv for direct-launcher panes started
            // in Full Access mode: reported arguments can retain bypass flags that would replay
            // after Full Access is revoked on the host.
            let agent_resume = if st.direct_launcher_full_access {
                None
            } else {
                st.agent.resume_argv().map(<[String]>::to_vec)
            };
            let has_reported_resume = !st.direct_launcher_full_access
                && agent_session.is_some()
                && agent_resume
                    .as_deref()
                    .is_some_and(|argv| crate::agents::reporting::validate_resume(argv).is_ok());
            let has_template_resume = agent_kind.as_deref().is_some_and(|kind| {
                agent_session.is_some()
                    && agent_defs
                        .iter()
                        .find(|d| d.kind == kind)
                        .is_some_and(|d| d.resume_session.is_some())
            });
            // For direct-launcher panes:
            // - Always record the provider kind in `launcher_agent` (falling back to the launch
            //   request's provider kind before foreground agent detection completes) so
            //   shared-directory ambiguity checks count this pane alongside ordinary panes.
            // - Only expose legacy `agent` when a safe daemon-built `resume_session` template
            //   exists, so an older daemon (e.g. v0.40.0 ignoring `direct_launcher`) cannot fall
            //   back to guessing `d.resume` ("last conversation in directory") on cold restore.
            // - Preserve `agent_session` whenever EITHER a safe `resume_session` template OR
            //   (for non-FullAccess launches) a valid reported `agent_resume` argv is available.
            let (snap_agent, snap_agent_session, snap_launcher_agent) = if st.direct_launcher {
                let snap_agent = has_template_resume
                    .then(|| agent_kind.clone())
                    .flatten();
                let snap_session = (has_template_resume || has_reported_resume)
                    .then_some(agent_session)
                    .flatten();
                let snap_launcher_agent = agent_kind.or_else(|| st.direct_launcher_agent.clone());
                (snap_agent, snap_session, snap_launcher_agent)
            } else {
                (agent_kind, agent_session, None)
            };
            let snap_uid = if let Some(uid) = st.uid.clone() {
                Some(uid)
            } else if let Some(pending) = st
                .pending_uid
                .as_ref()
                .filter(|u| thurm_proto::is_valid_pane_uid(u))
                .cloned()
            {
                pending_uid_promotions.push((pane.id, Arc::clone(&pane), pending.clone()));
                Some(pending)
            } else {
                None
            };
            panes.push(PaneSnapshot {
                id: pane.id,
                uid: snap_uid,
                cwd: st.info.cwd.clone(),
                title: st.info.title.clone(),
                command: (!st.direct_launcher).then(|| st.command.clone()).flatten(),
                direct_launcher: st.direct_launcher,
                launcher_agent: snap_launcher_agent,
                agent: snap_agent,
                agent_session: snap_agent_session,
                agent_resume,
                program_resume,
                sealed_scrollback,
                size: st.info.size.into(),
            });
        }
        if let Some(ref pstore) = persistent_store
            && self.persist_scrollback_epoch.load(Ordering::SeqCst) != start_epoch
        {
            let still_enabled = {
                let c = self.config.read();
                c.session.persist
                    && c.session.persist_scrollback_encrypted
                    && c.session.persist_scrollback_ttl_secs > 0
            };
            if !still_enabled {
                for pane_snap in &mut panes {
                    if let Some(handle) = pane_snap.sealed_scrollback.take() {
                        pstore.remove_persistent(&handle.file_name);
                    }
                    if let Some(pane) = self.pane(pane_snap.id) {
                        pane.state.lock().take_persisted_scrollback();
                    }
                }
            }
        }
        let snap = SessionSnapshot {
            version: persist::SNAPSHOT_VERSION,
            saved_at: persist::now_secs(),
            layout: self.sanitized_layout(&teardown),
            panes,
            next_pane_id: self.next_pane.load(Ordering::Relaxed),
        };
        let had_pending_uids = !pending_uid_promotions.is_empty();
        let res = store.save(&snap).inspect_err(|e| {
            log::warn!("failed to save session: {e}");
            if was_dirty || had_pending_uids {
                self.session_dirty.store(true, Ordering::Relaxed);
            }
        });
        if res.is_ok() {
            self.promote_pending_uids(pending_uid_promotions);
            if let Some(ref pstore) = persistent_store {
                for file_name in superseded_files {
                    pstore.remove_persistent(&file_name);
                }
            }
        }
        res
    }

    /// Promotes pending migrated UIDs after `Store::save` succeeds. Holds each pane's state lock
    /// through the broadcast so promotion can never overtake `PaneClosed` or a concurrent hook
    /// update, and skips broadcasting while an agent permission hook is awaiting policy evaluation.
    pub(super) fn promote_pending_uids(&self, promotions: Vec<(PaneId, Arc<Pane>, String)>) {
        for (id, pane, candidate) in promotions {
            if !self.pane(id).is_some_and(|cur| Arc::ptr_eq(&cur, &pane)) {
                continue;
            }
            let mut st = pane.state.lock();
            if st.is_hidden() {
                continue;
            }
            if st.uid.is_none() && st.pending_uid.as_deref() == Some(candidate.as_str()) {
                st.uid = st.pending_uid.take();
                if !st.agent.is_policy_pending() {
                    // Under the pane's lock, as everywhere: a state taken before a hook or
                    // `PaneClosed` must not reach clients after it.
                    let out = Outgoing::pane_info(&mut st);
                    self.broadcast_outgoing(out, true);
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn capture_or_reuse_persistent_scrollback(
        &self,
        pane: &Arc<Pane>,
        pstore: &Arc<crate::sealfile::PersistentSealStore>,
        in_teardown: bool,
        wake_suspended: bool,
        now_secs: u64,
        ttl_secs: u64,
        start_epoch: u64,
        superseded_files: &mut Vec<String>,
    ) -> Option<persist::SealedScrollbackHandle> {
        if wake_suspended {
            let needs_wake = {
                let st = pane.state.lock();
                if st.is_hidden() || (!st.info.alive && !in_teardown) {
                    return None;
                }
                let term_gen = st.term.generation();
                let valid = st
                    .persisted_scrollback
                    .as_ref()
                    .is_some_and(|e| is_valid_persisted_entry(e, term_gen, now_secs, ttl_secs));
                !valid && matches!(st.suspend, suspend::SuspendState::Suspended(_))
            };
            if needs_wake {
                self.wake_pane(pane);
            }
        }

        enum CaptureWork {
            Skip,
            Reuse(persist::SealedScrollbackHandle),
            Active {
                term_gen: u64,
                snap: Option<thurm_term::ScrollbackSnapshot>,
            },
            Parked {
                term_gen: u64,
                suspend_id: (String, [u8; crate::sealfile::FILE_ID_LEN]),
                parked_plain: Option<Vec<u8>>,
                live_attach: Box<thurm_term::AttachSnapshot>,
                live_fallback: Option<thurm_term::ScrollbackSnapshot>,
                term_size: PaneSize,
            },
        }

        let work = {
            let is_parked = {
                let st = pane.state.lock();
                if st.is_hidden() || (!st.info.alive && !in_teardown) {
                    return None;
                }
                let term_gen = st.term.generation();
                if let Some(ref entry) = st.persisted_scrollback
                    && is_valid_persisted_entry(entry, term_gen, now_secs, ttl_secs)
                {
                    return Some(entry.handle.clone());
                }
                !wake_suspended && matches!(st.suspend, suspend::SuspendState::Suspended(_))
            };

            if is_parked {
                // Hold `pane.wake_lock` only around `seal_store.unseal` so concurrent `wake_pane`
                // cannot unlink the parked ephemeral file while reading it, never holding `pane.state`
                // during disk or crypto I/O.
                let _wake = pane.wake_lock.lock();
                let (term_gen, suspended_info, live_attach, live_fallback, term_size) = {
                    let mut st = pane.state.lock();
                    if st.is_hidden() || (!st.info.alive && !in_teardown) {
                        return None;
                    }
                    let term_gen = st.term.generation();
                    if let Some(ref entry) = st.persisted_scrollback
                        && is_valid_persisted_entry(entry, term_gen, now_secs, ttl_secs)
                    {
                        return Some(entry.handle.clone());
                    }
                    match &st.suspend {
                        suspend::SuspendState::Suspended(s) => (
                            term_gen,
                            Some((s.file_name.clone(), s.file_id)),
                            Some(st.term.capture_attach_snapshot()),
                            st.term.capture_persistent_scrollback_snapshot(),
                            st.term.size(),
                        ),
                        suspend::SuspendState::Active | suspend::SuspendState::Suspending => (
                            term_gen,
                            None,
                            None,
                            st.term.capture_persistent_scrollback_snapshot(),
                            st.term.size(),
                        ),
                    }
                };
                if let (Some((file_name, file_id)), Some(live_attach)) =
                    (suspended_info, live_attach)
                {
                    let parked_plain = self
                        .seal_store
                        .as_ref()
                        .and_then(|s| match s.unseal(&file_name, pane.id, &file_id) {
                            Ok(plain) => Some(plain),
                            Err(e) => {
                                log::warn!(
                                    "pane {}: failed to read suspended scrollback ({file_name}) during autosave: {e}",
                                    pane.id
                                );
                                None
                            }
                        });
                    CaptureWork::Parked {
                        term_gen,
                        suspend_id: (file_name, file_id),
                        parked_plain,
                        live_attach: Box::new(live_attach),
                        live_fallback,
                        term_size,
                    }
                } else {
                    CaptureWork::Active {
                        term_gen,
                        snap: live_fallback,
                    }
                }
            } else {
                let mut st = pane.state.lock();
                if st.is_hidden() || (!st.info.alive && !in_teardown) {
                    CaptureWork::Skip
                } else {
                    let term_gen = st.term.generation();
                    if let Some(ref entry) = st.persisted_scrollback
                        && is_valid_persisted_entry(entry, term_gen, now_secs, ttl_secs)
                    {
                        CaptureWork::Reuse(entry.handle.clone())
                    } else {
                        let snap = st.term.capture_persistent_scrollback_snapshot();
                        CaptureWork::Active { term_gen, snap }
                    }
                }
            }
        };

        let (captured_gen, captured_suspend_id, plaintext_opt) = match work {
            CaptureWork::Skip => return None,
            CaptureWork::Reuse(handle) => return Some(handle),
            CaptureWork::Active { term_gen, snap } => {
                (term_gen, None, snap.map(|s| s.serialize()))
            }
            CaptureWork::Parked {
                term_gen,
                suspend_id,
                parked_plain,
                live_attach,
                live_fallback,
                term_size,
            } => {
                let combined = match parked_plain {
                    Some(parked) => {
                        let engine = self.engine.read().clone();
                        let mut temp = Terminal::new(term_size, engine);
                        let live_bytes = live_attach.serialize();
                        temp.replay_preserving_flow_seq(&live_bytes);
                        match temp.restore_scrollback(&parked) {
                            Ok(()) => temp
                                .capture_persistent_scrollback_snapshot()
                                .map(|s| s.serialize()),
                            Err(err) => {
                                log::warn!(
                                    "pane {}: failed to merge parked scrollback during autosave: {err}",
                                    pane.id
                                );
                                live_fallback.map(|s| s.serialize())
                            }
                        }
                    }
                    None => live_fallback.map(|s| s.serialize()),
                };
                (term_gen, Some(suspend_id), combined)
            }
        };

        let empty_capture = plaintext_opt.is_none();
        let sealed_opt = plaintext_opt.and_then(|plain| {
            if self.persist_scrollback_epoch.load(Ordering::SeqCst) != start_epoch
                || self.persistent_seal.lock().is_none()
            {
                return None;
            }
            match pstore.seal_persistent_at(pane.id, &plain, now_secs, ttl_secs) {
                Ok(sealed) => Some(sealed),
                Err(e) => {
                    log::warn!("pane {}: failed to seal persistent scrollback: {e}", pane.id);
                    None
                }
            }
        });

        let mut discard_new_file = None;
        let result = {
            let mut st = pane.state.lock();
            let epoch_valid =
                self.persist_scrollback_epoch.load(Ordering::SeqCst) == start_epoch;
            if !epoch_valid || st.is_hidden() || (!st.info.alive && !in_teardown) {
                if let Some(sealed) = sealed_opt {
                    discard_new_file = Some(sealed.file_name);
                }
                if !epoch_valid {
                    let still_enabled = {
                        let c = self.config.read();
                        c.session.persist
                            && c.session.persist_scrollback_encrypted
                            && c.session.persist_scrollback_ttl_secs > 0
                    };
                    if !still_enabled {
                        st.take_persisted_scrollback();
                    }
                }
                None
            } else {
                let cur_gen = st.term.generation();
                let suspend_matches = match (&st.suspend, &captured_suspend_id) {
                    (suspend::SuspendState::Suspended(s), Some((name, id))) => {
                        &s.file_name == name && &s.file_id == id
                    }
                    (
                        suspend::SuspendState::Active | suspend::SuspendState::Suspending,
                        None,
                    ) => true,
                    _ => false,
                };
                match sealed_opt {
                    Some(sealed) if cur_gen == captured_gen && suspend_matches => {
                        let new_handle: persist::SealedScrollbackHandle = sealed.into();
                        if let Some(old) = st.persisted_scrollback.replace(PersistedScrollbackEntry {
                            handle: new_handle.clone(),
                            term_generation: cur_gen,
                        }) {
                            superseded_files.push(old.handle.file_name);
                        }
                        Some(new_handle)
                    }
                    Some(sealed) => {
                        discard_new_file = Some(sealed.file_name);
                        st.persisted_scrollback
                            .as_ref()
                            .filter(|e| is_valid_persisted_entry(e, cur_gen, now_secs, ttl_secs))
                            .map(|e| e.handle.clone())
                    }
                    None if empty_capture && cur_gen == captured_gen => {
                        if let Some(old) = st.persisted_scrollback.take() {
                            superseded_files.push(old.handle.file_name);
                        }
                        None
                    }
                    None => st
                        .persisted_scrollback
                        .as_ref()
                        .filter(|e| is_valid_persisted_entry(e, cur_gen, now_secs, ttl_secs))
                        .map(|e| e.handle.clone()),
                }
            }
        };
        if let Some(file_name) = discard_new_file {
            pstore.remove_persistent(&file_name);
        }
        result
    }

    /// Everything the next image needs to carry on (see `upgrade.rs`). The PTY fds stay owned
    /// by the panes; they only become the new image's through exec.
    /// Stops every pane's reader and waits until each pane parsed everything already read, so
    /// the terminals can be serialized with nothing lost: the rest of the output waits in the
    /// kernel for the next image. False when a reader didn't stop within `stall`, or a parser
    /// made no progress for `stall` (or everything took longer than `limit`).
    pub fn quiesce_readers(&self, stall: Duration, limit: Duration) -> bool {
        let end = Instant::now() + limit;
        if !self.readers.pause(stall) {
            return false;
        }
        for pane in self.all_panes() {
            let mut generation = pane.state.lock().term.generation();
            let mut progress = Instant::now();
            loop {
                {
                    let st = pane.pipe.state.lock();
                    if st.data.is_empty() && !st.parsing {
                        break;
                    }
                }
                let now = Instant::now();
                let g = pane.state.lock().term.generation();
                if g != generation {
                    generation = g;
                    progress = now;
                }
                if now >= end || now - progress >= stall {
                    return false;
                }
                std::thread::sleep(Duration::from_millis(2));
            }
        }
        true
    }

    /// Lets the readers go on (the upgrade did not happen).
    pub fn resume_readers(&self) {
        self.readers.resume();
    }

    /// Whether a restored pane still waits to resume its program: a resume line not yet typed,
    /// or a ticket its shell has not redeemed. An upgrade waits a little for these, then hands
    /// the panes over without them (see [`Daemon::handoff`]). They come only from restoring,
    /// which is done before the daemon serves or upgrades, so none appear later.
    pub fn resumes_pending(&self) -> bool {
        let now = Instant::now();
        !self.resume_tickets.lock().iter().all(|t| t.expires <= now)
            || self
                .all_panes()
                .iter()
                .any(|p| p.state.lock().pending_input.is_some())
    }

    /// Set before [`Daemon::handoff`] captures the panes, and cleared if the upgrade gives up:
    /// meanwhile nothing pending resumes here (see `handing_over`). Under the tickets' lock,
    /// so a redemption either took its ticket before (and the hand-off doesn't list its pane
    /// as skipped) or waits for the outcome: redeemed if the upgrade gives up; if it goes
    /// ahead, the helper's connection ends with this image and it starts the shell.
    pub fn set_handing_over(&self, on: bool) {
        let _tickets = self.resume_tickets.lock();
        self.handing_over.store(on, Ordering::SeqCst);
        if !on {
            self.handover_ended.notify_all();
        }
    }

    /// Whether any non-hidden pane was started via `Request::LaunchAgentPane` direct exec.
    pub fn has_direct_launcher_panes(&self) -> bool {
        self.all_panes().into_iter().any(|pane| {
            let st = pane.state.lock();
            !st.is_hidden() && st.direct_launcher
        })
    }

    /// What the next image takes over. Resumes still pending are left out, and stay pending
    /// here in case the upgrade gives up: input that should cancel one could end with this
    /// image, unseen (keystrokes get no reply), while the next resumed the program anyway. The
    /// next image only notes them as skipped in their panes (`resumes_skipped`).
    pub fn handoff(
        &self,
        listener_fd: RawFd,
        log_to_file: bool,
        iroh: Option<crate::iroh_helper::IrohHandoff>,
    ) -> upgrade::Handoff {
        let now = Instant::now();
        let mut resumes_skipped: Vec<PaneId> = self
            .resume_tickets
            .lock()
            .iter()
            .filter(|t| t.expires > now)
            .map(|t| t.pane)
            .collect();
        let mut panes = Vec::new();
        for pane in self.all_panes() {
            let mut st = pane.state.lock();
            if st.pending_input.is_some() && !resumes_skipped.contains(&pane.id) {
                resumes_skipped.push(pane.id);
            }
            let exited = st.pty.try_wait().or(st.pty.exit_status());
            let state = st.term.serialize_state();
            panes.push(upgrade::PaneHandoff {
                id: pane.id,
                uid: st.uid.clone(),
                fd: st.pty.master_fd(),
                pid: st.pty.pid(),
                size: st.info.size.into(),
                title: st.info.title.clone(),
                cwd: st.info.cwd.clone(),
                command: (!st.direct_launcher).then(|| st.command.clone()).flatten(),
                hold: st.hold,
                restored: st.info.restored,
                exited: exited.or((!st.info.alive).then_some(st.info.exit_code)),
                osc_cwd: st.osc_cwd.clone(),
                shell_integration_seen: st.shell_integration_seen,
                state: upgrade::PaneHandoff::encode_state(&state),
                pending: upgrade::PaneHandoff::encode_state(&st.carry),
                shell_token: st.term.shell_token().map(str::to_owned),
                shell_path: st.term.shell_path().map(str::to_owned),
                agent_report: st.agent.report_handoff(),
                agent_prompt: st.agent.pending_prompt_handoff(),
                agent_hook: st.agent.hook_handoff(),
                terminal_size_after_detach: st.terminal_attachment.map(|(_, size)| size.into()),
                programs: st.term.program_status_handoff(),
                programs_pgrp: st.programs_pgrp,
                program_root_pgrp: st.agent.program_root_pgrp,
                slave_rdev: st.pty.slave_rdev(),
                resume_token: st.resume.token().map(str::to_owned),
                resume_state: Some(st.resume.handoff()),
                typed: st.typed,
                osc_7577_discard: st.term.osc_7577_discard(),
                direct_launcher: st.direct_launcher,
                direct_launcher_agent: st.direct_launcher_agent.clone(),
                direct_launcher_full_access: st.direct_launcher_full_access,
                launcher_command: st.direct_launcher.then(|| st.command.clone()).flatten(),
            });
        }
        let (layout, layout_rev) = {
            let g = self.layout.lock();
            (g.json.clone(), g.rev)
        };
        upgrade::Handoff {
            version: upgrade::HANDOFF_VERSION,
            listener_fd,
            lock_fd: None,
            log_to_file,
            layout,
            layout_rev,
            next_pane_id: self.next_pane.load(Ordering::Relaxed),
            restored: self.restored.load(Ordering::Relaxed),
            panes,
            tailnet: self.tailnet.handoff(),
            iroh,
            resumes_skipped,
        }
    }

    /// Starts serving over Tailscale as configured, taking over the previous image's helper
    /// (`adopt`: its pid and control socket) after an in-place upgrade.
    pub fn start_tailnet(self: &Arc<Self>, adopt: Option<(i32, RawFd)>) {
        let weak = Arc::downgrade(self);
        self.tailnet.on_change(move |status| {
            if let Some(d) = weak.upgrade() {
                d.broadcast(Event::TailscaleStatusChanged(status), false);
            }
        });
        if let Some((pid, fd)) = adopt {
            self.tailnet.adopt(pid, fd);
        }
        let cfg = self.config.read().tailscale.clone();
        self.tailnet.configure(&cfg);
    }

    /// Takes over the panes of the image we replaced.
    pub fn adopt(self: &Arc<Self>, h: upgrade::Handoff) {
        self.adopt_with_uid_generator(h, panes::generate_pane_uid);
    }

    pub(super) fn adopt_with_uid_generator(
        self: &Arc<Self>,
        h: upgrade::Handoff,
        mut mint_uid: impl FnMut() -> anyhow::Result<String>,
    ) {
        self.loading.store(true, Ordering::Relaxed);
        let mut adopted = 0;
        let mut seen_uids: HashSet<String> = HashSet::new();
        for p in h.panes {
            let mut size = sanitize_size(p.size.into());
            let pty = match Pty::adopt(p.fd, p.pid, p.exited, p.slave_rdev) {
                Ok(pty) => pty,
                Err(e) => {
                    log::warn!("pane {}: cannot adopt fd {}: {e}", p.id, p.fd);
                    continue;
                }
            };
            let mut term = Terminal::new(size, self.engine.read().clone());
            term.replay(&p.state_bytes());
            // The start of a sequence the old image had parsed; the rest follows from the PTY.
            let pending = p.pending_bytes();
            let mut forwarded_carry = Vec::new();
            if !pending.is_empty() {
                update_carry(&mut forwarded_carry, &term.advance_forward(&pending));
                let _ = term.drain_events();
            }
            if let Some(original) = p.terminal_size_after_detach {
                size = sanitize_size(original.into());
                if let Err(error) = pty.resize(size) {
                    log::warn!("pane {}: cannot restore size after upgrade: {error}", p.id);
                }
                term.resize(size);
            }
            term.set_shell_token(p.shell_token.clone());
            term.set_shell_path(p.shell_path.clone());
            // Last, after the replay: the rest of an oversized OSC 7577 is still discarded.
            term.restore_osc_7577_discard(p.osc_7577_discard);
            term.restore_program_status(p.programs.clone());
            if h.resumes_skipped.contains(&p.id) {
                term.print("\r\n[automatic resume skipped: the daemon was upgraded]\r\n");
            }
            let alive = p.exited.is_none();
            let info = PaneInfo {
                id: p.id,
                title: p.title,
                cwd: p.cwd,
                pid: Some(p.pid),
                alive,
                exit_code: p.exited.flatten(),
                size,
                restored: p.restored,
                ..Default::default()
            };
            self.next_pane.fetch_max(p.id + 1, Ordering::Relaxed);
            let mut resume = ProgramResumeState::with_token(p.resume_token.clone());
            if let Some(rs) = p.resume_state {
                resume.restore_handoff(rs);
            }
            let uid = match p
                .uid
                .filter(|u| thurm_proto::is_valid_pane_uid(u) && seen_uids.insert(u.clone()))
            {
                Some(valid) => Some(valid),
                None => match mint_uid() {
                    Ok(fresh) => {
                        seen_uids.insert(fresh.clone());
                        Some(fresh)
                    }
                    Err(e) => {
                        log::warn!(
                            "pane {}: cannot mint pane identity during adopt; keeping live PTY without identity: {e}",
                            p.id
                        );
                        None
                    }
                },
            };
            let installed = self.install_pane(
                InstallPane {
                    term,
                    pty,
                    info,
                    uid,
                    pending_uid: None,
                    command: if p.direct_launcher {
                        p.launcher_command
                    } else {
                        p.command
                    },
                    direct_launcher: p.direct_launcher,
                    direct_launcher_agent: p.direct_launcher_agent,
                    direct_launcher_full_access: p.direct_launcher_full_access,
                    shell: None,
                    hold: p.hold,
                    osc_cwd: p.osc_cwd,
                    shell_integration_seen: p.shell_integration_seen,
                    // Still the start of a sequence if the next upgrade comes before its end.
                    carry: pending,
                    forwarded_carry,
                    programs_pgrp: p.programs_pgrp,
                    program_root_pgrp: p.program_root_pgrp,
                    resume,
                    pending_input: None,
                    pending_waits: 0,
                    typed: p.typed,
                },
                alive,
            );
            match installed {
                Ok(()) => {
                    adopted += 1;
                    if let Some(pane) = self.pane(p.id) {
                        let mut st = pane.state.lock();
                        let fg = st.pty.foreground_pgrp();
                        st.agent.saw_foreground(fg);
                        if let Some(report) = p.agent_report {
                            st.agent.restore_report_handoff(report);
                        }
                        if let Some(hook) = p.agent_hook {
                            st.agent.titles = self.config.read().agents.session_titles;
                            st.agent.restore_hook_handoff(hook);
                        }
                        if let Some(prompt) = p.agent_prompt {
                            st.agent.restore_pending_prompt(prompt);
                        }
                        st.info.agent = st.agent.state().cloned();
                        // Old news: notified by the image we replaced.
                        let records = st.term.program_status();
                        self.apply_programs(&mut st, records);
                    }
                }
                Err(e) => log::warn!("pane {}: {e}", p.id),
            }
        }
        self.next_pane.fetch_max(h.next_pane_id, Ordering::Relaxed);
        let rev = if h.layout.is_some() || h.layout_rev > 0 {
            h.layout_rev
                .saturating_add(1)
                .max(next_layout_epoch_rev())
        } else {
            0
        };
        *self.layout.lock() = LayoutStore { json: h.layout, rev };
        self.restored.store(h.restored, Ordering::Relaxed);
        self.loading.store(false, Ordering::Relaxed);
        log::info!("adopted {adopted} panes from the previous daemon");
    }

    /// Recreate panes from the last snapshot (after a reboot or daemon restart).
    pub fn restore_session(self: &Arc<Self>) {
        self.restore_session_inner(program_resume::is_root());
    }

    #[cfg(test)]
    pub(super) fn restore_session_with_root(self: &Arc<Self>, running_as_root: bool) {
        self.restore_session_inner(running_as_root);
    }

    fn restore_session_inner(self: &Arc<Self>, running_as_root: bool) {
        let cfg = self.config.read().clone();
        let persist_sb_active = cfg.session.persist
            && cfg.session.persist_scrollback_encrypted
            && cfg.session.persist_scrollback_ttl_secs > 0;
        let persist_ttl = cfg.session.persist_scrollback_ttl_secs;
        if !persist_sb_active {
            self.wipe_persistent_scrollback_dir();
        }
        let persistent_store = if persist_sb_active {
            self.persistent_seal.lock().clone()
        } else {
            None
        };

        let Some(store) = &self.store else { return };
        let Some(mut snap) = store.load() else {
            if persist_sb_active
                && let Some(ref pstore) = persistent_store
            {
                match pstore.load_key() {
                    Ok(_) => {
                        if let Err(e) = pstore.sweep_persistent_at(
                            &HashSet::new(),
                            persist::now_secs(),
                            persist_ttl,
                        ) {
                            log::warn!("failed to sweep orphaned persistent scrollback files: {e}");
                        }
                    }
                    Err(crate::sealfile::PersistentUnsealError::KeyLocked(e)) => {
                        log::warn!(
                            "persistent scrollback keyring is locked; preserving sealed files: {e}"
                        );
                    }
                    Err(e) => {
                        log::warn!(
                            "persistent scrollback key unavailable; wiping sealed scrollback fail-closed: {e}"
                        );
                        self.wipe_persistent_scrollback_dir();
                    }
                }
            }
            return;
        };
        self.loading.store(true, Ordering::Relaxed);
        let defs = cfg.agent_defs();
        let resume_rules = cfg.resume_rules();
        let policy = resume_policy(&cfg);
        let my_uid = unsafe { libc::geteuid() };
        let thurmd_exe = std::env::current_exe().ok();
        let use_hook = shell::uses_hook_resume(&cfg, self.integration_dir.as_deref());
        let (shell_prog, shell_args) = shell::interactive_shell(&cfg);
        let shell_argv: Vec<String> = std::iter::once(shell_prog.clone())
            .chain(shell_args.iter().cloned())
            .collect();

        #[derive(Clone, Copy, PartialEq, Eq)]
        enum PersistKeyState {
            Disabled,
            Ready,
            Locked,
            Unavailable,
        }
        let mut persist_key_state = if !persist_sb_active {
            for p in &mut snap.panes {
                p.sealed_scrollback = None;
            }
            PersistKeyState::Disabled
        } else if let Some(ref pstore) = persistent_store {
            match pstore.load_key() {
                Ok(_) => PersistKeyState::Ready,
                Err(crate::sealfile::PersistentUnsealError::KeyLocked(e)) => {
                    log::warn!(
                        "persistent scrollback keyring is locked; restoring panes without scrollback and preserving sealed files: {e}"
                    );
                    PersistKeyState::Locked
                }
                Err(e) => {
                    log::warn!(
                        "persistent scrollback key unavailable; wiping sealed scrollback fail-closed: {e}"
                    );
                    self.wipe_persistent_scrollback_dir();
                    PersistKeyState::Unavailable
                }
            }
        } else {
            PersistKeyState::Unavailable
        };

        struct PlannedResume {
            spec: ResumeExecSpec,
            cwd: Option<String>,
            first_process: bool,
            program_label: String,
            rule: Option<String>,
        }

        // With OSC 7577 resume off (or running as root), a saved record is as good as absent: the
        // pane's command and `resume_agents` apply as if it had never been reported.
        if running_as_root
            || cfg.session.resume_programs == thurm_config::ResumeProgramsMode::Off
        {
            for p in &mut snap.panes {
                p.program_resume = None;
            }
        }

        // First pass: validate every saved OSC 7577 record against current config, UID, canonical
        // paths, directory existence, and shell support; mark accepted ones `attempted = true` on
        // disk BEFORE spawning so a crash or failed command never retries.
        // Saved launch evidence is digested with this key: without it, rules fail closed.
        let evidence_key = snap
            .panes
            .iter()
            .any(|p| p.program_resume.is_some())
            .then(program_resume::evidence_key)
            .flatten();
        let mut plans: Vec<Option<PlannedResume>> = Vec::with_capacity(snap.panes.len());
        let mut restored_records: Vec<Option<thurm_proto::ResumeRecordInfoV2>> =
            Vec::with_capacity(snap.panes.len());
        let mut marked_attempted = false;
        // Records an earlier start already tried: their pane gets a plain shell, since the
        // program (or its resume) may be what failed.
        let tried_before: Vec<bool> = snap
            .panes
            .iter()
            .map(|p| p.program_resume.as_ref().is_some_and(|r| r.attempted))
            .collect();
        let build_restored_info = |rec: &persist::SavedProgramResume,
                                   display_cwd: Option<String>,
                                   verdict: &TrustVerdict| {
            let (trusted, rule, rule_idx, untrusted_reason) = match verdict {
                TrustVerdict::Trusted { rule, rule_idx, .. } => (true, rule.clone(), *rule_idx, None),
                TrustVerdict::Untrusted(reason) => (false, None, None, Some((*reason).to_owned())),
            };
            let trusting_rule = rule_idx.and_then(|i| resume_rules.get(i));
            let argv = if trusted {
                program_resume::sanitize_record_argv(&rec.argv, rec.detected, trusting_rule, true)
            } else {
                let fallback = (cfg.session.resume_programs
                    != thurm_config::ResumeProgramsMode::All)
                    .then(|| program_resume::matching_rule(&rec.argv, rec.detected, &resume_rules))
                    .flatten();
                program_resume::sanitize_record_argv(&rec.argv, rec.detected, fallback, false)
            };
            let env_keys = program_resume::filter_record_env(&rec.env, trusting_rule)
                .into_iter()
                .map(|(k, _)| k)
                .collect();
            thurm_proto::ResumeRecordInfoV2 {
                pid: 0,
                process_name: rec.process_name.clone(),
                argv,
                cwd: display_cwd,
                cwd_from_report: rec.cwd_from_report,
                first_process: rec.first_process,
                reported_at: rec.reported_at,
                chosen: false,
                trusted,
                rule,
                untrusted_reason,
                detected: rec.detected,
                env_keys,
            }
        };
        for p in &mut snap.panes {
            let Some(rec) = p.program_resume.as_mut() else {
                plans.push(None);
                restored_records.push(None);
                continue;
            };
            let prog = rec
                .argv
                .first()
                .map(|a| program_resume::escape_display(a))
                .unwrap_or_default();
            let skip = |reason: &str| {
                log::info!(
                    "pane {}: not resuming saved program {prog} (reason={reason})",
                    p.id
                );
            };
            if rec.uid != my_uid {
                log::warn!(
                    "pane {}: discarding saved program {prog} (reason=uid_mismatch)",
                    p.id
                );
                p.program_resume = None;
                marked_attempted = true;
                plans.push(None);
                restored_records.push(None);
                continue;
            }
            // The directory the command will actually start in: the report's `cwd` (which must
            // still exist), else the owner's directory if it still exists, else the pane's.
            let (resolved_cwd, dir_gone) = if rec.cwd_from_report {
                match &rec.cwd {
                    Some(dir) if Path::new(dir).is_dir() => (Some(dir.clone()), false),
                    _ => (rec.cwd.clone(), true),
                }
            } else {
                (
                    rec.cwd
                        .as_ref()
                        .filter(|d| Path::new(d).is_dir())
                        .cloned()
                        .or_else(|| p.cwd.clone()),
                    false,
                )
            };
            // Resolved once, here: the rules check the directory the ticket pins below, not one
            // a symlink swapped in between could lead elsewhere. Kept exactly: a canonical path
            // that isn't UTF-8 (the ticket's text can't hold it) isn't resumed into, rather
            // than spelled as another directory's name.
            let (resolved_cwd, dir_unrepresentable) = match resolved_cwd.map(|dir| {
                match std::fs::canonicalize(&dir) {
                    Ok(c) => c.into_os_string().into_string().ok(),
                    Err(_) => Some(dir),
                }
            }) {
                Some(None) => (None, true),
                other => (other.flatten(), false),
            };
            let trust = if dir_unrepresentable {
                TrustVerdict::Untrusted("dir_unrepresentable")
            } else {
                program_resume::evaluate_trust_with_options(
                    &TrustSubject {
                        argv: &rec.argv,
                        cwd: resolved_cwd.as_deref(),
                        process_exe: &rec.process_exe,
                        launch: program_resume::Launch::Saved {
                            evidence: rec.launch.as_ref(),
                            key: evidence_key.as_ref(),
                        },
                        wrapped: rec.wrapped,
                        detected: rec.detected,
                    },
                    cfg.session.resume_programs,
                    &resume_rules,
                    true,
                    running_as_root,
                    cfg.session.resume_detect_foreground,
                )
            };
            let restored_info = build_restored_info(rec, resolved_cwd.clone(), &trust);

            if rec.attempted {
                skip("already_tried");
                plans.push(None);
                restored_records.push(Some(restored_info));
                continue;
            }
            if dir_unrepresentable {
                skip("dir_unrepresentable");
                plans.push(None);
                restored_records.push(Some(restored_info));
                continue;
            }
            if dir_gone {
                skip("dir_gone");
                plans.push(None);
                restored_records.push(Some(restored_info));
                continue;
            }
            let (rule, rule_idx, dir_restricted, pin_exe) = match trust {
                TrustVerdict::Trusted {
                    rule,
                    rule_idx,
                    dirs_restricted,
                    pin_exe,
                } => (rule, rule_idx, dirs_restricted, pin_exe),
                TrustVerdict::Untrusted(reason) => {
                    skip(&format!("not_trusted trust_reason={reason}"));
                    plans.push(None);
                    restored_records.push(Some(restored_info));
                    continue;
                }
            };
            let trusting_rule = rule_idx.and_then(|i| resume_rules.get(i));
            // The rule that trusted it limits the program to some directories: it may only
            // start in one that exists.
            if dir_restricted
                && !resolved_cwd
                    .as_deref()
                    .is_some_and(|d| Path::new(d).is_dir())
            {
                skip("dir_gone");
                plans.push(None);
                restored_records.push(Some(restored_info));
                continue;
            }
            // A job of the shell resumes only in the default shell, the one the hook and the
            // typed line are made for: a pane made with another command (`thurm new -- bash`
            // under zsh, or another shell of the same name) is restored with that command, and
            // its program isn't resumed.
            if !rec.first_process
                && p.command
                    .as_ref()
                    .is_some_and(|c| !same_invocation(c, &shell_prog, &shell_args))
            {
                skip("own_command");
                plans.push(None);
                restored_records.push(Some(restored_info));
                continue;
            }
            // A job of the shell runs from the shell's own first-prompt hook, or else is typed
            // into a POSIX shell once its startup files had time to run.
            if !rec.first_process
                && !use_hook
                && !program_resume::shell_supports_job_resume(&shell_prog)
            {
                skip("shell_unsupported");
                plans.push(None);
                restored_records.push(Some(restored_info));
                continue;
            }
            if thurmd_exe.is_none() {
                log::warn!(
                    "pane {}: not resuming saved program {prog} (cannot locate thurmd binary)",
                    p.id
                );
                plans.push(None);
                restored_records.push(Some(restored_info));
                continue;
            }
            let require_cwd = rec.cwd_from_report || dir_restricted;
            // A directory it must start in is pinned to the one checked here: its canonical
            // path (as checked: one that resolves elsewhere now is not it), entered only while
            // it is still the same directory.
            let (spec_cwd, cwd_id) = match resolved_cwd.as_deref() {
                Some(dir) if require_cwd => {
                    let canon = std::fs::canonicalize(dir)
                        .ok()
                        .and_then(|d| d.into_os_string().into_string().ok())
                        .filter(|c| c == dir);
                    let id = canon.as_deref().and_then(program_resume::dir_identity);
                    match (canon, id) {
                        (Some(canon), Some(id)) => (Some(canon), Some(id)),
                        _ => {
                            skip("dir_gone");
                            plans.push(None);
                            restored_records.push(Some(restored_info));
                            continue;
                        }
                    }
                }
                _ => (resolved_cwd.clone(), None),
            };
            // A rule that trusted the owner by its executable also decides which program runs:
            // only one found where that executable (or its script) is. Taken from the verdict,
            // not looked up by the rule's name: a rule need not have one.
            let exe_dirs = if pin_exe {
                let dirs = program_resume::saved_pin_dirs(&rec.process_exe, rec.launch.as_ref());
                if dirs.is_empty() {
                    skip("program_gone");
                    plans.push(None);
                    restored_records.push(Some(restored_info));
                    continue;
                }
                dirs
            } else {
                Vec::new()
            };
            let final_argv =
                program_resume::sanitize_record_argv(&rec.argv, rec.detected, trusting_rule, true);
            if !program_resume::validate_argv(&final_argv) {
                skip("invalid_argv");
                plans.push(None);
                restored_records.push(Some(restored_info));
                continue;
            }
            let final_env = program_resume::filter_record_env(&rec.env, trusting_rule);
            rec.attempted = true;
            marked_attempted = true;
            let title = final_argv
                .first()
                .map(|a| program_resume::escape_display(a.rsplit('/').next().unwrap_or(a)))
                .unwrap_or_else(|| "shell".into());
            plans.push(Some(PlannedResume {
                spec: ResumeExecSpec {
                    argv: final_argv,
                    // Entered by the helper itself, after the shell's startup files (which may
                    // change directory) ran.
                    cwd: spec_cwd,
                    require_cwd,
                    cwd_id,
                    exe_dirs,
                    env: final_env,
                },
                cwd: resolved_cwd,
                first_process: rec.first_process,
                program_label: title,
                rule,
            }));
            restored_records.push(Some(restored_info));
        }
        // Normalize and migrate pane identities on the loaded snapshot before persisting or
        // exposing any restored pane, so a crash before the next autosave never causes a later
        // restart to mint a different UID for the same pane number.
        let mut seen_uids: HashSet<String> = HashSet::new();
        let mut valid_uid_indices = vec![false; snap.panes.len()];
        for (idx, p) in snap.panes.iter().enumerate() {
            if let Some(u) = p.uid.as_ref()
                && thurm_proto::is_valid_pane_uid(u)
                && seen_uids.insert(u.clone())
            {
                valid_uid_indices[idx] = true;
            }
        }
        let mut migrated_uids = false;
        for (idx, p) in snap.panes.iter_mut().enumerate() {
            if valid_uid_indices[idx] {
                continue;
            }
            let mut minted: Option<String> = None;
            loop {
                match panes::generate_pane_uid() {
                    Ok(fresh) => {
                        if seen_uids.insert(fresh.clone()) {
                            minted = Some(fresh);
                            break;
                        }
                    }
                    Err(e) => {
                        log::warn!(
                            "pane {}: cannot mint migrated pane identity before restore: {e}",
                            p.id
                        );
                        break;
                    }
                }
            }
            if let Some(fresh) = minted {
                p.uid = Some(fresh);
                migrated_uids = true;
            } else {
                p.uid = None;
            }
        }

        // Nothing runs unless the snapshot says it was tried: a crash afterwards must not run it
        // again on the next start. Migrated pane identities are persisted atomically in the same
        // pre-launch save so copied session links survive an immediate crash before autosave.
        let mut migration_save_failed = false;
        if (marked_attempted || migrated_uids)
            && let Err(e) = store.save(&snap)
        {
            if marked_attempted {
                log::warn!("not resuming saved programs: cannot record the attempt: {e}");
                for plan in &mut plans {
                    *plan = None;
                }
            }
            if migrated_uids {
                log::warn!("cannot persist migrated pane identities before restore: {e}");
                // Keep migrated UIDs private as pending candidates rather than publishing them
                // before disk persistence succeeds: the next successful autosave writes and
                // promotes them, while already-persisted UIDs remain published immediately.
                migration_save_failed = true;
                self.session_dirty.store(true, Ordering::Relaxed);
            }
        }

        let resume_cwd_keys: Vec<Option<PathBuf>> = if cfg.session.resume_agents {
            snap.panes
                .iter()
                .map(|p| resume_cwd_key(p.cwd.as_deref()))
                .collect()
        } else {
            Vec::new()
        };
        let mut restored = 0;
        let now_secs = persist::now_secs();
        let mut referenced_seals = HashSet::new();
        for (idx, ((((p, had_valid_uid), plan), tried_before), restored_info)) in snap
            .panes
            .iter()
            .zip(valid_uid_indices)
            .zip(plans)
            .zip(tried_before)
            .zip(restored_records)
            .enumerate()
        {
            let restored_uid = match p.uid.clone() {
                Some(u) if migration_save_failed && !had_valid_uid => panes::PaneUidInit::Pending(u),
                Some(u) => panes::PaneUidInit::Preserve(u),
                None => panes::PaneUidInit::Omit,
            };
            let mut created_pane: Option<(PaneId, bool)> = None;
            if let Some(plan) = plan {
                let exe = thurmd_exe.as_ref().expect("checked above");
                // The pane's shell redeems the ticket for the command; the command itself
                // stays in this process. In place before the shell starts.
                let ticket = match program_resume::generate_ticket() {
                    Ok(t) => t,
                    Err(e) => {
                        log::warn!("pane {}: cannot resume {}: {e}", p.id, plan.program_label);
                        String::new()
                    }
                };
                if !ticket.is_empty() {
                    self.resume_tickets.lock().push(ResumeTicket {
                        ticket: ticket.clone(),
                        pane: p.id,
                        spec: plan.spec.clone(),
                        expires: Instant::now() + program_resume::TICKET_TTL,
                        policy: policy.clone(),
                    });
                    let req = CreatePane {
                        // The pane's own command (the default shell, for a job of it).
                        command: p.command.clone(),
                        cwd: plan.cwd.clone(),
                        size: p.size.into(),
                        ..Default::default()
                    };
                    let launch = if plan.first_process {
                        RestoreLaunch::FirstProcess {
                            exec: exe,
                            ticket: &ticket,
                            title: plan.program_label.clone(),
                            shell: &shell_argv,
                        }
                    } else if use_hook {
                        RestoreLaunch::Hook {
                            exec: exe,
                            ticket: &ticket,
                        }
                    } else {
                        RestoreLaunch::Normal
                    };
                    match self.create_pane_with_resume_and_uid(
                        req,
                        Some(p.id),
                        restored_uid.clone(),
                        launch,
                    ) {
                        Ok(id) => {
                            restored += 1;
                            log::info!(
                                "pane {id}: resuming saved program {} (rule={})",
                                plan.program_label,
                                plan.rule.as_deref().unwrap_or("all")
                            );
                            if !plan.first_process
                                && !use_hook
                                && let Some(pane) = self.pane(id)
                            {
                                // No hook: typed like `resume_agents` does, once the shell
                                // holds the terminal and nobody typed (see `pending_input`). A
                                // leading space keeps it out of history where configured; only
                                // the helper's path and the ticket are typed, never `argv`.
                                if let Ok(quoted_exe) = shell::try_quote_for_shell_strict(
                                    &shell_prog,
                                    &exe.display().to_string(),
                                ) {
                                    let line = format!(" {quoted_exe} --exec-resume {ticket}\r");
                                    pane.state.lock().pending_input = Some((
                                        Instant::now() + Duration::from_millis(2500),
                                        line.into_bytes(),
                                    ));
                                } else {
                                    self.resume_tickets.lock().retain(|t| t.pane != p.id);
                                    log::warn!(
                                        "pane {id}: cannot quote resume helper for {shell_prog}"
                                    );
                                }
                            }
                            created_pane = Some((id, true));
                        }
                        Err(e) => {
                            self.resume_tickets.lock().retain(|t| t.pane != p.id);
                            log::warn!(
                                "pane {}: cannot resume {}, starting a shell: {e}",
                                p.id,
                                plan.program_label
                            );
                        }
                    }
                }
            }

            // A record an earlier start already tried gets a plain shell in the pane's saved cwd,
            // not `p.command` or `agent_resume`: never run what may have failed twice. Any other
            // record not resumed here (untrusted, dir_gone, shell_unsupported, or a failed
            // launch) leaves the pane as if it had never been reported.
            if created_pane.is_none() && tried_before {
                let req = CreatePane {
                    command: None,
                    cwd: p.cwd.clone(),
                    size: p.size.into(),
                    ..Default::default()
                };
                match self.create_pane_with_resume_and_uid(
                    req,
                    Some(p.id),
                    restored_uid.clone(),
                    RestoreLaunch::Normal,
                ) {
                    Ok(id) => {
                        restored += 1;
                        created_pane = Some((id, false));
                    }
                    Err(e) => log::warn!("failed to restore pane {}: {e}", p.id),
                }
            } else if created_pane.is_none() {
                let reported_resume = p.agent_resume.as_ref().filter(|argv| {
                    cfg.session.resume_agents
                        && p.agent_session.is_some()
                        && crate::agents::reporting::validate_resume(argv).is_ok()
                });
                let req = CreatePane {
                    // A reported resume runs inside a shell. Keep the pane if it fails or exits.
                    command: if reported_resume.is_some() {
                        None
                    } else {
                        p.command.clone()
                    },
                    cwd: p.cwd.clone(),
                    size: p.size.into(),
                    ..Default::default()
                };
                match self.create_pane_with_resume_and_uid(
                    req,
                    Some(p.id),
                    restored_uid.clone(),
                    RestoreLaunch::Normal,
                ) {
                    Ok(id) => {
                        restored += 1;
                        if let Some(argv) = reported_resume {
                            if let Some(pane) = self.pane(id) {
                                let shell = cfg
                                    .terminal
                                    .shell
                                    .as_ref()
                                    .and_then(|s| s.first())
                                    .cloned()
                                    .unwrap_or_else(shell::user_shell);
                                let mut st = pane.state.lock();
                                match crate::agents::reporting::resume_input(&shell, argv) {
                                    Ok(input) => {
                                        st.pending_input = Some((
                                            Instant::now() + Duration::from_millis(2500),
                                            input,
                                        ))
                                    }
                                    Err(error) => {
                                        log::warn!("pane {id}: {error}");
                                        st.term.print(&format!(
                                            "\r\n[agent resume skipped: {error}]\r\n"
                                        ));
                                        st.invalidate_ring();
                                    }
                                }
                            }
                        } else if cfg.session.resume_agents && p.command.is_none() {
                            let def = p
                                .agent
                                .as_ref()
                                .and_then(|k| defs.iter().find(|d| &d.kind == k));
                            // "The last one here" is only this pane's while no other pane (ordinary
                            // or direct-launcher) ran the same agent in the same directory.
                            let cwd_key = &resume_cwd_keys[idx];
                            let shared = snap
                                .panes
                                .iter()
                                .zip(&resume_cwd_keys)
                                .filter(|(o, o_cwd)| {
                                    o.effective_agent() == p.effective_agent() && *o_cwd == cwd_key
                                })
                                .count()
                                > 1;
                            // The exact session when hooks reported one, else "the last one here".
                            let resume =
                                def.and_then(|d| match (&d.resume_session, &p.agent_session) {
                                    (Some(cmd), Some(id)) => {
                                        Some(cmd.iter().map(|a| a.replace("{session}", id)).collect())
                                    }
                                    _ if p.direct_launcher => None,
                                    _ if shared => {
                                        if d.resume.is_some()
                                            && let Some(pane) = self.pane(id)
                                        {
                                            let mut st = pane.state.lock();
                                            st.term.print(&format!(
                                                "\r\n[{} not resumed: its session is unknown and \
                                                 other panes ran it here]\r\n",
                                                d.name
                                            ));
                                            st.invalidate_ring();
                                        }
                                        None
                                    }
                                    _ => d.resume.clone(),
                                });
                            if let (Some(cmd), Some(pane)) = (resume, self.pane(id)) {
                                if !program_resume::shell_supports_job_resume(&shell_prog) {
                                    log::warn!(
                                        "pane {id}: skipping automatic agent resume (unsupported shell {shell_prog})"
                                    );
                                } else if let Ok(quoted) = cmd
                                    .iter()
                                    .map(|a| shell::try_quote_for_shell_strict(&shell_prog, a))
                                    .collect::<Result<Vec<_>, _>>()
                                {
                                    let line = quoted.join(" ");
                                    pane.state.lock().pending_input = Some((
                                        Instant::now() + Duration::from_millis(2500),
                                        format!("{line}\r").into_bytes(),
                                    ));
                                } else {
                                    log::warn!(
                                        "pane {id}: agent resume command contains unsafe control or format characters"
                                    );
                                }
                            }
                        }
                        created_pane = Some((id, false));
                    }
                    Err(e) => log::warn!("failed to restore pane {}: {e}", p.id),
                }
            }

            if let Some((id, was_resumed)) = created_pane
                && let Some(pane) = self.pane(id)
            {
                if let Some(mut info) = restored_info {
                    info.chosen = was_resumed;
                    pane.state.lock().resume.set_restored_record(info);
                }
                if persist_key_state == PersistKeyState::Ready
                    && let (Some(pstore), Some(handle)) =
                        (persistent_store.as_ref(), p.sealed_scrollback.as_ref())
                {
                    // Unseal off `pane.state.lock()` so decryption/gzip/Keychain never block pane state.
                    match pstore.unseal_persistent_at(handle, p.id, now_secs, persist_ttl) {
                        Ok(plaintext) => {
                            let restore_err = {
                                let mut st = pane.state.lock();
                                match st.term.restore_scrollback(&plaintext) {
                                    Ok(()) => {
                                        st.invalidate_ring();
                                        st.compress_done = false;
                                        st.compress_activity = st.term.compression_activity();
                                        st.persisted_scrollback = Some(PersistedScrollbackEntry {
                                            handle: handle.clone(),
                                            term_generation: st.term.generation(),
                                        });
                                        None
                                    }
                                    Err(err) => Some(err),
                                }
                            };
                            if let Some(err) = restore_err {
                                log::warn!(
                                    "pane {id}: corrupt restored scrollback ({}): {err}; starting with empty scrollback",
                                    handle.file_name
                                );
                                pstore.remove_persistent(&handle.file_name);
                            } else {
                                referenced_seals.insert(handle.file_name.clone());
                            }
                        }
                        Err(crate::sealfile::PersistentUnsealError::KeyLocked(e)) => {
                            log::warn!(
                                "pane {id}: persistent keyring locked while unsealing {}: {e}",
                                handle.file_name
                            );
                            persist_key_state = PersistKeyState::Locked;
                        }
                        Err(crate::sealfile::PersistentUnsealError::Expired) => {
                            log::info!(
                                "pane {id}: expired persistent scrollback {}; removing",
                                handle.file_name
                            );
                            pstore.remove_persistent(&handle.file_name);
                        }
                        Err(
                            e @ (crate::sealfile::PersistentUnsealError::CorruptedOrUntrusted(_)
                            | crate::sealfile::PersistentUnsealError::KeyUnavailable(_)),
                        ) => {
                            log::warn!(
                                "pane {id}: removing untrusted/unavailable persistent scrollback {}: {e}",
                                handle.file_name
                            );
                            pstore.remove_persistent(&handle.file_name);
                        }
                        Err(crate::sealfile::PersistentUnsealError::NotFound) => {
                            log::debug!(
                                "pane {id}: persistent scrollback file {} not found",
                                handle.file_name
                            );
                        }
                    }
                }
            }
        }
        if persist_key_state == PersistKeyState::Ready
            && let Some(ref pstore) = persistent_store
            && let Err(e) = pstore.sweep_persistent_at(&referenced_seals, now_secs, persist_ttl)
        {
            log::warn!("failed to sweep persistent scrollback directory: {e}");
        }
        self.next_pane
            .fetch_max(snap.next_pane_id, Ordering::Relaxed);
        let rev = if snap.layout.is_some() {
            next_layout_epoch_rev()
        } else {
            0
        };
        *self.layout.lock() = LayoutStore {
            json: snap.layout,
            rev,
        };
        self.loading.store(false, Ordering::Relaxed);
        if restored > 0 {
            self.restored.store(true, Ordering::Relaxed);
            log::info!("restored {restored} panes from snapshot");
        }
    }

    /// Starts the `[[commands]]` entry `name` for `pane`. Its failure shows as a notification
    /// in that pane, since nothing else would tell the user who picked it.
    pub(super) fn run_command(
        self: &Arc<Self>,
        name: &str,
        pane: Option<PaneId>,
    ) -> Result<Response, String> {
        let command = self
            .config
            .read()
            .command(name)
            .cloned()
            .ok_or_else(|| format!("no command named {name:?} in the config"))?;
        let info = pane
            .and_then(|id| self.pane(id))
            .map(|p| p.state.lock().info.clone());
        let daemon = Arc::downgrade(self);
        let title = command.name.clone();
        user_exec::start(
            user_exec::Launch {
                argv: &command.exec,
                cwd: info.as_ref().and_then(|i| i.cwd.as_deref()),
                env: self.user_exec_env(info.as_ref(), None),
                stdin: None,
            },
            move |error| {
                log::warn!("command {title:?} failed: {error}");
                if let (Some(daemon), Some(pane)) = (daemon.upgrade(), pane) {
                    daemon.broadcast(
                        Event::Notify {
                            pane,
                            title: format!("{title} failed"),
                            body: error,
                            permission: None,
                            sound: None,
                        },
                        true,
                    );
                }
            },
        )
        .map_err(|e| format!("cannot run {:?}: {e}", command.exec[0]))?;
        Ok(Response::Ok)
    }

    /// Runs the `[[on]]` hooks for `event` in the pane `info` describes, with `payload` (see
    /// `emit`) on their stdin. A finished command's `duration_secs` is checked against
    /// `min_secs`, which other events ignore.
    pub(super) fn run_hooks(&self, event: HookEvent, info: &PaneInfo, payload: &serde_json::Value) {
        let secs = payload
            .get("duration_secs")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0);
        let hooks: Vec<EventHook> = self
            .config
            .read()
            .hooks(event)
            .filter(|h| event != HookEvent::CommandFinished || secs >= h.min_secs)
            .cloned()
            .collect();
        if hooks.is_empty() {
            return;
        }
        let mut stdin = payload.to_string().into_bytes();
        stdin.push(b'\n');
        let env = self.user_exec_env(Some(info), Some(event));
        let cwd = info.cwd.clone();
        // Callers hold the pane's lock: starting a login shell is not for under it.
        if let Err(e) = self.hook_pool.try_submit(move || {
            for hook in hooks {
                let label = format!("[[on]] {} {:?}", hook.event, hook.exec[0]);
                let started = user_exec::start(
                    user_exec::Launch {
                        argv: &hook.exec,
                        cwd: cwd.as_deref(),
                        env: env.clone(),
                        stdin: Some(stdin.clone()),
                    },
                    {
                        let label = label.clone();
                        move |error| log::warn!("{label} failed: {error}")
                    },
                );
                if let Err(e) = started {
                    log::warn!("{label} did not start: {e}");
                }
            }
        }) {
            log::warn!("skipping hooks for {}: {e}", event.name());
        }
    }

    /// What a user command learns from its environment: the pane, how to reach this daemon,
    /// and for a hook its event.
    pub(super) fn user_exec_env(
        &self,
        info: Option<&PaneInfo>,
        event: Option<HookEvent>,
    ) -> Vec<(String, String)> {
        let mut env = vec![(
            thurm_proto::ENV_SOCKET.to_owned(),
            self.socket.display().to_string(),
        )];
        if let Some(i) = info {
            env.push((thurm_proto::ENV_PANE_ID.to_owned(), i.id.to_string()));
        }
        if let Some(e) = event {
            env.push(("THURM_EVENT".to_owned(), e.name().to_owned()));
        }
        env
    }
}

/// Writes `data` to a new file in `dir` (0700, created if needed) named after `name`'s
/// extension, readable by the owner only.
/// Deletes the files in `dir` older than `age` (pasted and dropped files are referred to by
/// path for a moment, then never again).
pub(super) fn prune_old_files(dir: &Path, age: Duration) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for e in entries.flatten() {
        let old = e
            .metadata()
            .ok()
            .filter(|m| m.is_file())
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|elapsed| elapsed > age);
        if old {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

pub(super) fn dir_regular_bytes(dir: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    entries
        .flatten()
        .filter_map(|e| std::fs::symlink_metadata(e.path()).ok())
        .filter(|m| m.file_type().is_file())
        .map(|m| m.len())
        .sum()
}

pub(super) fn write_temp_file(dir: &Path, name: &str, data: &[u8]) -> std::io::Result<PathBuf> {
    write_temp_file_with_caps(dir, name, data, MAX_TEMP_FILE_BYTES, MAX_TEMP_DIR_BYTES)
}

pub(super) fn write_temp_file_with_caps(
    dir: &Path,
    name: &str,
    data: &[u8],
    max_file_bytes: usize,
    max_dir_bytes: u64,
) -> std::io::Result<PathBuf> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    if data.len() > max_file_bytes {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("temp file exceeds {max_file_bytes} bytes"),
        ));
    }
    if let Some(parent) = dir.parent() {
        std::fs::create_dir_all(parent)?;
    }
    thurm_config::ensure_private_dir(dir)?;
    prune_old_files(dir, Duration::from_secs(24 * 60 * 60));
    let dir_bytes = dir_regular_bytes(dir);
    if dir_bytes.saturating_add(data.len() as u64) > max_dir_bytes {
        return Err(std::io::Error::other(format!(
            "temp directory exceeds {max_dir_bytes} bytes"
        )));
    }
    let ext: String = Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("bin")
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .take(8)
        .collect();
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or_default();
    for n in 0..100u32 {
        let filename = if ext.is_empty() {
            format!("paste-{stamp}-{n}")
        } else {
            format!("paste-{stamp}-{n}.{ext}")
        };
        let path = dir.join(filename);
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&path)
        {
            Ok(mut f) => {
                f.write_all(data)?;
                return Ok(path);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(std::io::Error::other("no free file name"))
}

fn is_valid_persisted_entry(
    entry: &PersistedScrollbackEntry,
    term_gen: u64,
    now_secs: u64,
    ttl_secs: u64,
) -> bool {
    if entry.term_generation != term_gen || now_secs == 0 || ttl_secs == 0 {
        return false;
    }
    if entry.handle.created_at > now_secs.saturating_add(300) {
        return false;
    }
    let effective_deadline = entry
        .handle
        .expires_at
        .min(entry.handle.created_at.saturating_add(ttl_secs));
    now_secs < effective_deadline
}
