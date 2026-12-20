//! Daemon ACP (Agent Client Protocol) session manager bridged into Thurm's
//! existing `AgentStream` (`CAP_AGENT_STREAM`) and `Event::Ext` pipeline.
//!
//! No breaking postcard wire changes are made: ACP transcripts, tool calls,
//! diffs, subagent notices, and permission prompts flow through `AgentItemV2`,
//! `AgentState`, and `Event::Ext { name: "acp.state_changed", .. }`.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use parking_lot::Mutex;
use serde_json::Value;
use thurm_acp::{
    AcpClient, AcpEvent, AgentCapabilities, CustomAgent, Delivery, Lane, PendingSteer,
    PermissionOption, PermissionOutcome, PromptGate, QueuedPrompt, SteerOutcome, SubagentEvent,
    SubagentState, catalog, enqueue_prompt, fingerprint,
};
use thurm_config::Config;
use thurm_proto::ext::{
    AcpAgentInfo, AcpForkRequest, AcpPermissionOptionInfo, AcpPermissionRequest, AcpRewindRequest,
    AcpStartRequest, AcpStartResponse, AcpStateNotice, AcpSteerRequest, AcpSteerResponse,
    AcpSubagentInfo,
};
use thurm_proto::{AgentItemKind, AgentStatus, CreatePane, Event, PaneId};

use crate::daemon::Daemon;

const MAX_BUFFER_FLUSH_BYTES: usize = 512;
const MAX_REWIND_IDS: usize = 256;
const MAX_SUBAGENTS: usize = 128;
const MAX_ACP_SESSIONS: usize = 64;
const INIT_TIMEOUT: Duration = Duration::from_secs(15);

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

/// Manages all live ACP sessions owned by the daemon.
pub struct AcpManager {
    sessions: Mutex<HashMap<PaneId, Arc<AcpSession>>>,
    next_perm_id: AtomicU64,
}

impl Default for AcpManager {
    fn default() -> Self {
        Self::new()
    }
}

impl AcpManager {
    pub fn new() -> Self {
        Self {
            sessions: Mutex::new(HashMap::new()),
            next_perm_id: AtomicU64::new(1),
        }
    }

    pub fn list_agents(&self, config: &Config) -> Vec<AcpAgentInfo> {
        let path_env = std::env::var_os("PATH").unwrap_or_default();
        let custom = custom_agents(config);
        catalog::detect(&path_env, &custom)
            .into_iter()
            .map(|a| AcpAgentInfo {
                id: a.id,
                name: a.name,
                cli: a.cli,
                source: match a.source {
                    catalog::Source::BuiltIn => "builtin".into(),
                    catalog::Source::Custom => "custom".into(),
                },
                available: a.available,
                supports_message_cut: a.supports_message_cut,
            })
            .collect()
    }

    pub fn start(
        &self,
        daemon: &Arc<Daemon>,
        req: AcpStartRequest,
    ) -> Result<AcpStartResponse, String> {
        if req.agent.trim().is_empty() {
            return Err("missing agent id".into());
        }
        {
            let guard = self.sessions.lock();
            if guard.len() >= MAX_ACP_SESSIONS {
                return Err(format!(
                    "maximum concurrent ACP sessions ({MAX_ACP_SESSIONS}) reached"
                ));
            }
        }

        let config = daemon.config.read().clone();
        let path_env = std::env::var_os("PATH").unwrap_or_default();
        let custom = custom_agents(&config);
        let agent = catalog::detect(&path_env, &custom)
            .into_iter()
            .find(|a| a.id == req.agent)
            .ok_or_else(|| format!("unknown ACP agent {:?}", req.agent))?;
        if !agent.available {
            return Err(format!("ACP agent {:?} is not available on PATH", req.agent));
        }

        let cwd = req
            .cwd
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .or_else(|| std::env::current_dir().ok())
            .unwrap_or_else(|| PathBuf::from("/"));

        let cmd = catalog::build_command(&agent, &path_env, Some(&cwd), &req.forward_args, &[])?;

        // Ensure we have a pane to attach the ACP session to.
        let pane_id = match req.pane {
            Some(id) => {
                if daemon.pane(id).is_none() {
                    return Err(format!("pane {id} not found"));
                }
                id
            }
            None => daemon
                .create_pane(
                    CreatePane {
                        cwd: Some(cwd.to_string_lossy().into_owned()),
                        command: Some(vec!["/bin/sh".into(), "-c".into(), "exec cat >/dev/null".into()]),
                        ..CreatePane::default()
                    },
                    None,
                )
                .map_err(|e| format!("failed to create ACP pane: {e}"))?,
        };

        // Close any previous ACP session on this pane outside all locks.
        self.close_pane(pane_id);

        let client = Arc::new(AcpClient::spawn(cmd).map_err(|e| e.to_string())?);
        let session = Arc::new(AcpSession::new(
            pane_id,
            agent.id.clone(),
            agent.name.clone(),
            cwd.clone(),
            agent.supports_message_cut,
            Arc::clone(&client),
        ));

        self.sessions.lock().insert(pane_id, Arc::clone(&session));
        // Reset pane's AgentStream into live ACP mode and mark AgentState.
        reset_pane_stream(daemon, pane_id, &agent.id, None);
        update_pane_agent(
            daemon,
            pane_id,
            &agent.id,
            &agent.name,
            AgentStatus::Working,
            None,
            None,
        );

        // Start reader thread (fallible spawn).
        let (ready_tx, ready_rx) = crossbeam_channel::bounded::<Result<Option<String>, String>>(1);
        let initial_prompt = req.prompt.clone();
        let start_mode = StartMode::from_req(&req);
        {
            let daemon = Arc::clone(daemon);
            let session = Arc::clone(&session);
            let spawned = std::thread::Builder::new()
                .name(format!("acp-pane-{pane_id}"))
                .spawn(move || {
                    run_session_loop(daemon, session, start_mode, initial_prompt, Some(ready_tx));
                });
            if let Err(err) = spawned {
                self.close_pane(pane_id);
                return Err(format!("failed to start ACP event thread: {err}"));
            }
        }

        // Send initialize outside locks.
        if let Err(err) = client.initialize("thurm", env!("CARGO_PKG_VERSION")) {
            self.close_pane(pane_id);
            return Err(format!("ACP initialize failed: {err}"));
        }

        let session_id = match ready_rx.recv_timeout(INIT_TIMEOUT) {
            Ok(Ok(sid)) => sid,
            Ok(Err(err)) => {
                self.close_pane(pane_id);
                return Err(err);
            }
            Err(_) => {
                // Keep session running if still initializing slowly, returning pending state.
                None
            }
        };

        let notice = session.snapshot_notice();
        Ok(AcpStartResponse {
            pane: pane_id,
            agent: agent.id,
            session_id,
            supports_steering: notice.supports_steering,
            supports_fork: notice.supports_fork,
            supports_message_cut: notice.supports_message_cut,
        })
    }

