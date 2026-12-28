//! State for prompt submission and completion checks.

use std::time::Instant;

use thurm_proto::{AgentPromptOutcome, AgentState, AgentStatus};

#[derive(Default, Debug)]
pub struct PromptTracker {
    identity: Option<(Option<u32>, String, Option<String>)>,
    instance: u64,
    activity: u64,
    working: bool,
    provisional_screen_turn: bool,
    pending: bool,
    first_codex: Option<FirstCodex>,
}

// Only the pending reservation that wrote to Idle Codex before any hooks can acquire
// its first session. A restored duplicate latch alone carries no such authority.
#[derive(Debug)]
enum FirstCodex {
    AwaitSession(Instant),
    AwaitSubmit,
    Submitted,
}

#[derive(Clone, Copy, Debug)]
pub struct PromptToken {
    instance: u64,
    activity: u64,
}

impl PromptTracker {
    pub fn expect_codex_session(&mut self, deadline: Instant) {
        self.first_codex = Some(FirstCodex::AwaitSession(deadline));
    }

    pub fn tracking_first_codex(&self) -> bool {
        self.first_codex.is_some()
    }

    pub fn awaiting_codex_session(&self) -> bool {
        matches!(self.first_codex, Some(FirstCodex::AwaitSession(_)))
    }

    pub fn cancel_session_binding(&mut self, token: PromptToken) {
        if self.instance == token.instance
            && self.activity == token.activity
            && self.awaiting_codex_session()
        {
            self.first_codex = None;
        }
    }

    pub fn bind_codex_session(&mut self, group: u32, id: &str) -> bool {
        if let Some(FirstCodex::AwaitSession(deadline)) = self.first_codex
            && Instant::now() < deadline
            && let Some((Some(stored), kind, session @ None)) = &mut self.identity
            && *stored == group
            && kind == "codex"
            && !id.trim().is_empty()
        {
            *session = Some(id.to_owned());
            self.provisional_screen_turn = false;
            self.first_codex = Some(FirstCodex::AwaitSubmit);
            return true;
        }
        false
    }

    pub fn check_program(&mut self, group: Option<u32>, kind: &str, root_done: bool) {
        if self.first_codex.is_none() {
            return;
        }
        if !self.identity.as_ref().is_some_and(|(stored, provider, _)| {
            group.is_some_and(|g| g > 0 && Some(g) == *stored) && kind == provider
        }) {
            self.interrupted();
        } else if self.provisional_screen_turn
            && root_done
            && matches!(self.first_codex, Some(FirstCodex::AwaitSession(deadline)) if Instant::now() < deadline)
        {
            // OSC 7501 marks the published state as hooked even without a lifecycle
            // hook. Finish the screen turn here while the report's source is known.
            self.started();
        }
    }

    pub fn hook_turn(&mut self, event: &str, group: Option<u32>, kind: &str, id: Option<&str>) {
        let Some(stage) = &self.first_codex else {
            if event == "prompt-submit" {
                self.started();
            }
            return;
        };
        if event == "stop" && !matches!(stage, FirstCodex::Submitted) {
            return;
        }
        if let Some((Some(stored), provider, Some(session))) = &self.identity
            && group == Some(*stored)
            && kind == provider
            && id == Some(session.as_str())
        {
            match (stage, event) {
                // A matching stop may overtake the submit's off-lock transcript poll
                // or arrive while OSC 7501 still masks the hook's Working status.
                (FirstCodex::Submitted, "stop") => self.started(),
                // Don't expose a counted turn alongside the pre-submit Idle state.
                (FirstCodex::AwaitSubmit, "prompt-submit") => {
                    self.first_codex = Some(FirstCodex::Submitted)
                }
                _ => self.interrupted(),
            }
        } else {
            self.interrupted();
        }
    }

    pub fn reset(&mut self) {
        self.first_codex = None;
        self.instance = self.instance.wrapping_add(1);
        self.pending = false;
        self.working = false;
        self.provisional_screen_turn = false;
    }

    pub fn observe(&mut self, pgrp: Option<u32>, state: Option<&AgentState>) {
        let identity = state.map(|s| (pgrp, s.kind.clone(), s.session_id.clone()));
        if identity != self.identity {
            self.reset();
            self.identity = identity;
        }
        let working = state.is_some_and(|s| s.status == AgentStatus::Working);
        let screen_only = state.is_some_and(|s| !s.hooked);
        // A PTY echo can look busy before SessionStart. Keep the reservation until
        // a hook takes over or a screen-only turn reaches its next non-working state.
        let screen_finished = self.provisional_screen_turn && screen_only && !working;
        let screen_started = screen_only && working && !self.working;
        if !working && (screen_only || !self.awaiting_codex_session()) {
            self.provisional_screen_turn = false;
        } else if screen_started {
            self.provisional_screen_turn = self.awaiting_codex_session();
        }
        let confirmed = matches!(self.first_codex, Some(FirstCodex::Submitted))
            && state.is_some_and(|s| {
                matches!(s.status, AgentStatus::Working | AgentStatus::NeedsInput)
            });
        if (screen_started && !self.provisional_screen_turn) || screen_finished || confirmed {
            self.started();
        }
        self.working = working;
    }

