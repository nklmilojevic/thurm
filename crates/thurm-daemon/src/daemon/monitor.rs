//! Periodic monitor loop, pending resume typing, and event-driven pane waits.

use super::panes::raw_shell_title;
use super::*;

const FG_CACHE_MAX_ENTRIES: usize = 256;
const FG_CACHE_TTL: Duration = Duration::from_secs(5);

struct CachedFgProcess {
    identity: procinfo::ProcessIdentity,
    info: thurm_proto::ProcessInfo,
    refreshed_at: Instant,
}

#[derive(Default)]
struct FgProcessCache {
    entries: HashMap<u32, CachedFgProcess>,
}

impl FgProcessCache {
    fn get_or_fetch(
        &mut self,
        pid: u32,
        now: Instant,
        identify: impl FnOnce(u32) -> Option<procinfo::ProcessIdentity>,
        fetch: impl FnOnce(u32) -> Option<thurm_proto::ProcessInfo>,
    ) -> Option<thurm_proto::ProcessInfo> {
        let Some(identity) = identify(pid) else {
            self.entries.remove(&pid);
            return fetch(pid);
        };
        if let Some(cached) = self.entries.get(&pid)
            && cached.identity == identity
            && now.saturating_duration_since(cached.refreshed_at) < FG_CACHE_TTL
        {
            return Some(cached.info.clone());
        }
        let Some(info) = fetch(pid) else {
            self.entries.remove(&pid);
            return None;
        };
        if self.entries.len() >= FG_CACHE_MAX_ENTRIES && !self.entries.contains_key(&pid) {
            self.entries
                .retain(|_, v| now.saturating_duration_since(v.refreshed_at) < FG_CACHE_TTL);
            if self.entries.len() >= FG_CACHE_MAX_ENTRIES {
                return Some(info);
            }
        }
        self.entries.insert(
            pid,
            CachedFgProcess {
                identity,
                info: info.clone(),
                refreshed_at: now,
            },
        );
        Some(info)
    }

    fn retain_active(&mut self, active_pids: &HashSet<u32>, now: Instant) {
        self.entries.retain(|pid, v| {
            active_pids.contains(pid)
                && now.saturating_duration_since(v.refreshed_at) < FG_CACHE_TTL
        });
    }
}

struct CachedScreenText {
    generation: u64,
    tail: String,
    screen: Option<String>,
}

#[derive(Default)]
struct ScreenTextCache {
    entries: HashMap<PaneId, CachedScreenText>,
}

impl ScreenTextCache {
    fn get_or_extract(
        &mut self,
        pane_id: PaneId,
        generation: u64,
        need_full_screen: bool,
        extract: impl FnOnce() -> String,
    ) -> (&str, &str) {
        let hit = self.entries.get(&pane_id).is_some_and(|e| {
            e.generation == generation && (!need_full_screen || e.screen.is_some())
        });
        if !hit {
            let screen = extract();
            let tail = crate::agents::tail(&screen, 20);
            self.entries.insert(
                pane_id,
                CachedScreenText {
                    generation,
                    tail,
                    screen: need_full_screen.then_some(screen),
                },
            );
        }
        let entry = self.entries.get_mut(&pane_id).expect("just inserted");
        if !need_full_screen {
            entry.screen = None;
        }
        (
            entry.screen.as_deref().unwrap_or(""),
            entry.tail.as_str(),
        )
    }

    fn remove(&mut self, pane_id: PaneId) {
        self.entries.remove(&pane_id);
    }

    fn retain_panes(&mut self, live_panes: &HashSet<PaneId>) {
        self.entries.retain(|id, _| live_panes.contains(id));
    }
}