    pub fn steer(
        &self,
        daemon: &Arc<Daemon>,
        req: AcpSteerRequest,
    ) -> Result<AcpSteerResponse, String> {
        let text = req.text.trim();
        if text.is_empty() {
            return Err("prompt text must not be empty".into());
        }
        let delivery = match req.delivery.as_deref() {
            None | Some("interrupt") => Delivery::Interrupt,
            Some("follow_up") => Delivery::FollowUp,
            Some(other) => return Err(format!("unknown delivery mode {other:?}")),
        };
        let session = self
            .get(req.pane)
            .ok_or_else(|| format!("pane {} has no active ACP session", req.pane))?;

        let (lane, action, queue_count, notice) = {
            let mut st = session.state.lock();
            let lane = st.gate().lane(delivery);
            let action = match lane {
                Lane::Prompt => {
                    let sid = st.session_id.clone();
                    st.turn_active = true;
                    st.stopping = false;
                    SendAction::Prompt { sid, text: text.to_owned() }
                }
                Lane::Steer => {
                    let sid = st.session_id.clone();
                    let before = thurm_acp::ext::ahead_count(&st.queue);
                    st.steering_in_flight = true;
                    st.pending_steer = Some(PendingSteer {
                        prompt: QueuedPrompt {
                            text: text.to_owned(),
                            delivery,
                        },
                        before,
                    });
                    SendAction::Steer { sid, text: text.to_owned() }
                }
                Lane::Interrupt => {
                    let sid = st.session_id.clone();
                    st.stopping = true;
                    enqueue_prompt(
                        &mut st.queue,
                        QueuedPrompt {
                            text: text.to_owned(),
                            delivery: Delivery::Interrupt,
                        },
                    );
                    SendAction::Cancel { sid }
                }
                Lane::Queue => {
                    enqueue_prompt(
                        &mut st.queue,
                        QueuedPrompt {
                            text: text.to_owned(),
                            delivery,
                        },
                    );
                    SendAction::None
                }
            };
            (lane, action, st.queue.len(), st.to_notice(req.pane))
        };

        // Perform all RPC writes strictly outside session state lock.
        match action {
            SendAction::Prompt {
                sid: Some(sid),
                text,
            } => {
                push_stream_item(
                    daemon,
                    req.pane,
                    AgentItemKind::User { text: text.clone() },
                    Some(now_ms()),
                );
                update_pane_agent(
                    daemon,
                    req.pane,
                    &session.agent_id,
                    &session.agent_name,
                    AgentStatus::Working,
                    Some(&sid),
                    None,
                );
                if let Err(err) = session.client.session_prompt(&sid, &text) {
                    session.state.lock().turn_active = false;
                    return Err(format!("ACP prompt failed: {err}"));
                }
            }
            SendAction::Steer {
                sid: Some(sid),
                text,
            } => {
                if let Err(err) = session.client.session_steer(&sid, &text) {
                    let mut st = session.state.lock();
                    st.steering_in_flight = false;
                    if let Some(p) = st.pending_steer.take() {
                        p.requeue(&mut st.queue);
                    }
                    return Err(format!("ACP steer failed: {err}"));
                }
            }
            SendAction::Cancel { sid: Some(sid) } => {
                let _ = session.client.session_cancel(&sid);
            }
            _ => {}
        }

        broadcast_acp_notice(daemon, &notice);
        let lane_name = match lane {
            Lane::Steer => "steer",
            Lane::Interrupt => "interrupt",
            Lane::Queue => "queue",
            Lane::Prompt => "prompt",
        };
        Ok(AcpSteerResponse {
            lane: lane_name.into(),
            queue_count,
        })
    }

