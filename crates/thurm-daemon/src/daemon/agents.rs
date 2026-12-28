//! Agent detection, AI workers, program status syncing, notifications, and transcript streaming.

use super::*;

pub(super) fn push_notice_kind(state: NoticeState) -> Option<crate::push::NoticeKind> {
    match state {
        NoticeState::Blocked => Some(crate::push::NoticeKind::Permission),
        NoticeState::Waiting => Some(crate::push::NoticeKind::NeedsInput),
        NoticeState::Finished => Some(crate::push::NoticeKind::Done),
        NoticeState::Failed => Some(crate::push::NoticeKind::Error),
        NoticeState::Working | NoticeState::Idle => None,
    }
}

/// Updates a pane's recorded `cwd`, clearing stale `git` metadata and probe state whenever the
/// directory actually changes so `PaneInfo.git` can never pair repo A's root with repo B's `cwd`.
pub(super) fn update_pane_cwd(st: &mut PaneState, next: String) -> bool {
    if st.info.cwd.as_deref() == Some(next.as_str()) {
        return false;
    }
    st.info.cwd = Some(next);
    st.info.git = None;
    st.git_probe = None;
    true
}

const GIT_PROBE_DEDUP_TTL: Duration = Duration::from_millis(1500);
const GIT_PROBE_CACHE_MAX: usize = 128;

struct GitProbeCache {
    entries: HashMap<String, (Instant, thurm_proto::GitInfo)>,
}

impl GitProbeCache {
    fn new() -> Self {
        Self {
            entries: HashMap::new(),
        }
    }

    fn get_or_probe<K: Into<crate::git::WorktreeCacheKey>>(
        &mut self,
        cwd: &str,
        mut now: impl FnMut() -> Instant,
        resolve_root: impl FnOnce(&str) -> K,
        probe_cwd: impl FnOnce(&str) -> Option<thurm_proto::GitInfo>,
    ) -> Option<thurm_proto::GitInfo> {
        let root = match resolve_root(cwd).into() {
            crate::git::WorktreeCacheKey::NotInRepo => return None,
            crate::git::WorktreeCacheKey::BypassCache => return probe_cwd(cwd),
            crate::git::WorktreeCacheKey::Key(key) => key,
        };
        let started = now();
        if let Some((at, info)) = self.entries.get(&root)
            && started.saturating_duration_since(*at) < GIT_PROBE_DEDUP_TTL
        {
            return Some(info.clone());
        }
        let Some(info) = probe_cwd(cwd) else {
            // Do not cache negative results: a newly opened pane after `git init` must
            // discover the repository on its first probe instead of waiting 30 s.
            self.entries.remove(&root);
            return None;
        };
        let finished = now();
        if self.entries.len() >= GIT_PROBE_CACHE_MAX && !self.entries.contains_key(&root) {
            self.entries.retain(|_, (at, _)| {
                finished.saturating_duration_since(*at) < GIT_PROBE_DEDUP_TTL
            });
            if self.entries.len() >= GIT_PROBE_CACHE_MAX
                && let Some(oldest_key) = self
                    .entries
                    .iter()
                    .min_by_key(|(_, (at, _))| *at)
                    .map(|(k, _)| k.clone())
            {
                self.entries.remove(&oldest_key);
            }
        }
        self.entries.insert(root, (finished, info.clone()));
        Some(info)
    }
}

impl Daemon {
    /// Runs the git probes requested by the monitor, one at a time, deduplicating bursts of
    /// probes for the same worktree across panes within a short TTL window.
    pub fn git_worker(self: Arc<Self>) {
        let mut cache = GitProbeCache::new();
        loop {
            if self.shutdown.load(Ordering::Acquire) || self.shutting_down.load(Ordering::Acquire) {
                break;
            }
            let (id, cwd) = crossbeam_channel::select! {
                recv(self.git_shutdown_rx) -> _ => break,
                recv(self.git_rx) -> msg => match msg {
                    Ok(item) => item,
                    Err(_) => break,
                },
            };
            if self.shutdown.load(Ordering::Acquire) || self.shutting_down.load(Ordering::Acquire) {
                break;
            }
            let Some(pane) = self.pane(id) else { continue };
            {
                let mut st = pane.state.lock();
                if st.is_hidden() {
                    continue;
                }
                if st.info.cwd.as_deref() != Some(cwd.as_str()) {
                    st.git_pending = false;
                    st.git_probe = None;
                    if let Some(current_cwd) = st.info.cwd.clone()
                        && self.git_tx.try_send((id, current_cwd.clone())).is_ok()
                    {
                        st.git_pending = true;
                        st.git_probe = Some((Instant::now(), current_cwd));
                    }
                    continue;
                }
            }
            let info = cache.get_or_probe(
                &cwd,
                Instant::now,
                crate::git::worktree_cache_key,
                crate::git::probe,
            );
            let mut st = pane.state.lock();
            if st.is_hidden() {
                continue;
            }
            st.git_pending = false;
            if st.info.cwd.as_deref() != Some(cwd.as_str()) {
                st.git_probe = None;
                if let Some(current_cwd) = st.info.cwd.clone()
                    && self.git_tx.try_send((id, current_cwd.clone())).is_ok()
                {
                    st.git_pending = true;
                    st.git_probe = Some((Instant::now(), current_cwd));
                }
                continue;
            }
            if st.info.git != info {
                st.info.git = info;
                self.broadcast_pane_info(&mut st, false);
            }
        }
    }

    /// Asks the on-device model what the monitor queued, one question at a time.
    pub fn ai_worker(self: Arc<Self>) {
        while let Ok(job) = self.ai_rx.recv() {
            match job {
                AiJob::Title {
                    pane,
                    agent,
                    prompt,
                    screen,
                } => {
                    let topic = self
                        .ai
                        .ask(&ai::title(&agent, prompt.as_deref(), &screen))
                        .ok()
                        .and_then(|t| ai::clean_title(&t));
                    self.update_agent(pane, |st| {
                        st.agent.set_ai_topic(topic);
                        Vec::new()
                    });
                }
                AiJob::Status {
                    pane,
                    hash,
                    agent,
                    screen,
                } => {
                    let waiting = self
                        .ai
                        .ask(&ai::status(&agent, &screen))
                        .is_ok_and(|a| a.trim() == ai::WAITING);
                    // The next monitor tick uses the answer.
                    if let Some(p) = self.pane(pane) {
                        p.state.lock().agent.set_ai_waiting(hash, waiting);
                    }
                }
                AiJob::Detail {
                    pane,
                    episode,
                    done,
                    agent,
                    hint,
                    screen,
                    notify,
                    sound,
                    push_kind,
                    escalated,
                    policy_rule,
                } => {
                    let ask = if done {
                        ai::summary(&agent, &screen)
                    } else {
                        ai::attention(&agent, hint.as_deref(), &screen)
                    };
                    let detail = self.ai.ask(&ask).ok().and_then(|t| ai::clean_detail(&t));
                    self.update_agent(pane, |st| {
                        let current =
                            st.agent.episode() == episode && !st.agent.is_policy_pending();
                        let permission = st.agent.permission_prompt().filter(|_| !done);
                        // Verbatim permission request comes strictly from the agent hook, never
                        // from the model's paraphrase (`detail`).
                        let request = permission.and_then(|_| st.agent.permission_request());
                        let escalated = permission.is_some()
                            && (escalated || st.agent.is_permission_escalated());
                        let policy_rule = permission
                            .and_then(|_| policy_rule.or_else(|| st.agent.permission_policy_rule()));
                        if let Some(d) = &detail {
                            st.agent.set_ai_detail(episode, d.clone());
                        }
                        // The user already answered (or the agent moved on): old news.
                        if !current {
                            return Vec::new();
                        }
                        let (title, body) = notify;
                        let body = match (&detail, done) {
                            (Some(d), true) => format!("{d} ({body})"),
                            (Some(d), false) => d.clone(),
                            (None, _) => body,
                        };
                        let event = if escalated || policy_rule.is_some() {
                            Event::NotifyPromptV2 {
                                pane,
                                title,
                                body,
                                permission,
                                sound: Some(sound.clone()),
                                request,
                                escalated,
                                policy_rule,
                            }
                        } else {
                            Event::NotifyPrompt {
                                pane,
                                title,
                                body,
                                permission,
                                sound: Some(sound.clone()),
                                request,
                            }
                        };
                        vec![Outgoing {
                            event,
                            push_kind,
                            shell_title: None,
                            pane_uid: None,
                            escalated,
                        }]
                    });
                }
            }
        }
    }

    /// The pane's program status records are now `records` (OSC 7501, an exit, an
    /// acknowledgement): re-derive its progress and agent state from them. Returns the
    /// notifications to send; the caller sends the pane's info.
    pub(super) fn sync_programs(
        &self,
        pane: PaneId,
        st: &mut PaneState,
        records: Vec<ProgramRecord>,
    ) -> Vec<Outgoing> {
        let before = st.info.agent.clone();
        let before_notice = st.agent.notice_state_for(before.as_ref());
        let agent_changed = self.apply_programs(st, records);
        let after_notice = st.agent.notice_state_for(st.info.agent.as_ref());
        if !agent_changed && before_notice == after_notice {
            return Vec::new();
        }
        let mut events = self.agent_notifications_with_notice(
            pane,
            st,
            before.as_ref(),
            before_notice,
            st.info.agent.as_ref(),
            after_notice,
        );
        // A program can change its status as fast as it writes.
        let now = Instant::now();
        st.program_alerts
            .retain(|t| now.duration_since(*t) < PROGRAM_ALERT_WINDOW);
        events.retain(|ev| {
            if !matches!(
                ev.event,
                Event::Notify { .. }
                    | Event::NotifyPrompt { .. }
                    | Event::NotifyPromptV2 { .. }
            ) {
                return true;
            }
            if st.program_alerts.len() >= PROGRAM_ALERTS {
                return false;
            }
            st.program_alerts.push(now);
            true
        });
        events
    }

    /// Like [`Daemon::sync_programs`], without notifications. Returns whether the agent state
    /// changed.
    pub(super) fn apply_programs(&self, st: &mut PaneState, records: Vec<ProgramRecord>) -> bool {
        // Reports are snapshots. A named task can expose an old root or
        // outlive its writer. Acknowledging a result only changes its seen bit.
        let root = records.iter().find(|r| r.id.is_empty());
        let fresh_root = root.is_some_and(|r| !r.seen && !st.info.programs.contains(r));
        if root.is_none() {
            st.agent.program_root_pgrp = None;
        } else if fresh_root {
            st.agent.program_root_pgrp = st.programs_pgrp;
        }
        st.agent
            .resolve_codex_preview(st.agent.program_root_pgrp, &records);
        st.info.programs = records;
        st.info.progress = st
            .osc_progress
            .or_else(|| crate::agents::program::progress(&st.info.programs));
        st.agent
            .set_programs(&st.info.programs, &self.agent_defs.read());
        st.agent.check_prompt_program(st.programs_pgrp, fresh_root);
        let Some(new) = st.agent.refresh() else {
            return false;
        };
        st.info.agent = new;
        st.info.title = pane_title(st, st.info.foreground.as_ref());
        true
    }

