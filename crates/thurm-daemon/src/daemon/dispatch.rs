//! Request admission, thread-pool routing, and protocol request dispatch.

use super::*;

fn parse_ext_params(params: &str) -> Result<serde_json::Value, String> {
    if params.trim().is_empty() {
        Ok(serde_json::Value::Null)
    } else {
        serde_json::from_str(params).map_err(|e| format!("parameters: {e}"))
    }
}

fn steer_response(response: thurm_proto::ext::AcpSteerResponse) -> Result<Response, String> {
    serde_json::to_string(&response)
        .map(Response::Text)
        .map_err(|e| e.to_string())
}

pub(super) fn project_layout_json_for_client(
    raw: &str,
    plugin_blocks: bool,
    opaque_nodes: bool,
) -> Option<String> {
    if plugin_blocks && opaque_nodes {
        return Some(raw.to_owned());
    }
    let layout: Layout = serde_json::from_str(raw).ok()?;
    match (plugin_blocks, opaque_nodes) {
        (true, true) => Some(raw.to_owned()),
        (false, false) => {
            if !layout.has_non_legacy_surfaces() {
                return Some(raw.to_owned());
            }
            serde_json::to_string(&layout.project_legacy_plugin_blocks()).ok()
        }
        (false, true) => {
            if !layout.has_plugin_blocks() {
                return Some(raw.to_owned());
            }
            serde_json::to_string(&layout.project_without_plugin_blocks()).ok()
        }
        (true, false) => {
            if !layout.has_unknown_nodes() {
                return Some(raw.to_owned());
            }
            serde_json::to_string(&layout.project_without_unknown_nodes()).ok()
        }
    }
}

fn write_blocked_by_caps(
    existing: &Layout,
    plugin_blocks: bool,
    opaque_nodes: bool,
) -> Option<&'static str> {
    if !plugin_blocks && existing.has_plugin_blocks() {
        Some("update Thurm to modify a layout containing plugin blocks")
    } else if !opaque_nodes && existing.has_unknown_nodes() {
        Some("update Thurm to modify a layout containing newer surface types")
    } else {
        None
    }
}

pub(super) fn is_protected_agent_setting_key(key: &str) -> bool {
    let mut parts = key.split('.').map(str::trim);
    parts.next() == Some("agents")
        && parts.next().is_none_or(|part| {
            matches!(
                part,
                "" | "policy"
                    | "managed_roots"
                    | "managed_remote"
                    | "managed_persist"
                    | "managed_codex_full_access"
                    | "launcher_allow_full_access"
                    | "launcher_allow_remote_full_access"
                    | "launcher_models"
                    | "acp"
            )
        })
}

impl Daemon {
    pub(super) fn apply_input_meta(
        &self,
        pane: &Arc<Pane>,
        st: &mut PaneState,
        meta: PendingInputMeta,
    ) {
        if meta.active_size {
            self.touch_used_for_client(meta.client_id, st);
        }
        if meta.non_empty {
            st.typed = true;
            st.agent.prompt.interrupted();
        }
        st.note_activity();
        st.cancel_suspending();
        st.agent.apply_input_meta(meta.submits, meta.answers);
        self.acknowledge_programs(pane.id, st);
        if meta.non_empty {
            self.state_notify.notify();
        }
    }

    pub(super) fn flush_pending_meta(&self, pane: &Arc<Pane>, st: &mut PaneState) {
        if st.is_hidden() {
            let _ = pane.take_pending_meta();
            return;
        }
        if let Some(meta) = pane.take_pending_meta() {
            self.apply_input_meta(pane, st, meta);
        }
    }

    pub(super) fn prepare_subscribe(
        &self,
        client: &Arc<Client>,
        pane: PaneId,
        since_seq: Option<u64>,
    ) -> Result<Option<PendingAttach>, String> {
        self.with_awake_pane(pane, |p, st| {
            client.add_subscribed(pane);
            match since_seq {
                None => st.prepare_attach(p, vec![(client.clone(), true)]),
                Some(since_seq) => {
                    if client.delta_attach.load(Ordering::Relaxed)
                        && !client.backlogged()
                        && let Some(steps) = st.ring.delta_since(since_seq)
                    {
                        let needs_anchor = !matches!(steps.last(), Some(DeltaStep::Output { .. }));
                        for step in steps {
                            match step {
                                DeltaStep::Output { end_seq, data } => {
                                    client.send(ServerMessage::Event(Event::AttachDelta {
                                        pane,
                                        seq: end_seq,
                                        data,
                                    }));
                                }
                                DeltaStep::Resize(size) => {
                                    client
                                        .send(ServerMessage::Event(Event::Resized { pane, size }));
                                }
                            }
                        }
                        if needs_anchor {
                            client.send(ServerMessage::Event(Event::AttachDelta {
                                pane,
                                seq: st.ring.head_seq(),
                                data: Vec::new(),
                            }));
                        }
                        let emit_size_owner = st
                            .subscribers
                            .get(&client.id)
                            .is_some_and(|s| s.pending_size_owner)
                            || client.pane_owner.load(Ordering::Relaxed);
                        st.subscribers.insert(client.id, Subscriber::default());
                        if emit_size_owner && client.pane_owner.load(Ordering::Relaxed) {
                            client.send(ServerMessage::Event(Event::SizeOwner {
                                pane,
                                yours: st.size_owner == Some(client.id),
                            }));
                        }
                        None
                    } else {
                        st.prepare_attach(p, vec![(client.clone(), true)])
                    }
                }
            }
        })
    }

    fn remote_not_allowed_error(client: &Client) -> String {
        match client.principal.lock().as_ref().map(|p| p.kind) {
            Some(thurm_proto::PrincipalKind::WireGuard) => "not allowed over wireguard".into(),
            Some(thurm_proto::PrincipalKind::Iroh) => "not allowed over iroh".into(),
            _ => "not allowed over the tailnet".into(),
        }
    }

    fn require_local_peer(&self, client: &Client, req: &Request) -> Result<(), String> {
        let strictly_verified_local = matches!(
            req,
            Request::GetPolicyAudit(_)
                | Request::ClearPolicyAudit
                | Request::TailnetDiscover(_)
                | Request::HostBookTrustWriter { .. }
                | Request::HostBookUntrustWriter { .. }
                | Request::HostBookListWriters
                | Request::NvimRegister { .. }
                | Request::NvimSplit { .. }
                | Request::NvimOpen { .. }
                | Request::ExportReplay { .. }
                | Request::CreateShare { .. }
                | Request::ListShares
                | Request::RevokeShare { .. }
                | Request::AnswerShareControl { .. }
                | Request::AgentHookWithDecision { .. }
                | Request::IosBuilds(_)
        );
        if strictly_verified_local && !client.is_verified_local_peer() {
            return Err(Self::remote_not_allowed_error(client));
        }
        let privileged = matches!(
            req,
            Request::RunCommand { .. }
                | Request::SetSetting { .. }
                | Request::SetTheme { .. }
                | Request::ReloadConfig
                | Request::Shutdown { .. }
                | Request::RevokePhone { .. }
                | Request::TailscaleStatus
                | Request::TailscaleEnable { .. }
                | Request::TailscaleDisable
                | Request::TailscaleLogin
                | Request::TailscaleLogout
                | Request::TailscaleRename { .. }
                | Request::IrohStatus
                | Request::IrohAuthorizePeer { .. }
                | Request::IrohRevokePeer { .. }
                | Request::Ui(
                    thurm_proto::UiCommand::BrowserOpen { .. }
                    | thurm_proto::UiCommand::BrowserNavigate { .. }
                    | thurm_proto::UiCommand::BrowserClose { .. },
                )
        );
        if privileged && !client.is_local_peer() {
            return Err(Self::remote_not_allowed_error(client));
        }
        Ok(())
    }