impl Daemon {
    pub fn monitor(self: Arc<Self>) {
        let mut last_save = Instant::now();
        let mut tick: u64 = 0;
        let mut fg_cache = FgProcessCache::default();
        let mut screen_cache = ScreenTextCache::default();
        loop {
            {
                let mut stop = self.shutdown_wake.0.lock();
                if !*stop
                    && !self.shutdown.load(Ordering::Acquire)
                    && !self.shutting_down.load(Ordering::Acquire)
                {
                    let _ = self
                        .shutdown_wake
                        .1
                        .wait_for(&mut stop, Duration::from_millis(500));
                }
            }
            if self.shutdown.load(Ordering::Acquire) || self.shutting_down.load(Ordering::Acquire) {
                break;
            }
            tick += 1;
            if !self.stopping.load(Ordering::Relaxed) {
                self.prune_expired_just_exited();
            }
            let (
                idle_after,
                interval,
                idle_suspend_secs,
                detect,
                ai_cfg,
                programs,
                resume_mode,
                resume_detect_fg,
                resume_rules,
                configured_shell,
            ) = {
                let c = self.config.read();
                (
                    Duration::from_millis(c.agents.idle_after_ms),
                    Duration::from_secs(c.session.snapshot_interval_secs.max(1)),
                    c.session.idle_suspend_secs,
                    c.agents.detect,
                    c.ai.clone(),
                    c.programs.clone(),
                    c.session.resume_programs,
                    c.session.resume_detect_foreground,
                    c.resume_rules(),
                    c.terminal.shell.as_ref().and_then(|s| s.first()).cloned(),
                )
            };
            let defs = self.agent_defs.read().clone();
            let program_defs = self.program_defs.read().clone();
            let can_detect_fg = resume_mode != thurm_config::ResumeProgramsMode::Off
                && resume_detect_fg
                && !program_resume::is_root()
                && resume_rules.iter().any(|r| r.enabled && r.detect);
            struct FgProbe {
                pane: Arc<Pane>,
                fg_pid: u32,
                fg_pgrp: u32,
                cleared_birth: Option<u64>,
                ctx: program_resume::PaneContext,
            }
            let mut fg_probes: Vec<FgProbe> = Vec::new();
            let mut resume_expired = false;
            let resume_now_ms = program_resume::monotonic_ms();
            let daemon_stopping = self.stopping.load(Ordering::Relaxed);
            let tick_now = Instant::now();
            let panes = self.all_panes();
            let mut seen_fg_pids: HashSet<u32> = HashSet::with_capacity(panes.len());
            let mut live_pane_ids: HashSet<PaneId> = HashSet::with_capacity(panes.len());
            for pane in panes {
                let mut events: Vec<Outgoing> = Vec::new();
                let (poll_agent_stream, transcript_poll, should_notify, recover_attach) = {
                    let mut st = pane.state.lock();
                    if st.is_hidden() {
                        screen_cache.remove(pane.id);
                        continue;
                    }
                    self.flush_pending_meta(&pane, &mut st);
                    // Before skipping dead panes: a held pane's records expire too.
                    if !daemon_stopping && st.resume.poll_liveness(resume_now_ms) {
                        resume_expired = true;
                    }
                    if !st.info.alive {
                        screen_cache.remove(pane.id);
                        let recover_attach = self.recover_subscribers(&pane, &mut st);
                        drop(st);
                        if let Some(pending) = recover_attach {
                            pending.commit();
                        }
                        sweep_expired_agent_stream(&pane);
                        if let Some(mut spool) = pane.clip_spool.try_lock() {
                            spool.purge_expired(Instant::now());
                        }
                        continue;
                    }
                    live_pane_ids.insert(pane.id);
                    if (matches!(st.suspend, suspend::SuspendState::Active)
                        || (matches!(st.suspend, suspend::SuspendState::Suspended(_))
                            && st.term.scrollback_rows() > 0))
                        && st.term.last_output.elapsed() >= Duration::from_millis(250)
                    {
                        let act = st.term.compression_activity();
                        if !st.compress_done || st.compress_activity != act {
                            st.compress_activity = act;
                            st.compress_done = !matches!(
                                st.term.compress_incremental(),
                                thurm_term::vt::CompressOutcome::Pending
                            );
                        }
                    }
                    // A shell that exited while a background job still holds the terminal is
                    // collected now (no zombie); its status is kept for when the pane ends.
                    let _ = st.pty.try_wait();
                    // Subscribers that fell behind get fresh state once they caught up, even if
                    // the pane has no new output to carry it (serialized after dropping `st`).
                    let recover_attach = self.recover_subscribers(&pane, &mut st);
                    if st.term.sync_deadline().is_some_and(|d| d <= Instant::now()) {
                        st.term.flush_sync();
                    }
                    let mut programs_changed = false;
                    if shell_took_the_terminal_back(&st) {
                        st.programs_pgrp = None;
                        if st.term.foreground_returned() {
                            let records = st.term.program_status();
                            events.extend(self.sync_programs(pane.id, &mut st, records));
                            programs_changed = true;
                        }
                    }
                    let before = st.info.clone();
                    let invalidated = st.agent.invalidate_dead_report_owner();
                    if invalidated {
                        st.info.agent = st.agent.state().cloned();
                    }
                    let fg_pgrp = st.pty.foreground_pgrp();
                    let fg = fg_pgrp.and_then(|pid| {
                        seen_fg_pids.insert(pid);
                        fg_cache.get_or_fetch(
                            pid,
                            tick_now,
                            procinfo::process_identity,
                            procinfo::process_info,
                        )
                    });
                    st.info.password_input = st.pty.password_mode();
                    if (st.osc_cwd.is_none() || !st.shell_integration_seen)
                        && let Some(pid) = st.info.pid
                    {
                        // The shell's cwd (login(1) on macOS execs into the shell, same pid).
                        if let Some(c) = procinfo::cwd(pid) {
                            agents::update_pane_cwd(&mut st, c);
                        }
                    }
                    let idle = st.term.last_output.elapsed();
                    st.info.idle_ms = idle.as_millis().min(u64::MAX as u128) as u64;
                    let mut agent_changed = false;
                    let policy_pending = st.agent.is_policy_pending();
                    let transcript_poll = if detect && !policy_pending {
                        let is_agent = fg
                            .as_ref()
                            .is_some_and(|p| defs.iter().any(|d| d.matches(&p.name, &p.argv)));
                        let generation = st.term.generation();
                        let output_gen = st.term.output_generation();
                        let resize_gen = st.term.resize_generation();
                        let need_full_screen =
                            ai_cfg.enabled || st.agent.is_permission_dialog_pending();
                        let (screen, tail) = if is_agent || st.agent.state().is_some() {
                            screen_cache.get_or_extract(
                                pane.id,
                                generation,
                                need_full_screen,
                                || st.term.screen_text(),
                            )
                        } else {
                            screen_cache.remove(pane.id);
                            ("", "")
                        };
                        let pane_st = &mut *st;
                        pane_st.agent.saw_title(pane_st.term.title());
                        let _ = pane_st.agent.confirm_permission_dialog_from_screen(
                            output_gen,
                            resize_gen,
                            screen,
                        );
                        if let Some(new) = st.agent.update_without_transcript_io(
                            &defs,
                            fg.as_ref(),
                            tail,
                            idle,
                            idle_after,
                        ) {
                            events.extend(self.agent_notifications(
                                pane.id,
                                &st,
                                before.agent.as_ref(),
                                new.as_ref(),
                            ));
                            st.info.agent = new;
                            agent_changed = true;
                        }
                        if ai_cfg.enabled {
                            self.queue_ai(pane.id, &mut st, &ai_cfg, screen);
                        }
                        st.agent.snapshot_transcript_for_poll()
                    } else if !detect {
                        screen_cache.remove(pane.id);
                        if let Some(new) = st.agent.update_report_foreground(fg.as_ref()) {
                            st.info.agent = new;
                            agent_changed = true;
                        }
                        None
                    } else {
                        screen_cache.remove(pane.id);
                        None
                    };
                    if let Some(p) = &fg {
                        if !procinfo::is_shell(&p.name) {
                            st.info.at_prompt = false;
                        } else if !st.shell_integration_seen {
                            st.info.at_prompt = true;
                        }
                    }
                    if let Some(cwd) = st.info.cwd.clone()
                        && !st.git_pending
                    {
                        // Re-probe on a directory change, else every 5 s in a repository
                        // (the diff moves while agents edit) and every 30 s elsewhere.
                        let every = Duration::from_secs(if st.info.git.is_some() { 5 } else { 30 });
                        let due = match &st.git_probe {
                            Some((at, dir)) => dir != &cwd || at.elapsed() >= every,
                            None => true,
                        };
                        if due && self.git_tx.try_send((pane.id, cwd.clone())).is_ok() {
                            st.git_pending = true;
                            st.git_probe = Some((Instant::now(), cwd));
                        }
                    }
                    let executable = fg.as_ref().map(procinfo::executable);
                    let program = fg
                        .as_ref()
                        .zip(executable.as_deref())
                        .filter(|_| programs.detect)
                        .and_then(|(p, exe)| thurm_config::identify(&program_defs, exe, &p.argv));
                    st.info.program = program.map(ProgramDef::to_match);
                    st.program_name = program.filter(|_| programs.names).map(|d| d.name.clone());
                    let word = st.term.title().map(command_word).unwrap_or("").to_owned();
                    st.program_command =
                        match (program.filter(|_| programs.names), &fg, &executable) {
                            // The command line the shell ran: its word started the program, an
                            // alias or a function included (`lg` for lazygit). Only a program the
                            // shell itself runs: lazygit's editor is not `lg`.
                            (Some(_), Some(p), Some(_))
                                if st
                                    .command_line
                                    .as_deref()
                                    .is_some_and(|c| starts_command(c, &word))
                                    && st
                                        .info
                                        .pid
                                        .is_some_and(|sh| procinfo::parent(p.pid) == Some(sh)) =>
                            {
                                Some(word)
                            }
                            (Some(def), Some(p), Some(exe)) => {
                                let key = (word.clone(), def.id.clone());
                                let named = match &st.command_check {
                                    Some((k, named)) if *k == key => *named,
                                    _ => {
                                        // The shell's PATH when it started, where it looked the word up.
                                        let path = st
                                            .info
                                            .pid
                                            .and_then(|pid| procinfo::env_var(pid, "PATH"))
                                            .or_else(|| std::env::var("PATH").ok());
                                        let named = names_program(
                                            &word,
                                            def,
                                            p,
                                            exe,
                                            &program_defs,
                                            path.as_deref(),
                                        );
                                        st.command_check = Some((key, named));
                                        named
                                    }
                                };
                                named.then_some(word)
                            }
                            _ => None,
                        };
                    st.shell_title = raw_shell_title(&st);
                    st.info.title = pane_title(&st, fg.as_ref());
                    if !daemon_stopping
                        && can_detect_fg
                        && let Some(ref proc_info) = fg
                        && let Some(fg_pgrp) = fg_pgrp
                        && !procinfo::is_shell(&proc_info.name)
                    {
                        let exe = executable.as_deref().unwrap_or("");
                        if st.resume.needs_foreground_probe(proc_info.pid, &proc_info.argv)
                            && program_resume::has_detect_candidate(
                                &resume_rules,
                                exe,
                                &proc_info.argv,
                            )
                        {
                            st.resume
                                .mark_foreground_probed(proc_info.pid, proc_info.argv.clone());
                            fg_probes.push(FgProbe {
                                pane: pane.clone(),
                                fg_pid: proc_info.pid,
                                fg_pgrp,
                                cleared_birth: st.resume.cleared_owner_birth(proc_info.pid),
                                ctx: program_resume::PaneContext {
                                    leader: st.pty.live_leader(),
                                    tty_rdev: st.pty.slave_rdev(),
                                    tty_session: st.pty.terminal_session(),
                                    foreground_pgrp: Some(fg_pgrp),
                                    has_explicit_command: st.command.is_some(),
                                    trusted_shells: Vec::new(),
                                },
                            });
                        }
                    } else {
                        st.resume.clear_foreground_probe();
                    }
                    st.info.foreground = fg;
                    self.type_pending_input(&pane, &mut st);
                    // idle_ms changes every tick; only report it along with other changes, or
                    // every 2 s for clients that display it.
                    let mut cmp = st.info.clone();
                    cmp.idle_ms = before.idle_ms;
                    let info_changed = cmp != before;
                    if !st.agent.is_policy_pending() {
                        if info_changed || programs_changed || tick.is_multiple_of(4) {
                            events.push(Outgoing::pane_info(&mut st));
                        } else if st.shell_title != st.last_broadcast_shell_title {
                            events.push(Outgoing::pane_titles(&mut st));
                        }
                    }
                    // Under the pane's lock, as everywhere: a state taken before a hook's must
                    // not reach clients after it.
                    for ev in events {
                        self.broadcast_outgoing(ev, true);
                    }
                    let should_notify =
                        invalidated || agent_changed || info_changed || programs_changed;
                    (
                        !st.agent_subscribers.is_empty(),
                        transcript_poll,
                        should_notify,
                        recover_attach,
                    )
                };
                if let Some(pending) = recover_attach {
                    pending.commit();
                }
                if should_notify {
                    self.state_notify.notify();
                }
                if let Some((generation, reader)) = transcript_poll {
                    self.schedule_transcript_poll(&pane, generation, reader);
                }
                if poll_agent_stream {
                    self.schedule_agent_stream_delta(&pane);
                } else {
                    sweep_expired_agent_stream(&pane);
                }
                if let Some(mut spool) = pane.clip_spool.try_lock() {
                    spool.purge_expired(Instant::now());
                }
                self.try_queue_idle_suspend(&pane, idle_suspend_secs);
            }
            fg_cache.retain_active(&seen_fg_pids, tick_now);
            screen_cache.retain_panes(&live_pane_ids);
            let mut resume_detected_changed = false;
            if !fg_probes.is_empty() {
                let trusted_shells =
                    program_resume::PaneContext::resolve_trusted_shells(configured_shell.as_deref());
                for mut probe in fg_probes {
                    probe.ctx.trusted_shells = trusted_shells.clone();
                    if let Some(rec) = program_resume::detect_foreground_process(
                        probe.fg_pid,
                        &probe.ctx,
                        &resume_rules,
                    ) && probe.cleared_birth != Some(rec.birth)
                    {
                        let mut st = probe.pane.state.lock();
                        if !st.closed
                            && st.info.alive
                            && st.pty.foreground_pgrp() == Some(probe.fg_pgrp)
                            && st.resume.upsert_detected(rec, Some(probe.fg_pgrp))
                        {
                            resume_detected_changed = true;
                        }
                    }
                }
            }
            let resume_due = self.resume_save_due.swap(false, Ordering::Relaxed);
            let now = Instant::now();
            self.sweep_expired_undo_quarantine_at(now);
            self.sweep_expired_shares();
            {
                self.resume_tickets.lock().retain(|t| t.expires > now);
            }
            if self.shutting_down.load(Ordering::Acquire) {
                self.flush_todos();
                self.flush_policy_audit();
                break;
            }
            if self.todo_save_pending.load(Ordering::Acquire) {
                self.schedule_todo_save();
            }
            if self.policy_audit_save_pending.load(Ordering::Acquire) {
                self.schedule_policy_audit_save();
            }
            if self.store.is_some() && (resume_expired || resume_due || resume_detected_changed) {
                // A record came or went: saved now, and again a second later if that fails.
                self.schedule_save(true);
                last_save = Instant::now();
            } else if self.store.is_some()
                && (self.session_dirty.load(Ordering::Relaxed)
                    && last_save.elapsed() > Duration::from_secs(1)
                    || last_save.elapsed() > interval)
            {
                self.schedule_save(false);
                last_save = Instant::now();
            }
            let idle_exit = self.config.read().session.daemon_idle_exit_secs;
            if idle_exit > 0
                && self.panes.lock().is_empty()
                && self.undo_quarantine.is_empty()
                && self.clients.lock().is_empty()
                && self.last_activity.lock().elapsed() > Duration::from_secs(idle_exit)
            {
                log::info!("idle, exiting");
                self.close_launch_admission();
                self.shutdown.store(true, Ordering::Release);
                self.wake_shutdown_waiters();
                self.state_notify.notify();
            }
        }
    }