    pub fn answer_permission(
        &self,
        daemon: &Arc<Daemon>,
        req: AcpPermissionRequest,
    ) -> Result<(), String> {
        let session = self
            .get(req.pane)
            .ok_or_else(|| format!("pane {} has no active ACP session", req.pane))?;
        let (rpc_id, outcome, sid, notice) = {
            let mut st = session.state.lock();
            let Some(active) = st.active_permission.as_ref() else {
                return Err("no active ACP permission request".into());
            };
            if active.prompt_id != req.prompt_id {
                return Err("permission prompt id is stale".into());
            }
            let outcome = if req.cancelled {
                PermissionOutcome::Cancelled
            } else if let Some(opt_id) = req.option_id.as_deref().filter(|s| !s.is_empty()) {
                if !active.options.iter().any(|o| o.option_id == opt_id) {
                    return Err(format!("unknown permission option_id {opt_id:?}"));
                }
                PermissionOutcome::Selected {
                    option_id: opt_id.to_owned(),
                }
            } else {
                PermissionOutcome::Cancelled
            };
            let rpc_id = active.rpc_id.clone();
            st.active_permission = None;
            let sid = st.session_id.clone();
            (rpc_id, outcome, sid, st.to_notice(req.pane))
        };

        session
            .client
            .answer_permission(rpc_id, outcome)
            .map_err(|e| format!("failed to answer ACP permission: {e}"))?;

        update_pane_agent(
            daemon,
            req.pane,
            &session.agent_id,
            &session.agent_name,
            AgentStatus::Working,
            sid.as_deref(),
            None,
        );
        broadcast_acp_notice(daemon, &notice);
        Ok(())
    }

    pub fn rewind(
        &self,
        daemon: &Arc<Daemon>,
        req: AcpRewindRequest,
    ) -> Result<AcpStateNotice, String> {
        let session = self
            .get(req.pane)
            .ok_or_else(|| format!("pane {} has no active ACP session", req.pane))?;
        let sid = {
            let st = session.state.lock();
            if !st.supports_fork {
                return Err("this ACP agent does not support fork/rewind".into());
            }
            st.session_id
                .clone()
                .ok_or_else(|| "ACP session is not initialized yet".to_owned())?
        };
        let fp = req
            .fingerprint
            .clone()
            .unwrap_or_else(|| fingerprint(&req.message_id));
        session
            .client
            .session_fork(
                &sid,
                &session.cwd,
                Some((&req.message_id, Some(&fp), req.occurrence)),
            )
            .map_err(|e| format!("ACP rewind failed: {e}"))?;
        let notice = session.snapshot_notice();
        push_stream_item(
            daemon,
            req.pane,
            AgentItemKind::Notice {
                text: format!("Rewinding to message {}", req.message_id),
                is_error: false,
            },
            Some(now_ms()),
        );
        broadcast_acp_notice(daemon, &notice);
        Ok(notice)
    }

    pub fn fork(
        &self,
        daemon: &Arc<Daemon>,
        req: AcpForkRequest,
    ) -> Result<AcpStartResponse, String> {
        let session = self
            .get(req.pane)
            .ok_or_else(|| format!("pane {} has no active ACP session", req.pane))?;
        let (sid, supports_steering, supports_fork, supports_message_cut) = {
            let st = session.state.lock();
            if !st.supports_fork {
                return Err("this ACP agent does not support fork".into());
            }
            (
                st.session_id
                    .clone()
                    .ok_or_else(|| "ACP session is not initialized yet".to_owned())?,
                st.supports_steering,
                st.supports_fork,
                st.supports_message_cut,
            )
        };
        let cut = req
            .message_id
            .as_deref()
            .map(|id| (id, req.fingerprint.as_deref(), req.occurrence));
        session
            .client
            .session_fork(&sid, &session.cwd, cut)
            .map_err(|e| format!("ACP fork failed: {e}"))?;
        let _ = daemon;
        Ok(AcpStartResponse {
            pane: req.pane,
            agent: session.agent_id.clone(),
            session_id: Some(sid),
            supports_steering,
            supports_fork,
            supports_message_cut,
        })
    }

    pub fn cancel(&self, daemon: &Arc<Daemon>, pane: PaneId) -> Result<(), String> {
        let session = self
            .get(pane)
            .ok_or_else(|| format!("pane {pane} has no active ACP session"))?;
        let (sid, notice) = {
            let mut st = session.state.lock();
            st.stopping = true;
            (st.session_id.clone(), st.to_notice(pane))
        };
        if let Some(sid) = sid {
            session
                .client
                .session_cancel(&sid)
                .map_err(|e| format!("ACP cancel failed: {e}"))?;
        }
        broadcast_acp_notice(daemon, &notice);
        Ok(())
    }

