//! High-level ACP client speaking the standard lifecycle and vendor extensions
//! over a [`Connection`].

use std::collections::HashMap;
use std::path::Path;
use std::process::{Command, ExitStatus};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::ext::{
    self, AUTH_STATUS_UPDATE, AuthStatus, Quota, RateLimit, SteerOutcome, SteerRequest,
    SubagentEvent,
};
use crate::rpc::{Connection, Incoming, RpcError, RpcTransportError, SHUTDOWN_GRACE};
use crate::traffic::TrafficMessage;

/// Supported ACP protocol version.
pub const PROTOCOL_VERSION: u32 = 1;

/// Capabilities negotiated during `initialize`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentCapabilities {
    pub supports_steering: bool,
    pub supports_load_session: bool,
    pub supports_fork: bool,
    pub supports_resume: bool,
    pub supports_close: bool,
    pub raw: Value,
}

impl AgentCapabilities {
    pub fn from_init_result(result: &Value) -> Self {
        let meta = result.get("_meta").and_then(Value::as_object);
        let caps = result.get("agentCapabilities").unwrap_or(&Value::Null);
        let supports_steering = ext::supports_steering(meta);
        let supports_load_session = caps
            .get("loadSession")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let session_caps = caps.get("sessionCapabilities").unwrap_or(&Value::Null);
        let supports_fork = session_caps.get("fork").is_some_and(|v| !v.is_null());
        let supports_resume = session_caps.get("resume").is_some_and(|v| !v.is_null());
        let supports_close = session_caps.get("close").is_some_and(|v| !v.is_null());
        Self {
            supports_steering,
            supports_load_session,
            supports_fork,
            supports_resume,
            supports_close,
            raw: result.clone(),
        }
    }
}

/// Kind of permission choice advertised by `session/request_permission`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionOptionKind {
    AllowOnce,
    AllowAlways,
    RejectOnce,
    RejectAlways,
    Other(String),
}

impl PermissionOptionKind {
    pub fn parse(raw: &str) -> Self {
        match raw {
            "allow_once" => Self::AllowOnce,
            "allow_always" => Self::AllowAlways,
            "reject_once" => Self::RejectOnce,
            "reject_always" => Self::RejectAlways,
            other => Self::Other(other.to_owned()),
        }
    }

    pub fn as_str(&self) -> &str {
        match self {
            Self::AllowOnce => "allow_once",
            Self::AllowAlways => "allow_always",
            Self::RejectOnce => "reject_once",
            Self::RejectAlways => "reject_always",
            Self::Other(s) => s.as_str(),
        }
    }
}

/// One selectable option in a `session/request_permission` prompt.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionOption {
    pub option_id: String,
    pub name: String,
    pub kind: PermissionOptionKind,
}

impl PermissionOption {
    fn from_value(v: &Value) -> Option<Self> {
        let option_id = v.get("optionId")?.as_str()?.to_owned();
        let name = v
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or(&option_id)
            .to_owned();
        let kind = v
            .get("kind")
            .and_then(Value::as_str)
            .map(PermissionOptionKind::parse)
            .unwrap_or_else(|| PermissionOptionKind::Other(String::new()));
        Some(Self {
            option_id,
            name,
            kind,
        })
    }
}

/// A structured permission request initiated by the agent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PermissionRequest {
    pub rpc_id: Value,
    pub session_id: String,
    pub tool_call_id: Option<String>,
    pub title: String,
    pub detail: Option<String>,
    pub options: Vec<PermissionOption>,
}

/// Outcome returned to `session/request_permission`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PermissionOutcome {
    Selected { option_id: String },
    Cancelled,
}

impl PermissionOutcome {
    fn to_result_value(&self) -> Value {
        match self {
            Self::Selected { option_id } => json!({
                "outcome": {
                    "outcome": "selected",
                    "optionId": option_id,
                }
            }),
            Self::Cancelled => json!({
                "outcome": {
                    "outcome": "cancelled",
                }
            }),
        }
    }
}