    /// Types a restored pane's pending resume line once it is due (see `pending_input`). Not
    /// while an upgrade hands the panes over (the next image resumes nothing pending); it
    /// stays for this monitor if the upgrade gives up.
    pub(super) fn type_pending_input(&self, pane: &Arc<Pane>, st: &mut PaneState) {
        if self.handing_over.load(Ordering::SeqCst) {
            return;
        }
        if let Some((due, _)) = &st.pending_input
            && Instant::now() >= *due
            && let Some((_, input)) = st.pending_input.take()
        {
            // Typed only into the pane's own shell, waiting in the foreground, and
            // never after someone typed: a startup job would read it as input, and
            // a half-typed line would run with it.
            let shell_waits = st.info.foreground.as_ref().is_some_and(|p| {
                procinfo::is_shell(&p.name)
                    && (st.info.pid == Some(p.pid) || procinfo::parent(p.pid) == st.info.pid)
            });
            let typed = st.typed || pane.typed_flag.load(Ordering::Acquire);
            if shell_waits && !typed {
                pane.write(input);
            } else if !typed && st.pending_waits < PENDING_INPUT_WAITS {
                // The shell isn't up yet (slow startup files run something in the
                // foreground): wait for it, or for its first prompt.
                st.pending_waits += 1;
                st.pending_input = Some((Instant::now() + Duration::from_secs(1), input));
            } else {
                self.resume_tickets.lock().retain(|t| t.pane != pane.id);
                st.note_activity();
                st.cancel_suspending();
                st.term
                    .print("\r\n[automatic resume skipped: the terminal was busy]\r\n");
                st.invalidate_ring();
            }
        }
    }