    pub fn close_pane(&self, pane: PaneId) {
        let Some(session) = self.sessions.lock().remove(&pane) else {
            return;
        };
        session.stop();
    }

    pub fn close_all(&self) {
        let drained: Vec<Arc<AcpSession>> = self.sessions.lock().drain().map(|(_, s)| s).collect();
        for session in drained {
            session.stop();
        }
    }

    fn get(&self, pane: PaneId) -> Option<Arc<AcpSession>> {
        self.sessions.lock().get(&pane).cloned()
    }

    fn next_permission_id(&self) -> u64 {
        self.next_perm_id.fetch_add(1, Ordering::Relaxed)
    }
}

enum SendAction {
    None,
    Prompt { sid: Option<String>, text: String },
    Steer { sid: Option<String>, text: String },
    Cancel { sid: Option<String> },
}

enum StartMode {
    New,
    Resume(String),
}

impl StartMode {
    fn from_req(req: &AcpStartRequest) -> Self {
        match req.resume.as_deref().filter(|s| !s.is_empty()) {
            Some(id) => Self::Resume(id.to_owned()),
            None => Self::New,
        }
    }
}

struct ActivePermission {
    prompt_id: u64,
    rpc_id: Value,
    options: Vec<PermissionOption>,
}

struct AcpSession {
    pane: PaneId,
    agent_id: String,
    agent_name: String,
    cwd: PathBuf,
    client: Arc<AcpClient>,
    stopped: AtomicBool,
    state: Mutex<AcpSessionState>,
}

impl AcpSession {
    fn new(
        pane: PaneId,
        agent_id: String,
        agent_name: String,
        cwd: PathBuf,
        supports_message_cut: bool,
        client: Arc<AcpClient>,
    ) -> Self {
        Self {
            pane,
            agent_id: agent_id.clone(),
            agent_name,
            cwd,
            client,
            stopped: AtomicBool::new(false),
            state: Mutex::new(AcpSessionState {
                agent_id,
                session_id: None,
                supports_steering: false,
                supports_fork: false,
                supports_message_cut,
                turn_active: false,
                stopping: false,
                steering_in_flight: false,
                pending_steer: None,
                queue: Vec::new(),
                active_permission: None,
                subagents: HashMap::new(),
                rewindable_message_ids: Vec::new(),
                assistant_buf: String::new(),
                thinking_buf: String::new(),
            }),
        }
    }

    fn snapshot_notice(&self) -> AcpStateNotice {
        self.state.lock().to_notice(self.pane)
    }

    fn stop(&self) {
        self.stopped.store(true, Ordering::Release);
        let sid = self.state.lock().session_id.clone();
        if let Some(sid) = sid {
            let _ = self.client.session_close(&sid);
        }
    }
}

struct AcpSessionState {
    agent_id: String,
    session_id: Option<String>,
    supports_steering: bool,
    supports_fork: bool,
    supports_message_cut: bool,
    turn_active: bool,
    stopping: bool,
    steering_in_flight: bool,
    pending_steer: Option<PendingSteer>,
    queue: Vec<QueuedPrompt>,
    active_permission: Option<ActivePermission>,
    subagents: HashMap<String, AcpSubagentInfo>,
    rewindable_message_ids: Vec<String>,
    assistant_buf: String,
    thinking_buf: String,
}

impl AcpSessionState {
    fn gate(&self) -> PromptGate {
        PromptGate {
            session: self.session_id.is_some(),
            turn: self.turn_active,
            stopping: self.stopping,
            steering: self.steering_in_flight,
            steers: self.supports_steering,
        }
    }

    fn record_rewindable_id(&mut self, id: String) {
        if id.is_empty() {
            return;
        }
        if self.rewindable_message_ids.last().map(String::as_str) == Some(id.as_str()) {
            return;
        }
        if self.rewindable_message_ids.len() >= MAX_REWIND_IDS {
            self.rewindable_message_ids.remove(0);
        }
        self.rewindable_message_ids.push(id);
    }

    fn to_notice(&self, pane: PaneId) -> AcpStateNotice {
        let (pending_permission_id, permission_options) = match &self.active_permission {
            Some(p) => (
                Some(p.prompt_id),
                p.options
                    .iter()
                    .map(|o| AcpPermissionOptionInfo {
                        option_id: o.option_id.clone(),
                        name: o.name.clone(),
                        kind: o.kind.as_str().to_owned(),
                    })
                    .collect(),
            ),
            None => (None, Vec::new()),
        };
        AcpStateNotice {
            pane,
            agent: self.agent_id.clone(),
            session_id: self.session_id.clone(),
            supports_steering: self.supports_steering,
            supports_fork: self.supports_fork,
            supports_message_cut: self.supports_message_cut,
            turn_active: self.turn_active,
            stopping: self.stopping,
            queue_count: self.queue.len(),
            pending_permission_id,
            permission_options,
            subagents: self.subagents.values().cloned().collect(),
            rewindable_message_ids: self.rewindable_message_ids.clone(),
        }
    }
}

