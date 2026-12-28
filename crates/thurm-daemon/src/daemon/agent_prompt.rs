use super::*;
use crate::agent_prompt::PromptToken;
use thurm_proto::AgentPromptOutcome;

pub(super) struct PromptTicket {
    token: PromptToken,
    first_codex: bool,
    process: thurm_proto::ProcessInfo,
    birth: u64,
    deadline: Instant,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum LauncherPromptOutcome {
    Submitted,
    UserTyped,
    Expired,
}

enum InnerSubmitOutcome {
    Submitted(PromptTicket),
    UserTyped,
    Expired,
}

impl Daemon {
    pub(super) fn submit_agent_prompt(
        self: &Arc<Self>,
        pane: PaneId,
        text: &str,
        timeout_ms: u64,
    ) -> Result<PromptTicket, String> {
        match self.submit_agent_prompt_inner(pane, text, timeout_ms, None)? {
            InnerSubmitOutcome::Submitted(ticket) => Ok(ticket),
            InnerSubmitOutcome::UserTyped | InnerSubmitOutcome::Expired => {
                unreachable!("ordinary AgentPrompt has no launcher guard")
            }
        }
    }

    /// Guarded prompt submission for background launcher initial prompts.
    ///
    /// Atomically checks flushed input metadata, `typed_flag`, `pty_outbox.mu`'s `user_typed`
    /// latch, `deadline`, and that the detected foreground agent matches `expected_kind` before
    /// enqueueing bytes to the PTY so user input (including raw `Request::Input`) or an
    /// unexpected agent process cannot receive the startup prompt.
    pub(super) fn submit_launcher_initial_prompt(
        self: &Arc<Self>,
        pane: PaneId,
        text: &str,
        expected_kind: &str,
        deadline: Instant,
        timeout_ms: u64,
    ) -> Result<LauncherPromptOutcome, String> {
        match self.submit_agent_prompt_inner(
            pane,
            text,
            timeout_ms,
            Some((expected_kind, deadline)),
        )? {
            InnerSubmitOutcome::Submitted(_) => Ok(LauncherPromptOutcome::Submitted),
            InnerSubmitOutcome::UserTyped => Ok(LauncherPromptOutcome::UserTyped),
            InnerSubmitOutcome::Expired => Ok(LauncherPromptOutcome::Expired),
        }
    }