    pub(super) fn wait(
        &self,
        client: u64,
        pane: PaneId,
        until: WaitCondition,
        timeout_ms: Option<u64>,
    ) -> Result<WaitOutcome, String> {
        let deadline =
            timeout_ms.and_then(|t| Instant::now().checked_add(Duration::from_millis(t)));
        let regex = match &until {
            WaitCondition::Match { regex } => {
                Some(regex::Regex::new(regex).map_err(|e| e.to_string())?)
            }
            _ => None,
        };
        // Conditions about "becoming" free need the pane to have been busy first, otherwise
        // `wait --prompt` right after `send` would return before the command even started.
        let started = Instant::now();
        // The screen is only searched again after new output.
        let mut matched: Option<(u64, bool)> = None;
        let _waiter = self.state_notify.register();
        loop {
            let seen = self.state_notify.snapshot();
            // Nobody is left to tell (the client disconnected), or share revoked/out-of-scope.
            let Some(c) = self.clients.lock().get(&client).cloned() else {
                return Ok(WaitOutcome::Timeout);
            };
            if c.is_share_or_pending() && !c.share_permits_pane_cached(pane) {
                return Err("not allowed for this share".into());
            }
            let Some(p) = self.pane(pane) else {
                return Ok(WaitOutcome::Exited { code: None });
            };
            let hint_wake: Option<Instant> = {
                let st = p.state.lock();
                if !st.info.alive {
                    return Ok(WaitOutcome::Exited {
                        code: st.info.exit_code,
                    });
                }
                let settle = started.elapsed() > Duration::from_millis(300);
                let mut wake = None;
                let ok = match &until {
                    WaitCondition::Idle { quiet_ms } => {
                        let quiet = Duration::from_millis(*quiet_ms);
                        if st.term.last_output.elapsed() >= quiet {
                            true
                        } else {
                            wake = st.term.last_output.checked_add(quiet);
                            false
                        }
                    }
                    WaitCondition::Prompt => {
                        if !settle {
                            wake = started.checked_add(Duration::from_millis(301));
                        }
                        settle && st.info.at_prompt
                    }
                    WaitCondition::Exit => false,
                    WaitCondition::Match { .. } => {
                        let generation = st.term.generation();
                        match matched {
                            Some((g, hit)) if g == generation => hit,
                            _ => {
                                let hit = regex
                                    .as_ref()
                                    .is_some_and(|r| r.is_match(&st.term.screen_text()));
                                matched = Some((generation, hit));
                                hit
                            }
                        }
                    }
                    WaitCondition::AgentStatus(want) => st.agent.state().is_some_and(|a| {
                        // Finished either way.
                        a.status == *want
                            || (*want == AgentStatus::Done && a.status == AgentStatus::Error)
                    }),
                    WaitCondition::AgentFree => {
                        if !settle {
                            wake = started.checked_add(Duration::from_millis(301));
                        }
                        settle
                            && match st.agent.state() {
                                Some(a) => a.status != AgentStatus::Working,
                                None => st.info.at_prompt,
                            }
                    }
                };
                if ok {
                    return Ok(WaitOutcome::Satisfied);
                }
                wake
            };
            let now = Instant::now();
            if deadline.is_some_and(|d| now >= d) {
                return Ok(WaitOutcome::Timeout);
            }
            let mut wake_at = now + Duration::from_millis(500);
            if let Some(d) = deadline {
                wake_at = wake_at.min(d);
            }
            if let Some(h) = hint_wake {
                wake_at = wake_at.min(h);
            }
            self.state_notify.wait_until(seen, wake_at);
        }
    }
}