fn custom_agents(config: &Config) -> Vec<CustomAgent> {
    config
        .agents
        .acp
        .custom
        .iter()
        .map(|c| CustomAgent {
            id: c.id.clone(),
            name: c.name.clone(),
            program: c.program.clone(),
            args: c.args.clone(),
            env: c.env.iter().map(|(k, v)| (k.clone(), v.clone())).collect(),
        })
        .collect()
}

fn run_session_loop(
    daemon: Arc<Daemon>,
    session: Arc<AcpSession>,
    start_mode: StartMode,
    mut initial_prompt: Option<String>,
    mut ready_tx: Option<crossbeam_channel::Sender<Result<Option<String>, String>>>,
) {
    while !session.stopped.load(Ordering::Acquire) {
        let Some(event) = session.client.recv_event_timeout(Duration::from_millis(250)) else {
            if session.client.is_closed() {
                break;
            }
            continue;
        };
        match event {
            AcpEvent::Initialized { capabilities, .. } => {
                apply_capabilities(&session, &capabilities);
                let res = match &start_mode {
                    StartMode::Resume(sid) => {
                        session.client.session_resume(sid, &session.cwd, vec![])
                    }
                    StartMode::New => session.client.session_new(&session.cwd, vec![]),
                };
                if let Err(err) = res
                    && let Some(tx) = ready_tx.take()
                {
                    let _ = tx.send(Err(format!("ACP session start failed: {err}")));
                }
            }
            AcpEvent::SessionCreated { session_id, .. } => {
                let notice = {
                    let mut st = session.state.lock();
                    st.session_id = Some(session_id.clone());
                    st.to_notice(session.pane)
                };
                reset_pane_stream(&daemon, session.pane, &session.agent_id, Some(&session_id));
                update_pane_agent(
                    &daemon,
                    session.pane,
                    &session.agent_id,
                    &session.agent_name,
                    AgentStatus::Idle,
                    Some(&session_id),
                    None,
                );
                broadcast_acp_notice(&daemon, &notice);
                if let Some(tx) = ready_tx.take() {
                    let _ = tx.send(Ok(Some(session_id.clone())));
                }
                if let Some(prompt) = initial_prompt.take().filter(|s| !s.trim().is_empty()) {
                    session.state.lock().turn_active = true;
                    push_stream_item(
                        &daemon,
                        session.pane,
                        AgentItemKind::User {
                            text: prompt.clone(),
                        },
                        Some(now_ms()),
                    );
                    let _ = session.client.session_prompt(&session_id, &prompt);
                } else {
                    drain_next_queued(&daemon, &session);
                }
            }
            AcpEvent::SessionUpdate { update, .. } => {
                handle_session_update(&daemon, &session, &update);
            }
            AcpEvent::Subagent { event, .. } => {
                let notice = {
                    let mut st = session.state.lock();
                    match &event {
                        SubagentEvent::Spawned { id, name, task, .. } => {
                            if st.subagents.len() < MAX_SUBAGENTS || st.subagents.contains_key(id) {
                                st.subagents.insert(
                                    id.clone(),
                                    AcpSubagentInfo {
                                        id: id.clone(),
                                        name: name.clone(),
                                        task: task.clone(),
                                        state: "running".into(),
                                    },
                                );
                            }
                        }
                        SubagentEvent::State { id, state } => {
                            if let Some(entry) = st.subagents.get_mut(id) {
                                entry.state = match state {
                                    SubagentState::Completed => "completed",
                                    SubagentState::Failed => "failed",
                                    SubagentState::Cancelled => "cancelled",
                                    SubagentState::Disconnected => "disconnected",
                                }
                                .into();
                            }
                        }
                    }
                    st.to_notice(session.pane)
                };
                let summary = match event {
                    SubagentEvent::Spawned { name, task, .. } => {
                        format!("Subagent started: {name} — {task}")
                    }
                    SubagentEvent::State { id, state } => {
                        format!("Subagent {id}: {state:?}")
                    }
                };
                push_stream_item(
                    &daemon,
                    session.pane,
                    AgentItemKind::Notice {
                        text: summary,
                        is_error: false,
                    },
                    Some(now_ms()),
                );
                broadcast_acp_notice(&daemon, &notice);
            }
            AcpEvent::PermissionRequest(req) => {
                let prompt_id = daemon.acp.next_permission_id();
                let notice = {
                    let mut st = session.state.lock();
                    flush_buffers_locked(&daemon, session.pane, &mut st);
                    st.active_permission = Some(ActivePermission {
                        prompt_id,
                        rpc_id: req.rpc_id,
                        options: req.options,
                    });
                    st.to_notice(session.pane)
                };
                let request_text = req
                    .detail
                    .clone()
                    .unwrap_or_else(|| req.title.clone());
                update_pane_agent(
                    &daemon,
                    session.pane,
                    &session.agent_id,
                    &session.agent_name,
                    AgentStatus::NeedsInput,
                    Some(&req.session_id),
                    Some(prompt_id),
                );
                daemon.broadcast(
                    Event::NotifyPrompt {
                        pane: session.pane,
                        title: session.agent_name.clone(),
                        body: req.title,
                        permission: Some(prompt_id),
                        sound: None,
                        request: Some(request_text),
                    },
                    false,
                );
                broadcast_acp_notice(&daemon, &notice);
            }
            AcpEvent::SteerResult { outcome, error, .. } => {
                let accepted = outcome.is_some_and(SteerOutcome::accepted) && error.is_none();
                let (requeued, notice) = {
                    let mut st = session.state.lock();
                    st.steering_in_flight = false;
                    let mut requeued = false;
                    if let Some(pending) = st.pending_steer.take() {
                        if accepted {
                            // Accepted steer joins the running turn immediately.
                        } else {
                            pending.requeue(&mut st.queue);
                            requeued = true;
                        }
                    }
                    (requeued, st.to_notice(session.pane))
                };
                broadcast_acp_notice(&daemon, &notice);
                if requeued {
                    drain_next_queued(&daemon, &session);
                }
            }
            AcpEvent::PromptCompleted { stop_reason, .. } => {
                let (sid, notice) = {
                    let mut st = session.state.lock();
                    flush_buffers_locked(&daemon, session.pane, &mut st);
                    st.turn_active = false;
                    st.stopping = false;
                    (st.session_id.clone(), st.to_notice(session.pane))
                };
                let status = if stop_reason.as_deref() == Some("cancelled") {
                    AgentStatus::Idle
                } else {
                    AgentStatus::Done
                };
                update_pane_agent(
                    &daemon,
                    session.pane,
                    &session.agent_id,
                    &session.agent_name,
                    status,
                    sid.as_deref(),
                    None,
                );
                broadcast_acp_notice(&daemon, &notice);
                drain_next_queued(&daemon, &session);
            }
            AcpEvent::ErrorResponse { error, .. } => {
                if let Some(tx) = ready_tx.take() {
                    let _ = tx.send(Err(error.to_string()));
                }
                push_stream_item(
                    &daemon,
                    session.pane,
                    AgentItemKind::Notice {
                        text: error.to_string(),
                        is_error: true,
                    },
                    Some(now_ms()),
                );
                let sid = {
                    let mut st = session.state.lock();
                    st.turn_active = false;
                    st.stopping = false;
                    st.session_id.clone()
                };
                update_pane_agent(
                    &daemon,
                    session.pane,
                    &session.agent_id,
                    &session.agent_name,
                    AgentStatus::Error,
                    sid.as_deref(),
                    None,
                );
            }
            AcpEvent::AuthStatus { status } => {
                push_stream_item(
                    &daemon,
                    session.pane,
                    AgentItemKind::Notice {
                        text: format!("Auth: {}", status.label),
                        is_error: false,
                    },
                    Some(now_ms()),
                );
            }
            AcpEvent::RateLimit { limit, .. } => {
                if let Some(window) = limit.window {
                    push_stream_item(
                        &daemon,
                        session.pane,
                        AgentItemKind::Notice {
                            text: format!("Rate limit ({window}): {:?}", limit.status),
                            is_error: matches!(limit.status, thurm_acp::ext::LimitStatus::Rejected),
                        },
                        Some(now_ms()),
                    );
                }
            }
            AcpEvent::Response { .. } => {}
            AcpEvent::Closed { stderr, .. } => {
                if let Some(tx) = ready_tx.take() {
                    let msg = if stderr.is_empty() {
                        "ACP agent exited before initializing".into()
                    } else {
                        stderr.join("\n")
                    };
                    let _ = tx.send(Err(msg));
                }
                let mut st = session.state.lock();
                flush_buffers_locked(&daemon, session.pane, &mut st);
                st.turn_active = false;
                st.stopping = false;
                st.active_permission = None;
                let notice = st.to_notice(session.pane);
                drop(st);
                broadcast_acp_notice(&daemon, &notice);
                update_pane_agent(
                    &daemon,
                    session.pane,
                    &session.agent_id,
                    &session.agent_name,
                    AgentStatus::Idle,
                    None,
                    None,
                );
                break;
            }
        }
    }
}