    pub fn interrupted(&mut self) {
        self.first_codex = None;
        self.instance = self.instance.wrapping_add(1);
    }

    pub fn started(&mut self) {
        self.provisional_screen_turn = false;
        self.first_codex = None;
        self.activity = self.activity.wrapping_add(1);
        self.pending = false;
    }

    pub fn restore_pending(&mut self) {
        self.provisional_screen_turn = false;
        self.first_codex = None;
        self.pending = true;
    }

    pub fn is_pending(&self) -> bool {
        self.pending
    }

    pub fn reserve(&mut self, status: AgentStatus) -> Result<PromptToken, String> {
        if self.is_pending() {
            return Err("an agent prompt is already pending".into());
        }
        match status {
            AgentStatus::Working => return Err("the agent is working".into()),
            AgentStatus::NeedsInput => {
                return Err("the agent needs input; answer its request first".into());
            }
            AgentStatus::Idle | AgentStatus::Done | AgentStatus::Error => {}
        }
        self.pending = true;
        Ok(PromptToken {
            instance: self.instance,
            activity: self.activity,
        })
    }

    pub fn outcome(
        &self,
        token: PromptToken,
        status: AgentStatus,
    ) -> Result<Option<AgentPromptOutcome>, String> {
        if self.instance != token.instance {
            return Err("the agent instance changed after prompt submission".into());
        }
        let turns = self.activity.wrapping_sub(token.activity);
        if turns > 1 {
            return Err("another agent turn started before the wait completed".into());
        }
        if turns == 1 && status == AgentStatus::NeedsInput {
            return Ok(Some(AgentPromptOutcome::NeedsInput));
        }
        if turns == 1
            && matches!(
                status,
                AgentStatus::Idle | AgentStatus::Done | AgentStatus::Error
            )
        {
            return Ok(Some(AgentPromptOutcome::Completed));
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use thurm_proto::AgentState;

    fn agent(status: AgentStatus, session: &str) -> AgentState {
        AgentState {
            updated_at_ms: None,
            status_since_ms: None,
            name: "Test".into(),
            kind: "test".into(),
            status,
            session_id: Some(session.into()),
            message: None,
            turn_ms: None,
            turns: 0,
            hooked: true,
            topic: None,
            permission: None,
        }
    }

    #[test]
    fn stale_completion_and_concurrent_submission_cannot_pass() {
        let mut tracker = PromptTracker::default();
        tracker.observe(Some(42), Some(&agent(AgentStatus::Done, "one")));
        let token = tracker.reserve(AgentStatus::Done).unwrap();
        assert!(tracker.reserve(AgentStatus::Done).is_err());
        assert_eq!(tracker.outcome(token, AgentStatus::Done), Ok(None));
        assert_eq!(tracker.outcome(token, AgentStatus::Idle), Ok(None));
        tracker.started();
        assert_eq!(
            tracker.outcome(token, AgentStatus::Done),
            Ok(Some(AgentPromptOutcome::Completed))
        );
    }

    #[test]
    fn replacement_process_or_session_cannot_complete_old_wait() {
        for (pid, session) in [(43, "one"), (42, "two")] {
            let mut tracker = PromptTracker::default();
            tracker.observe(Some(42), Some(&agent(AgentStatus::Idle, "one")));
            let token = tracker.reserve(AgentStatus::Idle).unwrap();
            tracker.observe(Some(pid), Some(&agent(AgentStatus::Done, session)));
            tracker.started();
            assert!(tracker.outcome(token, AgentStatus::Done).is_err());
        }
    }

    #[test]
    fn blocked_agents_cannot_accept_prompts() {
        for status in [AgentStatus::NeedsInput, AgentStatus::Working] {
            assert!(PromptTracker::default().reserve(status).is_err());
        }
    }

    #[test]
    fn other_input_invalidates_wait_without_allowing_duplicate_submission() {
        let mut tracker = PromptTracker::default();
        let token = tracker.reserve(AgentStatus::Idle).unwrap();
        tracker.interrupted();
        assert!(tracker.outcome(token, AgentStatus::Done).is_err());
        assert!(tracker.is_pending());
    }

    #[test]
    fn extra_turn_cannot_complete_old_wait() {
        let mut tracker = PromptTracker::default();
        let token = tracker.reserve(AgentStatus::Idle).unwrap();
        tracker.started();
        tracker.started();
        assert!(tracker.outcome(token, AgentStatus::Done).is_err());
    }

    #[test]
    fn needs_input_requires_exactly_one_new_turn() {
        let mut tracker = PromptTracker::default();
        let token = tracker.reserve(AgentStatus::Idle).unwrap();
        assert_eq!(tracker.outcome(token, AgentStatus::NeedsInput), Ok(None));
        tracker.started();
        assert_eq!(
            tracker.outcome(token, AgentStatus::NeedsInput),
            Ok(Some(AgentPromptOutcome::NeedsInput))
        );
        tracker.started();
        assert!(tracker.outcome(token, AgentStatus::NeedsInput).is_err());
    }
}
