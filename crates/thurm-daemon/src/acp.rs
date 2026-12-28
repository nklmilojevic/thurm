//! Daemon ACP (Agent Client Protocol) session manager bridged into Thurm's
//! existing `AgentStream` (`CAP_AGENT_STREAM`) and `Event::Ext` pipeline.
//!
//! No breaking postcard wire changes are made: ACP transcripts, tool calls,
//! diffs, subagent notices, and permission prompts flow through `AgentItemV2`,
//! `AgentState`, and `Event::Ext { name: "acp.state_changed", .. }`.

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use parking_lot::Mutex;
use serde_json::Value;
use thurm_acp::{
    AcpClient, AcpEvent, AgentCapabilities, CustomAgent, Delivery, Lane, PendingSteer,
    PermissionOption, PermissionOutcome, PromptGate, QueuedPrompt, RequestKind, RpcTransportError,
    SteerOutcome, SubagentEvent, SubagentState, catalog, enqueue_prompt,
};
use thurm_config::Config;
use thurm_proto::ext::{
    AcpAgentInfo, AcpForkRequest, AcpPermissionOptionInfo, AcpPermissionRequest, AcpRewindRequest,
    AcpRewindTarget, AcpStartRequest, AcpStartResponse, AcpStateNotice, AcpSteerRequest,
    AcpSteerResponse, AcpSubagentInfo,
};
use thurm_proto::{AgentItemKind, AgentStatus, CreatePane, PaneId};

use crate::daemon::{Daemon, Pane};

const MAX_BUFFER_FLUSH_BYTES: usize = 512;
const MAX_REWIND_IDS: usize = 256;
const MAX_REWIND_MESSAGE_ID_BYTES: usize = 256;
const MAX_SUBAGENTS: usize = 128;
const MAX_TOOL_META: usize = 256;
const MAX_ACP_SESSIONS: usize = 64;
const MAX_PENDING_PERMISSIONS: usize = 32;
const MAX_QUEUE_LEN: usize = 64;
const MAX_PROMPT_BYTES: usize = 256 * 1024;
const MAX_ATTACHMENTS: usize = 32;
const MAX_ATTACHMENT_BYTES: usize = 4096;
const MAX_TOOL_OUTPUT_BYTES: usize = 64 * 1024;
const MAX_TOOL_DETAIL_BYTES: usize = 64 * 1024;
const DIFF_TRUNC_MARKER: &str = "\n… [diff truncated]";
const MAX_STAGED_REPLAY_ITEMS: usize = 2000;
const MAX_STAGED_REPLAY_BYTES: usize = 8 * 1024 * 1024;
const INIT_TIMEOUT: Duration = Duration::from_secs(15);
const STEER_ACK_TIMEOUT: Duration = Duration::from_secs(5);

/// A restarted daemon may resume the same agent and reuse both counters.
fn new_turn_scope() -> Result<String, String> {
    use std::io::Read;
    let mut bytes = [0u8; 16];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut source| source.read_exact(&mut bytes))
        .map_err(|e| format!("no random source for ACP turn identity: {e}"))?;
    Ok(format!("{:032x}", u128::from_be_bytes(bytes)))
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

#[derive(Default)]
struct AcpManagerState {
    sessions: HashMap<PaneId, Arc<AcpSession>>,
    starting: HashMap<PaneId, u64>,
    handoff: HashMap<PaneId, u64>,
    in_flight_creates: usize,
    retiring: usize,
    closing: bool,
}

impl AcpManagerState {
    fn active_slots(&self) -> usize {
        self.sessions.len() + self.starting.len() + self.in_flight_creates + self.retiring
    }
}

/// Keeps a removed session counted against `MAX_ACP_SESSIONS` until `stop()` finishes reaping it.
struct RetiringSession<'a> {
    manager: &'a AcpManager,
    session: Arc<AcpSession>,
}

impl<'a> RetiringSession<'a> {
    fn stop(self) {
        self.session.stop();
    }
}

impl Drop for RetiringSession<'_> {
    fn drop(&mut self) {
        let mut st = self.manager.state.lock();
        st.retiring = st.retiring.saturating_sub(1);
    }
}

struct StartReservation<'a> {
    manager: &'a AcpManager,
    id: u64,
    pane: Option<PaneId>,
    anonymous: bool,
    armed: bool,
}

impl<'a> StartReservation<'a> {
    fn acquire_existing(manager: &'a AcpManager, pane: PaneId) -> Result<Self, String> {
        let id = manager.next_reservation_id();
        let mut st = manager.state.lock();
        if st.closing {
            return Err("daemon is shutting down".into());
        }
        if st.starting.contains_key(&pane) {
            return Err(format!("pane {pane} already has an ACP start in progress"));
        }
        // Always count the starting child against MAX_ACP_SESSIONS even when replacing an
        // existing session, since both old and new processes are alive until handoff.
        if st.active_slots() >= MAX_ACP_SESSIONS {
            return Err(format!(
                "maximum concurrent ACP sessions ({MAX_ACP_SESSIONS}) reached"
            ));
        }
        st.starting.insert(pane, id);
        Ok(Self {
            manager,
            id,
            pane: Some(pane),
            anonymous: false,
            armed: true,
        })
    }

    fn acquire_new(manager: &'a AcpManager) -> Result<Self, String> {
        let id = manager.next_reservation_id();
        let mut st = manager.state.lock();
        if st.closing {
            return Err("daemon is shutting down".into());
        }
        if st.active_slots() >= MAX_ACP_SESSIONS {
            return Err(format!(
                "maximum concurrent ACP sessions ({MAX_ACP_SESSIONS}) reached"
            ));
        }
        st.in_flight_creates += 1;
        Ok(Self {
            manager,
            id,
            pane: None,
            anonymous: true,
            armed: true,
        })
    }

    fn bind_pane(&mut self, pane: PaneId) -> Result<(), String> {
        let mut st = self.manager.state.lock();
        if self.anonymous {
            st.in_flight_creates = st.in_flight_creates.saturating_sub(1);
            self.anonymous = false;
        }
        if st.closing {
            self.armed = false;
            return Err("daemon is shutting down".into());
        }
        if st.starting.contains_key(&pane) {
            self.armed = false;
            return Err(format!("pane {pane} already has an ACP start in progress"));
        }
        st.starting.insert(pane, self.id);
        self.pane = Some(pane);
        Ok(())
    }

    /// Begin replacing any existing session on `pane` while keeping this reservation held and
    /// keeping `pane` invisible to client operations (`steer`, `rewind`, `cancel`, `start`)
    /// until `commit` finishes after `old.stop()` and stream reset.
    fn begin_handoff(&self, pane: PaneId) -> Result<Option<RetiringSession<'a>>, String> {
        let mut st = self.manager.state.lock();
        if st.closing {
            return Err("daemon is shutting down".into());
        }
        if st.starting.get(&pane) != Some(&self.id) {
            return Err("ACP pane closed while starting".into());
        }
        let old = st.sessions.remove(&pane).map(|session| {
            st.retiring += 1;
            RetiringSession {
                manager: self.manager,
                session,
            }
        });
        if old.is_some() {
            st.handoff.insert(pane, self.id);
        }
        Ok(old)
    }

    fn is_valid(&self, pane: PaneId) -> bool {
        let st = self.manager.state.lock();
        !st.closing && st.starting.get(&pane) == Some(&self.id)
    }

    fn commit(&mut self, pane: PaneId, session: Arc<AcpSession>) -> Result<(), String> {
        let mut st = self.manager.state.lock();
        if self.anonymous {
            st.in_flight_creates = st.in_flight_creates.saturating_sub(1);
            self.anonymous = false;
        }
        if st.closing {
            if st.starting.get(&pane) == Some(&self.id) {
                st.starting.remove(&pane);
            }
            if st.handoff.get(&pane) == Some(&self.id) {
                st.handoff.remove(&pane);
            }
            self.pane = None;
            self.armed = false;
            return Err("daemon is shutting down".into());
        }
        if st.starting.get(&pane) != Some(&self.id) {
            self.pane = None;
            self.armed = false;
            return Err("ACP pane closed while starting".into());
        }
        st.starting.remove(&pane);
        if st.handoff.get(&pane) == Some(&self.id) {
            st.handoff.remove(&pane);
        }
        self.pane = None;
        self.armed = false;
        st.sessions.insert(pane, session);
        Ok(())
    }
}

impl Drop for StartReservation<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let mut st = self.manager.state.lock();
        if let Some(p) = self.pane.take() {
            if st.starting.get(&p) == Some(&self.id) {
                st.starting.remove(&p);
            }
            if st.handoff.get(&p) == Some(&self.id) {
                st.handoff.remove(&p);
            }
        }
        if self.anonymous {
            st.in_flight_creates = st.in_flight_creates.saturating_sub(1);
            self.anonymous = false;
        }
        self.armed = false;
    }
}

/// Manages all live ACP sessions owned by the daemon.
pub struct AcpManager {
    state: Mutex<AcpManagerState>,
    next_perm_id: AtomicU64,
    next_res_id: AtomicU64,
    next_gen: AtomicU64,
}

impl Default for AcpManager {
    fn default() -> Self {
        Self::new()
    }
}

impl AcpManager {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(AcpManagerState::default()),
            next_perm_id: AtomicU64::new(1),
            next_res_id: AtomicU64::new(1),
            next_gen: AtomicU64::new(1),
        }
    }

    pub fn has_session(&self, pane: PaneId) -> bool {
        let st = self.state.lock();
        st.sessions.contains_key(&pane) || st.handoff.contains_key(&pane)
    }

    fn next_reservation_id(&self) -> u64 {
        self.next_res_id.fetch_add(1, Ordering::Relaxed)
    }

    fn next_stream_gen(&self) -> u64 {
        self.next_gen.fetch_add(1, Ordering::Relaxed)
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

    pub fn notice_for_pane(&self, pane: PaneId) -> Option<AcpStateNotice> {
        let session = self.get(pane)?;
        Some(session.snapshot_notice())
    }

    pub fn notice_for_session(&self, pane: PaneId, session_id: &str) -> Option<AcpStateNotice> {
        self.notice_for_session_with(pane, session_id, || {})
    }

    fn notice_for_session_with(
        &self,
        pane: PaneId,
        session_id: &str,
        after_snapshot: impl FnOnce(),
    ) -> Option<AcpStateNotice> {
        let session = self.get(pane)?;
        let (notice, revision) = {
            let st = session.state.lock();
            if st.session_id.as_deref() != Some(session_id) {
                return None;
            }
            (st.to_notice(pane), st.rewind_revision)
        };
        after_snapshot();

        // Identity linearizes at the manager's Arc check. Bracket it with session
        // reads so even a rewind back to the same ID invalidates the snapshot.
        // Never hold the manager and session locks together.
        if !self.is_current(&session) {
            return None;
        }
        let valid = {
            let st = session.state.lock();
            st.session_id.as_deref() == Some(session_id) && st.rewind_revision == revision
        };
        valid.then_some(notice)
    }

    pub fn active_notices(&self) -> Vec<AcpStateNotice> {
        let sessions: Vec<Arc<AcpSession>> = self.state.lock().sessions.values().cloned().collect();
        sessions.into_iter().map(|s| s.snapshot_notice()).collect()
    }

    pub fn start(
        &self,
        daemon: &Arc<Daemon>,
        req: AcpStartRequest,
    ) -> Result<AcpStartResponse, String> {
        if req.agent.trim().is_empty() {
            return Err("missing agent id".into());
        }
        validate_start_request(&req)?;
        let reservation = match req.pane {
            Some(id) => StartReservation::acquire_existing(self, id)?,
            None => StartReservation::acquire_new(self)?,
        };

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
        self.start_with_reservation(daemon, req, agent, cwd, cmd, reservation)
    }

    #[cfg(test)]
    pub(crate) fn start_with_command(
        &self,
        daemon: &Arc<Daemon>,
        req: AcpStartRequest,
        agent: thurm_acp::AgentInfo,
        cwd: PathBuf,
        cmd: std::process::Command,
    ) -> Result<AcpStartResponse, String> {
        validate_start_request(&req)?;
        let reservation = match req.pane {
            Some(id) => StartReservation::acquire_existing(self, id)?,
            None => StartReservation::acquire_new(self)?,
        };
        self.start_with_reservation(daemon, req, agent, cwd, cmd, reservation)
    }

    fn start_with_reservation(
        &self,
        daemon: &Arc<Daemon>,
        req: AcpStartRequest,
        agent: thurm_acp::AgentInfo,
        cwd: PathBuf,
        cmd: std::process::Command,
        mut reservation: StartReservation<'_>,
    ) -> Result<AcpStartResponse, String> {
        // Fail before allocating a pane or spawning a process. The reservation drops on error.
        let turn_scope = new_turn_scope()?;
        // Ensure we have a pane to attach the ACP session to.
        let created_pane = req.pane.is_none();
        let pane_id = match req.pane {
            Some(id) => {
                if daemon.pane(id).is_none() {
                    return Err(format!("pane {id} not found"));
                }
                id
            }
            None => {
                let id = daemon
                    .create_pane(
                        CreatePane {
                            cwd: Some(cwd.to_string_lossy().into_owned()),
                            command: Some(vec![
                                "/bin/sh".into(),
                                "-c".into(),
                                "exec cat >/dev/null".into(),
                            ]),
                            ..CreatePane::default()
                        },
                        None,
                    )
                    .map_err(|e| format!("failed to create ACP pane: {e}"))?;
                if let Err(err) = reservation.bind_pane(id) {
                    let _ = daemon.close_pane(id);
                    return Err(err);
                }
                id
            }
        };
        let cleanup_created_pane = || {
            if created_pane {
                let _ = daemon.close_pane(pane_id);
            }
        };
        let Some(pane_arc) = daemon.pane(pane_id) else {
            cleanup_created_pane();
            return Err(format!("pane {pane_id} not found"));
        };
        let pane_ref = Arc::downgrade(&pane_arc);

        // Spawn and initialize the new session BEFORE replacing any existing session on this pane.
        let client = match AcpClient::spawn_with(cmd, crate::pty::spawn_locked) {
            Ok(c) => Arc::new(c),
            Err(e) => {
                cleanup_created_pane();
                return Err(e.to_string());
            }
        };
        let session = Arc::new(AcpSession::new(
            pane_id,
            pane_ref,
            self.next_stream_gen(),
            turn_scope,
            agent.id.clone(),
            agent.name.clone(),
            cwd,
            agent.supports_message_cut,
            Arc::clone(&client),
        ));

        // Start reader thread (fallible spawn).
        let (ready_tx, ready_rx) = crossbeam_channel::bounded::<Result<StagedStartup, String>>(1);
        let (go_tx, go_rx) = crossbeam_channel::bounded::<bool>(1);
        let initial_prompt = req.prompt.clone();
        let start_mode = StartMode::from_req(&req);
        {
            let d = Arc::clone(daemon);
            let s = Arc::clone(&session);
            let spawned = std::thread::Builder::new()
                .name(format!("acp-pane-{pane_id}"))
                .spawn(move || {
                    run_session_loop(d, s, start_mode, initial_prompt, Some(ready_tx), Some(go_rx));
                });
            if let Err(err) = spawned {
                session.stop();
                cleanup_created_pane();
                return Err(format!("failed to start ACP event thread: {err}"));
            }
        }

        // Send initialize outside locks.
        if let Err(err) = client.initialize("thurm", env!("CARGO_PKG_VERSION")) {
            session.stop();
            drop(go_tx);
            cleanup_created_pane();
            return Err(format!("ACP initialize failed: {err}"));
        }

        let startup = match ready_rx.recv_timeout(INIT_TIMEOUT) {
            Ok(Ok(startup)) => startup,
            Ok(Err(err)) => {
                session.stop();
                drop(go_tx);
                cleanup_created_pane();
                return Err(err);
            }
            Err(_) => {
                session.stop();
                drop(go_tx);
                cleanup_created_pane();
                return Err("ACP session timed out while initializing".into());
            }
        };
        let session_id = startup.session_id;

        // Two-phase per-pane handoff: remove any previous session while holding the start
        // reservation so client operations (`steer`, `rewind`, `cancel`, `start`) cannot touch
        // the replacement before `old.stop()`, stream reset, staged replay, and notice complete.
        let old_session = match reservation.begin_handoff(pane_id) {
            Ok(old) => old,
            Err(err) => {
                session.stop();
                drop(go_tx);
                cleanup_created_pane();
                return Err(err);
            }
        };

        if let Some(old) = old_session {
            let old_notice = old.session.closed_notice();
            let old_pane = old.session.resolve_pane(daemon);
            let old_gen = old.session.stream_gen;
            old.stop();
            if let Some(p) = old_pane {
                daemon.mark_acp_stream_closed(&p, old_gen);
            }
            broadcast_acp_notice(daemon, &old_notice);
        }

        if !reservation.is_valid(pane_id) {
            session.stop();
            drop(go_tx);
            cleanup_created_pane();
            return Err("ACP pane closed while starting".into());
        }

        let initial_status = if session.state.lock().turn_active {
            AgentStatus::Working
        } else {
            AgentStatus::Idle
        };
        reset_pane_stream(daemon, &session, session_id.as_deref());
        // Publish staged `session/load` history before committing `session` into `sessions`
        // so client prompt/steer/rewind requests cannot precede replayed history.
        emit_staged_replay_with_notice(daemon, &session, startup.replay, startup.truncated, false);
        update_pane_agent(
            daemon,
            &session,
            initial_status,
            session_id.as_deref(),
            None,
        );

        if let Err(err) = reservation.commit(pane_id, Arc::clone(&session)) {
            if let Some(p) = session.resolve_pane(daemon) {
                daemon.mark_acp_stream_closed(&p, session.stream_gen);
            }
            session.stop();
            drop(go_tx);
            cleanup_created_pane();
            return Err(err);
        }

        let notice = session.snapshot_notice();
        broadcast_acp_notice(daemon, &notice);

        // Allow the event loop to send the initial prompt (if any) strictly after commit.
        let _ = go_tx.send(true);

        Ok(AcpStartResponse {
            pane: pane_id,
            agent: agent.id,
            session_id,
            supports_steering: notice.supports_steering,
            supports_fork: notice.supports_fork,
            supports_message_cut: notice.supports_message_cut,
        })
    }

    #[cfg(test)]
    fn steer(
        &self,
        daemon: &Arc<Daemon>,
        req: AcpSteerRequest,
    ) -> Result<AcpSteerResponse, String> {
        self.submit_steer(daemon, req)?.finish()
    }

    /// Claim the lane and write the RPC in connection order. Only a guarded
    /// steer can leave a pending acknowledgement for a worker.
    pub(crate) fn submit_steer(
        &self,
        daemon: &Arc<Daemon>,
        req: AcpSteerRequest,
    ) -> Result<SteerSubmission, String> {
        let prompt_text = format_steer_prompt(&req.text, &req.attachments)?;
        let delivery = match req.delivery.as_deref() {
            None | Some("interrupt") => Delivery::Interrupt,
            Some("follow_up") => Delivery::FollowUp,
            Some(other) => return Err(format!("unknown delivery mode {other:?}")),
        };
        let session = self
            .get(req.pane)
            .ok_or_else(|| format!("pane {} has no active ACP session", req.pane))?;

        let status_guard = session.status_lock.lock();
        let mut steer_ack = None;
        let (lane, action, queue_count, notice, prev_stopping, queued_interrupt) = {
            let mut st = session.state.lock();
            if st.rewinding {
                return Err("ACP rewind is in progress; wait for it to finish".into());
            }
            // Revalidate under the same locks that claim the lane.
            let lane = st.delivery_lane(delivery, req.expected_turn_id.as_deref())?;
            let prev_stopping = st.stopping;
            let mut queued_interrupt = false;
            let action = match lane {
                Lane::Prompt => {
                    let sid = st.session_id.clone();
                    st.turn_active = true;
                    st.turn_epoch = st.turn_epoch.wrapping_add(1);
                    st.stopping = false;
                    SendAction::Prompt {
                        sid,
                        text: prompt_text,
                    }
                }
                Lane::Steer => {
                    let reserved = usize::from(st.pending_steer.is_some());
                    if st.queue.len() + reserved >= MAX_QUEUE_LEN {
                        return Err(format!("ACP prompt queue is full (max {MAX_QUEUE_LEN})"));
                    }
                    let sid = st.session_id.clone();
                    st.pending_steer = Some(if req.expected_turn_id.is_some() {
                        // Reserve before committing state or sending anything. Legacy
                        // submissions and cancel-and-run-next never depend on this pool.
                        let permit = daemon.wait_pool.try_reserve().map_err(|e| e.to_string())?;
                        let (ack, rx) = crossbeam_channel::bounded(1);
                        steer_ack = Some((permit, rx));
                        InFlightSteer::Guarded {
                            text: prompt_text.clone(),
                            ack,
                        }
                    } else {
                        InFlightSteer::Legacy(PendingSteer {
                            prompt: QueuedPrompt {
                                text: prompt_text.clone(),
                                delivery,
                            },
                            before: thurm_acp::ext::ahead_count(&st.queue),
                        })
                    });
                    SendAction::Steer {
                        sid,
                        text: prompt_text,
                    }
                }
                Lane::Interrupt => {
                    let reserved = usize::from(st.pending_steer.is_some());
                    if st.queue.len() + reserved >= MAX_QUEUE_LEN {
                        return Err(format!("ACP prompt queue is full (max {MAX_QUEUE_LEN})"));
                    }
                    let sid = st.session_id.clone();
                    st.stopping = true;
                    enqueue_prompt(
                        &mut st.queue,
                        QueuedPrompt {
                            text: prompt_text.clone(),
                            delivery: Delivery::Interrupt,
                        },
                    );
                    queued_interrupt = true;
                    SendAction::Cancel {
                        sid,
                        text: prompt_text,
                    }
                }
                Lane::Queue => {
                    let reserved = usize::from(st.pending_steer.is_some());
                    if st.queue.len() + reserved >= MAX_QUEUE_LEN {
                        return Err(format!("ACP prompt queue is full (max {MAX_QUEUE_LEN})"));
                    }
                    enqueue_prompt(
                        &mut st.queue,
                        QueuedPrompt {
                            text: prompt_text,
                            delivery,
                        },
                    );
                    SendAction::None
                }
            };
            (
                lane,
                action,
                st.queue.len(),
                st.to_notice(req.pane),
                prev_stopping,
                queued_interrupt,
            )
        };

        // Publish state transition notice BEFORE sending RPCs so a fast completion notice
        // cannot overtake the prompt-start notice.
        broadcast_acp_notice(daemon, &notice);

        // Perform all RPC writes strictly outside session state lock.
        match action {
            SendAction::Prompt {
                sid: Some(sid),
                text,
            } => {
                if let Some(seq) = push_stream_item(
                    daemon,
                    &session,
                    AgentItemKind::User { text: text.clone() },
                    Some(now_ms()),
                ) {
                    session.state.lock().last_user_seq = Some(seq);
                }
                update_pane_agent(
                    daemon,
                    &session,
                    AgentStatus::Working,
                    Some(&sid),
                    None,
                );
                if let Err(err) = session.client.session_prompt(&sid, &text) {
                    let notice = {
                        let mut st = session.state.lock();
                        st.turn_active = false;
                        st.to_notice(req.pane)
                    };
                    update_pane_agent(
                        daemon,
                        &session,
                        AgentStatus::Error,
                        Some(&sid),
                        None,
                    );
                    broadcast_acp_notice(daemon, &notice);
                    return Err(format!("ACP prompt failed: {err}"));
                }
            }
            SendAction::Steer {
                sid: Some(sid),
                text,
            } => {
                if let Err(err) = session.client.session_steer(&sid, &text) {
                    let can_requeue = matches!(err, RpcTransportError::QueueFull);
                    let (requeued, queue_count, notice) = {
                        let mut st = session.state.lock();
                        let mut requeued = false;
                        if let Some(InFlightSteer::Legacy(p)) = st.pending_steer.take()
                            && can_requeue
                            && st.queue.len() < MAX_QUEUE_LEN
                        {
                            p.requeue(&mut st.queue);
                            requeued = true;
                        }
                        (requeued, st.queue.len(), st.to_notice(req.pane))
                    };
                    broadcast_acp_notice(daemon, &notice);
                    if requeued {
                        return Ok(SteerSubmission::Ready(AcpSteerResponse {
                            lane: "queue".into(),
                            queue_count,
                        }));
                    }
                    return Err(format!("ACP steer failed: {err}"));
                }
            }
            SendAction::Cancel {
                sid: Some(sid),
                text,
            } => {
                if let Err(err) = session.client.session_cancel(&sid) {
                    let notice = {
                        let mut st = session.state.lock();
                        st.stopping = prev_stopping;
                        if queued_interrupt
                            && let Some(pos) = st.queue.iter().rposition(|q| {
                                q.delivery == Delivery::Interrupt && q.text == text
                            })
                        {
                            st.queue.remove(pos);
                        }
                        st.to_notice(req.pane)
                    };
                    broadcast_acp_notice(daemon, &notice);
                    return Err(format!("ACP cancel failed: {err}"));
                }
            }
            _ => {}
        }

        drop(status_guard);
        let lane_name = match lane {
            Lane::Steer => "steer",
            Lane::Interrupt => "interrupt",
            Lane::Queue => "queue",
            Lane::Prompt => "prompt",
        };
        let response = AcpSteerResponse {
            lane: lane_name.into(),
            queue_count,
        };
        Ok(match steer_ack {
            Some((permit, rx)) => SteerSubmission::Waiting(permit, SteerAck { rx, response }),
            None => SteerSubmission::Ready(response),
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
        let (rpc_id, outcome) = {
            let mut st = session.state.lock();
            let Some(active) = st.pending_permissions.front() else {
                return Err("no active ACP permission request".into());
            };
            if active.prompt_id != req.prompt_id {
                return Err("permission prompt id is stale".into());
            }
            if st.in_flight_permission_id == Some(req.prompt_id) {
                return Err("permission answer is already being sent".into());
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
            st.in_flight_permission_id = Some(req.prompt_id);
            (rpc_id, outcome)
        };

        struct InFlightPermGuard<'a> {
            session: &'a AcpSession,
            prompt_id: u64,
            armed: bool,
        }
        impl Drop for InFlightPermGuard<'_> {
            fn drop(&mut self) {
                if self.armed {
                    let mut st = self.session.state.lock();
                    if st.in_flight_permission_id == Some(self.prompt_id) {
                        st.in_flight_permission_id = None;
                    }
                }
            }
        }
        let mut perm_guard = InFlightPermGuard {
            session: &session,
            prompt_id: req.prompt_id,
            armed: true,
        };

        // Keep the prompt in `pending_permissions` until the transport write succeeds so failed
        // sends stay retryable.
        session
            .client
            .answer_permission(rpc_id, outcome)
            .map_err(|e| format!("failed to answer ACP permission: {e}"))?;

        enum AnswerStatusAction {
            Next {
                prompt_id: u64,
                title: String,
                request: Option<String>,
                sid: Option<String>,
            },
            Working(Option<String>),
            None,
        }
        let (action, notice) = {
            let _status_guard = session.status_lock.lock();
            let (action, notice) = {
                let mut st = session.state.lock();
                if st.in_flight_permission_id == Some(req.prompt_id) {
                    st.in_flight_permission_id = None;
                }
                perm_guard.armed = false;
                let answered = if st
                    .pending_permissions
                    .front()
                    .is_some_and(|p| p.prompt_id == req.prompt_id)
                {
                    st.pending_permissions.pop_front()
                } else {
                    None
                };
                let sid = st.session_id.clone();
                let action = if let Some(next) = st.pending_permissions.front() {
                    AnswerStatusAction::Next {
                        prompt_id: next.prompt_id,
                        title: next.title.clone(),
                        request: next.request_text.clone(),
                        sid,
                    }
                } else if answered.is_some_and(|a| st.turn_active && st.turn_epoch == a.turn_epoch)
                {
                    AnswerStatusAction::Working(sid)
                } else {
                    AnswerStatusAction::None
                };
                (action, st.to_notice(req.pane))
            };
            match &action {
                AnswerStatusAction::Next {
                    prompt_id, sid, ..
                } => {
                    update_pane_agent(
                        daemon,
                        &session,
                        AgentStatus::NeedsInput,
                        sid.as_deref(),
                        Some(*prompt_id),
                    );
                }
                AnswerStatusAction::Working(sid) => {
                    update_pane_agent(
                        daemon,
                        &session,
                        AgentStatus::Working,
                        sid.as_deref(),
                        None,
                    );
                }
                AnswerStatusAction::None => {}
            }
            (action, notice)
        };

        if let AnswerStatusAction::Next {
            prompt_id,
            title,
            request,
            ..
        } = action
        {
            daemon.broadcast_acp_permission_prompt(
                req.pane,
                session.agent_name.clone(),
                title,
                prompt_id,
                request,
            );
        }
        broadcast_acp_notice(daemon, &notice);
        Ok(())
    }

    pub fn rewind(
        &self,
        _daemon: &Arc<Daemon>,
        req: AcpRewindRequest,
    ) -> Result<AcpStateNotice, String> {
        let session = self
            .get(req.pane)
            .ok_or_else(|| format!("pane {} has no active ACP session", req.pane))?;
        let sid = {
            let mut st = session.state.lock();
            if !st.supports_fork {
                return Err("this ACP agent does not support fork/rewind".into());
            }
            if !st.supports_message_cut {
                return Err("this ACP agent does not support message-cut rewind".into());
            }
            if st.turn_active || st.pending_steer.is_some() || st.stopping {
                return Err(
                    "cannot rewind while a turn is active; cancel or wait for it to finish".into(),
                );
            }
            if st.rewinding {
                return Err("ACP rewind is already in progress".into());
            }
            let sid = st
                .session_id
                .clone()
                .ok_or_else(|| "ACP session is not initialized yet".to_owned())?;
            st.rewinding = true;
            sid
        };
        struct RewindGuard<'a> {
            session: &'a AcpSession,
        }
        impl Drop for RewindGuard<'_> {
            fn drop(&mut self) {
                self.session.state.lock().rewinding = false;
            }
        }
        let _rewind_guard = RewindGuard { session: &session };

        let (tx, rx) = crossbeam_channel::bounded::<Result<String, String>>(1);
        let req_id = session.client.reserve_request_id();
        session.state.lock().pending_forks.insert(
            req_id,
            ForkWaiter {
                tx,
                rewind_message_id: Some(req.message_id.clone()),
                state: ForkWaiterState::Pending,
            },
        );
        if let Err(e) = session.client.session_fork_with_id(
            req_id,
            &sid,
            &session.cwd,
            Some((&req.message_id, req.fingerprint.as_deref(), req.occurrence)),
        ) {
            session.state.lock().pending_forks.remove(&req_id);
            return Err(format!("ACP rewind failed: {e}"));
        }

        // Branch switch, stream reset, and notice broadcast happen on the event thread before
        // it consumes the next event, so new-branch updates cannot race ahead of the reset.
        match wait_for_rewind_result(&session, req_id, &rx, INIT_TIMEOUT) {
            Ok(_) => Ok(session.snapshot_notice()),
            Err(err) => Err(err),
        }
    }

    pub fn fork(
        &self,
        _daemon: &Arc<Daemon>,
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
        let (tx, rx) = crossbeam_channel::bounded::<Result<String, String>>(1);
        let req_id = session.client.reserve_request_id();
        session.state.lock().pending_forks.insert(
            req_id,
            ForkWaiter {
                tx,
                rewind_message_id: None,
                state: ForkWaiterState::Pending,
            },
        );
        if let Err(e) = session
            .client
            .session_fork_with_id(req_id, &sid, &session.cwd, cut)
        {
            session.state.lock().pending_forks.remove(&req_id);
            return Err(format!("ACP fork failed: {e}"));
        }

        let forked_sid = match rx.recv_timeout(INIT_TIMEOUT) {
            Ok(Ok(new_sid)) => new_sid,
            Ok(Err(err)) => return Err(format!("ACP fork failed: {err}")),
            Err(_) => {
                session.state.lock().pending_forks.remove(&req_id);
                return Err("ACP fork timed out waiting for agent response".into());
            }
        };
        Ok(AcpStartResponse {
            pane: req.pane,
            agent: session.agent_id.clone(),
            session_id: Some(forked_sid),
            supports_steering,
            supports_fork,
            supports_message_cut,
        })
    }

    pub fn cancel(
        &self,
        daemon: &Arc<Daemon>,
        pane: PaneId,
        clear_queue: bool,
    ) -> Result<(), String> {
        let session = self
            .get(pane)
            .ok_or_else(|| format!("pane {pane} has no active ACP session"))?;
        // Serialize outbound cancel + queue clear against prompt dispatch and PromptCompleted
        // so follow-ups claimed during drain never go out after session/cancel and stopping
        // notices cannot overtake a fast PromptCompleted notice.
        let _status_guard = session.status_lock.lock();
        let notice = {
            let mut st = session.state.lock();
            let should_send_cancel = st.turn_active || st.pending_steer.is_some();
            if should_send_cancel && let Some(sid) = st.session_id.as_deref() {
                session
                    .client
                    .session_cancel(sid)
                    .map_err(|e| format!("ACP cancel failed: {e}"))?;
            }
            let mut changed = false;
            if st.turn_active && !st.stopping {
                st.stopping = true;
                changed = true;
            }
            if clear_queue {
                if !st.queue.is_empty() {
                    st.queue.clear();
                    changed = true;
                }
                if let Some(InFlightSteer::Legacy(p)) = &mut st.pending_steer {
                    st.pending_steer =
                        Some(InFlightSteer::Cancelled(std::mem::take(&mut p.prompt.text)));
                }
            }
            changed.then(|| st.to_notice(pane))
        };
        if let Some(notice) = notice {
            broadcast_acp_notice(daemon, &notice);
        }
        Ok(())
    }

    #[allow(dead_code)]
    pub fn close_pane(&self, pane: PaneId) {
        let retiring = {
            let mut st = self.state.lock();
            st.sessions.remove(&pane).map(|session| {
                st.retiring += 1;
                RetiringSession {
                    manager: self,
                    session,
                }
            })
        };
        let Some(retiring) = retiring else {
            return;
        };
        retiring.stop();
    }

    pub fn close_pane_and_notify(&self, daemon: &Daemon, pane: PaneId) {
        let retiring = {
            let mut st = self.state.lock();
            st.starting.remove(&pane);
            st.handoff.remove(&pane);
            st.sessions.remove(&pane).map(|session| {
                st.retiring += 1;
                RetiringSession {
                    manager: self,
                    session,
                }
            })
        };
        let Some(retiring) = retiring else {
            return;
        };
        let notice = retiring.session.closed_notice();
        let pane_opt = retiring.session.resolve_pane(daemon);
        let stream_gen = retiring.session.stream_gen;
        let agent_id = retiring.session.agent_id.clone();
        retiring.stop();
        if let Some(p) = pane_opt {
            daemon.mark_acp_stream_closed(&p, stream_gen);
            daemon.clear_acp_pane_agent(&p, &agent_id);
        }
        daemon.broadcast_acp_notice(&notice);
    }

    pub fn shutdown(&self) {
        let drained: Vec<RetiringSession<'_>> = {
            let mut st = self.state.lock();
            st.closing = true;
            st.starting.clear();
            st.handoff.clear();
            let sessions: Vec<_> = st.sessions.drain().map(|(_, s)| s).collect();
            st.retiring += sessions.len();
            sessions
                .into_iter()
                .map(|session| RetiringSession {
                    manager: self,
                    session,
                })
                .collect()
        };
        for retiring in drained {
            retiring.stop();
        }
    }

    #[allow(dead_code)]
    pub fn close_all(&self) {
        let drained: Vec<RetiringSession<'_>> = {
            let mut st = self.state.lock();
            let sessions: Vec<_> = st.sessions.drain().map(|(_, s)| s).collect();
            st.retiring += sessions.len();
            sessions
                .into_iter()
                .map(|session| RetiringSession {
                    manager: self,
                    session,
                })
                .collect()
        };
        for retiring in drained {
            retiring.stop();
        }
    }

    fn is_current(&self, session: &Arc<AcpSession>) -> bool {
        self.state
            .lock()
            .sessions
            .get(&session.pane)
            .is_some_and(|existing| Arc::ptr_eq(existing, session))
    }

    fn with_current_session(&self, session: &Arc<AcpSession>, f: impl FnOnce() -> bool) -> bool {
        let st = self.state.lock();
        if !st
            .sessions
            .get(&session.pane)
            .is_some_and(|existing| Arc::ptr_eq(existing, session))
        {
            return false;
        }
        f()
    }

    fn remove_if_same(&self, session: &Arc<AcpSession>) -> bool {
        let mut st = self.state.lock();
        if let Some(existing) = st.sessions.get(&session.pane)
            && Arc::ptr_eq(existing, session)
        {
            st.sessions.remove(&session.pane);
            return true;
        }
        false
    }

    fn get(&self, pane: PaneId) -> Option<Arc<AcpSession>> {
        self.state.lock().sessions.get(&pane).cloned()
    }

    fn next_permission_id(&self) -> u64 {
        self.next_perm_id.fetch_add(1, Ordering::Relaxed)
    }
}

