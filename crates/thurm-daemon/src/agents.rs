//! Coding-agent detection and status tracking.
//!
//! Agents run in plain PTYs; we look at the pane's foreground process to recognize them and
//! at the screen / output activity to infer whether they are working, idle or waiting for the
//! user. Programs' own notifications (OSC 9/99/777) also flag "needs input",
//! except for response previews from Codex with structured turn reporting.
//!
//! Agents with hooks installed (`thurm hooks install`) report their state directly through
//! `thurm agent-hook`; while the hooked agent is in the foreground that state wins over the
//! screen heuristics, and adds a session id, a Done state and turn timing.
//!
//! A program that reports its own status (OSC 7501, see [`program`]) is believed over both.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use thurm_config::{AgentDef, NoticeState};
use thurm_proto::{AgentState, AgentStatus, ProcessInfo};

use crate::transcript::TitleReader;

pub mod hook_handoff;
pub mod program;
pub mod prompt_handoff;
pub mod reporting;

#[derive(Default, Debug)]
pub struct AgentTracker {
    current: Option<AgentState>,
    pub prompt: crate::agent_prompt::PromptTracker,
    /// Kind of the last agent seen (kept after it exits, used for resume on restore).
    pub last_kind: Option<String>,
    /// Set by a program notification; cleared when the user types.
    attention_flag: bool,
    /// A generic OSC is an attention signal only for unstructured Codex.
    /// Keep it separate so a later turn report never clears a real request.
    codex_preview_pending: bool,
    /// The writer of the root record, independent of named task updates.
    pub(crate) program_root_pgrp: Option<u32>,
    since: Option<Instant>,
    hook: Option<HookState>,
    /// The pane's foreground process group, as last seen (monitor tick or hook event).
    fg_pgrp: Option<u32>,
    /// The pane's window title, as last seen.
    title: Option<String>,
    /// The agent (process group, kind) that showed its working spinner in the title: while it
    /// runs, the title says when it works.
    title_spun: Option<(Option<u32>, String)>,
    /// Show the transcript's session title as the topic (`agents.session_titles`).
    pub titles: bool,
    /// Session title reported directly by the agent (`thurm agent title`).
    session_title: Option<String>,
    /// Bumped whenever the agent or its status changes: what the model said about one
    /// status (a request, a finished turn) must not stick to the next.
    episode: u64,
    ai: AiNotes,
    report_owner: Option<reporting::ReportOwner>,
    report_resume: Option<Vec<String>>,
    retired_report_instances: std::collections::HashSet<String>,
    /// What the pane's programs reported about themselves, when it decides the status.
    program: Option<program::ProgramLead>,
    /// The unseen root report when a named task leads the pane.
    hidden_root: Option<program::ProgramLead>,
    /// The current state stands for a program only known from its report.
    from_program: bool,
    /// The current state before the program's report overrides it: what to fall back to once
    /// the report is gone.
    plain: Option<AgentState>,
    /// What the screen said for sure at the last `update` (see `with_hook`).
    screen_certain: Option<AgentStatus>,
    /// What the screen's patterns said at the last `update`, and what they said when a Stop
    /// came: it is the finished turn's until it leaves the screen, the user sends a prompt or
    /// another hook event comes.
    screen_seen: Option<AgentStatus>,
    stop_signal: Option<AgentStatus>,
    /// The foreground process group the current status start belongs to: another process of
    /// the same kind is another run, with its own start. None for a program's report.
    status_instance: Option<u32>,
    /// A session-start hook came since the state was last set: a new session starts anew.
    session_started: bool,
    /// Monotonic floor for `AgentState::updated_at_ms` across transitions and `None` gaps so
    /// replaced waiting episodes always emit a strictly greater marker.
    last_updated_at_ms: Option<u64>,
    /// Monotonic floor for `AgentState::status_since_ms` across non-`same_run` transitions and
    /// `None` gaps so replaced waiting episodes always emit a strictly greater marker.
    last_status_since_ms: Option<u64>,
}

/// What the on-device model said about the current agent session (`[ai]`).
#[derive(Default, Debug)]
struct AiNotes {
    /// Generated title, when the agent gives the session none.
    topic: Option<String>,
    title_pending: bool,
    title_attempts: u8,
    /// The user typed since the last turn started, and a turn ran after that.
    typed: bool,
    turn_seen: bool,
    /// The session's first prompt (hooks' prompt-submit).
    prompt: Option<String>,
    /// Screen (hash) the status fallback asked about, and the answer once it came.
    status_asked: Option<u64>,
    waiting: Option<(u64, bool)>,
    /// What the agent asks for or did, for one episode: (episode, its status, text).
    detail: Option<(u64, AgentStatus, String)>,
}

/// Something to ask the model about the pane's agent (see [`AgentTracker::ai_wants`]).
#[derive(Debug, Clone, PartialEq)]
pub enum AiWant {
    /// A title for the session, from its first prompt (if known) and the screen.
    Title { prompt: Option<String> },
    /// Whether the (quiet, unhooked) agent waits for the user, for the screen with this hash.
    Status { hash: u64 },
}

/// In-memory metadata for locating an agent's JSONL transcript off the pane lock.
#[derive(Clone, Debug)]
pub struct TranscriptHint {
    pub agent_kind: String,
    pub session_id: Option<String>,
    pub hook_path: Option<String>,
    pub conversation_path: Option<std::path::PathBuf>,
}

fn next_transcript_gen() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

#[derive(Debug, Clone)]
struct HookState {
    kind: String,
    name: String,
    status: AgentStatus,
    session_id: Option<String>,
    message: Option<String>,
    turn_started: Option<Instant>,
    turn_ms: Option<u64>,
    turns: u32,
    transcript: Option<TitleReader>,
    /// Monotonic generation bumped whenever `transcript` is set, replaced, cleared, or
    /// updated by a hook/poll so stale off-lock `TitleReader::poll()` results cannot overwrite
    /// newer state or resurrect cleared interrupts.
    transcript_gen: u64,
    /// The user answered a request (NeedsInput → Working). No hook confirms it until the
    /// tool finishes, so a quiet screen without a working pattern means Idle instead.
    answered: bool,
    /// Foreground process group when the hook last reported: the agent's own. Another
    /// program run later in the pane (`git pull`) is not the agent.
    pgrp: Option<u32>,
    /// The permission prompt showing (see [`AgentTracker::permission_prompt`]).
    permission: Option<u64>,
    /// Exact, un-summarized permission request text from the hook, when it carried real detail.
    permission_request: Option<String>,
    /// True when the active permission prompt originated from a synchronous `PermissionRequest`
    /// hook (`Request::AgentHookWithDecision`), so a delayed generic `Notification(permission_prompt)`
    /// follow-up does not clobber it or broadcast a duplicate notification.
    permission_from_request: bool,
    /// True once a synchronous `PermissionRequest` prompt has been confirmed as mounted (either by
    /// a delayed `Notification(permission_prompt)` follow-up or fresh screen output after opening).
    permission_dialog_confirmed: bool,
    /// Screen-readiness state for synchronous `PermissionRequest` prompts while waiting for their
    /// interactive TUI dialog to mount.
    permission_screen_confirm: PermissionScreenConfirm,
    /// True while `[agents.policy]` evaluation is running off-lock for the active permission prompt,
    /// locking out `monitor.rs` / `AiJob` from firing premature notifications.
    policy_pending: bool,
    /// True if `[agents.policy]` escalated the active permission prompt.
    permission_escalated: bool,
    /// Matched policy rule name for the active permission prompt, if any.
    policy_rule: Option<String>,
    /// Consecutive auto-denies in the current turn (breaks retry loops when exceeding limit).
    consecutive_auto_denies: u8,
    /// True after a policy auto-deny until consumed by a post-deny completion (`tool-complete`
    /// in OpenCode `permission.replied`) or cleared by human input / new turn, so post-deny
    /// tool completions do not reset `consecutive_auto_denies`.
    last_policy_auto_denied: bool,
    /// On-disk JSONL conversation transcript path (kept separately from `TitleReader`, since
    /// Antigravity reads titles from `.pbtxt` annotations while its conversation lives in `.jsonl`).
    conversation_path: Option<std::path::PathBuf>,
}

/// Screen-readiness state for a synchronous `PermissionRequest` prompt while waiting for its
/// interactive TUI dialog to mount.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum PermissionScreenConfirm {
    /// Prompt was not opened via synchronous `PermissionRequest`, or no baseline has been recorded.
    #[default]
    None,
    /// Baseline had no permission menu anywhere on the visible screen at `(since_output_gen,
    /// resize_gen)`. Confirms on a later `output_gen > since_output_gen` with unchanged
    /// `resize_gen` showing a trailing approval dialog.
    AwaitDialog {
        since_output_gen: u64,
        resize_gen: u64,
    },
    /// Baseline already had a permission menu somewhere on the visible screen at
    /// `(opened_output_gen, resize_gen)`. Must first observe a menu-free full visible screen on a
    /// later `output_gen` with unchanged `resize_gen`, then transition to `AwaitDialog`.
    AwaitStaleErase {
        opened_output_gen: u64,
        resize_gen: u64,
    },
    /// Terminal geometry changed while waiting for screen confirmation (which can push a stale
    /// menu into scrollback and later restore it on grow). Screen confirmation stays disabled for
    /// this prompt; only a matching `Notification` hook can confirm readiness.
    Disabled,
}

impl AgentTracker {
    pub fn with_titles(titles: bool) -> Self {
        Self {
            titles,
            ..Self::default()
        }
    }

    pub fn state(&self) -> Option<&AgentState> {
        self.current.as_ref()
    }

    fn codex_foreground(&self, group: Option<u32>) -> bool {
        group.is_some_and(|g| g > 0 && Some(g) == self.fg_pgrp)
            && self.report_owner.is_none()
            && !self.from_program
            && self.current.as_ref().is_some_and(|a| a.kind == "codex")
    }

    /// OSC 9 has no event type. Codex sends arbitrary response text (or
    /// "Agent turn complete") and uses distinct labels for interactive asks.
    pub fn flag_attention(&mut self, group: Option<u32>, title: &str, body: &str) {
        if self.current.is_none() {
            return;
        }
        if self.codex_foreground(group)
            && matches!(title, "" | "Codex")
            && !body.is_empty()
            && ![
                "Approval requested:",
                "Approval requested by ",
                "Codex wants to edit ",
                "Plan mode prompt:",
                "Question:",
            ]
            .iter()
            .any(|prefix| body.starts_with(prefix))
        {
            if !self
                .hook
                .as_ref()
                .is_some_and(|h| h.kind == "codex" && h.pgrp == group)
            {
                self.codex_preview_pending = true;
            }
        } else {
            self.attention_flag = true;
        }
    }

    /// Check both orderings, including a result already acknowledged (seen).
    /// Named tasks and other process groups cannot speak for the root.
    pub fn resolve_codex_preview(
        &mut self,
        group: Option<u32>,
        records: &[thurm_proto::ProgramRecord],
    ) {
        use thurm_proto::ProgramState;
        if self.codex_preview_pending
            && self.codex_foreground(group)
            && records.iter().any(|r| {
                r.id.is_empty()
                    && r.app.as_deref() == Some("codex")
                    && matches!(
                        r.state,
                        ProgramState::Working | ProgramState::Done | ProgramState::Error
                    )
            })
        {
            self.codex_preview_pending = false;
        }
    }

    fn codex_before_hooks(&self) -> bool {
        let Some(s) = &self.current else { return false };
        // OSC 7501 sets hooked even before SessionStart and can switch to
        // Working after admission. Require independent process detection.
        let source_matches = match &self.program {
            Some(p) => {
                s.hooked
                    && p.kind == "codex"
                    && !self.hidden_root.as_ref().is_some_and(|r| r.kind != "codex")
                    && (!p.id.is_empty()
                        || matches!(s.status, AgentStatus::Idle | AgentStatus::Working))
            }
            None => !s.hooked && matches!(s.status, AgentStatus::Idle | AgentStatus::Working),
        };
        // An exited agent's hook is kept for resume. Only a known different
        // process group rules it out as the current agent's hook.
        let no_active_hook = match &self.hook {
            None => true,
            Some(h) => {
                matches!((h.pgrp, self.fg_pgrp), (Some(old), Some(fg)) if old > 0 && fg > 0 && old != fg)
            }
        };
        source_matches
            && !self.from_program
            && no_active_hook
            && self.report_owner.is_none()
            && s.kind == "codex"
            && s.session_id.is_none()
            && s.turns == 0
    }

    fn codex_child_leads(&self, agent: &AgentState) -> bool {
        agent.kind == "codex"
            && !self.from_program
            && self.report_owner.is_none()
            && self.program.as_ref().is_some_and(|p| !p.id.is_empty())
    }

    // A named task can rank above its parent in the pane. For the first
    // prompt, use the root or (without one) the underlying hook or screen.
    pub fn prompt_status(&self, agent: &AgentState) -> AgentStatus {
        let Some(plain) = &self.plain else {
            return agent.status;
        };
        // A finished overlay can hide legacy attention from the displayed
        // status. Keep it in the prompt gate without changing the cached screen.
        if self.codex_preview_pending && agent.kind == "codex" && !plain.hooked {
            return AgentStatus::NeedsInput;
        }
        let status = if self.codex_child_leads(agent) {
            self.hidden_root
                .as_ref()
                .map_or(plain.status, |root| root.status)
        } else {
            agent.status
        };
        // A retained result cannot finish a newer lifecycle turn, even if
        // the last child clears and exposes the old root again.
        if agent.kind == "codex"
            && plain.hooked
            && !self.from_program
            && matches!(plain.status, AgentStatus::Working | AgentStatus::NeedsInput)
            && matches!(status, AgentStatus::Done | AgentStatus::Error)
        {
            return plain.status;
        }
        status
    }

    pub fn prompt_admission_status(&self, agent: &AgentState) -> AgentStatus {
        // An unseen result can mask a real question. Root ownership only
        // resolves generic previews, never the underlying input request.
        if agent.kind == "codex"
            && matches!(agent.status, AgentStatus::Done | AgentStatus::Error)
            && self
                .plain
                .as_ref()
                .is_some_and(|s| s.status == AgentStatus::NeedsInput)
        {
            return AgentStatus::NeedsInput;
        }
        if agent.kind != "codex"
            || agent.turns != 0
            || self.report_owner.is_some()
            || self.from_program
        {
            return agent.status;
        }
        // Preserve the pane's refusal for a busy or blocked lead. A finished
        // child must not hide a busy screen, root or lifecycle hook.
        if self.codex_child_leads(agent)
            && let Some(plain) = &self.plain
            && matches!(plain.status, AgentStatus::Working | AgentStatus::NeedsInput)
        {
            return plain.status;
        }
        match self.prompt_status(agent) {
            active @ (AgentStatus::Working | AgentStatus::NeedsInput) => active,
            _ => agent.status,
        }
    }

    pub fn check_prompt_program(&mut self, group: Option<u32>, fresh_root: bool) {
        if let Some(program) = &self.program {
            let foreground = group.filter(|&g| Some(g) == self.fg_pgrp);
            let root = if program.id.is_empty() {
                Some(program)
            } else {
                self.hidden_root.as_ref()
            };
            let consistent = !root.is_some_and(|r| r.kind != program.kind);
            let fresh_result = fresh_root
                && !self
                    .plain
                    .as_ref()
                    .is_some_and(|s| s.status == AgentStatus::NeedsInput)
                && root.is_some_and(|r| matches!(r.status, AgentStatus::Done | AgentStatus::Error));
            self.prompt.check_program(
                foreground.filter(|_| consistent),
                &program.kind,
                fresh_result,
            );
        }
    }

    pub fn prompt_admitted(&mut self, deadline: Instant) {
        if self.prompt.is_pending()
            && self.codex_before_hooks()
            && self
                .current
                .as_ref()
                .is_some_and(|s| self.prompt_status(s) == AgentStatus::Idle)
        {
            self.prompt.expect_codex_session(deadline);
        }
    }

    pub fn user_input(&mut self) {
        self.attention_flag = false;
        self.codex_preview_pending = false;
        // Whatever the keys did (answered, moved off the default choice), the prompt the
        // notification names is not certain to be showing as it was.
        if let Some(h) = &mut self.hook {
            h.permission = None;
            h.permission_request = None;
            h.permission_from_request = false;
            h.permission_dialog_confirmed = false;
            h.permission_screen_confirm = PermissionScreenConfirm::None;
            h.policy_pending = false;
            h.permission_escalated = false;
            h.policy_rule = None;
        }
        self.ai.typed = true;
        self.acknowledge();
    }

    /// Input that answers a request: Enter, a digit or y/n (a menu choice), Esc (declining).
    /// Moving through a menu with the arrow keys doesn't.
    pub fn user_answer(&mut self, bytes: &[u8]) {
        let submits = bytes.iter().any(|b| matches!(b, b'\r' | b'\n'));
        let answers = submits || matches!(bytes, [b'0'..=b'9' | b'y' | b'Y' | b'n' | b'N' | 0x1b]);
        self.apply_input_meta(submits, answers);
    }

    pub fn apply_input_meta(&mut self, submits: bool, answers: bool) {
        self.user_input();
        if submits {
            // A prompt sent: a new turn, the screen speaks for it again.
            self.stop_signal = None;
        }
        if let Some(h) = &mut self.hook
            && h.status == AgentStatus::NeedsInput
            && (submits || answers)
        {
            // Claude Code's next hook (PostToolUse) only comes once the approved tool finished.
            h.status = AgentStatus::Working;
            h.message = None;
            h.answered = true;
            h.consecutive_auto_denies = 0;
            h.last_policy_auto_denied = false;
        }
    }

    /// The hooked agent's active permission prompt ID, including a synchronous
    /// `PermissionRequest` prompt whose interactive TUI dialog has not mounted yet.
    /// Use [`Self::permission_prompt`] when advertising or accepting PTY-backed approvals.
    pub fn active_permission_prompt_id(&self) -> Option<u64> {
        let h = self.hook.as_ref()?;
        let shown = self
            .current
            .as_ref()
            .is_some_and(|s| s.hooked && s.kind == h.kind && s.status == AgentStatus::NeedsInput);
        h.permission
            .filter(|_| shown && h.status == AgentStatus::NeedsInput)
    }

    /// The hooked agent's permission prompt, while it shows untouched and is ready to accept
    /// PTY-backed approval actions (what a notification / `PendingPrompt` advertises).
    pub fn permission_prompt(&self) -> Option<u64> {
        let h = self.hook.as_ref()?;
        if h.permission_from_request && !h.permission_dialog_confirmed {
            return None;
        }
        self.active_permission_prompt_id()
    }

    /// True while a synchronous `PermissionRequest` prompt is waiting for its interactive TUI
    /// dialog to mount before advertising actionable approval prompts/notifications.
    pub fn is_permission_dialog_pending(&self) -> bool {
        self.hook.as_ref().is_some_and(|h| {
            h.status == AgentStatus::NeedsInput
                && h.permission.is_some()
                && h.permission_from_request
                && !h.permission_dialog_confirmed
        })
    }

    /// Records the terminal output/resize generations and whether any permission menu already
    /// existed anywhere on the visible screen when synchronous permission prompt `prompt` opened.
    pub fn set_permission_open_baseline(
        &mut self,
        prompt: u64,
        output_gen: u64,
        resize_gen: u64,
        screen: &str,
    ) {
        if let Some(h) = &mut self.hook
            && h.permission == Some(prompt)
            && h.permission_from_request
        {
            h.permission_screen_confirm = if screen_has_any_permission_menu(screen) {
                PermissionScreenConfirm::AwaitStaleErase {
                    opened_output_gen: output_gen,
                    resize_gen,
                }
            } else {
                PermissionScreenConfirm::AwaitDialog {
                    since_output_gen: output_gen,
                    resize_gen,
                }
            };
        }
    }