#[cfg(test)]
mod monitor_cache_tests {
    use super::*;

    fn id(birth: u64, name: &str) -> procinfo::ProcessIdentity {
        id_with_gen(birth, name, 1)
    }

    fn id_with_gen(birth: u64, name: &str, exec_gen: u32) -> procinfo::ProcessIdentity {
        let mut comm = [0u8; 32];
        let b = name.as_bytes();
        let n = b.len().min(comm.len());
        comm[..n].copy_from_slice(&b[..n]);
        procinfo::ProcessIdentity {
            birth,
            comm,
            exec_gen,
        }
    }

    fn pinfo(pid: u32, name: &str) -> thurm_proto::ProcessInfo {
        thurm_proto::ProcessInfo {
            pid,
            name: name.into(),
            argv: vec![name.into()],
        }
    }

    #[test]
    fn fg_cache_hits_on_same_identity_and_invalidates_on_birth_or_exec_change() {
        let mut cache = FgProcessCache::default();
        let t0 = Instant::now();
        let mut fetches = 0usize;

        let first = cache.get_or_fetch(
            42,
            t0,
            |_| Some(id(100, "zsh")),
            |pid| {
                fetches += 1;
                Some(pinfo(pid, "zsh"))
            },
        );
        assert_eq!(first.as_ref().map(|p| p.name.as_str()), Some("zsh"));
        assert_eq!(fetches, 1);

        // Same pid, birth, comm within TTL: cache hit.
        let second = cache.get_or_fetch(
            42,
            t0 + Duration::from_millis(500),
            |_| Some(id(100, "zsh")),
            |pid| {
                fetches += 1;
                Some(pinfo(pid, "wrong"))
            },
        );
        assert_eq!(second.as_ref().map(|p| p.name.as_str()), Some("zsh"));
        assert_eq!(fetches, 1);

        // PID reuse (different birth): cache miss.
        let reused = cache.get_or_fetch(
            42,
            t0 + Duration::from_millis(1000),
            |_| Some(id(200, "zsh")),
            |pid| {
                fetches += 1;
                Some(pinfo(pid, "bash"))
            },
        );
        assert_eq!(reused.as_ref().map(|p| p.name.as_str()), Some("bash"));
        assert_eq!(fetches, 2);

        // In-place exec (same birth, new comm): cache miss.
        let execed = cache.get_or_fetch(
            42,
            t0 + Duration::from_millis(1500),
            |_| Some(id(200, "claude")),
            |pid| {
                fetches += 1;
                Some(pinfo(pid, "claude"))
            },
        );
        assert_eq!(execed.as_ref().map(|p| p.name.as_str()), Some("claude"));
        assert_eq!(fetches, 3);

        // TTL expiry: cache miss.
        let expired = cache.get_or_fetch(
            42,
            t0 + Duration::from_millis(1500) + FG_CACHE_TTL,
            |_| Some(id(200, "claude")),
            |pid| {
                fetches += 1;
                Some(pinfo(pid, "claude"))
            },
        );
        assert_eq!(expired.as_ref().map(|p| p.name.as_str()), Some("claude"));
        assert_eq!(fetches, 4);
    }