fn validate_start_request(req: &AcpStartRequest) -> Result<(), String> {
    if req.continue_last {
        return Err("continue_last is not supported for ACP start yet".into());
    }
    if req.fork && req.resume.as_deref().is_none_or(str::is_empty) {
        return Err("fork requires a resume session id".into());
    }
    if req.model.as_deref().is_some_and(|s| !s.is_empty()) {
        return Err("model override is not supported for ACP start yet".into());
    }
    if req.effort.as_deref().is_some_and(|s| !s.is_empty()) {
        return Err("effort override is not supported for ACP start yet".into());
    }
    if req.mode.as_deref().is_some_and(|s| !s.is_empty()) {
        return Err("mode override is not supported for ACP start yet".into());
    }
    if !req.add_dirs.is_empty() {
        return Err("add_dirs is not supported for ACP start yet".into());
    }
    if req.prompt.as_deref().is_some_and(|p| p.len() > MAX_PROMPT_BYTES) {
        return Err(format!(
            "prompt text exceeds maximum size ({MAX_PROMPT_BYTES} bytes)"
        ));
    }
    Ok(())
}

pub(crate) enum SteerSubmission {
    Ready(AcpSteerResponse),
    Waiting(crate::worker_pool::PoolPermit, SteerAck),
}

impl SteerSubmission {
    pub(crate) fn finish(self) -> Result<AcpSteerResponse, String> {
        match self {
            Self::Ready(response) => Ok(response),
            Self::Waiting(_permit, ack) => ack.wait(),
        }
    }
}

pub(crate) struct SteerAck {
    rx: crossbeam_channel::Receiver<bool>,
    response: AcpSteerResponse,
}

impl SteerAck {
    // Both clients recognize this as uncertain delivery and suppress automatic retry.
    pub(crate) const UNCONFIRMED: &str = "The host did not answer in time";

    pub(crate) fn wait(self) -> Result<AcpSteerResponse, String> {
        match self.rx.recv_timeout(STEER_ACK_TIMEOUT) {
            Ok(true) => Ok(self.response),
            Ok(false) => Err("ACP agent rejected the steer. Review your draft.".into()),
            Err(_) => Err(Self::UNCONFIRMED.into()),
        }
    }
}

enum SendAction {
    None,
    Prompt { sid: Option<String>, text: String },
    Steer { sid: Option<String>, text: String },
    Cancel { sid: Option<String>, text: String },
}

fn format_steer_prompt(text: &str, attachments: &[String]) -> Result<String, String> {
    if text.len() > MAX_PROMPT_BYTES {
        return Err(format!(
            "prompt text exceeds maximum size ({MAX_PROMPT_BYTES} bytes)"
        ));
    }
    if attachments.len() > MAX_ATTACHMENTS {
        return Err(format!(
            "too many attachments (max {MAX_ATTACHMENTS})"
        ));
    }
    let mut clean_attachments = Vec::with_capacity(attachments.len());
    for raw in attachments {
        if raw.trim().is_empty() {
            continue;
        }
        if raw.len() > MAX_ATTACHMENT_BYTES {
            return Err(format!(
                "attachment path exceeds maximum size ({MAX_ATTACHMENT_BYTES} bytes)"
            ));
        }
        if raw.contains('\0') {
            return Err("attachment path must not contain NUL bytes".into());
        }
        clean_attachments.push(raw.as_str());
    }
    let trimmed_text = text.trim();
    if trimmed_text.is_empty() && clean_attachments.is_empty() {
        return Err("prompt text must not be empty".into());
    }
    let combined = if clean_attachments.is_empty() {
        trimmed_text.to_owned()
    } else if trimmed_text.is_empty() {
        format!("Attachments:\n{}", clean_attachments.join("\n"))
    } else {
        format!(
            "{trimmed_text}\n\nAttachments:\n{}",
            clean_attachments.join("\n")
        )
    };
    if combined.len() > MAX_PROMPT_BYTES {
        return Err(format!(
            "prompt text exceeds maximum size ({MAX_PROMPT_BYTES} bytes)"
        ));
    }
    Ok(combined)
}

enum StartMode {
    New,
    Resume(String),
    Fork(String),
}