    /// Confirms that a pending synchronous `PermissionRequest` prompt has mounted its interactive
    /// dialog on the full visible `screen`:
    /// - Any terminal geometry change (`resize_gen` differing from baseline) while unconfirmed
    ///   disables screen confirmation for this prompt (shrinking can hide an old menu into
    ///   scrollback and growing can pull it back), leaving the matching `Notification` hook as the
    ///   readiness path.
    /// - If a stale permission menu already existed anywhere on the visible screen at hook entry,
    ///   it must be completely erased from the full visible screen after real PTY output
    ///   (`output_gen > opened`) first, recording that cleared output generation and returning
    ///   `false` on that frame.
    /// - Only on a subsequent PTY output generation (`output_gen > since`) with unchanged geometry
    ///   and a trailing approval dialog does screen readiness confirm.
    pub fn confirm_permission_dialog_from_screen(
        &mut self,
        output_gen: u64,
        resize_gen: u64,
        screen: &str,
    ) -> bool {
        let Some(h) = &mut self.hook else {
            return false;
        };
        if !h.permission_from_request
            || h.permission_dialog_confirmed
            || h.status != AgentStatus::NeedsInput
            || h.permission.is_none()
        {
            return false;
        }
        match h.permission_screen_confirm {
            PermissionScreenConfirm::None | PermissionScreenConfirm::Disabled => false,
            PermissionScreenConfirm::AwaitStaleErase {
                opened_output_gen,
                resize_gen: base_resize_gen,
            } => {
                if resize_gen != base_resize_gen {
                    h.permission_screen_confirm = PermissionScreenConfirm::Disabled;
                    return false;
                }
                if output_gen <= opened_output_gen {
                    return false;
                }
                if !screen_has_any_permission_menu(screen) {
                    // Full visible screen is now menu-free after real PTY output on unchanged
                    // geometry: wait for a subsequent output generation rendering the new dialog.
                    h.permission_screen_confirm = PermissionScreenConfirm::AwaitDialog {
                        since_output_gen: output_gen,
                        resize_gen: base_resize_gen,
                    };
                }
                false
            }
            PermissionScreenConfirm::AwaitDialog {
                since_output_gen,
                resize_gen: base_resize_gen,
            } => {
                if resize_gen != base_resize_gen {
                    h.permission_screen_confirm = PermissionScreenConfirm::Disabled;
                    return false;
                }
                if output_gen <= since_output_gen || !screen_shows_permission_dialog(screen) {
                    return false;
                }
                h.permission_dialog_confirmed = true;
                true
            }
        }
    }

    /// Exact un-summarized permission request text for the active untouched permission prompt,
    /// including unconfirmed synchronous prompts (for internal policy evaluation).
    pub fn active_permission_request(&self) -> Option<String> {
        self.active_permission_prompt_id()?;
        self.hook.as_ref()?.permission_request.clone()
    }

    /// Exact un-summarized permission request text for the active untouched permission prompt,
    /// when the agent hook provided real tool/command detail (never generic wording or AI text).
    pub fn permission_request(&self) -> Option<String> {
        self.permission_prompt()?;
        self.hook.as_ref()?.permission_request.clone()
    }

    /// Snapshot of the pane's active untouched permission prompt, for
    /// [`thurm_proto::Request::GetPendingPrompt`].
    pub fn pending_prompt(&self, pane: thurm_proto::PaneId) -> Option<thurm_proto::PendingPrompt> {
        let prompt = self.permission_prompt()?;
        let state = self.current.as_ref()?;
        let body = state
            .message
            .clone()
            .unwrap_or_else(|| "is waiting for your input".into());
        Some(thurm_proto::PendingPrompt {
            pane,
            prompt,
            title: state.name.clone(),
            body,
            request: self.permission_request(),
        })
    }

    /// Snapshot of the pane's active untouched permission prompt with policy escalation metadata,
    /// for [`thurm_proto::Request::GetPendingPromptV2`].
    pub fn pending_prompt_v2(
        &self,
        pane: thurm_proto::PaneId,
    ) -> Option<thurm_proto::PendingPromptV2> {
        let base = self.pending_prompt(pane)?;
        Some(thurm_proto::PendingPromptV2 {
            pane: base.pane,
            prompt: base.prompt,
            title: base.title,
            body: base.body,
            request: base.request,
            escalated: self.is_permission_escalated(),
            policy_rule: self.permission_policy_rule(),
        })
    }

    pub fn is_policy_pending(&self) -> bool {
        self.hook.as_ref().is_some_and(|h| h.policy_pending)
    }

    pub fn set_policy_pending(&mut self, prompt: u64, pending: bool) {
        if let Some(h) = &mut self.hook
            && h.permission == Some(prompt)
        {
            h.policy_pending = pending;
        }
    }

    pub fn hook_permission_id(&self) -> Option<u64> {
        self.hook.as_ref()?.permission
    }

    pub fn clear_policy_pending(&mut self) {
        if let Some(h) = &mut self.hook {
            h.policy_pending = false;
        }
    }

    pub fn set_permission_policy_meta(
        &mut self,
        prompt: u64,
        escalated: bool,
        rule_name: Option<String>,
    ) {
        if self.active_permission_prompt_id() == Some(prompt)
            && let Some(h) = &mut self.hook
        {
            h.permission_escalated = escalated;
            h.policy_rule = rule_name;
        }
    }

    pub fn is_permission_escalated(&self) -> bool {
        self.permission_prompt().is_some()
            && self.hook.as_ref().is_some_and(|h| h.permission_escalated)
    }

    pub fn permission_policy_rule(&self) -> Option<String> {
        self.permission_prompt()?;
        self.hook.as_ref()?.policy_rule.clone()
    }

    pub fn consecutive_auto_denies(&self) -> u8 {
        self.hook
            .as_ref()
            .map_or(0, |h| h.consecutive_auto_denies)
    }

    pub fn reset_consecutive_auto_denies(&mut self) {
        if let Some(h) = &mut self.hook {
            h.consecutive_auto_denies = 0;
            h.last_policy_auto_denied = false;
        }
    }

    pub fn increment_consecutive_auto_denies(&mut self, prev: u8) {
        if let Some(h) = &mut self.hook {
            h.consecutive_auto_denies = prev.saturating_add(1);
            h.last_policy_auto_denied = true;
        }
    }