    #[test]
    fn fg_cache_refreshes_argv_across_same_name_exec() {
        let defs = thurm_config::builtin_agents();
        let claude = defs.iter().find(|d| d.kind == "claude").expect("claude def");

        // 1. Platform without exec generation (Linux, where `process_identity` returns `None`):
        //    never caches argv, so same-name execs (both interpreters and short-named native
        //    binaries) refresh immediately on the next tick.
        let mut cache = FgProcessCache::default();
        let t0 = Instant::now();
        let mut fetches = 0usize;

        let before = cache
            .get_or_fetch(
                77,
                t0,
                |_| None,
                |pid| {
                    fetches += 1;
                    Some(thurm_proto::ProcessInfo {
                        pid,
                        name: "node".into(),
                        argv: vec!["node".into(), "server.js".into()],
                    })
                },
            )
            .unwrap();
        assert!(!claude.matches(&before.name, &before.argv));
        assert_eq!(fetches, 1);

        let after = cache
            .get_or_fetch(
                77,
                t0 + Duration::from_millis(500),
                |_| None,
                |pid| {
                    fetches += 1;
                    Some(thurm_proto::ProcessInfo {
                        pid,
                        name: "node".into(),
                        argv: vec![
                            "node".into(),
                            "/usr/local/lib/node_modules/@anthropic-ai/claude-code/cli.js".into(),
                        ],
                    })
                },
            )
            .unwrap();
        assert!(
            claude.matches(&after.name, &after.argv),
            "same-name interpreter exec must refresh argv without waiting for TTL"
        );
        assert_eq!(fetches, 2);

        // Short-named native process changing argv also refreshes without caching.
        let native1 = cache
            .get_or_fetch(
                78,
                t0,
                |_| None,
                |pid| {
                    fetches += 1;
                    Some(thurm_proto::ProcessInfo {
                        pid,
                        name: "sh".into(),
                        argv: vec!["sh".into(), "-c".into(), "sleep 1".into()],
                    })
                },
            )
            .unwrap();
        let native2 = cache
            .get_or_fetch(
                78,
                t0 + Duration::from_millis(500),
                |_| None,
                |pid| {
                    fetches += 1;
                    Some(thurm_proto::ProcessInfo {
                        pid,
                        name: "sh".into(),
                        argv: vec!["sh".into(), "-c".into(), "claude".into()],
                    })
                },
            )
            .unwrap();
        assert_ne!(native1.argv, native2.argv);
        assert_eq!(fetches, 4);
        assert!(cache.entries.is_empty());

        // 2. Platform with exec generation (macOS): hits cache while exec_gen is unchanged and
        //    refreshes immediately when exec_gen advances on a same-name exec.
        let mut mac_cache = FgProcessCache::default();
        let mut mac_fetches = 0usize;
        let m1 = mac_cache
            .get_or_fetch(
                88,
                t0,
                |_| Some(id_with_gen(600, "node", 10)),
                |pid| {
                    mac_fetches += 1;
                    Some(thurm_proto::ProcessInfo {
                        pid,
                        name: "node".into(),
                        argv: vec!["node".into(), "server.js".into()],
                    })
                },
            )
            .unwrap();
        assert!(!claude.matches(&m1.name, &m1.argv));
        assert_eq!(mac_fetches, 1);

        // Unchanged exec_gen: cache hit even for an interpreter.
        let m2 = mac_cache
            .get_or_fetch(
                88,
                t0 + Duration::from_millis(500),
                |_| Some(id_with_gen(600, "node", 10)),
                |_| {
                    mac_fetches += 1;
                    unreachable!("unchanged exec_gen should hit cache")
                },
            )
            .unwrap();
        assert_eq!(m2, m1);
        assert_eq!(mac_fetches, 1);

        // Incremented exec_gen (same PID, birth, comm): immediate refresh.
        let m3 = mac_cache
            .get_or_fetch(
                88,
                t0 + Duration::from_millis(1000),
                |_| Some(id_with_gen(600, "node", 11)),
                |pid| {
                    mac_fetches += 1;
                    Some(thurm_proto::ProcessInfo {
                        pid,
                        name: "node".into(),
                        argv: vec![
                            "node".into(),
                            "/usr/local/lib/node_modules/@anthropic-ai/claude-code/cli.js".into(),
                        ],
                    })
                },
            )
            .unwrap();
        assert!(claude.matches(&m3.name, &m3.argv));
        assert_eq!(mac_fetches, 2);
    }

