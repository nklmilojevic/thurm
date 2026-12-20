//! ACP vendor extensions: mid-turn steering, `PromptGate` state machine,
//! message-cut fork/rewind metadata, subagent lifecycle notifications, auth
//! status, quota, and rate limits.

use std::fmt::Write as _;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

/// JSON-RPC method for mid-turn steering.
pub const STEERING: &str = "_session/steering";

/// `sessionUpdate` tag for a spawned subagent.
pub const SUBAGENT_SPAWNED: &str = "subagent_spawned";

/// `sessionUpdate` tag for a subagent state transition.
pub const SUBAGENT_STATE: &str = "subagent_state_update";

/// Notification method for account/auth status updates.
pub const AUTH_STATUS_UPDATE: &str = "_auth/status_update";

/// Check whether an `initialize` response advertises steering
/// (`_meta.steering.supported == true`).
pub fn supports_steering(init_meta: Option<&Map<String, Value>>) -> bool {
    init_meta
        .and_then(|m| m.get("steering"))
        .and_then(|s| s.get("supported"))
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

/// Params for `_session/steering` with `idleBehavior: "promptRequired"`.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SteerRequest {
    pub session_id: String,
    pub prompt: Vec<Value>,
    #[serde(rename = "_meta")]
    pub meta: Value,
}

impl SteerRequest {
    pub fn new(session_id: impl Into<String>, prompt: Vec<Value>) -> Self {
        Self {
            session_id: session_id.into(),
            prompt,
            meta: json!({ "steering": { "idleBehavior": "promptRequired" } }),
        }
    }

    pub fn text(session_id: impl Into<String>, text: impl Into<String>) -> Self {
        Self::new(
            session_id,
            vec![json!({ "type": "text", "text": text.into() })],
        )
    }
}

/// Outcome returned by `_session/steering`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SteerOutcome {
    /// Joined the running turn.
    Injected,
    /// No turn was running; the agent started a new turn.
    StartedNewTurn,
    /// No turn was running; caller should send `session/prompt` instead.
    PromptRequired,
    /// The agent could not steer the turn.
    Failed,
}

impl SteerOutcome {
    pub fn parse(result: &Value) -> Option<Self> {
        match result.get("outcome")?.as_str()? {
            "injected" => Some(Self::Injected),
            "startedNewTurn" => Some(Self::StartedNewTurn),
            "promptRequired" => Some(Self::PromptRequired),
            "failed" => Some(Self::Failed),
            _ => None,
        }
    }

    /// True when the agent accepted the steered prompt (either injected or started a turn).
    pub const fn accepted(self) -> bool {
        matches!(self, Self::Injected | Self::StartedNewTurn)
    }
}

/// How the caller wants a submitted prompt delivered when a turn may already be running.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Delivery {
    /// Try steering mid-turn (or cancel-and-interrupt if steering is unsupported).
    #[default]
    Interrupt,
    /// Queue until the current turn finishes.
    FollowUp,
}

/// Where [`PromptGate::lane`] routes a prompt submission.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lane {
    /// Send `_session/steering` into the active turn.
    Steer,
    /// Cancel the running turn and queue ahead of follow-ups so it runs next.
    Interrupt,
    /// Queue for later execution.
    Queue,
    /// Send `session/prompt` immediately to start a new turn.
    Prompt,
}

/// Pure state machine deciding where a prompt goes and when the queue may drain.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PromptGate {
    /// An ACP session is live.
    pub session: bool,
    /// A turn is currently running.
    pub turn: bool,
    /// The running turn is being cancelled.
    pub stopping: bool,
    /// A `_session/steering` request is currently in flight.
    pub steering: bool,
    /// The agent advertised `_meta.steering.supported`.
    pub steers: bool,
}

impl PromptGate {
    /// Determine the delivery lane for a prompt with requested `delivery`.
    ///
    /// Nothing overtakes an unanswered steer: while one is in flight (or before
    /// a session exists) submissions queue. A running turn takes an interrupt
    /// as a steer when supported, else interrupts (`session/cancel` + queue).
    pub const fn lane(self, delivery: Delivery) -> Lane {
        if !self.session || self.steering {
            return Lane::Queue;
        }
        if !self.turn {
            return Lane::Prompt;
        }
        if self.stopping || matches!(delivery, Delivery::FollowUp) {
            Lane::Queue
        } else if self.steers {
            Lane::Steer
        } else {
            Lane::Interrupt
        }
    }