impl StartMode {
    fn from_req(req: &AcpStartRequest) -> Self {
        match (req.resume.as_deref().filter(|s| !s.is_empty()), req.fork) {
            (Some(id), true) => Self::Fork(id.to_owned()),
            (Some(id), false) => Self::Resume(id.to_owned()),
            (None, _) => Self::New,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ForkWaiterState {
    Pending,
    Claimed,
}

struct ForkWaiter {
    tx: crossbeam_channel::Sender<Result<String, String>>,
    rewind_message_id: Option<String>,
    state: ForkWaiterState,
}

struct StagedReplayItem {
    kind: AgentItemKind,
    rewind_message_id: Option<String>,
    bytes: usize,
}

struct StagedStartup {
    session_id: Option<String>,
    replay: Vec<StagedReplayItem>,
    truncated: bool,
}

struct ActivePermission {
    prompt_id: u64,
    rpc_id: Value,
    title: String,
    request_text: Option<String>,
    options: Vec<PermissionOption>,
    turn_epoch: u64,
}

struct AcpSession {
    pane: PaneId,
    pane_ref: Weak<Pane>,
    stream_gen: u64,
    agent_id: String,
    agent_name: String,
    cwd: PathBuf,
    client: Arc<AcpClient>,
    stopped: AtomicBool,
    status_lock: Mutex<()>,
    state: Mutex<AcpSessionState>,
}

impl AcpSession {
    #[allow(clippy::too_many_arguments)]
    fn new(
        pane: PaneId,
        pane_ref: Weak<Pane>,
        stream_gen: u64,
        turn_scope: String,
        agent_id: String,
        agent_name: String,
        cwd: PathBuf,
        supports_message_cut: bool,
        client: Arc<AcpClient>,
    ) -> Self {
        Self {
            pane,
            pane_ref,
            stream_gen,
            agent_id: agent_id.clone(),
            agent_name,
            cwd,
            client,
            stopped: AtomicBool::new(false),
            status_lock: Mutex::new(()),
            state: Mutex::new(AcpSessionState {
                agent_id,
                session_id: None,
                rewind_revision: 0,
                turn_scope,
                supports_steering: false,
                supports_fork: false,
                supports_message_cut,
                turn_active: false,
                turn_epoch: 0,
                stopping: false,
                rewinding: false,
                pending_steer: None,
                queue: Vec::new(),
                pending_permissions: VecDeque::new(),
                in_flight_permission_id: None,
                pending_forks: HashMap::new(),
                subagents: HashMap::new(),
                rewindable_message_ids: Vec::new(),
                rewind_targets: Vec::new(),
                last_user_seq: None,
                tool_meta: HashMap::new(),
                tool_meta_order: VecDeque::new(),
                assistant_buf: String::new(),
                thinking_buf: String::new(),
                staging_load_history: false,
                staged_user_buf: String::new(),
                staged_user_message_id: StagedUserMessageId::None,
                staged_replay: VecDeque::new(),
                staged_replay_bytes: 0,
                staged_replay_truncated: false,
            }),
        }
    }

    fn resolve_pane(&self, daemon: &Daemon) -> Option<Arc<Pane>> {
        self.pane_ref.upgrade().or_else(|| daemon.pane(self.pane))
    }

    fn snapshot_notice(&self) -> AcpStateNotice {
        self.state.lock().to_notice(self.pane)
    }

    fn closed_notice(&self) -> AcpStateNotice {
        let mut notice = self.state.lock().to_notice(self.pane);
        notice.closed = true;
        notice.turn_active = false;
        notice.turn_id = None;
        notice.stopping = false;
        notice.pending_permission_id = None;
        notice.pending_permission_title = None;
        notice.pending_permission_request = None;
        notice.permission_options.clear();
        notice
    }

    fn stop(&self) {
        self.stopped.store(true, Ordering::Release);
        let (sid, perms, forks) = {
            let mut st = self.state.lock();
            st.turn_active = false;
            st.stopping = false;
            st.pending_steer = None;
            let perms: Vec<Value> = st
                .pending_permissions
                .drain(..)
                .map(|p| p.rpc_id)
                .collect();
            let forks: Vec<_> = st.pending_forks.drain().map(|(_, w)| w.tx).collect();
            (st.session_id.clone(), perms, forks)
        };
        for tx in forks {
            let _ = tx.send(Err("ACP session closed".into()));
        }
        for rpc_id in perms {
            let _ = self
                .client
                .answer_permission(rpc_id, PermissionOutcome::Cancelled);
        }
        if let Some(sid) = sid {
            let _ = self.client.session_close(&sid);
        }
        let _ = self.client.close();
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum StagedUserMessageId {
    None,
    Valid(String),
    Unusable,
}

impl StagedUserMessageId {
    fn as_deref(&self) -> Option<&str> {
        match self {
            Self::Valid(id) => Some(id.as_str()),
            Self::None | Self::Unusable => None,
        }
    }

    fn take(&mut self) -> Option<String> {
        match std::mem::replace(self, Self::None) {
            Self::Valid(id) => Some(id),
            Self::None | Self::Unusable => None,
        }
    }
}

/// Only legacy callers authorize retrying a rejected steer as a new prompt.
/// Keep that decision attached to the pending request even after an ACK timeout.
enum InFlightSteer {
    Legacy(PendingSteer),
    Cancelled(String),
    Guarded {
        text: String,
        ack: crossbeam_channel::Sender<bool>,
    },
}

struct AcpSessionState {
    agent_id: String,
    session_id: Option<String>,
    rewind_revision: u64,
    turn_scope: String,
    supports_steering: bool,
    supports_fork: bool,
    supports_message_cut: bool,
    turn_active: bool,
    turn_epoch: u64,
    stopping: bool,
    rewinding: bool,
    pending_steer: Option<InFlightSteer>,
    queue: Vec<QueuedPrompt>,
    pending_permissions: VecDeque<ActivePermission>,
    in_flight_permission_id: Option<u64>,
    pending_forks: HashMap<u64, ForkWaiter>,
    subagents: HashMap<String, AcpSubagentInfo>,
    rewindable_message_ids: Vec<String>,
    rewind_targets: Vec<AcpRewindTarget>,
    last_user_seq: Option<u64>,
    tool_meta: HashMap<String, (String, String)>,
    tool_meta_order: VecDeque<String>,
    assistant_buf: String,
    thinking_buf: String,
    staging_load_history: bool,
    staged_user_buf: String,
    staged_user_message_id: StagedUserMessageId,
    staged_replay: VecDeque<StagedReplayItem>,
    staged_replay_bytes: usize,
    staged_replay_truncated: bool,
}

impl AcpSessionState {
    fn turn_id(&self) -> Option<String> {
        self.turn_active
            .then(|| format!("{}-{:x}", self.turn_scope, self.turn_epoch))
    }

    fn delivery_lane(&self, delivery: Delivery, expected: Option<&str>) -> Result<Lane, String> {
        let lane = self.gate().lane(delivery);
        // A late interrupt must never become a fresh prompt or a queued cancellation.
        if let Some(expected) = expected {
            if delivery != Delivery::Interrupt {
                return Err("ACP turn IDs apply only to interrupt delivery.".into());
            }
            if self.turn_id().as_deref() != Some(expected) {
                return Err("ACP turn changed. Review your draft before sending again.".into());
            }
            if !matches!(lane, Lane::Steer | Lane::Interrupt) {
                return Err("ACP turn is busy. Wait for the current action to finish.".into());
            }
        }
        Ok(lane)
    }

    fn gate(&self) -> PromptGate {
        PromptGate {
            session: self.session_id.is_some(),
            turn: self.turn_active,
            stopping: self.stopping,
            steering: self.pending_steer.is_some(),
            steers: self.supports_steering,
        }
    }

    fn record_tool_meta(&mut self, call_id: &str, name: String, title: String) {
        if call_id.is_empty() {
            return;
        }
        if !self.tool_meta.contains_key(call_id) {
            if self.tool_meta_order.len() >= MAX_TOOL_META
                && let Some(oldest) = self.tool_meta_order.pop_front()
            {
                self.tool_meta.remove(&oldest);
            }
            self.tool_meta_order.push_back(call_id.to_owned());
        }
        self.tool_meta.insert(call_id.to_owned(), (name, title));
    }

    fn record_rewind_target(&mut self, seq: u64, id: String) {
        if id.is_empty() {
            return;
        }
        if let Some(existing) = self.rewind_targets.iter_mut().find(|t| t.seq == seq) {
            existing.message_id = id.clone();
        } else {
            if self.rewind_targets.len() >= MAX_REWIND_IDS {
                self.rewind_targets.remove(0);
            }
            self.rewind_targets.push(AcpRewindTarget {
                seq,
                message_id: id.clone(),
            });
        }
        if self.rewindable_message_ids.last().map(String::as_str) == Some(id.as_str()) {
            return;
        }
        if self.rewindable_message_ids.len() >= MAX_REWIND_IDS {
            self.rewindable_message_ids.remove(0);
        }
        self.rewindable_message_ids.push(id);
    }

    fn record_rewindable_id(&mut self, id: String) {
        if id.is_empty() {
            return;
        }
        if let Some(seq) = self.last_user_seq {
            self.record_rewind_target(seq, id);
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
        let (
            pending_permission_id,
            pending_permission_title,
            pending_permission_request,
            permission_options,
        ) = match self.pending_permissions.front() {
            Some(p) => (
                Some(p.prompt_id),
                Some(p.title.clone()),
                p.request_text.clone(),
                p.options
                    .iter()
                    .map(|o| AcpPermissionOptionInfo {
                        option_id: o.option_id.clone(),
                        name: o.name.clone(),
                        kind: o.kind.as_str().to_owned(),
                    })
                    .collect(),
            ),
            None => (None, None, None, Vec::new()),
        };
        AcpStateNotice {
            pane,
            agent: self.agent_id.clone(),
            session_id: self.session_id.clone(),
            supports_steering: self.supports_steering,
            supports_fork: self.supports_fork,
            supports_message_cut: self.supports_message_cut,
            turn_active: self.turn_active,
            turn_id: self.turn_id(),
            stopping: self.stopping,
            closed: false,
            queue_count: self.queue.len(),
            pending_permission_id,
            pending_permission_title,
            pending_permission_request,
            permission_options,
            subagents: self.subagents.values().cloned().collect(),
            rewindable_message_ids: self.rewindable_message_ids.clone(),
            rewind_targets: self.rewind_targets.clone(),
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
    mut ready_tx: Option<crossbeam_channel::Sender<Result<StagedStartup, String>>>,
    mut go_rx: Option<crossbeam_channel::Receiver<bool>>,
) {
    let mut exit_stderr: Option<Vec<String>> = None;
    let mut finalized = false;

    let complete_startup = |session: &Arc<AcpSession>,
                            daemon: &Arc<Daemon>,
                            session_id: String,
                            ready_tx: &mut Option<
        crossbeam_channel::Sender<Result<StagedStartup, String>>,
    >,
                            go_rx: &mut Option<crossbeam_channel::Receiver<bool>>,
                            initial_prompt: &mut Option<String>|
     -> bool {
        let prompt = initial_prompt
            .take()
            .filter(|s| !s.trim().is_empty());
        let (staged_replay, staged_truncated) = {
            let mut st = session.state.lock();
            let mut replay = Vec::new();
            let mut truncated = false;
            if st.staging_load_history {
                flush_staged_buffers(&mut st);
                st.staging_load_history = false;
                replay = st.staged_replay.drain(..).collect();
                st.staged_replay_bytes = 0;
                st.staged_user_message_id = StagedUserMessageId::None;
                truncated = std::mem::take(&mut st.staged_replay_truncated);
                st.rewind_targets.clear();
                st.rewindable_message_ids.clear();
                st.last_user_seq = None;
            }
            st.session_id = Some(session_id.clone());
            // Claim the initial turn BEFORE signaling readiness so no competing steer/rewind
            // can slip in ahead of the initial prompt.
            if prompt.is_some() {
                st.turn_active = true;
                st.turn_epoch = st.turn_epoch.wrapping_add(1);
                st.stopping = false;
            }
            (replay, truncated)
        };
        if let Some(tx) = ready_tx.take() {
            let _ = tx.send(Ok(StagedStartup {
                session_id: Some(session_id.clone()),
                replay: staged_replay,
                truncated: staged_truncated,
            }));
        }
        if let Some(rx) = go_rx.take()
            && !rx.recv().unwrap_or(false)
        {
            return false;
        }
        // Staged `session/load` history was already published by `start_with_reservation`
        // before committing `session` into `sessions`.
        dispatch_initial_prompt(daemon, session, &session_id, prompt);
        true
    };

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
                let res: Result<u64, String> = match &start_mode {
                    StartMode::Fork(sid) => session
                        .client
                        .session_fork(sid, &session.cwd, None)
                        .map_err(|e| format!("ACP session start failed: {e}")),
                    StartMode::Resume(sid) => {
                        if capabilities.supports_resume {
                            session
                                .client
                                .session_resume(sid, &session.cwd, vec![])
                                .map_err(|e| format!("ACP session start failed: {e}"))
                        } else if capabilities.supports_load_session {
                            session.state.lock().staging_load_history = true;
                            session
                                .client
                                .session_load(sid, &session.cwd, vec![])
                                .map_err(|e| format!("ACP session start failed: {e}"))
                        } else {
                            Err(
                                "this ACP agent supports neither session/resume nor session/load"
                                    .into(),
                            )
                        }
                    }
                    StartMode::New => session
                        .client
                        .session_new(&session.cwd, vec![])
                        .map_err(|e| format!("ACP session start failed: {e}")),
                };
                if let Err(err) = res
                    && let Some(tx) = ready_tx.take()
                {
                    let _ = tx.send(Err(err));
                }
            }
            AcpEvent::SessionForked { id, session_id, .. } => {
                match claim_fork_waiter(&session, id, session_id.clone()) {
                    ClaimedFork::Rewind {
                        tx,
                        rewind_message_id,
                        effective_sid,
                    } => {
                        apply_rewind_event(
                            &daemon,
                            &session,
                            id,
                            effective_sid,
                            rewind_message_id,
                            tx,
                        );
                    }
                    ClaimedFork::Ordinary { tx } => {
                        let _ = tx.send(Ok(session_id));
                    }
                    ClaimedFork::None => {
                        if ready_tx.is_some() {
                            let effective_sid = resolve_started_session_id(session_id, &start_mode);
                            if !complete_startup(
                                &session,
                                &daemon,
                                effective_sid,
                                &mut ready_tx,
                                &mut go_rx,
                                &mut initial_prompt,
                            ) {
                                finalized = true;
                                break;
                            }
                        }
                    }
                }
            }
            AcpEvent::SessionCreated { session_id, .. } => {
                let effective_sid = resolve_started_session_id(session_id, &start_mode);
                if !complete_startup(
                    &session,
                    &daemon,
                    effective_sid,
                    &mut ready_tx,
                    &mut go_rx,
                    &mut initial_prompt,
                ) {
                    finalized = true;
                    break;
                }
            }
            AcpEvent::SessionUpdate {
                session_id, update, ..
            } => {
                if !event_matches_active_session(&session, &session_id) {
                    continue;
                }
                handle_session_update(&daemon, &session, &update);
            }
            AcpEvent::Subagent {
                session_id, event, ..
            } => {
                if !event_matches_active_session(&session, &session_id) {
                    continue;
                }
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
                    &session,
                    AgentItemKind::Notice {
                        text: summary,
                        is_error: false,
                    },
                    Some(now_ms()),
                );
                broadcast_acp_notice(&daemon, &notice);
            }
            AcpEvent::PermissionRequest(req) => {
                if !event_matches_active_session(&session, &req.session_id) {
                    let _ = session
                        .client
                        .answer_permission(req.rpc_id, PermissionOutcome::Cancelled);
                    continue;
                }
                let request_text = req.detail.clone();
                let prompt_id = daemon.acp.next_permission_id();
                let (buffered, overflowed, became_front, notice) = {
                    let _status_guard = session.status_lock.lock();
                    let (buffered, overflowed, became_front, notice) = {
                        let mut st = session.state.lock();
                        let mut buffered = Vec::new();
                        take_buffered_items(&mut st, &mut buffered);
                        if st.pending_permissions.len() >= MAX_PENDING_PERMISSIONS {
                            (buffered, Some(req.rpc_id.clone()), false, st.to_notice(session.pane))
                        } else {
                            let was_empty = st.pending_permissions.is_empty();
                            let turn_epoch = st.turn_epoch;
                            st.pending_permissions.push_back(ActivePermission {
                                prompt_id,
                                rpc_id: req.rpc_id,
                                title: req.title.clone(),
                                request_text: request_text.clone(),
                                options: req.options,
                                turn_epoch,
                            });
                            (buffered, None, was_empty, st.to_notice(session.pane))
                        }
                    };
                    if became_front {
                        update_pane_agent(
                            &daemon,
                            &session,
                            AgentStatus::NeedsInput,
                            Some(&req.session_id),
                            Some(prompt_id),
                        );
                    }
                    (buffered, overflowed, became_front, notice)
                };
                emit_items(&daemon, &session, buffered);
                if let Some(rpc_id) = overflowed {
                    let _ = session
                        .client
                        .answer_permission(rpc_id, PermissionOutcome::Cancelled);
                    continue;
                }
                if became_front {
                    daemon.broadcast_acp_permission_prompt(
                        session.pane,
                        session.agent_name.clone(),
                        req.title,
                        prompt_id,
                        request_text,
                    );
                }
                broadcast_acp_notice(&daemon, &notice);
            }
            AcpEvent::SteerResult { outcome, error, .. } => {
                // Publish the decision before another submission can claim the next lane.
                let status_guard = session.status_lock.lock();
                let accepted = outcome.is_some_and(SteerOutcome::accepted) && error.is_none();
                let started_new_turn =
                    accepted && outcome == Some(SteerOutcome::StartedNewTurn);
                let (accepted_text, ack, should_drain, sid, notice) = {
                    let mut st = session.state.lock();
                    let (accepted_text, ack) = match st.pending_steer.take() {
                        Some(InFlightSteer::Guarded { text, ack }) => {
                            (accepted.then_some(text), Some(ack))
                        }
                        Some(InFlightSteer::Legacy(pending)) => {
                            if accepted {
                                (Some(pending.prompt.text), None)
                            } else {
                                if st.queue.len() < MAX_QUEUE_LEN {
                                    pending.requeue(&mut st.queue);
                                }
                                (None, None)
                            }
                        }
                        Some(InFlightSteer::Cancelled(text)) => (accepted.then_some(text), None),
                        None => continue,
                    };
                    if started_new_turn {
                        st.turn_active = true;
                        st.turn_epoch = st.turn_epoch.wrapping_add(1);
                        st.stopping = false;
                    }
                    let should_drain = st.gate().drains() && !st.queue.is_empty();
                    (
                        accepted_text,
                        ack,
                        should_drain,
                        st.session_id.clone(),
                        st.to_notice(session.pane),
                    )
                };
                if let Some(text) = accepted_text {
                    if let Some(seq) = push_stream_item(
                        &daemon,
                        &session,
                        AgentItemKind::User { text },
                        Some(now_ms()),
                    ) {
                        session.state.lock().last_user_seq = Some(seq);
                    }
                    if started_new_turn {
                        update_pane_agent(
                            &daemon,
                            &session,
                            AgentStatus::Working,
                            sid.as_deref(),
                            None,
                        );
                    }
                }
                broadcast_acp_notice(&daemon, &notice);
                drop(status_guard);
                if let Some(ack) = ack {
                    let _ = ack.try_send(accepted);
                }
                if should_drain {
                    drain_next_queued(&daemon, &session);
                }
            }
            AcpEvent::PromptCompleted { stop_reason, .. } => {
                let status = if stop_reason.as_deref() == Some("cancelled") {
                    AgentStatus::Idle
                } else {
                    AgentStatus::Done
                };
                {
                    let _status_guard = session.status_lock.lock();
                    let (buffered, sid, notice) = {
                        let mut st = session.state.lock();
                        let mut buffered = Vec::new();
                        take_buffered_items(&mut st, &mut buffered);
                        st.turn_active = false;
                        st.stopping = false;
                        (buffered, st.session_id.clone(), st.to_notice(session.pane))
                    };
                    update_pane_agent(
                        &daemon,
                        &session,
                        status,
                        sid.as_deref(),
                        None,
                    );
                    emit_items(&daemon, &session, buffered);
                    broadcast_acp_notice(&daemon, &notice);
                }
                drain_next_queued(&daemon, &session);
            }
            AcpEvent::ErrorResponse { id, kind, error } => {
                if kind == RequestKind::SessionFork {
                    let waiter = session.state.lock().pending_forks.remove(&id);
                    if let Some(waiter) = waiter {
                        let _ = waiter.tx.send(Err(error.to_string()));
                        continue;
                    }
                }
                if matches!(
                    kind,
                    RequestKind::Initialize
                        | RequestKind::SessionNew
                        | RequestKind::SessionLoad
                        | RequestKind::SessionResume
                        | RequestKind::SessionFork
                ) && let Some(tx) = ready_tx.take()
                {
                    let _ = tx.send(Err(error.to_string()));
                }
                if ready_tx.is_none() && go_rx.is_none() {
                    push_stream_item(
                        &daemon,
                        &session,
                        AgentItemKind::Notice {
                            text: error.to_string(),
                            is_error: true,
                        },
                        Some(now_ms()),
                    );
                }
                if kind == RequestKind::SessionPrompt {
                    let (sid, notice) = {
                        let mut st = session.state.lock();
                        st.turn_active = false;
                        st.stopping = false;
                        (st.session_id.clone(), st.to_notice(session.pane))
                    };
                    update_pane_agent(
                        &daemon,
                        &session,
                        AgentStatus::Error,
                        sid.as_deref(),
                        None,
                    );
                    broadcast_acp_notice(&daemon, &notice);
                    drain_next_queued(&daemon, &session);
                }
            }
            AcpEvent::AuthStatus { status } => {
                push_stream_item(
                    &daemon,
                    &session,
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
                        &session,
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
                exit_stderr = Some(stderr);
                break;
            }
        }
    }
    if !finalized {
        finalize_session_exit(&daemon, &session, ready_tx.take(), exit_stderr);
    } else {
        daemon.acp.remove_if_same(&session);
    }
}

fn resolve_started_session_id(returned: String, start_mode: &StartMode) -> String {
    if !returned.trim().is_empty() {
        return returned;
    }
    match start_mode {
        StartMode::Resume(req_sid) | StartMode::Fork(req_sid) => req_sid.clone(),
        StartMode::New => returned,
    }
}

fn finalize_session_exit(
    daemon: &Arc<Daemon>,
    session: &Arc<AcpSession>,
    mut ready_tx: Option<crossbeam_channel::Sender<Result<StagedStartup, String>>>,
    stderr: Option<Vec<String>>,
) {
    if let Some(tx) = ready_tx.take() {
        let msg = match stderr {
            Some(lines) if !lines.is_empty() => lines.join("\n"),
            _ => "ACP agent exited before initializing".into(),
        };
        let _ = tx.send(Err(msg));
    }
    let (buffered, perms, forks, notice) = {
        let mut st = session.state.lock();
        let mut buffered = Vec::new();
        take_buffered_items(&mut st, &mut buffered);
        st.turn_active = false;
        st.stopping = false;
        st.pending_steer = None;
        let perms: Vec<Value> = st
            .pending_permissions
            .drain(..)
            .map(|p| p.rpc_id)
            .collect();
        let forks: Vec<_> = st.pending_forks.drain().map(|(_, w)| w.tx).collect();
        let mut notice = st.to_notice(session.pane);
        notice.closed = true;
        notice.pending_permission_id = None;
        notice.pending_permission_title = None;
        notice.pending_permission_request = None;
        notice.permission_options.clear();
        (buffered, perms, forks, notice)
    };
    let was_active = daemon.acp.remove_if_same(session);
    if was_active {
        emit_items(daemon, session, buffered);
    }
    for tx in forks {
        let _ = tx.send(Err("ACP session closed".into()));
    }
    for rpc_id in perms {
        let _ = session
            .client
            .answer_permission(rpc_id, PermissionOutcome::Cancelled);
    }
    if was_active {
        if let Some(pane) = session.resolve_pane(daemon) {
            daemon.mark_acp_stream_closed(&pane, session.stream_gen);
            daemon.clear_acp_pane_agent(&pane, &session.agent_id);
        }
        broadcast_acp_notice(daemon, &notice);
    }
}

fn apply_capabilities(session: &AcpSession, caps: &AgentCapabilities) {
    let mut st = session.state.lock();
    st.supports_steering = caps.supports_steering;
    st.supports_fork = caps.supports_fork;
}

fn dispatch_initial_prompt(
    daemon: &Arc<Daemon>,
    session: &Arc<AcpSession>,
    session_id: &str,
    prompt: Option<String>,
) {
    if let Some(prompt) = prompt {
        let cancelled_startup = {
            let _status_guard = session.status_lock.lock();
            let cancelled = {
                let mut st = session.state.lock();
                if st.stopping {
                    st.turn_active = false;
                    st.stopping = false;
                    Some(st.to_notice(session.pane))
                } else {
                    None
                }
            };
            if let Some(notice) = cancelled {
                update_pane_agent(daemon, session, AgentStatus::Idle, Some(session_id), None);
                broadcast_acp_notice(daemon, &notice);
                true
            } else {
                if let Some(seq) = push_stream_item(
                    daemon,
                    session,
                    AgentItemKind::User {
                        text: prompt.clone(),
                    },
                    Some(now_ms()),
                ) {
                    session.state.lock().last_user_seq = Some(seq);
                }
                if session.client.session_prompt(session_id, &prompt).is_err() {
                    let notice = {
                        let mut st = session.state.lock();
                        st.turn_active = false;
                        st.to_notice(session.pane)
                    };
                    update_pane_agent(daemon, session, AgentStatus::Error, Some(session_id), None);
                    broadcast_acp_notice(daemon, &notice);
                }
                false
            }
        };
        if cancelled_startup {
            drain_next_queued(daemon, session);
        }
    } else {
        drain_next_queued(daemon, session);
    }
}

fn drain_next_queued(daemon: &Arc<Daemon>, session: &Arc<AcpSession>) {
    let _status_guard = session.status_lock.lock();
    let next = {
        let mut st = session.state.lock();
        if st.rewinding || !st.gate().drains() || st.queue.is_empty() {
            return;
        }
        let Some(sid) = st.session_id.clone() else {
            return;
        };
        let queued = st.queue.remove(0);
        st.turn_active = true;
        st.turn_epoch = st.turn_epoch.wrapping_add(1);
        st.stopping = false;
        (sid, queued.text, st.to_notice(session.pane))
    };
    let (sid, text, notice) = next;
    // Publish turn-active notice BEFORE sending the prompt so a fast completion cannot overtake it.
    broadcast_acp_notice(daemon, &notice);
    if let Some(seq) = push_stream_item(
        daemon,
        session,
        AgentItemKind::User { text: text.clone() },
        Some(now_ms()),
    ) {
        session.state.lock().last_user_seq = Some(seq);
    }
    update_pane_agent(
        daemon,
        session,
        AgentStatus::Working,
        Some(&sid),
        None,
    );
    if session.client.session_prompt(&sid, &text).is_err() {
        let notice = {
            let mut st = session.state.lock();
            st.turn_active = false;
            st.to_notice(session.pane)
        };
        update_pane_agent(
            daemon,
            session,
            AgentStatus::Error,
            Some(&sid),
            None,
        );
        broadcast_acp_notice(daemon, &notice);
    }
}

fn event_matches_active_session(session: &AcpSession, event_sid: &str) -> bool {
    let st = session.state.lock();
    if st.staging_load_history {
        return true;
    }
    match st.session_id.as_deref() {
        Some(active) if !event_sid.is_empty() => active == event_sid,
        _ => true,
    }
}

fn approx_item_bytes(item: &AgentItemKind) -> usize {
    match item {
        AgentItemKind::User { text }
        | AgentItemKind::Assistant { text }
        | AgentItemKind::Thinking { text }
        | AgentItemKind::Notice { text, .. } => text.len(),
        AgentItemKind::ToolCall {
            call_id,
            name,
            summary,
            detail,
            ..
        } => call_id.len() + name.len() + summary.len() + detail.as_deref().map_or(0, str::len),
        AgentItemKind::ToolResult {
            call_id,
            name,
            output,
            ..
        } => call_id.len() + name.as_deref().map_or(0, str::len) + output.len(),
        AgentItemKind::Other { label, text } => label.len() + text.len(),
    }
}

fn evict_oldest_staged_item(st: &mut AcpSessionState) -> bool {
    let Some(oldest) = st.staged_replay.pop_front() else {
        return false;
    };
    st.staged_replay_bytes = st.staged_replay_bytes.saturating_sub(oldest.bytes);
    st.staged_replay_truncated = true;
    true
}

fn staged_user_reserved_bytes(st: &AcpSessionState) -> usize {
    st.staged_user_buf
        .len()
        .saturating_add(st.staged_user_message_id.as_deref().map_or(0, str::len))
}

fn push_staged_item_with_limits(
    st: &mut AcpSessionState,
    item: AgentItemKind,
    rewind_message_id: Option<String>,
    max_items: usize,
    max_bytes: usize,
) {
    let bytes = approx_item_bytes(&item)
        .saturating_add(rewind_message_id.as_deref().map_or(0, str::len));
    if max_items == 0 || max_bytes == 0 {
        st.staged_replay_truncated = true;
        return;
    }
    if bytes > max_bytes {
        st.staged_replay_truncated = true;
        return;
    }
    let reserved = staged_user_reserved_bytes(st);
    while st.staged_replay.len() >= max_items
        || st
            .staged_replay_bytes
            .saturating_add(reserved)
            .saturating_add(bytes)
            > max_bytes
    {
        if !evict_oldest_staged_item(st) {
            st.staged_replay_truncated = true;
            return;
        }
    }
    st.staged_replay_bytes = st.staged_replay_bytes.saturating_add(bytes);
    st.staged_replay.push_back(StagedReplayItem {
        kind: item,
        rewind_message_id,
        bytes,
    });
}

fn push_staged_item(
    st: &mut AcpSessionState,
    item: AgentItemKind,
    rewind_message_id: Option<String>,
) {
    push_staged_item_with_limits(
        st,
        item,
        rewind_message_id,
        MAX_STAGED_REPLAY_ITEMS,
        MAX_STAGED_REPLAY_BYTES,
    );
}

fn append_staged_user_chunk_with_limit(st: &mut AcpSessionState, text: &str, max_bytes: usize) {
    if text.is_empty() {
        return;
    }
    if max_bytes == 0 {
        st.staged_replay_truncated = true;
        return;
    }
    let mut allowed = max_bytes.saturating_sub(
        st.staged_replay_bytes
            .saturating_add(staged_user_reserved_bytes(st)),
    );
    while allowed < text.len() && !st.staged_replay.is_empty() {
        evict_oldest_staged_item(st);
        allowed = max_bytes.saturating_sub(
            st.staged_replay_bytes
                .saturating_add(staged_user_reserved_bytes(st)),
        );
    }
    if allowed == 0 {
        st.staged_replay_truncated = true;
        return;
    }
    let copy_len = if text.len() <= allowed {
        text.len()
    } else {
        st.staged_replay_truncated = true;
        let mut end = allowed;
        while end > 0 && !text.is_char_boundary(end) {
            end -= 1;
        }
        end
    };
    if copy_len > 0 {
        st.staged_user_buf.push_str(&text[..copy_len]);
    }
}

fn append_staged_user_chunk(st: &mut AcpSessionState, text: &str) {
    append_staged_user_chunk_with_limit(st, text, MAX_STAGED_REPLAY_BYTES);
}

fn flush_staged_user(st: &mut AcpSessionState) {
    if !st.staged_user_buf.is_empty() {
        let text = std::mem::take(&mut st.staged_user_buf);
        let msg_id = st.staged_user_message_id.take();
        push_staged_item(st, AgentItemKind::User { text }, msg_id);
    } else {
        st.staged_user_message_id = StagedUserMessageId::None;
    }
}

fn flush_staged_buffers(st: &mut AcpSessionState) {
    flush_staged_user(st);
    let mut flushed = Vec::new();
    take_buffered_items(st, &mut flushed);
    for item in flushed {
        push_staged_item(st, item, None);
    }
}

fn handle_session_update(daemon: &Arc<Daemon>, session: &Arc<AcpSession>, update: &Value) {
    let tag = update
        .get("sessionUpdate")
        .and_then(Value::as_str)
        .unwrap_or("");
    let mut emitted_notice = None;
    let items_to_emit = {
        let mut st = session.state.lock();
        let staging = st.staging_load_history;
        let mut items = Vec::new();
        match tag {
            "agent_message_chunk" => {
                if staging {
                    flush_staged_user(&mut st);
                }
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
                if staging {
                    flush_staged_user(&mut st);
                }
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
                let raw_msg_id = update
                    .get("messageId")
                    .or_else(|| update.pointer("/_meta/messageId"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty());
                let msg_id = raw_msg_id.filter(|s| s.len() <= MAX_REWIND_MESSAGE_ID_BYTES);
                if staging {
                    take_buffered_items(&mut st, &mut items);
                    // Flush prior staged items before appending new user turn chunks so
                    // replay order and per-turn message IDs remain aligned.
                    for item in items.drain(..) {
                        push_staged_item(&mut st, item, None);
                    }
                    if raw_msg_id.is_some() && msg_id.is_none() {
                        flush_staged_user(&mut st);
                        st.staged_user_message_id = StagedUserMessageId::Unusable;
                    } else if let Some(new_id) = msg_id
                        && match &st.staged_user_message_id {
                            StagedUserMessageId::Unusable => true,
                            StagedUserMessageId::Valid(prev) => prev != new_id,
                            StagedUserMessageId::None => false,
                        }
                    {
                        flush_staged_user(&mut st);
                    }
                    if let Some(new_id) = msg_id
                        && st.staged_user_message_id.as_deref() != Some(new_id)
                    {
                        let mut can_store = st
                            .staged_replay_bytes
                            .saturating_add(st.staged_user_buf.len())
                            .saturating_add(new_id.len())
                            <= MAX_STAGED_REPLAY_BYTES;
                        while !can_store && !st.staged_replay.is_empty() {
                            evict_oldest_staged_item(&mut st);
                            can_store = st
                                .staged_replay_bytes
                                .saturating_add(st.staged_user_buf.len())
                                .saturating_add(new_id.len())
                                <= MAX_STAGED_REPLAY_BYTES;
                        }
                        if can_store {
                            st.staged_user_message_id = StagedUserMessageId::Valid(new_id.to_owned());
                        } else {
                            st.staged_user_message_id = StagedUserMessageId::Unusable;
                            st.staged_replay_truncated = true;
                        }
                    }
                    let text = update.pointer("/content/text").and_then(Value::as_str);
                    if let Some(text) = text {
                        append_staged_user_chunk(&mut st, text);
                        if !text.is_empty() && st.staged_user_buf.is_empty() {
                            st.staged_user_message_id = StagedUserMessageId::Unusable;
                        }
                    }
                } else if let Some(msg_id) = msg_id {
                    st.record_rewindable_id(msg_id.to_owned());
                    emitted_notice = Some(st.to_notice(session.pane));
                }
            }
            "tool_call" | "tool_call_update" => {
                if staging {
                    flush_staged_user(&mut st);
                }
                take_buffered_items(&mut st, &mut items);
                let call_id = update
                    .get("toolCallId")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let fallback = st.tool_meta.get(call_id).cloned();
                let translated = translate_tool_update_with_fallback(
                    update,
                    fallback.as_ref().map(|(n, t)| (n.as_str(), t.as_str())),
                );
                if tag == "tool_call"
                    && let Some(AgentItemKind::ToolCall { name, summary, .. }) = translated.first()
                {
                    st.record_tool_meta(call_id, name.clone(), summary.clone());
                }
                items.extend(translated);
            }
            "plan" => {
                if staging {
                    flush_staged_user(&mut st);
                }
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
        if staging {
            for item in items {
                push_staged_item(&mut st, item, None);
            }
            Vec::new()
        } else {
            items
        }
    };

    let ts = Some(now_ms());
    for kind in items_to_emit {
        push_stream_item(daemon, session, kind, ts);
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

fn emit_items(daemon: &Arc<Daemon>, session: &Arc<AcpSession>, items: Vec<AgentItemKind>) {
    if items.is_empty() {
        return;
    }
    let ts = Some(now_ms());
    for kind in items {
        push_stream_item(daemon, session, kind, ts);
    }
}

#[cfg(test)]
fn emit_staged_replay(
    daemon: &Arc<Daemon>,
    session: &Arc<AcpSession>,
    items: Vec<StagedReplayItem>,
    truncated: bool,
) {
    emit_staged_replay_with_notice(daemon, session, items, truncated, true);
}

fn emit_staged_replay_with_notice(
    daemon: &Arc<Daemon>,
    session: &Arc<AcpSession>,
    items: Vec<StagedReplayItem>,
    truncated: bool,
    broadcast_notice: bool,
) {
    if items.is_empty() && !truncated {
        return;
    }
    let ts = Some(now_ms());
    if truncated {
        push_stream_item(
            daemon,
            session,
            AgentItemKind::Notice {
                text: "Earlier conversation history was truncated to fit the replay limit.".into(),
                is_error: false,
            },
            ts,
        );
    }
    let mut last_user_seq = None;
    let mut emitted_targets: Vec<(u64, String)> = Vec::new();
    for item in items {
        let is_user = matches!(item.kind, AgentItemKind::User { .. });
        let seq = push_stream_item(daemon, session, item.kind, ts);
        if is_user && let Some(seq) = seq {
            last_user_seq = Some(seq);
            if let Some(msg_id) = item.rewind_message_id {
                emitted_targets.push((seq, msg_id));
            }
        }
    }
    let notice = {
        let mut st = session.state.lock();
        if last_user_seq.is_some() {
            st.last_user_seq = last_user_seq;
        }
        if !emitted_targets.is_empty() {
            for (seq, msg_id) in emitted_targets {
                st.record_rewind_target(seq, msg_id);
            }
            broadcast_notice.then(|| st.to_notice(session.pane))
        } else {
            None
        }
    };
    if let Some(notice) = notice {
        broadcast_acp_notice(daemon, &notice);
    }
}

fn push_diff_lines(out: &mut String, prefix: char, text: &str, max_bytes: usize) -> bool {
    let mut truncated = false;
    for segment in text.split_inclusive('\n') {
        if out.len() >= max_bytes {
            return true;
        }
        out.push(prefix);
        let remaining = max_bytes.saturating_sub(out.len());
        if segment.len() <= remaining {
            out.push_str(segment);
        } else {
            let mut end = remaining;
            while end > 0 && !segment.is_char_boundary(end) {
                end -= 1;
            }
            out.push_str(&segment[..end]);
            out.push('\n');
            truncated = true;
            break;
        }
        if !segment.ends_with('\n') {
            out.push('\n');
        }
    }
    truncated
}

fn truncate_utf8(mut s: String, max_bytes: usize) -> (String, bool) {
    if s.len() <= max_bytes {
        return (s, false);
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s.truncate(end);
    (s, true)
}

/// Convert an ACP `tool_call` or `tool_call_update` payload into normalized `AgentItemKind` items.
#[cfg(test)]
pub(crate) fn translate_tool_update(update: &Value) -> Vec<AgentItemKind> {
    translate_tool_update_with_fallback(update, None)
}

pub(crate) fn translate_tool_update_with_fallback(
    update: &Value,
    fallback_meta: Option<(&str, &str)>,
) -> Vec<AgentItemKind> {
    let mut out = Vec::new();
    let call_id = update
        .get("toolCallId")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let title = update
        .get("title")
        .and_then(Value::as_str)
        .or_else(|| fallback_meta.map(|(_, t)| t))
        .unwrap_or("tool")
        .to_owned();
    let name = update
        .get("kind")
        .and_then(Value::as_str)
        .or_else(|| fallback_meta.map(|(n, _)| n))
        .unwrap_or(&title)
        .to_owned();
    let status = update.get("status").and_then(Value::as_str).unwrap_or("");

    let mut diff_sections = Vec::new();
    let mut content_text = Vec::new();
    let mut total_diff_bytes = 0usize;
    let mut diff_truncated = false;
    if let Some(contents) = update.get("content").and_then(Value::as_array) {
        for c in contents {
            match c.get("type").and_then(Value::as_str) {
                Some("diff") => {
                    if total_diff_bytes >= MAX_TOOL_DETAIL_BYTES {
                        diff_truncated = true;
                        continue;
                    }
                    let path = c.get("path").and_then(Value::as_str).unwrap_or("file");
                    let old = c.get("oldText").and_then(Value::as_str).unwrap_or("");
                    let new = c.get("newText").and_then(Value::as_str).unwrap_or("");
                    let mut section = format!("--- {path}\n+++ {path}\n");
                    let budget = MAX_TOOL_DETAIL_BYTES.saturating_sub(total_diff_bytes);
                    let old_trunc = push_diff_lines(&mut section, '-', old, budget);
                    let new_trunc = push_diff_lines(&mut section, '+', new, budget);
                    if old_trunc || new_trunc {
                        diff_truncated = true;
                    }
                    total_diff_bytes = total_diff_bytes.saturating_add(section.len());
                    diff_sections.push(section);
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

    let diff_text = if diff_sections.is_empty() {
        None
    } else {
        let mut combined = diff_sections.join("\n");
        if diff_truncated || combined.len() > MAX_TOOL_DETAIL_BYTES {
            let cap = MAX_TOOL_DETAIL_BYTES.saturating_sub(DIFF_TRUNC_MARKER.len());
            let (t, _) = truncate_utf8(combined, cap);
            combined = format!("{t}{DIFF_TRUNC_MARKER}");
        }
        Some(combined)
    };

    let tag = update.get("sessionUpdate").and_then(Value::as_str);
    if tag == Some("tool_call") || diff_text.is_some() {
        let is_diff = diff_text.is_some();
        let detail = if is_diff {
            diff_text
        } else {
            update
                .get("rawInput")
                .and_then(|v| {
                    if v.is_null() {
                        None
                    } else if let Some(s) = v.as_str() {
                        Some(s.to_owned())
                    } else {
                        serde_json::to_string_pretty(v).ok()
                    }
                })
                .map(|d| {
                    let (t, was_truncated) = truncate_utf8(d, MAX_TOOL_DETAIL_BYTES);
                    if was_truncated {
                        format!("{t}\n… [truncated]")
                    } else {
                        t
                    }
                })
        };
        out.push(AgentItemKind::ToolCall {
            call_id: call_id.clone(),
            name: name.clone(),
            summary: title,
            detail,
            is_diff,
        });
    }

    if matches!(status, "completed" | "failed") {
        let raw_output = if !content_text.is_empty() {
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
        let (output, truncated) = truncate_utf8(raw_output, MAX_TOOL_OUTPUT_BYTES);
        out.push(AgentItemKind::ToolResult {
            call_id,
            name: Some(name),
            output,
            is_error: status == "failed",
            truncated,
        });
    }

    out
}

enum ClaimedFork {
    Rewind {
        tx: crossbeam_channel::Sender<Result<String, String>>,
        rewind_message_id: String,
        effective_sid: String,
    },
    Ordinary {
        tx: crossbeam_channel::Sender<Result<String, String>>,
    },
    None,
}

fn claim_fork_waiter(session: &AcpSession, id: u64, session_id: String) -> ClaimedFork {
    let mut st = session.state.lock();
    let Some(waiter) = st.pending_forks.get_mut(&id) else {
        return ClaimedFork::None;
    };
    if waiter.state != ForkWaiterState::Pending {
        return ClaimedFork::None;
    }
    if let Some(rewind_message_id) = waiter.rewind_message_id.take() {
        waiter.state = ForkWaiterState::Claimed;
        let tx = waiter.tx.clone();
        let effective_sid = if session_id.trim().is_empty() {
            st.session_id.clone().unwrap_or_default()
        } else {
            session_id
        };
        ClaimedFork::Rewind {
            tx,
            rewind_message_id,
            effective_sid,
        }
    } else {
        let Some(waiter) = st.pending_forks.remove(&id) else {
            return ClaimedFork::None;
        };
        ClaimedFork::Ordinary { tx: waiter.tx }
    }
}

fn wait_for_rewind_result(
    session: &AcpSession,
    req_id: u64,
    rx: &crossbeam_channel::Receiver<Result<String, String>>,
    timeout: Duration,
) -> Result<String, String> {
    match rx.recv_timeout(timeout) {
        Ok(Ok(sid)) => Ok(sid),
        Ok(Err(err)) => Err(format!("ACP rewind failed: {err}")),
        Err(crossbeam_channel::RecvTimeoutError::Disconnected) => {
            session.state.lock().pending_forks.remove(&req_id);
            Err("ACP rewind failed: session closed".into())
        }
        Err(crossbeam_channel::RecvTimeoutError::Timeout) => {
            let claimed = {
                let mut st = session.state.lock();
                match st.pending_forks.get(&req_id).map(|w| w.state) {
                    Some(ForkWaiterState::Claimed) | None => true,
                    Some(ForkWaiterState::Pending) => {
                        st.pending_forks.remove(&req_id);
                        false
                    }
                }
            };
            if claimed {
                // Once claimed by the event thread, wait for its actual outcome instead of
                // reporting a timeout/cancellation after the rewind is already running.
                match rx.recv() {
                    Ok(Ok(sid)) => Ok(sid),
                    Ok(Err(err)) => Err(format!("ACP rewind failed: {err}")),
                    Err(_) => Err("ACP rewind failed: session closed".into()),
                }
            } else {
                Err("ACP rewind timed out waiting for agent response".into())
            }
        }
    }
}

fn apply_rewind_event(
    daemon: &Arc<Daemon>,
    session: &Arc<AcpSession>,
    req_id: u64,
    effective_sid: String,
    rewind_msg_id: String,
    tx: crossbeam_channel::Sender<Result<String, String>>,
) {
    if session.stopped.load(Ordering::Acquire) || !daemon.acp.is_current(session) {
        session.state.lock().pending_forks.remove(&req_id);
        let _ = tx.send(Err("ACP session no longer owns this pane".into()));
        return;
    }
    // Atomically verify ownership and reset the live stream BEFORE mutating branch state
    // or emitting any pane status/notices so a replaced or closed session cannot clobber
    // the pane.
    if !rewind_pane_stream(daemon, session, Some(&effective_sid)) {
        session.state.lock().pending_forks.remove(&req_id);
        let _ = tx.send(Err("ACP session no longer owns this pane".into()));
        return;
    }
    let (drained_perms, notice) = {
        let _status_guard = session.status_lock.lock();
        let mut st = session.state.lock();
        if session.stopped.load(Ordering::Acquire) || st.pending_forks.remove(&req_id).is_none() {
            return;
        }
        st.rewind_revision = st.rewind_revision.wrapping_add(1);
        st.session_id = Some(effective_sid.clone());
        st.turn_active = false;
        st.turn_epoch = st.turn_epoch.wrapping_add(1);
        st.stopping = false;
        st.pending_steer = None;
        st.queue.clear();
        st.assistant_buf.clear();
        st.thinking_buf.clear();
        st.staged_user_buf.clear();
        st.staged_user_message_id = StagedUserMessageId::None;
        st.staged_replay.clear();
        st.staged_replay_bytes = 0;
        st.staged_replay_truncated = false;
        st.staging_load_history = false;
        st.rewindable_message_ids.clear();
        st.rewind_targets.clear();
        st.last_user_seq = None;
        st.tool_meta.clear();
        st.tool_meta_order.clear();
        st.in_flight_permission_id = None;
        let drained_perms: Vec<Value> = st
            .pending_permissions
            .drain(..)
            .map(|p| p.rpc_id)
            .collect();
        (drained_perms, st.to_notice(session.pane))
    };
    for rpc_id in drained_perms {
        let _ = session
            .client
            .answer_permission(rpc_id, PermissionOutcome::Cancelled);
    }
    if session.stopped.load(Ordering::Acquire) || !daemon.acp.is_current(session) {
        let _ = tx.send(Err("ACP session no longer owns this pane".into()));
        return;
    }
    push_stream_item(
        daemon,
        session,
        AgentItemKind::Notice {
            text: format!("Rewound to message {rewind_msg_id}"),
            is_error: false,
        },
        Some(now_ms()),
    );
    let applied = daemon.acp.with_current_session(session, || {
        if session.stopped.load(Ordering::Acquire) {
            return false;
        }
        update_pane_agent(
            daemon,
            session,
            AgentStatus::Idle,
            Some(&effective_sid),
            None,
        );
        broadcast_acp_notice(daemon, &notice);
        true
    });
    if !applied {
        let _ = tx.send(Err("ACP session no longer owns this pane".into()));
        return;
    }
    let _ = tx.send(Ok(effective_sid));
}

fn reset_pane_stream(daemon: &Arc<Daemon>, session: &Arc<AcpSession>, session_id: Option<&str>) {
    if let Some(pane) = session.resolve_pane(daemon) {
        daemon.reset_acp_stream_for_pane(
            &pane,
            session.stream_gen,
            &session.agent_id,
            session_id,
        );
    }
}

fn rewind_pane_stream(
    daemon: &Arc<Daemon>,
    session: &Arc<AcpSession>,
    session_id: Option<&str>,
) -> bool {
    let Some(pane) = session.resolve_pane(daemon) else {
        return false;
    };
    daemon.rewind_acp_stream_for_pane(&pane, session.stream_gen, &session.agent_id, session_id)
}

fn push_stream_item(
    daemon: &Arc<Daemon>,
    session: &Arc<AcpSession>,
    kind: AgentItemKind,
    timestamp_ms: Option<u64>,
) -> Option<u64> {
    let pane = session.resolve_pane(daemon)?;
    daemon.push_acp_stream_item_for_pane(&pane, session.stream_gen, kind, timestamp_ms)
}

fn update_pane_agent(
    daemon: &Arc<Daemon>,
    session: &Arc<AcpSession>,
    status: AgentStatus,
    session_id: Option<&str>,
    permission: Option<u64>,
) {
    if let Some(pane) = session.resolve_pane(daemon) {
        daemon.update_acp_pane_agent_for_pane(
            &pane,
            &session.agent_id,
            &session.agent_name,
            status,
            session_id,
            permission,
            now_ms(),
        );
    }
}

fn broadcast_acp_notice(daemon: &Arc<Daemon>, state: &AcpStateNotice) {
    daemon.broadcast_acp_notice(state);
}

#[cfg(test)]
pub(crate) mod tests {
    use serde_json::json;
    use thurm_proto::Event;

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
            turn_scope: "fixture".into(),
            rewind_revision: 0,
            session_id: Some("sess-1".into()),
            supports_steering: true,
            supports_fork: true,
            supports_message_cut: true,
            turn_active: true,
            turn_epoch: 1,
            stopping: false,
            rewinding: false,
            pending_steer: None,
            queue: vec![QueuedPrompt {
                text: "next".into(),
                delivery: Delivery::FollowUp,
            }],
            pending_permissions: VecDeque::from([ActivePermission {
                prompt_id: 7,
                rpc_id: json!("rpc-1"),
                title: "Run test".into(),
                request_text: Some("cargo test".into()),
                options: vec![PermissionOption {
                    option_id: "allow_once".into(),
                    name: "Allow once".into(),
                    kind: thurm_acp::PermissionOptionKind::AllowOnce,
                }],
                turn_epoch: 1,
            }]),
            in_flight_permission_id: None,
            pending_forks: HashMap::new(),
            subagents: HashMap::new(),
            rewindable_message_ids: Vec::new(),
            rewind_targets: Vec::new(),
            last_user_seq: Some(3),
            tool_meta: HashMap::new(),
            tool_meta_order: VecDeque::new(),
            assistant_buf: String::new(),
            thinking_buf: String::new(),
            staging_load_history: false,
            staged_user_buf: String::new(),
            staged_user_message_id: StagedUserMessageId::None,
            staged_replay: VecDeque::new(),
            staged_replay_bytes: 0,
            staged_replay_truncated: false,
        };
        st.record_rewindable_id("m1".into());
        st.record_rewindable_id("m1".into()); // dedupes consecutive
        st.last_user_seq = Some(8);
        st.record_rewindable_id("m2".into());

        let notice = st.to_notice(42);
        assert_eq!(notice.pane, 42);
        assert!(notice.supports_steering);
        assert!(notice.supports_message_cut);
        assert_eq!(notice.queue_count, 1);
        assert_eq!(notice.pending_permission_id, Some(7));
        assert_eq!(notice.pending_permission_title.as_deref(), Some("Run test"));
        assert_eq!(
            notice.pending_permission_request.as_deref(),
            Some("cargo test")
        );
        assert_eq!(notice.permission_options.len(), 1);
        assert_eq!(notice.rewindable_message_ids, vec!["m1", "m2"]);
        assert_eq!(
            notice.rewind_targets,
            vec![
                AcpRewindTarget {
                    seq: 3,
                    message_id: "m1".into(),
                },
                AcpRewindTarget {
                    seq: 8,
                    message_id: "m2".into(),
                },
            ]
        );
    }

    pub(crate) const DAEMON_MOCK_ENV: &str = "THURM_DAEMON_ACP_MOCK_SERVER";

    fn run_daemon_mock_server() {
        use std::io::{BufRead, BufReader, Write};
        use serde_json::json;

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
            let Ok(msg) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            let id = msg.get("id").cloned();
            let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
            match method {
                "initialize" => send(json!({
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
                })),
                "session/new" => send(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": { "sessionId": "dsess-1" }
                })),
                "session/prompt" => {
                    let prompt_text = msg
                        .pointer("/params/prompt/0/text")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    if prompt_text == "crash" {
                        std::process::exit(0);
                    }
                    if prompt_text == "two_perms" {
                        for pid in ["p1", "p2"] {
                            send(json!({
                                "jsonrpc": "2.0",
                                "id": pid,
                                "method": "session/request_permission",
                                "params": {
                                    "sessionId": "dsess-1",
                                    "toolCall": { "title": format!("Perm {pid}") },
                                    "options": [
                                        { "optionId": "allow_once", "name": "Allow once", "kind": "allow_once" }
                                    ]
                                }
                            }));
                        }
                        // Verify both permission replies reached the agent with expected option_id.
                        let mut seen = Vec::new();
                        for _ in 0..2 {
                            let mut reply = String::new();
                            let _ = reader.read_line(&mut reply);
                            if let Ok(v) = serde_json::from_str::<Value>(&reply) {
                                let rid = v
                                    .get("id")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_owned();
                                let outcome = v
                                    .pointer("/result/outcome/outcome")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_owned();
                                let option = v
                                    .pointer("/result/outcome/optionId")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_owned();
                                seen.push((rid, outcome, option));
                            }
                        }
                        if let Ok(path) = std::env::var("THURM_DAEMON_ACP_PERM_LOG") {
                            let lines: Vec<String> = seen
                                .iter()
                                .map(|(id, o, opt)| format!("{id}:{o}:{opt}"))
                                .collect();
                            let _ = std::fs::write(path, lines.join("\n"));
                        }
                    }
                    send(json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": { "stopReason": "end_turn" }
                    }));
                }
                "session/fork" => send(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": { "sessionId": "dsess-fork-1" }
                })),
                "session/close" => {
                    send(json!({ "jsonrpc": "2.0", "id": id, "result": {} }));
                    break;
                }
                _ => {}
            }
        }
    }

    #[test]
    fn daemon_acp_manager_round_trip_permissions_fork_queue_cap_and_eof_cleanup() {
        if std::env::var_os(DAEMON_MOCK_ENV).is_some() {
            run_daemon_mock_server();
            return;
        }

        let base = std::env::temp_dir().join(format!("thurm-daemon-acp-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let daemon = Daemon::new(
            Config::default(),
            base.join("daemon.sock"),
            base.join("state"),
            Arc::new(AtomicBool::new(false)),
        );

        let pane_id = daemon
            .create_pane(
                CreatePane {
                    cwd: Some(base.to_string_lossy().into_owned()),
                    command: Some(vec!["/bin/sh".into(), "-c".into(), "exec sleep 30".into()]),
                    ..CreatePane::default()
                },
                None,
            )
            .unwrap();

        let exe = std::env::current_exe().unwrap();
        let mut cmd = std::process::Command::new(exe);
        cmd.args([
            "--exact",
            "acp::tests::daemon_acp_manager_round_trip_permissions_fork_queue_cap_and_eof_cleanup",
            "--nocapture",
        ]);
        let perm_log = base.join("perm.log");
        cmd.env(DAEMON_MOCK_ENV, "1");
        cmd.env("THURM_DAEMON_ACP_PERM_LOG", &perm_log);

        let agent = thurm_acp::AgentInfo {
            id: "mock".into(),
            name: "Mock ACP".into(),
            cli: None,
            cli_path: None,
            launch: thurm_acp::Launch::Command {
                program: "/bin/true".into(),
                args: vec![],
                env: vec![],
            },
            source: thurm_acp::Source::Custom,
            available: true,
            supports_message_cut: false,
        };
        let req = AcpStartRequest {
            agent: "mock".into(),
            cwd: Some(base.to_string_lossy().into_owned()),
            pane: Some(pane_id),
            ..Default::default()
        };

        // Unsupported options rejected cleanly.
        let bad = AcpStartRequest {
            continue_last: true,
            ..req.clone()
        };
        assert!(validate_start_request(&bad).is_err());
        let oversized_prompt = AcpStartRequest {
            prompt: Some("x".repeat(MAX_PROMPT_BYTES + 1)),
            ..req.clone()
        };
        assert!(validate_start_request(&oversized_prompt).is_err());
        let exact_max_prompt = AcpStartRequest {
            prompt: Some("x".repeat(MAX_PROMPT_BYTES)),
            ..req.clone()
        };
        assert!(validate_start_request(&exact_max_prompt).is_ok());

        let resp = daemon
            .acp
            .start_with_command(&daemon, req, agent, base.clone(), cmd)
            .unwrap();
        assert_eq!(resp.session_id.as_deref(), Some("dsess-1"));

        // Fork correlates forked session_id without overwriting original pane session_id.
        let forked = daemon
            .acp
            .fork(
                &daemon,
                AcpForkRequest {
                    pane: pane_id,
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(forked.session_id.as_deref(), Some("dsess-fork-1"));
        assert_eq!(
            daemon.acp.notice_for_pane(pane_id).unwrap().session_id.as_deref(),
            Some("dsess-1")
        );

        // Parallel permissions queue and promote cleanly when answered in FIFO order.
        daemon
            .acp
            .steer(
                &daemon,
                AcpSteerRequest {
                    expected_turn_id: None,
                    pane: pane_id,
                    text: "two_perms".into(),
                    attachments: Vec::new(),
                    delivery: Some("interrupt".into()),
                },
            )
            .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let first_pid = loop {
            let n = daemon.acp.notice_for_pane(pane_id).unwrap();
            if let Some(pid) = n.pending_permission_id
                && daemon.acp.get(pane_id).unwrap().state.lock().pending_permissions.len() == 2
            {
                break pid;
            }
            assert!(std::time::Instant::now() < deadline, "timed out waiting for 2 permissions");
            std::thread::sleep(Duration::from_millis(10));
        };
        // Queue cap rejects follow-ups beyond MAX_QUEUE_LEN.
        for i in 0..MAX_QUEUE_LEN {
            daemon
                .acp
                .steer(
                    &daemon,
                    AcpSteerRequest {
                        expected_turn_id: None,
                        pane: pane_id,
                        text: format!("q-{i}"),
                        attachments: Vec::new(),
                        delivery: Some("follow_up".into()),
                    },
                )
                .unwrap();
        }
        assert!(
            daemon
                .acp
                .steer(
                    &daemon,
                    AcpSteerRequest {
                        expected_turn_id: None,
                        pane: pane_id,
                        text: "overflow".into(),
                        attachments: Vec::new(),
                        delivery: Some("follow_up".into()),
                    },
                )
                .is_err()
        );
        daemon
            .acp
            .steer(
                &daemon,
                AcpSteerRequest {
                    expected_turn_id: None,
                    pane: pane_id,
                    text: "x".repeat(MAX_PROMPT_BYTES + 1),
                    attachments: Vec::new(),
                    delivery: None,
                },
            )
            .unwrap_err();

        // Clear queued items before answering perms so the test finishes fast.
        daemon.acp.get(pane_id).unwrap().state.lock().queue.clear();

        daemon
            .acp
            .answer_permission(
                &daemon,
                AcpPermissionRequest {
                    pane: pane_id,
                    prompt_id: first_pid,
                    option_id: Some("allow_once".into()),
                    cancelled: false,
                },
            )
            .unwrap();
        let second_pid = daemon.acp.notice_for_pane(pane_id).unwrap().pending_permission_id.unwrap();
        assert_ne!(second_pid, first_pid);
        daemon
            .acp
            .answer_permission(
                &daemon,
                AcpPermissionRequest {
                    pane: pane_id,
                    prompt_id: second_pid,
                    option_id: Some("allow_once".into()),
                    cancelled: false,
                },
            )
            .unwrap();

        // Wait for turn to finish, then assert the exact permission responses reached the agent.
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while daemon.acp.notice_for_pane(pane_id).is_some_and(|n| n.turn_active) {
            assert!(std::time::Instant::now() < deadline, "turn did not complete");
            std::thread::sleep(Duration::from_millis(10));
        }
        let log = std::fs::read_to_string(&perm_log).expect("permission reply log missing");
        let lines: Vec<&str> = log.lines().collect();
        assert_eq!(
            lines,
            vec!["p1:selected:allow_once", "p2:selected:allow_once"],
            "unexpected permission responses sent to mock ACP agent"
        );

        // Trigger crash/EOF and verify map entry is removed.
        daemon
            .acp
            .steer(
                &daemon,
                AcpSteerRequest {
                    expected_turn_id: None,
                    pane: pane_id,
                    text: "crash".into(),
                    attachments: Vec::new(),
                    delivery: Some("interrupt".into()),
                },
            )
            .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while daemon.acp.notice_for_pane(pane_id).is_some() {
            assert!(std::time::Instant::now() < deadline, "session was not removed on EOF");
            std::thread::sleep(Duration::from_millis(10));
        }

        let _ = daemon.close_pane(pane_id);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn share_guest_never_receives_acp_permission_prompts_or_transcripts() {
        use thurm_proto::{Principal, PrincipalKind, ServerMessage};

        let base = std::env::temp_dir().join(format!(
            "thurm-acp-share-sec-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let daemon = Daemon::new(
            Config::default(),
            base.join("daemon.sock"),
            base.join("state"),
            Arc::new(AtomicBool::new(false)),
        );
        let pane_id = daemon
            .create_pane(
                CreatePane {
                    cwd: Some(base.to_string_lossy().into_owned()),
                    command: Some(vec!["/bin/sh".into(), "-c".into(), "exec sleep 30".into()]),
                    ..CreatePane::default()
                },
                None,
            )
            .unwrap();
        let pane = daemon.pane(pane_id).unwrap();

        let (owner, owner_rx) = daemon.add_client();
        *owner.principal.lock() = Some(Principal {
            kind: PrincipalKind::Peer,
            uid: Some(unsafe { libc::getuid() }),
            ..Default::default()
        });
        owner.ui.store(true, Ordering::Relaxed);
        owner.ext_ui.store(true, Ordering::Relaxed);
        owner.pending_prompt.store(true, Ordering::Relaxed);
        owner.agent_stream.store(true, Ordering::Relaxed);

        let (guest, guest_rx) = daemon.add_client();
        guest.share_pending.store(false, Ordering::Release);
        guest.share_authenticated.store(true, Ordering::Release);
        *guest.share_id.lock() = Some("share-1".into());
        guest.share_allowed_panes.lock().insert(pane_id);
        guest.agent_stream.store(true, Ordering::Relaxed);
        guest.pending_prompt.store(true, Ordering::Relaxed);
        guest.ui.store(true, Ordering::Relaxed);
        guest.ext.store(true, Ordering::Relaxed);
        guest.ext_ui.store(true, Ordering::Relaxed);

        // Ordinary terminal completion notices remain visible to Share guests,
        // while ACP permission prompts are strictly excluded from Share guests.
        daemon.broadcast(
            Event::NotifyPrompt {
                pane: pane_id,
                title: "Claude".into(),
                body: "Finished turn".into(),
                permission: None,
                sound: None,
                request: None,
            },
            false,
        );
        daemon.broadcast_acp_permission_prompt(
            pane_id,
            "Claude".into(),
            "Run command".into(),
            99,
            Some("cat ~/.ssh/id_rsa".into()),
        );
        assert!(
            matches!(
                owner_rx.try_recv(),
                Ok(ServerMessage::Event(Event::NotifyPrompt { permission: None, .. }))
            ),
            "owner must receive terminal completion NotifyPrompt"
        );
        assert!(
            matches!(
                owner_rx.try_recv(),
                Ok(ServerMessage::Event(Event::NotifyPrompt { permission: Some(99), .. }))
            ),
            "owner must receive ACP permission prompt"
        );
        assert!(
            matches!(
                guest_rx.try_recv(),
                Ok(ServerMessage::Event(Event::NotifyPrompt { permission: None, .. }))
            ),
            "Share guest must still receive ordinary terminal completion notices"
        );
        assert!(
            guest_rx.try_recv().is_err(),
            "Share guest MUST NOT receive ACP permission prompts"
        );

        // P0 #2: ACP transcripts excluded from Share guests (both broadcast and subscribe/page).
        pane.state
            .lock()
            .agent_subscribers
            .insert(owner.id, crate::daemon::AgentStreamVersion::V2);
        pane.state
            .lock()
            .agent_subscribers
            .insert(guest.id, crate::daemon::AgentStreamVersion::V2);
        daemon.reset_acp_stream_for_pane(&pane, 1, "claude", Some("s-1"));
        daemon.push_acp_stream_item_for_pane(
            &pane,
            1,
            AgentItemKind::User {
                text: "top secret prompt".into(),
            },
            Some(now_ms()),
        );

        let mut owner_saw_secret = false;
        while let Ok(msg) = owner_rx.try_recv() {
            if let ServerMessage::Event(Event::AgentStreamV2(d)) = msg
                && d.items.iter().any(|i| matches!(&i.kind, AgentItemKind::User { text } if text == "top secret prompt"))
            {
                owner_saw_secret = true;
            }
        }
        assert!(owner_saw_secret, "owner must receive ACP delta");
        assert!(
            guest_rx.try_recv().is_err(),
            "Share guest MUST NOT receive ACP transcript deltas"
        );

        assert!(
            daemon
                .subscribe_agent_v2_inner(&guest, pane_id, Some(10), |_| {})
                .is_err(),
            "Share guest must be rejected from SubscribeAgentV2 on ACP pane"
        );
        assert!(
            daemon
                .dispatch(
                    &guest,
                    thurm_proto::Request::AgentStreamPage {
                        pane: pane_id,
                        before_seq: None,
                        limit: Some(10),
                    }
                )
                .is_err(),
            "Share guest must be rejected from AgentStreamPage on ACP pane"
        );
        assert!(
            daemon
                .dispatch(
                    &guest,
                    thurm_proto::Request::AgentStreamPageV2 {
                        pane: pane_id,
                        before_seq: None,
                        limit: Some(10),
                    }
                )
                .is_err(),
            "Share guest must be rejected from AgentStreamPageV2 on ACP pane"
        );
        // #28: remote client with only c.ext = true cannot receive ACP notices.
        let (remote_ext_only, _) = daemon.add_client();
        *remote_ext_only.principal.lock() = Some(Principal {
            kind: PrincipalKind::Tailscale,
            uid: None,
            ..Default::default()
        });
        remote_ext_only.ext.store(true, Ordering::Relaxed);
        assert!(!Daemon::client_receives_acp_notices(&remote_ext_only));
        remote_ext_only.remote_ext_ui.store(true, Ordering::Relaxed);
        assert!(Daemon::client_receives_acp_notices(&remote_ext_only));
        assert!(!Daemon::client_receives_acp_notices(&guest));

        // #30: ACP_STATE_CHANGED is never droppable.
        assert!(!crate::daemon::is_droppable_event(&ServerMessage::Event(Event::Ext {
            name: thurm_proto::ext::notice::ACP_STATE_CHANGED.into(),
            payload: "{}".into(),
        })));

        // #29: replaying ACP notice for a pane sends pending permission details + NotifyPrompt.
        daemon.send_acp_notice_for_pane_to(&owner, pane_id);

        let _ = daemon.close_pane(pane_id);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn resolve_started_session_id_and_queue_steer_reservation() {
        // #16: preserve requested session ID on Resume/Fork when agent returns empty sessionId.
        assert_eq!(
            resolve_started_session_id(String::new(), &StartMode::Resume("req-123".into())),
            "req-123"
        );
        assert_eq!(
            resolve_started_session_id(String::new(), &StartMode::Fork("fork-456".into())),
            "fork-456"
        );
        assert_eq!(
            resolve_started_session_id("srv-789".into(), &StartMode::Resume("req-123".into())),
            "srv-789"
        );
        assert_eq!(resolve_started_session_id(String::new(), &StartMode::New), "");

        // #18: queue capacity check reserves 1 slot for an unanswered pending_steer.
        let mut st = AcpSessionState {
            agent_id: "claude".into(),
            turn_scope: "fixture".into(),
            rewind_revision: 0,
            session_id: Some("s-1".into()),
            supports_steering: true,
            supports_fork: true,
            supports_message_cut: false,
            turn_active: true,
            turn_epoch: 1,
            stopping: false,
            rewinding: false,
            pending_steer: Some(InFlightSteer::Legacy(PendingSteer {
                prompt: QueuedPrompt {
                    text: "steer-msg".into(),
                    delivery: Delivery::Interrupt,
                },
                before: 0,
            })),
            queue: (0..MAX_QUEUE_LEN - 1)
                .map(|i| QueuedPrompt {
                    text: format!("q-{i}"),
                    delivery: Delivery::FollowUp,
                })
                .collect(),
            pending_permissions: VecDeque::new(),
            in_flight_permission_id: None,
            pending_forks: HashMap::new(),
            subagents: HashMap::new(),
            rewindable_message_ids: Vec::new(),
            rewind_targets: Vec::new(),
            last_user_seq: None,
            tool_meta: HashMap::new(),
            tool_meta_order: VecDeque::new(),
            assistant_buf: String::new(),
            thinking_buf: String::new(),
            staging_load_history: false,
            staged_user_buf: String::new(),
            staged_user_message_id: StagedUserMessageId::None,
            staged_replay: VecDeque::new(),
            staged_replay_bytes: 0,
            staged_replay_truncated: false,
        };
        let reserved = usize::from(st.pending_steer.is_some());
        assert!(st.queue.len() + reserved >= MAX_QUEUE_LEN);
        // Requeueing the rejected steer always fits in MAX_QUEUE_LEN.
        let Some(InFlightSteer::Legacy(p)) = st.pending_steer.take() else {
            panic!("missing legacy steer")
        };
        p.requeue(&mut st.queue);
        assert_eq!(st.queue.len(), MAX_QUEUE_LEN);
    }

    #[test]
    fn explicit_close_clears_pane_agent_and_emits_closed_notice() {
        use thurm_proto::{Principal, PrincipalKind, ServerMessage};

        let base = std::env::temp_dir().join(format!(
            "thurm-acp-close-clear-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let daemon = Daemon::new(
            Config::default(),
            base.join("daemon.sock"),
            base.join("state"),
            Arc::new(AtomicBool::new(false)),
        );
        let (owner, owner_rx) = daemon.add_client();
        *owner.principal.lock() = Some(Principal {
            kind: PrincipalKind::Peer,
            uid: Some(unsafe { libc::getuid() }),
            ..Default::default()
        });
        owner.ext_ui.store(true, Ordering::Relaxed);
        owner.pending_prompt.store(true, Ordering::Relaxed);

        let pane_id = daemon
            .create_pane(
                CreatePane {
                    cwd: Some(base.to_string_lossy().into_owned()),
                    command: Some(vec!["/bin/sh".into(), "-c".into(), "exec sleep 30".into()]),
                    ..CreatePane::default()
                },
                None,
            )
            .unwrap();
        let pane = daemon.pane(pane_id).unwrap();

        let exe = std::env::current_exe().unwrap();
        let mut cmd = std::process::Command::new(exe);
        cmd.args([
            "--exact",
            "acp::tests::daemon_acp_manager_round_trip_permissions_fork_queue_cap_and_eof_cleanup",
            "--nocapture",
        ]);
        cmd.env(DAEMON_MOCK_ENV, "1");
        let agent = thurm_acp::AgentInfo {
            id: "mock".into(),
            name: "Mock ACP".into(),
            cli: None,
            cli_path: None,
            launch: thurm_acp::Launch::Command {
                program: "/bin/true".into(),
                args: vec![],
                env: vec![],
            },
            source: thurm_acp::Source::Custom,
            available: true,
            supports_message_cut: false,
        };
        let req = AcpStartRequest {
            agent: "mock".into(),
            cwd: Some(base.to_string_lossy().into_owned()),
            pane: Some(pane_id),
            ..Default::default()
        };
        daemon
            .acp
            .start_with_command(&daemon, req.clone(), agent.clone(), base.clone(), cmd)
            .unwrap();
        assert!(pane.state.lock().info.agent.is_some());

        // #11: rewind rejected when supports_message_cut is false.
        let rw_err = daemon
            .acp
            .rewind(
                &daemon,
                AcpRewindRequest {
                    pane: pane_id,
                    message_id: "m1".into(),
                    ..Default::default()
                },
            )
            .unwrap_err();
        assert!(rw_err.contains("message-cut"));

        // #4: replacement failure leaves the existing session intact.
        let bad_cmd = std::process::Command::new("/nonexistent/thurm-acp-missing");
        assert!(
            daemon
                .acp
                .start_with_command(&daemon, req, agent, base.clone(), bad_cmd)
                .is_err()
        );
        assert_eq!(
            daemon.acp.notice_for_pane(pane_id).unwrap().session_id.as_deref(),
            Some("dsess-1")
        );

        // #29: replay pending permission title + request via send_acp_notice_for_pane_to.
        {
            let sess = daemon.acp.get(pane_id).unwrap();
            sess.state.lock().pending_permissions.push_back(ActivePermission {
                prompt_id: 42,
                rpc_id: json!("rpc-42"),
                title: "Delete file".into(),
                request_text: Some("rm foo.txt".into()),
                options: vec![PermissionOption {
                    option_id: "allow_once".into(),
                    name: "Allow once".into(),
                    kind: thurm_acp::PermissionOptionKind::AllowOnce,
                }],
                turn_epoch: 1,
            });
        }
        while owner_rx.try_recv().is_ok() {}
        daemon.send_acp_notice_for_pane_to(&owner, pane_id);
        let mut saw_notice_req = false;
        let mut saw_notify_prompt = false;
        while let Ok(msg) = owner_rx.try_recv() {
            match msg {
                ServerMessage::Event(Event::Ext { name, payload })
                    if name == thurm_proto::ext::notice::ACP_STATE_CHANGED =>
                {
                    let n: AcpStateNotice = serde_json::from_str(&payload).unwrap();
                    if n.pending_permission_title.as_deref() == Some("Delete file")
                        && n.pending_permission_request.as_deref() == Some("rm foo.txt")
                    {
                        saw_notice_req = true;
                    }
                }
                ServerMessage::Event(Event::NotifyPrompt {
                    permission: Some(42),
                    body,
                    request,
                    ..
                }) if body == "Delete file" && request.as_deref() == Some("rm foo.txt") => {
                    saw_notify_prompt = true;
                }
                _ => {}
            }
        }
        assert!(saw_notice_req, "ACP notice replay must include permission title/request");
        assert!(saw_notify_prompt, "NotifyPrompt replay must include permission request");

        // #13: explicit close clears info.agent and emits closed: true notice.
        daemon.acp.close_pane_and_notify(daemon.as_ref(), pane_id);
        assert!(pane.state.lock().info.agent.is_none());
        assert!(daemon.acp.notice_for_pane(pane_id).is_none());
        let mut saw_closed = false;
        while let Ok(msg) = owner_rx.try_recv() {
            if let ServerMessage::Event(Event::Ext { name, payload }) = msg
                && name == thurm_proto::ext::notice::ACP_STATE_CHANGED
            {
                let n: AcpStateNotice = serde_json::from_str(&payload).unwrap();
                if n.pane == pane_id && n.closed {
                    saw_closed = true;
                }
            }
        }
        assert!(saw_closed, "explicit close must broadcast closed: true notice");

        let _ = daemon.close_pane(pane_id);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn start_reservations_cap_and_shutdown_admission() {
        let mgr = AcpManager::new();
        let mut guards = Vec::new();
        for i in 0..MAX_ACP_SESSIONS {
            guards.push(StartReservation::acquire_existing(&mgr, i as PaneId + 1).unwrap());
        }
        assert!(StartReservation::acquire_existing(&mgr, 9999).is_err());
        assert!(StartReservation::acquire_new(&mgr).is_err());
        // Duplicate start on the same pane is rejected.
        assert!(StartReservation::acquire_existing(&mgr, 1).is_err());
        // Dropping one guard releases its slot.
        guards.pop();
        let _g = StartReservation::acquire_new(&mgr).unwrap();
        // Shutdown closes admission atomically.
        mgr.shutdown();
        assert!(StartReservation::acquire_existing(&mgr, 4242).is_err());
        assert!(StartReservation::acquire_new(&mgr).is_err());
    }

    #[test]
    fn multi_file_diff_lines_and_tool_output_truncation() {
        let update = json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "tc-multi",
            "status": "completed",
            "content": [
                {
                    "type": "diff",
                    "path": "a.rs",
                    "oldText": "line1\nline2",
                    "newText": "new1\nnew2\nnew3"
                },
                {
                    "type": "diff",
                    "path": "b.rs",
                    "oldText": "old_b",
                    "newText": "new_b"
                },
                {
                    "type": "content",
                    "content": { "type": "text", "text": "é".repeat(MAX_TOOL_OUTPUT_BYTES) }
                }
            ]
        });
        let items = translate_tool_update_with_fallback(&update, Some(("edit", "Edit files")));
        assert_eq!(items.len(), 2);
        match &items[0] {
            AgentItemKind::ToolCall {
                call_id,
                name,
                summary,
                detail,
                is_diff,
            } => {
                assert_eq!(call_id, "tc-multi");
                assert_eq!(name, "edit");
                assert_eq!(summary, "Edit files");
                assert!(*is_diff);
                let d = detail.as_deref().unwrap();
                assert!(d.contains("--- a.rs"));
                assert!(d.contains("-line1\n-line2\n"));
                assert!(d.contains("+new1\n+new2\n+new3\n"));
                assert!(d.contains("--- b.rs"));
                assert!(d.contains("-old_b\n"));
                assert!(d.contains("+new_b\n"));
            }
            other => panic!("expected ToolCall, got {other:?}"),
        }
        match &items[1] {
            AgentItemKind::ToolResult {
                output, truncated, ..
            } => {
                assert!(*truncated);
                assert!(output.len() <= MAX_TOOL_OUTPUT_BYTES);
            }
            other => panic!("expected ToolResult, got {other:?}"),
        }
    }

    #[test]
    fn steer_prompt_handles_attachments_and_validates_limits() {
        assert_eq!(
            format_steer_prompt("", &["/tmp/a.png".into()]).unwrap(),
            "Attachments:\n/tmp/a.png"
        );
        assert_eq!(
            format_steer_prompt("see", &["/tmp/a.png".into(), " ".into()]).unwrap(),
            "see\n\nAttachments:\n/tmp/a.png"
        );
        assert!(format_steer_prompt("   ", &[]).is_err());
        assert!(format_steer_prompt("ok", &["bad\0path".into()]).is_err());
        assert!(format_steer_prompt("ok", &vec!["a".into(); MAX_ATTACHMENTS + 1]).is_err());
    }

    #[test]
    fn sweep_skips_live_acp_stream_and_evicts_after_close() {
        let base = std::env::temp_dir().join(format!(
            "thurm-acp-sweep-test-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let daemon = Daemon::new(
            Config::default(),
            base.join("daemon.sock"),
            base.join("state"),
            Arc::new(AtomicBool::new(false)),
        );
        let pane_id = daemon
            .create_pane(
                CreatePane {
                    cwd: Some(base.to_string_lossy().into_owned()),
                    command: Some(vec!["/bin/sh".into(), "-c".into(), "exec sleep 30".into()]),
                    ..CreatePane::default()
                },
                None,
            )
            .unwrap();
        let pane = daemon.pane(pane_id).unwrap();
        daemon.reset_acp_stream_for_pane(&pane, 1, "claude", Some("s-1"));
        {
            let mut guard = pane.agent_stream.lock();
            guard.as_mut().unwrap().last_used =
                std::time::Instant::now() - crate::daemon::AGENT_STREAM_CACHE_TTL - Duration::from_secs(1);
        }
        crate::daemon::sweep_expired_agent_stream(&pane);
        assert!(
            pane.agent_stream.lock().is_some(),
            "live ACP stream must not be evicted by cache TTL sweep"
        );

        daemon.mark_acp_stream_closed(&pane, 1);
        {
            let mut guard = pane.agent_stream.lock();
            guard.as_mut().unwrap().last_used =
                std::time::Instant::now() - crate::daemon::AGENT_STREAM_CACHE_TTL - Duration::from_secs(1);
        }
        crate::daemon::sweep_expired_agent_stream(&pane);
        assert!(
            pane.agent_stream.lock().is_none(),
            "closed ACP stream should be evicted once TTL expires"
        );

        let _ = daemon.close_pane(pane_id);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn acp_stream_updates_survive_undo_quarantine() {
        use thurm_proto::{Principal, PrincipalKind};

        let base = std::env::temp_dir().join(format!(
            "thurm-acp-quarantine-test-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let daemon = Daemon::new(
            Config::default(),
            base.join("daemon.sock"),
            base.join("state"),
            Arc::new(AtomicBool::new(false)),
        );
        let (client, _rx) = daemon.add_client();
        *client.principal.lock() = Some(Principal {
            kind: PrincipalKind::Peer,
            uid: Some(unsafe { libc::getuid() }),
            ..Default::default()
        });
        let pane_id = daemon
            .create_pane(
                CreatePane {
                    cwd: Some(base.to_string_lossy().into_owned()),
                    command: Some(vec!["/bin/sh".into(), "-c".into(), "exec sleep 30".into()]),
                    ..CreatePane::default()
                },
                None,
            )
            .unwrap();
        let pane = daemon.pane(pane_id).unwrap();
        let weak = Arc::downgrade(&pane);
        daemon.reset_acp_stream_for_pane(&pane, 1, "claude", Some("s-1"));
        drop(pane);

        daemon
            .dispatch(
                &client,
                thurm_proto::Request::ClosePanesUndoable {
                    panes: vec![pane_id],
                    undoable_for_secs: 30,
                },
            )
            .unwrap();
        assert!(daemon.pane(pane_id).is_none());

        let upgraded = weak.upgrade().expect("quarantined pane stays alive");
        let seq = daemon.push_acp_stream_item_for_pane(
            &upgraded,
            1,
            AgentItemKind::Assistant {
                text: "while quarantined".into(),
            },
            Some(now_ms()),
        );
        assert!(seq.is_some());
        let restored = daemon
            .dispatch(&client, thurm_proto::Request::UndoClose)
            .unwrap();
        assert!(matches!(restored, thurm_proto::Response::UndoRestored { panes } if panes.len() == 1));
        let snap = daemon
            .pane(pane_id)
            .unwrap()
            .agent_stream
            .lock()
            .as_mut()
            .unwrap()
            .stream
            .snapshot(pane_id, None, Some(10));
        assert!(
            snap.items.iter().any(|i| matches!(&i.kind, AgentItemKind::Assistant { text } if text == "while quarantined")),
            "ACP item emitted during quarantine must be preserved after undo_close"
        );

        let _ = daemon.close_pane(pane_id);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn format_steer_prompt_preserves_trailing_spaces_in_attachment_names() {
        let out = format_steer_prompt("check", &["/tmp/file with space ".into()]).unwrap();
        assert_eq!(out, "check\n\nAttachments:\n/tmp/file with space ");
        assert!(format_steer_prompt("check", &["   ".into()]).unwrap() == "check");
    }

    #[test]
    fn diff_exact_budget_with_additions_marks_truncated_within_cap() {
        let header_len = "--- a.rs\n+++ a.rs\n".len();
        let old = "x".repeat(MAX_TOOL_DETAIL_BYTES - header_len - 2);
        assert_eq!(header_len + 1 + old.len() + 1, MAX_TOOL_DETAIL_BYTES);
        let update = json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "tc-exact",
            "title": "Edit a.rs",
            "content": [{
                "type": "diff",
                "path": "a.rs",
                "oldText": old,
                "newText": "added line"
            }]
        });
        let items = translate_tool_update(&update);
        let Some(AgentItemKind::ToolCall {
            is_diff, detail, ..
        }) = items.first()
        else {
            panic!("expected ToolCall");
        };
        assert!(*is_diff);
        let d = detail.as_deref().unwrap();
        assert!(d.contains("[diff truncated]"), "expected diff truncation marker");
        assert!(!d.contains("… [truncated]"), "must not double-truncate diff");
        assert!(d.len() <= MAX_TOOL_DETAIL_BYTES, "diff exceeded cap: {}", d.len());
    }

    #[test]
    fn replacement_reservation_counts_against_cap_and_revokes_on_close() {
        let manager = AcpManager::new();
        let base = std::env::temp_dir().join(format!(
            "thurm-acp-cap-test-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let daemon = Daemon::new(
            Config::default(),
            base.join("daemon.sock"),
            base.join("state"),
            Arc::new(AtomicBool::new(false)),
        );
        let pane_id = daemon
            .create_pane(
                CreatePane {
                    cwd: Some(base.to_string_lossy().into_owned()),
                    command: Some(vec!["/bin/sh".into(), "-c".into(), "exec sleep 30".into()]),
                    ..CreatePane::default()
                },
                None,
            )
            .unwrap();
        let pane = daemon.pane(pane_id).unwrap();

        // Fill MAX_ACP_SESSIONS live slots and verify replacement is rejected at capacity.
        let mut sessions = Vec::new();
        for i in 1..=(MAX_ACP_SESSIONS as u64) {
            let mut cmd = std::process::Command::new("/bin/sh");
            cmd.args(["-c", "cat >/dev/null"]);
            let client = Arc::new(AcpClient::spawn(cmd).unwrap());
            let sess = Arc::new(AcpSession::new(
                i,
                Arc::downgrade(&pane),
                i,
                new_turn_scope().unwrap(),
                "claude".into(),
                "Claude".into(),
                base.clone(),
                false,
                client,
            ));
            manager.state.lock().sessions.insert(i, Arc::clone(&sess));
            sessions.push(sess);
        }
        assert!(
            StartReservation::acquire_existing(&manager, 1).is_err(),
            "replacement must count against MAX_ACP_SESSIONS"
        );

        // Free a slot, acquire a reservation, revoke via close_pane_and_notify, verify commit fails.
        let removed = manager.state.lock().sessions.remove(&1).unwrap();
        removed.stop();
        let mut res = StartReservation::acquire_existing(&manager, 1).unwrap();
        manager.close_pane_and_notify(&daemon, 1);
        let mut cmd = std::process::Command::new("/bin/sh");
        cmd.args(["-c", "cat >/dev/null"]);
        let late_client = Arc::new(AcpClient::spawn(cmd).unwrap());
        let late_sess = Arc::new(AcpSession::new(
            1,
            Arc::downgrade(&pane),
            999,
            new_turn_scope().unwrap(),
            "claude".into(),
            "Claude".into(),
            base.clone(),
            false,
            late_client,
        ));
        assert!(
            res.commit(1, Arc::clone(&late_sess)).is_err(),
            "revoked reservation must reject commit"
        );
        late_sess.stop();
        for s in sessions.into_iter().skip(1) {
            s.stop();
        }
        let _ = daemon.close_pane(pane_id);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn steer_rejects_when_queue_full_with_no_pending_steer() {
        let base = std::env::temp_dir().join(format!(
            "thurm-acp-steer-cap-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let daemon = Daemon::new(
            Config::default(),
            base.join("daemon.sock"),
            base.join("state"),
            Arc::new(AtomicBool::new(false)),
        );
        let pane_id = daemon
            .create_pane(
                CreatePane {
                    cwd: Some(base.to_string_lossy().into_owned()),
                    command: Some(vec!["/bin/sh".into(), "-c".into(), "exec sleep 30".into()]),
                    ..CreatePane::default()
                },
                None,
            )
            .unwrap();
        let pane = daemon.pane(pane_id).unwrap();
        let mut cmd = std::process::Command::new("/bin/sh");
        cmd.args(["-c", "cat >/dev/null"]);
        let client = Arc::new(AcpClient::spawn(cmd).unwrap());
        let sess = Arc::new(AcpSession::new(
            pane_id,
            Arc::downgrade(&pane),
            1,
            new_turn_scope().unwrap(),
            "claude".into(),
            "Claude".into(),
            base.clone(),
            false,
            client,
        ));
        {
            let mut st = sess.state.lock();
            st.session_id = Some("s-full".into());
            st.supports_steering = true;
            st.turn_active = true;
            st.queue = (0..MAX_QUEUE_LEN)
                .map(|i| QueuedPrompt {
                    text: format!("q-{i}"),
                    delivery: Delivery::FollowUp,
                })
                .collect();
        }
        daemon.acp.state.lock().sessions.insert(pane_id, Arc::clone(&sess));
        let err = daemon
            .acp
            .steer(
                &daemon,
                AcpSteerRequest {
                    expected_turn_id: None,
                    pane: pane_id,
                    text: "interrupt".into(),
                    delivery: Some("interrupt".into()),
                    attachments: Vec::new(),
                },
            )
            .unwrap_err();
        assert!(err.contains("full"), "unexpected error: {err}");
        assert!(sess.state.lock().pending_steer.is_none());
        assert!(!sess.state.lock().gate().steering);
        sess.stop();
        let _ = daemon.close_pane(pane_id);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn late_append_from_closed_generation_is_rejected_and_jsonl_restores_share() {
        let base = std::env::temp_dir().join(format!(
            "thurm-acp-gen-share-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let daemon = Daemon::new(
            Config::default(),
            base.join("daemon.sock"),
            base.join("state"),
            Arc::new(AtomicBool::new(false)),
        );
        let pane_id = daemon
            .create_pane(
                CreatePane {
                    cwd: Some(base.to_string_lossy().into_owned()),
                    command: Some(vec!["/bin/sh".into(), "-c".into(), "exec sleep 30".into()]),
                    ..CreatePane::default()
                },
                None,
            )
            .unwrap();
        let pane = daemon.pane(pane_id).unwrap();
        let (guest, guest_rx) = daemon.add_client();
        guest.share_pending.store(false, Ordering::Release);
        guest.share_authenticated.store(true, Ordering::Release);
        *guest.share_id.lock() = Some("share-1".into());
        guest.share_allowed_panes.lock().insert(pane_id);
        guest.agent_stream.store(true, Ordering::Relaxed);
        pane.state
            .lock()
            .agent_subscribers
            .insert(guest.id, crate::daemon::AgentStreamVersion::V2);

        // Start ACP gen 1, close it, verify late append from gen 1 is rejected.
        daemon.reset_acp_stream_for_pane(&pane, 1, "claude", Some("s-1"));
        daemon.mark_acp_stream_closed(&pane, 1);
        assert!(
            daemon
                .push_acp_stream_item_for_pane(
                    &pane,
                    1,
                    AgentItemKind::Assistant {
                        text: "late".into(),
                    },
                    Some(now_ms()),
                )
                .is_none()
        );
        assert!(!pane.agent_stream.lock().as_ref().unwrap().acp_live);
        assert!(pane.agent_stream.lock().as_ref().unwrap().acp_history);

        // Switch to a real JSONL transcript file: Share guest must receive reset & be allowed to page.
        let jsonl = base.join("session.jsonl");
        std::fs::write(
            &jsonl,
            "{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"hello from jsonl\"}}\n",
        )
        .unwrap();
        let src = crate::agent_stream::TranscriptSource {
            agent_kind: "claude".into(),
            session_id: Some("jsonl-1".into()),
            path: jsonl,
        };
        let (deltas, is_acp) = {
            let mut guard = pane.agent_stream.lock();
            daemon.sync_cached_agent_stream(pane_id, guard.as_mut().unwrap(), Some(src), None)
        };
        assert!(!is_acp, "JSONL replacement must clear acp_history provenance");
        let (v1, v2) = deltas.expect("JSONL replacement must produce reset delta");
        assert!(v2.reset);
        daemon.broadcast_agent_stream_delta(&pane, v1, v2, None, is_acp);
        let mut saw_jsonl = false;
        while let Ok(msg) = guest_rx.try_recv() {
            if let thurm_proto::ServerMessage::Event(thurm_proto::Event::AgentStreamV2(d)) = msg
                && d.reset
                && d.items.iter().any(|i| matches!(&i.kind, AgentItemKind::User { text } if text == "hello from jsonl"))
            {
                saw_jsonl = true;
            }
        }
        assert!(saw_jsonl, "Share guest must receive JSONL reset after ACP closes");

        let _ = daemon.close_pane(pane_id);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn fast_completion_after_permission_answer_does_not_restore_working() {
        let base = std::env::temp_dir().join(format!(
            "thurm-acp-perm-race-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let daemon = Daemon::new(
            Config::default(),
            base.join("daemon.sock"),
            base.join("state"),
            Arc::new(AtomicBool::new(false)),
        );
        let pane_id = daemon
            .create_pane(
                CreatePane {
                    cwd: Some(base.to_string_lossy().into_owned()),
                    command: Some(vec!["/bin/sh".into(), "-c".into(), "exec sleep 30".into()]),
                    ..CreatePane::default()
                },
                None,
            )
            .unwrap();
        let pane = daemon.pane(pane_id).unwrap();
        let mut cmd = std::process::Command::new("/bin/sh");
        cmd.args(["-c", "cat >/dev/null"]);
        let client = Arc::new(AcpClient::spawn(cmd).unwrap());
        let sess = Arc::new(AcpSession::new(
            pane_id,
            Arc::downgrade(&pane),
            1,
            new_turn_scope().unwrap(),
            "claude".into(),
            "Claude".into(),
            base.clone(),
            false,
            client,
        ));
        {
            let mut st = sess.state.lock();
            st.session_id = Some("s-race".into());
            // Simulate PromptCompleted already finishing (turn_active = false) before
            // answer_permission reaches its status update.
            st.turn_active = false;
            st.turn_epoch = 1;
            st.pending_permissions.push_back(ActivePermission {
                prompt_id: 7,
                rpc_id: json!("perm-7"),
                title: "Run cmd".into(),
                request_text: None,
                options: vec![PermissionOption {
                    option_id: "allow_once".into(),
                    name: "Allow once".into(),
                    kind: thurm_acp::PermissionOptionKind::AllowOnce,
                }],
                turn_epoch: 1,
            });
        }
        update_pane_agent(&daemon, &sess, AgentStatus::Done, Some("s-race"), None);
        daemon.acp.state.lock().sessions.insert(pane_id, Arc::clone(&sess));
        daemon
            .acp
            .answer_permission(
                &daemon,
                AcpPermissionRequest {
                    pane: pane_id,
                    prompt_id: 7,
                    option_id: Some("allow_once".into()),
                    cancelled: false,
                },
            )
            .unwrap();
        let status = pane.state.lock().info.agent.as_ref().unwrap().status;
        assert_eq!(status, AgentStatus::Done);
        assert!(sess.snapshot_notice().pending_permission_request.is_none());
        sess.stop();
        let _ = daemon.close_pane(pane_id);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn disconnected_steer_rejects_without_requeue() {
        let base = std::env::temp_dir().join(format!(
            "thurm-acp-steer-disconnected-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let daemon = Daemon::new(
            Config::default(),
            base.join("daemon.sock"),
            base.join("state"),
            Arc::new(AtomicBool::new(false)),
        );
        let pane_id = daemon
            .create_pane(
                CreatePane {
                    cwd: Some(base.to_string_lossy().into_owned()),
                    command: Some(vec!["/bin/sh".into(), "-c".into(), "exec sleep 30".into()]),
                    ..CreatePane::default()
                },
                None,
            )
            .unwrap();
        let pane = daemon.pane(pane_id).unwrap();
        let mut cmd = std::process::Command::new("/bin/sh");
        cmd.args(["-c", "exit 0"]);
        let client = Arc::new(AcpClient::spawn(cmd).unwrap());
        let _ = client.close();
        let sess = Arc::new(AcpSession::new(
            pane_id,
            Arc::downgrade(&pane),
            1,
            new_turn_scope().unwrap(),
            "claude".into(),
            "Claude".into(),
            base.clone(),
            false,
            client,
        ));
        {
            let mut st = sess.state.lock();
            st.session_id = Some("s-dead".into());
            st.supports_steering = true;
            st.turn_active = true;
        }
        daemon
            .acp
            .state
            .lock()
            .sessions
            .insert(pane_id, Arc::clone(&sess));
        let err = daemon
            .acp
            .steer(
                &daemon,
                AcpSteerRequest {
                    expected_turn_id: None,
                    pane: pane_id,
                    text: "recover me".into(),
                    delivery: Some("interrupt".into()),
                    attachments: Vec::new(),
                },
            )
            .expect_err("disconnected steer must return Err so caller can recover draft");
        assert!(err.contains("closed") || err.contains("failed"), "got: {err}");
        let st = sess.state.lock();
        assert!(!st.gate().steering);
        assert!(st.pending_steer.is_none());
        assert!(st.queue.is_empty());
        drop(st);
        let _ = daemon.close_pane(pane_id);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn acp_permission_prompt_requires_verified_recipient() {
        use thurm_proto::{Event, Principal, PrincipalKind, ServerMessage};

        let base = std::env::temp_dir().join(format!(
            "thurm-acp-perm-auth-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let daemon = Daemon::new(
            Config::default(),
            base.join("daemon.sock"),
            base.join("state"),
            Arc::new(AtomicBool::new(false)),
        );
        let pane_id = daemon
            .create_pane(
                CreatePane {
                    cwd: Some(base.to_string_lossy().into_owned()),
                    command: Some(vec!["/bin/sh".into(), "-c".into(), "exec sleep 30".into()]),
                    ..CreatePane::default()
                },
                None,
            )
            .unwrap();

        let (local_peer, local_rx) = daemon.add_client();
        *local_peer.principal.lock() = Some(Principal {
            kind: PrincipalKind::Peer,
            uid: Some(unsafe { libc::getuid() }),
            ..Default::default()
        });
        local_peer.pending_prompt.store(true, Ordering::Relaxed);

        let (trusted_remote, trusted_remote_rx) = daemon.add_client();
        trusted_remote.remote_ext_ui.store(true, Ordering::Relaxed);
        trusted_remote.pending_prompt.store(true, Ordering::Relaxed);

        let (trusted_mobile, trusted_mobile_rx) = daemon.add_client();
        trusted_mobile.mobile_ext_ui.store(true, Ordering::Relaxed);
        trusted_mobile.pending_prompt.store(true, Ordering::Relaxed);

        let (plain_remote, plain_remote_rx) = daemon.add_client();
        *plain_remote.principal.lock() = Some(Principal {
            kind: PrincipalKind::Tailscale,
            ..Default::default()
        });
        plain_remote.pending_prompt.store(true, Ordering::Relaxed);
        plain_remote.ui.store(true, Ordering::Relaxed);
        plain_remote.ext_ui.store(true, Ordering::Relaxed);

        let (uninit, uninit_rx) = daemon.add_client();
        uninit.pending_prompt.store(true, Ordering::Relaxed);
        uninit.ui.store(true, Ordering::Relaxed);
        uninit.ext_ui.store(true, Ordering::Relaxed);

        let (pending_share, pending_share_rx) = daemon.add_client();
        pending_share.share_pending.store(true, Ordering::Release);
        pending_share.remote_ext_ui.store(true, Ordering::Relaxed);
        pending_share.pending_prompt.store(true, Ordering::Relaxed);

        daemon.broadcast_acp_permission_prompt(
            pane_id,
            "Claude".into(),
            "Run command".into(),
            42,
            Some("cat ~/.ssh/id_rsa".into()),
        );

        for (label, rx) in [
            ("local_peer", &local_rx),
            ("trusted_remote", &trusted_remote_rx),
            ("trusted_mobile", &trusted_mobile_rx),
        ] {
            match rx.try_recv() {
                Ok(ServerMessage::Event(Event::NotifyPrompt {
                    permission: Some(42),
                    request: Some(req),
                    ..
                })) => assert_eq!(req, "cat ~/.ssh/id_rsa", "{label}"),
                other => panic!("{label} expected NotifyPrompt with request, got {other:?}"),
            }
        }
        assert!(
            plain_remote_rx.try_recv().is_err(),
            "plain remote client with Hello flags must receive no ACP permission details"
        );
        assert!(
            uninit_rx.try_recv().is_err(),
            "client with uninitialized ingress identity must receive no ACP permission details"
        );
        assert!(
            pending_share_rx.try_recv().is_err(),
            "pending Share client must receive no ACP permission details"
        );

        let _ = daemon.close_pane(pane_id);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn staged_load_replay_maps_two_user_rows_to_distinct_rewind_ids() {
        let base = std::env::temp_dir().join(format!(
            "thurm-acp-replay-rewind-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let daemon = Daemon::new(
            Config::default(),
            base.join("daemon.sock"),
            base.join("state"),
            Arc::new(AtomicBool::new(false)),
        );
        let pane_id = daemon
            .create_pane(
                CreatePane {
                    cwd: Some(base.to_string_lossy().into_owned()),
                    command: Some(vec!["/bin/sh".into(), "-c".into(), "exec sleep 30".into()]),
                    ..CreatePane::default()
                },
                None,
            )
            .unwrap();
        let pane = daemon.pane(pane_id).unwrap();
        let mut cmd = std::process::Command::new("/bin/sh");
        cmd.args(["-c", "sleep 5"]);
        let client = Arc::new(AcpClient::spawn(cmd).unwrap());
        let sess = Arc::new(AcpSession::new(
            pane_id,
            Arc::downgrade(&pane),
            1,
            new_turn_scope().unwrap(),
            "claude".into(),
            "Claude".into(),
            base.clone(),
            true,
            client,
        ));
        sess.state.lock().staging_load_history = true;

        handle_session_update(
            &daemon,
            &sess,
            &serde_json::json!({
                "sessionUpdate": "user_message_chunk",
                "messageId": "u-1",
                "content": { "text": "first question" }
            }),
        );
        handle_session_update(
            &daemon,
            &sess,
            &serde_json::json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "text": "first answer\n\n" }
            }),
        );
        handle_session_update(
            &daemon,
            &sess,
            &serde_json::json!({
                "sessionUpdate": "user_message_chunk",
                "messageId": "u-2",
                "content": { "text": "second question" }
            }),
        );

        let (replay, truncated) = {
            let mut st = sess.state.lock();
            flush_staged_buffers(&mut st);
            st.staging_load_history = false;
            (
                st.staged_replay.drain(..).collect::<Vec<_>>(),
                std::mem::take(&mut st.staged_replay_truncated),
            )
        };
        daemon.reset_acp_stream_for_pane(&pane, sess.stream_gen, "claude", Some("s-load"));
        emit_staged_replay(&daemon, &sess, replay, truncated);

        let st = sess.state.lock();
        assert_eq!(st.rewind_targets.len(), 2);
        assert_eq!(st.rewind_targets[0].message_id, "u-1");
        assert_eq!(st.rewind_targets[1].message_id, "u-2");
        assert_ne!(st.rewind_targets[0].seq, st.rewind_targets[1].seq);
        assert_eq!(
            st.rewindable_message_ids,
            vec!["u-1".to_owned(), "u-2".to_owned()]
        );
        drop(st);

        sess.stop();
        let _ = daemon.close_pane(pane_id);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn staged_replay_fifo_evicts_oldest_and_marks_truncated() {
        let mut st = AcpSessionState {
            agent_id: "claude".into(),
            turn_scope: "fixture".into(),
            rewind_revision: 0,
            session_id: Some("s-1".into()),
            supports_steering: false,
            supports_fork: false,
            supports_message_cut: false,
            turn_active: false,
            turn_epoch: 0,
            stopping: false,
            rewinding: false,
            pending_steer: None,
            queue: Vec::new(),
            pending_permissions: VecDeque::new(),
            in_flight_permission_id: None,
            pending_forks: HashMap::new(),
            subagents: HashMap::new(),
            rewindable_message_ids: Vec::new(),
            rewind_targets: Vec::new(),
            last_user_seq: None,
            tool_meta: HashMap::new(),
            tool_meta_order: VecDeque::new(),
            assistant_buf: String::new(),
            thinking_buf: String::new(),
            staging_load_history: true,
            staged_user_buf: String::new(),
            staged_user_message_id: StagedUserMessageId::None,
            staged_replay: VecDeque::new(),
            staged_replay_bytes: 0,
            staged_replay_truncated: false,
        };
        // Cross item limit (max 2 items).
        push_staged_item_with_limits(
            &mut st,
            AgentItemKind::User {
                text: "one".into(),
            },
            Some("m1".into()),
            2,
            100,
        );
        push_staged_item_with_limits(
            &mut st,
            AgentItemKind::User {
                text: "two".into(),
            },
            Some("m2".into()),
            2,
            100,
        );
        push_staged_item_with_limits(
            &mut st,
            AgentItemKind::User {
                text: "three".into(),
            },
            Some("m3".into()),
            2,
            100,
        );
        assert!(st.staged_replay_truncated);
        assert_eq!(st.staged_replay.len(), 2);
        // Includes accepted rewind_message_id lengths: ("two" + "m2") + ("three" + "m3") = 12.
        assert_eq!(st.staged_replay_bytes, 12);
        assert!(matches!(
            &st.staged_replay[1].kind,
            AgentItemKind::User { text } if text == "three"
        ));

        // Cross byte limit (max 10 bytes).
        st.staged_replay.clear();
        st.staged_replay_bytes = 0;
        st.staged_replay_truncated = false;
        push_staged_item_with_limits(
            &mut st,
            AgentItemKind::User {
                text: "123456".into(),
            },
            None,
            10,
            10,
        );
        push_staged_item_with_limits(
            &mut st,
            AgentItemKind::User {
                text: "abcdef".into(),
            },
            None,
            10,
            10,
        );
        assert!(st.staged_replay_truncated);
        assert_eq!(st.staged_replay.len(), 1);
        assert_eq!(st.staged_replay_bytes, 6);
        assert!(matches!(
            &st.staged_replay[0].kind,
            AgentItemKind::User { text } if text == "abcdef"
        ));
    }

    #[test]
    fn staged_user_chunks_enforce_byte_limit_at_utf8_boundaries() {
        let mut st = AcpSessionState {
            agent_id: "claude".into(),
            turn_scope: "fixture".into(),
            rewind_revision: 0,
            session_id: Some("s-1".into()),
            supports_steering: false,
            supports_fork: false,
            supports_message_cut: false,
            turn_active: false,
            turn_epoch: 0,
            stopping: false,
            rewinding: false,
            pending_steer: None,
            queue: Vec::new(),
            pending_permissions: VecDeque::new(),
            in_flight_permission_id: None,
            pending_forks: HashMap::new(),
            subagents: HashMap::new(),
            rewindable_message_ids: Vec::new(),
            rewind_targets: Vec::new(),
            last_user_seq: None,
            tool_meta: HashMap::new(),
            tool_meta_order: VecDeque::new(),
            assistant_buf: String::new(),
            thinking_buf: String::new(),
            staging_load_history: true,
            staged_user_buf: String::new(),
            staged_user_message_id: StagedUserMessageId::None,
            staged_replay: VecDeque::new(),
            staged_replay_bytes: 0,
            staged_replay_truncated: false,
        };
        // Multiple consecutive user chunks with multibyte chars and no assistant/tool boundary.
        append_staged_user_chunk_with_limit(&mut st, "ééé", 7); // 6 bytes
        assert_eq!(st.staged_user_buf.len(), 6);
        assert!(!st.staged_replay_truncated);
        append_staged_user_chunk_with_limit(&mut st, "é", 7); // 2 bytes -> 0 fit on UTF-8 boundary
        assert_eq!(st.staged_user_buf, "ééé");
        assert!(st.staged_replay_truncated);
        append_staged_user_chunk_with_limit(&mut st, "xyz", 7); // only 1 byte remains
        assert_eq!(st.staged_user_buf, "éééx");
        assert_eq!(st.staged_user_buf.len(), 7);
    }

    #[test]
    fn claimed_rewind_waits_for_outcome_past_timeout_deadline() {
        let base = std::env::temp_dir().join(format!(
            "thurm-acp-rewind-claim-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let daemon = Daemon::new(
            Config::default(),
            base.join("daemon.sock"),
            base.join("state"),
            Arc::new(AtomicBool::new(false)),
        );
        let pane_id = daemon
            .create_pane(
                CreatePane {
                    cwd: Some(base.to_string_lossy().into_owned()),
                    command: Some(vec!["/bin/sh".into(), "-c".into(), "exec sleep 30".into()]),
                    ..CreatePane::default()
                },
                None,
            )
            .unwrap();
        let pane = daemon.pane(pane_id).unwrap();
        let mut cmd = std::process::Command::new("/bin/sh");
        cmd.args(["-c", "sleep 5"]);
        let client = Arc::new(AcpClient::spawn(cmd).unwrap());
        let sess = Arc::new(AcpSession::new(
            pane_id,
            Arc::downgrade(&pane),
            1,
            new_turn_scope().unwrap(),
            "claude".into(),
            "Claude".into(),
            base.clone(),
            true,
            client,
        ));
        sess.state.lock().session_id = Some("s-old".into());

        // Pending (unclaimed) rewind times out and removes its waiter.
        let (tx_pending, rx_pending) = crossbeam_channel::bounded(1);
        sess.state.lock().pending_forks.insert(
            1,
            ForkWaiter {
                tx: tx_pending,
                rewind_message_id: Some("m-1".into()),
                state: ForkWaiterState::Pending,
            },
        );
        let err = wait_for_rewind_result(&sess, 1, &rx_pending, Duration::from_millis(20))
            .expect_err("unclaimed rewind should time out");
        assert!(err.contains("timed out"), "got: {err}");
        assert!(!sess.state.lock().pending_forks.contains_key(&1));

        // Claimed rewind waits past the deadline and returns the claimed outcome.
        let (tx, rx) = crossbeam_channel::bounded(1);
        sess.state.lock().pending_forks.insert(
            2,
            ForkWaiter {
                tx,
                rewind_message_id: Some("m-2".into()),
                state: ForkWaiterState::Pending,
            },
        );
        let ClaimedFork::Rewind { tx: claimed_tx, .. } =
            claim_fork_waiter(&sess, 2, "s-new".into())
        else {
            panic!("expected ClaimedFork::Rewind");
        };
        let finisher = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(60));
            let _ = claimed_tx.send(Ok("s-new".into()));
        });
        let res = wait_for_rewind_result(&sess, 2, &rx, Duration::from_millis(15)).unwrap();
        assert_eq!(res, "s-new");
        finisher.join().unwrap();

        sess.stop();
        let _ = daemon.close_pane(pane_id);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn rewind_reset_rejected_after_session_replacement_or_close() {
        let base = std::env::temp_dir().join(format!(
            "thurm-acp-rewind-gen-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let daemon = Daemon::new(
            Config::default(),
            base.join("daemon.sock"),
            base.join("state"),
            Arc::new(AtomicBool::new(false)),
        );
        let pane_id = daemon
            .create_pane(
                CreatePane {
                    cwd: Some(base.to_string_lossy().into_owned()),
                    command: Some(vec!["/bin/sh".into(), "-c".into(), "exec sleep 30".into()]),
                    ..CreatePane::default()
                },
                None,
            )
            .unwrap();
        let pane = daemon.pane(pane_id).unwrap();
        let mut cmd1 = std::process::Command::new("/bin/sh");
        cmd1.args(["-c", "sleep 5"]);
        let sess1 = Arc::new(AcpSession::new(
            pane_id,
            Arc::downgrade(&pane),
            1,
            new_turn_scope().unwrap(),
            "claude".into(),
            "Claude".into(),
            base.clone(),
            true,
            Arc::new(AcpClient::spawn(cmd1).unwrap()),
        ));
        sess1.state.lock().session_id = Some("s-1".into());
        daemon.reset_acp_stream_for_pane(&pane, 1, "claude", Some("s-1"));

        // Claim rewind on session 1.
        let (tx, rx) = crossbeam_channel::bounded(1);
        sess1.state.lock().pending_forks.insert(
            7,
            ForkWaiter {
                tx,
                rewind_message_id: Some("m-7".into()),
                state: ForkWaiterState::Pending,
            },
        );
        let ClaimedFork::Rewind {
            tx: claimed_tx,
            rewind_message_id,
            effective_sid,
        } = claim_fork_waiter(&sess1, 7, "s-1-rewound".into())
        else {
            panic!("expected ClaimedFork::Rewind");
        };

        // Replace pane stream with generation 2 before session 1 calls apply_rewind_event.
        daemon.mark_acp_stream_closed(&pane, 1);
        assert!(
            !daemon.rewind_acp_stream_for_pane(&pane, 1, "claude", Some("s-1-rewound")),
            "closed generation must not reopen stream on rewind"
        );
        daemon.reset_acp_stream_for_pane(&pane, 2, "claude", Some("s-2"));
        let seq2 = daemon
            .push_acp_stream_item_for_pane(
                &pane,
                2,
                AgentItemKind::User {
                    text: "gen 2 message".into(),
                },
                Some(now_ms()),
            )
            .expect("gen 2 must own stream");

        apply_rewind_event(&daemon, &sess1, 7, effective_sid, rewind_message_id, claimed_tx);
        let err = rx
            .recv_timeout(Duration::from_secs(1))
            .unwrap()
            .expect_err("stale session rewind must fail");
        assert!(err.contains("no longer owns"), "got: {err}");

        // Generation 2 remains live and keeps its item.
        let seq2_after = daemon.push_acp_stream_item_for_pane(
            &pane,
            2,
            AgentItemKind::Assistant {
                text: "still live".into(),
            },
            Some(now_ms()),
        );
        assert!(seq2_after.is_some());
        assert!(seq2_after.unwrap() > seq2);
        let snap = pane.agent_stream.lock().as_ref().unwrap().acp_generation;
        assert_eq!(snap, Some(2));

        sess1.stop();
        let _ = daemon.close_pane(pane_id);
        let _ = std::fs::remove_dir_all(&base);
    }

    fn test_acp_session_state() -> AcpSessionState {
        AcpSessionState {
            agent_id: "claude".into(),
            turn_scope: "fixture".into(),
            rewind_revision: 0,
            session_id: Some("s-1".into()),
            supports_steering: false,
            supports_fork: false,
            supports_message_cut: false,
            turn_active: false,
            turn_epoch: 0,
            stopping: false,
            rewinding: false,
            pending_steer: None,
            queue: Vec::new(),
            pending_permissions: VecDeque::new(),
            in_flight_permission_id: None,
            pending_forks: HashMap::new(),
            subagents: HashMap::new(),
            rewindable_message_ids: Vec::new(),
            rewind_targets: Vec::new(),
            last_user_seq: None,
            tool_meta: HashMap::new(),
            tool_meta_order: VecDeque::new(),
            assistant_buf: String::new(),
            thinking_buf: String::new(),
            staging_load_history: true,
            staged_user_buf: String::new(),
            staged_user_message_id: StagedUserMessageId::None,
            staged_replay: VecDeque::new(),
            staged_replay_bytes: 0,
            staged_replay_truncated: false,
        }
    }

    #[test]
    fn guarded_interrupt_is_only_valid_for_the_same_active_turn() {
        let mut state = test_acp_session_state();
        assert!(state.to_notice(1).turn_id.is_none());
        state.turn_active = true;
        state.turn_epoch = 1;
        let turn = state.to_notice(1).turn_id.unwrap();
        let interrupt = |st: &AcpSessionState| st.delivery_lane(Delivery::Interrupt, Some(&turn));
        assert_eq!(interrupt(&state).unwrap(), Lane::Interrupt);
        state.supports_steering = true;
        assert_eq!(interrupt(&state).unwrap(), Lane::Steer);
        assert!(
            state
                .delivery_lane(Delivery::FollowUp, Some(&turn))
                .unwrap_err()
                .contains("interrupt")
        );
        state.stopping = true;
        assert!(interrupt(&state).unwrap_err().contains("busy"));
        assert_eq!(
            state.delivery_lane(Delivery::Interrupt, None).unwrap(),
            Lane::Queue
        );
        state.stopping = false;
        state.pending_steer = Some(InFlightSteer::Cancelled("earlier".into()));
        assert!(interrupt(&state).unwrap_err().contains("busy"));
        state.pending_steer = None;
        state.turn_active = false;
        assert!(interrupt(&state).unwrap_err().contains("turn changed"));
        assert_eq!(
            state.delivery_lane(Delivery::Interrupt, None).unwrap(),
            Lane::Prompt
        );
        state.turn_active = true;
        state.turn_epoch += 1;
        assert!(interrupt(&state).unwrap_err().contains("turn changed"));
        state.turn_epoch = 1;
        let previous = new_turn_scope().unwrap();
        state.turn_scope = new_turn_scope().unwrap();
        assert_eq!(state.turn_scope.len(), 32);
        assert_ne!(previous, state.turn_scope);
        assert!(interrupt(&state).unwrap_err().contains("turn changed"));
    }

    #[test]
    fn retiring_sessions_hold_cap_slot_until_dropped() {
        let base = std::env::temp_dir().join(format!(
            "thurm-acp-retiring-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let daemon = Daemon::new(
            Config::default(),
            base.join("daemon.sock"),
            base.join("state"),
            Arc::new(AtomicBool::new(false)),
        );
        let pane_id = daemon
            .create_pane(
                CreatePane {
                    cwd: Some(base.to_string_lossy().into_owned()),
                    command: Some(vec!["/bin/sh".into(), "-c".into(), "exec sleep 30".into()]),
                    ..CreatePane::default()
                },
                None,
            )
            .unwrap();
        let pane = daemon.pane(pane_id).unwrap();
        let manager = AcpManager::new();
        for p in 1..=MAX_ACP_SESSIONS as u64 {
            let mut cmd = std::process::Command::new("/bin/sh");
            cmd.args(["-c", "sleep 5"]);
            let sess = Arc::new(AcpSession::new(
                p,
                Arc::downgrade(&pane),
                p,
                new_turn_scope().unwrap(),
                "claude".into(),
                "Claude".into(),
                base.clone(),
                false,
                Arc::new(AcpClient::spawn(cmd).unwrap()),
            ));
            manager.state.lock().sessions.insert(p, sess);
        }

        // Move one session into retiring via begin_handoff and keep the guard alive.
        let replacement = StartReservation::acquire_existing(&manager, 1);
        assert!(
            replacement.is_err(),
            "full cap must block replacement start"
        );
        let old_res = {
            let mut st = manager.state.lock();
            let id = manager.next_reservation_id();
            st.starting.insert(1, id);
            StartReservation {
                manager: &manager,
                id,
                pane: Some(1),
                anonymous: false,
                armed: true,
            }
        };
        let retiring = old_res.begin_handoff(1).unwrap().unwrap();
        assert_eq!(manager.state.lock().retiring, 1);
        assert_eq!(manager.state.lock().active_slots(), MAX_ACP_SESSIONS + 1);
        drop(old_res);
        // After dropping the starting reservation, retiring still occupies the 64th slot.
        assert_eq!(manager.state.lock().active_slots(), MAX_ACP_SESSIONS);
        assert!(
            StartReservation::acquire_new(&manager).is_err(),
            "retiring child must hold its cap slot until reaped/dropped"
        );

        // Once the retiring session finishes stopping and drops, the slot opens up.
        retiring.stop();
        assert_eq!(manager.state.lock().retiring, 0);
        assert_eq!(manager.state.lock().active_slots(), MAX_ACP_SESSIONS - 1);
        let _new_slot = StartReservation::acquire_new(&manager).unwrap();

        manager.shutdown();
        let _ = daemon.close_pane(pane_id);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn startup_replay_publishes_before_session_accepts_prompts() {
        let base = std::env::temp_dir().join(format!(
            "thurm-acp-replay-gate-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let daemon = Daemon::new(
            Config::default(),
            base.join("daemon.sock"),
            base.join("state"),
            Arc::new(AtomicBool::new(false)),
        );
        let pane_id = daemon
            .create_pane(
                CreatePane {
                    cwd: Some(base.to_string_lossy().into_owned()),
                    command: Some(vec!["/bin/sh".into(), "-c".into(), "exec sleep 30".into()]),
                    ..CreatePane::default()
                },
                None,
            )
            .unwrap();
        let script = r#"
import json, sys
def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()
for line in sys.stdin:
    msg = json.loads(line)
    m = msg.get("method")
    rid = msg.get("id")
    if m == "initialize":
        send({"jsonrpc": "2.0", "id": rid, "result": {"protocolVersion": 1, "agentCapabilities": {"loadSession": True}}})
    elif m == "session/load":
        for i in range(40):
            send({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "s-load", "update": {"sessionUpdate": "user_message_chunk", "messageId": f"u-{i}", "content": {"type": "text", "text": f"history-{i}"}}}})
            send({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "s-load", "update": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": f"reply-{i}\n\n"}}}})
        send({"jsonrpc": "2.0", "id": rid, "result": {"sessionId": "s-load"}})
    elif m == "session/prompt":
        send({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "s-load", "update": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "live-reply\n\n"}}}})
        send({"jsonrpc": "2.0", "id": rid, "result": {"stopReason": "end_turn"}})
"#;
        let mut cmd = std::process::Command::new("python3");
        cmd.args(["-u", "-c", script]);
        let agent = thurm_acp::AgentInfo {
            id: "mock".into(),
            name: "Mock".into(),
            cli: None,
            cli_path: None,
            launch: thurm_acp::Launch::Command {
                program: "python3".into(),
                args: vec![],
                env: vec![],
            },
            source: thurm_acp::Source::Custom,
            available: true,
            supports_message_cut: true,
        };

        let stop_flag = Arc::new(AtomicBool::new(false));
        let submitted = Arc::new(AtomicBool::new(false));
        let daemon_racer = Arc::clone(&daemon);
        let stop_racer = Arc::clone(&stop_flag);
        let submitted_racer = Arc::clone(&submitted);
        let racer = std::thread::spawn(move || {
            while !stop_racer.load(Ordering::Acquire) {
                if daemon_racer
                    .acp
                    .steer(
                        &daemon_racer,
                        AcpSteerRequest {
                            expected_turn_id: None,
                            pane: pane_id,
                            text: "first-live-prompt".into(),
                            attachments: vec![],
                            delivery: None,
                        },
                    )
                    .is_ok()
                {
                    submitted_racer.store(true, Ordering::Release);
                    break;
                }
                std::thread::yield_now();
            }
        });

        let start_res = daemon.acp.start_with_command(
            &daemon,
            AcpStartRequest {
                agent: "mock".into(),
                pane: Some(pane_id),
                resume: Some("s-load".into()),
                ..AcpStartRequest::default()
            },
            agent,
            base.clone(),
            cmd,
        );
        start_res.expect("load-only ACP start should succeed");
        stop_flag.store(true, Ordering::Release);
        racer.join().unwrap();
        if !submitted.load(Ordering::Acquire) {
            daemon
                .acp
                .steer(
                    &daemon,
                    AcpSteerRequest {
                        expected_turn_id: None,
                        pane: pane_id,
                        text: "first-live-prompt".into(),
                        attachments: vec![],
                        delivery: None,
                    },
                )
                .expect("post-start steer should succeed");
        }

        let pane = daemon.pane(pane_id).unwrap();
        let texts: Vec<String> = {
            let guard = pane.agent_stream.lock();
            let cached = guard.as_ref().unwrap();
            let page = cached.stream.snapshot(pane_id, None, Some(200));
            page.items
                .into_iter()
                .filter_map(|item| match item.kind {
                    AgentItemKind::User { text } => Some(text),
                    _ => None,
                })
                .collect()
        };
        let hist_pos = texts
            .iter()
            .position(|t| t == "history-39")
            .expect("replayed history-39 must be present");
        let live_pos = texts
            .iter()
            .position(|t| t == "first-live-prompt")
            .expect("first-live-prompt must be present");
        assert!(
            hist_pos < live_pos,
            "replayed history must precede newly submitted prompt, got: {texts:?}"
        );

        daemon.acp.close_pane_and_notify(&daemon, pane_id);
        let _ = daemon.close_pane(pane_id);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn staged_replay_charges_rewind_message_ids_and_ignores_oversized_ids() {
        // 1. Direct byte accounting for rewind_message_id in push_staged_item_with_limits.
        let mut st = test_acp_session_state();
        let id = "m".repeat(100);
        for i in 0..5 {
            push_staged_item_with_limits(
                &mut st,
                AgentItemKind::User {
                    text: format!("q{i}"),
                },
                Some(id.clone()),
                100,
                250,
            );
        }
        // Each item costs 2 + 100 = 102 bytes, so at most 2 fit in 250 bytes.
        assert_eq!(st.staged_replay.len(), 2);
        assert_eq!(st.staged_replay_bytes, 204);
        assert!(st.staged_replay_truncated);
        assert!(matches!(
            &st.staged_replay[0].kind,
            AgentItemKind::User { text } if text == "q3"
        ));
        assert!(matches!(
            &st.staged_replay[1].kind,
            AgentItemKind::User { text } if text == "q4"
        ));

        // 2. Pending staged_user_message_id bytes are reserved during append_staged_user_chunk_with_limit.
        st.staged_user_message_id = StagedUserMessageId::Valid("x".repeat(40));
        append_staged_user_chunk_with_limit(&mut st, "hello-world", 250);
        // 204 (existing) + 40 (pending id) + 11 ("hello-world") = 255 > 250 => evicts oldest item!
        assert_eq!(st.staged_replay.len(), 1);
        assert_eq!(st.staged_replay_bytes, 102);
        assert_eq!(st.staged_user_buf, "hello-world");

        // 3. Ingestion drops messageId / _meta.messageId longer than MAX_REWIND_MESSAGE_ID_BYTES.
        let base = std::env::temp_dir().join(format!(
            "thurm-acp-id-cap-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let daemon = Daemon::new(
            Config::default(),
            base.join("daemon.sock"),
            base.join("state"),
            Arc::new(AtomicBool::new(false)),
        );
        let pane_id = daemon
            .create_pane(
                CreatePane {
                    cwd: Some(base.to_string_lossy().into_owned()),
                    command: Some(vec!["/bin/sh".into(), "-c".into(), "exec sleep 30".into()]),
                    ..CreatePane::default()
                },
                None,
            )
            .unwrap();
        let pane = daemon.pane(pane_id).unwrap();
        let mut cmd = std::process::Command::new("/bin/sh");
        cmd.args(["-c", "sleep 5"]);
        let sess = Arc::new(AcpSession::new(
            pane_id,
            Arc::downgrade(&pane),
            1,
            new_turn_scope().unwrap(),
            "claude".into(),
            "Claude".into(),
            base.clone(),
            true,
            Arc::new(AcpClient::spawn(cmd).unwrap()),
        ));
        sess.state.lock().staging_load_history = true;

        let valid_id = "ok-id";
        let too_long = "z".repeat(MAX_REWIND_MESSAGE_ID_BYTES + 1);
        handle_session_update(
            &daemon,
            &sess,
            &json!({
                "sessionUpdate": "user_message_chunk",
                "messageId": valid_id,
                "content": { "text": "first" }
            }),
        );
        handle_session_update(
            &daemon,
            &sess,
            &json!({
                "sessionUpdate": "user_message_chunk",
                "messageId": too_long,
                "content": { "text": "second" }
            }),
        );
        handle_session_update(
            &daemon,
            &sess,
            &json!({
                "sessionUpdate": "user_message_chunk",
                "_meta": { "messageId": too_long },
                "content": { "text": "third" }
            }),
        );
        {
            let mut st = sess.state.lock();
            flush_staged_buffers(&mut st);
            assert_eq!(st.staged_replay.len(), 3);
            assert_eq!(st.staged_replay[0].rewind_message_id.as_deref(), Some(valid_id));
            assert_eq!(st.staged_replay[1].rewind_message_id, None);
            assert_eq!(st.staged_replay[2].rewind_message_id, None);
        }

        sess.stop();
        let _ = daemon.close_pane(pane_id);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn staged_replay_separates_adjacent_oversized_and_valid_user_turns() {
        let base = std::env::temp_dir().join(format!(
            "thurm-acp-id-sep-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let daemon = Daemon::new(
            Config::default(),
            base.join("daemon.sock"),
            base.join("state"),
            Arc::new(AtomicBool::new(false)),
        );
        let pane_id = daemon
            .create_pane(
                CreatePane {
                    cwd: Some(base.to_string_lossy().into_owned()),
                    command: Some(vec!["/bin/sh".into(), "-c".into(), "exec sleep 30".into()]),
                    ..CreatePane::default()
                },
                None,
            )
            .unwrap();
        let pane = daemon.pane(pane_id).unwrap();
        let mut cmd = std::process::Command::new("/bin/sh");
        cmd.args(["-c", "sleep 5"]);
        let sess = Arc::new(AcpSession::new(
            pane_id,
            Arc::downgrade(&pane),
            1,
            new_turn_scope().unwrap(),
            "claude".into(),
            "Claude".into(),
            base.clone(),
            true,
            Arc::new(AcpClient::spawn(cmd).unwrap()),
        ));
        sess.state.lock().staging_load_history = true;

        let too_long = "z".repeat(MAX_REWIND_MESSAGE_ID_BYTES + 1);
        let valid_id = "valid-after";
        handle_session_update(
            &daemon,
            &sess,
            &json!({
                "sessionUpdate": "user_message_chunk",
                "messageId": too_long,
                "content": { "text": "oversized " }
            }),
        );
        // Continuation chunk with no messageId stays attached to the unusable-ID turn.
        handle_session_update(
            &daemon,
            &sess,
            &json!({
                "sessionUpdate": "user_message_chunk",
                "content": { "text": "turn" }
            }),
        );
        // Immediately following valid-ID turn with no assistant/tool separator must not merge.
        handle_session_update(
            &daemon,
            &sess,
            &json!({
                "sessionUpdate": "user_message_chunk",
                "messageId": valid_id,
                "content": { "text": "second turn" }
            }),
        );
        {
            let mut st = sess.state.lock();
            flush_staged_buffers(&mut st);
            assert_eq!(st.staged_replay.len(), 2);
            assert!(matches!(
                &st.staged_replay[0].kind,
                AgentItemKind::User { text } if text == "oversized turn"
            ));
            assert_eq!(st.staged_replay[0].rewind_message_id, None);
            assert!(matches!(
                &st.staged_replay[1].kind,
                AgentItemKind::User { text } if text == "second turn"
            ));
            assert_eq!(st.staged_replay[1].rewind_message_id.as_deref(), Some(valid_id));
        }

        sess.stop();
        let _ = daemon.close_pane(pane_id);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn staged_replay_preserves_boundary_after_empty_oversized_id_chunk() {
        let base = std::env::temp_dir().join(format!(
            "thurm-acp-id-empty-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let daemon = Daemon::new(
            Config::default(),
            base.join("daemon.sock"),
            base.join("state"),
            Arc::new(AtomicBool::new(false)),
        );
        let pane_id = daemon
            .create_pane(
                CreatePane {
                    cwd: Some(base.to_string_lossy().into_owned()),
                    command: Some(vec!["/bin/sh".into(), "-c".into(), "exec sleep 30".into()]),
                    ..CreatePane::default()
                },
                None,
            )
            .unwrap();
        let pane = daemon.pane(pane_id).unwrap();
        let mut cmd = std::process::Command::new("/bin/sh");
        cmd.args(["-c", "sleep 5"]);
        let sess = Arc::new(AcpSession::new(
            pane_id,
            Arc::downgrade(&pane),
            1,
            new_turn_scope().unwrap(),
            "claude".into(),
            "Claude".into(),
            base.clone(),
            true,
            Arc::new(AcpClient::spawn(cmd).unwrap()),
        ));
        sess.state.lock().staging_load_history = true;

        let too_long = "z".repeat(MAX_REWIND_MESSAGE_ID_BYTES + 1);
        let valid_id = "valid-turn-2";
        handle_session_update(
            &daemon,
            &sess,
            &json!({
                "sessionUpdate": "user_message_chunk",
                "messageId": too_long,
                "content": { "text": "" }
            }),
        );
        handle_session_update(
            &daemon,
            &sess,
            &json!({
                "sessionUpdate": "user_message_chunk",
                "content": { "text": "turn 1" }
            }),
        );
        handle_session_update(
            &daemon,
            &sess,
            &json!({
                "sessionUpdate": "user_message_chunk",
                "messageId": valid_id,
                "content": { "text": "turn 2" }
            }),
        );
        {
            let mut st = sess.state.lock();
            flush_staged_buffers(&mut st);
            assert_eq!(st.staged_replay.len(), 2);
            assert!(matches!(
                &st.staged_replay[0].kind,
                AgentItemKind::User { text } if text == "turn 1"
            ));
            assert_eq!(st.staged_replay[0].rewind_message_id, None);
            assert!(matches!(
                &st.staged_replay[1].kind,
                AgentItemKind::User { text } if text == "turn 2"
            ));
            assert_eq!(st.staged_replay[1].rewind_message_id.as_deref(), Some(valid_id));
        }

        sess.stop();
        let _ = daemon.close_pane(pane_id);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn staged_replay_skips_oversized_item_without_erasing_prior_history() {
        let mut st = test_acp_session_state();
        push_staged_item_with_limits(
            &mut st,
            AgentItemKind::User {
                text: "keep me".into(),
            },
            Some("id-1".into()),
            10,
            32,
        );
        let expected_bytes = "keep me".len() + "id-1".len();
        assert_eq!(st.staged_replay.len(), 1);
        assert_eq!(st.staged_replay_bytes, expected_bytes);
        assert!(!st.staged_replay_truncated);

        // One oversized item must be skipped without clearing the retained earlier row.
        push_staged_item_with_limits(
            &mut st,
            AgentItemKind::Assistant {
                text: "x".repeat(64),
            },
            None,
            10,
            32,
        );
        assert!(st.staged_replay_truncated);
        assert_eq!(st.staged_replay.len(), 1);
        assert_eq!(st.staged_replay_bytes, expected_bytes);
        assert!(matches!(
            &st.staged_replay[0].kind,
            AgentItemKind::User { text } if text == "keep me"
        ));
    }

    #[test]
    fn replaced_session_rewind_emits_no_stale_status_or_notice() {
        let base = std::env::temp_dir().join(format!(
            "thurm-acp-rewind-replace-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let daemon = Daemon::new(
            Config::default(),
            base.join("daemon.sock"),
            base.join("state"),
            Arc::new(AtomicBool::new(false)),
        );
        let pane_id = daemon
            .create_pane(
                CreatePane {
                    cwd: Some(base.to_string_lossy().into_owned()),
                    command: Some(vec!["/bin/sh".into(), "-c".into(), "exec sleep 30".into()]),
                    ..CreatePane::default()
                },
                None,
            )
            .unwrap();
        let pane = daemon.pane(pane_id).unwrap();

        let mut cmd1 = std::process::Command::new("/bin/sh");
        cmd1.args(["-c", "sleep 5"]);
        let sess1 = Arc::new(AcpSession::new(
            pane_id,
            Arc::downgrade(&pane),
            1,
            new_turn_scope().unwrap(),
            "claude".into(),
            "Claude".into(),
            base.clone(),
            true,
            Arc::new(AcpClient::spawn(cmd1).unwrap()),
        ));
        sess1.state.lock().session_id = Some("s-1".into());
        daemon.reset_acp_stream_for_pane(&pane, 1, "claude", Some("s-1"));

        let mut cmd2 = std::process::Command::new("/bin/sh");
        cmd2.args(["-c", "sleep 5"]);
        let sess2 = Arc::new(AcpSession::new(
            pane_id,
            Arc::downgrade(&pane),
            2,
            new_turn_scope().unwrap(),
            "claude".into(),
            "Claude".into(),
            base.clone(),
            true,
            Arc::new(AcpClient::spawn(cmd2).unwrap()),
        ));
        sess2.state.lock().session_id = Some("s-2".into());
        // Simulate replacement installed in manager and pane agent state before sess1's rewind finishes.
        daemon
            .acp
            .state
            .lock()
            .sessions
            .insert(pane_id, Arc::clone(&sess2));
        daemon.update_acp_pane_agent_for_pane(
            &pane,
            "claude",
            "Claude",
            AgentStatus::Working,
            Some("s-2"),
            None,
            now_ms(),
        );

        let (ui, ui_rx) = daemon.add_client();
        *ui.principal.lock() = Some(thurm_proto::Principal {
            kind: thurm_proto::PrincipalKind::Peer,
            uid: Some(unsafe { libc::getuid() }),
            ..Default::default()
        });
        ui.ui.store(true, Ordering::Relaxed);
        ui.ext_ui.store(true, Ordering::Relaxed);

        let (tx, rx) = crossbeam_channel::bounded(1);
        sess1.state.lock().pending_forks.insert(
            9,
            ForkWaiter {
                tx,
                rewind_message_id: Some("m-9".into()),
                state: ForkWaiterState::Pending,
            },
        );
        let ClaimedFork::Rewind {
            tx: claimed_tx,
            rewind_message_id,
            effective_sid,
        } = claim_fork_waiter(&sess1, 9, "s-1-rewound".into())
        else {
            panic!("expected ClaimedFork::Rewind");
        };

        apply_rewind_event(&daemon, &sess1, 9, effective_sid, rewind_message_id, claimed_tx);
        let err = rx
            .recv_timeout(Duration::from_secs(1))
            .unwrap()
            .expect_err("replaced session rewind must fail");
        assert!(err.contains("no longer owns"), "got: {err}");

        // Replacement session's pane agent status and session_id must remain untouched.
        let agent = pane.state.lock().info.agent.clone().unwrap();
        assert_eq!(agent.session_id.as_deref(), Some("s-2"));
        assert_eq!(agent.status, AgentStatus::Working);
        // No stale acp.state_changed or PaneInfo event should have been emitted.
        assert!(
            ui_rx.try_recv().is_err(),
            "replaced session must not emit stale status or notices"
        );

        sess1.stop();
        daemon.acp.close_pane_and_notify(&daemon, pane_id);
        let _ = daemon.close_pane(pane_id);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn acp_cancel_pause_queue_clears_follow_ups_and_prevents_drain() {
        use thurm_proto::{Event, ServerMessage};

        let base = std::env::temp_dir().join(format!(
            "thurm-acp-cancel-pause-queue-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let prompt_log = base.join("prompts.log");
        let daemon = Daemon::new(
            Config::default(),
            base.join("daemon.sock"),
            base.join("state"),
            Arc::new(AtomicBool::new(false)),
        );
        let pane_id = daemon
            .create_pane(
                CreatePane {
                    cwd: Some(base.to_string_lossy().into_owned()),
                    command: Some(vec!["/bin/sh".into(), "-c".into(), "exec sleep 30".into()]),
                    ..CreatePane::default()
                },
                None,
            )
            .unwrap();

        let (ui, ui_rx) = daemon.add_client();
        *ui.principal.lock() = Some(thurm_proto::Principal {
            kind: thurm_proto::PrincipalKind::Peer,
            uid: Some(unsafe { libc::getuid() }),
            ..Default::default()
        });
        ui.ui.store(true, Ordering::Relaxed);
        ui.ext_ui.store(true, Ordering::Relaxed);

        let script = r#"
import json, os, sys
log_path = os.environ["ACP_PROMPT_LOG"]
pending_prompt_id = None
pending_prompt_text = None
pending_steer_id = None
def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()
def record(text):
    with open(log_path, "a", encoding="utf-8") as f:
        f.write(text + "\n")
for line in sys.stdin:
    msg = json.loads(line)
    m = msg.get("method")
    rid = msg.get("id")
    if m == "initialize":
        send({"jsonrpc": "2.0", "id": rid, "result": {"protocolVersion": 1, "agentCapabilities": {"loadSession": True}, "_meta": {"steering": {"supported": True}}}})
    elif m == "session/new":
        send({"jsonrpc": "2.0", "id": rid, "result": {"sessionId": "s-cancel"}})
    elif m == "session/prompt":
        text = msg["params"]["prompt"][0]["text"]
        record(text)
        pending_prompt_id = rid
        pending_prompt_text = text
        if text == "drain-me":
            send({"jsonrpc": "2.0", "id": rid, "result": {"stopReason": "end_turn"}})
            pending_prompt_id = None
            pending_prompt_text = None
    elif m == "_session/steering":
        text = msg["params"]["prompt"][0]["text"]
        if text == "guard-late":
            send({"jsonrpc": "2.0", "id": pending_prompt_id, "result": {"stopReason": "end_turn"}})
            pending_prompt_id = None
            send({"jsonrpc": "2.0", "id": rid, "result": {"outcome": "promptRequired"}})
        elif text == "guard-ok":
            send({"jsonrpc": "2.0", "id": rid, "result": {"outcome": "injected"}})
        elif text == "guard-rejected":
            send({"jsonrpc": "2.0", "id": rid, "error": {"code": -32603, "message": "rejected"}})
        else:
            pending_steer_id = rid
    elif m == "session/cancel":
        if pending_prompt_id is not None:
            send({"jsonrpc": "2.0", "id": pending_prompt_id, "result": {"stopReason": "cancelled"}})
            pending_prompt_id = None
            pending_prompt_text = None
        if pending_steer_id is not None:
            send({"jsonrpc": "2.0", "id": pending_steer_id, "result": {"outcome": "failed"}})
            pending_steer_id = None
    elif m == "session/close":
        send({"jsonrpc": "2.0", "id": rid, "result": {}})
        break
"#;
        let mut cmd = std::process::Command::new("python3");
        cmd.args(["-u", "-c", script]);
        cmd.env("ACP_PROMPT_LOG", &prompt_log);
        let agent = thurm_acp::AgentInfo {
            id: "mock".into(),
            name: "Mock".into(),
            cli: None,
            cli_path: None,
            launch: thurm_acp::Launch::Command {
                program: "python3".into(),
                args: vec![],
                env: vec![],
            },
            source: thurm_acp::Source::Custom,
            available: true,
            supports_message_cut: false,
        };
        let req = AcpStartRequest {
            agent: "mock".into(),
            cwd: Some(base.to_string_lossy().into_owned()),
            pane: Some(pane_id),
            prompt: Some("first".into()),
            ..Default::default()
        };
        daemon
            .acp
            .start_with_command(&daemon, req, agent, base.clone(), cmd)
            .unwrap();

        let wait_for_prompts = |expected: &[&str]| {
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            loop {
                let got: Vec<String> = std::fs::read_to_string(&prompt_log)
                    .unwrap_or_default()
                    .lines()
                    .map(str::to_owned)
                    .collect();
                if got.iter().map(String::as_str).collect::<Vec<_>>() == expected {
                    return;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "timed out waiting for prompts {expected:?}, got {got:?}"
                );
                std::thread::sleep(Duration::from_millis(20));
            }
        };
        let collect_notices = |rx: &crate::daemon::ClientReceiver,
                               out: &mut Vec<AcpStateNotice>| {
            while let Ok(msg) = rx.try_recv() {
                if let ServerMessage::Event(Event::Ext { name, payload }) = msg
                    && name == thurm_proto::ext::notice::ACP_STATE_CHANGED
                    && let Ok(n) = serde_json::from_str::<AcpStateNotice>(&payload)
                {
                    out.push(n);
                }
            }
        };
        let wait_for_turn = |active: bool, notices: &mut Vec<AcpStateNotice>| {
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            loop {
                collect_notices(&ui_rx, notices);
                if daemon
                    .acp
                    .get(pane_id)
                    .is_some_and(|s| s.state.lock().turn_active == active)
                {
                    return;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "timed out waiting for turn_active == {active}"
                );
                std::thread::sleep(Duration::from_millis(20));
            }
        };

        let mut notices = Vec::new();
        wait_for_prompts(&["first"]);
        wait_for_turn(true, &mut notices);
        let current_turn = || {
            daemon
                .acp
                .get(pane_id)
                .unwrap()
                .snapshot_notice()
                .turn_id
                .expect("active ACP turn needs an identity")
        };
        let first_turn = current_turn();

        // Non-boolean pause_queue is rejected.
        let bad = daemon.ext_call(
            &ui,
            thurm_proto::ext::method::ACP_CANCEL,
            json!({ "pane": pane_id, "pause_queue": "yes" }),
        );
        assert!(bad.is_err(), "non-boolean pause_queue must be rejected");

        // Queue a follow-up prompt (queue_count == 1).
        let queued = daemon
            .acp
            .steer(
                &daemon,
                AcpSteerRequest {
                    expected_turn_id: None,
                    pane: pane_id,
                    text: "queued-follow-up".into(),
                    delivery: Some("follow_up".into()),
                    attachments: Vec::new(),
                },
            )
            .unwrap();
        assert_eq!(queued.lane, "queue");
        assert_eq!(queued.queue_count, 1);
        assert_eq!(current_turn(), first_turn);

        // Drain prior notices so we assert the exact notices emitted by cancel + PromptCompleted.
        notices.clear();
        collect_notices(&ui_rx, &mut notices);
        notices.clear();

        // Explicit Stop with pause_queue: true clears queue before cancelling.
        daemon
            .ext_call(
                &ui,
                thurm_proto::ext::method::ACP_CANCEL,
                json!({ "pane": pane_id, "pause_queue": true }),
            )
            .unwrap();
        let steer_done = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            let done = daemon.acp.get(pane_id).is_some_and(|s| {
                let st = s.state.lock();
                !st.turn_active && !st.gate().steering
            });
            if done {
                break;
            }
            assert!(
                std::time::Instant::now() < steer_done,
                "timed out waiting for cancelled turn and rejected steer"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        std::thread::sleep(Duration::from_millis(120));
        collect_notices(&ui_rx, &mut notices);

        let stopping_idx = notices
            .iter()
            .position(|n| n.stopping && n.queue_count == 0)
            .expect("expected acp.state_changed with stopping=true and queue_count=0");
        let completed_idx = notices
            .iter()
            .position(|n| !n.turn_active && !n.stopping && n.queue_count == 0)
            .expect("expected acp.state_changed after PromptCompleted with queue_count=0");
        assert!(
            stopping_idx < completed_idx,
            "cancel notice (queue_count=0) must arrive before PromptCompleted notice"
        );
        let got: Vec<String> = std::fs::read_to_string(&prompt_log)
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect();
        assert_eq!(
            got,
            vec!["first"],
            "cleared follow-up must NOT be drained after pause_queue=true"
        );

        // Also verify in-flight steer rejected after pause_queue=true is NOT requeued/drained.
        daemon
            .acp
            .steer(
                &daemon,
                AcpSteerRequest {
                    expected_turn_id: None,
                    pane: pane_id,
                    text: "second".into(),
                    delivery: Some("follow_up".into()),
                    attachments: Vec::new(),
                },
            )
            .unwrap();
        wait_for_prompts(&["first", "second"]);
        wait_for_turn(true, &mut notices);
        let second_turn = current_turn();
        assert_ne!(first_turn, second_turn);
        // An upload started during the first prompt and finished after the next one started.
        let stale = daemon.ext_call(
            &ui,
            thurm_proto::ext::method::ACP_STEER,
            json!({
                "pane": pane_id, "text": "late", "attachments": ["attachment.png"],
                "delivery": "interrupt", "expected_turn_id": first_turn
            }),
        );
        assert!(stale.unwrap_err().contains("turn changed"));
        {
            let session = daemon.acp.get(pane_id).unwrap();
            let st = session.state.lock();
            assert!(st.queue.is_empty() && st.pending_steer.is_none());
            assert!(!st.stopping && !st.gate().steering);
        }
        let guarded = |text: &str, turn_id: &str| {
            daemon.acp.steer(
                &daemon,
                AcpSteerRequest {
                    expected_turn_id: Some(turn_id.into()),
                    pane: pane_id,
                    text: text.into(),
                    delivery: Some("interrupt".into()),
                    attachments: Vec::new(),
                },
            )
        };
        assert!(
            guarded("guard-rejected", &second_turn)
                .unwrap_err()
                .contains("rejected")
        );
        assert_eq!(guarded("guard-ok", &second_turn).unwrap().lane, "steer");
        assert_eq!(current_turn(), second_turn);
        assert!(
            daemon
                .acp
                .get(pane_id)
                .unwrap()
                .state
                .lock()
                .queue
                .is_empty()
        );

        // An older caller gets immediate acknowledgement and can still cancel an in-flight steer.
        let steer_resp = daemon
            .acp
            .steer(
                &daemon,
                AcpSteerRequest {
                    expected_turn_id: None,
                    pane: pane_id,
                    text: "in-flight-steer".into(),
                    delivery: Some("interrupt".into()),
                    attachments: Vec::new(),
                },
            )
            .unwrap();
        assert_eq!(steer_resp.lane, "steer");
        daemon
            .ext_call(
                &ui,
                thurm_proto::ext::method::ACP_CANCEL,
                json!({ "pane": pane_id, "pause_queue": true }),
            )
            .unwrap();
        let steer_done = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            let done = daemon.acp.get(pane_id).is_some_and(|s| {
                let st = s.state.lock();
                !st.turn_active && !st.gate().steering
            });
            if done {
                break;
            }
            assert!(
                std::time::Instant::now() < steer_done,
                "timed out waiting for cancelled turn and rejected steer"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        std::thread::sleep(Duration::from_millis(120));
        let got_after_steer: Vec<String> = std::fs::read_to_string(&prompt_log)
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect();
        assert_eq!(
            got_after_steer,
            vec!["first", "second"],
            "rejected steer in flight during pause_queue=true must NOT requeue and drain"
        );

        // Contrast: calling acp.cancel without pause_queue (default false) preserves drain behavior.
        daemon
            .acp
            .steer(
                &daemon,
                AcpSteerRequest {
                    expected_turn_id: None,
                    pane: pane_id,
                    text: "third".into(),
                    delivery: Some("follow_up".into()),
                    attachments: Vec::new(),
                },
            )
            .unwrap();
        wait_for_prompts(&["first", "second", "third"]);
        wait_for_turn(true, &mut notices);
        let queued2 = daemon
            .acp
            .steer(
                &daemon,
                AcpSteerRequest {
                    expected_turn_id: None,
                    pane: pane_id,
                    text: "drain-me".into(),
                    delivery: Some("follow_up".into()),
                    attachments: Vec::new(),
                },
            )
            .unwrap();
        assert_eq!(queued2.queue_count, 1);
        let before_drain = current_turn();
        collect_notices(&ui_rx, &mut notices);
        notices.clear();

        daemon
            .ext_call(
                &ui,
                thurm_proto::ext::method::ACP_CANCEL,
                json!({ "pane": pane_id }),
            )
            .unwrap();
        wait_for_prompts(&["first", "second", "third", "drain-me"]);
        wait_for_turn(false, &mut notices);
        assert!(
            notices.iter().any(|n| {
                n.turn_active
                    && !n.stopping
                    && n.queue_count == 0
                    && n.turn_id.as_ref().is_some_and(|id| id != &before_drain)
            }),
            "a queued prompt must get a fresh turn identity"
        );

        // Also confirm explicit pause_queue: false parses cleanly and keeps drain behavior.
        daemon
            .acp
            .steer(
                &daemon,
                AcpSteerRequest {
                    expected_turn_id: None,
                    pane: pane_id,
                    text: "fourth".into(),
                    delivery: Some("follow_up".into()),
                    attachments: Vec::new(),
                },
            )
            .unwrap();
        wait_for_prompts(&["first", "second", "third", "drain-me", "fourth"]);
        wait_for_turn(true, &mut notices);
        let queued3 = daemon
            .acp
            .steer(
                &daemon,
                AcpSteerRequest {
                    expected_turn_id: None,
                    pane: pane_id,
                    text: "drain-me".into(),
                    delivery: Some("follow_up".into()),
                    attachments: Vec::new(),
                },
            )
            .unwrap();
        assert_eq!(queued3.queue_count, 1);
        daemon
            .ext_call(
                &ui,
                thurm_proto::ext::method::ACP_CANCEL,
                json!({ "pane": pane_id, "pause_queue": false }),
            )
            .unwrap();
        wait_for_prompts(&["first", "second", "third", "drain-me", "fourth", "drain-me"]);
        wait_for_turn(false, &mut notices);

        // Complete the target turn before the agent answers the steer. Only the separate
        // follow-up is allowed to run as a fresh prompt after the rejection.
        let follow_up = |text: &str| {
            daemon
                .acp
                .steer(
                    &daemon,
                    AcpSteerRequest {
                        pane: pane_id,
                        text: text.into(),
                        delivery: Some("follow_up".into()),
                        ..Default::default()
                    },
                )
                .unwrap()
        };
        assert_eq!(follow_up("fifth").lane, "prompt");
        assert_eq!(follow_up("drain-me").lane, "queue");
        assert!(
            guarded("guard-late", &current_turn())
                .unwrap_err()
                .contains("rejected")
        );
        wait_for_prompts(&[
            "first", "second", "third", "drain-me", "fourth", "drain-me", "fifth", "drain-me",
        ]);
        wait_for_turn(false, &mut notices);
        let session = daemon.acp.get(pane_id).unwrap();
        let st = session.state.lock();
        assert!(st.pending_steer.is_none() && st.queue.is_empty());
        drop(st);

        // An unanswered steer is uncertain. Cancelling the turn after the caller times
        // out still cannot convert the late rejection into a new prompt.
        assert_eq!(follow_up("sixth").lane, "prompt");
        assert_eq!(follow_up("drain-me").lane, "queue");
        let timeout = guarded("guard-timeout", &current_turn()).unwrap_err();
        assert_eq!(timeout, "The host did not answer in time");
        assert!(
            guarded("guard-ok", &current_turn())
                .unwrap_err()
                .contains("busy")
        );
        daemon.acp.cancel(&daemon, pane_id, false).unwrap();
        wait_for_prompts(&[
            "first", "second", "third", "drain-me", "fourth", "drain-me", "fifth", "drain-me",
            "sixth", "drain-me",
        ]);
        wait_for_turn(false, &mut notices);

        daemon.acp.close_pane_and_notify(&daemon, pane_id);
        let _ = daemon.close_pane(pane_id);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn cancel_queue_full_preserves_queue_and_skips_broadcast() {
        use thurm_proto::{Event, ServerMessage};

        let base = std::env::temp_dir().join(format!(
            "thurm-acp-cancel-qfull-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let daemon = Daemon::new(
            Config::default(),
            base.join("daemon.sock"),
            base.join("state"),
            Arc::new(AtomicBool::new(false)),
        );
        let pane_id = daemon
            .create_pane(
                CreatePane {
                    cwd: Some(base.to_string_lossy().into_owned()),
                    command: Some(vec!["/bin/sh".into(), "-c".into(), "exec sleep 30".into()]),
                    ..CreatePane::default()
                },
                None,
            )
            .unwrap();
        let pane = daemon.pane(pane_id).unwrap();

        let (ui, ui_rx) = daemon.add_client();
        *ui.principal.lock() = Some(thurm_proto::Principal {
            kind: thurm_proto::PrincipalKind::Peer,
            uid: Some(unsafe { libc::getuid() }),
            ..Default::default()
        });
        ui.ui.store(true, Ordering::Relaxed);
        ui.ext_ui.store(true, Ordering::Relaxed);

        // Child sleeps without reading stdin so the OS pipe and outbound RPC queue fill up.
        let mut cmd = std::process::Command::new("/bin/sh");
        cmd.args(["-c", "exec sleep 30"]);
        let client = Arc::new(AcpClient::spawn(cmd).unwrap());
        let sess = Arc::new(AcpSession::new(
            pane_id,
            Arc::downgrade(&pane),
            1,
            new_turn_scope().unwrap(),
            "mock".into(),
            "Mock".into(),
            base.clone(),
            false,
            Arc::clone(&client),
        ));
        {
            let mut st = sess.state.lock();
            st.session_id = Some("s-full".into());
            st.supports_steering = true;
            st.turn_active = true;
            st.stopping = false;
            st.pending_steer = Some(InFlightSteer::Legacy(PendingSteer {
                prompt: QueuedPrompt {
                    text: "in-flight".into(),
                    delivery: Delivery::Interrupt,
                },
                before: 0,
            }));
            st.queue.push(QueuedPrompt {
                text: "keep-me".into(),
                delivery: Delivery::FollowUp,
            });
        }
        daemon
            .acp
            .state
            .lock()
            .sessions
            .insert(pane_id, Arc::clone(&sess));

        // Drain any unrelated initial events before testing cancel failure.
        while ui_rx.try_recv().is_ok() {}

        let pad = "x".repeat(1024);
        let mut saw_full = false;
        for _ in 0..4096 {
            if matches!(
                client.session_prompt("s-full", &pad),
                Err(RpcTransportError::QueueFull)
            ) {
                saw_full = true;
                break;
            }
        }
        assert!(saw_full, "expected outbound queue to reach QueueFull");

        let err = daemon
            .acp
            .cancel(&daemon, pane_id, true)
            .expect_err("cancel must fail when outbound queue is full");
        assert!(
            err.contains("outbound queue full"),
            "unexpected error: {err}"
        );

        {
            let st = sess.state.lock();
            assert_eq!(st.queue.len(), 1, "queued prompt must be preserved");
            assert_eq!(st.queue[0].text, "keep-me");
            assert!(
                matches!(st.pending_steer, Some(InFlightSteer::Legacy(_))),
                "failed cancel must preserve requeue behavior"
            );
            assert!(
                !st.stopping,
                "stopping must remain false when cancel could not be sent"
            );
            assert!(st.turn_active, "turn_active must remain unchanged");
            assert!(
                st.pending_steer.is_some(),
                "pending_steer must remain unchanged"
            );
        }

        let mut notice_count = 0usize;
        while let Ok(msg) = ui_rx.try_recv() {
            if let ServerMessage::Event(Event::Ext { name, .. }) = msg
                && name == thurm_proto::ext::notice::ACP_STATE_CHANGED
            {
                notice_count += 1;
            }
        }
        assert_eq!(
            notice_count, 0,
            "failed cancel must not broadcast a stopping notice"
        );

        // Use the same saturated transport. A guarded steer cannot turn into a new prompt.
        let turn = {
            let mut st = sess.state.lock();
            st.pending_steer = None;
            st.turn_id().unwrap()
        };
        let steer = |expected_turn_id| {
            daemon.acp.steer(
                &daemon,
                AcpSteerRequest {
                    pane: pane_id,
                    text: "steer".into(),
                    delivery: Some("interrupt".into()),
                    attachments: Vec::new(),
                    expected_turn_id,
                },
            )
        };
        assert!(
            steer(Some(turn))
                .unwrap_err()
                .contains("outbound queue full")
        );
        {
            let st = sess.state.lock();
            assert!(st.pending_steer.is_none() && !st.gate().steering);
            assert_eq!(st.queue.len(), 1);
            assert_eq!(st.queue[0].text, "keep-me");
        }
        assert_eq!(steer(None).unwrap().lane, "queue");
        assert_eq!(sess.state.lock().queue.len(), 2);

        daemon.acp.close_pane_and_notify(&daemon, pane_id);
        let _ = daemon.close_pane(pane_id);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn acp_state_read_rejects_removed_or_same_id_replaced_session() {
        let manager = AcpManager::new();
        let client = Arc::new(AcpClient::spawn(std::process::Command::new("/bin/cat")).unwrap());
        let make_session = |generation| {
            let session = Arc::new(AcpSession::new(
                1,
                Weak::new(),
                generation,
                new_turn_scope().unwrap(),
                "mock".into(),
                "Mock".into(),
                PathBuf::new(),
                false,
                client.clone(),
            ));
            session.state.lock().session_id = Some("same".into());
            session
        };
        let original = make_session(1);
        manager.state.lock().sessions.insert(1, original.clone());
        let removed = manager.notice_for_session_with(1, "same", || {
            assert!(manager.remove_if_same(&original));
        });
        assert_eq!(removed, None);
        manager.state.lock().sessions.insert(1, original);
        let replacement = make_session(2);
        let replaced = manager.notice_for_session_with(1, "same", || {
            manager.state.lock().sessions.insert(1, replacement);
        });
        assert_eq!(replaced, None);
        assert!(manager.notice_for_session(1, "same").is_some());
        manager.close_all();
    }

    #[test]
    fn acp_state_read_rejects_in_place_rewind() {
        let base =
            std::env::temp_dir().join(format!("thurm-acp-socket-{}", new_turn_scope().unwrap()));
        std::fs::create_dir(&base).unwrap();
        let daemon = Daemon::new(
            Config::default(),
            base.join("daemon.sock"),
            base.join("state"),
            Arc::new(AtomicBool::new(false)),
        );
        let pane = daemon
            .create_pane(
                CreatePane {
                    cwd: Some(base.to_string_lossy().into_owned()),
                    command: Some(vec!["/bin/cat".into()]),
                    ..Default::default()
                },
                None,
            )
            .unwrap();
        let cmd = std::process::Command::new("/bin/cat");
        let session = Arc::new(AcpSession::new(
            pane,
            Arc::downgrade(&daemon.pane(pane).unwrap()),
            1,
            new_turn_scope().unwrap(),
            "mock".into(),
            "Mock".into(),
            base.to_owned(),
            false,
            Arc::new(AcpClient::spawn(cmd).unwrap()),
        ));
        session.state.lock().session_id = Some("before".into());
        daemon
            .acp
            .state
            .lock()
            .sessions
            .insert(pane, session.clone());
        daemon.reset_acp_stream_for_pane(&daemon.pane(pane).unwrap(), 1, "mock", Some("before"));
        for (old, new) in [("before", "after"), ("after", "after")] {
            let result = daemon.acp.notice_for_session_with(pane, old, || {
                let (tx, rx) = crossbeam_channel::bounded(1);
                session.state.lock().pending_forks.insert(
                    7,
                    ForkWaiter {
                        tx: tx.clone(),
                        rewind_message_id: None,
                        state: ForkWaiterState::Claimed,
                    },
                );
                apply_rewind_event(&daemon, &session, 7, new.into(), "cut".into(), tx);
                assert_eq!(rx.try_recv().unwrap().unwrap(), new);
            });
            assert_eq!(result, None);
            assert!(daemon.acp.notice_for_session(pane, new).is_some());
        }
        daemon.acp.close_pane_and_notify(&daemon, pane);
        let _ = daemon.close_pane(pane);
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn acp_state_read_is_exact_authorized_and_side_effect_free() {
        use thurm_proto::{Principal, PrincipalKind, Request, Response, ServerMessage};

        let base =
            std::env::temp_dir().join(format!("thurm-acp-socket-{}", new_turn_scope().unwrap()));
        std::fs::create_dir(&base).unwrap();
        let daemon = Daemon::new(
            Config::default(),
            base.join("daemon.sock"),
            base.join("state"),
            Arc::new(AtomicBool::new(false)),
        );
        let pane = daemon
            .create_pane(
                CreatePane {
                    cwd: Some(base.to_string_lossy().into_owned()),
                    command: Some(vec!["/bin/cat".into()]),
                    ..Default::default()
                },
                None,
            )
            .unwrap();
        let (ui, rx) = daemon.add_client();
        *ui.principal.lock() = Some(Principal {
            kind: PrincipalKind::Peer,
            uid: Some(unsafe { libc::getuid() }),
            ..Default::default()
        });
        ui.ui.store(true, Ordering::Relaxed);
        ui.ext_ui.store(true, Ordering::Relaxed);
        ui.agent_stream.store(true, Ordering::Relaxed);
        let cmd = std::process::Command::new("/bin/cat");
        let session = Arc::new(AcpSession::new(
            pane,
            Arc::downgrade(&daemon.pane(pane).unwrap()),
            1,
            new_turn_scope().unwrap(),
            "mock".into(),
            "Mock".into(),
            base.to_owned(),
            false,
            Arc::new(AcpClient::spawn(cmd).unwrap()),
        ));
        {
            let mut st = session.state.lock();
            st.session_id = Some("socket".into());
            st.turn_active = true;
            st.turn_epoch = 1;
            st.pending_permissions.push_back(ActivePermission {
                prompt_id: 7,
                rpc_id: json!(1),
                title: "Run test".into(),
                request_text: Some("cargo test".into()),
                options: vec![PermissionOption {
                    option_id: "allow_once".into(),
                    name: "Allow once".into(),
                    kind: thurm_acp::PermissionOptionKind::AllowOnce,
                }],
                turn_epoch: 1,
            });
        }
        daemon
            .acp
            .state
            .lock()
            .sessions
            .insert(pane, Arc::clone(&session));

        daemon.unread.lock().insert(pane);
        let params = json!({"pane":pane,"session_id":"socket"});
        let read = |client, p: &Value| {
            daemon.dispatch(
                client,
                Request::Ext {
                    method: "acp.state".into(),
                    params: p.to_string(),
                },
            )
        };
        let expected = session.snapshot_notice();
        assert!(expected.turn_id.is_some());
        assert_eq!(
            expected.pending_permission_request.as_deref(),
            Some("cargo test")
        );
        let _permits: Vec<_> = std::iter::from_fn(|| daemon.wait_pool.try_reserve().ok()).collect();
        daemon.handle(
            &ui,
            1,
            Request::Ext {
                method: "acp.state".into(),
                params: params.to_string(),
            },
        );
        let ServerMessage::Response { result, .. } =
            rx.recv_timeout(Duration::from_secs(2)).unwrap()
        else {
            panic!("unexpected event")
        };
        let Response::Text(body) = result.unwrap() else {
            panic!("expected JSON")
        };
        let reply = serde_json::from_str::<Value>(&body).unwrap();
        assert_eq!(reply["permission_options"][0]["option_id"], "allow_once");
        assert_eq!(reply, json!(expected));
        for invalid in [
            json!({"pane":pane,"session_id":"old"}),
            json!({"pane":pane+1,"session_id":"socket"}),
            json!({"pane":pane}),
            json!({"pane":pane,"session_id":""}),
            json!({"pane":pane.to_string(),"session_id":"socket"}),
        ] {
            assert!(read(&ui, &invalid).is_err());
        }

        let (other, _rx) = daemon.add_client();
        let denied = || {
            assert!(read(&other, &params).is_err());
            assert!(
                daemon
                    .ext_call(&other, "acp.state", params.clone())
                    .is_err()
            );
        };
        denied();
        *other.principal.lock() = ui.principal.lock().clone();
        denied();
        *other.principal.lock() = None;
        other.ext.store(true, Ordering::Relaxed);
        other.remote_ext_ui.store(true, Ordering::Relaxed);
        denied();
        *other.principal.lock() = Some(Principal::default());
        denied();
        other.remote_ext_ui.store(false, Ordering::Relaxed);
        *other.principal.lock() = Some(Principal {
            kind: PrincipalKind::Tailscale,
            ..Default::default()
        });
        denied();
        assert_eq!(
            read(&other, &params).unwrap_err(),
            "acp.state is not permitted for this client"
        );
        other.remote_ext_ui.store(true, Ordering::Relaxed);
        assert!(read(&other, &params).is_ok());
        other.remote_ext_ui.store(false, Ordering::Relaxed);
        other.mobile_ext_ui.store(true, Ordering::Relaxed);
        assert!(read(&other, &params).is_ok());
        other.share_pending.store(true, Ordering::Release);
        denied();
        other.share_authenticated.store(true, Ordering::Release);
        other.share_pending.store(false, Ordering::Release);
        denied();

        assert_eq!(session.snapshot_notice(), expected);
        assert!(daemon.unread.lock().contains(&pane));
        assert!(
            daemon
                .pane(pane)
                .unwrap()
                .state
                .lock()
                .agent_subscribers
                .is_empty()
        );
        assert!(rx.try_recv().is_err());

        // An idle resume may have no subsequent notice to restore controls.
        {
            let mut st = session.state.lock();
            st.turn_active = false;
            st.pending_permissions.clear();
        }
        assert_eq!(
            daemon.ext_call(&ui, "acp.state", params.clone()).unwrap(),
            json!(session.snapshot_notice())
        );
        daemon.acp.close_pane_and_notify(&daemon, pane);
        assert!(read(&ui, &params).is_err());
        let _ = daemon.close_pane(pane);
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn acp_socket_dispatch_orders_stop_and_keeps_legacy_prompts_out_of_the_wait_pool() {
        use thurm_proto::{
            Principal, PrincipalKind, Request, Response, ServerMessage, ext::method,
        };

        let base =
            std::env::temp_dir().join(format!("thurm-acp-socket-{}", new_turn_scope().unwrap()));
        std::fs::create_dir(&base).unwrap();
        let wire = base.join("requests.jsonl");
        let daemon = Daemon::new(
            Config::default(),
            base.join("daemon.sock"),
            base.join("state"),
            Arc::new(AtomicBool::new(false)),
        );
        let pane = daemon
            .create_pane(
                CreatePane {
                    cwd: Some(base.to_string_lossy().into_owned()),
                    command: Some(vec!["/bin/cat".into()]),
                    ..Default::default()
                },
                None,
            )
            .unwrap();
        let (ui, rx) = daemon.add_client();
        *ui.principal.lock() = Some(Principal {
            kind: PrincipalKind::Peer,
            uid: Some(unsafe { libc::getuid() }),
            ..Default::default()
        });
        ui.ui.store(true, Ordering::Relaxed);
        ui.ext_ui.store(true, Ordering::Relaxed);
        let mut cmd = std::process::Command::new("/bin/sh");
        cmd.args(["-c", r#"exec cat > "$WIRE""#]).env("WIRE", &wire);
        let session = Arc::new(AcpSession::new(
            pane,
            Arc::downgrade(&daemon.pane(pane).unwrap()),
            1,
            new_turn_scope().unwrap(),
            "mock".into(),
            "Mock".into(),
            base.to_owned(),
            false,
            Arc::new(AcpClient::spawn(cmd).unwrap()),
        ));
        {
            let mut st = session.state.lock();
            st.session_id = Some("socket".into());
            st.supports_steering = true;
        }
        daemon
            .acp
            .state
            .lock()
            .sessions
            .insert(pane, Arc::clone(&session));
        let send = |id, method: &str, params: Value| {
            daemon.handle(
                &ui,
                id,
                Request::Ext {
                    method: method.into(),
                    params: params.to_string(),
                },
            );
        };
        let read = |target| loop {
            if let ServerMessage::Response { id, result } =
                rx.recv_timeout(Duration::from_secs(2)).unwrap()
            {
                assert_eq!(id, target);
                break result.map(|response| {
                    let Response::Text(json) = response else {
                        panic!("expected JSON")
                    };
                    serde_json::from_str::<Value>(&json).unwrap()
                });
            }
        };
        let permits: Vec<_> = std::iter::from_fn(|| daemon.wait_pool.try_reserve().ok()).collect();
        assert_eq!(permits.len(), daemon.wait_pool.capacity());
        send(
            1,
            method::ACP_STEER,
            json!({"pane":pane,"text":"first","delivery":"follow_up"}),
        );
        send(
            2,
            method::ACP_STEER,
            json!({"pane":pane,"text":"queued","delivery":"follow_up"}),
        );
        let guard = json!({
            "pane":pane,"text":"intervene","delivery":"interrupt",
            "expected_turn_id":session.snapshot_notice().turn_id
        });
        send(3, method::ACP_STEER, guard.clone());
        // No reply has been read. Only the acknowledgement wait can require a worker.
        send(
            4,
            method::ACP_CANCEL,
            json!({"pane":pane,"pause_queue":true}),
        );
        assert_eq!(read(1).unwrap()["lane"], "prompt");
        assert_eq!(read(2).unwrap()["lane"], "queue");
        assert!(read(3).unwrap_err().contains("pool"));
        assert_eq!(read(4).unwrap()["ok"], true);
        let state = session.snapshot_notice();
        assert!(state.stopping && state.queue_count == 0);
        assert!(session.state.lock().pending_steer.is_none());
        drop(permits);

        // The mock does not reply. Simulate its next turn, start a guarded steer, then
        // deliver Stop over the same connection while the reply is still outstanding.
        session.state.lock().stopping = false;
        send(5, method::ACP_STEER, guard);
        assert!(session.state.lock().pending_steer.is_some());
        send(
            6,
            method::ACP_CANCEL,
            json!({"pane":pane,"pause_queue":true}),
        );
        assert_eq!(read(6).unwrap()["ok"], true);
        let Some(InFlightSteer::Guarded { ack, .. }) = session.state.lock().pending_steer.take()
        else {
            panic!("Stop must retain the guarded reply");
        };
        ack.try_send(false).unwrap();
        assert!(read(5).unwrap_err().contains("rejected"));

        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        let methods = loop {
            let sent: Vec<_> = std::fs::read_to_string(&wire)
                .unwrap_or_default()
                .lines()
                .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                .map(|message| message["method"].as_str().unwrap().to_owned())
                .collect();
            if sent.len() >= 4 {
                break sent;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "wire messages: {sent:?}"
            );
            std::thread::sleep(Duration::from_millis(10));
        };
        assert_eq!(
            methods,
            [
                "session/prompt",
                "session/cancel",
                "_session/steering",
                "session/cancel"
            ]
        );
        daemon.acp.close_pane_and_notify(&daemon, pane);
        let _ = daemon.close_pane(pane);
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn cancel_pause_queue_never_orders_claimed_followup_after_cancel() {
        let base = std::env::temp_dir().join(format!(
            "thurm-acp-cancel-drain-order-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let wire_log = base.join("wire.log");
        let daemon = Daemon::new(
            Config::default(),
            base.join("daemon.sock"),
            base.join("state"),
            Arc::new(AtomicBool::new(false)),
        );
        let pane_id = daemon
            .create_pane(
                CreatePane {
                    cwd: Some(base.to_string_lossy().into_owned()),
                    command: Some(vec!["/bin/sh".into(), "-c".into(), "exec sleep 30".into()]),
                    ..CreatePane::default()
                },
                None,
            )
            .unwrap();
        let pane = daemon.pane(pane_id).unwrap();
        daemon.reset_acp_stream_for_pane(&pane, 1, "mock", Some("s-order"));

        let script = r#"
import json, os, sys
log_path = os.environ["ACP_WIRE_LOG"]
def record(entry):
    with open(log_path, "a", encoding="utf-8") as f:
        f.write(entry + "\n")
for line in sys.stdin:
    msg = json.loads(line)
    m = msg.get("method")
    if m == "session/prompt":
        text = msg["params"]["prompt"][0]["text"]
        record(f"session/prompt:{text}")
    elif m == "session/cancel":
        record("session/cancel")
    elif m == "session/close":
        break
"#;
        let mut cmd = std::process::Command::new("python3");
        cmd.args(["-u", "-c", script]);
        cmd.env("ACP_WIRE_LOG", &wire_log);
        let client = Arc::new(AcpClient::spawn(cmd).unwrap());
        let sess = Arc::new(AcpSession::new(
            pane_id,
            Arc::downgrade(&pane),
            1,
            new_turn_scope().unwrap(),
            "mock".into(),
            "Mock".into(),
            base.clone(),
            false,
            Arc::clone(&client),
        ));
        {
            let mut st = sess.state.lock();
            st.session_id = Some("s-order".into());
            st.turn_active = false;
            st.stopping = false;
            st.queue.push(QueuedPrompt {
                text: "claimed-followup".into(),
                delivery: Delivery::FollowUp,
            });
        }
        daemon
            .acp
            .state
            .lock()
            .sessions
            .insert(pane_id, Arc::clone(&sess));

        // Park drain_next_queued deterministically AFTER it pops the follow-up from `st.queue`
        // and releases `session.state`, right inside `push_stream_item` before `session_prompt`.
        let stream_guard = pane.agent_stream.lock();
        let drain_daemon = Arc::clone(&daemon);
        let drain_sess = Arc::clone(&sess);
        let t_drain = std::thread::spawn(move || {
            drain_next_queued(&drain_daemon, &drain_sess);
        });

        let claim_deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            let claimed = {
                let st = sess.state.lock();
                st.queue.is_empty() && st.turn_active
            };
            if claimed {
                break;
            }
            assert!(
                std::time::Instant::now() < claim_deadline,
                "timed out waiting for drain_next_queued to claim follow-up"
            );
            std::thread::sleep(Duration::from_millis(5));
        }

        // Now overlap explicit Stop (`pause_queue: true`) with the parked drain.
        let cancel_daemon = Arc::clone(&daemon);
        let t_cancel = std::thread::spawn(move || {
            cancel_daemon
                .acp
                .cancel(&cancel_daemon, pane_id, true)
                .unwrap();
        });
        // Give the cancel thread a chance to overtake drain if ordering were broken.
        std::thread::sleep(Duration::from_millis(80));
        drop(stream_guard);

        t_drain.join().unwrap();
        t_cancel.join().unwrap();

        let wait_deadline = std::time::Instant::now() + Duration::from_secs(5);
        let wire = loop {
            let lines: Vec<String> = std::fs::read_to_string(&wire_log)
                .unwrap_or_default()
                .lines()
                .map(str::to_owned)
                .collect();
            if lines.len() >= 2 {
                break lines;
            }
            assert!(
                std::time::Instant::now() < wait_deadline,
                "timed out waiting for wire log entries, got {lines:?}"
            );
            std::thread::sleep(Duration::from_millis(10));
        };
        assert_eq!(
            wire,
            vec!["session/prompt:claimed-followup", "session/cancel"],
            "claimed follow-up prompt must never appear after session/cancel on the wire"
        );

        daemon.acp.close_pane_and_notify(&daemon, pane_id);
        let _ = daemon.close_pane(pane_id);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn cancelled_initial_prompt_drains_queued_follow_up() {
        let base = std::env::temp_dir().join(format!(
            "thurm-acp-init-cancel-drain-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let wire_log = base.join("wire.log");
        let daemon = Daemon::new(
            Config::default(),
            base.join("daemon.sock"),
            base.join("state"),
            Arc::new(AtomicBool::new(false)),
        );
        let pane_id = daemon
            .create_pane(
                CreatePane {
                    cwd: Some(base.to_string_lossy().into_owned()),
                    command: Some(vec!["/bin/sh".into(), "-c".into(), "exec sleep 30".into()]),
                    ..CreatePane::default()
                },
                None,
            )
            .unwrap();
        let pane = daemon.pane(pane_id).unwrap();
        daemon.reset_acp_stream_for_pane(&pane, 1, "mock", Some("s-init"));

        let script = r#"
import json, os, sys
log_path = os.environ["ACP_WIRE_LOG"]
def record(entry):
    with open(log_path, "a", encoding="utf-8") as f:
        f.write(entry + "\n")
for line in sys.stdin:
    msg = json.loads(line)
    m = msg.get("method")
    if m == "session/prompt":
        text = msg["params"]["prompt"][0]["text"]
        record(f"session/prompt:{text}")
    elif m == "session/close":
        break
"#;
        let mut cmd = std::process::Command::new("python3");
        cmd.args(["-u", "-c", script]);
        cmd.env("ACP_WIRE_LOG", &wire_log);
        let client = Arc::new(AcpClient::spawn(cmd).unwrap());
        let sess = Arc::new(AcpSession::new(
            pane_id,
            Arc::downgrade(&pane),
            1,
            new_turn_scope().unwrap(),
            "mock".into(),
            "Mock".into(),
            base.clone(),
            false,
            client,
        ));
        {
            let mut st = sess.state.lock();
            st.session_id = Some("s-init".into());
            // Simulate complete_startup having claimed the initial turn, followed by a
            // non-clearing cancel (pause_queue: false / Lane::Interrupt) with a queued follow-up.
            st.turn_active = true;
            st.stopping = true;
            st.queue.push(QueuedPrompt {
                text: "queued-after-init-cancel".into(),
                delivery: Delivery::Interrupt,
            });
        }
        daemon
            .acp
            .state
            .lock()
            .sessions
            .insert(pane_id, Arc::clone(&sess));

        dispatch_initial_prompt(&daemon, &sess, "s-init", Some("initial".into()));

        let wait_deadline = std::time::Instant::now() + Duration::from_secs(5);
        let wire = loop {
            let lines: Vec<String> = std::fs::read_to_string(&wire_log)
                .unwrap_or_default()
                .lines()
                .map(str::to_owned)
                .collect();
            if !lines.is_empty() {
                break lines;
            }
            assert!(
                std::time::Instant::now() < wait_deadline,
                "timed out waiting for queued prompt to drain after cancelled initial prompt"
            );
            std::thread::sleep(Duration::from_millis(10));
        };
        assert_eq!(
            wire,
            vec!["session/prompt:queued-after-init-cancel"],
            "cancelled initial prompt must not be sent and queued follow-up must drain"
        );
        {
            let st = sess.state.lock();
            assert!(st.queue.is_empty(), "queued prompt should have been drained");
            assert!(st.turn_active, "drained prompt should activate a turn");
            assert!(!st.stopping, "stopping must be cleared after draining");
        }

        daemon.acp.close_pane_and_notify(&daemon, pane_id);
        let _ = daemon.close_pane(pane_id);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn cancel_pause_queue_when_idle_clears_queue_without_wedging_stopping_or_rewind() {
        use std::time::Instant;
        use thurm_proto::{Event, ServerMessage};

        let base = std::env::temp_dir().join(format!(
            "thurm-acp-cancel-idle-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let wire_log = base.join("wire.log");
        let daemon = Daemon::new(
            Config::default(),
            base.join("daemon.sock"),
            base.join("state"),
            Arc::new(AtomicBool::new(false)),
        );
        let pane_id = daemon
            .create_pane(
                CreatePane {
                    cwd: Some(base.to_string_lossy().into_owned()),
                    command: Some(vec!["/bin/sh".into(), "-c".into(), "exec sleep 30".into()]),
                    ..CreatePane::default()
                },
                None,
            )
            .unwrap();
        let pane = daemon.pane(pane_id).unwrap();

        let (ui, ui_rx) = daemon.add_client();
        *ui.principal.lock() = Some(thurm_proto::Principal {
            kind: thurm_proto::PrincipalKind::Peer,
            uid: Some(unsafe { libc::getuid() }),
            ..Default::default()
        });
        ui.ui.store(true, Ordering::Relaxed);
        ui.ext_ui.store(true, Ordering::Relaxed);

        let script = r#"
import json, os, sys
log_path = os.environ["ACP_WIRE_LOG"]
def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()
def record(entry):
    with open(log_path, "a", encoding="utf-8") as f:
        f.write(entry + "\n")
for line in sys.stdin:
    msg = json.loads(line)
    m = msg.get("method")
    rid = msg.get("id")
    if m == "initialize":
        send({"jsonrpc": "2.0", "id": rid, "result": {"protocolVersion": 1, "agentCapabilities": {"sessionCapabilities": {"fork": {}}}, "_meta": {"steering": {"supported": True}}}})
    elif m == "session/new":
        send({"jsonrpc": "2.0", "id": rid, "result": {"sessionId": "s-idle"}})
        send({"jsonrpc": "2.0", "method": "session/update", "params": {
            "sessionId": "s-idle", "update": {"sessionUpdate": "user_message_chunk",
            "messageId": "m-1", "content": {"type": "text", "text": "previous turn"}}}})
    elif m == "session/prompt":
        record("session/prompt")
    elif m == "session/cancel":
        record("session/cancel")
    elif m == "session/fork":
        record("session/fork")
        send({"jsonrpc": "2.0", "id": rid, "result": {"sessionId": "s-rewound"}})
    elif m == "session/close":
        send({"jsonrpc": "2.0", "id": rid, "result": {}})
        break
"#;
        let mut cmd = std::process::Command::new("python3");
        cmd.args(["-u", "-c", script]);
        cmd.env("ACP_WIRE_LOG", &wire_log);
        let agent = thurm_acp::AgentInfo {
            id: "mock".into(),
            name: "Mock".into(),
            cli: None,
            cli_path: None,
            launch: thurm_acp::Launch::Command {
                program: "python3".into(),
                args: vec![],
                env: vec![],
            },
            source: thurm_acp::Source::Custom,
            available: true,
            supports_message_cut: true,
        };
        let req = AcpStartRequest {
            agent: "mock".into(),
            cwd: Some(base.to_string_lossy().into_owned()),
            pane: Some(pane_id),
            ..Default::default()
        };
        daemon
            .acp
            .start_with_command(&daemon, req, agent, base.clone(), cmd)
            .unwrap();

        // start_with_command publishes the session before its startup drain.
        // Wait for the next wire event to be handled before seeding an idle queue.
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let message = ui_rx
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .expect("missing post-startup ACP notice");
            if let ServerMessage::Event(Event::Ext { name, payload }) = message
                && name == thurm_proto::ext::notice::ACP_STATE_CHANGED
                && let Ok(notice) = serde_json::from_str::<AcpStateNotice>(&payload)
                && notice.pane == pane_id
                && notice.rewindable_message_ids == ["m-1"]
            {
                break;
            }
        }
        let sess = daemon.acp.get(pane_id).unwrap();
        {
            let mut st = sess.state.lock();
            assert!(!st.turn_active, "session should start idle");
            assert!(!st.stopping);
            st.queue.push(QueuedPrompt {
                text: "stale-follow-up".into(),
                delivery: Delivery::FollowUp,
            });
        }
        while ui_rx.try_recv().is_ok() {}

        daemon.acp.cancel(&daemon, pane_id, true).unwrap();

        {
            let st = sess.state.lock();
            assert!(st.queue.is_empty(), "queued follow-up must be cleared");
            assert!(
                !st.stopping,
                "stopping must stay false when cancelling an idle session"
            );
            assert!(!st.turn_active);
        }

        let mut saw_clear_notice = false;
        while let Ok(msg) = ui_rx.try_recv() {
            if let ServerMessage::Event(Event::Ext { name, payload }) = msg
                && name == thurm_proto::ext::notice::ACP_STATE_CHANGED
                && let Ok(n) = serde_json::from_str::<AcpStateNotice>(&payload)
            {
                assert!(
                    !n.stopping,
                    "idle cancel notice must not report stopping=true"
                );
                if n.queue_count == 0 && !n.turn_active {
                    saw_clear_notice = true;
                }
            }
        }
        assert!(
            saw_clear_notice,
            "expected acp.state_changed with queue_count=0 and stopping=false"
        );

        let rewound = daemon
            .acp
            .rewind(
                &daemon,
                AcpRewindRequest {
                    pane: pane_id,
                    message_id: "m-1".into(),
                    fingerprint: None,
                    occurrence: None,
                },
            )
            .expect("rewind must not be wedged by cancel on an idle session");
        assert_eq!(rewound.session_id.as_deref(), Some("s-rewound"));

        // The agent records the fork before replying, after all earlier requests.
        let wire = std::fs::read_to_string(&wire_log).expect("read idle Stop wire log");
        assert!(
            wire.lines().any(|line| line == "session/fork"),
            "missing rewind checkpoint in idle Stop wire log: {wire:?}"
        );
        assert!(
            !wire.contains("session/prompt"),
            "a cleared follow-up must never reach the agent: {wire:?}"
        );
        assert!(
            !wire.contains("session/cancel"),
            "idle cancel with no active turn or in-flight steer must not send session/cancel; got {wire:?}"
        );

        // Also check !turn_active && steering_in_flight: sends session/cancel, suppresses
        // requeue, and does NOT wedge stopping=true.
        {
            let mut st = sess.state.lock();
            st.turn_active = false;
            st.stopping = false;
            st.pending_steer = Some(InFlightSteer::Legacy(PendingSteer {
                prompt: QueuedPrompt {
                    text: "late-steer".into(),
                    delivery: Delivery::Interrupt,
                },
                before: 0,
            }));
            st.queue.push(QueuedPrompt {
                text: "clear-me".into(),
                delivery: Delivery::FollowUp,
            });
        }
        daemon.acp.cancel(&daemon, pane_id, true).unwrap();
        {
            let st = sess.state.lock();
            assert!(st.queue.is_empty());
            assert!(matches!(
                st.pending_steer,
                Some(InFlightSteer::Cancelled(_))
            ));
            assert!(
                !st.stopping,
                "stopping must stay false when !turn_active && steering_in_flight"
            );
        }
        let wait_deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            let wire = std::fs::read_to_string(&wire_log).expect("read idle Stop wire log");
            if wire.lines().any(|l| l == "session/cancel") {
                break;
            }
            assert!(
                std::time::Instant::now() < wait_deadline,
                "expected session/cancel when steering_in_flight is true"
            );
            std::thread::sleep(Duration::from_millis(10));
        }

        let _ = pane;
        daemon.acp.close_pane_and_notify(&daemon, pane_id);
        let _ = daemon.close_pane(pane_id);
        let _ = std::fs::remove_dir_all(&base);
    }
}