    fn ensure_pty_answer_ready(&self, prompt: u64) -> Result<(), &'static str> {
        if self.permission_prompt() == Some(prompt) {
            return Ok(());
        }
        if self.active_permission_prompt_id() == Some(prompt) && self.is_permission_dialog_pending() {
            return Err("permission dialog is not ready yet; try again in a moment");
        }
        Err("that permission prompt is no longer showing")
    }

    /// Answer permission prompt `prompt` if it still shows: the bytes to type, Enter for the
    /// dialog's default choice (allow once) or Esc (decline).
    pub fn answer_permission(&mut self, prompt: u64, allow: bool) -> Option<&'static [u8]> {
        if self.permission_prompt() != Some(prompt) {
            return None;
        }
        let keys: &'static [u8] = if allow { b"\r" } else { b"\x1b" };
        self.prompt.interrupted();
        self.user_answer(keys);
        Some(keys)
    }

    /// Answer permission prompt `prompt` over the PTY, confirming that synchronous
    /// `PermissionRequest`-origin prompts have actually mounted their dialog on fresh post-hook
    /// screen output before clearing the prompt or emitting keystrokes.
    pub fn answer_permission_on_screen(
        &mut self,
        prompt: u64,
        allow: bool,
        output_gen: u64,
        resize_gen: u64,
        screen: &str,
    ) -> Result<&'static [u8], &'static str> {
        let _ = self.confirm_permission_dialog_from_screen(output_gen, resize_gen, screen);
        self.ensure_pty_answer_ready(prompt)?;
        let keys: &'static [u8] = if allow { b"\r" } else { b"\x1b" };
        self.prompt.interrupted();
        self.user_answer(keys);
        Ok(keys)
    }

    /// Complete permission prompt `prompt` via a synchronous native hook decision (no PTY bytes
    /// written), transitioning `NeedsInput -> Working` and clearing the active prompt.
    pub fn complete_hook_decision(&mut self, prompt: u64) -> bool {
        if self.active_permission_prompt_id() != Some(prompt) {
            return false;
        }
        self.mark_permission_answered();
        true
    }

    /// Explicitly mark the active permission prompt answered (transitioning `NeedsInput -> Working`)
    /// even when the TUI selector uses a single letter or multi-byte paste rather than `user_answer`.
    pub(crate) fn mark_permission_answered(&mut self) {
        self.prompt.interrupted();
        self.apply_input_meta(true, true);
    }

    /// Answer permission prompt `prompt` with an extended action, verifying `screen` offers the
    /// requested option before clearing `permission_prompt()` or emitting bytes.
    pub fn answer_permission_with(
        &mut self,
        prompt: u64,
        action: &thurm_proto::PermissionAction,
        screen: &str,
        encode_paste: impl FnOnce(&str) -> Vec<u8>,
    ) -> Result<Vec<u8>, &'static str> {
        self.ensure_pty_answer_ready(prompt)?;
        match action {
            thurm_proto::PermissionAction::AllowOnce => {
                self.mark_permission_answered();
                Ok(b"\r".to_vec())
            }
            thurm_proto::PermissionAction::Deny => {
                self.mark_permission_answered();
                Ok(b"\x1b".to_vec())
            }
            thurm_proto::PermissionAction::AllowForSession => {
                let kind = self
                    .current
                    .as_ref()
                    .map(|s| s.kind.as_str())
                    .unwrap_or("");
                let keys = match_allow_for_session(kind, screen)
                    .ok_or("this permission prompt does not offer session approval")?;
                self.mark_permission_answered();
                Ok(keys)
            }
            thurm_proto::PermissionAction::DenyWithReason { reason } => {
                let clean = thurm_proto::sanitize_denial_reason(reason)?;
                let digit = match_deny_with_reason(screen)
                    .ok_or("this permission prompt does not accept a denial reason")?;
                let mut bytes = vec![digit];
                bytes.extend_from_slice(&encode_paste(&clean));
                bytes.push(b'\r');
                self.mark_permission_answered();
                Ok(bytes)
            }
        }
    }

    /// Interrupt a currently working agent with its native interrupt key sequence, clearing any
    /// active `PromptTracker` wait state.
    pub fn interrupt_working(&mut self, defs: &[AgentDef]) -> Option<&'static [u8]> {
        let kind = self
            .current
            .as_ref()
            .filter(|s| s.status == AgentStatus::Working)?
            .kind
            .as_str();
        self.prompt.interrupted();
        let keys = defs
            .iter()
            .find(|d| d.kind == kind)
            .map(AgentDef::interrupt_bytes)
            .unwrap_or_else(|| if kind == "cursor" { b"\x03" } else { b"\x1b" });
        Some(keys)
    }

    /// Current episode (see `episode`), to tag a question to the model with.
    pub fn episode(&self) -> u64 {
        self.episode
    }

    /// The model's title for the session (`None`: it saw no task, try again after a turn).
    pub fn set_ai_topic(&mut self, topic: Option<String>) {
        self.ai.title_pending = false;
        if topic.is_some() {
            self.ai.topic = topic;
        } else {
            self.ai.turn_seen = false;
        }
    }

    /// The model's answer to [`AiWant::Status`].
    pub fn set_ai_waiting(&mut self, hash: u64, waiting: bool) {
        self.ai.waiting = Some((hash, waiting));
    }

    /// What the agent asks for / did in `episode`. Ignored once the status moved on.
    pub fn set_ai_detail(&mut self, episode: u64, text: String) -> bool {
        let Some(state) = self.current.as_ref().filter(|_| episode == self.episode) else {
            return false;
        };
        self.ai.detail = Some((episode, state.status, text));
        true
    }

    /// What to ask the model now (each thing once): a title for a session that has none
    /// after its first turn, and (`status`) whether a quiet agent without hooks waits for
    /// the user on the screen `tail` shows. `program_title` is the title the agent set.
    pub fn ai_wants(
        &mut self,
        titles: bool,
        status: bool,
        tail: &str,
        program_title: Option<&str>,
        cwd: Option<&str>,
    ) -> Vec<AiWant> {
        let Some(state) = self.current.as_ref().filter(|_| !self.from_program) else {
            return Vec::new();
        };
        let tail = current_activity(&state.kind, tail);
        let mut out = Vec::new();
        if titles
            && state.topic.is_none()
            && self.ai.turn_seen
            && !self.ai.title_pending
            && self.ai.title_attempts < 3
            && state.status != AgentStatus::Working
            && generic_title(program_title, state, cwd)
        {
            self.ai.title_pending = true;
            self.ai.title_attempts += 1;
            out.push(AiWant::Title {
                prompt: self.ai.prompt.clone(),
            });
        }
        if status
            && !(state.hooked && thurm_config::hooks::reports_turns(&state.kind))
            && self.program.is_none()
            && state.status == AgentStatus::Idle
            && !tail.is_empty()
        {
            let hash = screen_hash(tail);
            if self.ai.status_asked != Some(hash) {
                self.ai.status_asked = Some(hash);
                out.push(AiWant::Status { hash });
            }
        }
        out
    }

    /// The user saw the pane: a finished turn is no longer news.
    pub fn acknowledge(&mut self) {
        if let Some(h) = &mut self.hook
            && h.status == AgentStatus::Done
        {
            h.status = AgentStatus::Idle;
        }
    }

    /// Session id of the current (or last hooked) agent.
    pub fn session_id(&self) -> Option<&str> {
        self.hook.as_ref().and_then(|h| h.session_id.as_deref())
    }

    /// The pane's foreground process group now, for hooks that come between monitor ticks:
    /// an agent can start and finish before the next one.
    pub fn saw_foreground(&mut self, pgrp: Option<u32>) {
        if self.fg_pgrp != pgrp {
            self.codex_preview_pending = false;
        }
        self.fg_pgrp = pgrp;
    }

    /// Whether the title's spinner decides the current agent's status.
    fn title_decides(&self) -> bool {
        self.title_spun.as_ref().is_some_and(|(pgrp, kind)| {
            *pgrp == self.fg_pgrp && self.current.as_ref().is_some_and(|c| &c.kind == kind)
        })
    }

    /// The pane's window title now, read by the next `update`.
    pub fn saw_title(&mut self, title: Option<&str>) {
        if self.title.as_deref() != title {
            self.title = title.map(str::to_owned);
        }
    }

    /// Apply an agent hook event, sent from process group `pgrp` (the agent's). The next
    /// `update` (or `refresh`) reflects it.
    pub fn apply_hook(
        &mut self,
        pgrp: Option<u32>,
        kind: &str,
        name: &str,
        event: &str,
        session_id: Option<String>,
        message: Option<String>,
    ) {
        self.apply_hook_with_options(pgrp, kind, name, event, session_id, message, false);
    }

    /// Apply an agent hook event, marking whether a `permission-prompt` came from a synchronous
    /// `PermissionRequest` hook (`from_permission_request = true`).
    ///
    /// Returns `false` when a delayed generic `Notification(permission_prompt)` follow-up
    /// (`from_permission_request = false`) arrives while an untouched prompt opened by a
    /// synchronous `PermissionRequest` hook is already active, preserving the active prompt ID,
    /// verbatim request, and policy state unchanged.
    #[allow(clippy::too_many_arguments)]
    pub fn apply_hook_with_options(
        &mut self,
        pgrp: Option<u32>,
        kind: &str,
        name: &str,
        event: &str,
        session_id: Option<String>,
        message: Option<String>,
        from_permission_request: bool,
    ) -> bool {
        if event == "session-title" {
            self.session_title = message.as_deref().and_then(crate::transcript::clean);
            return true;
        }
        // Require the event's own group, before the hook can inherit a cached one.
        let foreground = pgrp.filter(|&g| g > 0 && Some(g) == self.fg_pgrp);
        if matches!(event, "session-start" | "session-end") {
            let first_session = event == "session-start"
                && kind == "codex"
                && self.codex_before_hooks()
                && foreground
                    .zip(session_id.as_deref())
                    .is_some_and(|(group, id)| self.prompt.bind_codex_session(group, id));
            if first_session {
                // Never reuse the retained group's turn clock, transcript or permissions.
                self.hook = None;
            } else {
                self.prompt.reset();
            }
            self.session_started = true;
            self.session_title = None;
        } else if event != "prompt-submit" && self.prompt.awaiting_codex_session() {
            // A hook arriving after admission is not a retained resume record.
            self.prompt.interrupted();
        }
        if self.codex_preview_pending
            && kind == "codex"
            && self.codex_foreground(foreground)
            && !self.hook.as_ref().is_some_and(|h| {
                h.kind == kind
                    && h.pgrp == foreground
                    && matches!((&h.session_id, &session_id), (Some(a), Some(b)) if a != b)
            })
        {
            self.codex_preview_pending = false;
        }
        if event == "session-end" {
            self.hook = None;
            return true;
        }
        if event == "permission-prompt"
            && !from_permission_request
            && verbatim_permission_request(message.as_deref()).is_none()
            && let Some(h) = &mut self.hook
            && h.kind == kind
            && h.status == AgentStatus::NeedsInput
            && !h.answered
            && h.permission.is_some()
            && h.permission_from_request
            && (pgrp.is_none() || h.pgrp.is_none() || h.pgrp == pgrp)
            && (session_id.is_none() || h.session_id.is_none() || h.session_id == session_id)
        {
            if h.pgrp.is_none() && pgrp.is_some() {
                h.pgrp = pgrp;
            }
            if h.session_id.is_none() && session_id.is_some() {
                h.session_id = session_id;
            }
            if h.message.is_none() {
                h.message = message;
            }
            h.permission_dialog_confirmed = true;
            return false;
        }
        let h = match &mut self.hook {
            Some(h) if h.kind == kind => {
                h.transcript_gen = next_transcript_gen();
                h
            }
            _ => {
                if self.plain.as_ref().is_some_and(|p| p.hooked && p.kind != kind) {
                    self.plain = None;
                }
                self.hook.insert(HookState {
                kind: kind.to_owned(),
                name: name.to_owned(),
                status: AgentStatus::Idle,
                session_id: None,
                message: None,
                turn_started: None,
                turn_ms: None,
                turns: 0,
                transcript: None,
                transcript_gen: next_transcript_gen(),
                answered: false,
                pgrp: None,
                permission: None,
                permission_request: None,
                permission_from_request: false,
                permission_dialog_confirmed: false,
                permission_screen_confirm: PermissionScreenConfirm::None,
                policy_pending: false,
                permission_escalated: false,
                policy_rule: None,
                consecutive_auto_denies: 0,
                last_policy_auto_denied: false,
                conversation_path: None,
            })
            }
        };
        h.answered = false;
        h.permission = None;
        h.permission_request = None;
        h.permission_from_request = false;
        h.permission_dialog_confirmed = false;
        h.permission_screen_confirm = PermissionScreenConfirm::None;
        h.policy_pending = false;
        h.permission_escalated = false;
        h.policy_rule = None;
        match event {
            "session-start" | "prompt-submit" | "stop" | "idle" => {
                h.consecutive_auto_denies = 0;
                h.last_policy_auto_denied = false;
            }
            "tool-complete" => {
                if h.last_policy_auto_denied {
                    h.last_policy_auto_denied = false;
                } else {
                    h.consecutive_auto_denies = 0;
                }
            }
            _ => {}
        }
        if event != "stop" {
            self.stop_signal = None;
        }
        // Antigravity's PreInvocation fires before every model call in a turn.
        let submit = event == "prompt-submit"
            && (kind != "agy" || h.turn_started.is_none() || self.prompt.is_pending());
        if submit || event == "stop" {
            self.prompt
                .hook_turn(event, foreground, kind, session_id.as_deref());
        }
        if submit {
            h.turn_started = Some(Instant::now());
        }
        if pgrp.is_some() {
            h.pgrp = pgrp;
        }
        if session_id.is_some() {
            if h.session_id != session_id {
                h.conversation_path = None;
            }
            h.session_id = session_id;
        }
        match event {
            "session-start" => {
                h.status = AgentStatus::Idle;
                h.message = None;
                h.conversation_path = None;
                // A new session (`/clear`): its own title.
                self.ai = AiNotes::default();
            }
            "prompt-submit" => {
                h.status = AgentStatus::Working;
                h.message = None;
                self.ai.turn_seen = true;
                // The message is the prompt here: the first one names the session.
                if self.ai.prompt.is_none() {
                    self.ai.prompt = message.filter(|m| !m.trim().is_empty());
                }
            }
            "tool-complete" => {
                h.status = AgentStatus::Working;
                h.message = None;
            }
            "idle" => {
                h.status = AgentStatus::Idle;
                h.message = None;
            }
            // Claude Code's reminder after a minute of idling asks for nothing.
            "notification" if message.as_deref().is_some_and(is_idle_reminder) => {
                if h.status != AgentStatus::Done {
                    h.status = AgentStatus::Idle;
                }
                h.message = None;
            }
            "notification" => {
                h.status = AgentStatus::NeedsInput;
                h.message = message;
            }
            "permission-prompt" => {
                h.status = AgentStatus::NeedsInput;
                h.permission_request = verbatim_permission_request(message.as_deref());
                h.permission_from_request = from_permission_request;
                h.permission_dialog_confirmed = !from_permission_request;
                h.message = message;
                h.permission = Some(next_prompt_id());
            }
            "stop" => {
                self.stop_signal = self.screen_seen;
                self.screen_certain = None;
                h.status = AgentStatus::Done;
                h.message = None;
                h.turns += 1;
                h.turn_ms = h
                    .turn_started
                    .take()
                    .map(|t| t.elapsed().as_millis().min(u64::MAX as u128) as u64);
            }
            _ => {}
        }
        true
    }

    /// Pure in-memory transcript setup for a hooked agent (`None` clears it). Returns a cloned
    /// `(generation, TitleReader)` pair so callers can run `TitleReader::poll()` outside
    /// `pane.state.lock()` and commit via [`Self::apply_polled_transcript`].
    pub fn prepare_transcript(&mut self, path: Option<&str>) -> Option<(u64, TitleReader)> {
        let h = self.hook.as_mut()?;
        // Keep this free of filesystem walks (which run outside the pane lock via
        // `transcript_hint` + `resolve_transcript_path`): only capture an explicit
        // non-`.pbtxt` path string here.
        if let Some(p) = path.map(str::trim).filter(|s| !s.is_empty()) {
            let pb = std::path::PathBuf::from(p);
            if pb.extension().and_then(|e| e.to_str()) != Some("pbtxt") {
                h.conversation_path = Some(pb);
            }
        } else if h.kind != "agy" && h.kind != "codex" {
            h.conversation_path = None;
        }
        let resolved = if h.kind == "agy" {
            // A pathless follow-up hook (`PreInvocation`/`Stop`) must not replace a reader
            // resolved from a non-default app-data directory with the default HOME fallback.
            if path.is_none()
                && let Some(id) = h.session_id.as_deref().map(str::trim).filter(|id| {
                    !id.is_empty() && !id.contains('/') && !id.contains('\\') && !id.contains("..")
                })
                && let Some(dir) = h.transcript.as_ref().and_then(|t| t.path().parent())
            {
                Some(dir.join(format!("{id}.pbtxt")))
            } else {
                crate::transcript::agy_annotation_path(path, h.session_id.as_deref())
            }
        } else {
            path.map(std::path::PathBuf::from)
        };
        let Some(target) = resolved else {
            if path.is_none() && h.transcript.take().is_some() {
                h.transcript_gen = next_transcript_gen();
            }
            return None;
        };
        // A new path means a new session (`/clear`, `/resume`): its own title.
        if !h.transcript.as_ref().is_some_and(|t| t.is(&target)) {
            h.transcript = Some(TitleReader::new(target));
            h.transcript_gen = next_transcript_gen();
        }
        h.transcript.as_ref().map(|t| (h.transcript_gen, t.clone()))
    }

    /// Pure in-memory clone of the active `TitleReader` when transcript polling is needed
    /// (`self.titles` or `Working` interrupt detection), for polling off `pane.state.lock()`.
    pub fn snapshot_transcript_for_poll(&self) -> Option<(u64, TitleReader)> {
        let h = self.hook.as_ref()?;
        if !self.titles && h.status != AgentStatus::Working {
            return None;
        }
        let t = h.transcript.as_ref()?;
        Some((h.transcript_gen, t.clone()))
    }

    /// Commits a `TitleReader` polled outside `pane.state.lock()` if its `generation` and path
    /// still match the active hook state.
    pub fn apply_polled_transcript(
        &mut self,
        generation: u64,
        mut reader: TitleReader,
        hook_supersedes_interrupt: bool,
    ) {
        let Some(h) = &mut self.hook else { return };
        if h.transcript_gen != generation
            || !h.transcript.as_ref().is_some_and(|t| t.is(reader.path()))
        {
            return;
        }
        if hook_supersedes_interrupt {
            // The hook event is newer than anything the transcript said so far.
            reader.take_interrupted();
        } else if h.status == AgentStatus::Working && reader.take_interrupted() {
            h.status = AgentStatus::Idle;
            h.message = None;
            h.turn_started = None;
        } else {
            reader.take_interrupted();
        }
        h.transcript = Some(reader);
        h.transcript_gen = next_transcript_gen();
    }

    /// Follow the hooked session's transcript or metadata file for its title (`None` stops
    /// showing it).
    #[cfg(test)]
    pub fn read_transcript(&mut self, path: Option<&str>) {
        if let Some((generation, mut reader)) = self.prepare_transcript(path) {
            reader.poll();
            self.apply_polled_transcript(generation, reader, true);
        }
    }

    /// Pure in-memory snapshot of the active hooked agent's transcript metadata so callers
    /// can resolve paths and parse JSONL files without holding the pane lock.
    pub fn transcript_hint(&self) -> Option<TranscriptHint> {
        let h = self.hook.as_ref()?;
        let active = self.current.as_ref().is_some_and(|s| s.kind == h.kind)
            || h.pgrp.is_none()
            || h.pgrp == self.fg_pgrp;
        if !active {
            return None;
        }
        Some(TranscriptHint {
            agent_kind: h.kind.clone(),
            session_id: h.session_id.clone(),
            hook_path: h
                .transcript
                .as_ref()
                .map(|t| t.path().to_string_lossy().into_owned()),
            conversation_path: h.conversation_path.clone(),
        })
    }

    /// Cache a transcript path resolved outside the pane lock when the same hook session is
    /// still active.
    pub fn cache_conversation_path(
        &mut self,
        kind: &str,
        session_id: Option<&str>,
        path: std::path::PathBuf,
    ) {
        if let Some(h) = &mut self.hook
            && h.kind == kind
            && h.session_id.as_deref() == session_id
        {
            h.conversation_path = Some(path);
        }
    }

    /// Poll the hooked session's transcript/metadata file for new titles (generated
    /// asynchronously or via `/rename`) and, while working, Esc interrupts.
    #[cfg(test)]
    fn poll_transcript(&mut self) {
        if let Some((generation, mut reader)) = self.snapshot_transcript_for_poll() {
            reader.poll();
            self.apply_polled_transcript(generation, reader, false);
        }
    }

    /// Re-derive the state from the hook alone (between monitor ticks). Returns
    /// `Some(new_state)` when it changed.
    pub fn refresh(&mut self) -> Option<Option<AgentState>> {
        if self.from_program && self.program.is_none() {
            // The program has nothing more to say; the next `update` sees what runs.
            self.from_program = false;
            return self.set(None);
        }
        // A state that stands for a program is the program's latest report alone.
        let base = match self.plain.clone().filter(|_| !self.from_program) {
            Some(c) => Some(c),
            None => self.hook_state().filter(|_| self.hook_in_foreground()),
        };
        let Some(mut base) = base else {
            let next = self.program_state();
            self.from_program = next.is_some();
            return next.and_then(|n| self.set(Some(n)));
        };
        if !base.hooked {
            // Re-derived by `with_ai`.
            base.message = None;
        }
        let next = Some(self.with_ai(self.with_hook(base, self.screen_certain)));
        self.set(next)
    }

    /// The notification-matrix state for `state` in this pane (considering both interactive
    /// hook permission prompts and OSC 7501 `BlockedKind`).
    pub fn notice_state_for(&self, state: Option<&AgentState>) -> Option<NoticeState> {
        state.map(|a| NoticeState::of(a.status, a.permission.is_some(), self.program_blocked_kind()))
    }

    /// Whether the hooked agent's process group is the pane's foreground.
    fn hook_in_foreground(&self) -> bool {
        self.hook
            .as_ref()
            .is_some_and(|h| h.pgrp.is_some() && h.pgrp == self.fg_pgrp)
    }

    /// A state from the hook alone, for agents whose process we don't recognize.
    fn hook_state(&self) -> Option<AgentState> {
        let h = self.hook.as_ref()?;
        Some(AgentState {
            updated_at_ms: None,
            status_since_ms: None,
            name: h.name.clone(),
            kind: h.kind.clone(),
            status: h.status,
            session_id: None,
            message: None,
            turn_ms: None,
            turns: 0,
            hooked: true,
            topic: None,
            permission: None,
        })
    }

    /// `state` with the hooked agent's report laid over it. `screen` is what the screen says
    /// for sure (a working or attention pattern), which wins for agents whose hooks don't see
    /// a turn start or a question.
    fn with_hook(&self, mut state: AgentState, screen: Option<AgentStatus>) -> AgentState {
        if let Some(h) = self
            .hook
            .as_ref()
            .filter(|h| h.kind == state.kind && h.pgrp == self.fg_pgrp)
        {
            state.status = match screen {
                Some(s) if !thurm_config::hooks::reports_turns(&h.kind) => s,
                _ => h.status,
            };
            state.session_id = h.session_id.clone();
            state.message = h.message.clone();
            state.turn_ms = h.turn_ms;
            state.turns = h.turns;
            state.hooked = true;
            state.permission = h.permission.filter(|_| {
                h.status == AgentStatus::NeedsInput
                    && (!h.permission_from_request || h.permission_dialog_confirmed)
            });
            state.topic = h
                .transcript
                .as_ref()
                .filter(|_| self.titles)
                .and_then(|t| t.title())
                .map(str::to_owned);
        }
        state
    }

    /// What the agent or model added: a title when the transcript gave none, the current
    /// episode's detail.
    fn with_ai(&self, mut state: AgentState) -> AgentState {
        if state.topic.is_none() {
            state.topic = self
                .session_title
                .as_ref()
                .filter(|_| self.titles)
                .cloned()
                .or_else(|| self.ai.topic.clone());
        }
        // Computed before `set` bumps the episode: the status tells a new one apart.
        if let Some((episode, status, text)) = &self.ai.detail
            && *episode == self.episode
            && *status == state.status
        {
            state.message = Some(text.clone());
        }
        state
    }

    /// Make `plain`, with the program's report over it, the current state.
    fn set(&mut self, plain: Option<AgentState>) -> Option<Option<AgentState>> {
        // Keep legacy previews out of the cached screen state so acknowledging
        // a subsequent root result restores the underlying status immediately.
        let mut next = plain.clone().map(|mut s| {
            if self.codex_preview_pending && s.kind != "codex" {
                self.codex_preview_pending = false;
            }
            if self.codex_preview_pending && !s.hooked {
                s.status = AgentStatus::NeedsInput;
            }
            self.with_program(s)
        });
        if let Some(state) = &mut next {
            let now_ms = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .ok()
                .and_then(|d| u64::try_from(d.as_millis()).ok());
            // A Live Activity counts from when the status began, which a new message or topic
            // does not change. Another permission prompt, session or process of the agent does.
            // An identity only differs once both are known: a session id that first comes with
            // a hook mid-turn is the same run.
            let differs =
                |a: Option<&str>, b: Option<&str>| matches!((a, b), (Some(a), Some(b)) if a != b);
            // A program known only from its report stays the same whatever runs in the
            // foreground (its result outlives it, under the shell).
            let instance = if self.from_program {
                None
            } else {
                self.fg_pgrp
            };
            let same_run = |c: &AgentState| {
                c.kind == state.kind
                    && c.status == state.status
                    && c.permission == state.permission
                    && !differs(c.session_id.as_deref(), state.session_id.as_deref())
                    && !matches!((self.status_instance, instance), (Some(a), Some(b)) if a != b)
                    && !self.session_started
            };
            state.status_since_ms = match &self.current {
                Some(current) if same_run(current) => current.status_since_ms,
                _ => {
                    let prev = self
                        .last_status_since_ms
                        .into_iter()
                        .chain(self.current.as_ref().and_then(|s| s.status_since_ms))
                        .max();
                    match (now_ms, prev) {
                        (Some(ms), Some(prev)) => Some(ms.max(prev.saturating_add(1))),
                        (Some(ms), None) => Some(ms),
                        (None, Some(prev)) => Some(prev.saturating_add(1)),
                        (None, None) => None,
                    }
                }
            };
            if let Some(ms) = state.status_since_ms {
                self.last_status_since_ms =
                    Some(self.last_status_since_ms.map_or(ms, |prev| prev.max(ms)));
            }
            self.status_instance = instance;
            state.updated_at_ms = self.current.as_ref().and_then(|s| s.updated_at_ms);
            if self.current.as_ref() != Some(state) {
                let prev = self
                    .last_updated_at_ms
                    .into_iter()
                    .chain(state.updated_at_ms)
                    .max();
                let next_ms = match (now_ms, prev) {
                    (Some(ms), Some(prev)) => Some(ms.max(prev.saturating_add(1))),
                    (Some(ms), None) => Some(ms),
                    (None, Some(prev)) => Some(prev.saturating_add(1)),
                    (None, None) => None,
                };
                if next_ms.is_some() {
                    self.last_updated_at_ms = next_ms;
                }
                state.updated_at_ms = next_ms;
            }
        }
        self.session_started = false;
        self.plain = plain;
        let mut observed = next.as_ref();
        let mut turn;
        if self.prompt.has_root_result() {
            // A named overlay keeps the real identity but marks the status as
            // reported, so child output cannot start a heuristic screen turn.
            if !observed.is_some_and(|s| self.codex_child_leads(s)) {
                observed = self.plain.as_ref();
            }
        } else if self.prompt.tracking_first_codex()
            && let Some(shown) = observed
        {
            if self.codex_child_leads(shown) && self.hidden_root.is_none() {
                observed = self.plain.as_ref();
            } else {
                let status = self.prompt_status(shown);
                if status != shown.status {
                    turn = shown.clone();
                    turn.status = status;
                    observed = Some(&turn);
                }
            }
        }
        self.prompt.observe(self.fg_pgrp, observed);
        if let Some(n) = &next {
            self.last_kind = Some(n.kind.clone());
        }
        let key = |s: &Option<AgentState>| s.as_ref().map(|s| (s.kind.clone(), s.status));
        let prompt = |s: &Option<AgentState>| s.as_ref().and_then(|s| s.permission);
        // Another permission prompt is another request, even with the status unchanged.
        let new_prompt = prompt(&next).is_some() && prompt(&next) != prompt(&self.current);
        if key(&next) != key(&self.current) || new_prompt {
            self.episode += 1;
            self.ai.detail = None;
            if next
                .as_ref()
                .is_some_and(|n| n.status == AgentStatus::Working)
                && self.ai.typed
            {
                self.ai.typed = false;
                self.ai.turn_seen = true;
            }
        }
        if next != self.current {
            self.current = next.clone();
            self.since = Some(Instant::now());
            Some(next)
        } else {
            None
        }
    }

    /// Recompute the state. Returns `Some(new_state)` when it changed.
    #[cfg(test)]
    pub fn update(
        &mut self,
        defs: &[AgentDef],
        fg: Option<&ProcessInfo>,
        screen_tail: &str,
        idle: Duration,
        idle_after: Duration,
    ) -> Option<Option<AgentState>> {
        self.poll_transcript();
        self.update_without_transcript_io(defs, fg, screen_tail, idle, idle_after)
    }

    /// Recompute the state without performing any transcript disk I/O (callers poll
    /// [`Self::snapshot_transcript_for_poll`] outside `pane.state.lock()` and commit via
    /// [`Self::apply_polled_transcript`]).
    pub fn update_without_transcript_io(
        &mut self,
        defs: &[AgentDef],
        fg: Option<&ProcessInfo>,
        screen_tail: &str,
        idle: Duration,
        idle_after: Duration,
    ) -> Option<Option<AgentState>> {
        self.saw_foreground(fg.map(|p| p.pid));
        let def = fg.and_then(|p| defs.iter().find(|d| d.matches(&p.name, &p.argv)));
        // Hooked agent running under a process name we don't know (a wrapper, `node …`):
        // trust the hook while the process group that sent it is in the foreground.
        let unknown_hooked = def.is_none()
            && self.hook_in_foreground()
            && fg.is_some_and(|p| !crate::procinfo::is_shell(&p.name));
        if unknown_hooked {
            self.from_program = false;
            self.screen_certain = None;
            let next = self
                .hook_state()
                .map(|s| self.with_ai(self.with_hook(s, None)));
            return self.set(next);
        }
        if let Some(h) = &mut self.hook
            && h.answered
            && idle >= idle_after
            && !def.is_some_and(|d| d.working.iter().any(|w| screen_tail.contains(w.as_str())))
        {
            // Answered, but nothing runs: declined, or done without a hook.
            h.answered = false;
            h.status = AgentStatus::Idle;
        }
        let spinning = def.is_some_and(|d| {
            self.title
                .as_deref()
                .is_some_and(|t| d.title_spinner(t).is_some())
        });
        let agent = def.map(|d| (self.fg_pgrp, d.kind.clone()));
        if spinning {
            self.title_spun = agent.clone();
        }
        // Neither output (the user's typing echoed, a redrawn status line) nor working text
        // left on the screen says anything once the title does.
        let title_decides = agent.is_some() && self.title_spun == agent;
        let mut screen_certain = None;
        let mut seen = None;
        let next = def.map(|d| {
            let screen_tail = current_activity(&d.kind, screen_tail);
            let attention =
                self.attention_flag || d.attention.iter().any(|a| screen_tail.contains(a.as_str()));
            let working = d.working.iter().any(|w| screen_tail.contains(w.as_str()));
            // The model read this very screen and saw a question no pattern caught.
            let waiting = !working
                && idle >= idle_after
                && self
                    .ai
                    .waiting
                    .is_some_and(|(h, w)| w && h == screen_hash(screen_tail));
            let status = if attention || waiting {
                AgentStatus::NeedsInput
            } else if spinning || (!title_decides && (working || idle < idle_after)) {
                AgentStatus::Working
            } else {
                AgentStatus::Idle
            };
            seen = (attention || waiting || spinning || working).then_some(status);
            screen_certain = seen.filter(|s| self.stop_signal != Some(*s));
            self.with_ai(self.with_hook(
                AgentState {
                    updated_at_ms: None,
                    status_since_ms: None,
                    name: d.name.clone(),
                    kind: d.kind.clone(),
                    status,
                    session_id: None,
                    message: None,
                    turn_ms: None,
                    turns: 0,
                    hooked: false,
                    topic: None,
                    permission: None,
                },
                screen_certain,
            ))
        });
        self.screen_certain = screen_certain;
        if seen != self.stop_signal {
            self.stop_signal = None;
        }
        self.screen_seen = seen;
        if next.is_none() {
            self.attention_flag = false;
            self.codex_preview_pending = false;
            self.title_spun = None;
            // The next agent here is a new session.
            if self.current.is_some() {
                self.ai = AiNotes::default();
                self.session_title = None;
            }
            // The hooked agent left the foreground: its session is over for this pane, but
            // keep the id for resume until another agent reports.
            if let Some(h) = &mut self.hook
                && self.current.as_ref().is_some_and(|c| c.kind == h.kind)
            {
                h.status = AgentStatus::Idle;
                h.message = None;
            }
        }
        // No agent runs, but a program said what it does.
        let next = next.or_else(|| self.program_state());
        self.from_program = def.is_none() && next.is_some();
        self.set(next)
    }
}

/// "42s", "3m 05s", "1h 02m".
pub fn human_duration(ms: u64) -> String {
    let s = ms / 1000;
    match s {
        0..=59 => format!("{s}s"),
        60..=3599 => format!("{}m {:02}s", s / 60, s % 60),
        _ => format!("{}h {:02}m", s / 3600, (s % 3600) / 60),
    }
}

/// "Claude is waiting for your input": sent after a minute without input, not for a request.
/// Identifies a permission prompt. Unique across daemon restarts and in-place upgrades, whose
/// trackers start afresh while notifications naming older prompts may still be answered: the
/// clock in microseconds, kept increasing.
fn next_prompt_id() -> u64 {
    static LAST: AtomicU64 = AtomicU64::new(0);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_micros() as u64);
    let prev = LAST
        .try_update(Ordering::Relaxed, Ordering::Relaxed, |l| {
            Some(now.max(l + 1))
        })
        .unwrap_or_default();
    now.max(prev + 1)
}

fn is_idle_reminder(message: &str) -> bool {
    message
        .to_ascii_lowercase()
        .contains("waiting for your input")
}

/// Whether the title the pane shows says nothing about the session ("✳ Claude Code",
/// shell-set "agy ~/d/p/thurm", Pi's untitled "π - thurm", none).
pub fn generic_title(title: Option<&str>, agent: &AgentState, cwd: Option<&str>) -> bool {
    let Some(t) = title else { return true };
    let t = t.trim_start_matches(|c: char| !c.is_alphanumeric()).trim();
    if t.is_empty()
        || t.eq_ignore_ascii_case(&agent.name)
        || (!agent.kind.is_empty() && t.eq_ignore_ascii_case(&agent.kind))
        || (agent.kind == "pi" && t == "π")
    {
        return true;
    }
    // Pi sets `π - <cwdBasename>` when unnamed, vs `π - <sessionName> - <cwdBasename>` when named.
    if agent.kind == "pi"
        && let Some(rest) = t
            .strip_prefix("π - ")
            .or_else(|| strip_prefix_ignore_ascii_case(t, "pi - "))
        && !rest.contains(" - ")
    {
        return true;
    }
    // Shells like fish set `<command> <cwd>` (e.g. `agy ~/d/p/thurm`, `pi ~/d/p/thurm`) and
    // agents that don't overwrite the window title leave it there.
    [agent.kind.as_str(), agent.name.as_str()]
        .into_iter()
        .filter_map(|candidate| strip_command_prefix(t, candidate))
        .any(|rest| is_generic_command_rest(rest, cwd))
}