    /// True when the next queued prompt may be dispatched immediately.
    pub const fn drains(self) -> bool {
        self.session && !self.turn && !self.steering
    }
}

/// A prompt waiting in the session's delivery queue.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QueuedPrompt {
    pub text: String,
    pub delivery: Delivery,
}

/// An unanswered `_session/steering` request retained so rejected steers can be
/// requeued in their exact original position.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingSteer {
    pub prompt: QueuedPrompt,
    /// Number of interrupt-lane prompts that were already ahead of follow-ups when sent.
    pub before: usize,
}

impl PendingSteer {
    /// Put a rejected steer back into `queue` behind prompts queued before it and
    /// ahead of prompts submitted while it was in flight and all follow-ups.
    pub fn requeue(self, queue: &mut Vec<QueuedPrompt>) {
        let at = self.before.min(ahead_count(queue));
        queue.insert(at, self.prompt);
    }
}

/// Number of queued interrupt-lane prompts ahead of follow-ups.
pub fn ahead_count(queue: &[QueuedPrompt]) -> usize {
    queue.partition_point(|q| q.delivery == Delivery::Interrupt)
}

/// Enqueue `prompt`: follow-ups go to the back, interrupts ahead of follow-ups.
pub fn enqueue_prompt(queue: &mut Vec<QueuedPrompt>, prompt: QueuedPrompt) {
    let at = match prompt.delivery {
        Delivery::Interrupt => ahead_count(queue),
        Delivery::FollowUp => queue.len(),
    };
    queue.insert(at, prompt);
}

/// Compute `sha256:<hex>` fingerprint matching Claude/Codex fork metadata.
pub fn fingerprint(text: &str) -> String {
    let mut out = String::with_capacity(7 + 64);
    out.push_str("sha256:");
    for byte in Sha256::digest(text.as_bytes()) {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// Build `_meta` for `session/fork` naming a message cut point:
/// `{ "jetbrains": { "air": { "fork": { "version": 1, "messageId": ..., ... } } } }`.
pub fn fork_meta(
    message_id: &str,
    message_fingerprint: Option<&str>,
    occurrence: Option<u32>,
) -> Map<String, Value> {
    let mut fork = Map::new();
    fork.insert("version".to_owned(), json!(1));
    fork.insert("messageId".to_owned(), json!(message_id));
    if let Some(fp) = message_fingerprint {
        fork.insert("messageFingerprint".to_owned(), json!(fp));
    }
    if let Some(occ) = occurrence {
        fork.insert("messageOccurrence".to_owned(), json!(occ));
    }
    let mut meta = Map::new();
    meta.insert(
        "jetbrains".to_owned(),
        json!({ "air": { "fork": fork } }),
    );
    meta
}

/// Subagent lifecycle notifications emitted inside `session/update`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SubagentEvent {
    Spawned {
        id: String,
        name: String,
        task: String,
        prompt: Option<String>,
    },
    State {
        id: String,
        state: SubagentState,
    },
}

/// Terminal state of a subagent.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubagentState {
    Completed,
    Failed,
    Cancelled,
    Disconnected,
}

impl SubagentEvent {
    /// Parse a `session/update` payload's `update` object.
    pub fn parse(update: &Value) -> Option<Self> {
        let text = |key: &str| update.get(key).and_then(Value::as_str).map(str::to_owned);
        let id = text("subagentSessionId")?;
        match update.get("sessionUpdate")?.as_str()? {
            SUBAGENT_SPAWNED => Some(Self::Spawned {
                id,
                name: text("name").unwrap_or_default(),
                task: text("task").unwrap_or_default(),
                prompt: text("prompt"),
            }),
            SUBAGENT_STATE => {
                let state = match update.get("state")?.as_str()? {
                    "completed" => SubagentState::Completed,
                    "failed" => SubagentState::Failed,
                    "cancelled" => SubagentState::Cancelled,
                    "disconnected" => SubagentState::Disconnected,
                    _ => return None,
                };
                Some(Self::State { id, state })
            }
            _ => None,
        }
    }
}