/// Decoded events emitted by [`AcpClient::poll_event`] / [`AcpClient::recv_event`].
#[derive(Clone, Debug)]
pub enum AcpEvent {
    Initialized {
        id: u64,
        capabilities: AgentCapabilities,
    },
    SessionCreated {
        id: u64,
        session_id: String,
        result: Value,
    },
    SessionForked {
        id: u64,
        session_id: String,
        result: Value,
    },
    PromptCompleted {
        id: u64,
        stop_reason: Option<String>,
        quota: Option<Quota>,
        raw: Value,
    },
    SteerResult {
        id: u64,
        outcome: Option<SteerOutcome>,
        error: Option<RpcError>,
    },
    SessionUpdate {
        session_id: String,
        update: Value,
    },
    Subagent {
        session_id: String,
        event: SubagentEvent,
    },
    RateLimit {
        session_id: String,
        limit: RateLimit,
    },
    AuthStatus {
        status: AuthStatus,
    },
    PermissionRequest(PermissionRequest),
    Response {
        id: u64,
        kind: RequestKind,
        result: Result<Value, RpcError>,
    },
    ErrorResponse {
        id: u64,
        kind: RequestKind,
        error: RpcError,
    },
    Closed {
        status: Option<ExitStatus>,
        stderr: Vec<String>,
    },
}

/// Tracks which RPC method an outbound request id corresponds to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RequestKind {
    Initialize,
    SessionNew,
    SessionLoad,
    SessionResume,
    SessionFork,
    SessionPrompt,
    SessionSteer,
    SessionClose,
    Other,
}

struct PendingRequest {
    kind: RequestKind,
    session_id: Option<String>,
}

/// ACP protocol client wrapping a stdio JSON-RPC [`Connection`].
pub struct AcpClient {
    conn: Connection,
    pending: Mutex<HashMap<u64, PendingRequest>>,
    capabilities: Mutex<AgentCapabilities>,
}

impl AcpClient {
    /// Spawn an ACP agent command and wrap it in a client.
    pub fn spawn(command: Command) -> Result<Self, RpcTransportError> {
        Self::spawn_with(command, |cmd| cmd.spawn())
    }

    /// Spawn an ACP agent command using caller-supplied `spawn_fn` (e.g., daemon `SPAWN_LOCK`).
    pub fn spawn_with<F>(command: Command, spawn_fn: F) -> Result<Self, RpcTransportError>
    where
        F: FnOnce(&mut Command) -> std::io::Result<std::process::Child>,
    {
        let conn = Connection::spawn_with(command, spawn_fn)?;
        Ok(Self {
            conn,
            pending: Mutex::new(HashMap::new()),
            capabilities: Mutex::new(AgentCapabilities::default()),
        })
    }

    pub fn capabilities(&self) -> AgentCapabilities {
        self.capabilities.lock().clone()
    }

    pub fn is_closed(&self) -> bool {
        self.conn.is_closed()
    }

    pub fn traffic_since(&self, since_seq: u64) -> Vec<TrafficMessage> {
        self.conn.traffic_since(since_seq)
    }

    /// Send `initialize` with client metadata and capabilities.
    ///
    /// Declares `clientCapabilities._meta.jetbrains.air` (version 1 with
    /// `"nativeSubagentSessions"`) so adapters emit the `subagent_spawned` /
    /// `subagent_state_update` format that [`SubagentEvent::parse`] decodes.
    pub fn initialize(&self, client_name: &str, client_version: &str) -> Result<u64, RpcTransportError> {
        let params = json!({
            "protocolVersion": PROTOCOL_VERSION,
            "clientCapabilities": {
                "_meta": {
                    "jetbrains": {
                        "air": {
                            "version": 1,
                            "capabilities": ["nativeSubagentSessions"]
                        }
                    }
                }
            },
            "clientInfo": {
                "name": client_name,
                "version": client_version,
            }
        });
        self.send_request(RequestKind::Initialize, None, "initialize", params)
    }

    /// Send `session/new`.
    pub fn session_new(&self, cwd: &Path, mcp_servers: Vec<Value>) -> Result<u64, RpcTransportError> {
        let params = json!({
            "cwd": cwd.to_string_lossy(),
            "mcpServers": mcp_servers,
        });
        self.send_request(RequestKind::SessionNew, None, "session/new", params)
    }

    /// Send `session/load`.
    pub fn session_load(
        &self,
        session_id: &str,
        cwd: &Path,
        mcp_servers: Vec<Value>,
    ) -> Result<u64, RpcTransportError> {
        if session_id.trim().is_empty() {
            return Err(RpcTransportError::InvalidInput(
                "session id must not be empty".into(),
            ));
        }
        let params = json!({
            "sessionId": session_id,
            "cwd": cwd.to_string_lossy(),
            "mcpServers": mcp_servers,
        });
        self.send_request(
            RequestKind::SessionLoad,
            Some(session_id.to_owned()),
            "session/load",
            params,
        )
    }