    #[test]
    fn fg_cache_evicts_on_none_identify_or_fetch_and_enforces_capacity_and_retain() {
        let mut cache = FgProcessCache::default();
        let t0 = Instant::now();
        let mut fetches = 0usize;

        // Populate entry for pid 10.
        let initial = cache.get_or_fetch(
            10,
            t0,
            |_| Some(id(100, "zsh")),
            |pid| {
                fetches += 1;
                Some(pinfo(pid, "zsh"))
            },
        );
        assert_eq!(initial.as_ref().map(|p| p.name.as_str()), Some("zsh"));
        assert!(cache.entries.contains_key(&10));
        assert_eq!(fetches, 1);

        // identify(pid) == None evicts stale entry and runs uncached fetch.
        let uncached = cache.get_or_fetch(
            10,
            t0 + Duration::from_millis(100),
            |_| None,
            |pid| {
                fetches += 1;
                Some(pinfo(pid, "fallback"))
            },
        );
        assert_eq!(uncached.as_ref().map(|p| p.name.as_str()), Some("fallback"));
        assert!(!cache.entries.contains_key(&10));
        assert_eq!(fetches, 2);

        // Re-populate pid 10, then simulate fetch(pid) == None on identity change: evicts stale entry.
        cache.get_or_fetch(10, t0, |_| Some(id(100, "zsh")), |pid| Some(pinfo(pid, "zsh")));
        assert!(cache.entries.contains_key(&10));
        let gone = cache.get_or_fetch(
            10,
            t0 + Duration::from_millis(200),
            |_| Some(id(200, "exited")),
            |_| None,
        );
        assert_eq!(gone, None);
        assert!(!cache.entries.contains_key(&10));

        // retain_active drops inactive entries and expired active entries.
        cache.get_or_fetch(1, t0, |_| Some(id(1, "a")), |pid| Some(pinfo(pid, "a")));
        cache.get_or_fetch(
            2,
            t0 + Duration::from_secs(3),
            |_| Some(id(2, "b")),
            |pid| Some(pinfo(pid, "b")),
        );
        cache.get_or_fetch(
            3,
            t0 + Duration::from_secs(3),
            |_| Some(id(3, "c")),
            |pid| Some(pinfo(pid, "c")),
        );
        let active: HashSet<u32> = [1, 2].into_iter().collect();
        cache.retain_active(&active, t0 + FG_CACHE_TTL);
        assert!(!cache.entries.contains_key(&1), "expired active pid dropped");
        assert!(cache.entries.contains_key(&2), "fresh active pid retained");
        assert!(!cache.entries.contains_key(&3), "inactive pid dropped");

        // Capacity eviction at FG_CACHE_MAX_ENTRIES keeps map bounded.
        let mut bounded = FgProcessCache::default();
        for pid in 1..=(FG_CACHE_MAX_ENTRIES as u32) {
            bounded.get_or_fetch(
                pid,
                t0,
                |p| Some(id(p as u64, "proc")),
                |p| Some(pinfo(p, "proc")),
            );
        }
        assert_eq!(bounded.entries.len(), FG_CACHE_MAX_ENTRIES);
        // Inserting one more fresh entry at cap leaves the 256 warm entries intact (no thrash).
        let overflow = bounded.get_or_fetch(
            (FG_CACHE_MAX_ENTRIES + 1) as u32,
            t0,
            |p| Some(id(p as u64, "new")),
            |p| Some(pinfo(p, "new")),
        );
        assert_eq!(
            overflow.as_ref().map(|p| p.pid),
            Some((FG_CACHE_MAX_ENTRIES + 1) as u32)
        );
        assert_eq!(bounded.entries.len(), FG_CACHE_MAX_ENTRIES);
        assert!(bounded.entries.contains_key(&1));
        assert!(!bounded.entries.contains_key(&((FG_CACHE_MAX_ENTRIES + 1) as u32)));
    }