/// Account/authentication status reported by `_auth/status_update`.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct AuthStatus {
    pub kind: AuthKind,
    pub label: String,
    #[serde(default)]
    pub detail: Option<String>,
    #[serde(default)]
    pub vendor: Option<Value>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthKind {
    Account,
    ApiKey,
    Gateway,
    External,
    None,
    #[serde(other)]
    Other,
}

/// Token quota returned in `session/prompt` `_meta.quota`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Quota {
    pub total: u64,
    pub input: u64,
    pub cached: u64,
    pub output: u64,
    pub reasoning: u64,
}

impl Quota {
    pub fn from_response(result: &Value) -> Option<Self> {
        let count = result.pointer("/_meta/quota/token_count")?.as_object()?;
        let tok = |k: &str| count.get(k).and_then(Value::as_u64).unwrap_or(0);
        Some(Self {
            total: tok("totalTokens"),
            input: tok("inputTokens"),
            cached: tok("cachedInputTokens"),
            output: tok("outputTokens"),
            reasoning: tok("reasoningOutputTokens"),
        })
    }
}

/// Rate limit metadata from Claude's `usage_update._meta["_claude/rateLimit"]`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RateLimit {
    pub status: LimitStatus,
    pub window: Option<String>,
    pub utilization: Option<f64>,
    pub resets_at: Option<i64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LimitStatus {
    Allowed,
    Warning,
    Rejected,
}