    fn submit_agent_prompt_inner(
        self: &Arc<Self>,
        pane: PaneId,
        text: &str,
        timeout_ms: u64,
        launcher_guard: Option<(&str, Instant)>,
    ) -> Result<InnerSubmitOutcome, String> {
        let launcher_deadline = launcher_guard.map(|(_, deadline)| deadline);
        if !(1..=86_400_000).contains(&timeout_ms) {
            return Err("prompt timeout must be between 1 ms and 24 hours".into());
        }
        if text.trim().is_empty()
            || text
                .chars()
                .any(|c| c.is_control() && !matches!(c, '\n' | '\t'))
        {
            return Err(
                "prompt must contain text and no control characters other than newline or tab"
                    .into(),
            );
        }
        if let Some(deadline) = launcher_deadline
            && Instant::now() >= deadline
        {
            return Ok(InnerSubmitOutcome::Expired);
        }
        let defs = self.agent_defs.read().clone();
        let (detect, idle_after) = {
            let cfg = self.config.read();
            (
                cfg.agents.detect,
                Duration::from_millis(cfg.agents.idle_after_ms),
            )
        };

        // Run the slower title-transcript poll BEFORE probing the foreground target so an exec
        // during the transcript read cannot slip past process identity validation.
        let mut polled_transcript = if detect {
            let snap = self
                .pane(pane)
                .and_then(|p| p.state.lock().agent.snapshot_transcript_for_poll());
            snap.map(|(generation, mut reader)| {
                reader.poll();
                (generation, reader)
            })
        } else {
            None
        };
        let mut retries = 0u8;
        let outcome = loop {
            if let Some(deadline) = launcher_deadline
                && Instant::now() >= deadline
            {
                return Ok(InnerSubmitOutcome::Expired);
            }
            let (raw_pgrp, report_owner) = {
                let p = self
                    .pane(pane)
                    .ok_or_else(|| format!("no such pane: {pane}"))?;
                let mut st = p.state.lock();
                if st.is_hidden() {
                    return Err(format!("no such pane: {pane}"));
                }
                if let Some(deadline) = launcher_deadline {
                    self.flush_pending_meta(&p, &mut st);
                    if st.typed || p.typed_flag.load(Ordering::Acquire) {
                        return Ok(InnerSubmitOutcome::UserTyped);
                    }
                    if Instant::now() >= deadline {
                        return Ok(InnerSubmitOutcome::Expired);
                    }
                }
                if !st.info.alive || st.pending_input.is_some() || st.terminal_attachment.is_some()
                {
                    return Err("pane is not ready for an agent prompt".into());
                }
                (
                    st.pty.terminal_pgrp(),
                    st.agent.active_report_owner_probe(),
                )
            };
            let raw_pgrp = raw_pgrp.ok_or("cannot identify the foreground process")?;

            // Probe proxy traversal, process identity, and report owner strictly outside
            // `pane.state` with fresh metadata on every attempt (never reuse across retries).
            let fg_pgrp = procinfo::behind_proxy(raw_pgrp);
            let process = procinfo::process_info(fg_pgrp)
                .ok_or("cannot identify the foreground process")?;
            if procinfo::is_shell(&process.name) {
                return Err("the foreground process is a shell, not an agent".into());
            }
            let birth = procinfo::process_birth(process.pid)
                .ok_or("cannot identify the foreground process start time")?;
            let report_live = report_owner.map(|(pid, owner_birth)| {
                let group = unsafe { libc::getpgid(pid as i32) };
                (
                    pid,
                    owner_birth,
                    procinfo::process_birth(pid),
                    (group > 0).then_some(group as u32),
                )
            });

            #[cfg(test)]
            {
                let hook = self.test_before_prompt_write_hook.lock().clone();
                if let Some(h) = hook {
                    h(pane);
                }
            }

            let polled = polled_transcript.take();
            let attempt = self.with_awake_pane(
                pane,
                |p, st| -> Result<Option<InnerSubmitOutcome>, String> {
                    if !st.info.alive
                        || st.pending_input.is_some()
                        || st.terminal_attachment.is_some()
                    {
                        return Err("pane is not ready for an agent prompt".into());
                    }
                    if st.pty.terminal_pgrp() != Some(raw_pgrp) {
                        return Ok(None);
                    }
                    if let Some((generation, reader)) = polled {
                        st.agent.apply_polled_transcript(generation, reader, false);
                    }
                    let tail = crate::agents::tail(&st.term.screen_text(), 20);
                    let idle = st.term.last_output.elapsed();
                    st.agent.saw_title(st.term.title());
                    let invalidated =
                        report_live.is_some_and(|(pid, owner_birth, live_birth, live_grp)| {
                            st.agent
                                .apply_report_owner_probe(pid, owner_birth, live_birth, live_grp)
                        });
                    let changed = if detect {
                        st.agent.update_without_transcript_io(
                            &defs,
                            Some(&process),
                            &tail,
                            idle,
                            idle_after,
                        )
                    } else {
                        st.agent.update_report_foreground(Some(&process))
                    }
                    .is_some();
                    st.info.foreground = Some(process.clone());
                    if invalidated || changed {
                        st.info.agent = st.agent.state().cloned();
                        st.info.title = pane_title(st, Some(&process));
                        self.broadcast_pane_info(st, false);
                    }
                    let agent = st.agent.state().ok_or("no agent is running in this pane")?;
                    if let Some((expected_kind, _)) = launcher_guard
                        && agent.kind != expected_kind
                    {
                        return Err(format!(
                            "waiting for expected agent {expected_kind:?}, saw {:?}",
                            agent.kind
                        ));
                    }
                    let status = st.agent.prompt_admission_status(agent);
                    if agent.permission.is_some() || st.pty.password_mode() {
                        return Err("the pane has an input request; answer it first".into());
                    }
                    let mut bytes = if launcher_deadline.is_some() {
                        // Background launcher retries must not clear selection or scroll the viewport.
                        thurm_term::keys::paste(
                            text,
                            st.term
                                .mode()
                                .contains(thurm_term::TermMode::BRACKETED_PASTE),
                        )
                    } else {
                        st.term.paste(text)
                    };
                    if text.contains('\n') && !bytes.starts_with(b"\x1b[200~") {
                        return Err(
                            "the agent must enable bracketed paste for a multiline prompt".into(),
                        );
                    }
                    bytes.push(b'\r');

                    // Intentional short revalidation inside the write critical section: verify both
                    // the outer PTY foreground group (`terminal_pgrp`) and the resolved inner job
                    // behind any PTY proxy (`foreground_pgrp`), plus live `(pid, name, argv, birth)`,
                    // immediately before reserving and writing.
                    let live_matches = st.pty.terminal_pgrp() == Some(raw_pgrp)
                        && st.pty.foreground_pgrp() == Some(fg_pgrp)
                        && procinfo::process_info(fg_pgrp).as_ref() == Some(&process)
                        && procinfo::process_birth(process.pid) == Some(birth);
                    if !live_matches {
                        return Ok(None);
                    }

                    if let Some(deadline) = launcher_deadline {
                        self.flush_pending_meta(p, st);
                        if st.typed || p.typed_flag.load(Ordering::Acquire) {
                            return Ok(Some(InnerSubmitOutcome::UserTyped));
                        }
                        if Instant::now() >= deadline {
                            return Ok(Some(InnerSubmitOutcome::Expired));
                        }
                    }

                    let token = st.agent.prompt.reserve(status)?;
                    if let Some(deadline) = launcher_deadline {
                        match p.try_write_launcher_prompt(bytes, deadline) {
                            GuardedWriteOutcome::Admitted => {}
                            GuardedWriteOutcome::UserTyped => {
                                st.agent.prompt.reset();
                                return Ok(Some(InnerSubmitOutcome::UserTyped));
                            }
                            GuardedWriteOutcome::Expired => {
                                st.agent.prompt.reset();
                                return Ok(Some(InnerSubmitOutcome::Expired));
                            }
                            GuardedWriteOutcome::Closed => {
                                st.agent.prompt.reset();
                                return Err("the pane input channel is closed".into());
                            }
                        }
                    } else if p.try_write_user_input(bytes) {
                        st.typed = true;
                    } else {
                        st.agent.prompt.reset();
                        return Err("the pane input channel is closed".into());
                    }
                    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
                    if launcher_deadline.is_none()
                        && (!st.agent.program_reported() || st.programs_pgrp == Some(fg_pgrp))
                    {
                        st.agent.prompt_admitted(deadline);
                    }
                    st.agent.user_input();
                    self.state_notify.notify();
                    Ok(Some(InnerSubmitOutcome::Submitted(PromptTicket {
                        token,
                        first_codex: st.agent.prompt.awaiting_codex_session(),
                        process,
                        birth,
                        deadline,
                    })))
                },
            )??;

            if let Some(outcome) = attempt {
                break outcome;
            }
            retries += 1;
            if retries >= 3 {
                return Err("the foreground process changed during prompt submission".into());
            }
        };

        // Queue transcript resolution and watch sync asynchronously on `agent_stream_pool` so
        // `PromptTicket` returns immediately without spending its wait deadline on directory walks.
        if matches!(outcome, InnerSubmitOutcome::Submitted(_))
            && let Some(p) = self.pane(pane)
        {
            self.schedule_prompt_transcript_discovery(&p);
        }
        Ok(outcome)
    }