    /// The user is back at the pane: what programs reported having finished is no longer news.
    pub(super) fn acknowledge_programs(&self, pane: PaneId, st: &mut PaneState) {
        if st.term.acknowledge_program_status() {
            let records = st.term.program_status();
            let events = self.sync_programs(pane, st, records);
            self.broadcast_pane_info(st, false);
            for ev in events {
                self.broadcast_outgoing(ev, true);
            }
        }
    }

    /// Applies `f` to a pane's state, then re-derives its agent state and title and tells
    /// clients when they changed.
    pub(super) fn update_agent(
        &self,
        pane: PaneId,
        f: impl FnOnce(&mut PaneState) -> Vec<Outgoing>,
    ) {
        let Some(p) = self.pane(pane) else { return };
        let mut st = p.state.lock();
        if st.is_hidden() {
            return;
        }
        self.flush_pending_meta(&p, &mut st);
        let events = f(&mut st);
        if let Some(new) = st.agent.refresh() {
            st.info.agent = new;
            st.info.title = pane_title(&st, st.info.foreground.as_ref());
            self.broadcast_pane_info(&mut st, false);
        }
        for ev in events {
            self.broadcast_outgoing(ev, true);
        }
        self.state_notify.notify();
    }

    /// Runs `act` on `pane`'s agent state after checking authorization and preconditions
    /// (`check`), waking a parked pane only if `check` succeeds and retrying cleanly if state
    /// changed across the wake.
    pub(super) fn update_awake_agent(
        &self,
        client_id: u64,
        pane: PaneId,
        mut check: impl FnMut(&PaneState) -> Result<(), String>,
        mut act: impl FnMut(&Arc<Pane>, &mut PaneState) -> Result<Vec<Outgoing>, String>,
    ) -> Result<(), String> {
        loop {
            let p = self
                .pane(pane)
                .ok_or_else(|| format!("no such pane: {pane}"))?;
            {
                let mut st = p.state.lock();
                if st.is_hidden() {
                    return Err(format!("no such pane: {pane}"));
                }
                self.flush_pending_meta(&p, &mut st);
                if st
                    .terminal_attachment
                    .is_some_and(|(owner, _)| owner != client_id)
                {
                    return Err("pane input belongs to an attached terminal".into());
                }
                check(&st)?;
                if !matches!(st.suspend, suspend::SuspendState::Suspended(_)) {
                    st.cancel_suspending();
                    st.note_activity();
                    let events = act(&p, &mut st)?;
                    if let Some(new) = st.agent.refresh() {
                        st.info.agent = new;
                        st.info.title = pane_title(&st, st.info.foreground.as_ref());
                        self.broadcast_pane_info(&mut st, false);
                    }
                    for ev in events {
                        self.broadcast_outgoing(ev, true);
                    }
                    self.state_notify.notify();
                    return Ok(());
                }
            }
            self.wake_pane(&p);
        }
    }

    /// Queues what the model should look at for the pane's agent (see `AgentTracker::ai_wants`).
    pub(super) fn queue_ai(
        &self,
        pane: PaneId,
        st: &mut PaneState,
        cfg: &thurm_config::AiConfig,
        screen: &str,
    ) {
        let Some(agent) = st.agent.state().map(|a| a.name.clone()) else {
            return;
        };
        if st.pty.password_mode()
            || st.info.password_input
            || st.term.has_concealed_cells()
            || thurm_term::redact::looks_like_password_prompt(screen)
            || self.ai.unavailable().is_some()
        {
            return;
        }
        let tail = crate::agents::tail(screen, 20);
        let title = st.term.title().map(str::to_owned);
        let cwd = st.info.cwd.clone();
        for want in st.agent.ai_wants(
            cfg.titles(),
            cfg.status(),
            &tail,
            title.as_deref(),
            cwd.as_deref(),
        ) {
            let job = match want {
                AiWant::Title { prompt } => AiJob::Title {
                    pane,
                    agent: agent.clone(),
                    prompt,
                    screen: crate::agents::tail(screen, AI_SCREEN_LINES),
                },
                AiWant::Status { hash } => AiJob::Status {
                    pane,
                    hash,
                    agent: agent.clone(),
                    screen: tail.clone(),
                },
            };
            if self.ai_tx.try_send(job).is_err() {
                log::debug!("pane {pane}: model queue full");
                // Asked again after the next turn.
                st.agent.set_ai_topic(None);
            }
        }
    }

    pub(super) fn explain(&self, pane: PaneId) -> Result<String, String> {
        if !self.config.read().ai.explain() {
            return Err(
                "explaining needs an AI backend: set `enabled = true` under [ai] \
                 in the config (`thurm set ai.enabled true`)"
                    .into(),
            );
        }
        enum ExplainPrep {
            Suppressed,
            NoCommand,
            Ready { output: String, exit: Option<i32> },
        }
        let prep = self.with_awake_pane(pane, |_, st| {
            if st.pty.password_mode() || st.info.password_input || st.term.has_concealed_cells() {
                return ExplainPrep::Suppressed;
            }
            let screen = st.term.screen_text();
            if thurm_term::redact::looks_like_password_prompt(&screen) {
                return ExplainPrep::Suppressed;
            }
            let Some(output) = st.term.last_command(150) else {
                return ExplainPrep::NoCommand;
            };
            if thurm_term::redact::looks_like_password_prompt(&output) {
                return ExplainPrep::Suppressed;
            }
            ExplainPrep::Ready {
                output,
                exit: st.info.last_exit_status,
            }
        })?;
        let (output, exit) = match prep {
            ExplainPrep::Suppressed => {
                return Err(
                    "cannot send terminal output to AI while a password or concealed prompt is active"
                        .into(),
                );
            }
            ExplainPrep::NoCommand => {
                return Err(
                    "no finished command to explain (shell integration marks where commands start)"
                        .into(),
                );
            }
            ExplainPrep::Ready { output, exit } => (output, exit),
        };
        let text = self.ai.ask(&ai::explain(&output, exit))?;
        Ok(text.trim().to_owned())
    }