    /// Send `session/resume`.
    pub fn session_resume(
        &self,
        session_id: &str,
        cwd: &Path,
        mcp_servers: Vec<Value>,
    ) -> Result<u64, RpcTransportError> {
        if session_id.trim().is_empty() {
            return Err(RpcTransportError::InvalidInput(
                "session id must not be empty".into(),
            ));
        }
        let params = json!({
            "sessionId": session_id,
            "cwd": cwd.to_string_lossy(),
            "mcpServers": mcp_servers,
        });
        self.send_request(
            RequestKind::SessionResume,
            Some(session_id.to_owned()),
            "session/resume",
            params,
        )
    }

    /// Reserve an outbound JSON-RPC request id before sending so callers can register
    /// response correlation state without racing fast replies.
    pub fn reserve_request_id(&self) -> u64 {
        self.conn.next_request_id()
    }

    /// Send `session/fork`, optionally carrying `_meta.jetbrains.air.fork` message-cut info.
    pub fn session_fork(
        &self,
        session_id: &str,
        cwd: &Path,
        message_cut: Option<(&str, Option<&str>, Option<u32>)>,
    ) -> Result<u64, RpcTransportError> {
        let id = self.reserve_request_id();
        self.session_fork_with_id(id, session_id, cwd, message_cut)?;
        Ok(id)
    }

    /// Send `session/fork` using a pre-allocated request id from [`Self::reserve_request_id`].
    pub fn session_fork_with_id(
        &self,
        id: u64,
        session_id: &str,
        cwd: &Path,
        message_cut: Option<(&str, Option<&str>, Option<u32>)>,
    ) -> Result<(), RpcTransportError> {
        let mut params = Map::new();
        params.insert("sessionId".into(), json!(session_id));
        params.insert("cwd".into(), json!(cwd.to_string_lossy()));
        params.insert("mcpServers".into(), json!([]));
        if let Some((msg_id, fp, occ)) = message_cut {
            if msg_id.trim().is_empty() {
                return Err(RpcTransportError::InvalidInput(
                    "message cut id must not be empty".into(),
                ));
            }
            let meta = ext::fork_meta(msg_id, fp, occ);
            params.insert("_meta".into(), Value::Object(meta));
        }
        self.send_request_with_id(
            id,
            RequestKind::SessionFork,
            None,
            "session/fork",
            Value::Object(params),
        )
    }

    /// Send `session/prompt` with a single text block.
    pub fn session_prompt(&self, session_id: &str, text: &str) -> Result<u64, RpcTransportError> {
        let params = json!({
            "sessionId": session_id,
            "prompt": [{ "type": "text", "text": text }],
        });
        self.send_request(RequestKind::SessionPrompt, None, "session/prompt", params)
    }

    /// Send `_session/steering` with `idleBehavior: "promptRequired"`.
    pub fn session_steer(&self, session_id: &str, text: &str) -> Result<u64, RpcTransportError> {
        let req = SteerRequest::text(session_id, text);
        let params = serde_json::to_value(req).map_err(RpcTransportError::Serialize)?;
        self.send_request(RequestKind::SessionSteer, None, ext::STEERING, params)
    }

    /// Send `session/cancel` notification.
    pub fn session_cancel(&self, session_id: &str) -> Result<(), RpcTransportError> {
        self.conn
            .notify("session/cancel", json!({ "sessionId": session_id }))
    }

    /// Send `session/close` request.
    pub fn session_close(&self, session_id: &str) -> Result<u64, RpcTransportError> {
        self.send_request(
            RequestKind::SessionClose,
            Some(session_id.to_owned()),
            "session/close",
            json!({ "sessionId": session_id }),
        )
    }

    /// Reply to a `session/request_permission` request.
    pub fn answer_permission(
        &self,
        rpc_id: Value,
        outcome: PermissionOutcome,
    ) -> Result<(), RpcTransportError> {
        self.conn.respond(rpc_id, Ok(outcome.to_result_value()))
    }

    /// Block for up to `timeout` waiting for the next decoded [`AcpEvent`],
    /// skipping ignored frames until an event arrives or the deadline expires.
    pub fn recv_event_timeout(&self, timeout: Duration) -> Option<AcpEvent> {
        let rx = self.conn.incoming()?;
        let deadline = Instant::now().checked_add(timeout)?;
        loop {
            let remaining = deadline.checked_duration_since(Instant::now())?;
            let incoming = rx.recv_timeout(remaining)?;
            if let Some(event) = self.decode_incoming(incoming) {
                return Some(event);
            }
        }
    }