    pub(super) fn wait_agent_prompt(
        &self,
        client: u64,
        pane: PaneId,
        ticket: PromptTicket,
    ) -> Result<AgentPromptOutcome, String> {
        let token = ticket.token;
        let outcome = self.wait_agent_prompt_inner(client, pane, ticket);
        if !matches!(
            outcome,
            Ok(AgentPromptOutcome::Completed | AgentPromptOutcome::NeedsInput)
        ) && let Some(p) = self.pane(pane)
        {
            p.state.lock().agent.prompt.cancel_session_binding(token);
        }
        outcome
    }

    fn wait_agent_prompt_inner(
        &self,
        client: u64,
        pane: PaneId,
        ticket: PromptTicket,
    ) -> Result<AgentPromptOutcome, String> {
        let _waiter = self.state_notify.register();
        loop {
            let seen = self.state_notify.snapshot();
            if !self.clients.lock().contains_key(&client) || Instant::now() >= ticket.deadline {
                return Ok(AgentPromptOutcome::Timeout);
            }
            let Some(pane) = self.pane(pane) else {
                return Ok(AgentPromptOutcome::Exited);
            };
            {
                let mut st = pane.state.lock();
                if st.is_hidden() {
                    return Ok(AgentPromptOutcome::Exited);
                }
                self.flush_pending_meta(&pane, &mut st);
                if st.terminal_attachment.is_some() {
                    return Err("pane input belongs to an attached terminal".into());
                }
                if st.agent.invalidate_dead_report_owner() {
                    st.info.agent = st.agent.state().cloned();
                    self.broadcast_pane_info(&mut st, false);
                }
                if !st.info.alive {
                    return Ok(AgentPromptOutcome::Exited);
                }
                let process = st.pty.foreground_pgrp().and_then(procinfo::process_info);
                if process.as_ref() != Some(&ticket.process)
                    || procinfo::process_birth(ticket.process.pid) != Some(ticket.birth)
                {
                    return Err("the foreground process changed after prompt submission".into());
                }
                let agent = st
                    .agent
                    .state()
                    .ok_or("the agent exited after prompt submission")?;
                let status = if ticket.first_codex {
                    st.agent.prompt_status(agent)
                } else {
                    agent.status
                };
                if let Some(outcome) = st.agent.prompt.outcome(ticket.token, status)? {
                    return Ok(outcome);
                }
            }
            let now = Instant::now();
            if now >= ticket.deadline {
                return Ok(AgentPromptOutcome::Timeout);
            }
            let wake_at = ticket.deadline.min(now + Duration::from_millis(250));
            self.state_notify.wait_until(seen, wake_at);
        }
    }
}