    pub(super) fn schedule_transcript_poll(
        self: &Arc<Self>,
        pane: &Arc<Pane>,
        generation: u64,
        mut reader: crate::transcript::TitleReader,
    ) {
        if pane
            .transcript_poll_queued
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        struct Reset<'a>(&'a AtomicBool);
        impl Drop for Reset<'_> {
            fn drop(&mut self) {
                self.0.store(false, Ordering::Release);
            }
        }
        let weak = Arc::downgrade(self);
        let pane_ref = Arc::clone(pane);
        if self
            .agent_stream_pool
            .try_submit(move || {
                let _reset = Reset(&pane_ref.transcript_poll_queued);
                reader.poll();
                let Some(d) = weak.upgrade() else { return };
                if d.shutting_down.load(Ordering::Acquire) || d.shutdown.load(Ordering::Acquire) {
                    return;
                }
                let mut st = pane_ref.state.lock();
                if st.is_hidden() || !st.info.alive {
                    return;
                }
                let before = st.info.agent.clone();
                st.agent.apply_polled_transcript(generation, reader, false);
                if let Some(new) = st.agent.refresh() {
                    let events = if st.agent.is_policy_pending() {
                        Vec::new()
                    } else {
                        d.agent_notifications(pane_ref.id, &st, before.as_ref(), new.as_ref())
                    };
                    st.info.agent = new;
                    st.info.title = pane_title(&st, st.info.foreground.as_ref());
                    d.broadcast_pane_info(&mut st, false);
                    for ev in events {
                        d.broadcast_outgoing(ev, true);
                    }
                    d.state_notify.notify();
                }
            })
            .is_err()
        {
            pane.transcript_poll_queued.store(false, Ordering::Release);
        }
    }

    /// Maximum consecutive inline delta re-parses before yielding the worker back to the pool.
    const MAX_INLINE_DELTA_PASSES: usize = 4;

    pub(super) fn schedule_agent_stream_delta(self: &Arc<Self>, pane: &Arc<Pane>) {
        pane.agent_stream_dirty.store(true, Ordering::SeqCst);
        if pane
            .agent_stream_queued
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return;
        }
        struct Reset<'a> {
            flag: &'a AtomicBool,
            armed: bool,
        }
        impl Drop for Reset<'_> {
            fn drop(&mut self) {
                if self.armed {
                    self.flag.store(false, Ordering::SeqCst);
                }
            }
        }
        let weak = Arc::downgrade(self);
        let pane_ref = Arc::clone(pane);
        if self
            .agent_stream_pool
            .try_submit(move || {
                let mut reset = Reset {
                    flag: &pane_ref.agent_stream_queued,
                    armed: true,
                };
                let mut passes = 0usize;
                loop {
                    pane_ref.agent_stream_dirty.store(false, Ordering::SeqCst);
                    let Some(d) = weak.upgrade() else { return };
                    if d.shutting_down.load(Ordering::Acquire) || d.shutdown.load(Ordering::Acquire)
                    {
                        return;
                    }
                    if matches!(
                        d.push_agent_stream_delta(&pane_ref, true),
                        PushDeltaOutcome::Busy
                    ) {
                        // Do not park a shared worker behind a slow snapshot/page parse. Hand
                        // catch-up back to the lock holder on unlock, retrying once non-blockingly
                        // to close the release race.
                        pane_ref.agent_stream_deferred.store(true, Ordering::SeqCst);
                        if matches!(
                            d.push_agent_stream_delta(&pane_ref, true),
                            PushDeltaOutcome::Busy
                        ) {
                            #[cfg(test)]
                            {
                                let hook = d.test_before_busy_handoff_release_hook.lock().clone();
                                if let Some(h) = hook {
                                    h(pane_ref.id);
                                }
                            }
                            // Release `agent_stream_queued` BEFORE rechecking deferred/dirty so a
                            // lock holder that already drained `agent_stream_deferred` while we
                            // still owned `queued` cannot drop its catch-up wake.
                            reset.armed = false;
                            pane_ref.agent_stream_queued.store(false, Ordering::SeqCst);
                            if !pane_ref.agent_stream_deferred.load(Ordering::SeqCst)
                                || pane_ref.agent_stream_dirty.load(Ordering::SeqCst)
                            {
                                d.schedule_agent_stream_delta(&pane_ref);
                            }
                            return;
                        }
                        pane_ref.agent_stream_deferred.store(false, Ordering::SeqCst);
                    }
                    passes += 1;
                    if pane_ref.agent_stream_dirty.load(Ordering::SeqCst) {
                        if passes < Self::MAX_INLINE_DELTA_PASSES {
                            continue;
                        }
                        // Yield worker back to the pool tail so other panes and title polls run.
                        reset.armed = false;
                        pane_ref.agent_stream_queued.store(false, Ordering::SeqCst);
                        d.schedule_agent_stream_delta(&pane_ref);
                        return;
                    }
                    reset.armed = false;
                    pane_ref.agent_stream_queued.store(false, Ordering::SeqCst);
                    if pane_ref.agent_stream_dirty.load(Ordering::SeqCst)
                        && pane_ref
                            .agent_stream_queued
                            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                            .is_ok()
                    {
                        reset.armed = true;
                        if passes >= Self::MAX_INLINE_DELTA_PASSES {
                            reset.armed = false;
                            pane_ref.agent_stream_queued.store(false, Ordering::SeqCst);
                            d.schedule_agent_stream_delta(&pane_ref);
                            return;
                        }
                        continue;
                    }
                    return;
                }
            })
            .is_err()
        {
            pane.agent_stream_queued.store(false, Ordering::SeqCst);
        }
    }

    /// Re-schedule a delta parse if a background worker deferred because `pane.agent_stream` was
    /// busy while we held it. Must be called AFTER releasing `pane.agent_stream`.
    pub(super) fn drain_deferred_agent_stream(self: &Arc<Self>, pane: &Arc<Pane>) {
        if pane.agent_stream_deferred.swap(false, Ordering::SeqCst) {
            self.schedule_agent_stream_delta(pane);
        }
    }

    /// Offload transcript path discovery and watch reconciliation after `AgentPrompt` so the
    /// client request thread returns `PromptTicket` immediately without spending its deadline on
    /// filesystem lookups.
    pub(super) fn schedule_prompt_transcript_discovery(self: &Arc<Self>, pane: &Arc<Pane>) {
        let weak = Arc::downgrade(self);
        let pane_ref = Arc::clone(pane);
        let _ = self.agent_stream_pool.try_submit(move || {
            let Some(d) = weak.upgrade() else { return };
            if d.shutting_down.load(Ordering::Acquire) || d.shutdown.load(Ordering::Acquire) {
                return;
            }
            #[cfg(test)]
            {
                let hook = d.test_prompt_discovery_hook.lock().clone();
                if let Some(h) = hook {
                    h(pane_ref.id);
                }
            }
            let resolved = d.resolve_pane_transcript_with_watch(&pane_ref);
            let has_subs =
                d.reconcile_transcript_watch(&pane_ref, resolved.watch_spec, WatchAdmitMode::Explicit);
            if has_subs {
                d.schedule_agent_stream_delta(&pane_ref);
            }
        });
    }

    /// Invoked by [`crate::transcript_watch::TranscriptWatcher`] on a filesystem event for `pane_id`.
    /// Never acquires `pane.state` while registering/removing watches or scheduling deltas.
    pub(super) fn on_transcript_watch_event(self: &Arc<Self>, pane_id: PaneId) {
        if self.shutting_down.load(Ordering::Acquire) || self.shutdown.load(Ordering::Acquire) {
            return;
        }
        // If the pane is absent (closed or currently quarantined for undo), return quietly:
        // close, exit, and quarantine already issue revisioned unwatch commands, and a quarantined
        // pane must remain watchable if restored via `undo_close`.
        let Some(pane) = self.pane(pane_id) else {
            return;
        };
        self.schedule_agent_stream_delta(&pane);
    }

    /// Synchronize the OS transcript watch for `pane` strictly outside `pane.state` using the
    /// pane's [`crate::transcript_watch::WatchLifecycle`]. Removes any prior watch when the pane
    /// is inactive OR when `spec` is `None` (transcript source disappeared). Returns whether
    /// `pane` has active `agent_subscribers`.
    pub(super) fn reconcile_transcript_watch(
        &self,
        pane: &Arc<Pane>,
        spec: Option<crate::transcript_watch::WatchSpec>,
        mode: WatchAdmitMode,
    ) -> bool {
        let (want_watch, has_subs, token) = {
            let st = pane.state.lock();
            let alive = !st.is_hidden() && st.info.alive;
            let has_subs = alive && !st.agent_subscribers.is_empty();
            let want_watch = alive
                && (!st.agent_subscribers.is_empty() || st.pending_agent_subscribes > 0);
            let token = if want_watch {
                pane.watch_lifecycle.activate()
            } else {
                self.pty_wake_scheduler.cancel(pane.id);
                pane.watch_lifecycle.token()
            };
            (want_watch, has_subs, token)
        };
        self.apply_transcript_watch(pane.id, want_watch, spec, &token, mode);
        has_subs
    }

    fn apply_transcript_watch(
        &self,
        pane_id: PaneId,
        want_watch: bool,
        spec: Option<crate::transcript_watch::WatchSpec>,
        token: &crate::transcript_watch::WatchToken,
        mode: WatchAdmitMode,
    ) {
        if want_watch && let Some(watch_spec) = spec {
            match mode {
                WatchAdmitMode::Explicit => {
                    self.transcript_watcher.watch(pane_id, watch_spec, token);
                }
                WatchAdmitMode::Refresh => {
                    self.transcript_watcher
                        .watch_refresh(pane_id, watch_spec, token);
                }
            }
        } else {
            self.transcript_watcher.unwatch(pane_id, token);
        }
    }

    /// Run immediate foreground agent detection for `pane` without waiting for the 500 ms
    /// monitor tick. All process-table and filesystem probes (`behind_proxy`, `process_info`,
    /// `cwd`, report-owner liveness) run outside `pane.state`, and observations are revalidated
    /// against `terminal_pgrp` before updating state.
    pub(super) fn refresh_pane_agent_now(self: &Arc<Self>, pane: &Arc<Pane>) {
        let (detect, idle_after) = {
            let c = self.config.read();
            (
                c.agents.detect,
                Duration::from_millis(c.agents.idle_after_ms),
            )
        };
        let defs = self.agent_defs.read().clone();
        for _attempt in 0..2 {
            let (raw_pgrp, shell_pid, need_cwd, report_owner, before_fg_snapshot) = {
                let st = pane.state.lock();
                if st.is_hidden() || !st.info.alive {
                    return;
                }
                (
                    st.pty.terminal_pgrp(),
                    st.info.pid,
                    st.osc_cwd.is_none() || !st.shell_integration_seen,
                    st.agent.active_report_owner_probe(),
                    st.info.foreground.clone(),
                )
            };
            let fg_pgrp = raw_pgrp.map(procinfo::behind_proxy);
            let fg = fg_pgrp.and_then(procinfo::process_info);
            let probed_cwd = if need_cwd {
                shell_pid.and_then(procinfo::cwd)
            } else {
                None
            };
            let report_live = report_owner.map(|(pid, birth)| {
                let group = unsafe { libc::getpgid(pid as i32) };
                (
                    pid,
                    birth,
                    procinfo::process_birth(pid),
                    (group > 0).then_some(group as u32),
                )
            });

            #[cfg(test)]
            {
                let hook = self.test_before_agent_refresh_apply_hook.lock().clone();
                if let Some(h) = hook {
                    h(pane.id);
                }
            }

            let outcome = {
                let mut st = pane.state.lock();
                if st.is_hidden() || !st.info.alive {
                    return;
                }
                // Discard stale probe if the terminal foreground group or recorded foreground
                // process changed while we probed off-lock.
                if st.pty.terminal_pgrp() != raw_pgrp || st.info.foreground != before_fg_snapshot {
                    None
                } else {
                    self.flush_pending_meta(pane, &mut st);
                    let cwd_changed = if let Some(c) = probed_cwd
                        && (st.osc_cwd.is_none() || !st.shell_integration_seen)
                    {
                        update_pane_cwd(&mut st, c)
                    } else {
                        false
                    };
                    let before_agent = st.info.agent.clone();
                    let before_fg = st.info.foreground.clone();
                    let invalidated = report_live.is_some_and(|(pid, birth, live_birth, live_grp)| {
                        st.agent
                            .apply_report_owner_probe(pid, birth, live_birth, live_grp)
                    });
                    if invalidated {
                        st.info.agent = st.agent.state().cloned();
                    }
                    let mut events = Vec::new();
                    let mut agent_changed = false;
                    let policy_pending = st.agent.is_policy_pending();
                    let idle = st.term.last_output.elapsed();
                    let transcript_poll = if detect && !policy_pending {
                        let is_agent = fg
                            .as_ref()
                            .is_some_and(|p| defs.iter().any(|d| d.matches(&p.name, &p.argv)));
                        let screen = if is_agent || st.agent.state().is_some() {
                            st.term.screen_text()
                        } else {
                            String::new()
                        };
                        let tail = crate::agents::tail(&screen, 20);
                        let output_gen = st.term.output_generation();
                        let resize_gen = st.term.resize_generation();
                        let pane_st = &mut *st;
                        pane_st.agent.saw_title(pane_st.term.title());
                        let _ = pane_st.agent.confirm_permission_dialog_from_screen(
                            output_gen,
                            resize_gen,
                            &screen,
                        );
                        if let Some(new) = st.agent.update_without_transcript_io(
                            &defs,
                            fg.as_ref(),
                            &tail,
                            idle,
                            idle_after,
                        ) {
                            events.extend(self.agent_notifications(
                                pane.id,
                                &st,
                                before_agent.as_ref(),
                                new.as_ref(),
                            ));
                            st.info.agent = new;
                            agent_changed = true;
                        }
                        st.agent.snapshot_transcript_for_poll()
                    } else if !detect {
                        if let Some(new) = st.agent.update_report_foreground(fg.as_ref()) {
                            st.info.agent = new;
                            agent_changed = true;
                        }
                        None
                    } else {
                        None
                    };
                    st.info.foreground = fg;
                    let fg_changed = st.info.foreground != before_fg;
                    let any_changed = invalidated || agent_changed || fg_changed || cwd_changed;
                    if any_changed && !st.agent.is_policy_pending() {
                        st.info.title = pane_title(&st, st.info.foreground.as_ref());
                        self.broadcast_pane_info(&mut st, false);
                        for ev in events {
                            self.broadcast_outgoing(ev, true);
                        }
                    }
                    Some((transcript_poll, any_changed))
                }
            };
            if let Some((transcript_poll, should_notify)) = outcome {
                if should_notify {
                    self.state_notify.notify();
                }
                if let Some((generation, reader)) = transcript_poll {
                    self.schedule_transcript_poll(pane, generation, reader);
                }
                return;
            }
        }
    }

    /// Whether an agent going from `before` to `after` is news: it entered another state of the
    /// notification matrix, or showed a permission prompt it did not show before.
    #[cfg(test)]
    pub(super) fn is_agent_news(before: Option<&AgentState>, after: &AgentState) -> bool {
        let state = |a: &AgentState| NoticeState::of(a.status, a.permission.is_some(), None);
        Self::is_agent_news_for(
            before.map(state),
            before.and_then(|b| b.permission),
            state(after),
            after.permission,
        )
    }

    pub(super) fn is_agent_news_for(
        before_notice: Option<NoticeState>,
        before_permission: Option<u64>,
        after_notice: NoticeState,
        after_permission: Option<u64>,
    ) -> bool {
        let new_prompt = after_permission.is_some() && after_permission != before_permission;
        before_notice != Some(after_notice) || new_prompt
    }

    /// Notifications for an agent entering a state of the notification matrix
    /// (`[notifications.<state>]`): needs input, a permission prompt, a finished turn, a failure,
    /// or (if enabled) working or idle. With `ai.notifications` the model first says what the
    /// agent asks for or did (shown in the agent switcher too), and the notification waits for it.
    pub(super) fn agent_notifications(
        &self,
        pane: PaneId,
        st: &PaneState,
        before: Option<&AgentState>,
        after: Option<&AgentState>,
    ) -> Vec<Outgoing> {
        let before_notice = st.agent.notice_state_for(before);
        let after_notice = st.agent.notice_state_for(after);
        self.agent_notifications_with_notice(pane, st, before, before_notice, after, after_notice)
    }

    pub(super) fn agent_notifications_with_notice(
        &self,
        pane: PaneId,
        st: &PaneState,
        before: Option<&AgentState>,
        before_notice: Option<NoticeState>,
        after: Option<&AgentState>,
        after_notice: Option<NoticeState>,
    ) -> Vec<Outgoing> {
        if st.agent.is_policy_pending() || st.agent.is_permission_dialog_pending() {
            return Vec::new();
        }
        let (n, ai_cfg) = {
            let c = self.config.read();
            (c.notifications.clone(), c.ai.clone())
        };
        let Some(a) = after else {
            return Vec::new();
        };
        let state = after_notice
            .unwrap_or_else(|| NoticeState::of(a.status, a.permission.is_some(), None));
        if !Self::is_agent_news_for(
            before_notice,
            before.and_then(|b| b.permission),
            state,
            a.permission,
        ) {
            return Vec::new();
        }
        let mut info = st.info.clone();
        info.agent = Some(a.clone());
        self.emit(
            HookEvent::Agent(state).name(),
            Some(&info),
            serde_json::json!({}),
        );
        let notice = n.notice(state);
        if !n.enabled || !notice.notify {
            return Vec::new();
        }
        let done = matches!(state, NoticeState::Finished | NoticeState::Failed);
        let push_kind = push_notice_kind(state);
        let body = match state {
            NoticeState::Waiting | NoticeState::Blocked => a
                .message
                .clone()
                .unwrap_or_else(|| "is waiting for your input".into()),
            // A program says what it finished; a hooked turn says how long it took.
            NoticeState::Finished => match (&a.message, a.turn_ms) {
                (Some(m), _) if st.agent.program_reported() => m.clone(),
                (_, Some(ms)) => format!("finished after {}", crate::agents::human_duration(ms)),
                (_, None) => "finished".into(),
            },
            NoticeState::Failed => a.message.clone().unwrap_or_else(|| "failed".into()),
            NoticeState::Working => "is working".into(),
            NoticeState::Idle => "is idle".into(),
        };
        let notify = (a.name.clone(), body);
        let escalated = a.permission.is_some() && !done && st.agent.is_permission_escalated();
        let policy_rule = a
            .permission
            .filter(|_| !done)
            .and_then(|_| st.agent.permission_policy_rule());
        // A program that reports its status says itself what it wants or did.
        if ai_cfg.notifications()
            && (done || matches!(state, NoticeState::Waiting | NoticeState::Blocked))
            && !st.agent.program_reported()
            && !st.pty.password_mode()
            && !st.info.password_input
            && !st.term.has_concealed_cells()
            && self.ai.unavailable().is_none()
        {
            let full_screen = st.term.screen_text();
            if !thurm_term::redact::looks_like_password_prompt(&full_screen) {
                let job = AiJob::Detail {
                    pane,
                    episode: st.agent.episode(),
                    done,
                    agent: a.name.clone(),
                    hint: a.message.clone(),
                    screen: crate::agents::tail(&full_screen, AI_SCREEN_LINES),
                    notify: notify.clone(),
                    sound: notice.sound.clone(),
                    push_kind,
                    escalated,
                    policy_rule: policy_rule.clone(),
                };
                if self.ai_tx.try_send(job).is_ok() {
                    return Vec::new();
                }
            }
        }
        let permission = a.permission.filter(|_| !done);
        let request = permission.and_then(|_| st.agent.permission_request());
        let (title, body) = notify;
        let event = if escalated || policy_rule.is_some() {
            Event::NotifyPromptV2 {
                pane,
                title,
                body,
                permission,
                sound: Some(notice.sound.clone()),
                request,
                escalated,
                policy_rule,
            }
        } else {
            Event::NotifyPrompt {
                pane,
                title,
                body,
                permission,
                sound: Some(notice.sound.clone()),
                request,
            }
        };
        vec![Outgoing {
            event,
            push_kind,
            shell_title: None,
            pane_uid: None,
            escalated,
        }]
    }

    /// Publishes, lists or removes iOS builds. A publish tells the pane it came from, and its
    /// phones, like an agent that finished its turn there.
    pub(super) fn ios_builds_request(
        &self,
        req: thurm_proto::IosBuildsRequest,
    ) -> Result<thurm_proto::IosBuildList, String> {
        use thurm_proto::IosBuildsRequest as Req;
        let (ipa, app, pane) = match req {
            Req::List => return Ok(self.ios_builds.list()),
            Req::Remove { bundle_id } => return self.ios_builds.remove(&bundle_id),
            Req::Publish { ipa, app, pane } => (ipa, app, pane),
        };
        let list = self.ios_builds.publish(Path::new(&ipa), app)?;
        let notifications = self.config.read().notifications.clone();
        let notice = notifications.notice(NoticeState::Finished);
        let pane = pane.filter(|p| self.pane(*p).is_some());
        if let (Some(pane), Some(build)) = (pane, list.builds.first())
            && notifications.enabled
            && notice.notify
        {
            self.broadcast_outgoing(
                Outgoing {
                    event: Event::Notify {
                        pane,
                        title: format!("{} is ready to install", build.app.name),
                        body: build.app.note.clone().unwrap_or_default(),
                        permission: None,
                        sound: Some(notice.sound.clone()),
                    },
                    push_kind: push_notice_kind(NoticeState::Finished),
                    shell_title: None,
                    pane_uid: None,
                    escalated: false,
                },
                true,
            );
        }
        Ok(list)
    }

    /// Reset `pane`'s `AgentStream` into live ACP mode and broadcast reset deltas.
    #[allow(dead_code)]
    pub(crate) fn reset_acp_stream(
        &self,
        pane_id: PaneId,
        generation: u64,
        agent_kind: &str,
        session_id: Option<&str>,
    ) {
        let Some(pane) = self.pane(pane_id) else {
            return;
        };
        self.reset_acp_stream_for_pane(&pane, generation, agent_kind, session_id);
    }

    /// Reset a specific `Arc<Pane>`'s `AgentStream` into live ACP mode (startup installation).
    /// Works during undo quarantine.
    pub(crate) fn reset_acp_stream_for_pane(
        &self,
        pane: &Arc<Pane>,
        generation: u64,
        agent_kind: &str,
        session_id: Option<&str>,
    ) {
        let mut guard = pane.agent_stream.lock();
        let cached = guard.get_or_insert_with(|| CachedAgentStream {
            stream: crate::agent_stream::AgentStream::new(),
            last_used: Instant::now(),
            acp_live: true,
            acp_history: true,
            acp_generation: Some(generation),
        });
        cached.acp_live = true;
        cached.acp_history = true;
        cached.acp_generation = Some(generation);
        let (v1, v2) =
            cached
                .stream
                .reset_acp(pane.id, agent_kind.to_owned(), session_id.map(str::to_owned));
        cached.last_used = Instant::now();
        self.broadcast_agent_stream_delta(pane, v1, v2, None, true);
    }

    /// Reset a live ACP stream in place for a rewind belonging to `generation`.
    /// Returns `false` if the pane no longer has a live ACP stream owned by `generation`
    /// (for example, because the session was closed or replaced while the rewind was in flight).
    pub(crate) fn rewind_acp_stream_for_pane(
        &self,
        pane: &Arc<Pane>,
        generation: u64,
        agent_kind: &str,
        session_id: Option<&str>,
    ) -> bool {
        let mut guard = pane.agent_stream.lock();
        let Some(cached) = guard.as_mut() else {
            return false;
        };
        if !cached.acp_live || cached.acp_generation != Some(generation) {
            return false;
        }
        let (v1, v2) =
            cached
                .stream
                .reset_acp(pane.id, agent_kind.to_owned(), session_id.map(str::to_owned));
        cached.last_used = Instant::now();
        self.broadcast_agent_stream_delta(pane, v1, v2, None, true);
        true
    }

    /// Append a normalized ACP item to `pane`'s `AgentStream` and broadcast incremental deltas.
    /// Returns the assigned monotonic `seq` for correlating rewindable user turns.
    #[allow(dead_code)]
    pub(crate) fn push_acp_stream_item(
        &self,
        pane_id: PaneId,
        generation: u64,
        kind: thurm_proto::AgentItemKind,
        timestamp_ms: Option<u64>,
    ) -> Option<u64> {
        let pane = self.pane(pane_id)?;
        self.push_acp_stream_item_for_pane(&pane, generation, kind, timestamp_ms)
    }

    /// Append a normalized ACP item directly onto `pane` (preserved even during undo quarantine).
    /// Rejects late appends from generations that no longer own the live stream.
    pub(crate) fn push_acp_stream_item_for_pane(
        &self,
        pane: &Arc<Pane>,
        generation: u64,
        kind: thurm_proto::AgentItemKind,
        timestamp_ms: Option<u64>,
    ) -> Option<u64> {
        let mut guard = pane.agent_stream.lock();
        let cached = guard.as_mut()?;
        if !cached.acp_live || cached.acp_generation != Some(generation) {
            return None;
        }
        let (v1, v2) = cached.stream.push_acp_item(pane.id, kind, timestamp_ms);
        let seq = v2.items.first().map(|item| item.seq);
        cached.last_used = Instant::now();
        self.broadcast_agent_stream_delta(pane, v1, v2, None, true);
        seq
    }

    /// Mark a pane's cached ACP stream as no longer live so subsequent transcript syncs resume
    /// JSONL detection and the cache TTL sweep can reclaim it later while keeping `acp_history`
    /// set so Share guests remain excluded until the ACP items are evicted or replaced.
    /// Ignores teardown from generations that no longer own the stream.
    pub(crate) fn mark_acp_stream_closed(&self, pane: &Arc<Pane>, generation: u64) {
        let mut guard = pane.agent_stream.lock();
        if let Some(cached) = guard.as_mut()
            && cached.acp_generation == Some(generation)
        {
            cached.acp_live = false;
            cached.stream.exit_acp_mode();
            cached.last_used = Instant::now();
        }
    }

    /// Synchronize a cached stream with a non-ACP transcript source and update provenance.
    /// Clears `acp_history` when a closed ACP buffer is replaced by a non-ACP source so Share
    /// guests resume receiving JSONL resets, deltas, snapshots, and pages.
    pub(crate) fn sync_cached_agent_stream(
        &self,
        pane: PaneId,
        cached: &mut CachedAgentStream,
        source: Option<crate::agent_stream::TranscriptSource>,
        cwd: Option<&str>,
    ) -> (
        Option<(thurm_proto::AgentStreamDelta, thurm_proto::AgentStreamV2Delta)>,
        bool,
    ) {
        let has_non_acp_source = source.is_some();
        let deltas = cached.stream.sync_v1_v2(pane, source, cwd);
        if !cached.acp_live
            && cached.acp_history
            && has_non_acp_source
            && deltas.as_ref().is_some_and(|(_, v2)| v2.reset)
        {
            cached.acp_history = false;
            cached.acp_generation = None;
        }
        let is_acp = cached.acp_live
            || cached.acp_history
            || cached.stream.is_acp_mode()
            || self.acp.has_session(pane);
        (deltas, is_acp)
    }

    /// Update `pane`'s `AgentState` from a live ACP session and broadcast `PaneInfo`.
    #[allow(dead_code, clippy::too_many_arguments)]
    pub(crate) fn update_acp_pane_agent(
        &self,
        pane_id: PaneId,
        kind: &str,
        name: &str,
        status: thurm_proto::AgentStatus,
        session_id: Option<&str>,
        permission: Option<u64>,
        now_ms: u64,
    ) {
        let Some(pane) = self.pane(pane_id) else {
            return;
        };
        self.update_acp_pane_agent_for_pane(
            &pane, kind, name, status, session_id, permission, now_ms,
        );
    }

    /// Update `pane`'s `AgentState` directly (works during undo quarantine; skips broadcast when hidden).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn update_acp_pane_agent_for_pane(
        &self,
        pane: &Arc<Pane>,
        kind: &str,
        name: &str,
        status: thurm_proto::AgentStatus,
        session_id: Option<&str>,
        permission: Option<u64>,
        now_ms: u64,
    ) {
        let mut st = pane.state.lock();
        let prev = st.info.agent.as_ref();
        let turns = prev.map_or(0, |a| a.turns)
            + u32::from(
                matches!(status, thurm_proto::AgentStatus::Done)
                    && !matches!(prev.map(|a| a.status), Some(thurm_proto::AgentStatus::Done)),
            );
        st.info.agent = Some(thurm_proto::AgentState {
            updated_at_ms: Some(now_ms),
            status_since_ms: Some(now_ms),
            name: name.to_owned(),
            kind: kind.to_owned(),
            status,
            session_id: session_id
                .map(str::to_owned)
                .or_else(|| prev.and_then(|a| a.session_id.clone())),
            message: None,
            turn_ms: None,
            turns,
            hooked: true,
            topic: prev.and_then(|a| a.topic.clone()),
            permission,
        });
        if !st.is_hidden() {
            self.broadcast_pane_info(&mut st, false);
        }
    }

    /// Clear `pane`'s `AgentState` when an ACP session closes explicitly (or exits).
    pub(crate) fn clear_acp_pane_agent(&self, pane: &Arc<Pane>, kind: &str) {
        let mut st = pane.state.lock();
        if st.info.agent.as_ref().is_some_and(|a| a.kind == kind) {
            st.info.agent = None;
            if !st.is_hidden() {
                self.broadcast_pane_info(&mut st, false);
            }
        }
    }

    pub(crate) fn client_receives_acp_notices(c: &Client) -> bool {
        if c.gone.load(Ordering::Relaxed) || c.is_share_or_pending() {
            return false;
        }
        let has_trusted_ui =
            c.remote_ext_ui.load(Ordering::Relaxed) || c.mobile_ext_ui.load(Ordering::Relaxed);
        if c.is_verified_local_peer() {
            c.ext.load(Ordering::Relaxed) || c.ext_ui.load(Ordering::Relaxed) || has_trusted_ui
        } else {
            has_trusted_ui
        }
    }

    /// Affirmative recipient check for ACP permission prompt details: verified local peers or
    /// trusted remote/mobile UI clients only, never pending/authenticated Share guests or
    /// uninitialized/plain remote connections.
    pub(crate) fn client_receives_acp_permission_details(c: &Client) -> bool {
        if c.gone.load(Ordering::Relaxed) || c.is_share_or_pending() {
            return false;
        }
        c.is_verified_local_peer()
            || c.remote_ext_ui.load(Ordering::Relaxed)
            || c.mobile_ext_ui.load(Ordering::Relaxed)
    }

    fn replay_pending_acp_permission(
        client: &Client,
        state: &thurm_proto::ext::AcpStateNotice,
    ) {
        if let Some(perm_id) = state.pending_permission_id
            && client.pending_prompt.load(Ordering::Relaxed)
            && Self::client_receives_acp_permission_details(client)
        {
            let body = state
                .pending_permission_title
                .clone()
                .unwrap_or_else(|| "Permission requested".into());
            client.send(ServerMessage::Event(Event::NotifyPrompt {
                pane: state.pane,
                title: state.agent.clone(),
                body,
                permission: Some(perm_id),
                sound: None,
                request: state.pending_permission_request.clone(),
            }));
        }
    }

    /// Broadcast an ACP permission prompt strictly to verified local peers or trusted
    /// remote/mobile UI clients (never Share, pending Share, uninitialized, or plain remote clients).
    pub(crate) fn broadcast_acp_permission_prompt(
        &self,
        pane: PaneId,
        title: String,
        body: String,
        permission: u64,
        request: Option<String>,
    ) {
        let clients: Vec<_> = self.clients.lock().values().cloned().collect();
        for c in clients {
            if !Self::client_receives_acp_permission_details(&c) {
                continue;
            }
            c.send(ServerMessage::Event(Event::NotifyPrompt {
                pane,
                title: title.clone(),
                body: body.clone(),
                permission: Some(permission),
                sound: None,
                request: request.clone(),
            }));
        }
    }

    /// Broadcast an `Event::Ext` notice to eligible connected extension/UI clients (never Share guests).
    pub(crate) fn broadcast_acp_notice(&self, state: &thurm_proto::ext::AcpStateNotice) {
        let Ok(payload) = serde_json::to_string(state) else {
            return;
        };
        let clients: Vec<_> = self
            .clients
            .lock()
            .values()
            .filter(|c| Self::client_receives_acp_notices(c))
            .cloned()
            .collect();
        for c in clients {
            c.send(ServerMessage::Event(Event::Ext {
                name: thurm_proto::ext::notice::ACP_STATE_CHANGED.to_owned(),
                payload: payload.clone(),
            }));
        }
    }

    /// Replay the active ACP notice (and pending permission request details) for `pane` to `client` if eligible.
    pub(crate) fn send_acp_notice_for_pane_to(&self, client: &Client, pane: PaneId) {
        if !Self::client_receives_acp_notices(client) {
            return;
        }
        let Some(state) = self.acp.notice_for_pane(pane) else {
            return;
        };
        let Ok(payload) = serde_json::to_string(&state) else {
            return;
        };
        client.send(ServerMessage::Event(Event::Ext {
            name: thurm_proto::ext::notice::ACP_STATE_CHANGED.to_owned(),
            payload,
        }));
        Self::replay_pending_acp_permission(client, &state);
    }

    /// Replay all active ACP notices (and pending permission request details) to a newly connected eligible client.
    pub(crate) fn send_active_acp_notices_to(&self, client: &Client) {
        if !Self::client_receives_acp_notices(client) {
            return;
        }
        for state in self.acp.active_notices() {
            if let Ok(payload) = serde_json::to_string(&state) {
                client.send(ServerMessage::Event(Event::Ext {
                    name: thurm_proto::ext::notice::ACP_STATE_CHANGED.to_owned(),
                    payload,
                }));
                Self::replay_pending_acp_permission(client, &state);
            }
        }
    }

    /// Broadcast an incremental `AgentStreamDelta` to subscribed clients while the caller still
    /// holds `pane.agent_stream` (strictly preserving `pane.agent_stream` -> `pane.state` ->
    /// `self.clients` lock order and preventing delta reordering).
    pub(crate) fn broadcast_agent_stream_delta(
        &self,
        pane: &Arc<Pane>,
        delta_v1: thurm_proto::AgentStreamDelta,
        delta_v2: thurm_proto::AgentStreamV2Delta,
        exclude_client: Option<u64>,
        is_acp: bool,
    ) {
        let subs: Vec<(u64, super::AgentStreamVersion)> = {
            let st = pane.state.lock();
            if st.is_hidden() {
                return;
            }
            st.agent_subscribers
                .iter()
                .filter(|(id, _)| Some(**id) != exclude_client)
                .map(|(id, ver)| (*id, *ver))
                .collect()
        };
        if subs.is_empty() {
            return;
        }
        let targets: Vec<(Arc<Client>, super::AgentStreamVersion)> = {
            let clients = self.clients.lock();
            subs.into_iter()
                .filter_map(|(id, ver)| clients.get(&id).cloned().map(|c| (c, ver)))
                .filter(|(c, _)| {
                    c.agent_stream.load(Ordering::Relaxed)
                        && (!is_acp || !c.is_share_or_pending())
                })
                .collect()
        };
        for (c, ver) in targets {
            match ver {
                super::AgentStreamVersion::V1 => {
                    c.send(ServerMessage::Event(Event::AgentStream(delta_v1.clone())));
                }
                super::AgentStreamVersion::V2 => {
                    c.send(ServerMessage::Event(Event::AgentStreamV2(delta_v2.clone())));
                }
            }
        }
    }

    /// Subscribe `client` to `pane`'s v1 agent stream. Delivers the initial snapshot via `on_snapshot`
    /// while holding `pane.agent_stream` BEFORE inserting `client.id` into `agent_subscribers`, so
    /// the snapshot is strictly ordered before any live `Event::AgentStream` delta.
    pub(super) fn subscribe_agent_inner(
        self: &Arc<Self>,
        client: &Arc<Client>,
        pane: PaneId,
        limit: Option<u32>,
        on_snapshot: impl FnOnce(thurm_proto::AgentStreamSnapshot),
    ) -> Result<thurm_proto::AgentStreamSnapshot, String> {
        self.subscribe_agent_common(
            client,
            pane,
            super::AgentStreamVersion::V1,
            |stream| stream.snapshot(pane, None, limit),
            on_snapshot,
        )
    }

    /// Subscribe `client` to `pane`'s v2 agent stream (with [`AgentMediaRef`] attachments).
    /// Inserts `AgentStreamVersion::V2` strictly per subscription regardless of `Hello` flags.
    pub(crate) fn subscribe_agent_v2_inner(
        self: &Arc<Self>,
        client: &Arc<Client>,
        pane: PaneId,
        limit: Option<u32>,
        on_snapshot: impl FnOnce(thurm_proto::AgentStreamV2Snapshot),
    ) -> Result<thurm_proto::AgentStreamV2Snapshot, String> {
        self.subscribe_agent_common(
            client,
            pane,
            super::AgentStreamVersion::V2,
            |stream| stream.snapshot_v2(pane, None, limit),
            on_snapshot,
        )
    }

    fn subscribe_agent_common<S: Clone>(
        self: &Arc<Self>,
        client: &Arc<Client>,
        pane: PaneId,
        version: super::AgentStreamVersion,
        build_snapshot: impl FnOnce(&mut crate::agent_stream::AgentStream) -> S,
        on_snapshot: impl FnOnce(S),
    ) -> Result<S, String> {
        if client.is_share_or_pending() && self.acp.has_session(pane) {
            return Err("ACP transcripts are not available to share guests".into());
        }
        let will_subscribe = client.agent_stream.load(Ordering::Relaxed);
        let (p, pre_token) = self.with_pane(pane, |p, st| {
            // Opening a pane in Agent view reads it without taking terminal resize ownership.
            self.pane_read(pane);
            st.agent.acknowledge();
            self.acknowledge_programs(pane, st);
            if let Some(new) = st.agent.refresh() {
                st.info.agent = new;
                self.broadcast_pane_info(st, false);
            }
            let token = if will_subscribe {
                st.pending_agent_subscribes = st.pending_agent_subscribes.saturating_add(1);
                p.watch_lifecycle.activate()
            } else {
                p.watch_lifecycle.token()
            };
            (p.clone(), token)
        })?;

        struct PendingSubGuard<'a> {
            daemon: &'a Daemon,
            pane: &'a Arc<Pane>,
            armed: bool,
        }
        impl Drop for PendingSubGuard<'_> {
            fn drop(&mut self) {
                if !self.armed {
                    return;
                }
                let unwatch_token = {
                    let mut st = self.pane.state.lock();
                    st.pending_agent_subscribes = st.pending_agent_subscribes.saturating_sub(1);
                    let want = !st.is_hidden()
                        && st.info.alive
                        && (!st.agent_subscribers.is_empty() || st.pending_agent_subscribes > 0);
                    if !want {
                        self.daemon.pty_wake_scheduler.cancel(self.pane.id);
                        Some(self.pane.watch_lifecycle.deactivate())
                    } else {
                        None
                    }
                };
                if let Some(token) = unwatch_token {
                    self.daemon.transcript_watcher.unwatch(self.pane.id, &token);
                }
            }
        }
        let mut pending_guard = PendingSubGuard {
            daemon: self,
            pane: &p,
            armed: will_subscribe,
        };

        // Immediate foreground discovery and transcript path resolution outside `p.state` and
        // `p.agent_stream` so large session files and process probes never block PTY output
        // or hooks.
        self.refresh_pane_agent_now(&p);
        let resolved = self.resolve_pane_transcript_with_watch(&p);
        if will_subscribe && let Some(ref spec) = resolved.watch_spec {
            self.transcript_watcher
                .watch_sync(pane, spec.clone(), &pre_token);
        }

        let (snap, keep_watch, subscribed, post_token) = {
            let mut guard = p.agent_stream.lock();
            let cached = guard.get_or_insert_with(|| CachedAgentStream {
                stream: crate::agent_stream::AgentStream::new(),
                last_used: Instant::now(),
                acp_live: false,
                acp_history: false,
                acp_generation: None,
            });
            let live_acp = cached.acp_live
                || cached.stream.is_acp_mode()
                || self.acp.has_session(pane);
            if client.is_share_or_pending() && live_acp {
                return Err("ACP transcripts are not available to share guests".into());
            }
            let (deltas, is_acp) = self.sync_cached_agent_stream(
                pane,
                cached,
                resolved.source,
                resolved.cwd.as_deref(),
            );
            cached.last_used = Instant::now();
            if client.is_share_or_pending() && is_acp {
                return Err("ACP transcripts are not available to share guests".into());
            }
            let snap = build_snapshot(&mut cached.stream);
            if let Some((delta_v1, delta_v2)) = deltas {
                self.broadcast_agent_stream_delta(&p, delta_v1, delta_v2, Some(client.id), is_acp);
            }
            on_snapshot(snap.clone());
            let mut st = p.state.lock();
            if pending_guard.armed {
                st.pending_agent_subscribes = st.pending_agent_subscribes.saturating_sub(1);
                pending_guard.armed = false;
            }
            if will_subscribe && !client.gone.load(Ordering::SeqCst) && !st.is_hidden() {
                st.agent_subscribers.insert(client.id, version);
            }
            let alive = !st.is_hidden() && st.info.alive;
            let subscribed = alive && !st.agent_subscribers.is_empty();
            let keep_watch =
                alive && (!st.agent_subscribers.is_empty() || st.pending_agent_subscribes > 0);
            let token = if keep_watch {
                p.watch_lifecycle.activate()
            } else {
                self.pty_wake_scheduler.cancel(pane);
                if will_subscribe {
                    p.watch_lifecycle.deactivate()
                } else {
                    p.watch_lifecycle.token()
                }
            };
            (snap, keep_watch, subscribed, token)
        };

        // Reconcile the watch AFTER committing subscriber registration (and after releasing
        // `p.agent_stream` and `p.state`), then schedule a catch-up read for any write that
        // landed between `sync_v1_v2` and subscriber insertion.
        self.apply_transcript_watch(
            pane,
            keep_watch,
            resolved.watch_spec,
            &post_token,
            WatchAdmitMode::Explicit,
        );
        let deferred = p.agent_stream_deferred.swap(false, Ordering::SeqCst);
        if deferred || (will_subscribe && subscribed) {
            self.schedule_agent_stream_delta(&p);
        }
        self.send_acp_notice_for_pane_to(client, pane);
        Ok(snap)
    }

    /// Read a chunk of inline or local-path raster media registered for `pane`.
    /// Acquires `pane.agent_stream` only for memory lookup and drops all locks before disk I/O.
    pub(super) fn read_agent_media(
        self: &Arc<Self>,
        pane_id: PaneId,
        id: &str,
        offset: u64,
        max_bytes: u32,
    ) -> Result<thurm_proto::AgentMediaChunk, String> {
        if !crate::agent_stream::is_valid_media_id(id) {
            return Err("invalid media id".into());
        }
        let cap = if max_bytes == 0 {
            thurm_proto::AGENT_MEDIA_CHUNK_DEFAULT as usize
        } else {
            (max_bytes as usize).clamp(1, thurm_proto::AGENT_MEDIA_CHUNK_MAX as usize)
        };
        if offset.checked_add(cap as u64).is_none() {
            return Err("media read range overflow".into());
        }

        let p = self.with_pane(pane_id, |p, _| p.clone())?;
        enum Lookup {
            Hit(Result<thurm_proto::AgentMediaChunk, String>),
            Rehydrate(crate::agent_stream::InlineOriginLookup),
            Path(crate::agent_stream::PathMediaEntry),
            Missing,
        }
        let lookup = {
            let mut guard = p.agent_stream.lock();
            if let Some(cached) = guard.as_mut() {
                cached.last_used = Instant::now();
                if let Some(res) = cached.stream.media_store.read_inline_chunk(id, offset, cap) {
                    Lookup::Hit(res)
                } else if let Some(origin) = cached.stream.media_store.lookup_inline_origin(id) {
                    Lookup::Rehydrate(origin)
                } else if let Some(entry) = cached.stream.media_store.lookup_path(id).cloned() {
                    Lookup::Path(entry)
                } else {
                    Lookup::Missing
                }
            } else {
                Lookup::Missing
            }
        };
        self.drain_deferred_agent_stream(&p);

        match lookup {
            Lookup::Hit(res) => res,
            Lookup::Rehydrate(origin) => {
                let (mime, bytes) = crate::agent_stream::rehydrate_inline_media(&origin, id)?;
                let chunk = crate::agent_stream::slice_media_bytes(&mime, &bytes, offset, cap)?;
                {
                    let mut guard = p.agent_stream.lock();
                    if let Some(cached) = guard.as_mut() {
                        cached.last_used = Instant::now();
                        cached.stream.media_store.rehydrate_insert(id, &mime, bytes);
                    }
                }
                self.drain_deferred_agent_stream(&p);
                Ok(chunk)
            }
            Lookup::Path(entry) => {
                let extra_roots = [self.state_dir.clone(), self.state_dir.join("drops")];
                crate::agent_stream::read_path_media(&entry, id, offset, cap, &extra_roots)
            }
            Lookup::Missing => Err(format!("agent media {id} not found for pane {pane_id}")),
        }
    }

    /// Snapshot the pane's transcript metadata under a brief lock, then perform any filesystem
    /// lookup (`~/.codex/sessions` walk, `HOME` lookup) outside the pane lock.
    pub(super) fn resolve_pane_transcript(
        &self,
        pane: &Arc<Pane>,
    ) -> (
        Option<crate::agent_stream::TranscriptSource>,
        Option<String>,
    ) {
        let resolved = self.resolve_pane_transcript_with_watch(pane);
        (resolved.source, resolved.cwd)
    }

    pub(super) fn resolve_pane_transcript_with_watch(
        &self,
        pane: &Arc<Pane>,
    ) -> ResolvedTranscript {
        let (hint, pid, cwd) = {
            let st = pane.state.lock();
            (st.agent.transcript_hint(), st.info.pid, st.info.cwd.clone())
        };
        let Some(hint) = hint else {
            return ResolvedTranscript {
                source: None,
                watch_spec: None,
                cwd,
            };
        };
        if let Some(path) = hint.conversation_path {
            let watch_spec = Some(crate::transcript_watch::WatchSpec::File(path.clone()));
            return ResolvedTranscript {
                source: Some(crate::agent_stream::TranscriptSource {
                    agent_kind: hint.agent_kind,
                    session_id: hint.session_id,
                    path,
                }),
                watch_spec,
                cwd,
            };
        }
        #[cfg(test)]
        let home = self
            .test_home_override
            .lock()
            .clone()
            .or_else(|| pid_home_dir(pid));
        #[cfg(not(test))]
        let home = pid_home_dir(pid);
        if let Some(path) = crate::agent_stream::resolve_transcript_path(
            &hint.agent_kind,
            hint.hook_path.as_deref(),
            hint.session_id.as_deref(),
            home.as_deref(),
        ) {
            pane.state.lock().agent.cache_conversation_path(
                &hint.agent_kind,
                hint.session_id.as_deref(),
                path.clone(),
            );
            let watch_spec = Some(crate::transcript_watch::WatchSpec::File(path.clone()));
            return ResolvedTranscript {
                source: Some(crate::agent_stream::TranscriptSource {
                    agent_kind: hint.agent_kind,
                    session_id: hint.session_id,
                    path,
                }),
                watch_spec,
                cwd,
            };
        }
        // Codex sessions report a session ID before creating their rollout `.jsonl` file:
        // watch the sessions directory so rollout creation immediately triggers discovery and
        // promotes to the exact file watch.
        let watch_spec = if hint.agent_kind == "codex" {
            crate::agent_stream::codex_discovery_watch_dir(
                hint.session_id.as_deref(),
                home.as_deref(),
            )
            .map(crate::transcript_watch::WatchSpec::DiscoveryDir)
        } else {
            None
        };
        ResolvedTranscript {
            source: None,
            watch_spec,
            cwd,
        }
    }

    /// Poll a pane's transcript stream off the pane lock and push any incremental delta to
    /// subscribed clients. When `nonblocking` is true, returns [`PushDeltaOutcome::Busy`] if
    /// another thread currently holds `pane.agent_stream` so shared pool workers never stall.
    pub(super) fn push_agent_stream_delta(
        self: &Arc<Self>,
        pane: &Arc<Pane>,
        nonblocking: bool,
    ) -> PushDeltaOutcome {
        let resolved = self.resolve_pane_transcript_with_watch(pane);
        let has_subs = self.reconcile_transcript_watch(
            pane,
            resolved.watch_spec,
            WatchAdmitMode::Refresh,
        );
        if !has_subs {
            return PushDeltaOutcome::Done;
        }
        let mut guard = if nonblocking {
            let Some(g) = pane.agent_stream.try_lock() else {
                return PushDeltaOutcome::Busy;
            };
            g
        } else {
            pane.agent_stream.lock()
        };
        let cached = guard.get_or_insert_with(|| CachedAgentStream {
            stream: crate::agent_stream::AgentStream::new(),
            last_used: Instant::now(),
            acp_live: false,
            acp_history: false,
            acp_generation: None,
        });
        let (deltas, is_acp) = self.sync_cached_agent_stream(
            pane.id,
            cached,
            resolved.source,
            resolved.cwd.as_deref(),
        );
        cached.last_used = Instant::now();
        if let Some((delta_v1, delta_v2)) = deltas {
            self.broadcast_agent_stream_delta(pane, delta_v1, delta_v2, None, is_acp);
        }
        drop(guard);
        if !nonblocking {
            self.drain_deferred_agent_stream(pane);
        }
        #[cfg(test)]
        {
            let hook = self.test_after_delta_sync_hook.lock().clone();
            if let Some(h) = hook {
                h(pane.id);
            }
        }
        PushDeltaOutcome::Done
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum WatchAdmitMode {
    Explicit,
    Refresh,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PushDeltaOutcome {
    Done,
    Busy,
}

pub(super) struct ResolvedTranscript {
    pub(super) source: Option<crate::agent_stream::TranscriptSource>,
    pub(super) watch_spec: Option<crate::transcript_watch::WatchSpec>,
    pub(super) cwd: Option<String>,
}

pub(crate) fn sweep_expired_agent_stream(pane: &Arc<Pane>) {
    if let Some(mut guard) = pane.agent_stream.try_lock()
        && guard.as_ref().is_some_and(|c| {
            !c.acp_live && !c.stream.is_acp_mode() && c.last_used.elapsed() >= AGENT_STREAM_CACHE_TTL
        })
    {
        *guard = None;
    }
}

pub(super) fn pid_home_dir(pid: Option<u32>) -> Option<PathBuf> {
    pid.and_then(|pid| procinfo::env_var(pid, "HOME"))
        .or_else(|| std::env::var("HOME").ok())
        .map(PathBuf::from)
}

#[cfg(test)]
mod git_probe_cache_tests {
    use super::*;

    fn fake_git(branch: &str) -> thurm_proto::GitInfo {
        thurm_proto::GitInfo {
            root: "/repo".into(),
            branch: branch.into(),
            added: 1,
            removed: 0,
        }
    }

    #[test]
    fn deduplicates_within_ttl_and_refreshes_after_expiry() {
        let mut cache = GitProbeCache::new();
        let t0 = Instant::now();
        let mut calls = 0usize;

        let first = cache.get_or_probe(
            "/repo",
            || t0,
            |d| Some(d.to_owned()),
            |_| {
                calls += 1;
                Some(fake_git("main"))
            },
        );
        assert_eq!(first, Some(fake_git("main")));
        assert_eq!(calls, 1);

        // Same worktree within TTL hits cache without re-running probe.
        let second = cache.get_or_probe(
            "/repo",
            || t0 + Duration::from_millis(500),
            |d| Some(d.to_owned()),
            |_| {
                calls += 1;
                Some(fake_git("stale"))
            },
        );
        assert_eq!(second, Some(fake_git("main")));
        assert_eq!(calls, 1);

        // Different worktree probes independently.
        let other = cache.get_or_probe(
            "/other",
            || t0 + Duration::from_millis(500),
            |d| Some(d.to_owned()),
            |_| {
                calls += 1;
                None
            },
        );
        assert_eq!(other, None);
        assert_eq!(calls, 2);

        // After TTL expires, probes again.
        let refreshed = cache.get_or_probe(
            "/repo",
            || t0 + GIT_PROBE_DEDUP_TTL,
            |d| Some(d.to_owned()),
            |_| {
                calls += 1;
                Some(fake_git("feat"))
            },
        );
        assert_eq!(refreshed, Some(fake_git("feat")));
        assert_eq!(calls, 3);
    }

    #[test]
    fn shares_status_probe_across_subdirs_and_separates_nested_or_distinct_worktrees() {
        let mut cache = GitProbeCache::new();
        let t0 = Instant::now();
        let mut probed_cwds: Vec<String> = Vec::new();
        let resolve = |cwd: &str| -> Option<String> {
            if cwd.starts_with("/repo/nested") {
                Some("/repo/nested".into())
            } else if cwd.starts_with("/repo") {
                Some("/repo".into())
            } else if cwd.starts_with("/wt2") {
                Some("/wt2".into())
            } else {
                None
            }
        };

        let sub1 = cache.get_or_probe(
            "/repo/src/a",
            || t0,
            resolve,
            |cwd| {
                probed_cwds.push(cwd.to_owned());
                Some(fake_git("main"))
            },
        );
        assert_eq!(sub1, Some(fake_git("main")));
        assert_eq!(probed_cwds, vec!["/repo/src/a"]);

        // Sibling subdirectory in the same worktree reuses the cached status probe.
        let sub2 = cache.get_or_probe(
            "/repo/tests/b",
            || t0 + Duration::from_millis(200),
            resolve,
            |cwd| {
                probed_cwds.push(cwd.to_owned());
                Some(fake_git("unexpected"))
            },
        );
        assert_eq!(sub2, Some(fake_git("main")));
        assert_eq!(probed_cwds, vec!["/repo/src/a"]);

        // Nested repository and distinct worktree each probe independently from their own cwd.
        let nested = cache.get_or_probe(
            "/repo/nested/pkg",
            || t0 + Duration::from_millis(200),
            resolve,
            |cwd| {
                probed_cwds.push(cwd.to_owned());
                Some(fake_git("nested-branch"))
            },
        );
        assert_eq!(nested, Some(fake_git("nested-branch")));

        let wt2 = cache.get_or_probe(
            "/wt2/src",
            || t0 + Duration::from_millis(200),
            resolve,
            |cwd| {
                probed_cwds.push(cwd.to_owned());
                Some(fake_git("wt2-branch"))
            },
        );
        assert_eq!(wt2, Some(fake_git("wt2-branch")));
        assert_eq!(
            probed_cwds,
            vec!["/repo/src/a", "/repo/nested/pkg", "/wt2/src"]
        );
    }

    #[test]
    fn nested_bare_repo_never_reuses_warm_outer_checkout_cache() {
        let base = std::env::temp_dir().join(format!(
            "thurm-agents-nested-bare-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let outer = base.join("outer");
        let sub = outer.join("sub");
        let bare = outer.join("bare.git");
        let marked_bare = outer.join("marked-bare");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::create_dir_all(&bare).unwrap();
        std::fs::create_dir_all(&marked_bare).unwrap();

        let run_git = |dir: &std::path::Path, args: &[&str]| {
            let mut cmd = std::process::Command::new("git");
            cmd.current_dir(dir)
                .env("GIT_AUTHOR_NAME", "test")
                .env("GIT_AUTHOR_EMAIL", "test@example.com")
                .env("GIT_COMMITTER_NAME", "test")
                .env("GIT_COMMITTER_EMAIL", "test@example.com")
                .args(args);
            let status = crate::pty::status_locked(&mut cmd).expect("spawn git");
            assert!(status.success(), "git {args:?} failed in {}", dir.display());
        };
        run_git(&outer, &["init", "-q", "-b", "main"]);
        std::fs::write(outer.join("a.txt"), "hello\n").unwrap();
        run_git(&outer, &["add", "a.txt"]);
        run_git(&outer, &["commit", "-q", "-m", "init"]);
        run_git(&bare, &["init", "--bare", "-q"]);
        run_git(&marked_bare, &["init", "-q", "-b", "other"]);
        run_git(&marked_bare, &["config", "core.bare", "true"]);

        let mut cache = GitProbeCache::new();
        let t0 = Instant::now();

        // Warm the cache with the outer checkout.
        let outer_info = cache
            .get_or_probe(
                outer.to_str().unwrap(),
                || t0,
                crate::git::worktree_root,
                crate::git::probe,
            )
            .expect("outer checkout status");
        assert_eq!(outer_info.branch, "main");

        // A sibling subdir in the outer checkout hits the warm cache without spawning git::probe.
        let mut sub_probed = false;
        let sub_info = cache
            .get_or_probe(
                sub.to_str().unwrap(),
                || t0 + Duration::from_millis(100),
                crate::git::worktree_root,
                |cwd| {
                    sub_probed = true;
                    crate::git::probe(cwd)
                },
            )
            .expect("outer subdir hits warm cache");
        assert_eq!(sub_info, outer_info);
        assert!(!sub_probed);

        // Nested bare repository (and its subdirs) must return None even while outer is warm.
        assert_eq!(
            cache.get_or_probe(
                bare.to_str().unwrap(),
                || t0 + Duration::from_millis(200),
                crate::git::worktree_root,
                crate::git::probe,
            ),
            None
        );
        assert_eq!(
            cache.get_or_probe(
                bare.join("objects").to_str().unwrap(),
                || t0 + Duration::from_millis(250),
                crate::git::worktree_root,
                crate::git::probe,
            ),
            None
        );

        // Nested repo configured with `core.bare = true` must also return None.
        assert_eq!(
            cache.get_or_probe(
                marked_bare.to_str().unwrap(),
                || t0 + Duration::from_millis(300),
                crate::git::worktree_root,
                crate::git::probe,
            ),
            None
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn negative_miss_is_not_cached_within_ttl() {
        let mut cache = GitProbeCache::new();
        let t0 = Instant::now();
        let mut calls = 0usize;

        // First probe returns None (e.g. just before `git init`).
        let miss = cache.get_or_probe(
            "/new-repo",
            || t0,
            |_| None,
            |_| {
                calls += 1;
                Some(fake_git("unexpected"))
            },
        );
        assert_eq!(miss, None);
        assert_eq!(calls, 0);

        // Even when root resolution succeeds but probe returns None, the miss is not cached.
        let probe_miss = cache.get_or_probe(
            "/new-repo",
            || t0 + Duration::from_millis(50),
            |d| Some(d.to_owned()),
            |_| {
                calls += 1;
                None
            },
        );
        assert_eq!(probe_miss, None);
        assert_eq!(calls, 1);

        // A second pane arriving within the TTL still probes and sees the newly created repo.
        let found = cache.get_or_probe(
            "/new-repo",
            || t0 + Duration::from_millis(100),
            |d| Some(d.to_owned()),
            |_| {
                calls += 1;
                Some(fake_git("main"))
            },
        );
        assert_eq!(found, Some(fake_git("main")));
        assert_eq!(calls, 2);
    }

    #[test]
    fn slow_probe_uses_completion_timestamp_for_ttl() {
        let mut cache = GitProbeCache::new();
        let clock = std::cell::Cell::new(Instant::now());
        let mut calls = 0usize;

        let first = cache.get_or_probe(
            "/slow-repo",
            || clock.get(),
            |d| Some(d.to_owned()),
            |_| {
                calls += 1;
                clock.set(clock.get() + GIT_PROBE_DEDUP_TTL + Duration::from_millis(250));
                Some(fake_git("main"))
            },
        );
        assert_eq!(first, Some(fake_git("main")));
        assert_eq!(calls, 1);

        // Immediate follow-up after a probe slower than TTL must still hit cache.
        let immediate = cache.get_or_probe(
            "/slow-repo",
            || clock.get(),
            |d| Some(d.to_owned()),
            |_| {
                calls += 1;
                Some(fake_git("unexpected"))
            },
        );
        assert_eq!(immediate, Some(fake_git("main")));
        assert_eq!(calls, 1);

        // Follow-up within TTL after completion also hits cache.
        clock.set(clock.get() + Duration::from_millis(500));
        let within_ttl = cache.get_or_probe(
            "/slow-repo",
            || clock.get(),
            |d| Some(d.to_owned()),
            |_| {
                calls += 1;
                Some(fake_git("unexpected"))
            },
        );
        assert_eq!(within_ttl, Some(fake_git("main")));
        assert_eq!(calls, 1);

        // Once TTL elapses from completion time, probes again.
        clock.set(clock.get() + GIT_PROBE_DEDUP_TTL);
        let refreshed = cache.get_or_probe(
            "/slow-repo",
            || clock.get(),
            |d| Some(d.to_owned()),
            |_| {
                calls += 1;
                Some(fake_git("next"))
            },
        );
        assert_eq!(refreshed, Some(fake_git("next")));
        assert_eq!(calls, 2);
    }

    #[test]
    fn cache_remains_bounded_at_cap() {
        // Fill with live fresh entries having increasing timestamps; inserting one more evicts
        // only the oldest entry and keeps all other fresh entries warm.
        let mut cache = GitProbeCache::new();
        let t0 = Instant::now();
        for i in 0..GIT_PROBE_CACHE_MAX {
            let ti = t0 + Duration::from_millis(i as u64);
            cache.get_or_probe(
                &format!("/repo/{i}"),
                || ti,
                |d| Some(d.to_owned()),
                |_| Some(fake_git(&format!("b{i}"))),
            );
        }
        assert_eq!(cache.entries.len(), GIT_PROBE_CACHE_MAX);

        let t_extra = t0 + Duration::from_millis(GIT_PROBE_CACHE_MAX as u64);
        cache.get_or_probe(
            "/repo/extra",
            || t_extra,
            |d| Some(d.to_owned()),
            |_| Some(fake_git("extra")),
        );
        assert_eq!(cache.entries.len(), GIT_PROBE_CACHE_MAX);
        assert!(
            !cache.entries.contains_key("/repo/0"),
            "oldest entry must be evicted"
        );
        let mut probes = 0usize;
        let hit = cache.get_or_probe(
            "/repo/1",
            || t_extra,
            |d| Some(d.to_owned()),
            |_| {
                probes += 1;
                Some(fake_git("miss"))
            },
        );
        assert_eq!(hit, Some(fake_git("b1")));
        assert_eq!(probes, 0, "non-evicted fresh entry must still hit");

        // At capacity with mixed expired and fresh entries, selective TTL pruning evicts
        // only expired keys and preserves fresh siblings.
        let mut mixed = GitProbeCache::new();
        let half = GIT_PROBE_CACHE_MAX / 2;
        for i in 0..half {
            mixed.get_or_probe(
                &format!("/expired/{i}"),
                || t0,
                |d| Some(d.to_owned()),
                |_| Some(fake_git("old")),
            );
        }
        let t_fresh = t0 + GIT_PROBE_DEDUP_TTL / 2;
        for i in 0..(GIT_PROBE_CACHE_MAX - half) {
            mixed.get_or_probe(
                &format!("/fresh/{i}"),
                || t_fresh,
                |d| Some(d.to_owned()),
                |_| Some(fake_git("fresh")),
            );
        }
        assert_eq!(mixed.entries.len(), GIT_PROBE_CACHE_MAX);
        let t_now = t0 + GIT_PROBE_DEDUP_TTL;
        mixed.get_or_probe(
            "/trigger",
            || t_now,
            |d| Some(d.to_owned()),
            |_| Some(fake_git("new")),
        );
        assert_eq!(mixed.entries.len(), (GIT_PROBE_CACHE_MAX - half) + 1);
        let mut fresh_probes = 0usize;
        let hit = mixed.get_or_probe(
            "/fresh/0",
            || t_now,
            |d| Some(d.to_owned()),
            |_| {
                fresh_probes += 1;
                Some(fake_git("miss"))
            },
        );
        assert_eq!(hit, Some(fake_git("fresh")));
        assert_eq!(fresh_probes, 0);
    }

    #[test]
    fn cached_checkout_flipped_to_bare_invalidates_cache_immediately() {
        let dir = std::env::temp_dir().join(format!(
            "thurm-git-cache-bare-flip-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let run_git = |args: &[&str]| {
            let mut cmd = std::process::Command::new("git");
            cmd.arg("-C")
                .arg(&dir)
                .args(args)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null());
            let status = crate::pty::status_locked(&mut cmd).unwrap();
            assert!(status.success(), "git {args:?} failed");
        };
        run_git(&["init", "-b", "main"]);
        run_git(&["config", "user.email", "test@example.com"]);
        run_git(&["config", "user.name", "Test"]);
        std::fs::write(dir.join("a.txt"), "hello\n").unwrap();
        run_git(&["add", "a.txt"]);
        run_git(&["commit", "-m", "init"]);

        let cwd = dir.to_string_lossy().into_owned();
        let t0 = Instant::now();
        let mut cache = GitProbeCache::new();
        let warm = cache.get_or_probe(
            &cwd,
            || t0,
            crate::git::worktree_cache_key,
            crate::git::probe,
        );
        assert_eq!(warm.as_ref().map(|g| g.branch.as_str()), Some("main"));

        // Flip the cached checkout to bare within the TTL window.
        run_git(&["config", "core.bare", "true"]);
        let after_bare = cache.get_or_probe(
            &cwd,
            || t0 + Duration::from_millis(100),
            crate::git::worktree_cache_key,
            crate::git::probe,
        );
        assert_eq!(
            after_bare, None,
            "flipping core.bare=true on a cached checkout must invalidate cache immediately"
        );

        // Also cover per-worktree config (`extensions.worktreeConfig` + `config.worktree`).
        run_git(&["config", "--unset", "core.bare"]);
        run_git(&["config", "extensions.worktreeConfig", "true"]);
        let warm_wt = cache.get_or_probe(
            &cwd,
            || t0 + Duration::from_millis(200),
            crate::git::worktree_cache_key,
            crate::git::probe,
        );
        assert_eq!(warm_wt.as_ref().map(|g| g.branch.as_str()), Some("main"));

        run_git(&["config", "--worktree", "core.bare", "true"]);
        let after_wt_bare = cache.get_or_probe(
            &cwd,
            || t0 + Duration::from_millis(300),
            crate::git::worktree_cache_key,
            crate::git::probe,
        );
        assert_eq!(
            after_wt_bare, None,
            "flipping core.bare=true via git config --worktree must invalidate cache immediately"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn bypass_cache_probes_directly_without_reusing_stale_entry() {
        let mut cache = GitProbeCache::new();
        let t0 = Instant::now();
        let mut probes = 0usize;
        let first = cache.get_or_probe(
            "/bypass",
            || t0,
            |_| crate::git::WorktreeCacheKey::BypassCache,
            |_| {
                probes += 1;
                Some(fake_git("live-1"))
            },
        );
        let second = cache.get_or_probe(
            "/bypass",
            || t0 + Duration::from_millis(100),
            |_| crate::git::WorktreeCacheKey::BypassCache,
            |_| {
                probes += 1;
                Some(fake_git("live-2"))
            },
        );
        assert_eq!(first, Some(fake_git("live-1")));
        assert_eq!(second, Some(fake_git("live-2")));
        assert_eq!(probes, 2);
    }

    #[cfg(unix)]
    #[test]
    fn nested_bare_repo_with_dangling_symlink_head_returns_none() {
        let dir = std::env::temp_dir().join(format!(
            "thurm-git-dangling-head-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let nested_bare = dir.join("nested.git");
        std::fs::create_dir_all(&nested_bare).unwrap();
        let run_git = |cwd: &std::path::Path, args: &[&str]| {
            let mut cmd = std::process::Command::new("git");
            cmd.arg("-C")
                .arg(cwd)
                .args(args)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null());
            let status = crate::pty::status_locked(&mut cmd).unwrap();
            assert!(status.success(), "git {args:?} failed");
        };
        run_git(&dir, &["init", "-b", "main"]);
        run_git(&nested_bare, &["init", "--bare"]);
        let head = nested_bare.join("HEAD");
        std::fs::remove_file(&head).unwrap();
        std::os::unix::fs::symlink("refs/heads/nonexistent-target", &head).unwrap();

        assert_eq!(
            crate::git::worktree_root(&nested_bare.to_string_lossy()),
            None,
            "nested bare repo with dangling symlink HEAD must not walk up to outer worktree"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
