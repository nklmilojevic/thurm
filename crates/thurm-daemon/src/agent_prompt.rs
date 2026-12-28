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
    root_result: Option<PromptToken>,
}

// Only the pending reservation that wrote to Idle Codex before any hooks can acquire
// its first session. A restored duplicate latch alone carries no such authority.
#[derive(Clone, Copy, Debug)]
struct FirstCodex {
    token: PromptToken,
    deadline: Instant,
    stage: Stage,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Stage {
    AwaitSession,
    AwaitSubmit,
    Submitted,
    Counted,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PromptToken {
    instance: u64,
    activity: u64,
}

impl PromptTracker {
    pub fn expect_codex_session(&mut self, deadline: Instant) {
        self.first_codex = Some(FirstCodex {
            token: self.token(),
            deadline,
            stage: Stage::AwaitSession,
        });
    }

    pub fn tracking_first_codex(&self) -> bool {
        self.first_codex.is_some()
    }

    pub fn awaiting_codex_session(&self) -> bool {
        self.first_codex
            .is_some_and(|turn| turn.stage == Stage::AwaitSession)
    }

    pub fn has_root_result(&self) -> bool {
        self.root_result.is_some() && !self.pending
    }

    pub fn cancel_session_binding(&mut self, token: PromptToken) {
        if self.first_codex.is_some_and(|turn| turn.token == token) {
            self.first_codex = None;
        }
        if self.root_result == Some(token) {
            self.root_result = None;
        }
    }

    pub fn bind_codex_session(&mut self, group: u32, id: &str) -> bool {
        if let Some(turn) = &mut self.first_codex
            && turn.stage == Stage::AwaitSession
            && Instant::now() < turn.deadline
            && let Some((Some(stored), kind, session @ None)) = &mut self.identity
            && *stored == group
            && kind == "codex"
            && !id.trim().is_empty()
        {
            *session = Some(id.to_owned());
            self.provisional_screen_turn = false;
            turn.stage = Stage::AwaitSubmit;
            return true;
        }
        false
    }

    pub fn check_program(&mut self, group: Option<u32>, kind: &str, fresh_result: bool) {
        let Some(turn) = self.first_codex else { return };
        if !self.identity.as_ref().is_some_and(|(stored, provider, _)| {
            group.is_some_and(|g| g > 0 && Some(g) == *stored) && kind == provider
        }) {
            self.interrupted();
            return;
        }
        if !fresh_result || Instant::now() >= turn.deadline {
            return;
        }
        match turn.stage {
            Stage::AwaitSession if self.provisional_screen_turn => self.started(),
            Stage::Submitted => self.started(),
            Stage::Counted => self.first_codex = None,
            _ => return,
        }
        // Acknowledgments and child updates can immediately hide this result.
        self.root_result = Some(turn.token);
    }

    pub fn hook_turn(&mut self, event: &str, group: Option<u32>, kind: &str, id: Option<&str>) {
        let Some(turn) = &mut self.first_codex else {
            if event == "prompt-submit" {
                self.started();
            }
            return;
        };
        if event == "stop" && turn.stage == Stage::AwaitSubmit {
            return;
        }
        if let Some((Some(stored), provider, Some(session))) = &self.identity
            && group == Some(*stored)
            && kind == provider
            && id == Some(session.as_str())
        {
            match (turn.stage, event) {
                // A matching stop may overtake the submit's off-lock transcript poll
                // or arrive while OSC 7501 still masks the hook's Working status.
                (Stage::Submitted, "stop") => self.started(),
                (Stage::Counted, "stop") => self.first_codex = None,
                // Don't expose a counted turn alongside the pre-submit Idle state.
                (Stage::AwaitSubmit, "prompt-submit") => turn.stage = Stage::Submitted,
                _ => self.interrupted(),
            }
        } else {
            self.interrupted();
        }
    }

    pub fn reset(&mut self) {
        self.interrupted();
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
        if let Some(turn) = &mut self.first_codex
            && turn.stage == Stage::Submitted
            && state
                .is_some_and(|s| matches!(s.status, AgentStatus::Working | AgentStatus::NeedsInput))
        {
            turn.stage = Stage::Counted;
            self.count_turn();
        } else if (screen_started && !self.provisional_screen_turn) || screen_finished {
            self.started();
        }
        // An overlay can hide the busy screen until its result is acknowledged.
        self.working = working || self.provisional_screen_turn;
    }

    pub fn interrupted(&mut self) {
        self.first_codex = None;
        self.root_result = None;
        self.instance = self.instance.wrapping_add(1);
    }

    pub fn started(&mut self) {
        self.provisional_screen_turn = false;
        self.first_codex = None;
        self.count_turn();
    }

    fn count_turn(&mut self) {
        self.root_result = None;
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
        self.first_codex = None;
        Ok(self.token())
    }

    fn token(&self) -> PromptToken {
        PromptToken {
            instance: self.instance,
            activity: self.activity,
        }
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
        if turns == 1 && self.root_result == Some(token) {
            return Ok(Some(AgentPromptOutcome::Completed));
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

    fn submitted_codex() -> (PromptTracker, PromptToken) {
        let mut tracker = PromptTracker::default();
        let mut state = agent(AgentStatus::Idle, "first");
        state.kind = "codex".into();
        state.session_id = None;
        state.hooked = false;
        tracker.observe(Some(42), Some(&state));
        let token = tracker.reserve(state.status).unwrap();
        tracker.expect_codex_session(Instant::now() + std::time::Duration::from_secs(5));
        assert!(tracker.bind_codex_session(42, "first"));
        tracker.hook_turn("prompt-submit", Some(42), "codex", Some("first"));
        state.session_id = Some("first".into());
        state.hooked = true;
        state.status = AgentStatus::Working;
        tracker.observe(Some(42), Some(&state));
        (tracker, token)
    }

    #[test]
    fn first_codex_prompt_root_result_requires_live_matching_turn() {
        for case in [
            "cancel",
            "expire",
            "retained",
            "wrong group",
            "wrong provider",
            "wrong stop",
        ] {
            let (mut tracker, token) = submitted_codex();
            match case {
                "cancel" => tracker.cancel_session_binding(token),
                "expire" => tracker.first_codex.as_mut().unwrap().deadline = Instant::now(),
                "wrong stop" => tracker.hook_turn("stop", Some(42), "codex", Some("other")),
                _ => {}
            }
            let group = if case == "wrong group" { 43 } else { 42 };
            let kind = if case == "wrong provider" {
                "pi"
            } else {
                "codex"
            };
            tracker.check_program(Some(group), kind, case != "retained");
            assert!(!tracker.has_root_result(), "{case}");
            let outcome = tracker.outcome(token, AgentStatus::Working);
            if case.starts_with("wrong") {
                assert!(outcome.is_err(), "{case}");
            } else {
                assert_eq!(outcome, Ok(None), "{case}");
            }
        }
    }

    #[test]
    fn first_codex_prompt_root_result_is_ticket_scoped() {
        for case in ["replacement", "input", "later turn"] {
            let (mut tracker, token) = submitted_codex();
            tracker.check_program(Some(42), "codex", true);
            assert_eq!(
                tracker.outcome(token, AgentStatus::Working),
                Ok(Some(AgentPromptOutcome::Completed))
            );
            let next = tracker.reserve(AgentStatus::Idle).unwrap();
            assert_eq!(tracker.outcome(next, AgentStatus::Done), Ok(None));
            match case {
                "replacement" => tracker.observe(Some(43), None),
                "input" => tracker.interrupted(),
                _ => tracker.started(),
            }
            assert!(tracker.outcome(token, AgentStatus::Done).is_err(), "{case}");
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
