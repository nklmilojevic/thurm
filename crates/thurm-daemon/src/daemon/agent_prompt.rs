use super::*;
use crate::agent_prompt::PromptToken;
use thurm_proto::AgentPromptOutcome;

pub(super) struct PromptTicket {
    token: PromptToken,
    process: thurm_proto::ProcessInfo,
    birth: u64,
    deadline: Instant,
}

impl Daemon {
    pub(super) fn submit_agent_prompt(
        self: &Arc<Self>,
        pane: PaneId,
        text: &str,
        timeout_ms: u64,
    ) -> Result<PromptTicket, String> {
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
        let defs = self.agent_defs.read().clone();
        let (detect, idle_after) = {
            let cfg = self.config.read();
            (
                cfg.agents.detect,
                Duration::from_millis(cfg.agents.idle_after_ms),
            )
        };
        let mut probed: Option<(u32, thurm_proto::ProcessInfo, u64)> = None;
        let mut retries = 0u8;
        let ticket = loop {
            let fg_pgrp = {
                let p = self
                    .pane(pane)
                    .ok_or_else(|| format!("no such pane: {pane}"))?;
                let st = p.state.lock();
                if st.is_hidden() {
                    return Err(format!("no such pane: {pane}"));
                }
                if !st.info.alive || st.pending_input.is_some() || st.terminal_attachment.is_some()
                {
                    return Err("pane is not ready for an agent prompt".into());
                }
                st.pty.foreground_pgrp()
            }
            .ok_or("cannot identify the foreground process")?;

            // Probe process metadata strictly outside `pane.state`.
            let (process, birth) = match &probed {
                Some((pg, proc_info, b)) if *pg == fg_pgrp => (proc_info.clone(), *b),
                _ => {
                    let process = procinfo::process_info(fg_pgrp)
                        .ok_or("cannot identify the foreground process")?;
                    if procinfo::is_shell(&process.name) {
                        return Err("the foreground process is a shell, not an agent".into());
                    }
                    let birth = procinfo::process_birth(process.pid)
                        .ok_or("cannot identify the foreground process start time")?;
                    probed = Some((fg_pgrp, process.clone(), birth));
                    (process, birth)
                }
            };

            let polled_transcript = if detect {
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

            let attempt = self.with_awake_pane(pane, |p, st| -> Result<Option<PromptTicket>, String> {
                if !st.info.alive || st.pending_input.is_some() || st.terminal_attachment.is_some()
                {
                    return Err("pane is not ready for an agent prompt".into());
                }
                if st.pty.foreground_pgrp() != Some(fg_pgrp) {
                    return Ok(None);
                }
                if let Some((generation, reader)) = polled_transcript {
                    st.agent.apply_polled_transcript(generation, reader, false);
                }
                let tail = crate::agents::tail(&st.term.screen_text(), 20);
                let idle = st.term.last_output.elapsed();
                st.agent.saw_title(st.term.title());
                let invalidated = st.agent.invalidate_dead_report_owner();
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
                let status = agent.status;
                if agent.permission.is_some() || st.pty.password_mode() {
                    return Err("the pane has an input request; answer it first".into());
                }
                let mut bytes = st.term.paste(text);
                if text.contains('\n') && !bytes.starts_with(b"\x1b[200~") {
                    return Err(
                        "the agent must enable bracketed paste for a multiline prompt".into(),
                    );
                }
                bytes.push(b'\r');
                let token = st.agent.prompt.reserve(status)?;
                st.agent.user_input();
                if !p.try_write(bytes) {
                    st.agent.prompt.reset();
                    return Err("the pane input channel is closed".into());
                }
                self.state_notify.notify();
                Ok(Some(PromptTicket {
                    token,
                    process,
                    birth,
                    deadline: Instant::now() + Duration::from_millis(timeout_ms),
                }))
            })??;

            if let Some(ticket) = attempt {
                break ticket;
            }
            retries += 1;
            if retries >= 3 {
                return Err("the foreground process changed during prompt submission".into());
            }
        };

        // Outside `pane.state`: immediately resolve and cache the transcript path, and
        // register/update the OS transcript watch if any agent subscribers are active.
        if let Some(p) = self.pane(pane) {
            let (source, _) = self.resolve_pane_transcript(&p);
            if self.sync_transcript_watch(&p, source.as_ref().map(|s| s.path.as_path())) {
                self.schedule_agent_stream_delta(&p);
            }
        }
        Ok(ticket)
    }

    pub(super) fn wait_agent_prompt(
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
                if let Some(outcome) = st.agent.prompt.outcome(ticket.token, agent.status)? {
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