fn apply_capabilities(session: &AcpSession, caps: &AgentCapabilities) {
    let mut st = session.state.lock();
    st.supports_steering = caps.supports_steering;
    st.supports_fork = caps.supports_fork;
}

fn drain_next_queued(daemon: &Arc<Daemon>, session: &Arc<AcpSession>) {
    let next = {
        let mut st = session.state.lock();
        if !st.gate().drains() || st.queue.is_empty() {
            return;
        }
        let Some(sid) = st.session_id.clone() else {
            return;
        };
        let queued = st.queue.remove(0);
        st.turn_active = true;
        st.stopping = false;
        (sid, queued.text, st.to_notice(session.pane))
    };
    let (sid, text, notice) = next;
    push_stream_item(
        daemon,
        session.pane,
        AgentItemKind::User { text: text.clone() },
        Some(now_ms()),
    );
    update_pane_agent(
        daemon,
        session.pane,
        &session.agent_id,
        &session.agent_name,
        AgentStatus::Working,
        Some(&sid),
        None,
    );
    broadcast_acp_notice(daemon, &notice);
    let _ = session.client.session_prompt(&sid, &text);
}

fn handle_session_update(daemon: &Arc<Daemon>, session: &Arc<AcpSession>, update: &Value) {
    let tag = update
        .get("sessionUpdate")
        .and_then(Value::as_str)
        .unwrap_or("");
    let mut emitted_notice = None;
    let items_to_emit = {
        let mut st = session.state.lock();
        let mut items = Vec::new();
        match tag {
            "agent_message_chunk" => {
                if let Some(text) = update.pointer("/content/text").and_then(Value::as_str) {
                    if !st.thinking_buf.is_empty() {
                        items.push(AgentItemKind::Thinking {
                            text: std::mem::take(&mut st.thinking_buf),
                        });
                    }
                    st.assistant_buf.push_str(text);
                    if st.assistant_buf.len() >= MAX_BUFFER_FLUSH_BYTES
                        || st.assistant_buf.contains("\n\n")
                    {
                        items.push(AgentItemKind::Assistant {
                            text: std::mem::take(&mut st.assistant_buf),
                        });
                    }
                }
            }
            "agent_thought_chunk" => {
                if let Some(text) = update.pointer("/content/text").and_then(Value::as_str) {
                    if !st.assistant_buf.is_empty() {
                        items.push(AgentItemKind::Assistant {
                            text: std::mem::take(&mut st.assistant_buf),
                        });
                    }
                    st.thinking_buf.push_str(text);
                    if st.thinking_buf.len() >= MAX_BUFFER_FLUSH_BYTES {
                        items.push(AgentItemKind::Thinking {
                            text: std::mem::take(&mut st.thinking_buf),
                        });
                    }
                }
            }
            "user_message_chunk" => {
                if let Some(msg_id) = update
                    .get("messageId")
                    .or_else(|| update.pointer("/_meta/messageId"))
                    .and_then(Value::as_str)
                {
                    st.record_rewindable_id(msg_id.to_owned());
                    emitted_notice = Some(st.to_notice(session.pane));
                }
            }
            "tool_call" | "tool_call_update" => {
                take_buffered_items(&mut st, &mut items);
                items.extend(translate_tool_update(update));
            }
            "plan" => {
                take_buffered_items(&mut st, &mut items);
                let text = update
                    .get("entries")
                    .and_then(Value::as_array)
                    .map(|entries| {
                        entries
                            .iter()
                            .filter_map(|e| {
                                let content = e.get("content")?.as_str()?;
                                let status = e
                                    .get("status")
                                    .and_then(Value::as_str)
                                    .unwrap_or("pending");
                                Some(format!("[{status}] {content}"))
                            })
                            .collect::<Vec<_>>()
                            .join("\n")
                    })
                    .unwrap_or_default();
                if !text.is_empty() {
                    items.push(AgentItemKind::Other {
                        label: "plan".into(),
                        text,
                    });
                }
            }
            _ => {}
        }
        items
    };

    let ts = Some(now_ms());
    for kind in items_to_emit {
        push_stream_item(daemon, session.pane, kind, ts);
    }
    if let Some(notice) = emitted_notice {
        broadcast_acp_notice(daemon, &notice);
    }
}