    pub(super) fn spawn_pool_request<F>(
        &self,
        pool: &WorkerPool,
        client: &Arc<Client>,
        id: u64,
        f: F,
    ) -> Result<(), String>
    where
        F: FnOnce() -> Result<Response, String> + Send + 'static,
    {
        let client = client.clone();
        pool.try_submit(move || {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f))
                .unwrap_or_else(|_| Err("the daemon hit an internal error".into()));
            if id != 0 {
                client.send(ServerMessage::Response { id, result });
            }
        })
        .map_err(|e| e.to_string())
    }

    pub(super) fn spawn_request<F>(&self, client: &Arc<Client>, id: u64, f: F) -> Result<(), String>
    where
        F: FnOnce() -> Result<Response, String> + Send + 'static,
    {
        self.spawn_pool_request(&self.request_pool, client, id, f)
    }

    pub(super) fn spawn_wait<F>(&self, client: &Arc<Client>, id: u64, f: F) -> Result<(), String>
    where
        F: FnOnce() -> Result<Response, String> + Send + 'static,
    {
        self.spawn_pool_request(&self.wait_pool, client, id, f)
    }

    pub(super) fn spawn_wait_with_permit<F>(
        &self,
        permit: PoolPermit,
        client: &Arc<Client>,
        id: u64,
        f: F,
    ) -> Result<(), String>
    where
        F: FnOnce() -> Result<Response, String> + Send + 'static,
    {
        let client = client.clone();
        self.wait_pool
            .submit_with_permit(permit, move || {
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f))
                    .unwrap_or_else(|_| Err("the daemon hit an internal error".into()));
                if id != 0 {
                    client.send(ServerMessage::Response { id, result });
                }
            })
            .map_err(|e| e.to_string())
    }

    /// Keep launches from one connection in wire order. Each queued request
    /// consumes a pool permit, but only the head needs a worker.
    fn enqueue_launch(
        self: &Arc<Self>,
        client: &Arc<Client>,
        id: u64,
        req: Request,
    ) -> Result<(), String> {
        let permit = self.launch_pool.try_reserve().map_err(|e| e.to_string())?;
        let mut pending = client.pending_launches.lock();
        if let Some(queue) = pending.as_mut() {
            queue.push_back((id, req, permit));
            return Ok(());
        }
        let daemon = self.clone();
        let c = client.clone();
        self.launch_pool
            .submit_with_permit(permit, move || {
                let mut current = (id, req);
                loop {
                    let (id, req) = current;
                    if c.disconnected_for_launch() {
                        *c.pending_launches.lock() = None;
                        return;
                    }
                    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        daemon.dispatch(&c, req)
                    }))
                    .unwrap_or_else(|_| Err("the daemon hit an internal error".into()));
                    if id != 0 {
                        c.send(ServerMessage::Response { id, result });
                    }
                    let mut pending = c.pending_launches.lock();
                    let Some((id, req, _permit)) = pending.as_mut().and_then(VecDeque::pop_front)
                    else {
                        *pending = None;
                        return;
                    };
                    current = (id, req);
                }
            })
            .map_err(|e| e.to_string())?;
        *pending = Some(VecDeque::new());
        Ok(())
    }

    pub fn handle(self: &Arc<Self>, client: &Arc<Client>, id: u64, req: Request) {
        *self.last_activity.lock() = Instant::now();
        if let Err(e) = self.authorize_share_request(client, &req) {
            if id != 0 {
                client.send(ServerMessage::Response { id, result: Err(e) });
            }
            return;
        }
        if let Err(e) = self.require_local_peer(client, &req) {
            if id != 0 {
                client.send(ServerMessage::Response { id, result: Err(e) });
            }
            return;
        }
        let shutting_down = matches!(req, Request::Shutdown { .. });
        let result = match req {
            // Answered once no post to the forgotten devices can still be on its way, which can
            // take the relay's timeout: off this client's request thread.
            req @ (Request::UnregisterPushDevice { .. } | Request::RevokePhone { .. }) => {
                let daemon = self.clone();
                let c = client.clone();
                match self.spawn_request(client, id, move || {
                    let result = daemon.dispatch(&c, req);
                    daemon.push.settle();
                    result
                }) {
                    Ok(()) => return,
                    Err(e) => Err(e),
                }
            }
            // The app may ask the user first. Admitted (a slot taken) before the pool task.
            req if req.is_clipboard_tool() => {
                let Some((pane, ask)) = clip::Ask::of(req) else {
                    unreachable!("a clipboard request")
                };
                match self.clipboard_admit(client, pane, &ask) {
                    Err(e) => Err(e),
                    Ok((slot, bytes)) => {
                        let daemon = self.clone();
                        let client = client.clone();
                        let submitted = self.clipboard_pool.try_submit(move || {
                            let asked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                daemon.clipboard_ask(client.id, pane, ask, bytes)
                            }));
                            let (result, held) = asked.unwrap_or_else(|_| {
                                (Err("the daemon hit an internal error".into()), None)
                            });
                            drop(slot);
                            if id != 0 {
                                client.send(ServerMessage::Response { id, result });
                            }
                            // Counted in the client's queue from here.
                            drop(held);
                        });
                        // Pool rejected: slot and held bytes drop with the closure.
                        if let Err(e) = submitted {
                            Err(e.to_string())
                        } else {
                            return;
                        }
                    }
                }
            }
            // The Tailscale helper can take a while (starting the node, signing out, peer probes).
            req @ (Request::TailscaleEnable { .. }
            | Request::TailscaleDisable
            | Request::TailscaleLogin
            | Request::TailscaleLogout
            | Request::TailscaleRename { .. }
            | Request::TailnetDiscover(_)
            | Request::HostBookGet
            | Request::HostBookSyncPush(_)
            | Request::HostBookTrustWriter { .. }
            | Request::HostBookUntrustWriter { .. }
            | Request::HostBookListWriters) => {
                let daemon = self.clone();
                let c = client.clone();
                match self.spawn_request(client, id, move || daemon.dispatch(&c, req)) {
                    Ok(()) => return,
                    Err(e) => Err(e),
                }
            }
            Request::AgentPrompt {
                pane,
                text,
                wait,
                timeout_ms,
            } => {
                let permit = if wait {
                    Some(self.wait_pool.try_reserve().map_err(|e| e.to_string()))
                } else {
                    None
                };
                match permit {
                    Some(Err(e)) => Err(e),
                    permit => match self.submit_agent_prompt(pane, &text, timeout_ms) {
                        Err(error) => Err(error),
                        Ok(ticket) if !wait => {
                            let _ = ticket;
                            Ok(Response::AgentPrompt(
                                thurm_proto::AgentPromptOutcome::Submitted,
                            ))
                        }
                        Ok(ticket) => {
                            let permit = permit.expect("wait permit reserved").expect("ok");
                            let daemon = self.clone();
                            let client_id = client.id;
                            match self.spawn_wait_with_permit(permit, client, id, move || {
                                daemon
                                    .wait_agent_prompt(client_id, pane, ticket)
                                    .map(Response::AgentPrompt)
                            }) {
                                Ok(()) => return,
                                Err(e) => Err(e),
                            }
                        }
                    },
                }
            }
            Request::Wait {
                pane,
                until,
                timeout_ms,
            } => {
                let daemon = self.clone();
                let client_id = client.id;
                match self.spawn_wait(client, id, move || {
                    daemon.wait(client_id, pane, until, timeout_ms).map(Response::Wait)
                }) {
                    Ok(()) => return,
                    Err(e) => Err(e),
                }
            }
            Request::Explain { pane } => {
                let daemon = self.clone();
                match self.spawn_request(client, id, move || {
                    daemon.explain(pane).map(Response::Text)
                }) {
                    Ok(()) => return,
                    Err(e) => Err(e),
                }
            }
            // Admission and the agent write must happen before the reader can
            // accept a subsequent Stop. The agent's response may arrive later.
            Request::Ext { method, params } if method == thurm_proto::ext::method::ACP_STEER => {
                let submission = parse_ext_params(&params)
                    .and_then(|value| self.submit_ext_steer(client, value));
                match submission {
                    Err(e) => Err(e),
                    Ok(crate::acp::SteerSubmission::Ready(response)) => steer_response(response),
                    Ok(crate::acp::SteerSubmission::Waiting(permit, ack)) => {
                        match self.spawn_wait_with_permit(permit, client, id, move || {
                            ack.wait().and_then(steer_response)
                        }) {
                            Ok(()) => return,
                            // The agent may already have accepted the steer.
                            Err(_) => Err(crate::acp::SteerAck::UNCONFIRMED.into()),
                        }
                    }
                }
            }
            Request::Ext { method, params } if ext::blocks(&method) => {
                let daemon = self.clone();
                let c = client.clone();
                match self.spawn_wait(client, id, move || daemon.ext_request(&c, &method, &params)) {
                    Ok(()) => return,
                    Err(e) => Err(e),
                }
            }
            req @ Request::ApplyLayout { .. } => {
                let daemon = self.clone();
                let c = client.clone();
                match self.spawn_wait(client, id, move || daemon.dispatch(&c, req)) {
                    Ok(()) => return,
                    Err(e) => Err(e),
                }
            }
            req @ (Request::Subscribe { .. } | Request::SubscribeSince { .. }) => {
                let (pane, since_seq) = match req {
                    Request::Subscribe { pane } => (pane, None),
                    Request::SubscribeSince { pane, since_seq } => (pane, Some(since_seq)),
                    _ => unreachable!(),
                };
                match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    self.prepare_subscribe(client, pane, since_seq)
                }))
                .unwrap_or_else(|_| Err("the daemon hit an internal error".into()))
                {
                    Err(e) => Err(e),
                    Ok(None) => Ok(Response::Ok),
                    Ok(Some(pending)) => match self.request_pool.try_reserve() {
                        Ok(permit) => {
                            let c = client.clone();
                            match self.request_pool.submit_with_permit(permit, move || {
                                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(
                                    move || {
                                        pending.commit();
                                        Ok(Response::Ok)
                                    },
                                ))
                                .unwrap_or_else(|_| Err("the daemon hit an internal error".into()));
                                if id != 0 {
                                    c.send(ServerMessage::Response { id, result });
                                }
                            }) {
                                Ok(()) => return,
                                Err(e) => Err(e.to_string()),
                            }
                        }
                        Err(crate::worker_pool::PoolError::Full { .. }) => {
                            std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
                                pending.commit();
                                Ok(Response::Ok)
                            }))
                            .unwrap_or_else(|_| Err("the daemon hit an internal error".into()))
                        }
                        Err(e) => Err(e.to_string()),
                    },
                }
            }
            Request::SubscribeAgent { pane, limit } => {
                let daemon = self.clone();
                let client_inner = client.clone();
                let reply_client = client.clone();
                let submitted = self.request_pool.try_submit(move || {
                    let replied = AtomicBool::new(false);
                    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        daemon.subscribe_agent_inner(&client_inner, pane, limit, |snap| {
                            replied.store(true, Ordering::Release);
                            if id != 0 {
                                reply_client.send(ServerMessage::Response {
                                    id,
                                    result: Ok(Response::AgentStream(snap)),
                                });
                            }
                        })
                    }))
                    .unwrap_or_else(|_| Err("the daemon hit an internal error".into()));
                    if let Err(e) = result
                        && id != 0
                        && !replied.load(Ordering::Acquire)
                    {
                        client_inner.send(ServerMessage::Response { id, result: Err(e) });
                    }
                });
                match submitted {
                    Ok(()) => return,
                    Err(e) => Err(e.to_string()),
                }
            }
            Request::SubscribeAgentV2 { pane, limit } => {
                let daemon = self.clone();
                let client_inner = client.clone();
                let reply_client = client.clone();
                let submitted = self.request_pool.try_submit(move || {
                    let replied = AtomicBool::new(false);
                    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        daemon.subscribe_agent_v2_inner(&client_inner, pane, limit, |snap| {
                            replied.store(true, Ordering::Release);
                            if id != 0 {
                                reply_client.send(ServerMessage::Response {
                                    id,
                                    result: Ok(Response::AgentStreamV2(snap)),
                                });
                            }
                        })
                    }))
                    .unwrap_or_else(|_| Err("the daemon hit an internal error".into()));
                    if let Err(e) = result
                        && id != 0
                        && !replied.load(Ordering::Acquire)
                    {
                        client_inner.send(ServerMessage::Response { id, result: Err(e) });
                    }
                });
                match submitted {
                    Ok(()) => return,
                    Err(e) => Err(e.to_string()),
                }
            }
            change @ Request::IosBuilds(
                thurm_proto::IosBuildsRequest::Publish { .. }
                | thurm_proto::IosBuildsRequest::Remove { .. },
            ) => {
                let daemon = self.clone();
                let c = client.clone();
                let run = move || daemon.dispatch(&c, change);
                match self.spawn_pool_request(&self.ios_pool, client, id, run) {
                    Ok(()) => return,
                    Err(e) => Err(e),
                }
            }
            launch @ Request::LaunchAgentPane { .. } => {
                match self.enqueue_launch(client, id, launch) {
                    Ok(()) => return,
                    Err(e) => Err(e),
                }
            }
            // Slow queries must not block later requests, including the desktop client's reply.
            // Responses carry their request ID.
            slow @ (Request::Complete { .. }
            | Request::SearchPaths { .. }
            | Request::GitDiff { .. }
            | Request::GitDiffScoped { .. }
            | Request::GitCommits { .. }
            | Request::AgentStreamPage { .. }
            | Request::AgentStreamPageV2 { .. }
            | Request::ReadAgentMedia { .. }
            | Request::Processes { .. }
            | Request::Ports { .. }
            // An upload's admission may walk and prune the kept drops.
            | Request::UploadBegin { .. }
            | Request::UploadBeginCwd { .. }
            | Request::DownloadBegin { .. }
            | Request::CopyTo { .. }
            | Request::CopyFrom { .. }
            | Request::WriteTempFile { .. }
            | Request::ExportReplay { .. }) => {
                let daemon = self.clone();
                let c = client.clone();
                match self.spawn_request(client, id, move || daemon.dispatch(&c, slow)) {
                    Ok(()) => return,
                    Err(e) => Err(e),
                }
            }
            other => {
                // A panic answers the request with an error instead of leaving the client
                // waiting forever.
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    self.dispatch(client, other)
                }))
                .unwrap_or_else(|_| Err("the daemon hit an internal error".into()))
            }
        };
        let ok = result.is_ok();
        if id != 0 {
            client.send(ServerMessage::Response { id, result });
        }
        // Only once the reply is queued: the main loop exits soon after it sees the flag, and
        // waits only for replies already queued (see `wait_clients_flushed`).
        if shutting_down && ok {
            self.shutdown.store(true, Ordering::Release);
            self.wake_shutdown_waiters();
            self.state_notify.notify();
        }
    }

    pub(crate) fn dispatch(
        self: &Arc<Self>,
        client: &Arc<Client>,
        req: Request,
    ) -> Result<Response, String> {
        self.authorize_share_request(client, &req)?;
        self.require_local_peer(client, &req)?;
        match req {
            Request::AttachTerminal { pane, size } => self.attach_terminal(client, pane, size),
            Request::DetachTerminal { pane } => self.detach_terminal(client, pane),
            Request::Hello {
                client: name,
                version,
                ui,
                capabilities,
            } => {
                if !thurm_proto::protocol_compatible(version) {
                    return Err(format!(
                        "protocol mismatch: daemon {PROTOCOL_VERSION}, client {version}"
                    ));
                }
                let has = |cap: &str| capabilities.iter().any(|c| c == cap);
                if client.is_share_or_pending() {
                    client.sanitize_for_share();
                    if has(thurm_proto::CAP_DEFLATE) {
                        client.deflate.store(true, Ordering::Relaxed);
                    }
                    if has(thurm_proto::CAP_DEFLATE_V2) {
                        client.deflate_v2.store(true, Ordering::Relaxed);
                        client.deflate.store(true, Ordering::Relaxed);
                    }
                    if has(thurm_proto::CAP_DELTA_ATTACH) {
                        client.delta_attach.store(true, Ordering::Relaxed);
                    }
                    if has(thurm_proto::CAP_AGENT_STREAM) {
                        client.agent_stream.store(true, Ordering::Relaxed);
                    }
                    if has(thurm_proto::CAP_PENDING_PROMPT) {
                        client.pending_prompt.store(true, Ordering::Relaxed);
                    }
                    if has(thurm_proto::CAP_AGENT_ACTIVITY) {
                        client.agent_activity.store(true, Ordering::Relaxed);
                    }
                    if has(thurm_proto::CAP_PANE_TITLES) {
                        client.pane_titles.store(true, Ordering::Relaxed);
                    }
                    if has(thurm_proto::CAP_PANE_UID) {
                        client.pane_uid.store(true, Ordering::Relaxed);
                    }
                    if has(thurm_proto::CAP_AGENT_STATUS_SINCE) {
                        client.pane_status_since.store(true, Ordering::Relaxed);
                    }
                    if has(thurm_proto::CAP_SHARE) {
                        client.share_cap.store(true, Ordering::Relaxed);
                    }
                    if has(thurm_proto::CAP_PRESENCE) {
                        client.presence_cap.store(true, Ordering::Relaxed);
                    }
                    log::info!(
                        "client {} hello (share): {name} (protocol {version})",
                        client.id,
                    );
                    *client.name.lock() = name;
                    return Ok(Response::Hello {
                        version: PROTOCOL_VERSION,
                        daemon_pid: std::process::id(),
                        restored: self.restored.load(Ordering::Relaxed),
                        build: thurm_proto::BUILD.to_owned(),
                        capabilities: thurm_proto::CAPABILITIES
                            .iter()
                            .copied()
                            .filter(|&c| c != thurm_proto::CAP_AGENT_LAUNCHER)
                            .chain([
                                thurm_proto::CAP_PENDING_PROMPT,
                                thurm_proto::CAP_MOBILE_CLIPBOARD,
                                thurm_proto::CAP_MOBILE_EXT_UI,
                                thurm_proto::CAP_MOBILE_EXT_FORWARDS,
                                thurm_proto::CAP_REMOTE_EXT_UI,
                                thurm_proto::CAP_WIDGET_ACTIONS,
                                thurm_proto::CAP_PANE_TITLES,
                                thurm_proto::CAP_PANE_UID,
                            thurm_proto::CAP_AGENT_STATUS_SINCE,
                                thurm_proto::CAP_BROWSER,
                                thurm_proto::CAP_EXT_OPEN_APP,
                                thurm_proto::CAP_EXACT_GIT_ROOT,
                                thurm_proto::CAP_ACP_STOP_QUEUE,
                                thurm_proto::CAP_PLUGIN_BLOCK_LAYOUT,
                                thurm_proto::CAP_OPAQUE_LAYOUT_NODES,
                            ])
                            .map(str::to_owned)
                            .collect(),
                    });
                }
                client.ui.store(ui, Ordering::Relaxed);
                // Capabilities belong to the client's build: a later Hello on the same connection
                // (the Mac app asks again to read the daemon's version, without listing them)
                // must not drop them.
                if has(thurm_proto::CAP_MOBILE) {
                    client.mobile.store(true, Ordering::Relaxed);
                }
                if has(thurm_proto::CAP_PASSIVE_UI) {
                    client.passive_ui.store(true, Ordering::Relaxed);
                }
                if has(thurm_proto::CAP_ACTIVE_SIZE) {
                    client.active_size.store(true, Ordering::Relaxed);
                }
                if has(thurm_proto::CAP_PANE_PAGER) {
                    client.pane_pager.store(true, Ordering::Relaxed);
                }
                if has(thurm_proto::CAP_PANE_OWNER) {
                    client.pane_owner.store(true, Ordering::Relaxed);
                }
                if has(thurm_proto::CAP_STATE_EVENTS) {
                    client.state_events.store(true, Ordering::Relaxed);
                }
                if has(thurm_proto::CAP_AGENT_ACTIVITY) {
                    client.agent_activity.store(true, Ordering::Relaxed);
                }
                if has(thurm_proto::CAP_PANE_TITLES) {
                    client.pane_titles.store(true, Ordering::Relaxed);
                }
                if has(thurm_proto::CAP_PANE_UID) {
                    client.pane_uid.store(true, Ordering::Relaxed);
                }
                if has(thurm_proto::CAP_AGENT_STATUS_SINCE) {
                    client.pane_status_since.store(true, Ordering::Relaxed);
                }
                if has(thurm_proto::CAP_PENDING_PROMPT) {
                    client.pending_prompt.store(true, Ordering::Relaxed);
                }
                if has(thurm_proto::CAP_AGENT_POLICY) {
                    client.agent_policy.store(true, Ordering::Relaxed);
                }
                if has(thurm_proto::CAP_AGENT_STREAM) {
                    client.agent_stream.store(true, Ordering::Relaxed);
                }
                if has(thurm_proto::CAP_DELTA_ATTACH) {
                    client.delta_attach.store(true, Ordering::Relaxed);
                }
                if has(thurm_proto::CAP_UI_LAYOUT) {
                    client.ui_layout.store(true, Ordering::Relaxed);
                }
                if has(thurm_proto::CAP_AGENT_WALL) {
                    client.agent_wall.store(true, Ordering::Relaxed);
                }
                if has(thurm_proto::CAP_FLOATING) {
                    client.floating.store(true, Ordering::Relaxed);
                }
                if has(thurm_proto::CAP_FLOATING_NEW) {
                    client.floating_new.store(true, Ordering::Relaxed);
                }
                if has(thurm_proto::CAP_FLOATING_PLACE) {
                    client.floating_place.store(true, Ordering::Relaxed);
                }
                if has(thurm_proto::CAP_FLOATING_MINIMIZE) {
                    client.floating_minimize.store(true, Ordering::Relaxed);
                }
                if has(thurm_proto::CAP_DEFLATE) {
                    client.deflate.store(true, Ordering::Relaxed);
                }
                if has(thurm_proto::CAP_DEFLATE_V2) {
                    client.deflate_v2.store(true, Ordering::Relaxed);
                    client.deflate.store(true, Ordering::Relaxed);
                }
                if has(thurm_proto::CAP_EXT) {
                    client.ext.store(true, Ordering::Relaxed);
                }
                if has(thurm_proto::CAP_PORT_EVENTS) || has(thurm_proto::CAP_PORT_EVENTS_V2) {
                    client.port_events.store(true, Ordering::Relaxed);
                    if has(thurm_proto::CAP_PORT_EVENTS_V2) {
                        client.port_events_v2.store(true, Ordering::Relaxed);
                    }
                    self.ports.subscribed(self.clone(), client.id);
                }
                if has(thurm_proto::CAP_TODO) {
                    client.todo.store(true, Ordering::Relaxed);
                }
                if has(thurm_proto::CAP_BROWSER) && !client.mobile.load(Ordering::Relaxed) {
                    client.browser.store(true, Ordering::Relaxed);
                }
                if has(thurm_proto::CAP_PLUGIN_BLOCK_LAYOUT) {
                    client.plugin_block_layout.store(true, Ordering::Relaxed);
                }
                if has(thurm_proto::CAP_OPAQUE_LAYOUT_NODES) {
                    client.opaque_layout_nodes.store(true, Ordering::Relaxed);
                }
                if has(thurm_proto::CAP_HOST_BOOK_SYNC) {
                    client.host_book_sync.store(true, Ordering::Relaxed);
                }
                if has(thurm_proto::CAP_NVIM_LAYOUT) {
                    client.nvim_layout.store(true, Ordering::Relaxed);
                }
                if has(thurm_proto::CAP_NVIM_OPEN) {
                    client.nvim_open.store(true, Ordering::Relaxed);
                }
                if has(thurm_proto::CAP_SHARE) {
                    client.share_cap.store(true, Ordering::Relaxed);
                }
                if has(thurm_proto::CAP_PRESENCE) {
                    client.presence_cap.store(true, Ordering::Relaxed);
                }
                if has(thurm_proto::CAP_IDEMPOTENCY) {
                    client.set_supports_event_dropped(true);
                }
                let is_mobile = client.mobile.load(Ordering::Relaxed);
                let mobile_clipboard = is_mobile
                    && has(thurm_proto::CAP_MOBILE_CLIPBOARD)
                    && self.is_trusted_mobile_ui(client);
                if mobile_clipboard {
                    client.mobile_clipboard.store(true, Ordering::Relaxed);
                }
                let has_spool = has(thurm_proto::CAP_CLIP_SPOOL)
                    && ((ui && !is_mobile) || client.mobile_clipboard.load(Ordering::Relaxed));
                if has_spool {
                    client.clip_spool.store(true, Ordering::Relaxed);
                }
                if has(thurm_proto::CAP_CLIP_QUERY) {
                    client.clip_query.store(true, Ordering::Relaxed);
                }
                if ui && !is_mobile {
                    // This daemon's own app, a verified same-user OpenSSH daemon tunnel, or a
                    // desktop app the tailnet helper let in: their socket is not the app's, but
                    // the caller is an authenticated peer/identity admitted by that boundary.
                    let our_app = client
                        .socket
                        .lock()
                        .as_ref()
                        .is_some_and(ext::peer_is_our_app);
                    let ssh_peer = self.is_trusted_ssh_peer(client);
                    let verified = our_app
                        || ssh_peer
                        || self.came_through_tailnet_helper(client)
                        || client.principal.lock().as_ref().is_some_and(|p| {
                            matches!(
                                p.kind,
                                thurm_proto::PrincipalKind::WireGuard
                                    | thurm_proto::PrincipalKind::Iroh
                            ) && p.node.as_deref().is_some_and(|k| !k.is_empty())
                        });
                    client.clip_verified.store(verified, Ordering::Relaxed);
                }
                // Plugins' questions go only to a desktop app of this user on this machine:
                // a tailnet caller or a phone saying so is not trusted with them.
                if has(thurm_proto::CAP_EXT_UI) {
                    let local = client.is_local_peer();
                    let desktop = ui
                        && !client.mobile.load(Ordering::Relaxed)
                        && !client.passive_ui.load(Ordering::Relaxed);
                    let (app, verified_app) =
                        client.socket.lock().as_ref().map_or((false, false), |s| {
                            let verified = ext::peer_is_verified_bundle_app(s);
                            let allowed = verified
                                || (!ext::verifies_its_app() && ext::unverified_ui_allowed());
                            (allowed, verified)
                        });
                    client
                        .ext_ui
                        .store(local && desktop && app, Ordering::Relaxed);
                    client
                        .verified_local_app
                        .store(local && desktop && verified_app, Ordering::Relaxed);
                }
                if has(thurm_proto::CAP_EXT_FORWARDS) {
                    let trusted = client.ext_ui.load(Ordering::Relaxed);
                    client.ext_forwards.store(trusted, Ordering::Relaxed);
                    if trusted {
                        self.ext_forwarding_app_came(client.id, true);
                    }
                }
                if is_mobile
                    && has(thurm_proto::CAP_MOBILE_EXT_UI)
                    && self.is_trusted_mobile_ui(client)
                {
                    client.mobile_ext_ui.store(true, Ordering::Relaxed);
                }
                if client.mobile_ext_ui.load(Ordering::Relaxed)
                    && has(thurm_proto::CAP_MOBILE_EXT_FORWARDS)
                {
                    client.mobile_ext_forwards.store(true, Ordering::Relaxed);
                    self.ext_forwarding_app_came(client.id, false);
                }
                if ui
                    && !is_mobile
                    && client.passive_ui.load(Ordering::Relaxed)
                    && has(thurm_proto::CAP_REMOTE_EXT_UI)
                    && self.is_trusted_remote_desktop_ui(client)
                {
                    client.remote_ext_ui.store(true, Ordering::Relaxed);
                }
                if has(thurm_proto::CAP_EXT_OPEN_APP)
                    && !is_mobile
                    && (client.ext_ui.load(Ordering::Relaxed)
                        || client.remote_ext_ui.load(Ordering::Relaxed))
                {
                    client.ext_open_app.store(true, Ordering::Relaxed);
                }
                if has(thurm_proto::CAP_WIDGET_ACTIONS)
                    && (self.is_trusted_mobile_ui(client)
                        || self.is_trusted_remote_desktop_ui(client)
                        || (client.is_verified_local_peer()
                            && client.ext_ui.load(Ordering::Relaxed)))
                {
                    client.widget_actions.store(true, Ordering::Relaxed);
                }
                log::info!(
                    "client {} hello: {name} (protocol {version}{}{}{}{}{})",
                    client.id,
                    if has(thurm_proto::CAP_MOBILE) {
                        ", mobile"
                    } else {
                        ""
                    },
                    if has(thurm_proto::CAP_ACTIVE_SIZE) {
                        ", active size"
                    } else {
                        ""
                    },
                    if has(thurm_proto::CAP_PANE_PAGER) {
                        ", pane pager"
                    } else {
                        ""
                    },
                    if has(thurm_proto::CAP_PANE_OWNER) {
                        ", pane owner"
                    } else {
                        ""
                    },
                    if has(thurm_proto::CAP_STATE_EVENTS) {
                        ", state events"
                    } else {
                        ""
                    },
                );
                *client.name.lock() = name;
                self.send_active_acp_notices_to(client);
                Ok(Response::Hello {
                    version: PROTOCOL_VERSION,
                    daemon_pid: std::process::id(),
                    restored: self.restored.load(Ordering::Relaxed),
                    build: thurm_proto::BUILD.to_owned(),
                    capabilities: thurm_proto::CAPABILITIES
                        .iter()
                        .copied()
                        .chain([
                            thurm_proto::CAP_PENDING_PROMPT,
                            thurm_proto::CAP_MOBILE_CLIPBOARD,
                            thurm_proto::CAP_MOBILE_EXT_UI,
                            thurm_proto::CAP_MOBILE_EXT_FORWARDS,
                            thurm_proto::CAP_REMOTE_EXT_UI,
                            thurm_proto::CAP_WIDGET_ACTIONS,
                            thurm_proto::CAP_PANE_TITLES,
                            thurm_proto::CAP_PANE_UID,
                            thurm_proto::CAP_AGENT_STATUS_SINCE,
                            thurm_proto::CAP_BROWSER,
                            thurm_proto::CAP_EXT_OPEN_APP,
                            thurm_proto::CAP_EXACT_GIT_ROOT,
                            thurm_proto::CAP_ACP_STOP_QUEUE,
                            thurm_proto::CAP_PLUGIN_BLOCK_LAYOUT,
                            thurm_proto::CAP_OPAQUE_LAYOUT_NODES,
                        ])
                        .map(str::to_owned)
                        .collect(),
                })
            }
            Request::CreatePane(req) => self
                .create_pane(req, None)
                .map(|pane| Response::PaneCreated { pane })
                .map_err(|e| e.to_string()),
            Request::CreatePaneIdempotent {
                pane,
                idempotency_key,
            } => self
                .create_pane_idempotent(client, pane, idempotency_key)
                .map(|pane| Response::PaneCreated { pane }),
            Request::ClosePane { pane } => {
                if self.close_pane(pane) {
                    Ok(Response::Ok)
                } else {
                    Err(format!("no such pane: {pane}"))
                }
            }
            Request::ClosePaneUndoable {
                pane,
                undoable_for_secs,
            } => self
                .quarantine_panes(client, vec![pane], undoable_for_secs)
                .map(|()| Response::Ok),
            Request::ClosePanesUndoable {
                panes,
                undoable_for_secs,
            } => self
                .quarantine_panes(client, panes, undoable_for_secs)
                .map(|()| Response::Ok),
            Request::UndoClose => self.undo_close(client).map(|panes| {
                if client.pane_uid.load(Ordering::Relaxed) {
                    Response::UndoRestoredWithIdentity { panes }
                } else {
                    Response::UndoRestored {
                        panes: panes.into_iter().map(|p| p.info).collect(),
                    }
                }
            }),
            Request::SearchPaths { pane, query } => {
                let (cwd, pid, foreground, alive) = self.with_pane(pane, |_, st| {
                    (
                        st.info.cwd.clone(),
                        st.info.pid,
                        st.info.foreground.clone(),
                        st.info.alive,
                    )
                })?;
                if !alive {
                    return Err("This terminal has closed.".into());
                }
                if foreground
                    .as_ref()
                    .is_some_and(|p| matches!(p.name.as_str(), "ssh" | "mosh" | "mosh-client"))
                {
                    return Err("Use a Thurm remote workspace to search this host.".into());
                }
                let cwd = cwd
                    .filter(|s| Path::new(s).is_absolute())
                    .ok_or("The terminal's working folder is not available.")?;
                let home = pid
                    .and_then(|pid| procinfo::env_var(pid, "HOME"))
                    .or_else(|| std::env::var("HOME").ok());
                crate::path_search::search(&query, Path::new(&cwd), home.as_deref())
                    .map(Response::PathMatches)
            }
            Request::Complete { pane } => {
                let (line, cwd, at_prompt, path, pid) = self.with_pane(pane, |_, st| {
                    (
                        st.term.input_line(),
                        st.info.cwd.clone(),
                        st.info.at_prompt,
                        st.term.shell_path().map(str::to_owned),
                        st.info.pid,
                    )
                })?;
                // Until the shell reports its PATH (or for a shell handed over by a daemon
                // that gave it no token): the PATH it was started with.
                let path = path.or_else(|| procinfo::env_var(pid?, "PATH"));
                let Some(line) = line.filter(|_| at_prompt) else {
                    return Ok(Response::Completions(thurm_proto::Completions::default()));
                };
                let cwd = cwd.map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/"));
                Ok(Response::Completions(crate::complete::complete(
                    &line,
                    &cwd,
                    path.as_deref(),
                )))
            }
            Request::Processes { pane } => {
                let roots: Vec<(PaneId, u32)> = self
                    .all_panes()
                    .iter()
                    .filter(|p| pane.is_none_or(|id| id == p.id))
                    .filter_map(|p| Some((p.id, p.state.lock().info.pid?)))
                    .collect();
                let table = procinfo::process_table();
                let proc_tree = procinfo::ProcessTree::new(&table);
                let trees: Vec<(PaneId, Vec<procinfo::ProcRow>)> = roots
                    .iter()
                    .map(|&(id, pid)| (id, proc_tree.descendants(pid)))
                    .collect();
                let pids: Vec<u32> = trees
                    .iter()
                    .flat_map(|(_, t)| t.iter().map(|p| p.0))
                    .collect();
                let ports = procinfo::listening_ports(&pids);
                Ok(Response::Processes(
                    trees
                        .into_iter()
                        .map(|(id, tree)| thurm_proto::PaneProcesses {
                            pane: id,
                            processes: tree
                                .into_iter()
                                .map(|(pid, ppid, command)| thurm_proto::ProcEntry {
                                    pid,
                                    ppid,
                                    command: format_proc_command(
                                        procinfo::command_line(pid),
                                        command,
                                    ),
                                    ports: ports.get(&pid).cloned().unwrap_or_default(),
                                })
                                .collect(),
                        })
                        .collect(),
                ))
            }
            Request::ListPanes => {
                if client.is_share_authenticated() {
                    return Ok(self.filtered_list_panes_for_share(client));
                }
                if client.pane_status_since.load(Ordering::Relaxed) {
                    let include_uid = client.pane_uid.load(Ordering::Relaxed);
                    let panes = self
                        .all_panes()
                        .iter()
                        .map(|p| {
                            let st = p.state.lock();
                            thurm_proto::PaneStatus::from_info(
                                st.info.clone(),
                                st.shell_title.clone(),
                                include_uid.then(|| st.uid.clone()).flatten(),
                            )
                        })
                        .collect();
                    Ok(Response::PanesWithStatus(panes))
                } else if client.pane_uid.load(Ordering::Relaxed) {
                    let panes = self
                        .all_panes()
                        .iter()
                        .map(|p| {
                            let st = p.state.lock();
                            thurm_proto::PaneIdentity::from_info(
                                st.info.clone(),
                                st.shell_title.clone(),
                                st.uid.clone().unwrap_or_default(),
                            )
                        })
                        .collect();
                    Ok(Response::PanesWithIdentity(panes))
                } else if client.pane_titles.load(Ordering::Relaxed) {
                    let panes = self
                        .all_panes()
                        .iter()
                        .map(|p| {
                            let st = p.state.lock();
                            thurm_proto::PaneTitles::from_info(
                                st.info.clone(),
                                st.shell_title.clone(),
                            )
                        })
                        .collect();
                    Ok(Response::PanesWithTitles(panes))
                } else {
                    let panes = self
                        .all_panes()
                        .iter()
                        .map(|p| p.state.lock().info.clone())
                        .collect();
                    Ok(Response::Panes(panes))
                }
            }
            Request::PaneInfo { pane } => self.with_pane(pane, |_, st| {
                if client.pane_status_since.load(Ordering::Relaxed) {
                    let uid = client
                        .pane_uid
                        .load(Ordering::Relaxed)
                        .then(|| st.uid.clone())
                        .flatten();
                    Response::PaneStatus(thurm_proto::PaneStatus::from_info(
                        st.info.clone(),
                        st.shell_title.clone(),
                        uid,
                    ))
                } else if client.pane_uid.load(Ordering::Relaxed)
                    && let Some(uid) = st.uid.clone()
                {
                    Response::PaneIdentity(thurm_proto::PaneIdentity::from_info(
                        st.info.clone(),
                        st.shell_title.clone(),
                        uid,
                    ))
                } else if client.pane_titles.load(Ordering::Relaxed) {
                    Response::PaneTitles(thurm_proto::PaneTitles::from_info(
                        st.info.clone(),
                        st.shell_title.clone(),
                    ))
                } else {
                    Response::PaneInfo(st.info.clone())
                }
            }),
            Request::Resize { pane, size } => {
                self.resize_for(client, pane, size)?;
                Ok(Response::Ok)
            }
            Request::OwnPanes { panes, mode } => {
                let panes = claim_list(panes)?;
                client.add_owned(&panes);
                self.own_panes(client, &panes, mode);
                Ok(Response::Ok)
            }
            Request::DisownPanes { panes } => {
                let panes = claim_list(panes)?;
                client.remove_owned(&panes);
                self.disown_panes(client, &panes);
                Ok(Response::Ok)
            }
            Request::Input { pane, data } => {
                let p = self
                    .pane(pane)
                    .ok_or_else(|| format!("no such pane: {pane}"))?;
                let att = p.attachment_owner.load(Ordering::Acquire);
                if att != 0 && att != client.id {
                    return Err("pane input belongs to an attached terminal".into());
                }
                let active_size = client.active_size.load(Ordering::Relaxed);
                if (active_size && p.size_owner.load(Ordering::Acquire) != client.id)
                    || p.suspended_flag.load(Ordering::Acquire)
                {
                    self.with_awake_input_pane(client.id, pane, |p, st| {
                        self.used_by(client, st);
                        if !data.is_empty() {
                            st.typed = true;
                            p.typed_flag.store(true, Ordering::Release);
                            st.agent.prompt.interrupted();
                            self.state_notify.notify();
                        }
                        st.agent.user_answer(&data);
                        self.acknowledge_programs(pane, st);
                        if !data.is_empty() {
                            self.pane_read(pane);
                            p.write_user_input(data);
                        }
                    })?;
                    return Ok(Response::Ok);
                }
                let meta = PendingInputMeta::from_bytes(client.id, active_size, &data);
                if meta.non_empty {
                    p.typed_flag.store(true, Ordering::Release);
                    p.write_user_input(data);
                    self.pane_read(pane);
                    self.state_notify.notify();
                }
                if let Some(mut st) = p.state.try_lock() {
                    if st.is_hidden() {
                        let _ = p.take_pending_meta();
                        return Err(format!("no such pane: {pane}"));
                    }
                    self.flush_pending_meta(&p, &mut st);
                    self.apply_input_meta(&p, &mut st, meta);
                    let needs_wake = matches!(st.suspend, suspend::SuspendState::Suspended(_));
                    drop(st);
                    if needs_wake {
                        self.wake_pane(&p);
                    }
                } else {
                    p.merge_pending_meta(meta);
                    if let Some(mut st) = p.state.try_lock() {
                        if st.is_hidden() {
                            let _ = p.take_pending_meta();
                            return Err(format!("no such pane: {pane}"));
                        }
                        self.flush_pending_meta(&p, &mut st);
                        let needs_wake = matches!(st.suspend, suspend::SuspendState::Suspended(_));
                        drop(st);
                        if needs_wake {
                            self.wake_pane(&p);
                        }
                    } else if !p.meta_flush_queued.swap(true, Ordering::AcqRel) {
                        let daemon = self.clone();
                        let pane_ref = p.clone();
                        if self
                            .request_pool
                            .try_submit(move || {
                                pane_ref.meta_flush_queued.store(false, Ordering::Release);
                                let needs_wake = {
                                    let mut st = pane_ref.state.lock();
                                    if st.is_hidden() {
                                        let _ = pane_ref.take_pending_meta();
                                        false
                                    } else {
                                        daemon.flush_pending_meta(&pane_ref, &mut st);
                                        matches!(st.suspend, suspend::SuspendState::Suspended(_))
                                    }
                                };
                                if needs_wake {
                                    daemon.wake_pane(&pane_ref);
                                }
                            })
                            .is_err()
                        {
                            p.meta_flush_queued.store(false, Ordering::Release);
                        }
                    }
                }
                Ok(Response::Ok)
            }
            Request::Paste { pane, text } => {
                self.with_awake_input_pane(client.id, pane, |p, st| {
                    self.paste_text(client, pane, p, st, &text)
                })?;
                Ok(Response::Ok)
            }
            Request::Key { pane, key } => {
                self.with_awake_input_pane(client.id, pane, |p, st| {
                    let bytes = st.term.key(&key);
                    self.used_by(client, st);
                    if !bytes.is_empty() {
                        st.typed = true;
                        p.typed_flag.store(true, Ordering::Release);
                        st.agent.prompt.interrupted();
                        st.agent.user_answer(&bytes);
                        self.acknowledge_programs(pane, st);
                        self.pane_read(pane);
                        p.write_user_input(bytes);
                        self.state_notify.notify();
                    }
                })?;
                Ok(Response::Ok)
            }
            Request::Mouse { pane, event } => {
                let copy_on_select = self.config.read().terminal.copy_on_select;
                let text = self.with_awake_input_pane(client.id, pane, |p, st| {
                    self.used_by(client, st);
                    let (outcome, bytes) = st.term.mouse(&event);
                    if !bytes.is_empty() {
                        st.agent.prompt.interrupted();
                        self.state_notify.notify();
                    }
                    p.write(bytes);
                    (outcome == MouseOutcome::SelectionDone && copy_on_select)
                        .then(|| st.term.selection_text())
                })?;
                if let Some(text) = text.filter(|t| !t.is_empty())
                    && self.client_receives_clipboard_copy(client, ext::verifies_its_app())
                {
                    if client.clip_spool.load(Ordering::Relaxed) {
                        let bytes = text.len() as u64;
                        if text.len() <= thurm_proto::CLIP_SPOOL_INLINE_MAX {
                            client.send(ServerMessage::Event(Event::ClipboardSpoolReady {
                                pane,
                                id: 0,
                                bytes,
                                inline: Some(text),
                            }));
                        } else if let Some(p) = self.pane(pane) {
                            let inserted = { p.clip_spool.lock().insert(text, Instant::now()) };
                            match inserted {
                                Ok(id) => {
                                    client.send(ServerMessage::Event(Event::ClipboardSpoolReady {
                                        pane,
                                        id,
                                        bytes,
                                        inline: None,
                                    }));
                                }
                                Err(fallback_text) => {
                                    client.send(ServerMessage::Event(Event::ClipboardStore {
                                        pane,
                                        text: fallback_text,
                                    }));
                                }
                            }
                        }
                    } else {
                        client.send(ServerMessage::Event(Event::ClipboardStore { pane, text }));
                    }
                }
                Ok(Response::Ok)
            }
            Request::Wheel {
                pane,
                lines,
                col,
                row,
                mods,
            } => {
                self.with_awake_input_pane(client.id, pane, |p, st| {
                    let bytes = st.term.wheel(lines, col, row, mods);
                    if !bytes.is_empty() {
                        st.agent.prompt.interrupted();
                        self.state_notify.notify();
                    }
                    p.write(bytes);
                })?;
                Ok(Response::Ok)
            }
            Request::Scroll { pane, scroll } => {
                // The viewport the user sees lives in the app.
                self.with_awake_pane(pane, |_, st| st.term.scroll(scroll))?;
                self.broadcast(
                    Event::Ui(thurm_proto::UiCommand::Scroll { pane, scroll }),
                    false,
                );
                Ok(Response::Ok)
            }
            Request::Focus { pane, focused } => {
                let handle_focus = |p: &Arc<Pane>, st: &mut PaneState| {
                    client.set_focus(pane, focused);
                    if focused {
                        self.used_by(client, st);
                    }
                    if let Some(b) = st.term.focus(focused) {
                        if !b.is_empty() {
                            st.agent.prompt.interrupted();
                            self.state_notify.notify();
                        }
                        p.write(b);
                    }
                    let mut log = self.focus.lock();
                    log.focus(client.id, pane, focused, Instant::now());
                    if focused && clip::shares_clipboard(client) {
                        log.shown_by(client.id, pane);
                    }
                    drop(log);
                    // Looking at a finished agent acknowledges it (Done → Idle).
                    if focused {
                        self.emit("pane_focused", Some(&st.info), serde_json::json!({}));
                        self.pane_read(pane);
                        st.agent.acknowledge();
                        self.acknowledge_programs(pane, st);
                        if let Some(new) = st.agent.refresh() {
                            st.info.agent = new;
                            self.broadcast_pane_info(st, false);
                        }
                    }
                };
                if focused {
                    self.with_awake_input_pane(client.id, pane, handle_focus)?;
                } else {
                    self.with_input_pane(client.id, pane, handle_focus)?;
                }
                Ok(Response::Ok)
            }
            Request::Subscribe { pane } => {
                if let Some(pending) = self.prepare_subscribe(client, pane, None)? {
                    pending.commit();
                }
                Ok(Response::Ok)
            }
            Request::SubscribeSince { pane, since_seq } => {
                if let Some(pending) = self.prepare_subscribe(client, pane, Some(since_seq))? {
                    pending.commit();
                }
                Ok(Response::Ok)
            }
            Request::Unsubscribe { pane } => {
                client.remove_pane(pane);
                self.with_pane(pane, |p, st| {
                    self.flush_pending_meta(p, st);
                    st.subscribers.remove(&client.id);
                    // Not shown here any more: its size goes to a client still showing it.
                    self.forget_size(st, client.id);
                })?;
                self.clear_presence_for_pane(pane, client.id);
                Ok(Response::Ok)
            }
            Request::Selection { pane, op } => {
                self.with_awake_pane(pane, |_, st| st.term.selection(op))?;
                Ok(Response::Ok)
            }
            Request::CopySelection { pane } => {
                self.with_awake_pane(pane, |_, st| Response::Text(st.term.selection_text()))
            }
            Request::Search {
                pane,
                query,
                direction,
            } => {
                let found = if query.as_deref().is_some_and(|q| !q.is_empty()) {
                    self.with_awake_pane(pane, |_, st| st.term.search(query.as_deref(), direction))?
                } else {
                    self.with_pane(pane, |_, st| st.term.search(query.as_deref(), direction))?
                };
                Ok(Response::Search { found })
            }
            Request::Capture { pane, opts } => {
                self.capture_pane(pane, &opts).map(Response::Text)
            }
            Request::Wait { .. } | Request::Explain { .. } | Request::AgentPrompt { .. } => {
                unreachable!("handled in handle()")
            }
            // Spelt out, so a clipboard request added later is a compile error here.
            Request::ClipboardGet { .. }
            | Request::ClipboardSet { .. }
            | Request::ClipboardClear { .. } => unreachable!("handled in handle()"),
            Request::ClipboardAnswer { id, data } => self.clipboard_answer(client.id, id, data),
            Request::SetLayout { json } => {
                let layout = serde_json::from_str::<Layout>(&json)
                    .map_err(|e| format!("invalid layout: {e}"))?;
                layout.validate_browsers()?;
                let plugin_blocks = client.plugin_block_layout.load(Ordering::Relaxed);
                let opaque_nodes = client.opaque_layout_nodes.load(Ordering::Relaxed);
                let old_raw = {
                    let mut store = self.layout.lock();
                    if let Some(reason) = store
                        .json
                        .as_deref()
                        .and_then(|r| serde_json::from_str::<Layout>(r).ok())
                        .and_then(|existing| {
                            write_blocked_by_caps(&existing, plugin_blocks, opaque_nodes)
                        })
                    {
                        return Err(reason.into());
                    }
                    let prev = store.json.clone();
                    store.json = Some(json.clone());
                    store.rev = store.rev.saturating_add(1);
                    prev
                };
                self.on_layout_committed(old_raw, &json);
                self.broadcast_except(Event::LayoutChanged, false, client.id);
                self.session_dirty.store(true, Ordering::Relaxed);
                Ok(Response::Ok)
            }
            Request::GetLayout => {
                if client.is_share_authenticated() {
                    Ok(Response::Layout(self.filtered_layout_for_share(client)))
                } else {
                    let plugin_blocks = client.plugin_block_layout.load(Ordering::Relaxed);
                    let opaque_nodes = client.opaque_layout_nodes.load(Ordering::Relaxed);
                    let raw = self.sanitized_layout(&[]);
                    let json = raw.and_then(|r| {
                        project_layout_json_for_client(&r, plugin_blocks, opaque_nodes)
                    });
                    Ok(Response::Layout(json))
                }
            }
            Request::GetLayoutVersioned => {
                if client.is_share_authenticated() {
                    let (json, rev) = self.filtered_layout_versioned_for_share(client);
                    Ok(Response::LayoutVersioned { json, rev })
                } else {
                    let plugin_blocks = client.plugin_block_layout.load(Ordering::Relaxed);
                    let opaque_nodes = client.opaque_layout_nodes.load(Ordering::Relaxed);
                    let (raw, rev) = self.sanitized_layout_versioned(&[]);
                    let json = raw.and_then(|r| {
                        project_layout_json_for_client(&r, plugin_blocks, opaque_nodes)
                    });
                    Ok(Response::LayoutVersioned { json, rev })
                }
            }
            Request::SetLayoutIfMatch { json, expected_rev } => {
                let layout = serde_json::from_str::<Layout>(&json)
                    .map_err(|e| format!("invalid layout: {e}"))?;
                layout.validate_browsers()?;
                let plugin_blocks = client.plugin_block_layout.load(Ordering::Relaxed);
                let opaque_nodes = client.opaque_layout_nodes.load(Ordering::Relaxed);
                enum Outcome {
                    Applied { rev: u64, old_raw: Option<String> },
                    Conflict { rev: u64, raw: Option<String> },
                    Blocked(&'static str),
                }
                let outcome = {
                    let mut store = self.layout.lock();
                    if store.rev == expected_rev {
                        if let Some(reason) = store
                            .json
                            .as_deref()
                            .and_then(|r| serde_json::from_str::<Layout>(r).ok())
                            .and_then(|existing| {
                                write_blocked_by_caps(&existing, plugin_blocks, opaque_nodes)
                            })
                        {
                            Outcome::Blocked(reason)
                        } else {
                            let old_raw = store.json.clone();
                            store.json = Some(json.clone());
                            store.rev = store.rev.saturating_add(1);
                            Outcome::Applied {
                                rev: store.rev,
                                old_raw,
                            }
                        }
                    } else {
                        Outcome::Conflict {
                            rev: store.rev,
                            raw: store.json.clone(),
                        }
                    }
                };
                match outcome {
                    Outcome::Blocked(reason) => Err(reason.into()),
                    Outcome::Applied { rev, old_raw } => {
                        self.on_layout_committed(old_raw, &json);
                        self.broadcast_except(Event::LayoutChanged, false, client.id);
                        self.session_dirty.store(true, Ordering::Relaxed);
                        Ok(Response::LayoutUpdate {
                            applied: true,
                            rev,
                            json: None,
                        })
                    }
                    Outcome::Conflict { rev, raw } => {
                        let json = raw
                            .and_then(|r| self.sanitize_layout_raw(&r, &[]))
                            .and_then(|r| {
                                project_layout_json_for_client(&r, plugin_blocks, opaque_nodes)
                            });
                        Ok(Response::LayoutUpdate {
                            applied: false,
                            rev,
                            json,
                        })
                    }
                }
            }
            Request::SetUiWindow { open } => {
                if !client.ui.load(Ordering::Relaxed)
                    || client.mobile.load(Ordering::Relaxed)
                    || client.passive_ui.load(Ordering::Relaxed)
                {
                    return Err("only active desktop UI clients can report window state".into());
                }
                client.ui_window.store(open, Ordering::Relaxed);
                Ok(Response::Ok)
            }
            Request::ApplyLayout { json, timeout_ms } => {
                let result = self
                    .apply_layout(client.id, json, timeout_ms)
                    .unwrap_or_else(|error| thurm_proto::LayoutResult {
                        committed: false,
                        error: Some(error),
                    });
                Ok(Response::LayoutResult(result))
            }
            Request::RegisterPushDevice {
                device,
                relay,
                secret,
                host,
                name,
            } => {
                let _admission = self.push_admission.lock();
                if client.revoked.load(Ordering::SeqCst) {
                    return Err("this connection was closed: a phone was revoked".into());
                }
                let allow_local_http = client.is_local_peer()
                    && (cfg!(test)
                        || std::env::var_os("THURM_TRUST_UI_CLIENTS").is_some_and(|v| v == "1")
                        || std::env::var_os("THURM_ALLOW_HTTP_RELAY").is_some_and(|v| v == "1"));
                self.push.register_with_policy(
                    crate::push::Device {
                        device: device.clone(),
                        relay,
                        secret,
                        host,
                        name,
                        rules: thurm_proto::PushRules::default(),
                        push_start_gen: 0,
                    },
                    allow_local_http,
                )?;
                *client.push_device.lock() = Some(device);
                Ok(Response::Ok)
            }
            Request::SetPushRules { device, rules } => {
                let _admission = self.push_admission.lock();
                if client.revoked.load(Ordering::SeqCst) {
                    return Err("this connection was closed: a phone was revoked".into());
                }
                self.push.set_rules(&device, rules)?;
                Ok(Response::Ok)
            }
            Request::UnregisterPushDevice { device } => {
                self.push.unregister(&device)?;
                Ok(Response::Ok)
            }
            Request::RevokePhone { name } => {
                // Revoking its key (or replacing it) leaves an ssh session already open, and
                // which phone a connection is (the key it came in with) is not known here: drop
                // them all, tailnet ones included, whatever they claim to be. The others
                // reconnect and register again; the revoked one can no longer sign in. Dropped
                // first, so nothing the revoked phone sends re-registers it after the forgetting
                // below; `push_admission` orders this against registrations in flight.
                let _admission = self.push_admission.lock();
                let clients: Vec<_> = self.clients.lock().values().cloned().collect();
                for c in clients.iter().filter(|c| c.mobile.load(Ordering::Relaxed)) {
                    log::info!("client {}: a phone was revoked; dropping it", c.id);
                    c.revoked.store(true, Ordering::SeqCst);
                    if let Some(s) = c.socket.lock().as_ref() {
                        let _ = s.shutdown(std::net::Shutdown::Both);
                    }
                    c.shutdown_remote();
                }
                let mut errors: Vec<String> = Vec::new();
                let push_count = match self.push.revoke_named(&name) {
                    Ok(gone) => gone.len(),
                    Err(e) => {
                        errors.push(format!("push revocation failed: {e}"));
                        0
                    }
                };
                let iroh_count = match self.iroh.revoke_peer_named(&name) {
                    Ok(res) => {
                        if !res.disconnected_ids.is_empty() {
                            let revoked_nodes: std::collections::HashSet<String> =
                                res.disconnected_ids.iter().map(ToString::to_string).collect();
                            for c in &clients {
                                let matches_revoked = c.principal.lock().as_ref().is_some_and(|p| {
                                    p.kind == thurm_proto::PrincipalKind::Iroh
                                        && p.node
                                            .as_ref()
                                            .is_some_and(|n| revoked_nodes.contains(n))
                                });
                                if matches_revoked {
                                    c.revoked.store(true, Ordering::SeqCst);
                                    c.shutdown_remote();
                                }
                            }
                        }
                        if let Some(durability_err) = res.durability_error {
                            errors.push(format!("iroh revocation durability failed: {durability_err}"));
                        }
                        res.disconnected_ids.len()
                    }
                    Err(e) => {
                        errors.push(format!("iroh revocation failed: {e}"));
                        0
                    }
                };
                let revoked_writers = self.host_book.lock().revoke_writers_named(&name);
                drop(_admission);
                if revoked_writers > 0
                    && let Err(e) = self.flush_host_book()
                {
                    errors.push(format!("host-book revocation flush failed: {e}"));
                }
                log::info!(
                    "revoked {name}: {push_count} push device(s) forgotten, {iroh_count} iroh peer(s) revoked, {revoked_writers} host-book writer(s) revoked"
                );
                if !errors.is_empty() {
                    return Err(errors.join("; "));
                }
                Ok(Response::Ok)
            }
            Request::FollowAgent {
                device,
                pane,
                token,
            } => {
                if client.revoked.load(Ordering::SeqCst) {
                    return Err("this connection was closed: a phone was revoked".into());
                }
                log::info!("pane {pane}: a live activity follows it (device {device:.6}…)");
                // Snapshot activity state and submit onto the single-threaded `push_pool` while
                // holding `pane.state.lock()` so causal order vs `AgentChanged` is strictly
                // preserved, then drop `pane.state.lock()` before waiting on `save_json`.
                let (reply_tx, reply_rx) = crossbeam_channel::bounded(1);
                self.with_pane(pane, |_, st| {
                    let mut state = crate::push::activity_state(&st.info);
                    if let Some(ref mut s) = state {
                        s.escalated = st.agent.is_permission_escalated();
                    }
                    let push = Arc::clone(&self.push);
                    let device_id = device.clone();
                    self.push_pool
                        .try_submit(move || {
                            let res = push.follow(&device_id, pane, token, state);
                            let _ = reply_tx.send(res);
                        })
                        .map_err(|e| e.to_string())
                })??;
                reply_rx
                    .recv()
                    .map_err(|_| "push worker stopped before follow completed".to_owned())??;
                *client.push_device.lock() = Some(device);
                Ok(Response::Ok)
            }
            Request::Ping => Ok(Response::Ok),
            Request::TailscaleStatus => Ok(Response::TailscaleStatus(self.tailnet.status())),
            Request::TailscaleEnable {
                hostname,
                allow_tailnet_members,
                advertise_tags,
                auth_key,
            } => self
                .tailnet
                .enable(hostname, allow_tailnet_members, advertise_tags, auth_key)
                .map(Response::TailscaleStatus),
            Request::TailscaleDisable => self.tailnet.disable().map(Response::TailscaleStatus),
            Request::TailscaleLogin => self.tailnet.login().map(Response::TailscaleStatus),
            Request::TailscaleLogout => self.tailnet.logout().map(Response::TailscaleStatus),
            Request::TailscaleRename { hostname } => {
                self.tailnet.rename(hostname).map(Response::TailscaleStatus)
            }
            Request::IrohStatus => Ok(Response::IrohStatus(self.iroh.status())),
            Request::IrohAuthorizePeer { name, endpoint_id } => self
                .iroh
                .authorize_peer(&name, &endpoint_id)
                .map(Response::IrohStatus),
            Request::IrohRevokePeer { name } => {
                let trimmed = name.trim();
                if trimmed.is_empty() {
                    return Err("peer name cannot be empty".into());
                }
                let res = self.iroh.revoke_peer_named(trimmed)?;
                // Always disconnect newly-revoked sessions before returning any post-rename
                // durability error so live memory/connections match the published registry.
                if !res.disconnected_ids.is_empty() {
                    let revoked_nodes: std::collections::HashSet<String> =
                        res.disconnected_ids.iter().map(ToString::to_string).collect();
                    let clients: Vec<_> = self.clients.lock().values().cloned().collect();
                    for c in &clients {
                        let matches_revoked = c.principal.lock().as_ref().is_some_and(|p| {
                            p.kind == thurm_proto::PrincipalKind::Iroh
                                && p.node.as_ref().is_some_and(|n| revoked_nodes.contains(n))
                        });
                        if matches_revoked {
                            c.revoked.store(true, Ordering::SeqCst);
                            c.shutdown_remote();
                        }
                    }
                }
                if let Some(durability_err) = res.durability_error {
                    return Err(durability_err);
                }
                if res.removed_paired_count == 0 {
                    return Err(format!("no paired iroh peer named {trimmed:?}"));
                }
                let revoked_endpoint_ids = res
                    .disconnected_ids
                    .iter()
                    .map(ToString::to_string)
                    .collect();
                let still_statically_allowed = res
                    .still_statically_allowed
                    .iter()
                    .map(ToString::to_string)
                    .collect();
                Ok(Response::IrohRevokeOutcome(thurm_proto::IrohRevokeOutcome {
                    removed_paired: res.removed_paired_count,
                    revoked_endpoint_ids,
                    still_statically_allowed,
                    status: res.status,
                }))
            }
            Request::RetiredManagedChat { .. } => {
                Err("managed chat has been removed; use terminal agent chat instead".into())
            }
            Request::RetiredAgentHistory { .. } => {
                Err("agent history has been removed; use AgentStreamPage instead".into())
            }
            Request::ListAgentLaunchOptions => {
                Ok(Response::AgentLaunchOptions(self.list_agent_launch_options(client)))
            }
            Request::LaunchAgentPane {
                preset,
                cwd,
                inherit_cwd_from,
                size,
                model,
                mode,
                initial_prompt,
                idempotency_key,
            } => self
                .launch_agent_pane(
                    client,
                    launcher::LaunchAgentPaneParams {
                        preset,
                        cwd,
                        inherit_cwd_from,
                        size,
                        model,
                        mode,
                        initial_prompt,
                        idempotency_key,
                    },
                )
                .map(|pane| Response::PaneCreated { pane }),
            Request::Whoami => Ok(Response::Whoami(
                client.principal.lock().clone().unwrap_or_default(),
            )),
            Request::UnfollowAgent { device, pane } => {
                self.push.unfollow(&device, pane)?;
                Ok(Response::Ok)
            }
            Request::CommitLayout { request_id } => {
                self.commit_layout(client.id, request_id)?;
                Ok(Response::Ok)
            }
            Request::LayoutApplied { request_id, error } => {
                self.layout_applied(client.id, request_id, error)?;
                Ok(Response::Ok)
            }
            Request::CheckUi => {
                if !self.has_ui_clients() {
                    return Err("no Thurm window is open".into());
                }
                Ok(Response::Ok)
            }
            Request::Ui(mut cmd) => {
                // Found once: an app that comes or goes meanwhile must not leave a command
                // answered `Ok` with nobody to carry it out.
                let desktops = self.ui_command_clients();
                if desktops.is_empty() {
                    return Err("no Thurm window is open".into());
                }
                if matches!(cmd, thurm_proto::UiCommand::OpenLayout { .. }) {
                    return Err("use ApplyLayout to wait for desktop confirmation".into());
                }
                validate_browser_ui_cmd(&mut cmd)?;
                if cmd.needs_ui_layout() {
                    return self.layout_ui_to(desktops, cmd);
                }
                for c in desktops {
                    c.send(ServerMessage::Event(Event::Ui(cmd.clone())));
                }
                Ok(Response::Ok)
            }
            Request::ClipboardReply { pane, text } => {
                if text.len() > thurm_proto::CLIP_MAX {
                    return Err("the clipboard is larger than 32 MiB".into());
                }
                if !matches!(
                    self.config.read().terminal.osc52,
                    thurm_config::Osc52Mode::Paste | thurm_config::Osc52Mode::CopyPaste
                ) {
                    return Err(
                        "pastes from the clipboard are off on this host (terminal.osc52)".into(),
                    );
                }
                let verified_or_mobile = client.clip_verified.load(Ordering::Relaxed)
                    || (client.mobile.load(Ordering::Relaxed)
                        && client.mobile_clipboard.load(Ordering::Relaxed));
                if !clip::shares_clipboard(client)
                    || (ext::verifies_its_app() && !verified_or_mobile)
                {
                    return Err("only the Thurm app can answer a clipboard read".into());
                }
                let events = self.with_awake_input_pane(client.id, pane, |_, st| {
                    if !st
                        .pending_osc52_read
                        .is_some_and(|expected| expected == client.id)
                    {
                        return Err("no clipboard read is waiting for this app".to_owned());
                    }
                    st.pending_osc52_read = None;
                    st.term.clipboard_reply(&text);
                    Ok::<_, String>(st.term.drain_events_with_root_writes())
                })??;
                if !events.0.is_empty() {
                    let pane = self.pane(pane).ok_or("pane vanished")?;
                    let epoch = pane.lens_epoch.load(Ordering::Acquire);
                    self.handle_term_events(&pane, events, epoch);
                }
                Ok(Response::Ok)
            }
            Request::ClipboardReadChunk {
                pane,
                id,
                offset,
                max_bytes,
            } => {
                if !self.client_receives_clipboard_copy(client, ext::verifies_its_app()) {
                    return Err("not allowed".into());
                }
                if client.total_queued_bytes() > 64 * 1024 * 1024 {
                    return Err("busy: read previous responses first".into());
                }
                let p = self
                    .pane(pane)
                    .ok_or_else(|| format!("no such pane: {pane}"))?;
                let (data, eof) =
                    p.clip_spool
                        .lock()
                        .read_chunk(id, offset, max_bytes, Instant::now())?;
                Ok(Response::ClipboardChunk { data, eof })
            }
            Request::FocusHistory => {
                let at = Instant::now();
                let history = self.focus.lock().history(|p| self.pane(p).is_some(), at);
                Ok(Response::FocusHistory(history))
            }
            Request::PaneModes { pane } => {
                use thurm_term::mode::TermMode;
                let m = self.with_pane(pane, |_, st| st.term.mode())?;
                Ok(Response::PaneModes(thurm_proto::PaneModes {
                    alt_screen: m.contains(TermMode::ALT_SCREEN),
                    mouse: m.intersects(TermMode::MOUSE_MODE),
                    bracketed_paste: m.contains(TermMode::BRACKETED_PASTE),
                    focus_reports: m.contains(TermMode::FOCUS_IN_OUT),
                }))
            }
            Request::ClearScrollback { pane } => {
                let (stale_seal, stale_persist) = self.with_pane(pane, |p, st| {
                    let stale = st.take_suspended_file();
                    let stale_persist = st.take_persisted_scrollback();
                    st.note_activity();
                    st.term.clear_scrollback();
                    st.invalidate_ring();
                    p.lens_epoch.fetch_add(1, Ordering::Release);
                    let surviving = st.term.command_block_ids();
                    self.retain_pane_lenses(pane, &surviving);
                    (stale, stale_persist)
                })?;
                self.remove_sealed_file(stale_seal);
                if stale_persist.is_some() {
                    self.remove_persistent_sealed_file(stale_persist);
                    self.session_dirty.store(true, Ordering::Relaxed);
                }
                self.reattach(pane);
                Ok(Response::Ok)
            }
            Request::ClearScreen { pane } => {
                let (stale_seal, stale_persist) = self.with_pane(pane, |p, st| {
                    let stale = st.take_suspended_file();
                    let stale_persist = st.take_persisted_scrollback();
                    st.note_activity();
                    st.term.clear_screen();
                    st.invalidate_ring();
                    p.lens_epoch.fetch_add(1, Ordering::Release);
                    let surviving = st.term.command_block_ids();
                    self.retain_pane_lenses(pane, &surviving);
                    (stale, stale_persist)
                })?;
                self.remove_sealed_file(stale_seal);
                if stale_persist.is_some() {
                    self.remove_persistent_sealed_file(stale_persist);
                    self.session_dirty.store(true, Ordering::Relaxed);
                }
                self.reattach(pane);
                Ok(Response::Ok)
            }
            Request::Reset { pane } => {
                let (stale_seal, stale_persist) = self.with_pane(pane, |p, st| {
                    let stale = st.take_suspended_file();
                    let stale_persist = st.take_persisted_scrollback();
                    st.note_activity();
                    st.term.reset();
                    st.invalidate_ring();
                    st.replay.reset_filter();
                    p.lens_epoch.fetch_add(1, Ordering::Release);
                    self.clear_pane_lenses(pane);
                    (stale, stale_persist)
                })?;
                self.remove_sealed_file(stale_seal);
                if stale_persist.is_some() {
                    self.remove_persistent_sealed_file(stale_persist);
                    self.session_dirty.store(true, Ordering::Relaxed);
                }
                self.reattach(pane);
                Ok(Response::Ok)
            }
            Request::ReloadConfig => {
                let (cfg, warnings) = Config::load_with_warnings().map_err(|e| e.to_string())?;
                for w in warnings {
                    log::warn!("config: {w}");
                }
                self.apply_config(cfg);
                self.schedule_host_book_sync();
                self.sync_plugins(false);
                Ok(Response::Ok)
            }
            Request::SaveSnapshot => self
                .save_session()
                .map(|()| Response::Ok)
                .map_err(|e| format!("could not save the session: {e}")),
            Request::Shutdown { kill_panes } => {
                log::info!("shutdown requested (kill panes: {kill_panes})");
                let _ = self.save_session_for_shutdown();
                self.shutting_down.store(true, Ordering::Release);
                self.drain_undo_quarantine();
                self.flush_todos();
                self.flush_policy_audit();
                self.flush_host_book_best_effort();
                self.wake_shutdown_waiters();
                self.state_notify.notify();
                self.acp.close_all();
                if kill_panes {
                    self.hangup_all_panes();
                }
                // `handle` sets `shutdown` after queuing this reply.
                Ok(Response::Ok)
            }
            Request::ListAgentPresets => {
                Ok(Response::AgentPresets(self.config.read().agent_presets()))
            }
            Request::AgentHook {
                pane,
                agent,
                event,
                session_id,
                message,
                transcript_path,
                pgrp,
            } => self.handle_agent_hook(
                pane,
                agent,
                event,
                session_id,
                message,
                transcript_path,
                pgrp,
                None,
                false,
            ),
            Request::AgentHookWithDecision {
                pane,
                agent,
                event,
                session_id,
                message,
                transcript_path,
                pgrp,
                cwd,
            } => self.handle_agent_hook(
                pane,
                agent,
                event,
                session_id,
                message,
                transcript_path,
                pgrp,
                cwd,
                true,
            ),
            Request::AgentExplain { pane } => {
                let defs = self.agent_defs.read().clone();
                let cfg = self.config.read();
                let idle_after = Duration::from_millis(cfg.agents.idle_after_ms);
                let detect = cfg.agents.detect;
                drop(cfg);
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
                let explanation = self.with_pane(pane, |p, st| {
                    self.flush_pending_meta(p, st);
                    if st.agent.invalidate_dead_report_owner() {
                        st.info.agent = st.agent.state().cloned();
                        self.broadcast_pane_info(st, false);
                    }
                    if let Some((generation, reader)) = polled_transcript {
                        st.agent.apply_polled_transcript(generation, reader, false);
                    }
                    let fg = st.pty.foreground_pgrp().and_then(procinfo::process_info);
                    let screen = crate::agents::tail(&st.term.screen_text(), 20);
                    let idle = st.term.last_output.elapsed();
                    st.agent.saw_title(st.term.title());
                    if detect
                        && let Some(new) = st.agent.update_without_transcript_io(
                            &defs,
                            fg.as_ref(),
                            &screen,
                            idle,
                            idle_after,
                        )
                    {
                        st.info.agent = new;
                        st.info.title = pane_title(st, fg.as_ref());
                        self.broadcast_pane_info(st, false);
                    }
                    if !detect && let Some(new) = st.agent.update_report_foreground(fg.as_ref()) {
                        st.info.agent = new;
                        st.info.title = pane_title(st, fg.as_ref());
                        self.broadcast_pane_info(st, false);
                    }
                    let mut result = st.agent.explain(pane, &defs, fg, &screen, idle, idle_after);
                    if !detect {
                        result.rules.push("automatic detection is disabled".into());
                    }
                    result
                })?;
                Ok(Response::AgentExplanation(explanation))
            }
            Request::AgentReport { pane, report } => {
                let name = self
                    .agent_defs
                    .read()
                    .iter()
                    .find(|d| d.kind == report.agent)
                    .map_or_else(|| report.agent.clone(), |d| d.name.clone());
                self.with_pane(pane, |p, st| -> Result<(), String> {
                    self.flush_pending_meta(p, st);
                    if !st.info.alive {
                        return Err("pane process has exited".into());
                    }
                    if st.agent.invalidate_dead_report_owner() {
                        st.info.agent = st.agent.state().cloned();
                        self.broadcast_pane_info(st, false);
                    }
                    let fg = st.pty.foreground_pgrp();
                    let (birth, pgrp) = procinfo::report_owner(report.owner_pid, fg)?;
                    let before = st.info.agent.clone();
                    st.agent.saw_foreground(fg);
                    st.agent.apply_report(&report, birth, pgrp, &name)?;
                    if let Some(new) = st.agent.refresh() {
                        let events =
                            self.agent_notifications(pane, st, before.as_ref(), new.as_ref());
                        st.info.agent = new;
                        st.info.title = pane_title(st, st.info.foreground.as_ref());
                        self.broadcast_pane_info(st, false);
                        for ev in events {
                            self.broadcast_outgoing(ev, true);
                        }
                    }
                    self.state_notify.notify();
                    Ok(())
                })??;
                self.session_dirty.store(true, Ordering::Relaxed);
                Ok(Response::Ok)
            }
            Request::AgentRelease {
                pane,
                owner_pid,
                instance,
                sequence,
            } => {
                self.with_pane(pane, |p, st| -> Result<(), String> {
                    self.flush_pending_meta(p, st);
                    if st.agent.invalidate_dead_report_owner() {
                        st.info.agent = st.agent.state().cloned();
                        self.broadcast_pane_info(st, false);
                    }
                    let fg = st.pty.foreground_pgrp();
                    let (birth, _) = procinfo::report_owner(owner_pid, fg)?;
                    st.agent.saw_foreground(fg);
                    st.agent
                        .release_report(owner_pid, birth, &instance, sequence)?;
                    st.info.agent = st.agent.state().cloned();
                    st.info.title = pane_title(st, st.info.foreground.as_ref());
                    self.broadcast_pane_info(st, false);
                    self.state_notify.notify();
                    Ok(())
                })??;
                self.session_dirty.store(true, Ordering::Relaxed);
                Ok(Response::Ok)
            }
            Request::SetAppearance { dark } => {
                let changed = self.dark.swap(dark, Ordering::Relaxed) != dark;
                let cfg = self.config.read().clone();
                if changed && cfg.theme_spec().follows_appearance() {
                    self.apply_config(cfg);
                }
                Ok(Response::Ok)
            }
            Request::SetSetting { key, value } => {
                if is_protected_agent_setting_key(&key)
                    && (!client.is_verified_local_peer() || !client.is_local_cli())
                {
                    return Err(
                        "agents.policy and reserved legacy managed chat settings can only be modified by the local thurm CLI".into(),
                    );
                }
                thurm_config::write_setting(&key, &value)?;
                let cfg = Config::load().map_err(|e| e.to_string())?;
                self.apply_config(cfg);
                // Where it went: the daemon's config file, which a CLI with another
                // environment may not know about.
                Ok(Response::Text(
                    thurm_config::config_path().display().to_string(),
                ))
            }
            Request::AnswerPermission {
                pane,
                prompt,
                allow,
            } => {
                self.update_awake_agent(
                    client.id,
                    pane,
                    |st| {
                        if st.agent.permission_prompt() != Some(prompt)
                            && st.agent.active_permission_prompt_id() != Some(prompt)
                        {
                            return Err("that permission prompt is no longer showing".into());
                        }
                        Ok(())
                    },
                    |p, st| {
                        let screen = st.term.screen_text();
                        let output_gen = st.term.output_generation();
                        let resize_gen = st.term.resize_generation();
                        let keys = st
                            .agent
                            .answer_permission_on_screen(
                                prompt,
                                allow,
                                output_gen,
                                resize_gen,
                                &screen,
                            )
                            .map_err(str::to_owned)?;
                        self.used_by(client, st);
                        p.write(keys.to_vec());
                        Ok(Vec::new())
                    },
                )?;
                self.pane_read(pane);
                Ok(Response::Ok)
            }
            Request::AnswerPermissionWith {
                pane,
                prompt,
                action,
            } => {
                self.update_awake_agent(
                    client.id,
                    pane,
                    |st| {
                        if st.agent.permission_prompt() != Some(prompt)
                            && st.agent.active_permission_prompt_id() != Some(prompt)
                        {
                            return Err("that permission prompt is no longer showing".into());
                        }
                        Ok(())
                    },
                    |p, st| {
                        let screen = st.term.screen_text();
                        let output_gen = st.term.output_generation();
                        let resize_gen = st.term.resize_generation();
                        let _ = st.agent.confirm_permission_dialog_from_screen(
                            output_gen,
                            resize_gen,
                            &screen,
                        );
                        let keys = st
                            .agent
                            .answer_permission_with(prompt, &action, &screen, |text| {
                                st.term.paste(text)
                            })
                            .map_err(str::to_owned)?;
                        self.used_by(client, st);
                        p.write(keys);
                        Ok(Vec::new())
                    },
                )?;
                self.pane_read(pane);
                Ok(Response::Ok)
            }
            Request::InterruptAgent { pane } => {
                let defs = self.agent_defs.read().clone();
                self.update_awake_agent(
                    client.id,
                    pane,
                    |st| {
                        if !st.info.alive {
                            return Err("pane is no longer running".into());
                        }
                        if st
                            .agent
                            .state()
                            .is_none_or(|a| a.status != AgentStatus::Working)
                        {
                            return Err("no working agent in pane".into());
                        }
                        Ok(())
                    },
                    |p, st| {
                        let keys = st
                            .agent
                            .interrupt_working(&defs)
                            .ok_or_else(|| "no working agent in pane".to_owned())?;
                        self.used_by(client, st);
                        p.write(keys.to_vec());
                        Ok(Vec::new())
                    },
                )?;
                self.pane_read(pane);
                Ok(Response::Ok)
            }
            Request::TodoListAll => Ok(Response::TodoLists(self.todo_list_all())),
            Request::TodoGet { list } => self.todo_get(&list).map(Response::TodoList),
            Request::TodoSet {
                list,
                groups,
                next_id,
            } => self
                .todo_set(list, groups, next_id)
                .map(Response::TodoList),
            Request::TodoMutate { list, op } => self
                .todo_mutate(list, op)
                .map(|(list, added_id)| Response::TodoMutated { list, added_id }),
            Request::TodoClear { list } => self.todo_clear(list).map(|()| Response::Ok),
            Request::SetTheme { spec } => {
                let spec = thurm_config::ThemeSpec::parse(&spec);
                spec.validate()?;
                thurm_config::write_theme(&spec)?;
                let cfg = Config::load().map_err(|e| e.to_string())?;
                self.apply_config(cfg);
                Ok(Response::Ok)
            }
            Request::WriteTempFile { name, data } => {
                let dir = self
                    .socket
                    .parent()
                    .unwrap_or(Path::new("/tmp"))
                    .join("paste");
                write_temp_file(&dir, &name, &data)
                    .map(|p| Response::Text(p.display().to_string()))
                    .map_err(|e| format!("cannot write {}: {e}", dir.display()))
            }
            Request::RunCommand { name, pane } => self.run_command(&name, pane),
            Request::Ext { method, params } => self.ext_request(client, &method, &params),
            Request::DialBegin { port } => {
                let principal = client.principal.lock().clone().unwrap_or_default();
                self.streams
                    .reserve(crate::streams::Kind::Tcp { port }, client.id, principal)
                    .map(|(ticket, expires_ms)| Response::Ticket { ticket, expires_ms })
            }
            // Taken by the connection's reader (`server::handle_client`) when it may be.
            Request::StreamOpen { .. } => {
                Err("StreamOpen is only the first request after Hello on a new connection".into())
            }
            Request::Ports { pane } => {
                self.ports.poke();
                let roots: Vec<(PaneId, u32)> = crate::ports::Host::pane_roots(&**self)
                    .into_iter()
                    .filter(|(id, _)| pane.is_none_or(|p| p == *id))
                    .collect();
                if let Some(p) = pane
                    && roots.is_empty()
                    && self.pane(p).is_none()
                {
                    return Err(format!("no such pane: {p}"));
                }
                crate::ports::look(&roots)
                    .map(|seen| Response::Ports(crate::ports::as_response(seen)))
                    .ok_or_else(|| "could not list the processes".to_owned())
            }
            Request::DialAt { port, at } => {
                let principal = client.principal.lock().clone().unwrap_or_default();
                self.streams
                    .reserve(
                        crate::streams::Kind::TcpAt { port, at },
                        client.id,
                        principal,
                    )
                    .map(|(ticket, expires_ms)| Response::Ticket { ticket, expires_ms })
            }
            Request::UploadBegin {
                pane,
                name,
                size,
                batch,
            } => {
                let _exit = client.exit.lock();
                if client.gone.load(Ordering::SeqCst) {
                    return Err("the app sending the files went away".into());
                }
                if !self.with_input_pane(client.id, pane, |_, st| st.info.alive)? {
                    return Err("This terminal has closed.".into());
                }
                let principal = client.principal.lock().clone().unwrap_or_default();
                self.transfers
                    .upload_begin(self, client.id, principal, pane, &name, size, batch)
                    .map(|(ticket, expires_ms)| Response::Ticket { ticket, expires_ms })
            }
            Request::UploadBeginCwd {
                pane,
                name,
                size,
                batch,
                destination,
                entry_kind,
                mode,
                root_index,
            } => {
                // Admitted while the client is still here, or not at all: its leaving waits for
                // this, then ends what was admitted. (The request runs off its connection, which
                // may have closed while it waited to.)
                let _exit = client.exit.lock();
                if client.gone.load(Ordering::SeqCst) {
                    return Err("the app sending the files went away".into());
                }
                // Its paths go to the program in the pane: a pane whose program ended (held
                // open) takes no files,
                // nor one whose input another client's attached terminal holds: refused now, not
                // when the files have come and their paths cannot be typed.
                let (alive, reported_cwd, pid, raw_pgrp) =
                    self.with_input_pane(client.id, pane, |_, st| {
                        (
                            st.info.alive,
                            st.info.cwd.clone(),
                            st.info.pid,
                            st.pty.terminal_pgrp(),
                        )
                    })?;
                if !alive {
                    return Err("This terminal has closed.".into());
                }
                let resolved_cwd = if destination == thurm_proto::UploadDestination::PaneCwd {
                    let lookup = match procinfo::cwd_pid(pid, raw_pgrp) {
                        Some(target_pid) => procinfo::live_cwd(target_pid),
                        None => procinfo::LiveCwdLookup::Unavailable,
                    };
                    resolve_pane_cwd_for_upload(lookup, reported_cwd)?
                } else {
                    None
                };
                let principal = client.principal.lock().clone().unwrap_or_default();
                self.transfers
                    .upload_begin_with(
                        self,
                        client.id,
                        principal,
                        pane,
                        &name,
                        size,
                        batch,
                        destination,
                        entry_kind,
                        mode,
                        root_index,
                        resolved_cwd.as_ref(),
                    )
                    .map(|(ticket, expires_ms)| Response::Ticket { ticket, expires_ms })
            }
            Request::DownloadBegin {
                pane,
                path,
                if_version,
            } => {
                let (cwd, pid) =
                    self.with_pane(pane, |_, st| (st.info.cwd.clone(), st.info.pid))?;
                let home = pid
                    .and_then(|pid| procinfo::env_var(pid, "HOME"))
                    .or_else(|| std::env::var("HOME").ok());
                let principal = client.principal.lock().clone().unwrap_or_default();
                self.transfers
                    .download_begin(
                        self,
                        client.id,
                        principal,
                        pane,
                        &path,
                        cwd.as_deref(),
                        home.as_deref(),
                        if_version.as_deref(),
                        None,
                    )
                    .map(Response::Download)
            }
            Request::CopyTo {
                path,
                name,
                size,
                mode,
                replace,
            } => {
                let home = std::env::var("HOME").ok();
                let principal = client.principal.lock().clone().unwrap_or_default();
                self.transfers
                    .copy_to_begin(
                        self,
                        client.id,
                        principal,
                        &path,
                        &name,
                        size,
                        mode,
                        replace,
                        home.as_deref(),
                    )
                    .map(|(ticket, expires_ms, path)| Response::CopyTicket {
                        ticket,
                        expires_ms,
                        path,
                    })
            }
            Request::CopyFrom { path } => {
                let home = std::env::var("HOME").ok();
                let principal = client.principal.lock().clone().unwrap_or_default();
                self.transfers
                    .copy_from_begin(self, client.id, principal, &path, home.as_deref())
                    .map(Response::Download)
            }
            Request::DaemonId => thurm_config::daemon_id()
                .map(Response::Text)
                .map_err(|e| format!("the daemon's identifier: {e}")),
            Request::GetPendingPrompt { pane } => self.with_pane(pane, |_, st| {
                Response::PendingPrompt(st.agent.pending_prompt(pane))
            }),
            Request::GetPendingPromptV2 { pane } => self.with_pane(pane, |_, st| {
                Response::PendingPromptV2(st.agent.pending_prompt_v2(pane))
            }),
            Request::GetPolicyAudit(query) => {
                if !client.is_verified_local_peer() {
                    return Err("not allowed over the tailnet".into());
                }
                Ok(Response::PolicyAudit(
                    self.policy_audit.lock().query(&query),
                ))
            }
            Request::ClearPolicyAudit => {
                if !client.is_verified_local_peer() {
                    return Err("not allowed over the tailnet".into());
                }
                if self.policy_audit.lock().clear() {
                    self.schedule_policy_audit_save();
                }
                Ok(Response::Ok)
            }
            Request::ResumeRecords { pane } => {
                self.handle_resume_records(client, pane, false)
            }
            Request::ResumeRecordsV2 { pane } => {
                self.handle_resume_records(client, pane, true)
            }
            Request::TakeResume { ticket } => {
                // Only this user's own processes on this machine (the pane's shell).
                if !client.is_local_peer() {
                    return Err("not allowed".into());
                }
                // Only from the ticket's own pane (see `Client::runs_on_terminal`), checked
                // before anything of the ticket is used. The pane's lock is not taken under
                // the tickets' (the monitor takes them the other way round).
                let ticket_pane = {
                    let now = Instant::now();
                    self.resume_tickets
                        .lock()
                        .iter()
                        .find(|t| t.expires > now && program_resume::ticket_eq(&t.ticket, &ticket))
                        .map(|t| t.pane)
                };
                // The pane's terminal, and the one its shell runs on behind a PTY proxy
                // (`script`, `atuin pty-proxy`): the terminal of the pane's foreground group,
                // which `Pty::foreground_pgrp` follows only through proxies that read the
                // pane's terminal (as the agent detection does).
                let mut pane_ttys = Vec::new();
                if let Some(p) = ticket_pane.and_then(|id| self.pane(id)) {
                    let (slave, fg) = {
                        let st = p.state.lock();
                        (st.pty.slave_rdev(), st.pty.foreground_pgrp())
                    };
                    pane_ttys.extend(slave);
                    pane_ttys.extend(fg.and_then(procinfo::controlling_tty));
                }
                if ticket_pane.is_some() && !client.runs_on_terminal(&pane_ttys) {
                    return Err("not allowed".into());
                }
                let spec = {
                    let mut tickets = self.resume_tickets.lock();
                    // Not while an upgrade hands the panes over without it: waits for the
                    // outcome, with no deadline of its own (see `set_handing_over`).
                    while self.handing_over.load(Ordering::SeqCst) {
                        self.handover_ended.wait(&mut tickets);
                    }
                    let now = Instant::now();
                    let pos = tickets.iter().position(|t| {
                        t.expires > now && program_resume::ticket_eq(&t.ticket, &ticket)
                    });
                    pos.map(|i| tickets.swap_remove(i))
                };
                let ResumeTicket {
                    pane, spec, policy, ..
                } = spec.ok_or("unknown or used resume ticket")?;
                // Issued under other resume settings (reloaded, or another image's since an
                // upgrade): what let it resume may no longer.
                if policy != resume_policy(&self.config.read()) {
                    if let Some(pane) = self.pane(pane) {
                        let mut st = pane.state.lock();
                        st.term
                            .print("\r\n[automatic resume skipped: resume settings changed]\r\n");
                        st.invalidate_ring();
                    }
                    return Err(
                        "skipped: resume settings changed since the pane was restored".into(),
                    );
                }
                // Someone typed before the shell's first prompt: what they typed would go to
                // the resumed program (or join its line), so it isn't resumed. Every shell's
                // hook comes here; the typed line checks `typed` itself.
                if let Some(pane) = self.pane(pane) {
                    let mut st = pane.state.lock();
                    if st.typed || pane.typed_flag.load(Ordering::Acquire) {
                        st.term
                            .print("\r\n[automatic resume skipped: the terminal was busy]\r\n");
                        st.invalidate_ring();
                        return Err("skipped: input was typed before the shell was ready".into());
                    }
                }
                serde_json::to_string(&spec)
                    .map(Response::Text)
                    .map_err(|e| e.to_string())
            }
            Request::GitDiff { pane } => {
                let cwd = self.pane_git_cwd(pane)?;
                crate::git::diff(&cwd).map(Response::GitDiff)
            }
            Request::GitDiffScoped { pane, scope } => {
                let cwd = self.pane_git_cwd(pane)?;
                crate::git::diff_scoped(&cwd, scope).map(Response::GitDiff)
            }
            Request::GitCommits { pane, limit } => {
                let cwd = self.pane_git_cwd(pane)?;
                crate::git::commits(&cwd, limit.unwrap_or(20)).map(Response::GitCommits)
            }
            Request::SubscribeAgent { pane, limit } => self
                .subscribe_agent_inner(client, pane, limit, |_| {})
                .map(Response::AgentStream),
            Request::SubscribeAgentV2 { pane, limit } => self
                .subscribe_agent_v2_inner(client, pane, limit, |_| {})
                .map(Response::AgentStreamV2),
            Request::UnsubscribeAgent { pane } => {
                let unwatch_token = self.with_pane(pane, |p, st| {
                    st.agent_subscribers.remove(&client.id);
                    if st.agent_subscribers.is_empty() && st.pending_agent_subscribes == 0 {
                        self.pty_wake_scheduler.cancel(pane);
                        Some(p.watch_lifecycle.deactivate())
                    } else {
                        None
                    }
                })?;
                if let Some(token) = unwatch_token {
                    self.transcript_watcher.unwatch(pane, &token);
                }
                Ok(Response::Ok)
            }
            Request::AgentStreamPage {
                pane,
                before_seq,
                limit,
            } => {
                if client.is_share_or_pending() && self.acp.has_session(pane) {
                    return Err("ACP transcripts are not available to share guests".into());
                }
                let p = self
                    .pane(pane)
                    .ok_or_else(|| format!("no such pane: {pane}"))?;
                let (source, cwd) = self.resolve_pane_transcript(&p);
                let snap = {
                    let mut guard = p.agent_stream.lock();
                    let cached = guard.get_or_insert_with(|| CachedAgentStream {
                        stream: crate::agent_stream::AgentStream::new(),
                        last_used: Instant::now(),
                        acp_live: false,
                        acp_history: false,
                        acp_generation: None,
                    });
                    let live_acp = cached.acp_live
                        || cached.stream.is_acp_mode()
                        || self.acp.has_session(pane);
                    if client.is_share_or_pending() && live_acp {
                        return Err("ACP transcripts are not available to share guests".into());
                    }
                    let (deltas, is_acp) =
                        self.sync_cached_agent_stream(pane, cached, source, cwd.as_deref());
                    cached.last_used = Instant::now();
                    if client.is_share_or_pending() && is_acp {
                        return Err("ACP transcripts are not available to share guests".into());
                    }
                    let snap = cached.stream.page(pane, before_seq, limit, cwd.as_deref());
                    if let Some((delta_v1, delta_v2)) = deltas {
                        self.broadcast_agent_stream_delta(&p, delta_v1, delta_v2, None, is_acp);
                    }
                    snap
                };
                self.drain_deferred_agent_stream(&p);
                Ok(Response::AgentStream(snap))
            }
            Request::AgentStreamPageV2 {
                pane,
                before_seq,
                limit,
            } => {
                if client.is_share_or_pending() && self.acp.has_session(pane) {
                    return Err("ACP transcripts are not available to share guests".into());
                }
                let p = self
                    .pane(pane)
                    .ok_or_else(|| format!("no such pane: {pane}"))?;
                let (source, cwd) = self.resolve_pane_transcript(&p);
                let snap = {
                    let mut guard = p.agent_stream.lock();
                    let cached = guard.get_or_insert_with(|| CachedAgentStream {
                        stream: crate::agent_stream::AgentStream::new(),
                        last_used: Instant::now(),
                        acp_live: false,
                        acp_history: false,
                        acp_generation: None,
                    });
                    let live_acp = cached.acp_live
                        || cached.stream.is_acp_mode()
                        || self.acp.has_session(pane);
                    if client.is_share_or_pending() && live_acp {
                        return Err("ACP transcripts are not available to share guests".into());
                    }
                    let (deltas, is_acp) =
                        self.sync_cached_agent_stream(pane, cached, source, cwd.as_deref());
                    cached.last_used = Instant::now();
                    if client.is_share_or_pending() && is_acp {
                        return Err("ACP transcripts are not available to share guests".into());
                    }
                    let snap = cached
                        .stream
                        .page_v2(pane, before_seq, limit, cwd.as_deref());
                    if let Some((delta_v1, delta_v2)) = deltas {
                        self.broadcast_agent_stream_delta(&p, delta_v1, delta_v2, None, is_acp);
                    }
                    snap
                };
                self.drain_deferred_agent_stream(&p);
                Ok(Response::AgentStreamV2(snap))
            }
            Request::ReadAgentMedia {
                pane,
                id,
                offset,
                max_bytes,
            } => self
                .read_agent_media(pane, &id, offset, max_bytes)
                .map(Response::AgentMediaChunk),
            Request::TailnetDiscover(opts) => {
                if !client.is_verified_local_peer() {
                    return Err("not allowed over the tailnet".into());
                }
                let saved = self.config.read().remote.clone();
                let dial_socket = thurm_config::tailnet_dial_socket_path();
                let peers = thurm_remote::discover::discover_with_system(
                    &dial_socket,
                    &saved,
                    &opts,
                    || {
                        let helper = std::env::var_os("THURM_TAILNET")
                            .map(PathBuf::from)
                            .or_else(|| {
                                std::env::current_exe()
                                    .ok()
                                    .and_then(|exe| crate::bundle::helper_path(&exe, "thurm-tailnet"))
                            })
                            .unwrap_or_else(|| PathBuf::from("thurm-tailnet"));
                        let mut cmd = std::process::Command::new(&helper);
                        cmd.arg("--system-peers");
                        let output = crate::pty::output_locked(&mut cmd)
                            .map_err(|e| format!("running {}: {e}", helper.display()))?;
                        thurm_remote::discover::parse_system_peers_output(&output)
                    },
                )?;
                Ok(Response::TailnetDiscovered(peers))
            }
            Request::HostBookGet => {
                if !self.is_host_book_authorized(client) {
                    return Err("unauthorized host-book access".into());
                }
                self.ensure_host_book_synced();
                let book = self.host_book.lock().signed_book()?.clone();
                Ok(Response::HostBook(book))
            }
            Request::HostBookSyncPush(patch) => {
                if !self.is_host_book_authorized(client) {
                    return Err("unauthorized host-book access".into());
                }
                self.ensure_host_book_synced();
                let is_local = client.is_verified_local_peer();
                let (signed, changed) = self.host_book.lock().apply_patch(patch, is_local)?;
                if changed {
                    self.flush_host_book()?;
                    self.broadcast_host_book_updated(signed.clone());
                }
                Ok(Response::HostBook(signed))
            }
            Request::HostBookTrustWriter { writer } => {
                if !client.is_verified_local_peer() {
                    return Err("not allowed over the tailnet".into());
                }
                self.host_book.lock().trust_writer(writer)?;
                self.flush_host_book()?;
                Ok(Response::Ok)
            }
            Request::HostBookUntrustWriter { pubkey } => {
                if !client.is_verified_local_peer() {
                    return Err("not allowed over the tailnet".into());
                }
                let removed = self.host_book.lock().untrust_writer(&pubkey)?;
                if removed {
                    self.flush_host_book()?;
                }
                Ok(Response::Ok)
            }
            Request::HostBookListWriters => {
                if !client.is_verified_local_peer() {
                    return Err("not allowed over the tailnet".into());
                }
                let writers = self.host_book.lock().list_writer_infos();
                Ok(Response::HostBookWriters(writers))
            }
            Request::NvimRegister { panes } => {
                if !client.is_verified_local_peer() || !client.nvim_open.load(Ordering::Relaxed) {
                    return Err("not allowed".into());
                }
                if panes.len() > 256 {
                    return Err("too many panes (max 256)".into());
                }
                let mut seen = HashSet::with_capacity(panes.len());
                let unique: Vec<PaneId> = panes.into_iter().filter(|id| seen.insert(*id)).collect();
                let mut handles = Vec::with_capacity(unique.len());
                for pane_id in unique {
                    let p = self
                        .pane(pane_id)
                        .ok_or_else(|| format!("no such pane: {pane_id}"))?;
                    handles.push(p);
                }
                let check_claim = |st: &PaneState| -> Result<(), String> {
                    if st.is_hidden() {
                        return Err(format!("no such pane: {}", st.info.id));
                    }
                    if !st.info.alive {
                        return Err(format!("pane {} is not alive", st.info.id));
                    }
                    if let Some(owner_id) = st.nvim_owner
                        && owner_id != client.id
                    {
                        let active = self
                            .clients
                            .lock()
                            .get(&owner_id)
                            .is_some_and(|c| !c.gone.load(Ordering::Acquire));
                        if active {
                            return Err(format!(
                                "pane {} is already owned by another active thurm-nvim session",
                                st.info.id
                            ));
                        }
                    }
                    Ok(())
                };
                for p in &handles {
                    let st = p.state.lock();
                    check_claim(&st)?;
                }
                let mut claimed: Vec<(&Arc<Pane>, bool)> = Vec::with_capacity(handles.len());
                for p in &handles {
                    let mut st = p.state.lock();
                    if let Err(err) = check_claim(&st) {
                        drop(st);
                        for (prev, was_owned) in claimed {
                            if !was_owned {
                                let mut prev_st = prev.state.lock();
                                if prev_st.nvim_owner == Some(client.id) {
                                    prev_st.nvim_owner = None;
                                }
                            }
                        }
                        return Err(err);
                    }
                    let was_owned = st.nvim_owner == Some(client.id);
                    st.nvim_owner = Some(client.id);
                    claimed.push((p, was_owned));
                }
                Ok(Response::Ok)
            }
            Request::NvimSplit { pane, dir } => {
                let owner = self.with_pane(pane, |_, st| {
                    if !st.info.alive {
                        return None;
                    }
                    let clients = self.clients.lock();
                    st.nvim_owner
                        .and_then(|id| clients.get(&id).cloned())
                        .filter(|c| {
                            !c.gone.load(Ordering::Acquire) && c.nvim_open.load(Ordering::Relaxed)
                        })
                })?;
                let Some(owner) = owner else {
                    return Err("no active thurm-nvim session for pane".into());
                };
                owner.send(ServerMessage::Event(Event::NvimSplit { pane, dir }));
                Ok(Response::Ok)
            }
            Request::NvimOpen {
                pane,
                path,
                line,
                dir,
                cwd,
            } => {
                thurm_proto::validate_nvim_open_path(&path).map_err(str::to_owned)?;
                if line == Some(0) {
                    return Err("line must be >= 1".into());
                }
                if let Some(ref cwd) = cwd {
                    thurm_proto::validate_nvim_open_cwd(cwd).map_err(str::to_owned)?;
                }
                let owner = self.with_pane(pane, |_, st| {
                    if !st.info.alive {
                        return None;
                    }
                    let clients = self.clients.lock();
                    st.nvim_owner
                        .and_then(|id| clients.get(&id).cloned())
                        .filter(|c| {
                            !c.gone.load(Ordering::Acquire) && c.nvim_open.load(Ordering::Relaxed)
                        })
                })?;
                let Some(owner) = owner else {
                    return Err("no active thurm-nvim session for pane".into());
                };
                owner.send(ServerMessage::Event(Event::NvimOpen {
                    pane,
                    path,
                    line,
                    dir,
                    cwd,
                }));
                Ok(Response::Ok)
            }
            Request::ExportReplay { pane } => {
                if !client.is_verified_local_peer() {
                    return Err("not allowed over the tailnet".into());
                }
                let (replay, title) = self.with_pane(pane, |_, st| {
                    (st.replay.snapshot_for_export(), Some(st.info.title.clone()))
                })?;
                let (cfg_secret, env_secret) = {
                    let cfg = self.config.read();
                    let cfg_secret = cfg
                        .ai
                        .api_key
                        .as_ref()
                        .map(|s| zeroize::Zeroizing::new(s.expose().to_owned()))
                        .filter(|s| !s.is_empty());
                    let env_secret = if !cfg.ai.api_key_env.is_empty() {
                        std::env::var(&cfg.ai.api_key_env)
                            .ok()
                            .map(zeroize::Zeroizing::new)
                            .filter(|s| !s.is_empty())
                    } else {
                        None
                    };
                    (cfg_secret, env_secret)
                };
                let mut secrets: Vec<&str> = Vec::new();
                if let Some(ref s) = cfg_secret {
                    secrets.push(s.as_str());
                }
                if let Some(ref s) = env_secret {
                    secrets.push(s.as_str());
                }
                let cast = replay.export_cast_with_secrets(
                    pane,
                    title.as_deref().filter(|t| !t.is_empty()),
                    &secrets,
                );
                Ok(Response::ReplayCast(cast))
            }
            Request::CreateShare {
                scope,
                mode,
                ttl_secs,
                label,
            } => self.create_share(client, scope, mode, ttl_secs, label),
            Request::ListShares => self.list_shares(client),
            Request::RevokeShare { share_id } => self.revoke_share(client, share_id),
            Request::AuthenticateShare { share_id, secret } => {
                self.authenticate_share(client, share_id, secret)
            }
            Request::RequestShareControl { reason } => self.request_share_control(client, reason),
            Request::AnswerShareControl { request_id, allow } => {
                self.answer_share_control(client, request_id, allow)
            }
            Request::ShareStatus => Ok(self.share_status(client)),
            Request::IosBuilds(req) => self.ios_builds_request(req).map(Response::IosBuilds),
            Request::UpdatePresence { pane, col, row } => {
                self.update_presence(client, pane, col, row)
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_agent_hook(
        self: &Arc<Self>,
        pane: PaneId,
        agent: String,
        event: String,
        session_id: Option<String>,
        message: Option<String>,
        transcript_path: Option<String>,
        pgrp: Option<u32>,
        hook_cwd: Option<String>,
        native_decision: bool,
    ) -> Result<Response, String> {
        self.handle_agent_hook_inner(
            pane,
            agent,
            event,
            session_id,
            message,
            transcript_path,
            pgrp,
            hook_cwd,
            native_decision,
            #[cfg(test)]
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn handle_agent_hook_inner(
        self: &Arc<Self>,
        pane: PaneId,
        agent: String,
        event: String,
        session_id: Option<String>,
        message: Option<String>,
        transcript_path: Option<String>,
        pgrp: Option<u32>,
        hook_cwd: Option<String>,
        native_decision: bool,
        #[cfg(test)] after_poll: Option<Box<dyn FnOnce()>>,
    ) -> Result<Response, String> {
        if agent == "agy" && event != "session-title" {
            self.pane(pane)
                .ok_or_else(|| format!("no such pane: {pane}"))?;
            if thurm_config::hooks::is_agy_subagent(
                None,
                &event,
                session_id.as_deref(),
                message.as_deref(),
                transcript_path.as_deref(),
            ) {
                return Ok(Response::Ok);
            }
        }
        struct PolicyEvalSnapshot {
            prompt_id: u64,
            agent_kind: String,
            verbatim_request: Option<String>,
            cwd: Option<String>,
            cached_repo_root: Option<String>,
            consecutive_auto_denies: u8,
            before_agent: Option<AgentState>,
            before_notice: Option<NoticeState>,
        }
        enum HookPhase {
            Done(bool),
            EvaluatePolicy {
                snap: PolicyEvalSnapshot,
                subs: bool,
            },
            Poll {
                generation: u64,
                reader: crate::transcript::TitleReader,
                opened_prompt_id: Option<u64>,
                before_agent: Option<AgentState>,
                before_notice: Option<NoticeState>,
            },
        }
        let validated_hook_cwd = hook_cwd.filter(|p| {
            !p.is_empty()
                && !p.chars().any(char::is_control)
                && std::path::Path::new(p).is_absolute()
        });
        let titles = self.config.read().agents.session_titles;
        let name = self
            .agent_defs
            .read()
            .iter()
            .find(|d| d.kind == agent)
            .map_or_else(|| agent.clone(), |d| d.name.clone());
        let phase = self.with_pane(pane, |p, st| {
            self.flush_pending_meta(p, st);
            // Late from an agent that has exited with its (held) pane.
            if !st.info.alive {
                return HookPhase::Done(false);
            }
            let before_agent = st.info.agent.clone();
            let before_notice = st.agent.notice_state_for(before_agent.as_ref());
            let invalidated = st.agent.invalidate_dead_report_owner();
            if invalidated {
                st.info.agent = st.agent.state().cloned();
                self.broadcast_pane_info(st, false);
            }
            st.agent.saw_foreground(st.pty.foreground_pgrp());
            if st.agent.public_report_active() && event != "session-title" {
                if invalidated {
                    self.state_notify.notify();
                }
                return HookPhase::Done(false);
            }
            let applied = st.agent.apply_hook_with_options(
                pgrp,
                &agent,
                &name,
                &event,
                session_id,
                message,
                native_decision,
            );
            st.agent.titles = titles;
            if !applied {
                // Redundant generic permission-prompt follow-up (e.g. Claude Code's delayed
                // `Notification(permission_prompt)` after `PermissionRequest`): keep the active
                // prompt, verbatim request, and policy state untouched. If this notification was
                // the first event confirming that the dialog mounted, publish the now-ready prompt
                // once; if it was already confirmed, `is_agent_news_for` emits nothing.
                if let Some(new) = st.agent.refresh() {
                    let events = self.agent_notifications_with_notice(
                        pane,
                        st,
                        before_agent.as_ref(),
                        before_notice,
                        new.as_ref(),
                        st.agent.notice_state_for(new.as_ref()),
                    );
                    st.info.agent = new;
                    st.info.title = pane_title(st, st.info.foreground.as_ref());
                    self.broadcast_pane_info(st, false);
                    for ev in events {
                        self.broadcast_outgoing(ev, true);
                    }
                    self.state_notify.notify();
                }
                return HookPhase::Done(!st.agent_subscribers.is_empty());
            }
            let opened_prompt_id = (event == "permission-prompt")
                .then(|| st.agent.hook_permission_id())
                .flatten();
            if let Some(pid) = opened_prompt_id {
                st.agent.set_policy_pending(pid, true);
                if native_decision {
                    let baseline_screen = st.term.screen_text();
                    st.agent.set_permission_open_baseline(
                        pid,
                        st.term.output_generation(),
                        st.term.resize_generation(),
                        &baseline_screen,
                    );
                }
            }
            // Hooks without a path (Notification) keep following the current file.
            // Followed even without titles: it is where interrupts show up.
            if event != "session-title"
                && (transcript_path.is_some() || event == "session-start" || agent == "agy")
                && let Some((generation, reader)) =
                    st.agent.prepare_transcript(transcript_path.as_deref())
            {
                return HookPhase::Poll {
                    generation,
                    reader,
                    opened_prompt_id,
                    before_agent,
                    before_notice,
                };
            }
            let refreshed = st.agent.refresh();
            if let Some(prompt_id) = opened_prompt_id
                && st.agent.active_permission_prompt_id() == Some(prompt_id)
            {
                st.agent.set_policy_pending(prompt_id, true);
                if let Some(new) = refreshed {
                    st.info.agent = new;
                    st.info.title = pane_title(st, st.info.foreground.as_ref());
                }
                // Synchronous PermissionRequest hooks must evaluate in the tool's own reported
                // working directory (failing closed if absent) rather than the pane shell's cwd.
                let (eval_cwd, eval_repo_root) = if native_decision {
                    (validated_hook_cwd.clone(), None)
                } else {
                    (
                        st.info.cwd.clone(),
                        st.info.git.as_ref().map(|g| g.root.clone()),
                    )
                };
                let snap = PolicyEvalSnapshot {
                    prompt_id,
                    agent_kind: agent.clone(),
                    verbatim_request: st.agent.active_permission_request(),
                    cwd: eval_cwd,
                    cached_repo_root: eval_repo_root,
                    consecutive_auto_denies: st.agent.consecutive_auto_denies(),
                    before_agent,
                    before_notice,
                };
                return HookPhase::EvaluatePolicy {
                    snap,
                    subs: !st.agent_subscribers.is_empty(),
                };
            }
            if let Some(pid) = opened_prompt_id {
                st.agent.set_policy_pending(pid, false);
            } else {
                st.agent.clear_policy_pending();
            }
            if let Some(new) = refreshed {
                let events = self.agent_notifications_with_notice(
                    pane,
                    st,
                    before_agent.as_ref(),
                    before_notice,
                    new.as_ref(),
                    st.agent.notice_state_for(new.as_ref()),
                );
                st.info.agent = new;
                st.info.title = pane_title(st, st.info.foreground.as_ref());
                self.broadcast_pane_info(st, false);
                for ev in events {
                    self.broadcast_outgoing(ev, true);
                }
            }
            self.state_notify.notify();
            HookPhase::Done(!st.agent_subscribers.is_empty())
        })?;
        let (has_agent_subs, policy_snap) = match phase {
            HookPhase::Done(subs) => (subs, None),
            HookPhase::EvaluatePolicy { snap, subs } => (subs, Some(snap)),
            HookPhase::Poll {
                generation,
                mut reader,
                opened_prompt_id,
                before_agent,
                before_notice,
            } => {
                reader.poll();
                #[cfg(test)]
                if let Some(f) = after_poll {
                    f();
                }
                self.with_awake_pane(pane, |p, st| {
                    self.flush_pending_meta(p, st);
                    if !st.info.alive
                        || (st.agent.public_report_active() && event != "session-title")
                    {
                        if let Some(pid) = opened_prompt_id {
                            st.agent.set_policy_pending(pid, false);
                        } else {
                            st.agent.clear_policy_pending();
                        }
                        return (false, None);
                    }
                    st.agent.apply_polled_transcript(generation, reader, true);
                    let refreshed = st.agent.refresh();
                    if let Some(prompt_id) = opened_prompt_id {
                        if st.agent.active_permission_prompt_id() == Some(prompt_id) {
                            st.agent.set_policy_pending(prompt_id, true);
                            if let Some(new) = refreshed {
                                st.info.agent = new;
                                st.info.title = pane_title(st, st.info.foreground.as_ref());
                            }
                            let (eval_cwd, eval_repo_root) = if native_decision {
                                (validated_hook_cwd.clone(), None)
                            } else {
                                (
                                    st.info.cwd.clone(),
                                    st.info.git.as_ref().map(|g| g.root.clone()),
                                )
                            };
                            let snap = PolicyEvalSnapshot {
                                prompt_id,
                                agent_kind: agent.clone(),
                                verbatim_request: st.agent.active_permission_request(),
                                cwd: eval_cwd,
                                cached_repo_root: eval_repo_root,
                                consecutive_auto_denies: st.agent.consecutive_auto_denies(),
                                before_agent,
                                before_notice,
                            };
                            return (!st.agent_subscribers.is_empty(), Some(snap));
                        }
                        // This hook's prompt was superseded or answered while polling the
                        // transcript: clear pending only if it still owns the ID and bail out
                        // without touching a newer prompt.
                        st.agent.set_policy_pending(prompt_id, false);
                        return (!st.agent_subscribers.is_empty(), None);
                    }
                    st.agent.clear_policy_pending();
                    if let Some(new) = refreshed {
                        let events = self.agent_notifications_with_notice(
                            pane,
                            st,
                            before_agent.as_ref(),
                            before_notice,
                            new.as_ref(),
                            st.agent.notice_state_for(new.as_ref()),
                        );
                        st.info.agent = new;
                        st.info.title = pane_title(st, st.info.foreground.as_ref());
                        self.broadcast_pane_info(st, false);
                        for ev in events {
                            self.broadcast_outgoing(ev, true);
                        }
                    }
                    self.state_notify.notify();
                    (!st.agent_subscribers.is_empty(), None)
                })?
            }
        };
        let mut hook_decision: Option<thurm_proto::HookDecision> = None;
        if let Some(snap) = policy_snap {
            let workspace = self.workspace_name_of(pane);
            let policy_cfg = self.config.read().agents.policy.clone();
            let eval = crate::policy::evaluate_permission_policy(
                &policy_cfg,
                &crate::policy::PolicyEvalContext {
                    agent: snap.agent_kind.clone(),
                    verbatim_request: snap.verbatim_request.clone(),
                    cwd: snap.cwd,
                    cached_repo_root: snap.cached_repo_root,
                    workspace: workspace.clone(),
                    consecutive_auto_denies: snap.consecutive_auto_denies,
                },
            );
            let mut audit_decision = eval.decision;
            let mut audit_override = eval.safety_override.clone();
            let mut audit_escalated = eval.escalated;
            let mut record_audit = false;

            if matches!(
                eval.decision,
                thurm_proto::PolicyDecisionKind::Allow | thurm_proto::PolicyDecisionKind::Deny
            ) {
                let allow = eval.decision == thurm_proto::PolicyDecisionKind::Allow;
                let deny_message = (!allow).then(|| match eval.rule_name.as_deref() {
                    Some(rule) => format!("Denied by Thurm policy rule '{rule}'"),
                    None => "Denied by Thurm policy".to_owned(),
                });
                let auto_res = self.update_awake_agent(
                    0,
                    pane,
                    |st| {
                        if !st.info.alive {
                            return Err("pane is no longer running".into());
                        }
                        if st.agent.active_permission_prompt_id() != Some(snap.prompt_id)
                            || !st.agent.is_policy_pending()
                        {
                            return Err("prompt_stale".into());
                        }
                        Ok(())
                    },
                    |p, st| {
                        st.agent.set_policy_pending(snap.prompt_id, false);
                        if native_decision {
                            if !st.agent.complete_hook_decision(snap.prompt_id) {
                                return Err("prompt_stale".to_owned());
                            }
                        } else {
                            let keys = st
                                .agent
                                .answer_permission(snap.prompt_id, allow)
                                .ok_or_else(|| "prompt_stale".to_owned())?;
                            p.write(keys.to_vec());
                        }
                        if allow {
                            st.agent.reset_consecutive_auto_denies();
                        } else {
                            st.agent
                                .increment_consecutive_auto_denies(snap.consecutive_auto_denies);
                        }
                        Ok(Vec::new())
                    },
                );
                match auto_res {
                    Ok(()) => {
                        self.pane_read(pane);
                        record_audit = true;
                        if native_decision {
                            hook_decision = Some(if allow {
                                thurm_proto::HookDecision::Allow
                            } else {
                                thurm_proto::HookDecision::Deny {
                                    message: deny_message,
                                }
                            });
                        }
                    }
                    Err(_) => {
                        // Delivery-failure fallback (e.g. `terminal_attachment` held or
                        // PTY unavailable): if the prompt is still active, coerce to
                        // `Escalate` with `delivery_failed` and notify the user.
                        let _ = self.with_pane(pane, |_, st| {
                            if st.agent.active_permission_prompt_id() == Some(snap.prompt_id)
                                && st.agent.is_policy_pending()
                            {
                                st.agent.set_policy_pending(snap.prompt_id, false);
                                st.agent.reset_consecutive_auto_denies();
                                st.agent.set_permission_policy_meta(
                                    snap.prompt_id,
                                    true,
                                    eval.rule_name.clone(),
                                );
                                if let Some(new) = st.agent.refresh() {
                                    st.info.agent = new;
                                }
                                st.info.title = pane_title(st, st.info.foreground.as_ref());
                                audit_decision = thurm_proto::PolicyDecisionKind::Escalate;
                                audit_escalated = true;
                                audit_override = Some("delivery_failed".to_owned());
                                record_audit = true;
                                let events = self.agent_notifications_with_notice(
                                    pane,
                                    st,
                                    snap.before_agent.as_ref(),
                                    snap.before_notice,
                                    st.info.agent.as_ref(),
                                    st.agent.notice_state_for(st.info.agent.as_ref()),
                                );
                                self.broadcast_pane_info(st, false);
                                for ev in events {
                                    self.broadcast_outgoing(ev, true);
                                }
                                self.state_notify.notify();
                            } else {
                                st.agent.set_policy_pending(snap.prompt_id, false);
                            }
                        });
                    }
                }
            } else {
                let _ = self.with_pane(pane, |_, st| {
                    if st.agent.active_permission_prompt_id() != Some(snap.prompt_id)
                        || !st.agent.is_policy_pending()
                    {
                        st.agent.set_policy_pending(snap.prompt_id, false);
                        return;
                    }
                    st.agent.set_policy_pending(snap.prompt_id, false);
                    st.agent.reset_consecutive_auto_denies();
                    st.agent.set_permission_policy_meta(
                        snap.prompt_id,
                        eval.escalated,
                        eval.rule_name.clone(),
                    );
                    if let Some(new) = st.agent.refresh() {
                        st.info.agent = new;
                    }
                    st.info.title = pane_title(st, st.info.foreground.as_ref());
                    record_audit = true;
                    let events = self.agent_notifications_with_notice(
                        pane,
                        st,
                        snap.before_agent.as_ref(),
                        snap.before_notice,
                        st.info.agent.as_ref(),
                        st.agent.notice_state_for(st.info.agent.as_ref()),
                    );
                    self.broadcast_pane_info(st, false);
                    for ev in events {
                        self.broadcast_outgoing(ev, true);
                    }
                    self.state_notify.notify();
                });
            }

            if record_audit && policy_cfg.audit_enabled {
                // Synchronous PermissionRequest hooks carry raw tool arguments (e.g. Bash commands
                // or MCP inputs that may hold literal tokens/credentials). Keep them in memory for
                // live review and policy matching, but omit raw arguments from plaintext audit logs.
                let audit_verbatim = (!native_decision).then_some(snap.verbatim_request).flatten();
                let entry = self
                    .policy_audit
                    .lock()
                    .record(crate::policy_audit::NewAuditEntry {
                        pane,
                        agent: snap.agent_kind,
                        workspace,
                        repo_root: eval.repo_root,
                        tool: eval.tool,
                        verbatim_request: audit_verbatim,
                        decision: audit_decision,
                        rule_name: eval.rule_name,
                        safety_override: audit_override,
                        escalated: audit_escalated,
                    });
                self.schedule_policy_audit_save();
                self.broadcast_outgoing(Outgoing::from(Event::PolicyAuditAdded(entry)), true);
            }
        }
        if has_agent_subs && let Some(p) = self.pane(pane) {
            let _ = self.push_agent_stream_delta(&p, false);
            self.drain_deferred_agent_stream(&p);
        }
        self.session_dirty.store(true, Ordering::Relaxed);
        Ok(hook_decision.map_or(Response::Ok, Response::HookDecision))
    }

    /// Creates a pane idempotently when `idempotency_key` is `Some`, validating the key and
    /// scoping cache entries to the caller's verified identity.
    pub(super) fn create_pane_idempotent(
        self: &Arc<Self>,
        client: &Client,
        req: CreatePane,
        idempotency_key: Option<String>,
    ) -> Result<PaneId, String> {
        let Some(key) = idempotency_key else {
            return self.create_pane(req, None).map_err(|e| e.to_string());
        };
        thurm_proto::validate_idempotency_key(&key).map_err(str::to_owned)?;
        let cache_key = idempotency::IdempotencyCacheKey::for_client(client, "create_pane", key);
        let fingerprint = idempotency::CreatePaneFingerprint::from_request(&req);
        self.idempotency
            .execute_live(
                cache_key,
                fingerprint,
                |pane| self.panes.lock().contains_key(&pane),
                || self.create_pane(req, None).map_err(|e| e.to_string()),
            )
    }

    /// [`Request::Ext`]: a method of the extension API, its parameters and result as JSON text.
    pub(super) fn ext_request(
        self: &Arc<Self>,
        client: &Arc<Client>,
        method: &str,
        params: &str,
    ) -> Result<Response, String> {
        let params = parse_ext_params(params)?;
        let result = self.ext_call(client, method, params)?;
        Ok(Response::Text(result.to_string()))
    }

    /// [`Request::ResumeRecords`] / [`Request::ResumeRecordsV2`]: returns per-pane resume
    /// diagnostics strictly to authorized local callers (v1: local `thurm` CLI only;
    /// v2: local `thurm` CLI or verified local desktop Thurm app).
    fn handle_resume_records(
        &self,
        client: &Client,
        pane: Option<PaneId>,
        v2: bool,
    ) -> Result<Response, String> {
        // The records hold programs' arguments, which can carry credentials (sealed on disk for
        // that reason): v1 stays CLI-only; v2 also permits the verified local desktop Thurm app,
        // never a remote, mobile, passive UI, or SSH-forwarded client.
        let allowed = if v2 {
            client.is_local_cli() || client.is_local_desktop_app()
        } else {
            client.is_local_cli()
        };
        if !allowed {
            return Err("not allowed".into());
        }
        let (mode, rules, detect_foreground) = {
            let cfg = self.config.read();
            (
                cfg.session.resume_programs,
                cfg.resume_rules(),
                cfg.session.resume_detect_foreground,
            )
        };
        let targets: Vec<Arc<Pane>> = match pane {
            Some(id) => vec![self.pane(id).ok_or_else(|| format!("unknown pane {id}"))?],
            None => self.all_panes(),
        };
        // A client still reading earlier answers gets no more (each can be large).
        if client.total_queued_bytes() > OUTPUT_BACKLOG_BYTES {
            return Err("busy: read the previous answers first".into());
        }
        let all = pane.is_none();
        let mut bytes = 0usize;
        let check_budget = |bytes: usize| -> Result<(), String> {
            if all && bytes > RESUME_LIST_BYTES {
                return Err(
                    "too many program resume records to list at once: ask for one pane \
                     (thurm resume --pane ID)"
                        .into(),
                );
            }
            Ok(())
        };
        if v2 {
            let mut list = Vec::with_capacity(targets.len());
            for p in targets {
                let records = {
                    let st = p.state.lock();
                    st.resume
                        .inspect_v2(st.pty.foreground_pgrp(), mode, &rules, detect_foreground)
                };
                let entry = thurm_proto::PaneResumeRecordsV2 {
                    pane: p.id,
                    records,
                };
                bytes += resume_records_v2_weight(std::slice::from_ref(&entry));
                check_budget(bytes)?;
                list.push(entry);
            }
            Ok(Response::ResumeRecordsV2(list))
        } else {
            let mut list = Vec::with_capacity(targets.len());
            for p in targets {
                let records = {
                    let st = p.state.lock();
                    st.resume
                        .inspect(st.pty.foreground_pgrp(), mode, &rules, detect_foreground)
                };
                let entry = thurm_proto::PaneResumeRecords {
                    pane: p.id,
                    records,
                };
                bytes += resume_records_weight(std::slice::from_ref(&entry));
                check_budget(bytes)?;
                list.push(entry);
            }
            Ok(Response::ResumeRecords(list))
        }
    }

    fn pane_git_cwd(&self, pane: PaneId) -> Result<String, String> {
        let (cwd, foreground, alive) = self.with_pane(pane, |_, st| {
            (
                st.info.cwd.clone(),
                st.info.foreground.clone(),
                st.info.alive,
            )
        })?;
        if !alive {
            return Err("This terminal has closed.".into());
        }
        if foreground
            .as_ref()
            .is_some_and(|p| matches!(p.name.as_str(), "ssh" | "mosh" | "mosh-client"))
        {
            return Err("Use a Thurm remote workspace to view diffs on this host.".into());
        }
        cwd.filter(|s| Path::new(s).is_absolute())
            .ok_or_else(|| "The terminal's working folder is not available.".to_owned())
    }
}

fn resolve_pane_cwd_for_upload(
    lookup: procinfo::LiveCwdLookup,
    reported_cwd: Option<String>,
) -> Result<Option<crate::transfer::ResolvedCwd>, String> {
    match lookup {
        procinfo::LiveCwdLookup::Resolved(live) => {
            let live_path = live.path.into_os_string().into_string().map_err(|_| {
                "the pane's working directory path is not valid UTF-8 and cannot be used for uploads"
                    .to_owned()
            })?;
            match (live.identity, reported_cwd) {
                (Some((guard_fd, live_dev, live_ino)), Some(reported)) => {
                    let same = std::fs::metadata(&reported).is_ok_and(|m| {
                        use std::os::unix::fs::MetadataExt;
                        m.is_dir() && (m.dev(), m.ino()) == (live_dev, live_ino)
                    });
                    Ok(Some(crate::transfer::ResolvedCwd {
                        path: if same { reported } else { live_path },
                        expected_id: Some((live_dev, live_ino)),
                        _guard_fd: Some(guard_fd),
                    }))
                }
                (Some((guard_fd, live_dev, live_ino)), None) => {
                    Ok(Some(crate::transfer::ResolvedCwd {
                        path: live_path,
                        expected_id: Some((live_dev, live_ino)),
                        _guard_fd: Some(guard_fd),
                    }))
                }
                (None, Some(reported)) => {
                    let same = match (std::fs::metadata(&live_path), std::fs::metadata(&reported)) {
                        (Ok(a), Ok(b)) => {
                            use std::os::unix::fs::MetadataExt;
                            (a.dev(), a.ino()) == (b.dev(), b.ino())
                        }
                        _ => false,
                    };
                    Ok(Some(crate::transfer::ResolvedCwd {
                        path: if same { reported } else { live_path },
                        expected_id: None,
                        _guard_fd: None,
                    }))
                }
                (None, None) => Ok(Some(crate::transfer::ResolvedCwd {
                    path: live_path,
                    expected_id: None,
                    _guard_fd: None,
                })),
            }
        }
        // Authoritative live lookup failed for a known Linux PID: never fall back to an
        // unverified/stale reported CWD for a new batch (existing batches ignore `cwd` inside
        // `upload_begin_with` and keep reusing their anchored directory descriptor).
        procinfo::LiveCwdLookup::Failed => Ok(None),
        procinfo::LiveCwdLookup::Unavailable => {
            Ok(reported_cwd.map(|path| crate::transfer::ResolvedCwd {
                path,
                expected_id: None,
                _guard_fd: None,
            }))
        }
    }
}

fn format_proc_command(command_line: Option<String>, fallback_comm: String) -> String {
    procinfo::sanitize_process_label(&command_line.unwrap_or(fallback_comm))
}

pub(super) fn validate_browser_ui_cmd(cmd: &mut thurm_proto::UiCommand) -> Result<(), String> {
    match cmd {
        thurm_proto::UiCommand::BrowserOpen { id, url, place, .. } => {
            thurm_proto::validate_browser_id(id)?;
            *url = thurm_proto::validate_browser_url(url)?;
            if let Some(thurm_proto::FloatPlace::Fraction(f)) = place {
                let [_, _, w, h] = *f;
                if f.iter().any(|v| !v.is_finite() || !(0.0..=1.0).contains(v))
                    || w <= 0.0
                    || h <= 0.0
                {
                    return Err(
                        "frame: fractions go from 0 to 1, and the width and height can't be 0"
                            .into(),
                    );
                }
            }
        }
        thurm_proto::UiCommand::BrowserNavigate { id, url } => {
            thurm_proto::validate_browser_id(id)?;
            *url = thurm_proto::validate_browser_url(url)?;
        }
        thurm_proto::UiCommand::BrowserClose { id } => {
            thurm_proto::validate_browser_id(id)?;
        }
        _ => {}
    }
    Ok(())
}

#[cfg(test)]
mod process_command_tests {
    use super::format_proc_command;

    #[test]
    fn processes_command_escapes_terminal_controls_in_argv_and_comm_fallback() {
        let from_argv = format_proc_command(
            Some("node \x1b]0;pwned\x07 café\nnext".into()),
            "node".into(),
        );
        assert_eq!(from_argv, "node \\x1b]0;pwned\\x07 café\\nnext");
        assert!(!from_argv.chars().any(char::is_control));

        let from_fallback = format_proc_command(None, "evil\x1b[31m\r\t🚀".into());
        assert_eq!(from_fallback, "evil\\x1b[31m\\r\\t🚀");
        assert!(!from_fallback.chars().any(char::is_control));
    }

    #[test]
    fn failed_live_cwd_lookup_never_falls_back_to_stale_reported_cwd() {
        let failed = super::resolve_pane_cwd_for_upload(
            crate::procinfo::LiveCwdLookup::Failed,
            Some("/tmp/stale-osc7-dir".into()),
        )
        .unwrap();
        assert!(
            failed.is_none(),
            "failed live CWD lookup must not pass unverified reported CWD"
        );

        let unavailable = super::resolve_pane_cwd_for_upload(
            crate::procinfo::LiveCwdLookup::Unavailable,
            Some("/tmp/reported-dir".into()),
        )
        .unwrap();
        assert_eq!(
            unavailable.map(|c| c.path),
            Some("/tmp/reported-dir".into())
        );
    }
}