    #[test]
    fn screen_cache_reuses_same_generation_and_upgrades_for_ai() {
        let mut cache = ScreenTextCache::default();
        let mut extracts = 0usize;

        let (s1, t1) = cache.get_or_extract(1, 10, false, || {
            extracts += 1;
            "line1\nline2\n".into()
        });
        assert_eq!(s1, "");
        assert_eq!(t1, "line1\nline2");
        assert_eq!(extracts, 1);

        // Same generation, still no full screen needed: cache hit.
        let (s2, t2) = cache.get_or_extract(1, 10, false, || {
            extracts += 1;
            "should not run".into()
        });
        assert_eq!(s2, "");
        assert_eq!(t2, "line1\nline2");
        assert_eq!(extracts, 1);

        // Same generation, AI enabled (needs full screen): upgrades cleanly.
        let (s3, t3) = cache.get_or_extract(1, 10, true, || {
            extracts += 1;
            "line1\nline2\n".into()
        });
        assert_eq!(s3, "line1\nline2\n");
        assert_eq!(t3, "line1\nline2");
        assert_eq!(extracts, 2);

        // Same generation, AI disabled (need_full_screen true -> false): hits without re-extracting,
        // clears cached full screen, and returns ("", tail).
        let (s3_down, t3_down) = cache.get_or_extract(1, 10, false, || {
            extracts += 1;
            "should not run".into()
        });
        assert_eq!(s3_down, "");
        assert_eq!(t3_down, "line1\nline2");
        assert_eq!(extracts, 2);
        assert!(cache.entries.get(&1).unwrap().screen.is_none());

        // Re-enabling AI on the same generation re-extracts because cached full screen was cleared.
        let (s3_up, t3_up) = cache.get_or_extract(1, 10, true, || {
            extracts += 1;
            "line1\nline2\n".into()
        });
        assert_eq!(s3_up, "line1\nline2\n");
        assert_eq!(t3_up, "line1\nline2");
        assert_eq!(extracts, 3);

        // Generation advances: re-extracts.
        let (s4, t4) = cache.get_or_extract(1, 11, false, || {
            extracts += 1;
            "updated\n".into()
        });
        assert_eq!(s4, "");
        assert_eq!(t4, "updated");
        assert_eq!(extracts, 4);

        // remove() and retain_panes() drop only targeted panes.
        cache.get_or_extract(2, 1, false, || "pane2\n".into());
        cache.get_or_extract(3, 1, false, || "pane3\n".into());
        cache.remove(2);
        assert!(!cache.entries.contains_key(&2));
        assert!(cache.entries.contains_key(&1));
        assert!(cache.entries.contains_key(&3));

        let live: HashSet<PaneId> = [3].into_iter().collect();
        cache.retain_panes(&live);
        assert!(!cache.entries.contains_key(&1));
        assert!(cache.entries.contains_key(&3));
    }
}