fn take_buffered_items(st: &mut AcpSessionState, out: &mut Vec<AgentItemKind>) {
    if !st.thinking_buf.is_empty() {
        out.push(AgentItemKind::Thinking {
            text: std::mem::take(&mut st.thinking_buf),
        });
    }
    if !st.assistant_buf.is_empty() {
        out.push(AgentItemKind::Assistant {
            text: std::mem::take(&mut st.assistant_buf),
        });
    }
}

fn flush_buffers_locked(daemon: &Arc<Daemon>, pane: PaneId, st: &mut AcpSessionState) {
    let mut items = Vec::new();
    take_buffered_items(st, &mut items);
    let ts = Some(now_ms());
    for kind in items {
        push_stream_item(daemon, pane, kind, ts);
    }
}

/// Convert an ACP `tool_call` or `tool_call_update` payload into normalized `AgentItemKind` items.
pub(crate) fn translate_tool_update(update: &Value) -> Vec<AgentItemKind> {
    let mut out = Vec::new();
    let call_id = update
        .get("toolCallId")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let title = update
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("tool")
        .to_owned();
    let name = update
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or(&title)
        .to_owned();
    let status = update.get("status").and_then(Value::as_str).unwrap_or("");

    let mut diff_text = None;
    let mut content_text = Vec::new();
    if let Some(contents) = update.get("content").and_then(Value::as_array) {
        for c in contents {
            match c.get("type").and_then(Value::as_str) {
                Some("diff") => {
                    let path = c.get("path").and_then(Value::as_str).unwrap_or("file");
                    let old = c.get("oldText").and_then(Value::as_str).unwrap_or("");
                    let new = c.get("newText").and_then(Value::as_str).unwrap_or("");
                    diff_text = Some(format!("--- {path}\n+++ {path}\n-{old}\n+{new}"));
                }
                Some("content") => {
                    if let Some(t) = c.pointer("/content/text").and_then(Value::as_str) {
                        content_text.push(t.to_owned());
                    }
                }
                _ => {}
            }
        }
    }

    let tag = update.get("sessionUpdate").and_then(Value::as_str);
    if tag == Some("tool_call") || diff_text.is_some() {
        let is_diff = diff_text.is_some();
        let detail = diff_text.or_else(|| {
            update.get("rawInput").and_then(|v| {
                if v.is_null() {
                    None
                } else if let Some(s) = v.as_str() {
                    Some(s.to_owned())
                } else {
                    serde_json::to_string_pretty(v).ok()
                }
            })
        });
        out.push(AgentItemKind::ToolCall {
            call_id: call_id.clone(),
            name: name.clone(),
            summary: title,
            detail,
            is_diff,
        });
    }

    if matches!(status, "completed" | "failed") {
        let output = if !content_text.is_empty() {
            content_text.join("\n")
        } else {
            update
                .get("rawOutput")
                .and_then(|v| {
                    if v.is_null() {
                        None
                    } else if let Some(s) = v.as_str() {
                        Some(s.to_owned())
                    } else {
                        serde_json::to_string(v).ok()
                    }
                })
                .unwrap_or_default()
        };
        out.push(AgentItemKind::ToolResult {
            call_id,
            name: Some(name),
            output,
            is_error: status == "failed",
            truncated: false,
        });
    }

    out
}