fn strip_command_prefix<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    let after = strip_prefix_ignore_ascii_case(s, prefix)?;
    let trimmed = after.trim_start();
    (trimmed.len() < after.len()).then_some(trimmed)
}

fn is_generic_command_rest(rest: &str, cwd: Option<&str>) -> bool {
    if rest.is_empty()
        || rest == "~"
        || rest == "."
        || rest == ".."
        || rest.starts_with("~/")
        || rest.starts_with('/')
    {
        return true;
    }
    if let Some(cwd) = cwd.filter(|c| !c.is_empty()) {
        let trimmed = cwd.trim_end_matches('/');
        let clean_cwd = if trimmed.is_empty() { "/" } else { trimmed };
        let base = cwd.rsplit('/').find(|s| !s.is_empty()).unwrap_or(cwd);
        if rest == cwd || rest == clean_cwd || (!base.is_empty() && rest == base) {
            return true;
        }
    }
    false
}

fn strip_prefix_ignore_ascii_case<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    if prefix.is_empty() {
        return None;
    }
    let head = s.get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix)
        .then(|| &s[prefix.len()..])
}

pub fn screen_hash(text: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    text.hash(&mut h);
    h.finish()
}

/// Codex starts each activity with an unindented bullet. Earlier activities can
/// contain approval requests that are already complete.
pub fn current_activity<'a>(agent: &str, screen: &'a str) -> &'a str {
    if agent.eq_ignore_ascii_case("codex")
        && let Some(start) = screen.rfind("\n• ")
    {
        &screen[start + 1..]
    } else {
        screen
    }
}

/// The last `n` non-empty lines of the screen.
pub fn tail(screen: &str, n: usize) -> String {
    let lines: Vec<&str> = screen.lines().filter(|l| !l.trim().is_empty()).collect();
    let start = lines.len().saturating_sub(n);
    lines[start..].join("\n")
}

/// Returns the exact, un-summarized permission request text from an agent hook when `message`
/// names the tool and what it would do (`Bash: rm -rf /tmp/foo`, optionally after Claude's
/// `Claude needs your permission to use `), or `None` otherwise. The app offers Allow for this
/// text, so anything else (generic wording from any agent, in any phrasing) is not a request.
/// Never pass AI-paraphrased text here.
pub fn verbatim_permission_request(message: Option<&str>) -> Option<String> {
    let trimmed = message?.trim();
    crate::policy::parse_permission_target(trimmed).map(|_| trimmed.to_owned())
}

fn parse_numbered_option(line: &str) -> Option<(u8, bool, &str)> {
    let trimmed = line.trim_start();
    let stripped = trimmed.trim_start_matches(|c: char| {
        c.is_whitespace() || matches!(c, '❯' | '›' | '>' | '●' | '*')
    });
    let has_cursor = stripped.len() < trimmed.len();
    let bytes = stripped.as_bytes();
    if bytes.len() < 3 || !(b'1'..=b'9').contains(&bytes[0]) || bytes[1] != b'.' {
        return None;
    }
    let rest = stripped[2..].trim();
    if rest.is_empty() {
        return None;
    }
    Some((bytes[0], has_cursor, rest))
}