    /// Non-blocking poll for the next decoded [`AcpEvent`], skipping ignored frames.
    pub fn try_recv_event(&self) -> Option<AcpEvent> {
        let rx = self.conn.incoming()?;
        loop {
            let incoming = rx.try_recv()?;
            if let Some(event) = self.decode_incoming(incoming) {
                return Some(event);
            }
        }
    }

    /// Gracefully shut down the agent process through `&self` (closes stdin, waits, signals if needed).
    pub fn close(&self) -> Option<ExitStatus> {
        self.conn.close(SHUTDOWN_GRACE)
    }

    /// Gracefully shut down the agent process (closes stdin, waits, signals if needed).
    pub fn shutdown(&mut self) -> Option<ExitStatus> {
        self.conn.shutdown(SHUTDOWN_GRACE)
    }

    fn send_request(
        &self,
        kind: RequestKind,
        session_id: Option<String>,
        method: &str,
        params: Value,
    ) -> Result<u64, RpcTransportError> {
        let id = self.reserve_request_id();
        self.send_request_with_id(id, kind, session_id, method, params)?;
        Ok(id)
    }

    fn send_request_with_id(
        &self,
        id: u64,
        kind: RequestKind,
        session_id: Option<String>,
        method: &str,
        params: Value,
    ) -> Result<(), RpcTransportError> {
        self.pending
            .lock()
            .insert(id, PendingRequest { kind, session_id });
        if let Err(err) = self.conn.request_with_id(id, method, params) {
            self.pending.lock().remove(&id);
            return Err(err);
        }
        Ok(())
    }

    fn decode_incoming(&self, incoming: Incoming) -> Option<AcpEvent> {
        match incoming {
            Incoming::Request { id, method, params } => {
                if method == "session/request_permission" {
                    let req = parse_permission_request(id, &params);
                    Some(AcpEvent::PermissionRequest(req))
                } else {
                    let _ = self.conn.respond(
                        id,
                        Err(RpcError::new(
                            RpcError::METHOD_NOT_FOUND,
                            format!("unsupported client method: {method}"),
                        )),
                    );
                    None
                }
            }
            Incoming::Notification { method, params } => match method.as_str() {
                "session/update" => {
                    let session_id = params
                        .get("sessionId")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned();
                    let update = params.get("update").cloned().unwrap_or(Value::Null);
                    if let Some(sub) = SubagentEvent::parse(&update) {
                        return Some(AcpEvent::Subagent {
                            session_id,
                            event: sub,
                        });
                    }
                    if update.get("sessionUpdate").and_then(Value::as_str) == Some("usage_update")
                        && let Some(limit) =
                            RateLimit::from_meta(update.get("_meta").and_then(Value::as_object))
                    {
                        return Some(AcpEvent::RateLimit { session_id, limit });
                    }
                    Some(AcpEvent::SessionUpdate { session_id, update })
                }
                AUTH_STATUS_UPDATE => {
                    let status_val = params.get("authStatus")?;
                    let status = serde_json::from_value::<AuthStatus>(status_val.clone()).ok()?;
                    Some(AcpEvent::AuthStatus { status })
                }
                _ => None,
            },
            Incoming::Response { id, result } => {
                let pending = self.pending.lock().remove(&id).unwrap_or(PendingRequest {
                    kind: RequestKind::Other,
                    session_id: None,
                });
                let kind = pending.kind;
                let requested_session_id = pending.session_id;
                match (kind, result) {
                    (RequestKind::Initialize, Ok(val)) => {
                        if val.get("protocolVersion").and_then(Value::as_u64)
                            != Some(u64::from(PROTOCOL_VERSION))
                        {
                            let message = match val.get("protocolVersion") {
                                Some(v) => format!(
                                    "unsupported ACP protocolVersion {v} (client supports {PROTOCOL_VERSION})"
                                ),
                                None => format!(
                                    "missing ACP protocolVersion in initialize response (client supports {PROTOCOL_VERSION})"
                                ),
                            };
                            return Some(AcpEvent::ErrorResponse {
                                id,
                                kind: RequestKind::Initialize,
                                error: RpcError::new(RpcError::INVALID_PARAMS, message),
                            });
                        }
                        let capabilities = AgentCapabilities::from_init_result(&val);
                        *self.capabilities.lock() = capabilities.clone();
                        Some(AcpEvent::Initialized { id, capabilities })
                    }
                    (RequestKind::SessionNew, Ok(val)) => {
                        let Some(session_id) = val
                            .get("sessionId")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                            .map(str::to_owned)
                        else {
                            return Some(AcpEvent::ErrorResponse {
                                id,
                                kind,
                                error: RpcError::new(
                                    RpcError::INTERNAL,
                                    "session/new response missing sessionId",
                                ),
                            });
                        };
                        Some(AcpEvent::SessionCreated {
                            id,
                            session_id,
                            result: val,
                        })
                    }
                    (RequestKind::SessionLoad | RequestKind::SessionResume, Ok(val)) => {
                        let session_id = val
                            .get("sessionId")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                            .map(str::to_owned)
                            .or(requested_session_id)
                            .unwrap_or_default();
                        if session_id.is_empty() {
                            return Some(AcpEvent::ErrorResponse {
                                id,
                                kind,
                                error: RpcError::new(
                                    RpcError::INTERNAL,
                                    "session load/resume response missing sessionId",
                                ),
                            });
                        }
                        Some(AcpEvent::SessionCreated {
                            id,
                            session_id,
                            result: val,
                        })
                    }
                    (RequestKind::SessionFork, Ok(val)) => {
                        let Some(session_id) = val
                            .get("sessionId")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                            .map(str::to_owned)
                        else {
                            return Some(AcpEvent::ErrorResponse {
                                id,
                                kind,
                                error: RpcError::new(
                                    RpcError::INTERNAL,
                                    "session/fork response missing sessionId",
                                ),
                            });
                        };
                        Some(AcpEvent::SessionForked {
                            id,
                            session_id,
                            result: val,
                        })
                    }
                    (RequestKind::SessionPrompt, Ok(val)) => {
                        let stop_reason = val
                            .get("stopReason")
                            .and_then(Value::as_str)
                            .map(str::to_owned);
                        let quota = Quota::from_response(&val);
                        Some(AcpEvent::PromptCompleted {
                            id,
                            stop_reason,
                            quota,
                            raw: val,
                        })
                    }
                    (RequestKind::SessionSteer, Ok(val)) => Some(AcpEvent::SteerResult {
                        id,
                        outcome: SteerOutcome::parse(&val),
                        error: None,
                    }),
                    (RequestKind::SessionSteer, Err(error)) => Some(AcpEvent::SteerResult {
                        id,
                        outcome: None,
                        error: Some(error),
                    }),
                    (k, Ok(val)) => Some(AcpEvent::Response {
                        id,
                        kind: k,
                        result: Ok(val),
                    }),
                    (k, Err(error)) => Some(AcpEvent::ErrorResponse {
                        id,
                        kind: k,
                        error,
                    }),
                }
            }
            Incoming::Closed { status, stderr } => Some(AcpEvent::Closed { status, stderr }),
        }
    }
}