fn reset_pane_stream(
    daemon: &Arc<Daemon>,
    pane_id: PaneId,
    agent_kind: &str,
    session_id: Option<&str>,
) {
    daemon.reset_acp_stream(pane_id, agent_kind, session_id);
}

fn push_stream_item(
    daemon: &Arc<Daemon>,
    pane_id: PaneId,
    kind: AgentItemKind,
    timestamp_ms: Option<u64>,
) {
    daemon.push_acp_stream_item(pane_id, kind, timestamp_ms);
}

fn update_pane_agent(
    daemon: &Arc<Daemon>,
    pane_id: PaneId,
    kind: &str,
    name: &str,
    status: AgentStatus,
    session_id: Option<&str>,
    permission: Option<u64>,
) {
    daemon.update_acp_pane_agent(pane_id, kind, name, status, session_id, permission, now_ms());
}

fn broadcast_acp_notice(daemon: &Arc<Daemon>, state: &AcpStateNotice) {
    daemon.broadcast_acp_notice(state);
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn translates_tool_call_with_diff_and_result() {
        let update = json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "tc-1",
            "title": "Edit main.rs",
            "kind": "edit",
            "status": "completed",
            "content": [
                {
                    "type": "diff",
                    "path": "src/main.rs",
                    "oldText": "let x = 1;",
                    "newText": "let x = 2;"
                },
                {
                    "type": "content",
                    "content": { "type": "text", "text": "Applied edit" }
                }
            ]
        });
        let items = translate_tool_update(&update);
        assert_eq!(items.len(), 2);
        match &items[0] {
            AgentItemKind::ToolCall {
                call_id,
                is_diff,
                detail,
                ..
            } => {
                assert_eq!(call_id, "tc-1");
                assert!(*is_diff);
                assert!(detail.as_deref().unwrap().contains("+let x = 2;"));
            }
            other => panic!("expected ToolCall, got {other:?}"),
        }
        match &items[1] {
            AgentItemKind::ToolResult {
                output, is_error, ..
            } => {
                assert_eq!(output, "Applied edit");
                assert!(!*is_error);
            }
            other => panic!("expected ToolResult, got {other:?}"),
        }
    }

    #[test]
    fn state_notice_projects_permission_options_and_rewind_ids() {
        let mut st = AcpSessionState {
            agent_id: "claude".into(),
            session_id: Some("sess-1".into()),
            supports_steering: true,
            supports_fork: true,
            supports_message_cut: true,
            turn_active: true,
            stopping: false,
            steering_in_flight: false,
            pending_steer: None,
            queue: vec![QueuedPrompt {
                text: "next".into(),
                delivery: Delivery::FollowUp,
            }],
            active_permission: Some(ActivePermission {
                prompt_id: 7,
                rpc_id: json!("rpc-1"),
                options: vec![PermissionOption {
                    option_id: "allow_once".into(),
                    name: "Allow once".into(),
                    kind: thurm_acp::PermissionOptionKind::AllowOnce,
                }],
            }),
            subagents: HashMap::new(),
            rewindable_message_ids: Vec::new(),
            assistant_buf: String::new(),
            thinking_buf: String::new(),
        };
        st.record_rewindable_id("m1".into());
        st.record_rewindable_id("m1".into()); // dedupes consecutive
        st.record_rewindable_id("m2".into());

        let notice = st.to_notice(42);
        assert_eq!(notice.pane, 42);
        assert!(notice.supports_steering);
        assert!(notice.supports_message_cut);
        assert_eq!(notice.queue_count, 1);
        assert_eq!(notice.pending_permission_id, Some(7));
        assert_eq!(notice.permission_options.len(), 1);
        assert_eq!(notice.rewindable_message_ids, vec!["m1", "m2"]);
    }
}