impl RateLimit {
    pub fn from_meta(meta: Option<&Map<String, Value>>) -> Option<Self> {
        let limit = meta?.get("_claude/rateLimit")?;
        let status = match limit.get("status")?.as_str()? {
            "allowed" => LimitStatus::Allowed,
            "allowed_warning" => LimitStatus::Warning,
            "rejected" => LimitStatus::Rejected,
            _ => return None,
        };
        Some(Self {
            status,
            window: limit
                .get("rateLimitType")
                .and_then(Value::as_str)
                .map(str::to_owned),
            utilization: limit.get("utilization").and_then(Value::as_f64),
            resets_at: limit.get("resetsAt").and_then(Value::as_i64),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn steering_support_and_outcomes() {
        let meta = json!({ "steering": { "supported": true } });
        assert!(supports_steering(meta.as_object()));
        assert!(!supports_steering(None));

        assert_eq!(
            SteerOutcome::parse(&json!({ "outcome": "injected" })),
            Some(SteerOutcome::Injected)
        );
        assert_eq!(
            SteerOutcome::parse(&json!({ "outcome": "startedNewTurn" })),
            Some(SteerOutcome::StartedNewTurn)
        );
        assert_eq!(
            SteerOutcome::parse(&json!({ "outcome": "promptRequired" })),
            Some(SteerOutcome::PromptRequired)
        );
        assert_eq!(
            SteerOutcome::parse(&json!({ "outcome": "failed" })),
            Some(SteerOutcome::Failed)
        );
        assert_eq!(SteerOutcome::parse(&json!({ "outcome": "other" })), None);
        assert!(SteerOutcome::Injected.accepted());
        assert!(SteerOutcome::StartedNewTurn.accepted());
        assert!(!SteerOutcome::PromptRequired.accepted());
        assert!(!SteerOutcome::Failed.accepted());
    }

    #[test]
    fn steer_request_wire_shape() {
        let req = SteerRequest::text("s1", "switch to staging");
        assert_eq!(
            serde_json::to_value(req).unwrap(),
            json!({
                "sessionId": "s1",
                "prompt": [{ "type": "text", "text": "switch to staging" }],
                "_meta": { "steering": { "idleBehavior": "promptRequired" } }
            })
        );
    }

    #[test]
    fn prompt_gate_lanes_and_ordered_requeue() {
        let mut gate = PromptGate {
            session: false,
            turn: false,
            stopping: false,
            steering: false,
            steers: true,
        };
        assert_eq!(gate.lane(Delivery::Interrupt), Lane::Queue);
        assert!(!gate.drains());

        gate.session = true;
        assert_eq!(gate.lane(Delivery::Interrupt), Lane::Prompt);
        assert_eq!(gate.lane(Delivery::FollowUp), Lane::Prompt);
        assert!(gate.drains());

        gate.turn = true;
        assert_eq!(gate.lane(Delivery::Interrupt), Lane::Steer);
        assert_eq!(gate.lane(Delivery::FollowUp), Lane::Queue);
        assert!(!gate.drains());

        gate.steers = false;
        assert_eq!(gate.lane(Delivery::Interrupt), Lane::Interrupt);

        gate.steers = true;
        gate.stopping = true;
        assert_eq!(gate.lane(Delivery::Interrupt), Lane::Queue);

        gate.stopping = false;
        gate.steering = true;
        assert_eq!(gate.lane(Delivery::Interrupt), Lane::Queue);
        assert!(!gate.drains());

        // Ordered requeue of rejected steer:
        let mut queue = Vec::new();
        enqueue_prompt(
            &mut queue,
            QueuedPrompt {
                text: "int-0".into(),
                delivery: Delivery::Interrupt,
            },
        );
        enqueue_prompt(
            &mut queue,
            QueuedPrompt {
                text: "follow-1".into(),
                delivery: Delivery::FollowUp,
            },
        );
        // Simulate steer sent when `ahead_count == 1`.
        let steer = PendingSteer {
            prompt: QueuedPrompt {
                text: "steered".into(),
                delivery: Delivery::Interrupt,
            },
            before: 1,
        };
        // Another interrupt arrived while steer was in flight.
        enqueue_prompt(
            &mut queue,
            QueuedPrompt {
                text: "int-while-out".into(),
                delivery: Delivery::Interrupt,
            },
        );
        steer.requeue(&mut queue);
        let texts: Vec<&str> = queue.iter().map(|q| q.text.as_str()).collect();
        assert_eq!(texts, vec!["int-0", "steered", "int-while-out", "follow-1"]);
    }

    #[test]
    fn fork_meta_and_fingerprint() {
        assert_eq!(
            fingerprint("abc"),
            "sha256:ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        let meta = fork_meta("m1", Some("sha256:ab"), Some(2));
        assert_eq!(
            Value::Object(meta),
            json!({
                "jetbrains": {
                    "air": {
                        "fork": {
                            "version": 1,
                            "messageId": "m1",
                            "messageFingerprint": "sha256:ab",
                            "messageOccurrence": 2
                        }
                    }
                }
            })
        );
    }

    #[test]
    fn subagent_parsing() {
        let spawned = json!({
            "sessionUpdate": "subagent_spawned",
            "subagentSessionId": "sub-1",
            "name": "Reviewer",
            "task": "Check diff"
        });
        assert_eq!(
            SubagentEvent::parse(&spawned),
            Some(SubagentEvent::Spawned {
                id: "sub-1".into(),
                name: "Reviewer".into(),
                task: "Check diff".into(),
                prompt: None
            })
        );
        let state = json!({
            "sessionUpdate": "subagent_state_update",
            "subagentSessionId": "sub-1",
            "state": "completed"
        });
        assert_eq!(
            SubagentEvent::parse(&state),
            Some(SubagentEvent::State {
                id: "sub-1".into(),
                state: SubagentState::Completed
            })
        );
        assert_eq!(
            SubagentEvent::parse(&json!({
                "sessionUpdate": "subagent_state_update",
                "subagentSessionId": "sub-1",
                "state": "unknown"
            })),
            None
        );
    }

    #[test]
    fn auth_status_accepts_vendor_object_or_string() {
        let obj: AuthStatus = serde_json::from_value(json!({
            "kind": "account",
            "label": "Signed in",
            "vendor": { "provider": "anthropic", "plan": "max" }
        }))
        .unwrap();
        assert_eq!(obj.kind, AuthKind::Account);
        assert_eq!(
            obj.vendor,
            Some(json!({ "provider": "anthropic", "plan": "max" }))
        );

        let text: AuthStatus = serde_json::from_value(json!({
            "kind": "api_key",
            "label": "API key",
            "vendor": "openai"
        }))
        .unwrap();
        assert_eq!(text.vendor, Some(json!("openai")));

        let absent: AuthStatus = serde_json::from_value(json!({
            "kind": "none",
            "label": "Signed out"
        }))
        .unwrap();
        assert_eq!(absent.vendor, None);
    }
}