fn parse_permission_request(rpc_id: Value, params: &Value) -> PermissionRequest {
    let session_id = params
        .get("sessionId")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let tc = params.get("toolCall").unwrap_or(&Value::Null);
    let tool_call_id = tc
        .get("toolCallId")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let title = tc
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("Permission requested")
        .to_owned();
    let detail = tc
        .get("rawInput")
        .and_then(|v| {
            if let Some(s) = v.as_str() {
                Some(s.to_owned())
            } else if v.is_null() {
                None
            } else {
                serde_json::to_string_pretty(v).ok()
            }
        });
    let options = params
        .get("options")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(PermissionOption::from_value).collect())
        .unwrap_or_default();
    PermissionRequest {
        rpc_id,
        session_id,
        tool_call_id,
        title,
        detail,
        options,
    }
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader, Write};
    use std::path::PathBuf;

    use super::*;

    const MOCK_ENV: &str = "THURM_ACP_TEST_MOCK_SERVER";

    /// Dual-purpose helper: when invoked with `THURM_ACP_TEST_MOCK_SERVER=1`,
    /// acts as a full stdio ACP mock agent implementing initialize, session/new,
    /// session/fork (recording `_meta.jetbrains.air.fork`), session/prompt with
    /// streaming updates + structured permission request + subagent event, and
    /// `_session/steering` (returning `injected` or `promptRequired`).
    #[test]
    fn mock_acp_round_trip() {
        if std::env::var_os(MOCK_ENV).is_some() {
            run_mock_server();
            return;
        }

        let exe = std::env::current_exe().unwrap();
        let mut cmd = Command::new(exe);
        cmd.args(["--exact", "client::tests::mock_acp_round_trip", "--nocapture"]);
        cmd.env(MOCK_ENV, "1");

        let mut client = AcpClient::spawn(cmd).unwrap();
        let init_id = client.initialize("thurm-test", "0.1.0").unwrap();
        let ev = client.recv_event_timeout(Duration::from_secs(5)).unwrap();
        match ev {
            AcpEvent::Initialized { id, capabilities } => {
                assert_eq!(id, init_id);
                assert!(capabilities.supports_steering);
                assert!(capabilities.supports_fork);
                assert!(capabilities.supports_close);
            }
            other => panic!("unexpected init event: {other:?}"),
        }

        let cwd = PathBuf::from("/tmp");
        client.session_new(&cwd, vec![]).unwrap();
        let session_id = match client.recv_event_timeout(Duration::from_secs(5)).unwrap() {
            AcpEvent::SessionCreated { session_id, .. } => session_id,
            other => panic!("unexpected session event: {other:?}"),
        };
        assert_eq!(session_id, "sess-1");

        // Prompt triggers streaming chunk, subagent spawned, permission request, and completion.
        client.session_prompt(&session_id, "run check").unwrap();

        let mut saw_chunk = false;
        let mut saw_subagent = false;
        let mut saw_perm = false;
        let mut completed = false;
        for _ in 0..10 {
            let ev = client.recv_event_timeout(Duration::from_secs(5)).unwrap();
            match ev {
                AcpEvent::SessionUpdate { update, .. } => {
                    if update.get("sessionUpdate").and_then(Value::as_str)
                        == Some("agent_message_chunk")
                    {
                        saw_chunk = true;
                    }
                }
                AcpEvent::Subagent { event, .. } => {
                    assert!(matches!(event, SubagentEvent::Spawned { id, .. } if id == "sub-42"));
                    saw_subagent = true;
                }
                AcpEvent::PermissionRequest(req) => {
                    assert_eq!(req.options.len(), 4);
                    assert_eq!(req.options[0].kind, PermissionOptionKind::AllowOnce);
                    client
                        .answer_permission(
                            req.rpc_id,
                            PermissionOutcome::Selected {
                                option_id: req.options[1].option_id.clone(),
                            },
                        )
                        .unwrap();
                    saw_perm = true;
                }
                AcpEvent::PromptCompleted {
                    stop_reason,
                    quota,
                    raw,
                    ..
                } => {
                    assert_eq!(stop_reason.as_deref(), Some("end_turn"));
                    assert_eq!(quota.unwrap().total, 120);
                    assert_eq!(raw["selectedPermission"].as_str(), Some("allow_always"));
                    completed = true;
                    break;
                }
                other => panic!("unexpected prompt event: {other:?}"),
            }
        }
        assert!(saw_chunk && saw_subagent && saw_perm && completed);

        // Steering accepted
        client.session_steer(&session_id, "inject this").unwrap();
        match client.recv_event_timeout(Duration::from_secs(5)).unwrap() {
            AcpEvent::SteerResult { outcome, error, .. } => {
                assert!(error.is_none());
                assert_eq!(outcome, Some(SteerOutcome::Injected));
            }
            other => panic!("unexpected steer event: {other:?}"),
        }

        // Steering promptRequired (when text asks for idle behavior)
        client.session_steer(&session_id, "idle_steer").unwrap();
        match client.recv_event_timeout(Duration::from_secs(5)).unwrap() {
            AcpEvent::SteerResult { outcome, .. } => {
                assert_eq!(outcome, Some(SteerOutcome::PromptRequired));
            }
            other => panic!("unexpected steer event: {other:?}"),
        }

        // Fork with message cut metadata
        let fp = ext::fingerprint("cut here");
        client
            .session_fork(&session_id, &cwd, Some(("msg-9", Some(&fp), Some(1))))
            .unwrap();
        match client.recv_event_timeout(Duration::from_secs(5)).unwrap() {
            AcpEvent::SessionForked {
                session_id, result, ..
            } => {
                assert_eq!(session_id, "sess-fork-1");
                assert_eq!(
                    result["echoedCut"]["messageId"].as_str(),
                    Some("msg-9")
                );
                assert_eq!(
                    result["echoedCut"]["messageFingerprint"].as_str(),
                    Some(fp.as_str())
                );
            }
            other => panic!("unexpected fork event: {other:?}"),
        }

        // Reject empty rewind target instead of sending an uncut fork.
        assert!(matches!(
            client.session_fork(&session_id, &cwd, Some(("   ", None, None))),
            Err(RpcTransportError::InvalidInput(_))
        ));

        // Load/resume preserve requested session ID when agent omits it.
        client.session_load("sess-loaded-7", &cwd, vec![]).unwrap();
        match client.recv_event_timeout(Duration::from_secs(5)).unwrap() {
            AcpEvent::SessionCreated { session_id, .. } => {
                assert_eq!(session_id, "sess-loaded-7");
            }
            other => panic!("unexpected load event: {other:?}"),
        }
        client
            .session_resume("sess-resumed-8", &cwd, vec![])
            .unwrap();
        match client.recv_event_timeout(Duration::from_secs(5)).unwrap() {
            AcpEvent::SessionCreated { session_id, .. } => {
                assert_eq!(session_id, "sess-resumed-8");
            }
            other => panic!("unexpected resume event: {other:?}"),
        }

        // Traffic recorder captured messages without leaking prompts, steers, or tool input.
        let traffic = client.traffic_since(0);
        assert!(traffic.len() >= 6);
        for msg in &traffic {
            for secret in ["run check", "inject this", "idle_steer", "cargo test"] {
                assert!(
                    !msg.json.contains(secret),
                    "traffic cache leaked {secret:?}: {}",
                    msg.json
                );
            }
        }

        let _ = client.session_close(&session_id);
        let _ = client.shutdown();
    }

    #[test]
    fn rejects_unsupported_and_missing_protocol_version() {
        let mut cmd = Command::new("/bin/sh");
        cmd.args([
            "-c",
            "read line; printf '{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"protocolVersion\":2}}\\n'; read line; printf '{\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{}}\\n'",
        ]);
        let mut client = AcpClient::spawn(cmd).unwrap();
        client.initialize("t", "0").unwrap();
        assert!(matches!(
            client.recv_event_timeout(Duration::from_secs(5)).unwrap(),
            AcpEvent::ErrorResponse {
                kind: RequestKind::Initialize,
                ..
            }
        ));
        assert!(!client.capabilities().supports_steering);
        client.initialize("t", "0").unwrap();
        assert!(matches!(
            client.recv_event_timeout(Duration::from_secs(5)).unwrap(),
            AcpEvent::ErrorResponse {
                kind: RequestKind::Initialize,
                ..
            }
        ));
        let _ = client.shutdown();
    }

    #[test]
    fn skips_ignored_frames_when_draining_events() {
        let mut cmd = Command::new("/bin/sh");
        cmd.args([
            "-c",
            "printf '{\"jsonrpc\":\"2.0\",\"method\":\"vendor/unknown\",\"params\":{}}\\n{\"jsonrpc\":\"2.0\",\"method\":\"session/update\",\"params\":{\"sessionId\":\"s1\",\"update\":{\"sessionUpdate\":\"agent_message_chunk\"}}}\\n{\"jsonrpc\":\"2.0\",\"method\":\"vendor/unknown2\",\"params\":{}}\\n{\"jsonrpc\":\"2.0\",\"method\":\"session/update\",\"params\":{\"sessionId\":\"s2\",\"update\":{\"sessionUpdate\":\"agent_message_chunk\"}}}\\n'; sleep 1",
        ]);
        let mut client = AcpClient::spawn(cmd).unwrap();
        match client.recv_event_timeout(Duration::from_secs(5)).unwrap() {
            AcpEvent::SessionUpdate { session_id, .. } => assert_eq!(session_id, "s1"),
            other => panic!("expected SessionUpdate s1, got {other:?}"),
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        let second = loop {
            if let Some(ev) = client.try_recv_event() {
                break ev;
            }
            assert!(Instant::now() < deadline, "timed out waiting for s2");
            std::thread::sleep(Duration::from_millis(10));
        };
        match second {
            AcpEvent::SessionUpdate { session_id, .. } => assert_eq!(session_id, "s2"),
            other => panic!("expected SessionUpdate s2, got {other:?}"),
        }
        let _ = client.shutdown();
    }

    fn run_mock_server() {
        let stdin = std::io::stdin();
        let mut reader = BufReader::new(stdin.lock());
        let mut stdout = std::io::stdout();
        let mut send = |v: Value| {
            let line = serde_json::to_string(&v).unwrap();
            writeln!(stdout, "{line}").unwrap();
            stdout.flush().unwrap();
        };

        let mut line = String::new();
        loop {
            line.clear();
            let Ok(n) = reader.read_line(&mut line) else {
                break;
            };
            if n == 0 {
                break;
            }
            if line.trim().is_empty() {
                continue;
            }
            let Ok(msg) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            let id = msg.get("id").cloned();
            let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
            let params = msg.get("params").unwrap_or(&Value::Null);

            match method {
                "initialize" => {
                    assert!(
                        params.get("_meta").is_none(),
                        "top-level _meta should not carry AIR capability"
                    );
                    assert_eq!(
                        params
                            .pointer("/clientCapabilities/_meta/jetbrains/air/version")
                            .and_then(Value::as_u64),
                        Some(1)
                    );
                    assert_eq!(
                        params
                            .pointer("/clientCapabilities/_meta/jetbrains/air/capabilities"),
                        Some(&json!(["nativeSubagentSessions"]))
                    );
                    send(json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "protocolVersion": 1,
                            "agentCapabilities": {
                                "loadSession": true,
                                "sessionCapabilities": { "fork": {}, "resume": {}, "close": {} }
                            },
                            "_meta": { "steering": { "supported": true } }
                        }
                    }));
                }
                "session/new" => send(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": { "sessionId": "sess-1" }
                })),
                "session/load" | "session/resume" => send(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {}
                })),
                "session/prompt" => {
                    // Emit an ignored notification before real updates so recv_event_timeout must skip it.
                    send(json!({
                        "jsonrpc": "2.0",
                        "method": "vendor/ignored",
                        "params": {}
                    }));
                    send(json!({
                        "jsonrpc": "2.0",
                        "method": "session/update",
                        "params": {
                            "sessionId": "sess-1",
                            "update": {
                                "sessionUpdate": "agent_message_chunk",
                                "content": { "type": "text", "text": "Checking..." }
                            }
                        }
                    }));
                    send(json!({
                        "jsonrpc": "2.0",
                        "method": "session/update",
                        "params": {
                            "sessionId": "sess-1",
                            "update": {
                                "sessionUpdate": "subagent_spawned",
                                "subagentSessionId": "sub-42",
                                "name": "Helper",
                                "task": "Inspect files"
                            }
                        }
                    }));
                    send(json!({
                        "jsonrpc": "2.0",
                        "id": "perm-1",
                        "method": "session/request_permission",
                        "params": {
                            "sessionId": "sess-1",
                            "toolCall": {
                                "toolCallId": "tc-1",
                                "title": "Run cargo test",
                                "rawInput": { "command": "cargo test" }
                            },
                            "options": [
                                { "optionId": "allow_once", "name": "Allow once", "kind": "allow_once" },
                                { "optionId": "allow_always", "name": "Allow always", "kind": "allow_always" },
                                { "optionId": "reject_once", "name": "Reject once", "kind": "reject_once" },
                                { "optionId": "reject_always", "name": "Reject always", "kind": "reject_always" }
                            ]
                        }
                    }));
                    // Read permission response synchronously from the same BufReader.
                    let mut reply = String::new();
                    let _ = reader.read_line(&mut reply);
                    let reply_val: Value = serde_json::from_str(&reply).unwrap_or(Value::Null);
                    assert_eq!(reply_val.get("id").and_then(Value::as_str), Some("perm-1"));
                    assert_eq!(
                        reply_val
                            .pointer("/result/outcome/outcome")
                            .and_then(Value::as_str),
                        Some("selected")
                    );
                    let picked = reply_val
                        .pointer("/result/outcome/optionId")
                        .and_then(Value::as_str)
                        .unwrap_or("none");
                    send(json!({
                        "jsonrpc": "2.0",
                        "id": msg["id"],
                        "result": {
                            "stopReason": "end_turn",
                            "selectedPermission": picked,
                            "_meta": {
                                "quota": {
                                    "token_count": {
                                        "totalTokens": 120,
                                        "inputTokens": 100,
                                        "cachedInputTokens": 0,
                                        "outputTokens": 20,
                                        "reasoningOutputTokens": 0
                                    }
                                }
                            }
                        }
                    }));
                }
                "_session/steering" => {
                    let text = params
                        .pointer("/prompt/0/text")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let outcome = if text == "idle_steer" {
                        "promptRequired"
                    } else {
                        "injected"
                    };
                    send(json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": { "outcome": outcome }
                    }));
                }
                "session/fork" => {
                    let cut = params.pointer("/_meta/jetbrains/air/fork").cloned();
                    send(json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": { "sessionId": "sess-fork-1", "echoedCut": cut }
                    }));
                }
                "session/close" => {
                    send(json!({ "jsonrpc": "2.0", "id": id, "result": {} }));
                    break;
                }
                _ => {}
            }
        }
    }
}