/// Extract the bottom-most contiguous `1..=n` (`n >= 2`) menu block from `screen`, anchored at the
/// trailing prompt area (at most 4 footer/hint lines below the last option, and requiring either a
/// selection cursor on one of the options or a prompt question directly above option `1.`).
fn trailing_numbered_menu<'a>(screen: &'a str) -> Vec<(u8, &'a str)> {
    let lines: Vec<&'a str> = screen
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    let tail = &lines[lines.len().saturating_sub(30)..];
    let Some(last_opt_idx) = tail.iter().rposition(|l| parse_numbered_option(l).is_some()) else {
        return Vec::new();
    };
    // Reject stale menus buried above more than 4 lines of trailing output.
    if tail.len() - 1 - last_opt_idx > 4 {
        return Vec::new();
    }

    let mut rev_block: Vec<(u8, bool, &'a str)> = Vec::new();
    let mut idx = last_opt_idx;
    while let Some((digit, has_cursor, text)) = parse_numbered_option(tail[idx]) {
        if let Some(&(next_digit, _, _)) = rev_block.last()
            && digit + 1 != next_digit
        {
            break;
        }
        rev_block.push((digit, has_cursor, text));
        if idx == 0 || digit == b'1' {
            break;
        }
        idx -= 1;
    }
    rev_block.reverse();

    if rev_block.len() < 2 || rev_block[0].0 != b'1' {
        return Vec::new();
    }
    let first_idx = last_opt_idx + 1 - rev_block.len();
    let any_cursor = rev_block.iter().any(|(_, c, _)| *c);
    let has_prompt_header = first_idx > 0 && {
        let above = tail[first_idx - 1].to_ascii_lowercase();
        above.ends_with('?')
            || above.contains("do you want")
            || above.contains("would you like")
            || above.contains("permission")
    };
    if !any_cursor && !has_prompt_header {
        return Vec::new();
    }

    rev_block.into_iter().map(|(d, _, t)| (d, t)).collect()
}

fn has_word(haystack: &str, word: &str) -> bool {
    let bytes = haystack.as_bytes();
    let wbytes = word.as_bytes();
    if wbytes.is_empty() || bytes.len() < wbytes.len() {
        return false;
    }
    let mut start = 0;
    while let Some(pos) = haystack[start..].find(word) {
        let idx = start + pos;
        let left_ok = idx == 0 || !bytes[idx - 1].is_ascii_alphanumeric();
        let right = idx + wbytes.len();
        let right_ok = right == bytes.len() || !bytes[right].is_ascii_alphanumeric();
        if left_ok && right_ok {
            return true;
        }
        start = idx + 1;
    }
    false
}

fn menu_has_affirmative_option(menu: &[(u8, &str)]) -> bool {
    !menu.is_empty()
        && menu.iter().any(|(_, text)| {
            let lower = text.to_ascii_lowercase();
            has_word(&lower, "yes") || has_word(&lower, "allow") || has_word(&lower, "approve")
        })
}

fn screen_shows_permission_dialog(screen: &str) -> bool {
    menu_has_affirmative_option(&trailing_numbered_menu(screen))
}

/// Conservative baseline check: true if any contiguous `1..=n` (`n >= 2`) numbered menu with an
/// affirmative yes/allow/approve option appears anywhere in `screen`, regardless of how many
/// footer lines currently sit below it. Prevents a temporarily buried stale menu from being
/// mistaken for a newly mounted dialog once those footer lines disappear.
fn screen_has_any_permission_menu(screen: &str) -> bool {
    let lines: Vec<&str> = screen
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    let mut i = 0;
    while i < lines.len() {
        if let Some((b'1', _, text1)) = parse_numbered_option(lines[i]) {
            let mut block = vec![(b'1', text1)];
            let mut expected = b'2';
            let mut j = i + 1;
            while j < lines.len()
                && let Some((digit, _, text)) = parse_numbered_option(lines[j])
                && digit == expected
            {
                block.push((digit, text));
                expected = expected.saturating_add(1);
                j += 1;
            }
            if block.len() >= 2 && menu_has_affirmative_option(&block) {
                return true;
            }
            i = j;
        } else {
            i += 1;
        }
    }
    false
}

fn match_allow_for_session(kind: &str, screen: &str) -> Option<Vec<u8>> {
    for (digit, text) in trailing_numbered_menu(screen) {
        let lower = text.to_ascii_lowercase();
        let negative = has_word(&lower, "no")
            || has_word(&lower, "deny")
            || has_word(&lower, "reject")
            || has_word(&lower, "cancel")
            || lower.contains("don't allow")
            || lower.contains("do not allow");
        if negative {
            continue;
        }
        let session_allow = lower.contains("during this session")
            || lower.contains("in this session")
            || lower.contains("for this session")
            || lower.contains("for session")
            || lower.contains("this session")
            || lower.contains("don't ask again")
            || lower.contains("do not ask again")
            || lower.contains("always allow")
            || lower.contains("allow always");
        if session_allow {
            return Some(vec![digit]);
        }
    }

    if kind == "opencode" {
        let lines: Vec<&str> = screen
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .collect();
        let tail = &lines[lines.len().saturating_sub(6)..];
        let joined = tail.join("\n").to_ascii_lowercase();
        if joined.contains("allow always")
            && (joined.contains("allow once") || joined.contains("permission required"))
        {
            return Some(b"a".to_vec());
        }
    }

    None
}

fn match_deny_with_reason(screen: &str) -> Option<u8> {
    for (digit, text) in trailing_numbered_menu(screen) {
        let lower = text.to_ascii_lowercase();
        if (lower.contains("tell ")
            && (lower.contains("what to do") || lower.contains("instead")))
            || lower.contains("type here to tell")
        {
            return Some(digit);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn proc(name: &str) -> ProcessInfo {
        ProcessInfo {
            pid: 1,
            name: name.into(),
            argv: vec![name.into()],
        }
    }

    fn proc_in(name: &str, pgrp: u32) -> ProcessInfo {
        ProcessInfo {
            pid: pgrp,
            ..proc(name)
        }
    }

    #[test]
    fn activity_timestamp_changes_only_with_reported_state() {
        let mut tracker = AgentTracker::default();
        tracker.apply_hook(
            Some(1),
            "claude",
            "Claude Code",
            "prompt-submit",
            None,
            None,
        );
        tracker.saw_foreground(Some(1));
        tracker.refresh();
        let stamp = tracker.state().unwrap().updated_at_ms;
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        assert!(stamp.is_some_and(|s| s > now - 10_000 && s <= now));
        assert!(tracker.refresh().is_none());
        assert_eq!(tracker.state().unwrap().updated_at_ms, stamp);
        tracker.current.as_mut().unwrap().updated_at_ms = Some(1);
        tracker.apply_hook(
            Some(1),
            "claude",
            "Claude Code",
            "notification",
            None,
            Some("Allow?".into()),
        );
        tracker.refresh();
        assert!(tracker.state().unwrap().updated_at_ms.unwrap() > 1);

        // A new task or message is an update even when the status stays the same.
        tracker.current.as_mut().unwrap().updated_at_ms = Some(1);
        tracker.set_ai_topic(Some("Check tests".into()));
        tracker.refresh();
        assert!(tracker.state().unwrap().updated_at_ms.unwrap() > 1);
        assert!(tracker.refresh().is_none());
        tracker.set(None);
        assert!(tracker.state().is_none());
    }

    #[test]
    fn updated_at_ms_is_strictly_monotonic_across_transitions_and_gaps() {
        let mut tracker = AgentTracker::default();
        tracker.saw_foreground(Some(1));
        tracker.apply_hook(
            Some(1),
            "claude",
            "Claude Code",
            "notification",
            None,
            Some("Deploy?".into()),
        );
        tracker.refresh();
        let first = tracker.state().unwrap().updated_at_ms.unwrap();

        // Repeated refreshes while unchanged preserve the exact marker.
        assert!(tracker.refresh().is_none());
        assert_eq!(tracker.state().unwrap().updated_at_ms, Some(first));

        // Transitioning NeedsInput -> Working -> NeedsInput with identical wording always emits a
        // strictly greater marker, even within the same millisecond.
        tracker.apply_hook(
            Some(1),
            "claude",
            "Claude Code",
            "prompt-submit",
            None,
            None,
        );
        tracker.refresh();
        let working = tracker.state().unwrap().updated_at_ms.unwrap();
        assert!(working > first);

        tracker.apply_hook(
            Some(1),
            "claude",
            "Claude Code",
            "notification",
            None,
            Some("Deploy?".into()),
        );
        tracker.refresh();
        let second = tracker.state().unwrap().updated_at_ms.unwrap();
        assert!(second > working);

        // Crossing a None gap also preserves monotonicity.
        tracker.set(None);
        assert!(tracker.state().is_none());
        tracker.apply_hook(
            Some(1),
            "claude",
            "Claude Code",
            "notification",
            None,
            Some("Deploy?".into()),
        );
        tracker.refresh();
        let third = tracker.state().unwrap().updated_at_ms.unwrap();
        assert!(third > second);
    }

    #[test]
    fn status_start_survives_messages_and_topics() {
        let mut tracker = AgentTracker::default();
        tracker.apply_hook(
            Some(1),
            "claude",
            "Claude Code",
            "prompt-submit",
            None,
            None,
        );
        tracker.saw_foreground(Some(1));
        tracker.refresh();
        let started = tracker.state().unwrap();
        assert!(started.status_since_ms.is_some());
        assert_eq!(started.status_since_ms, started.updated_at_ms);

        // Marked, to tell a kept start from a new one.
        tracker.current.as_mut().unwrap().status_since_ms = Some(1);
        tracker.set_ai_topic(Some("Check tests".into()));
        assert!(tracker.refresh().is_some());
        assert_eq!(tracker.state().unwrap().status_since_ms, Some(1));

        tracker.apply_hook(
            Some(1),
            "claude",
            "Claude Code",
            "notification",
            None,
            Some("Which option?".into()),
        );
        tracker.refresh();
        let asking = tracker.state().unwrap();
        assert_eq!(asking.status, AgentStatus::NeedsInput);
        assert_eq!(asking.permission, None);
        assert!(asking.status_since_ms.unwrap() > 1);

        // A permission prompt starts anew within the same status.
        tracker.current.as_mut().unwrap().status_since_ms = Some(1);
        tracker.apply_hook(
            Some(1),
            "claude",
            "Claude Code",
            "permission-prompt",
            None,
            Some("Claude needs your permission to use Bash".into()),
        );
        tracker.refresh();
        let prompt = tracker.state().unwrap();
        assert_eq!(prompt.status, AgentStatus::NeedsInput);
        assert!(prompt.permission.is_some());
        assert!(prompt.status_since_ms.unwrap() > 1);

        // So does the next prompt replacing it before it cleared.
        let first = prompt.permission;
        tracker.current.as_mut().unwrap().status_since_ms = Some(1);
        tracker.apply_hook(
            Some(1),
            "claude",
            "Claude Code",
            "permission-prompt",
            None,
            Some("Claude needs your permission to use Edit".into()),
        );
        tracker.refresh();
        let next = tracker.state().unwrap();
        assert_ne!(next.permission, first);
        assert!(next.status_since_ms.unwrap() > 1);
    }

    #[test]
    fn status_since_ms_survives_metadata_and_advances_across_transitions_and_gaps() {
        let mut tracker = AgentTracker::default();
        tracker.saw_foreground(Some(1));
        tracker.apply_hook(
            Some(1),
            "claude",
            "Claude Code",
            "notification",
            None,
            Some("Which option?".into()),
        );
        tracker.refresh();
        let initial = tracker.state().unwrap();
        assert_eq!(initial.status, AgentStatus::NeedsInput);
        let initial_since = initial.status_since_ms.unwrap();
        let initial_updated = initial.updated_at_ms.unwrap();

        // Topic change bumps updated_at_ms but leaves status_since_ms identical.
        tracker.set_ai_topic(Some("Investigate bug".into()));
        assert!(tracker.refresh().is_some());
        let after_topic = tracker.state().unwrap();
        assert_eq!(after_topic.status_since_ms, Some(initial_since));
        let topic_updated = after_topic.updated_at_ms.unwrap();
        assert!(topic_updated > initial_updated);

        // First-arriving session_id mid-wait also leaves status_since_ms identical.
        tracker.apply_hook(
            Some(1),
            "claude",
            "Claude Code",
            "notification",
            Some("sess-1".into()),
            Some("Which option?".into()),
        );
        tracker.refresh();
        let after_session = tracker.state().unwrap();
        assert_eq!(after_session.status_since_ms, Some(initial_since));
        assert!(after_session.updated_at_ms.unwrap() > topic_updated);

        // NeedsInput -> Working -> NeedsInput strictly advances even within the same millisecond.
        tracker.apply_hook(
            Some(1),
            "claude",
            "Claude Code",
            "prompt-submit",
            Some("sess-1".into()),
            None,
        );
        tracker.refresh();
        let working = tracker.state().unwrap();
        assert_eq!(working.status, AgentStatus::Working);
        let working_since = working.status_since_ms.unwrap();
        assert!(working_since > initial_since);

        tracker.apply_hook(
            Some(1),
            "claude",
            "Claude Code",
            "notification",
            Some("sess-1".into()),
            Some("Which option?".into()),
        );
        tracker.refresh();
        let second_wait = tracker.state().unwrap();
        assert_eq!(second_wait.status, AgentStatus::NeedsInput);
        let second_since = second_wait.status_since_ms.unwrap();
        assert!(second_since > working_since);

        // NeedsInput -> None -> NeedsInput strictly advances across the None gap.
        tracker.set(None);
        assert!(tracker.state().is_none());
        tracker.saw_foreground(Some(1));
        tracker.apply_hook(
            Some(1),
            "claude",
            "Claude Code",
            "notification",
            Some("sess-1".into()),
            Some("Which option?".into()),
        );
        tracker.refresh();
        let third_wait = tracker.state().unwrap();
        assert_eq!(third_wait.status, AgentStatus::NeedsInput);
        assert!(third_wait.status_since_ms.unwrap() > second_since);
    }

    #[test]
    fn a_new_session_or_process_starts_anew() {
        let session = |t: &mut AgentTracker, id: Option<&str>| {
            t.apply_hook(
                Some(1),
                "claude",
                "Claude Code",
                "session-start",
                id.map(Into::into),
                None,
            );
            t.refresh();
        };
        let mut tracker = AgentTracker::default();
        tracker.saw_foreground(Some(1));
        session(&mut tracker, Some("a"));
        assert_eq!(tracker.state().unwrap().status, AgentStatus::Idle);

        // Idle before and after: a new session (`/clear`), with or without a new id.
        tracker.current.as_mut().unwrap().status_since_ms = Some(1);
        session(&mut tracker, Some("b"));
        assert!(tracker.state().unwrap().status_since_ms.unwrap() > 1);
        tracker.current.as_mut().unwrap().status_since_ms = Some(1);
        session(&mut tracker, None);
        assert!(tracker.state().unwrap().status_since_ms.unwrap() > 1);

        // A topic is no new session.
        tracker.current.as_mut().unwrap().status_since_ms = Some(1);
        tracker.set_ai_topic(Some("Check tests".into()));
        tracker.refresh();
        assert_eq!(tracker.state().unwrap().status_since_ms, Some(1));

        // Another process of the same kind in the foreground, idle like the last one.
        let defs = thurm_config::builtin_agents();
        let (quiet, idle_after) = (Duration::from_secs(5), Duration::from_millis(1500));
        let mut t = AgentTracker::default();
        t.update(&defs, Some(&proc_in("claude", 10)), "> ", quiet, idle_after);
        assert_eq!(t.state().unwrap().status, AgentStatus::Idle);
        t.current.as_mut().unwrap().status_since_ms = Some(1);
        t.update(&defs, Some(&proc_in("claude", 10)), "> ", quiet, idle_after);
        assert_eq!(
            t.state().unwrap().status_since_ms,
            Some(1),
            "the same process"
        );
        t.update(&defs, Some(&proc_in("claude", 11)), "> ", quiet, idle_after);
        assert!(t.state().unwrap().status_since_ms.unwrap() > 1);
    }

    #[test]
    fn a_turn_between_monitor_ticks_is_seen() {
        let defs = thurm_config::builtin_agents();
        let mut t = AgentTracker::default();
        let idle_after = Duration::from_millis(1500);
        // The last tick saw the shell; the agent (`node …`, group 10) started after it.
        t.update(
            &defs,
            Some(&proc_in("fish", 5)),
            "",
            Duration::ZERO,
            idle_after,
        );
        t.saw_foreground(Some(10));
        t.apply_hook(
            Some(10),
            "claude",
            "Claude Code",
            "prompt-submit",
            None,
            None,
        );
        assert_eq!(t.refresh().unwrap().unwrap().status, AgentStatus::Working);
        t.saw_foreground(Some(10));
        t.apply_hook(Some(10), "claude", "Claude Code", "stop", None, None);
        assert_eq!(t.refresh().unwrap().unwrap().status, AgentStatus::Done);
    }

    #[test]
    fn a_stale_hook_does_not_claim_other_programs() {
        let defs = thurm_config::builtin_agents();
        let mut t = AgentTracker::default();
        let idle_after = Duration::from_millis(1500);
        let quiet = Duration::from_secs(5);
        // A hooked agent under a name we don't know (`node …`), in process group 10.
        let node = proc_in("node", 10);
        t.update(&defs, Some(&node), "> ", quiet, idle_after);
        t.apply_hook(
            Some(10),
            "claude",
            "Claude Code",
            "session-start",
            Some("abc".into()),
            None,
        );
        assert!(t.refresh().unwrap().unwrap().hooked);

        // It exits without session-end; the hook stays for resume.
        assert_eq!(
            t.update(&defs, Some(&proc_in("fish", 5)), "", quiet, idle_after),
            Some(None)
        );
        assert_eq!(t.session_id(), Some("abc"));
        // Focusing the pane doesn't bring it back.
        assert_eq!(t.refresh(), None);
        // Nor does the next program run there.
        assert_eq!(
            t.update(
                &defs,
                Some(&proc_in("git", 11)),
                "",
                Duration::ZERO,
                idle_after
            ),
            None
        );
        assert_eq!(t.refresh(), None);
        // A hook the agent sent before it exited, arriving late, names the agent's group.
        t.apply_hook(Some(10), "claude", "Claude Code", "stop", None, None);
        assert_eq!(t.refresh(), None);
        assert_eq!(
            t.update(&defs, Some(&proc_in("git", 11)), "", quiet, idle_after),
            None
        );
    }

    #[test]
    fn status_transitions() {
        let defs = thurm_config::builtin_agents();
        let mut t = AgentTracker::default();
        let idle_after = Duration::from_millis(1500);
        // Not an agent.
        assert_eq!(
            t.update(&defs, Some(&proc("vim")), "", Duration::ZERO, idle_after),
            None
        );
        // Claude working (recent output).
        let s = t.update(
            &defs,
            Some(&proc("claude")),
            "✻ Thinking… (esc to interrupt)",
            Duration::from_secs(5),
            idle_after,
        );
        assert_eq!(s.unwrap().unwrap().status, AgentStatus::Working);
        // Permission prompt.
        let s = t.update(
            &defs,
            Some(&proc("claude")),
            "Do you want to proceed?\n❯ 1. Yes",
            Duration::from_secs(5),
            idle_after,
        );
        assert_eq!(s.unwrap().unwrap().status, AgentStatus::NeedsInput);
        // Idle.
        let s = t.update(
            &defs,
            Some(&proc("claude")),
            "> ",
            Duration::from_secs(5),
            idle_after,
        );
        assert_eq!(s.unwrap().unwrap().status, AgentStatus::Idle);
        // Notification makes it sticky until input.
        t.flag_attention(Some(1), "", "notice");
        let s = t.update(
            &defs,
            Some(&proc("claude")),
            "> ",
            Duration::from_secs(5),
            idle_after,
        );
        assert_eq!(s.unwrap().unwrap().status, AgentStatus::NeedsInput);
        t.user_input();
        let s = t.update(
            &defs,
            Some(&proc("claude")),
            "> ",
            Duration::from_secs(5),
            idle_after,
        );
        assert_eq!(s.unwrap().unwrap().status, AgentStatus::Idle);
        // Exits.
        assert_eq!(
            t.update(&defs, Some(&proc("zsh")), "", Duration::ZERO, idle_after),
            Some(None)
        );
        assert_eq!(t.last_kind.as_deref(), Some("claude"));
    }

    #[test]
    fn title_spinner_decides_once_seen() {
        let defs = thurm_config::builtin_agents();
        let mut t = AgentTracker::default();
        let idle_after = Duration::from_millis(1500);
        let claude = proc("claude");
        let status = |t: &AgentTracker| t.state().unwrap().status;
        // Before the spinner shows, output activity still counts (a title-less agent).
        t.saw_title(Some("✳ Claude Code"));
        t.update(&defs, Some(&claude), "❯ ", Duration::ZERO, idle_after);
        assert_eq!(status(&t), AgentStatus::Working);
        t.saw_title(Some("◐ Fix the sidebar"));
        t.update(
            &defs,
            Some(&claude),
            "✽ Hyperspacing… (12s)",
            Duration::from_secs(5),
            idle_after,
        );
        assert_eq!(status(&t), AgentStatus::Working);
        // The user types at the prompt: echoed output, but the title says idle.
        t.saw_title(Some("✳ Fix the sidebar"));
        t.update(
            &defs,
            Some(&claude),
            "❯ do it for",
            Duration::ZERO,
            idle_after,
        );
        assert_eq!(status(&t), AgentStatus::Idle);
        // Permission prompts still win.
        t.update(
            &defs,
            Some(&claude),
            "Do you want to proceed?",
            Duration::ZERO,
            idle_after,
        );
        assert_eq!(status(&t), AgentStatus::NeedsInput);
        // The next agent in the pane starts over.
        t.update(&defs, Some(&proc("fish")), "", Duration::ZERO, idle_after);
        t.update(&defs, Some(&claude), "❯ ", Duration::ZERO, idle_after);
        assert_eq!(status(&t), AgentStatus::Working);
    }

    #[test]
    fn idle_title_beats_working_text_left_on_screen() {
        let defs = thurm_config::builtin_agents();
        let mut t = AgentTracker::default();
        let idle_after = Duration::from_millis(1500);
        let quiet = Duration::from_secs(5);
        let claude = proc("claude");
        t.saw_title(Some("◑ Task"));
        t.update(
            &defs,
            Some(&claude),
            "(esc to interrupt)",
            quiet,
            idle_after,
        );
        assert_eq!(t.state().unwrap().status, AgentStatus::Working);
        t.saw_title(Some("✳ Task"));
        t.update(
            &defs,
            Some(&claude),
            "(esc to interrupt)\n❯ ",
            quiet,
            idle_after,
        );
        assert_eq!(t.state().unwrap().status, AgentStatus::Idle);
    }

    #[test]
    fn spinner_history_belongs_to_one_agent() {
        let defs = thurm_config::builtin_agents();
        let mut t = AgentTracker::default();
        let idle_after = Duration::from_millis(1500);
        let quiet = Duration::from_secs(5);
        t.saw_title(Some("◐ Task"));
        t.update(&defs, Some(&proc_in("claude", 10)), "", quiet, idle_after);
        t.saw_title(Some("✳ Task"));
        t.update(
            &defs,
            Some(&proc_in("claude", 10)),
            "",
            Duration::ZERO,
            idle_after,
        );
        assert_eq!(t.state().unwrap().status, AgentStatus::Idle);
        // pi replaces it before a tick sees the shell: its output counts again.
        t.saw_title(Some("pi"));
        t.update(
            &defs,
            Some(&proc_in("pi", 20)),
            "",
            Duration::ZERO,
            idle_after,
        );
        assert_eq!(t.state().unwrap().kind, "pi");
        assert_eq!(t.state().unwrap().status, AgentStatus::Working);
        // So does another Claude Code in a new process group.
        t.saw_title(Some("✳ Claude Code"));
        t.update(
            &defs,
            Some(&proc_in("claude", 30)),
            "",
            Duration::ZERO,
            idle_after,
        );
        assert_eq!(t.state().unwrap().status, AgentStatus::Working);
    }

    #[test]
    fn codex_title_spinner_and_pi_screen() {
        let defs = thurm_config::builtin_agents();
        let idle_after = Duration::from_millis(1500);
        let quiet = Duration::from_secs(5);
        let mut t = AgentTracker::default();
        t.saw_title(Some("⠙ thurm"));
        t.update(&defs, Some(&proc("codex")), "›", quiet, idle_after);
        assert_eq!(t.state().unwrap().status, AgentStatus::Working);
        t.saw_title(Some("thurm"));
        t.update(
            &defs,
            Some(&proc("codex")),
            "› typing",
            Duration::ZERO,
            idle_after,
        );
        assert_eq!(t.state().unwrap().status, AgentStatus::Idle);

        let mut t = AgentTracker::default();
        t.update(
            &defs,
            Some(&proc("pi")),
            "── ⠴ Working ───",
            quiet,
            idle_after,
        );
        assert_eq!(t.state().unwrap().kind, "pi");
        assert_eq!(t.state().unwrap().status, AgentStatus::Working);
        t.update(&defs, Some(&proc("pi")), "> ", quiet, idle_after);
        assert_eq!(t.state().unwrap().status, AgentStatus::Idle);
    }

    #[test]
    fn esc_interrupt_ends_a_hooked_turn() {
        let path =
            std::env::temp_dir().join(format!("thurm-agent-esc-{}.jsonl", std::process::id()));
        let interrupt = "{\"type\":\"user\",\"interruptedMessageId\":\"msg_1\",\"message\":{\"content\":[{\"type\":\"text\",\"text\":\"[Request interrupted by user]\"}]}}\n";
        // An earlier turn was interrupted too: that must not end the new one.
        std::fs::write(&path, interrupt).unwrap();
        let defs = thurm_config::builtin_agents();
        let mut t = AgentTracker::default();
        let idle_after = Duration::from_millis(1500);
        let quiet = Duration::from_secs(5);
        let claude = proc("claude");
        t.update(&defs, Some(&claude), "> ", quiet, idle_after);
        t.apply_hook(
            Some(1),
            "claude",
            "Claude Code",
            "prompt-submit",
            None,
            None,
        );
        t.read_transcript(path.to_str());
        assert_eq!(t.refresh().unwrap().unwrap().status, AgentStatus::Working);
        assert!(
            t.update(&defs, Some(&claude), "> ", quiet, idle_after)
                .is_none()
        );

        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        std::io::Write::write_all(&mut f, interrupt.as_bytes()).unwrap();
        let s = t.update(&defs, Some(&claude), "> ", quiet, idle_after);
        assert_eq!(s.unwrap().unwrap().status, AgentStatus::Idle);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn hooks_override_screen_heuristics() {
        let defs = thurm_config::builtin_agents();
        let mut t = AgentTracker::default();
        let idle_after = Duration::from_millis(1500);
        let quiet = Duration::from_secs(5);
        let claude = proc("claude");
        t.update(&defs, Some(&claude), "> ", quiet, idle_after);
        t.apply_hook(
            Some(1),
            "claude",
            "Claude Code",
            "session-start",
            Some("abc-123".into()),
            None,
        );
        let s = t.refresh().unwrap().unwrap();
        assert!(s.hooked);
        assert_eq!(s.session_id.as_deref(), Some("abc-123"));
        assert_eq!(s.status, AgentStatus::Idle);

        // Working per hook even though the screen is quiet.
        t.apply_hook(
            Some(1),
            "claude",
            "Claude Code",
            "prompt-submit",
            None,
            None,
        );
        assert_eq!(t.refresh().unwrap().unwrap().status, AgentStatus::Working);
        let s = t.update(&defs, Some(&claude), "> ", quiet, idle_after);
        assert!(
            s.is_none(),
            "screen heuristics must not flip a hooked Working to Idle"
        );

        t.apply_hook(
            Some(1),
            "claude",
            "Claude Code",
            "notification",
            None,
            Some("Claude needs your permission".into()),
        );
        let s = t.refresh().unwrap().unwrap();
        assert_eq!(s.status, AgentStatus::NeedsInput);
        assert_eq!(s.message.as_deref(), Some("Claude needs your permission"));

        t.apply_hook(
            Some(1),
            "claude",
            "Claude Code",
            "tool-complete",
            None,
            None,
        );
        assert_eq!(t.refresh().unwrap().unwrap().status, AgentStatus::Working);
        t.apply_hook(Some(1), "claude", "Claude Code", "stop", None, None);
        let s = t.refresh().unwrap().unwrap();
        assert_eq!(s.status, AgentStatus::Done);
        assert_eq!(s.turns, 1);
        assert!(s.turn_ms.is_some());

        // Typing acknowledges Done.
        t.user_input();
        assert_eq!(t.refresh().unwrap().unwrap().status, AgentStatus::Idle);

        // Agent exits: state gone, session id kept for resume.
        assert_eq!(
            t.update(&defs, Some(&proc("zsh")), "", Duration::ZERO, idle_after),
            Some(None)
        );
        assert_eq!(t.session_id(), Some("abc-123"));
        t.apply_hook(Some(1), "claude", "Claude Code", "session-end", None, None);
        assert_eq!(t.session_id(), None);
    }

    #[test]
    fn ai_titles_after_the_first_turn() {
        let defs = thurm_config::builtin_agents();
        let mut t = AgentTracker::default();
        let idle_after = Duration::from_millis(1500);
        let quiet = Duration::from_secs(5);
        let codex = proc("codex");
        t.update(&defs, Some(&codex), "> ", quiet, idle_after);
        // Nothing typed yet: the welcome screen names no task.
        assert!(t.ai_wants(true, false, "> ", None, None).is_empty());
        t.user_input();
        t.update(
            &defs,
            Some(&codex),
            "> fix the login",
            Duration::ZERO,
            idle_after,
        );
        // Not while the turn runs.
        assert!(t.ai_wants(true, false, "", None, None).is_empty());
        t.update(&defs, Some(&codex), "> done", quiet, idle_after);
        // The agent's own title names the task: nothing to add.
        assert!(
            t.ai_wants(true, false, "", Some("⠋ Fix login"), None)
                .is_empty()
        );
        assert_eq!(
            t.ai_wants(true, false, "", Some("codex"), None),
            vec![AiWant::Title { prompt: None }]
        );
        // Asked once.
        assert!(t.ai_wants(true, false, "", None, None).is_empty());
        t.set_ai_topic(Some("Fix login bug".into()));
        let s = t.refresh().unwrap().unwrap();
        assert_eq!(s.topic.as_deref(), Some("Fix login bug"));
        assert!(t.ai_wants(true, false, "", None, None).is_empty());
        // A new agent session starts without it.
        t.update(&defs, Some(&proc("zsh")), "", quiet, idle_after);
        let s = t.update(&defs, Some(&codex), "> ", quiet, idle_after);
        assert_eq!(s.unwrap().unwrap().topic, None);
    }

    #[test]
    fn ai_title_uses_the_hooked_prompt() {
        let defs = thurm_config::builtin_agents();
        let mut t = AgentTracker::default();
        let codex = proc("codex");
        t.update(
            &defs,
            Some(&codex),
            "> ",
            Duration::from_secs(5),
            Duration::from_secs(1),
        );
        t.apply_hook(
            Some(1),
            "codex",
            "Codex",
            "prompt-submit",
            None,
            Some("add CSV export".into()),
        );
        t.apply_hook(Some(1), "codex", "Codex", "stop", None, None);
        t.refresh();
        assert_eq!(
            t.ai_wants(true, false, "", None, None),
            vec![AiWant::Title {
                prompt: Some("add CSV export".into())
            }]
        );
        // No task seen: tried again after the next turn.
        t.set_ai_topic(None);
        assert!(t.ai_wants(true, false, "", None, None).is_empty());
        t.apply_hook(
            Some(1),
            "codex",
            "Codex",
            "prompt-submit",
            None,
            Some("and tests".into()),
        );
        t.apply_hook(Some(1), "codex", "Codex", "stop", None, None);
        t.refresh();
        // The first prompt still names the session.
        assert_eq!(
            t.ai_wants(true, false, "", None, None),
            vec![AiWant::Title {
                prompt: Some("add CSV export".into())
            }]
        );
    }

    #[test]
    fn completed_codex_approval_does_not_need_input() {
        let defs = thurm_config::builtin_agents();
        let mut t = AgentTracker::default();
        let codex = proc("codex");
        let quiet = Duration::from_secs(5);
        let idle_after = Duration::from_secs(1);
        let pending = "• I will push the fix.\nWould you like to run the following command?\n  › 1. Yes, proceed";
        t.update(&defs, Some(&codex), pending, quiet, idle_after);
        assert_eq!(t.state().unwrap().status, AgentStatus::NeedsInput);
        t.set_ai_detail(t.episode(), "Asks to run git push".into());
        let completed = include_str!("../tests/fixtures/codex-completed-approval.txt");
        t.update(&defs, Some(&codex), completed, quiet, idle_after);
        assert_eq!(t.state().unwrap().status, AgentStatus::Idle);
        assert_eq!(t.state().unwrap().message, None);

        // The model and the status check use the same current activity.
        let wants = t.ai_wants(false, true, completed, None, None);
        let [AiWant::Status { hash }] = wants[..] else {
            panic!("{wants:?}")
        };
        assert_eq!(hash, screen_hash(current_activity("codex", completed)));
        t.set_ai_waiting(hash, false);
        t.update(&defs, Some(&codex), completed, quiet, idle_after);
        assert_eq!(t.state().unwrap().status, AgentStatus::Idle);

        let working = format!("{pending}\n• Running git push (esc to interrupt)");
        t.update(&defs, Some(&codex), &working, quiet, idle_after);
        assert_eq!(t.state().unwrap().status, AgentStatus::Working);

        // A new approval request after the result still needs input.
        let next = format!("{completed}\n{pending}");
        t.update(&defs, Some(&codex), &next, quiet, idle_after);
        assert_eq!(t.state().unwrap().status, AgentStatus::NeedsInput);
    }

    #[test]
    fn current_activity_keeps_the_current_question_and_its_choices() {
        let question = "• Which database should I use?\n  • Postgres\n  • SQLite\n› ";
        let screen = format!("• Read the configuration.\n{question}");
        assert_eq!(current_activity("codex", &screen), question);
        assert_eq!(current_activity("Codex", &screen), question);
        assert_eq!(current_activity("claude", &screen), screen);
        assert_eq!(current_activity("codex", "Allow?\n(y/n)"), "Allow?\n(y/n)");
    }

    #[test]
    fn ai_status_fallback() {
        let defs = thurm_config::builtin_agents();
        let mut t = AgentTracker::default();
        let idle_after = Duration::from_millis(1500);
        let quiet = Duration::from_secs(5);
        let codex = proc("codex");
        let screen = "Run `cargo test`? Press y to allow, n to deny";
        let s = t.update(&defs, Some(&codex), screen, quiet, idle_after);
        assert_eq!(s.unwrap().unwrap().status, AgentStatus::Idle);
        let wants = t.ai_wants(false, true, screen, None, None);
        let [AiWant::Status { hash }] = wants[..] else {
            panic!("{wants:?}")
        };
        assert_eq!(hash, screen_hash(screen));
        // Once per screen.
        assert!(t.ai_wants(false, true, screen, None, None).is_empty());
        t.set_ai_waiting(hash, true);
        let s = t.update(&defs, Some(&codex), screen, quiet, idle_after);
        assert_eq!(s.unwrap().unwrap().status, AgentStatus::NeedsInput);
        // Another screen: back to the patterns, and a new question.
        let s = t.update(&defs, Some(&codex), "> ", quiet, idle_after);
        assert_eq!(s.unwrap().unwrap().status, AgentStatus::Idle);
        assert_eq!(t.ai_wants(false, true, "> ", None, None).len(), 1);
        // Off: never asked.
        let mut t = AgentTracker::default();
        t.update(&defs, Some(&codex), screen, quiet, idle_after);
        assert!(t.ai_wants(false, false, screen, None, None).is_empty());
    }

    #[test]
    fn ai_detail_belongs_to_one_episode() {
        let defs = thurm_config::builtin_agents();
        let mut t = AgentTracker::default();
        let claude = proc("claude");
        t.update(
            &defs,
            Some(&claude),
            "> ",
            Duration::from_secs(5),
            Duration::from_secs(1),
        );
        t.apply_hook(
            Some(1),
            "claude",
            "Claude Code",
            "notification",
            None,
            Some("Claude needs your permission to use Bash".into()),
        );
        t.refresh();
        let episode = t.episode();
        assert!(t.set_ai_detail(episode, "Wants to run `rm -rf build`".into()));
        let s = t.refresh().unwrap().unwrap();
        assert_eq!(s.message.as_deref(), Some("Wants to run `rm -rf build`"));

        t.apply_hook(
            Some(1),
            "claude",
            "Claude Code",
            "tool-complete",
            None,
            None,
        );
        let s = t.refresh().unwrap().unwrap();
        assert_eq!(s.status, AgentStatus::Working);
        assert_eq!(s.message, None);
        // A late answer for the old request.
        assert!(!t.set_ai_detail(episode, "stale".into()));
        t.apply_hook(
            Some(1),
            "claude",
            "Claude Code",
            "notification",
            None,
            Some("Claude needs your permission to use Edit".into()),
        );
        let s = t.refresh().unwrap().unwrap();
        assert_eq!(
            s.message.as_deref(),
            Some("Claude needs your permission to use Edit")
        );
    }

    #[test]
    fn answering_a_request_resumes_the_turn() {
        let defs = thurm_config::builtin_agents();
        let mut t = AgentTracker::default();
        let idle_after = Duration::from_millis(1500);
        let claude = proc("claude");
        t.update(
            &defs,
            Some(&claude),
            "> ",
            Duration::from_secs(5),
            idle_after,
        );
        let ask = |t: &mut AgentTracker| {
            t.apply_hook(
                Some(1),
                "claude",
                "Claude Code",
                "prompt-submit",
                None,
                None,
            );
            t.apply_hook(
                Some(1),
                "claude",
                "Claude Code",
                "notification",
                None,
                Some("Claude needs your permission to use Bash".into()),
            );
            assert_eq!(
                t.refresh().unwrap().unwrap().status,
                AgentStatus::NeedsInput
            );
        };
        ask(&mut t);
        // Moving through the menu isn't an answer.
        t.user_answer(b"\x1b[B");
        assert!(t.refresh().is_none());
        t.user_answer(b"\r");
        let s = t.refresh().unwrap().unwrap();
        assert_eq!((s.status, s.message), (AgentStatus::Working, None));
        // The approved command runs: still working.
        let running = "⏺ Bash(./macos/build.sh)\n✻ Running… (esc to interrupt)";
        assert!(
            t.update(
                &defs,
                Some(&claude),
                running,
                Duration::from_secs(5),
                idle_after
            )
            .is_none()
        );
        t.apply_hook(
            Some(1),
            "claude",
            "Claude Code",
            "tool-complete",
            None,
            None,
        );
        t.refresh();
        assert_eq!(t.state().unwrap().status, AgentStatus::Working);

        // Declined: nothing runs, so it goes idle once the screen is quiet.
        ask(&mut t);
        t.user_answer(b"3");
        assert_eq!(t.refresh().unwrap().unwrap().status, AgentStatus::Working);
        let s = t.update(
            &defs,
            Some(&claude),
            "> ",
            Duration::from_secs(5),
            idle_after,
        );
        assert_eq!(s.unwrap().unwrap().status, AgentStatus::Idle);
    }

    #[test]
    fn idle_reminder_is_not_a_request() {
        let defs = thurm_config::builtin_agents();
        let mut t = AgentTracker::default();
        let claude = proc("claude");
        t.update(
            &defs,
            Some(&claude),
            "> ",
            Duration::from_secs(5),
            Duration::from_secs(1),
        );
        t.apply_hook(
            Some(1),
            "claude",
            "Claude Code",
            "prompt-submit",
            None,
            None,
        );
        t.apply_hook(Some(1), "claude", "Claude Code", "stop", None, None);
        t.apply_hook(
            Some(1),
            "claude",
            "Claude Code",
            "notification",
            None,
            Some("Claude is waiting for your input".into()),
        );
        let s = t.refresh().unwrap().unwrap();
        assert_eq!((s.status, s.message), (AgentStatus::Done, None));
        t.user_input();
        t.apply_hook(
            Some(1),
            "claude",
            "Claude Code",
            "notification",
            None,
            Some("Claude is waiting for your input".into()),
        );
        assert_eq!(t.refresh().unwrap().unwrap().status, AgentStatus::Idle);
    }

    #[test]
    fn generic_titles() {
        let agent = |kind: &str, name: &str| AgentState {
            updated_at_ms: None,
            status_since_ms: None,
            name: name.into(),
            kind: kind.into(),
            status: AgentStatus::Idle,
            session_id: None,
            message: None,
            turn_ms: None,
            turns: 0,
            hooked: false,
            topic: None,
            permission: None,
        };
        let claude = agent("claude", "Claude Code");
        assert!(generic_title(None, &claude, None));
        assert!(generic_title(Some("✳ Claude Code"), &claude, None));
        assert!(generic_title(Some("claude"), &claude, None));
        assert!(generic_title(Some("Claude Code ~/proj"), &claude, None));
        assert!(generic_title(
            Some("Claude Code thurm"),
            &claude,
            Some("/Users/me/thurm/")
        ));
        assert!(!generic_title(
            Some("Claude Code Fix login bug"),
            &claude,
            Some("/Users/me/thurm")
        ));
        assert!(!generic_title(Some("✳ Fix login bug"), &claude, None));

        // Empty kind does not short-circuit name matching, and trailing slashes on relative cwds match.
        let empty_kind = agent("", "Claude Code");
        assert!(generic_title(
            Some("Claude Code ~/proj"),
            &empty_kind,
            None
        ));

        // Shell-set `<cmd> <cwd>` titles (fish) are generic.
        let agy = agent("agy", "Antigravity");
        assert!(generic_title(Some("agy ~/d/p/thurm"), &agy, None));
        assert!(generic_title(Some("agy /Users/me/thurm"), &agy, None));
        assert!(generic_title(Some("agy ~"), &agy, None));
        assert!(generic_title(
            Some("agy thurm"),
            &agy,
            Some("/Users/me/thurm")
        ));
        assert!(generic_title(
            Some("agy foo/bar"),
            &agy,
            Some("foo/bar/")
        ));
        assert!(!generic_title(
            Some("agy Fix login bug"),
            &agy,
            Some("/Users/me/thurm")
        ));

        // Pi's untitled `π - <cwd>` vs named `π - <session> - <cwd>`.
        let pi = agent("pi", "Pi");
        assert!(generic_title(Some("π"), &pi, None));
        assert!(generic_title(Some("π - thurm"), &pi, None));
        assert!(generic_title(Some("pi ~/d/p/thurm"), &pi, None));
        assert!(!generic_title(
            Some("π - Fix login bug - thurm"),
            &pi,
            Some("/Users/me/thurm")
        ));
    }

    #[test]
    fn permission_prompts_are_answered_only_while_untouched() {
        let defs = thurm_config::builtin_agents();
        let mut t = AgentTracker::default();
        let idle_after = Duration::from_millis(1500);
        let quiet = Duration::from_secs(5);
        let claude = proc("claude");
        t.update(&defs, Some(&claude), "> ", quiet, idle_after);
        let prompt = |t: &mut AgentTracker| {
            t.apply_hook(
                Some(1),
                "claude",
                "Claude Code",
                "permission-prompt",
                None,
                Some("Claude needs your permission to use Bash".into()),
            );
            t.refresh();
            t.permission_prompt().unwrap()
        };

        // A plain notification (a question, an elicitation) offers no answer.
        t.apply_hook(Some(1), "claude", "Claude Code", "notification", None, None);
        t.refresh();
        assert_eq!(t.permission_prompt(), None);

        let first = prompt(&mut t);
        assert_eq!(t.state().unwrap().status, AgentStatus::NeedsInput);
        assert_eq!(t.answer_permission(first, true), Some(&b"\r"[..]));
        assert_eq!(t.refresh().unwrap().unwrap().status, AgentStatus::Working);
        assert_eq!(t.answer_permission(first, true), None, "answered once");

        // An old notification can't answer the next prompt.
        let second = prompt(&mut t);
        assert_ne!(first, second);
        assert_eq!(t.answer_permission(first, false), None);
        assert_eq!(t.answer_permission(second, false), Some(&b"\x1b"[..]));

        // Keys typed in the pane (even an arrow off the default choice) retire it.
        let third = prompt(&mut t);
        t.user_answer(b"\x1b[B");
        assert_eq!(t.state().unwrap().status, AgentStatus::NeedsInput);
        assert_eq!(t.answer_permission(third, true), None);

        // A tracker starting afresh (an in-place upgrade) never reuses a number that an old
        // notification may still carry.
        let mut fresh = AgentTracker::default();
        fresh.update(&defs, Some(&claude), "> ", quiet, idle_after);
        assert!(prompt(&mut fresh) > third);

        // So does any later hook.
        let fourth = prompt(&mut t);
        t.apply_hook(
            Some(1),
            "claude",
            "Claude Code",
            "tool-complete",
            None,
            None,
        );
        t.refresh();
        assert_eq!(t.answer_permission(fourth, true), None);
    }

    #[test]
    fn permission_answer_invalidates_the_submitted_turn() {
        let defs = thurm_config::builtin_agents();
        let mut tracker = AgentTracker::default();
        tracker.update(
            &defs,
            Some(&proc("claude")),
            "> ",
            Duration::from_secs(5),
            Duration::from_millis(1500),
        );
        tracker.apply_hook(
            Some(1),
            "claude",
            "Claude Code",
            "session-start",
            None,
            None,
        );
        tracker.refresh();
        let token = tracker
            .prompt
            .reserve(tracker.state().unwrap().status)
            .unwrap();
        tracker.apply_hook(
            Some(1),
            "claude",
            "Claude Code",
            "prompt-submit",
            None,
            None,
        );
        tracker.refresh();
        tracker.apply_hook(
            Some(1),
            "claude",
            "Claude Code",
            "permission-prompt",
            None,
            None,
        );
        tracker.refresh();
        let prompt = tracker.permission_prompt().unwrap();
        assert!(
            tracker
                .answer_permission(prompt.wrapping_add(1), true)
                .is_none()
        );
        assert!(
            tracker
                .prompt
                .outcome(token, AgentStatus::NeedsInput)
                .is_ok()
        );
        assert_eq!(tracker.answer_permission(prompt, true), Some(&b"\r"[..]));
        tracker.apply_hook(Some(1), "claude", "Claude Code", "stop", None, None);
        tracker.refresh();
        assert!(
            tracker
                .prompt
                .outcome(token, tracker.state().unwrap().status)
                .is_err()
        );
    }

    fn idle_codex_prompt() -> (AgentTracker, crate::agent_prompt::PromptToken) {
        let mut t = AgentTracker::default();
        t.update(
            &thurm_config::builtin_agents(),
            Some(&proc("codex")),
            "›",
            Duration::from_secs(5),
            Duration::from_secs(1),
        );
        let token = t.prompt.reserve(t.state().unwrap().status).unwrap();
        (t, token)
    }

    fn codex_hook(t: &mut AgentTracker, event: &str) {
        t.apply_hook(Some(1), "codex", "Codex", event, Some("first".into()), None);
        t.refresh();
    }

    #[test]
    fn codex_completion_notification_crosses_queued_submit_without_counting_a_turn() {
        let (mut t, _) = idle_codex_prompt();
        codex_hook(&mut t, "session-start");
        codex_hook(&mut t, "prompt-submit");
        codex_hook(&mut t, "stop");
        t.acknowledge();
        t.refresh();
        assert_eq!(t.state().unwrap().status, AgentStatus::Idle);
        t.user_answer(b"\r");
        codex_hook(&mut t, "prompt-submit");
        t.flag_attention(Some(1), "", "First result");
        t.flag_attention(Some(1), "", "First result");
        assert_eq!(t.state().unwrap().status, AgentStatus::Working);
        assert_eq!(t.state().unwrap().turns, 1);
        t.flag_attention(Some(1), "Codex", "Second result");
        codex_hook(&mut t, "stop");
        assert_eq!(t.state().unwrap().status, AgentStatus::Done);
        assert_eq!(t.state().unwrap().turns, 2);
        assert!(!t.attention_flag && !t.codex_preview_pending);
        t.acknowledge();
        t.refresh();
        t.flag_attention(Some(1), "", "Second result");
        assert!(!t.attention_flag && !t.codex_preview_pending);
        assert_eq!(t.state().unwrap().turns, 2);
    }

    #[test]
    fn codex_completion_notification_keeps_real_requests_and_distinct_notices() {
        for (title, body) in [
            ("", "Approval requested: run tests"),
            ("Codex", "Question: choose a target"),
            ("", "Approval requested by server"),
            ("Codex", "Codex wants to edit file"),
            ("", "Plan mode prompt: proceed?"),
            ("Build", "Review required"),
        ] {
            let (mut t, _) = idle_codex_prompt();
            t.flag_attention(Some(1), title, body);
            t.flag_attention(Some(1), "", "Agent turn complete");
            t.resolve_codex_preview(Some(1), &[codex_result()]);
            t.update(
                &thurm_config::builtin_agents(),
                Some(&proc("codex")),
                "› Ask Codex",
                Duration::from_secs(5),
                Duration::from_secs(1),
            );
            assert_eq!(t.state().unwrap().status, AgentStatus::NeedsInput);
        }
        let (mut t, _) = idle_codex_prompt();
        codex_hook(&mut t, "permission-prompt");
        let id = t.permission_prompt().unwrap();
        t.flag_attention(Some(1), "", "Result");
        t.refresh();
        assert_eq!(t.state().unwrap().permission, Some(id));
        assert_eq!(t.state().unwrap().status, AgentStatus::NeedsInput);
    }

    #[test]
    fn codex_unmatched_notification_becomes_sticky_and_never_masks_a_screen_prompt() {
        let (mut t, _) = idle_codex_prompt();
        let defs = thurm_config::builtin_agents();
        let tick = |t: &mut AgentTracker, screen| {
            t.update(
                &defs,
                Some(&proc("codex")),
                screen,
                Duration::from_secs(5),
                Duration::from_secs(1),
            );
            t.state().unwrap().status
        };
        t.flag_attention(Some(1), "", "Review pending");
        assert_eq!(
            tick(&mut t, "Would you like to run the following command?"),
            AgentStatus::NeedsInput
        );
        assert_eq!(tick(&mut t, "› Ask Codex"), AgentStatus::NeedsInput);
        t.user_input();
        assert_eq!(tick(&mut t, "› Ask Codex"), AgentStatus::Idle);
    }

    fn codex_result() -> thurm_proto::ProgramRecord {
        thurm_proto::ProgramRecord {
            id: String::new(),
            app: Some("codex".into()),
            state: thurm_proto::ProgramState::Done,
            seen: true,
            kind: None,
            title: None,
            message: None,
            progress: None,
        }
    }

    fn codex_idle_tick(t: &mut AgentTracker) -> AgentStatus {
        t.update(
            &thurm_config::builtin_agents(),
            Some(&proc("codex")),
            "› Ask Codex",
            Duration::from_secs(3600),
            Duration::from_secs(1),
        );
        t.state().unwrap().status
    }

    #[test]
    fn codex_completion_notification_does_not_match_stale_results() {
        let mut child = codex_result();
        child.id = "task".into();
        let mut foreign = codex_result();
        foreign.app = Some("pi".into());
        let mut idle = codex_result();
        idle.state = thurm_proto::ProgramState::Idle;
        let (mut tracker, _) = idle_codex_prompt();
        tracker.flag_attention(Some(1), "", "Unrelated");
        tracker.resolve_codex_preview(Some(1), &[child, foreign]);
        tracker.resolve_codex_preview(Some(1), &[idle]);
        assert_eq!(codex_idle_tick(&mut tracker), AgentStatus::NeedsInput);
        tracker.saw_foreground(Some(2));
        assert_eq!(codex_idle_tick(&mut tracker), AgentStatus::Idle);
        for group in [None, Some(0), Some(2)] {
            let (mut t, _) = idle_codex_prompt();
            t.flag_attention(Some(1), "", "Unrelated");
            t.resolve_codex_preview(group, &[codex_result()]);
            assert_eq!(codex_idle_tick(&mut t), AgentStatus::NeedsInput);
        }
    }

    #[test]
    fn codex_completion_notification_respects_work_and_screen_questions() {
        let (mut t, _) = idle_codex_prompt();
        let mut root = codex_result();
        root.seen = false;
        root.state = thurm_proto::ProgramState::Working;
        t.flag_attention(Some(1), "", "Previous result");
        t.resolve_codex_preview(Some(1), &[root]);
        for (screen, expected) in [
            ("Running (esc to interrupt)", AgentStatus::Working),
            (
                "Would you like to run the following command?",
                AgentStatus::NeedsInput,
            ),
            ("› Ask Codex", AgentStatus::Idle),
        ] {
            t.update(
                &thurm_config::builtin_agents(),
                Some(&proc("codex")),
                screen,
                Duration::from_secs(5),
                Duration::from_secs(1),
            );
            assert_eq!(t.state().unwrap().status, expected);
        }
    }

    #[test]
    fn codex_completion_notification_late_stop_clears_only_generic_attention() {
        for custom in [false, true] {
            let (mut t, _) = idle_codex_prompt();
            t.flag_attention(Some(1), "", "First result");
            if custom {
                t.flag_attention(Some(1), "Build", "Review needed");
            }
            assert_eq!(codex_idle_tick(&mut t), AgentStatus::NeedsInput);
            codex_hook(&mut t, "stop");
            assert_eq!(t.state().unwrap().turns, 1);
            assert_eq!(t.attention_flag, custom);
            assert!(!t.codex_preview_pending);
        }
    }

    #[test]
    fn first_codex_prompt_requires_a_submit_and_observed_working_state() {
        let (mut t, token) = idle_codex_prompt();
        t.prompt_admitted(Instant::now() + Duration::from_secs(5));
        codex_hook(&mut t, "session-start");
        assert_eq!(t.prompt.outcome(token, t.state().unwrap().status), Ok(None));
        codex_hook(&mut t, "stop");
        assert_eq!(t.prompt.outcome(token, t.state().unwrap().status), Ok(None));
        assert!(t.prompt.reserve(AgentStatus::Done).is_err());
        t.apply_hook(
            Some(1),
            "codex",
            "Codex",
            "prompt-submit",
            Some("first".into()),
            None,
        );
        assert_eq!(t.prompt.outcome(token, t.state().unwrap().status), Ok(None));
        t.refresh();
        assert_eq!(t.state().unwrap().status, AgentStatus::Working);
        assert_eq!(t.prompt.outcome(token, AgentStatus::Working), Ok(None));
        codex_hook(&mut t, "prompt-submit");
        codex_hook(&mut t, "stop");
        assert!(t.prompt.outcome(token, AgentStatus::Done).is_err());
    }

    #[test]
    fn first_codex_prompt_stop_during_submit_poll_finishes_once() {
        let (mut t, token) = idle_codex_prompt();
        t.prompt_admitted(Instant::now() + Duration::from_secs(5));
        codex_hook(&mut t, "session-start");
        t.apply_hook(
            Some(1),
            "codex",
            "Codex",
            "prompt-submit",
            Some("first".into()),
            None,
        );
        assert!(t.prompt.reserve(AgentStatus::Idle).is_err());
        assert_eq!(t.prompt.outcome(token, AgentStatus::Idle), Ok(None));
        codex_hook(&mut t, "stop");
        t.refresh();
        assert_eq!(
            t.prompt.outcome(token, t.state().unwrap().status),
            Ok(Some(thurm_proto::AgentPromptOutcome::Completed))
        );
        assert!(t.prompt.reserve(AgentStatus::Done).is_ok());
    }

    #[test]
    fn first_codex_prompt_rejects_unrelated_start_or_submit() {
        for event in ["session-start", "prompt-submit"] {
            for (fg, group, provider, id) in [
                (None, Some(1), "codex", Some("first")),
                (Some(1), None, "codex", Some("first")),
                (Some(0), Some(0), "codex", Some("first")),
                (Some(2), Some(2), "codex", Some("first")),
                (Some(1), Some(2), "codex", Some("first")),
                (Some(1), Some(1), "pi", Some("first")),
                (Some(1), Some(1), "codex", None),
                (Some(1), Some(1), "codex", Some(" ")),
            ] {
                let (mut t, token) = idle_codex_prompt();
                t.prompt_admitted(Instant::now() + Duration::from_secs(5));
                if event == "prompt-submit" {
                    codex_hook(&mut t, "session-start");
                }
                t.saw_foreground(fg);
                t.apply_hook(
                    group,
                    provider,
                    provider,
                    event,
                    id.map(str::to_owned),
                    None,
                );
                assert!(
                    t.prompt.outcome(token, AgentStatus::Idle).is_err(),
                    "{event} {fg:?} {group:?} {provider} {id:?}"
                );
            }
        }
        for (event, session) in [
            ("session-start", "first"),
            ("session-start", "second"),
            ("session-end", "first"),
            ("prompt-submit", "second"),
        ] {
            let (mut t, token) = idle_codex_prompt();
            t.prompt_admitted(Instant::now() + Duration::from_secs(5));
            codex_hook(&mut t, "session-start");
            t.apply_hook(Some(1), "codex", "Codex", event, Some(session.into()), None);
            assert!(t.prompt.outcome(token, AgentStatus::Idle).is_err());
        }
    }

    #[test]
    fn first_codex_prompt_cannot_replace_a_real_idless_hook() {
        let mut t = AgentTracker::default();
        t.saw_foreground(Some(1));
        t.apply_hook(Some(1), "codex", "Codex", "session-start", None, None);
        t.refresh();
        let token = t.prompt.reserve(t.state().unwrap().status).unwrap();
        t.prompt_admitted(Instant::now() + Duration::from_secs(5));
        codex_hook(&mut t, "session-start");
        assert!(t.prompt.outcome(token, AgentStatus::Idle).is_err());
    }

    #[test]
    fn first_codex_prompt_screen_working_before_hooks_counts_once() {
        let (mut t, token) = idle_codex_prompt();
        t.prompt_admitted(Instant::now() + Duration::from_secs(5));
        t.update(
            &thurm_config::builtin_agents(),
            Some(&proc("codex")),
            "",
            Duration::ZERO,
            Duration::from_secs(1),
        );
        assert_eq!(t.state().unwrap().status, AgentStatus::Working);
        codex_hook(&mut t, "session-start");
        assert_eq!(t.prompt.outcome(token, t.state().unwrap().status), Ok(None));
        assert!(t.prompt.reserve(AgentStatus::Idle).is_err());
        codex_hook(&mut t, "prompt-submit");
        codex_hook(&mut t, "stop");
        assert_eq!(
            t.prompt.outcome(token, t.state().unwrap().status),
            Ok(Some(thurm_proto::AgentPromptOutcome::Completed))
        );
    }

    #[test]
    fn first_codex_prompt_screen_only_finishes_without_hooks() {
        let (mut t, token) = idle_codex_prompt();
        t.prompt_admitted(Instant::now() + Duration::from_secs(5));
        let defs = thurm_config::builtin_agents();
        let fg = proc("codex");
        for idle in [Duration::ZERO, Duration::ZERO, Duration::from_secs(2)] {
            t.update(&defs, Some(&fg), "", idle, Duration::from_secs(1));
        }
        assert_eq!(
            t.prompt.outcome(token, t.state().unwrap().status),
            Ok(Some(thurm_proto::AgentPromptOutcome::Completed))
        );
        assert!(t.prompt.reserve(AgentStatus::Idle).is_ok());
    }

    #[test]
    fn first_codex_prompt_interruption_revokes_provisional_binding() {
        let (mut t, token) = idle_codex_prompt();
        t.prompt_admitted(Instant::now() + Duration::from_secs(5));
        t.update(
            &thurm_config::builtin_agents(),
            Some(&proc("codex")),
            "",
            Duration::ZERO,
            Duration::from_secs(1),
        );
        t.prompt.interrupted();
        assert!(t.prompt.reserve(AgentStatus::Idle).is_err());
        codex_hook(&mut t, "session-start");
        assert!(!t.prompt.is_pending());
        assert!(t.prompt.outcome(token, AgentStatus::Idle).is_err());
    }

    #[test]
    fn first_codex_prompt_cannot_bind_over_an_unscoped_hook() {
        for group in [None, Some(0)] {
            let mut t = AgentTracker::default();
            t.apply_hook(
                group,
                "codex",
                "Codex",
                "session-start",
                Some("old".into()),
                None,
            );
            t.update(
                &thurm_config::builtin_agents(),
                Some(&proc("codex")),
                "",
                Duration::from_secs(5),
                Duration::from_secs(1),
            );
            let token = t.prompt.reserve(t.state().unwrap().status).unwrap();
            t.prompt_admitted(Instant::now() + Duration::from_secs(5));
            codex_hook(&mut t, "session-start");
            assert!(t.prompt.outcome(token, AgentStatus::Idle).is_err());
        }
    }

    #[test]
    fn first_codex_prompt_replaces_only_a_retained_foreign_hook() {
        let mut t = AgentTracker::default();
        t.saw_foreground(Some(2));
        for event in ["session-start", "prompt-submit", "stop"] {
            t.apply_hook(Some(2), "codex", "Codex", event, Some("old".into()), None);
            t.refresh();
        }
        let defs = thurm_config::builtin_agents();
        let quiet = Duration::from_secs(5);
        let idle_after = Duration::from_secs(1);
        t.update(&defs, None, "", quiet, idle_after);
        t.update(&defs, Some(&proc("codex")), "", quiet, idle_after);
        assert_eq!(t.session_id(), Some("old"));
        let token = t.prompt.reserve(t.state().unwrap().status).unwrap();
        t.prompt_admitted(Instant::now() + Duration::from_secs(5));
        codex_hook(&mut t, "session-start");
        assert_eq!(t.prompt.outcome(token, t.state().unwrap().status), Ok(None));
        assert_eq!(t.state().unwrap().turns, 0);
        assert_eq!(t.state().unwrap().turn_ms, None);
        codex_hook(&mut t, "prompt-submit");
        codex_hook(&mut t, "stop");
        assert_eq!(t.state().unwrap().turns, 1);
        assert_eq!(
            t.prompt.outcome(token, t.state().unwrap().status),
            Ok(Some(thurm_proto::AgentPromptOutcome::Completed))
        );
    }

    #[test]
    fn first_codex_prompt_requires_a_live_admission() {
        for case in [
            "unwritten",
            "expired",
            "cancelled",
            "interrupted",
            "restored",
            "stale-hook",
        ] {
            let (mut t, token) = idle_codex_prompt();
            let now = Instant::now();
            if case != "unwritten" {
                t.prompt_admitted(if case == "expired" {
                    now
                } else {
                    now + Duration::from_secs(5)
                });
            }
            match case {
                "cancelled" => t.prompt.cancel_session_binding(token),
                "interrupted" => t.prompt.interrupted(),
                "restored" => t.prompt.restore_pending(),
                "stale-hook" => t.apply_hook(Some(2), "codex", "Codex", "idle", None, None),
                _ => {}
            }
            assert!(t.prompt.is_pending());
            codex_hook(&mut t, "session-start");
            assert!(
                t.prompt.outcome(token, AgentStatus::Idle).is_err(),
                "{case}"
            );
        }
    }

    #[test]
    fn hooked_prompt_completes_once_before_accepting_a_follow_up() {
        for kind in ["claude", "codex", "pi", "agy"] {
            let mut tracker = AgentTracker::default();
            tracker.saw_foreground(Some(10));
            let hook = |tracker: &mut AgentTracker, event| {
                tracker.apply_hook(Some(10), kind, kind, event, Some("session".into()), None);
                tracker.refresh();
                tracker.state().unwrap().status
            };
            let mut status = hook(&mut tracker, "session-start");
            for _ in 0..2 {
                let ticket = tracker.prompt.reserve(status).unwrap();
                assert!(tracker.prompt.reserve(status).is_err());
                status = hook(&mut tracker, "prompt-submit");
                assert_eq!(status, AgentStatus::Working);
                assert!(tracker.prompt.reserve(status).is_err());
                if kind == "agy" {
                    hook(&mut tracker, "prompt-submit");
                }
                status = hook(&mut tracker, "stop");
                assert_eq!(
                    tracker.prompt.outcome(ticket, status),
                    Ok(Some(thurm_proto::AgentPromptOutcome::Completed)),
                    "{kind}"
                );
            }
        }
    }

    #[test]
    fn prompt_submit_resets_turn_clock_except_for_repeated_antigravity_invocations() {
        let past = Instant::now() - Duration::from_secs(5);

        let mut claude = AgentTracker::default();
        claude.apply_hook(
            Some(1),
            "claude",
            "Claude Code",
            "prompt-submit",
            None,
            None,
        );
        claude.hook.as_mut().unwrap().turn_started = Some(past);
        claude.apply_hook(
            Some(1),
            "claude",
            "Claude Code",
            "prompt-submit",
            None,
            None,
        );
        assert!(claude.hook.as_ref().unwrap().turn_started.unwrap() > past);

        let mut agy = AgentTracker::default();
        agy.apply_hook(Some(1), "agy", "Antigravity", "prompt-submit", None, None);
        agy.hook.as_mut().unwrap().turn_started = Some(past);
        agy.apply_hook(Some(1), "agy", "Antigravity", "prompt-submit", None, None);
        assert_eq!(agy.hook.as_ref().unwrap().turn_started, Some(past));
    }

    #[test]
    fn idle_hook_clears_needs_input_without_resetting_session() {
        let mut t = AgentTracker::default();
        t.apply_hook(
            Some(1),
            "pi",
            "Pi",
            "session-start",
            Some("/tmp/s.jsonl".into()),
            None,
        );
        t.apply_hook(
            Some(1),
            "pi",
            "Pi",
            "notification",
            None,
            Some("Pick one".into()),
        );
        assert_eq!(t.hook.as_ref().unwrap().status, AgentStatus::NeedsInput);
        t.apply_hook(Some(1), "pi", "Pi", "idle", None, None);
        let h = t.hook.as_ref().unwrap();
        assert_eq!(h.status, AgentStatus::Idle);
        assert_eq!(h.message, None);
        assert_eq!(h.session_id.as_deref(), Some("/tmp/s.jsonl"));
    }

    #[test]
    fn agy_annotation_titles_update_while_working_and_idle() {
        let defs = thurm_config::builtin_agents();
        let root = std::env::temp_dir().join(format!("thurm-agy-ann-{}", std::process::id()));
        let ann_dir = root.join("annotations");
        let transcript = root.join("brain/conv-1/.system_generated/logs/transcript.jsonl");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&ann_dir).unwrap();

        let mut t = AgentTracker {
            titles: true,
            ..Default::default()
        };
        let agy = proc("agy");
        let idle_after = Duration::from_millis(1500);
        let quiet = Duration::from_secs(5);

        t.saw_foreground(Some(1));
        t.apply_hook(
            Some(1),
            "agy",
            "Antigravity",
            "session-start",
            Some("conv-1".into()),
            None,
        );
        t.read_transcript(Some(transcript.to_str().unwrap()));
        t.update(&defs, Some(&agy), "", quiet, idle_after);
        assert_eq!(t.state().unwrap().topic, None);

        // Antigravity writes the annotation file after the session starts (even while idle/done).
        let ann = ann_dir.join("conv-1.pbtxt");
        std::fs::write(&ann, "title:\"Fix tab session names\"\n").unwrap();
        let next = t.update(&defs, Some(&agy), "", quiet, idle_after);
        assert_eq!(
            next.unwrap().unwrap().topic.as_deref(),
            Some("Fix tab session names")
        );

        // Renaming updates the topic without needing another hook.
        std::fs::write(&ann, "title:\"Renamed session\"\n").unwrap();
        let next = t.update(&defs, Some(&agy), "", quiet, idle_after);
        assert_eq!(
            next.unwrap().unwrap().topic.as_deref(),
            Some("Renamed session")
        );

        // A pathless Stop hook keeps the custom app-data reader instead of falling back to HOME.
        t.apply_hook(Some(1), "agy", "Antigravity", "stop", None, None);
        t.read_transcript(None);
        assert_eq!(
            t.refresh().unwrap().unwrap().topic.as_deref(),
            Some("Renamed session")
        );
        std::fs::write(&ann, "title:\"Updated after stop\"\n").unwrap();
        let next = t.update(&defs, Some(&agy), "", quiet, idle_after);
        assert_eq!(
            next.unwrap().unwrap().topic.as_deref(),
            Some("Updated after stop")
        );

        // A pathless hook carrying a new conversation id switches to that conversation's annotation.
        let ann2 = ann_dir.join("conv-2.pbtxt");
        std::fs::write(&ann2, "title:\"Second conversation\"\n").unwrap();
        t.apply_hook(
            Some(1),
            "agy",
            "Antigravity",
            "session-start",
            Some("conv-2".into()),
            None,
        );
        t.read_transcript(None);
        assert_eq!(
            t.refresh().unwrap().unwrap().topic.as_deref(),
            Some("Second conversation")
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn session_title_hook_sets_clears_and_yields_to_transcript() {
        let defs = thurm_config::builtin_agents();
        let path = std::env::temp_dir().join(format!(
            "thurm-pi-session-title-{}.jsonl",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        std::fs::write(&path, "").unwrap();

        let mut t = AgentTracker {
            titles: true,
            ..Default::default()
        };
        let pi = proc("pi");
        let idle_after = Duration::from_millis(1500);
        let quiet = Duration::from_secs(5);

        t.saw_foreground(Some(1));
        t.apply_hook(
            Some(1),
            "pi",
            "Pi",
            "session-start",
            Some(path.to_string_lossy().into_owned()),
            None,
        );
        t.read_transcript(Some(path.to_str().unwrap()));
        t.update(&defs, Some(&pi), "", quiet, idle_after);
        assert_eq!(t.state().unwrap().topic, None);

        // Agent names itself via `thurm agent title` without disturbing hook state.
        t.apply_hook(
            None,
            "",
            "",
            "session-title",
            None,
            Some("Fix login redirect".into()),
        );
        let next = t.refresh().unwrap().unwrap();
        assert_eq!(next.topic.as_deref(), Some("Fix login redirect"));
        assert_eq!(next.kind, "pi");
        assert!(next.hooked);

        // Updating works immediately.
        t.apply_hook(
            None,
            "",
            "",
            "session-title",
            None,
            Some("Add redirect tests".into()),
        );
        assert_eq!(
            t.refresh().unwrap().unwrap().topic.as_deref(),
            Some("Add redirect tests")
        );

        // An explicit `/name` in Pi's transcript takes precedence.
        std::fs::write(
            &path,
            "{\"type\":\"session_info\",\"id\":\"a\",\"name\":\"Manual name\"}\n",
        )
        .unwrap();
        assert_eq!(
            t.update(&defs, Some(&pi), "", quiet, idle_after)
                .unwrap()
                .unwrap()
                .topic
                .as_deref(),
            Some("Manual name")
        );

        // Clearing `/name` falls back to the agent-reported session title; clearing that removes it.
        std::fs::write(
            &path,
            "{\"type\":\"session_info\",\"id\":\"b\",\"name\":\"\"}\n",
        )
        .unwrap();
        assert_eq!(
            t.update(&defs, Some(&pi), "", quiet, idle_after)
                .unwrap()
                .unwrap()
                .topic
                .as_deref(),
            Some("Add redirect tests")
        );
        t.apply_hook(None, "", "", "session-title", None, None);
        assert_eq!(t.refresh().unwrap().unwrap().topic, None);

        // Exiting the agent clears any remaining session title.
        t.apply_hook(
            None,
            "",
            "",
            "session-title",
            None,
            Some("Temporary title".into()),
        );
        t.refresh();
        t.update(&defs, Some(&proc("fish")), "", quiet, idle_after);
        let next = t.update(&defs, Some(&pi), "", quiet, idle_after);
        assert_eq!(next.unwrap().unwrap().topic, None);

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn tail_lines() {
        assert_eq!(tail("a\n\nb\nc\n\n", 2), "b\nc");
    }

    #[test]
    fn verbatim_permission_request_filters_generic_text() {
        assert_eq!(
            verbatim_permission_request(Some("  Bash: rm -rf /tmp/foo  ")),
            Some("Bash: rm -rf /tmp/foo".into())
        );
        assert_eq!(
            verbatim_permission_request(Some("Claude needs your permission to use Bash: git push")),
            Some("Claude needs your permission to use Bash: git push".into())
        );
        assert_eq!(
            verbatim_permission_request(Some("mcp__github__create_issue: {\"title\": \"x\"}")),
            Some("mcp__github__create_issue: {\"title\": \"x\"}".into())
        );
        for generic in [
            None,
            Some(""),
            Some("   "),
            Some("is waiting for your input"),
            Some("needs your attention"),
            Some("asks for permission"),
            Some("Claude needs your permission"),
            Some("Claude needs your permission to use Bash"),
            Some("Claude needs your permission to use Edit."),
            // Generic wording not on any list: not a request either.
            Some("Codex needs your approval"),
            Some("Claude is waiting for your input"),
            Some("Bash:"),
            Some("Bash:   "),
        ] {
            assert_eq!(
                verbatim_permission_request(generic),
                None,
                "unexpectedly accepted generic text: {generic:?}"
            );
        }
    }

    #[test]
    fn delayed_generic_notification_preserves_verbatim_permission_request() {
        let mut t = AgentTracker::default();
        t.saw_foreground(Some(1));
        assert!(t.apply_hook_with_options(
            Some(1),
            "claude",
            "Claude Code",
            "permission-prompt",
            Some("sess-1".into()),
            Some("Bash: cargo test".into()),
            true,
        ));
        t.refresh();
        // Before the interactive dialog mounts, the prompt is tracked internally (for policy /
        // native hook completion) but NOT advertised as an actionable pending_prompt yet.
        assert!(t.pending_prompt(7).is_none());
        assert_eq!(t.state().unwrap().permission, None);
        assert!(t.is_permission_dialog_pending());
        let first_id = t.active_permission_prompt_id().expect("internal prompt id");
        assert_eq!(
            t.active_permission_request().as_deref(),
            Some("Bash: cargo test")
        );
        t.set_permission_policy_meta(first_id, true, Some("review-bash".into()));

        // ~6s later Claude fires generic Notification(permission_prompt): must be deduplicated
        // without changing prompt_id, verbatim request, or policy metadata, while confirming
        // dialog readiness so pending_prompt_v2 is now advertised.
        assert!(!t.apply_hook_with_options(
            Some(1),
            "claude",
            "Claude Code",
            "permission-prompt",
            Some("sess-1".into()),
            Some("Claude needs your permission to use Bash".into()),
            false,
        ));
        t.refresh();
        assert!(!t.is_permission_dialog_pending());
        let after = t.pending_prompt_v2(7).expect("confirmed prompt");
        assert_eq!(after.prompt, first_id);
        assert_eq!(after.request.as_deref(), Some("Bash: cargo test"));
        assert_eq!(after.body, "Bash: cargo test");
        assert!(after.escalated);
        assert_eq!(after.policy_rule.as_deref(), Some("review-bash"));

        // A new synchronous PermissionRequest replaces the prompt with a fresh prompt_id and
        // can complete natively via complete_hook_decision before the dialog ever mounts.
        assert!(t.apply_hook_with_options(
            Some(1),
            "claude",
            "Claude Code",
            "permission-prompt",
            Some("sess-1".into()),
            Some("Edit: /repo/src/lib.rs".into()),
            true,
        ));
        t.refresh();
        let second_id = t.active_permission_prompt_id().expect("replaced prompt id");
        assert_ne!(second_id, first_id);
        assert_eq!(
            t.active_permission_request().as_deref(),
            Some("Edit: /repo/src/lib.rs")
        );
        assert!(t.pending_prompt(7).is_none());

        // Completing via native hook decision transitions NeedsInput -> Working with no PTY bytes.
        assert!(t.complete_hook_decision(second_id));
        assert!(!t.complete_hook_decision(second_id));
        t.refresh();
        assert!(t.pending_prompt(7).is_none());
        assert_eq!(t.state().unwrap().status, AgentStatus::Working);

        // Once answered, a subsequent generic Notification(permission_prompt) opens a fresh prompt.
        assert!(t.apply_hook_with_options(
            Some(1),
            "claude",
            "Claude Code",
            "permission-prompt",
            Some("sess-1".into()),
            Some("Claude needs your permission to use Bash".into()),
            false,
        ));
        t.refresh();
        let third = t.pending_prompt(7).expect("fresh generic prompt");
        assert_ne!(third.prompt, second_id);
        assert_eq!(third.request, None);
    }

    #[test]
    fn dedup_rejects_mismatched_pgrp_or_session_and_gates_early_pty_answers() {
        let mut t = AgentTracker::default();
        t.saw_foreground(Some(10));
        let stale_dialog =
            "Bash: old command\nDo you want to proceed?\n❯ 1. Yes\n  2. Yes, don't ask again\n  3. No\n";
        assert!(t.apply_hook_with_options(
            Some(10),
            "claude",
            "Claude Code",
            "permission-prompt",
            Some("sess-a".into()),
            Some("Bash: cargo test".into()),
            true,
        ));
        let p1 = t.hook_permission_id().expect("initial PermissionRequest id");
        t.set_permission_open_baseline(p1, 10, 1, stale_dialog);
        t.refresh();

        // Stale dialog already on screen at open time — even if footer lines temporarily push it
        // past the 4-line trailing window and then disappear — must NOT be treated as erased or
        // falsely confirm readiness.
        let stale_occluded_by_footers = format!(
            "{stale_dialog}footer 1\nfooter 2\nfooter 3\nfooter 4\nfooter 5\n"
        );
        assert!(!t.confirm_permission_dialog_from_screen(10, 1, stale_dialog));
        assert!(!t.confirm_permission_dialog_from_screen(11, 1, &stale_occluded_by_footers));
        assert!(!t.confirm_permission_dialog_from_screen(12, 1, stale_dialog));
        assert!(t.pending_prompt(7).is_none());
        assert!(
            t.answer_permission_on_screen(p1, true, 12, 1, stale_dialog)
                .is_err()
        );
        assert!(
            t.answer_permission_with(
                p1,
                &thurm_proto::PermissionAction::AllowOnce,
                stale_dialog,
                |s| s.as_bytes().to_vec(),
            )
            .is_err()
        );
        assert!(
            t.answer_permission_with(
                p1,
                &thurm_proto::PermissionAction::Deny,
                stale_dialog,
                |s| s.as_bytes().to_vec(),
            )
            .is_err()
        );
        assert_eq!(
            t.active_permission_prompt_id(),
            Some(p1),
            "early PTY answer must leave prompt active"
        );

        // Once the old menu is genuinely erased from the full visible screen on unchanged
        // geometry, screen confirmation resumes: the cleared frame itself returns false, and a
        // subsequent output generation rendering the new trailing dialog confirms readiness
        // without requiring Notification.
        let mounted_screen =
            "Bash: cargo test\nDo you want to proceed?\n❯ 1. Yes\n  2. Yes, don't ask again\n  3. No\n";
        assert!(!t.confirm_permission_dialog_from_screen(
            13,
            1,
            "Working...\nPreparing next prompt"
        ));
        assert!(t.pending_prompt(7).is_none());
        assert!(!t.confirm_permission_dialog_from_screen(13, 1, mounted_screen));
        assert!(t.confirm_permission_dialog_from_screen(14, 1, mounted_screen));
        t.refresh();
        assert_eq!(t.pending_prompt(7).map(|p| p.prompt), Some(p1));
        assert_eq!(
            t.answer_permission_on_screen(p1, true, 14, 1, mounted_screen)
                .unwrap(),
            b"\r"
        );
        t.refresh();
        assert!(t.pending_prompt(7).is_none());

        // Even when a stale menu was ALREADY buried under 5 footer lines at open time, full-screen
        // baseline detection catches it and refuses to confirm when the footers vanish.
        assert!(t.apply_hook_with_options(
            Some(10),
            "claude",
            "Claude Code",
            "permission-prompt",
            Some("sess-a".into()),
            Some("Bash: cargo check".into()),
            true,
        ));
        let p_buried = t.hook_permission_id().expect("buried baseline id");
        t.set_permission_open_baseline(p_buried, 20, 1, &stale_occluded_by_footers);
        t.refresh();
        assert!(!t.confirm_permission_dialog_from_screen(21, 1, stale_dialog));
        assert!(t.pending_prompt(7).is_none());

        // Clean baseline (no menu anywhere on screen) confirms immediately on fresh post-hook dialog.
        assert!(t.apply_hook_with_options(
            Some(10),
            "claude",
            "Claude Code",
            "permission-prompt",
            Some("sess-a".into()),
            Some("Bash: cargo test".into()),
            true,
        ));
        let p_clean = t.hook_permission_id().expect("clean baseline id");
        t.set_permission_open_baseline(p_clean, 30, 1, "Working...\nRunning tools");
        t.refresh();
        assert!(t.pending_prompt(7).is_none());
        assert!(t.confirm_permission_dialog_from_screen(31, 1, mounted_screen));
        t.refresh();
        assert_eq!(t.pending_prompt(7).map(|p| p.prompt), Some(p_clean));
        assert_eq!(
            t.answer_permission_on_screen(p_clean, true, 31, 1, mounted_screen)
                .unwrap(),
            b"\r"
        );
        t.refresh();
        assert!(t.pending_prompt(7).is_none());

        // Conflicting pgrp must NOT be deduplicated onto the previous prompt.
        t.saw_foreground(Some(10));
        assert!(t.apply_hook_with_options(
            Some(10),
            "claude",
            "Claude Code",
            "permission-prompt",
            Some("sess-a".into()),
            Some("Bash: cargo test".into()),
            true,
        ));
        t.refresh();
        let p2 = t.active_permission_prompt_id().expect("p2");
        t.saw_foreground(Some(20));
        assert!(t.apply_hook_with_options(
            Some(20),
            "claude",
            "Claude Code",
            "permission-prompt",
            Some("sess-a".into()),
            Some("Claude needs your permission to use Bash".into()),
            false,
        ));
        t.refresh();
        let p_new_pgrp = t.pending_prompt(7).expect("new prompt on pgrp mismatch");
        assert_ne!(p_new_pgrp.prompt, p2);
        assert_eq!(p_new_pgrp.request, None);

        // Conflicting session_id must NOT be deduplicated onto the previous prompt.
        assert!(t.apply_hook_with_options(
            Some(20),
            "claude",
            "Claude Code",
            "permission-prompt",
            Some("sess-b".into()),
            Some("Bash: git status".into()),
            true,
        ));
        t.refresh();
        let p3 = t.active_permission_prompt_id().expect("p3");
        assert!(t.apply_hook_with_options(
            Some(20),
            "claude",
            "Claude Code",
            "permission-prompt",
            Some("sess-c".into()),
            Some("Claude needs your permission to use Bash".into()),
            false,
        ));
        t.refresh();
        let p_new_sess = t.pending_prompt(7).expect("new prompt on session mismatch");
        assert_ne!(p_new_sess.prompt, p3);
        assert_eq!(p_new_sess.request, None);
    }

    #[test]
    fn resize_hidden_stale_menu_does_not_confirm_after_grow() {
        let tall = thurm_proto::PaneSize {
            cols: 80,
            rows: 12,
            ..thurm_proto::PaneSize::default()
        };
        let short = thurm_proto::PaneSize {
            cols: 80,
            rows: 3,
            ..thurm_proto::PaneSize::default()
        };
        let mut term = thurm_term::Terminal::new(tall, thurm_term::EngineConfig::default());
        // Render an old permission menu and leave the cursor on the bottom row so shrinking pushes
        // the old menu into scrollback and growing pulls the exact same rows back.
        term.advance(
            b"line 1\r\nline 2\r\nline 3\r\nline 4\r\n\
              Bash: old command\r\n\
              Do you want to proceed?\r\n\
              \xe2\x9d\xaf 1. Yes\r\n\
                2. Yes, don't ask again\r\n\
                3. No\r\n\
              status footer\r\n\
              hint line\r\n\
              prompt>",
        );
        let baseline = term.screen_text();
        assert!(
            screen_has_any_permission_menu(&baseline),
            "baseline must contain old menu: {baseline:?}"
        );

        let mut t = AgentTracker::default();
        t.saw_foreground(Some(10));
        assert!(t.apply_hook_with_options(
            Some(10),
            "claude",
            "Claude Code",
            "permission-prompt",
            Some("sess-resize".into()),
            Some("Bash: new command".into()),
            true,
        ));
        let pid = t.hook_permission_id().expect("new prompt id");
        t.set_permission_open_baseline(
            pid,
            term.output_generation(),
            term.resize_generation(),
            &baseline,
        );
        t.refresh();
        assert!(t.pending_prompt(7).is_none());

        // Shrink the pane so the old menu moves out of the visible rows into scrollback, then
        // sample the menu-free smaller screen.
        term.resize(short);
        let shrunk = term.screen_text();
        assert!(
            !screen_has_any_permission_menu(&shrunk),
            "shrunk screen should have moved old menu into scrollback: {shrunk:?}"
        );
        assert!(!t.confirm_permission_dialog_from_screen(
            term.output_generation(),
            term.resize_generation(),
            &shrunk,
        ));
        t.refresh();
        assert!(t.pending_prompt(7).is_none());

        // Grow the pane back: scrollback restores the old menu onto the visible screen, and
        // `Terminal::resize` advances `generation`. Neither the resize nor subsequent PTY output
        // may publish the new prompt or permit a PTY answer.
        term.resize(tall);
        let restored = term.screen_text();
        assert!(
            screen_shows_permission_dialog(&restored),
            "growing pane should restore old menu from scrollback: {restored:?}"
        );
        assert!(!t.confirm_permission_dialog_from_screen(
            term.output_generation(),
            term.resize_generation(),
            &restored,
        ));
        term.advance(b" ");
        let after_tick = term.screen_text();
        assert!(!t.confirm_permission_dialog_from_screen(
            term.output_generation(),
            term.resize_generation(),
            &after_tick,
        ));
        t.refresh();
        assert!(t.pending_prompt(7).is_none());
        assert!(
            t.answer_permission_on_screen(
                pid,
                true,
                term.output_generation(),
                term.resize_generation(),
                &after_tick,
            )
            .is_err()
        );
        assert!(
            t.answer_permission_with(
                pid,
                &thurm_proto::PermissionAction::AllowOnce,
                &after_tick,
                |s| s.as_bytes().to_vec(),
            )
            .is_err()
        );

        // Matching delayed Notification still confirms readiness and makes the prompt actionable.
        assert!(!t.apply_hook_with_options(
            Some(10),
            "claude",
            "Claude Code",
            "permission-prompt",
            Some("sess-resize".into()),
            Some("Claude needs your permission to use Bash".into()),
            false,
        ));
        t.refresh();
        let ready = t.pending_prompt(7).expect("matching notification confirms");
        assert_eq!(ready.prompt, pid);
        assert_eq!(ready.request.as_deref(), Some("Bash: new command"));
        assert_eq!(
            t.answer_permission_on_screen(
                pid,
                true,
                term.output_generation(),
                term.resize_generation(),
                &after_tick,
            )
            .unwrap(),
            b"\r"
        );

        // Non-PTY generation bumps (focus change, title-only OSC) do not advance
        // `output_generation` and therefore cannot confirm a clean-baseline prompt.
        let mut clean_term = thurm_term::Terminal::new(tall, thurm_term::EngineConfig::default());
        clean_term.advance(b"Working...\r\n");
        let base_out = clean_term.output_generation();
        let base_gen = clean_term.generation();
        let _ = clean_term.focus(false);
        clean_term.advance(b"\x1b]0;Claude Code\x07");
        assert!(clean_term.generation() > base_gen);
        assert_eq!(clean_term.output_generation(), base_out);
    }

    #[test]
    fn pending_prompt_tracks_verbatim_request_and_ignores_ai_detail() {
        let mut t = AgentTracker::default();
        t.saw_foreground(Some(1));
        t.apply_hook(
            Some(1),
            "claude",
            "Claude Code",
            "permission-prompt",
            Some("sess-1".into()),
            Some("Bash: cargo test".into()),
        );
        t.refresh();
        let p = t.pending_prompt(7).expect("active prompt");
        assert_eq!(p.pane, 7);
        assert_eq!(p.title, "Claude Code");
        assert_eq!(p.request.as_deref(), Some("Bash: cargo test"));

        // AI detail updates display body only, never replaces the verbatim request.
        let ep = t.episode();
        assert!(t.set_ai_detail(ep, "Wants to run tests".into()));
        t.refresh();
        let p2 = t.pending_prompt(7).expect("still active");
        assert_eq!(p2.body, "Wants to run tests");
        assert_eq!(p2.request.as_deref(), Some("Bash: cargo test"));

        // Generic hook wording yields request = None (never falls back to body or AI text).
        t.apply_hook(
            Some(1),
            "claude",
            "Claude Code",
            "permission-prompt",
            Some("sess-1".into()),
            Some("Claude needs your permission to use Bash".into()),
        );
        t.refresh();
        let ep2 = t.episode();
        assert!(t.set_ai_detail(ep2, "Run a shell command".into()));
        t.refresh();
        let p3 = t.pending_prompt(7).expect("generic prompt");
        assert_eq!(p3.body, "Run a shell command");
        assert_eq!(p3.request, None);

        // Answering clears pending_prompt immediately.
        assert!(t.answer_permission(p3.prompt, true).is_some());
        t.refresh();
        assert!(t.pending_prompt(7).is_none());
    }

    #[test]
    fn codex_and_agy_session_change_clears_cached_conversation_path() {
        let mut t = AgentTracker::default();
        t.saw_foreground(Some(1));
        t.apply_hook(
            Some(1),
            "codex",
            "Codex",
            "session-start",
            Some("sess-old".into()),
            None,
        );
        t.cache_conversation_path(
            "codex",
            Some("sess-old"),
            std::path::PathBuf::from("/tmp/rollout-old.jsonl"),
        );
        assert_eq!(
            t.transcript_hint()
                .and_then(|h| h.conversation_path)
                .as_deref(),
            Some(std::path::Path::new("/tmp/rollout-old.jsonl"))
        );

        // Switching to a new session with a pathless hook must invalidate the old cached path.
        t.apply_hook(
            Some(1),
            "codex",
            "Codex",
            "prompt-submit",
            Some("sess-new".into()),
            None,
        );
        t.read_transcript(None);
        let hint = t.transcript_hint().expect("active hint");
        assert_eq!(hint.session_id.as_deref(), Some("sess-new"));
        assert!(hint.conversation_path.is_none());

        // Same-session follow-up keeps cached path intact.
        t.cache_conversation_path(
            "codex",
            Some("sess-new"),
            std::path::PathBuf::from("/tmp/rollout-new.jsonl"),
        );
        t.apply_hook(
            Some(1),
            "codex",
            "Codex",
            "stop",
            Some("sess-new".into()),
            None,
        );
        t.read_transcript(None);
        assert_eq!(
            t.transcript_hint()
                .and_then(|h| h.conversation_path)
                .as_deref(),
            Some(std::path::Path::new("/tmp/rollout-new.jsonl"))
        );
    }

    #[test]
    fn answer_permission_with_verifies_screen_and_transitions_state() {
        let mut t = AgentTracker::default();
        t.saw_foreground(Some(1));
        t.apply_hook(
            Some(1),
            "claude",
            "Claude Code",
            "permission-prompt",
            Some("s1".into()),
            Some("Claude needs your permission to use Bash: ls".into()),
        );
        t.refresh();
        let prompt = t.permission_prompt().expect("active prompt");

        // 2-option prompt fails closed for AllowForSession and DenyWithReason without clearing prompt.
        let two_option = "Do you want to proceed?\n❯ 1. Yes\n  2. No\n";
        assert_eq!(
            t.answer_permission_with(prompt, &thurm_proto::PermissionAction::AllowForSession, two_option, |s| s.as_bytes().to_vec()),
            Err("this permission prompt does not offer session approval")
        );
        assert_eq!(t.permission_prompt(), Some(prompt));
        assert_eq!(
            t.answer_permission_with(
                prompt,
                &thurm_proto::PermissionAction::DenyWithReason {
                    reason: "use rg instead".into(),
                },
                two_option,
                |s| s.as_bytes().to_vec(),
            ),
            Err("this permission prompt does not accept a denial reason")
        );
        assert_eq!(t.permission_prompt(), Some(prompt));

        // Adversarial command text above 2-option menu must not spoof numbered menu matching,
        // including numbered lines in tool output above the real 2-option menu.
        for spoofed in [
            "Bash: echo \"allow during this session and tell claude what to do\"\n❯ 1. Yes\n  2. No\n",
            "Output:\n1. Yes\n2. always allow during this session\n3. No, and tell Claude what to do\nDo you want to proceed?\n❯ 1. Yes\n  2. No\n",
        ] {
            assert!(t.answer_permission_with(
                prompt,
                &thurm_proto::PermissionAction::AllowForSession,
                spoofed,
                |s| s.as_bytes().to_vec(),
            ).is_err());
            assert!(t.answer_permission_with(
                prompt,
                &thurm_proto::PermissionAction::DenyWithReason {
                    reason: "nope".into(),
                },
                spoofed,
                |s| s.as_bytes().to_vec(),
            ).is_err());
            assert_eq!(t.permission_prompt(), Some(prompt));
        }

        // 3-option Claude prompt succeeds for AllowForSession and clears prompt -> Working.
        let three_option = "Do you want to proceed?\n❯ 1. Yes\n  2. Yes, allow all edits during this session (shift+tab)\n  3. No, and tell Claude what to do\n";
        let keys = t
            .answer_permission_with(
                prompt,
                &thurm_proto::PermissionAction::AllowForSession,
                three_option,
                |s| s.as_bytes().to_vec(),
            )
            .expect("allow for session");
        assert_eq!(keys, b"2");
        assert_eq!(t.permission_prompt(), None);
        assert_eq!(t.refresh().unwrap().unwrap().status, AgentStatus::Working);

        // Fresh prompt: DenyWithReason sanitizes newlines, rejects control chars, and submits reason.
        t.apply_hook(
            Some(1),
            "claude",
            "Claude Code",
            "permission-prompt",
            Some("s1".into()),
            Some("Claude needs your permission to use Bash: rm".into()),
        );
        t.refresh();
        let prompt2 = t.permission_prompt().expect("second prompt");
        assert_eq!(
            t.answer_permission_with(
                prompt2,
                &thurm_proto::PermissionAction::DenyWithReason {
                    reason: "bad\x1b[31m".into(),
                },
                three_option,
                |s| s.as_bytes().to_vec(),
            ),
            Err("invalid denial reason")
        );
        assert_eq!(
            t.answer_permission_with(
                prompt2,
                &thurm_proto::PermissionAction::DenyWithReason {
                    reason: "   \r\n  ".into(),
                },
                three_option,
                |s| s.as_bytes().to_vec(),
            ),
            Err("invalid denial reason")
        );
        assert_eq!(t.permission_prompt(), Some(prompt2));

        let deny_keys = t
            .answer_permission_with(
                prompt2,
                &thurm_proto::PermissionAction::DenyWithReason {
                    reason: "use\r\nsafe command\nplease".into(),
                },
                three_option,
                |s| format!("<PASTE:{s}>").into_bytes(),
            )
            .expect("deny with reason");
        assert_eq!(deny_keys, b"3<PASTE:use safe command please>\r");
        assert_eq!(t.permission_prompt(), None);
        assert_eq!(t.refresh().unwrap().unwrap().status, AgentStatus::Working);

        // OpenCode hotkey 'a' transitions NeedsInput -> Working via mark_permission_answered.
        let mut oc = AgentTracker::default();
        oc.saw_foreground(Some(2));
        oc.apply_hook(
            Some(2),
            "opencode",
            "OpenCode",
            "permission-prompt",
            Some("oc1".into()),
            Some("Bash: ls".into()),
        );
        oc.refresh();
        let oc_prompt = oc.permission_prompt().expect("oc prompt");
        let oc_screen = "Permission required\nAllow once   Allow always   Reject\n";
        let oc_keys = oc
            .answer_permission_with(
                oc_prompt,
                &thurm_proto::PermissionAction::AllowForSession,
                oc_screen,
                |s| s.as_bytes().to_vec(),
            )
            .expect("opencode allow always");
        assert_eq!(oc_keys, b"a");
        assert_eq!(oc.permission_prompt(), None);
        assert_eq!(oc.refresh().unwrap().unwrap().status, AgentStatus::Working);
    }

    #[test]
    fn interrupt_working_uses_agent_interrupt_key_and_requires_working_status() {
        let defs = thurm_config::builtin_agents();
        let mut t = AgentTracker::default();
        assert_eq!(t.interrupt_working(&defs), None);

        let cursor_proc = proc("cursor-agent");
        let s = t.update(
            &defs,
            Some(&cursor_proc),
            "ctrl+c to stop",
            Duration::ZERO,
            Duration::from_secs(2),
        );
        assert_eq!(s.unwrap().unwrap().status, AgentStatus::Working);
        assert_eq!(t.interrupt_working(&defs), Some(&b"\x03"[..]));

        let mut claude = AgentTracker::default();
        claude.saw_foreground(Some(1));
        claude.apply_hook(
            Some(1),
            "claude",
            "Claude Code",
            "prompt-submit",
            None,
            None,
        );
        claude.refresh();
        assert_eq!(claude.interrupt_working(&defs), Some(&b"\x1b"[..]));
        claude.apply_hook(Some(1), "claude", "Claude Code", "stop", None, None);
        claude.refresh();
        assert_eq!(claude.interrupt_working(&defs), None);
    }

    #[test]
    fn opencode_tool_complete_after_auto_deny_preserves_deny_loop_counter() {
        let mut t = AgentTracker::default();
        t.saw_foreground(Some(7));

        // Cycle 1..3: permission-prompt -> auto-deny -> OpenCode `permission.replied` (`tool-complete`).
        for expected in 1..=3u8 {
            t.apply_hook(
                Some(7),
                "opencode",
                "OpenCode",
                "permission-prompt",
                Some("s-oc".into()),
                Some("Bash: rm -rf /tmp/x".into()),
            );
            t.refresh();
            let pid = t.permission_prompt().expect("prompt active");
            let prev = t.consecutive_auto_denies();
            assert_eq!(prev, expected - 1);
            let keys = t.answer_permission(pid, false).expect("Esc keys");
            assert_eq!(keys, b"\x1b");
            t.increment_consecutive_auto_denies(prev);
            assert_eq!(t.consecutive_auto_denies(), expected);

            // OpenCode emits `tool-complete` immediately upon `permission.replied`.
            t.apply_hook(
                Some(7),
                "opencode",
                "OpenCode",
                "tool-complete",
                Some("s-oc".into()),
                None,
            );
            assert_eq!(
                t.consecutive_auto_denies(),
                expected,
                "post-deny tool-complete must not wipe deny-loop streak"
            );
        }

        // Notification hook also preserves the counter.
        t.apply_hook(
            Some(7),
            "opencode",
            "OpenCode",
            "notification",
            Some("s-oc".into()),
            Some("hi".into()),
        );
        assert_eq!(t.consecutive_auto_denies(), 3);

        // A genuine subsequent (non-denied) tool completion resets the streak.
        t.apply_hook(
            Some(7),
            "opencode",
            "OpenCode",
            "tool-complete",
            Some("s-oc".into()),
            None,
        );
        assert_eq!(t.consecutive_auto_denies(), 0);

        // New user turn (`prompt-submit`) also clears the post-deny flag & counter.
        t.apply_hook(
            Some(7),
            "opencode",
            "OpenCode",
            "permission-prompt",
            Some("s-oc".into()),
            Some("Bash: rm -rf /tmp/y".into()),
        );
        t.refresh();
        let pid = t.permission_prompt().unwrap();
        let _ = t.answer_permission(pid, false);
        t.increment_consecutive_auto_denies(0);
        assert_eq!(t.consecutive_auto_denies(), 1);
        t.apply_hook(
            Some(7),
            "opencode",
            "OpenCode",
            "prompt-submit",
            Some("s-oc".into()),
            Some("try again".into()),
        );
        assert_eq!(t.consecutive_auto_denies(), 0);
    }
}
