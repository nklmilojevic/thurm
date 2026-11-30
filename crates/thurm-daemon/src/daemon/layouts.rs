use super::*;

pub(super) struct PendingLayout {
    ui: u64,
    caller: u64,
    deadline: Instant,
    committed: bool,
    replied: bool,
    reply: Sender<Result<(), String>>,
}

impl Daemon {
    pub(super) fn apply_layout(
        &self,
        caller: u64,
        json: String,
        timeout_ms: u64,
    ) -> Result<thurm_proto::LayoutResult, String> {
        if !(1..=30_000).contains(&timeout_ms) {
            return Err("layout timeout must be between 1 and 30000 ms".into());
        }
        let tab: thurm_proto::TabLayout =
            serde_json::from_str(&json).map_err(|e| format!("invalid tab layout: {e}"))?;
        let ids = thurm_proto::template::validate_tab(&tab)?;
        if ids.iter().any(|id| self.pane(*id).is_none()) {
            return Err("a layout pane no longer exists".into());
        }
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        let mut tried = Vec::new();
        loop {
            let ui = self
                .clients
                .lock()
                .values()
                .filter(|c| c.ui.load(Ordering::Relaxed) && !tried.contains(&c.id))
                .min_by_key(|c| c.id)
                .cloned()
                .ok_or(thurm_proto::LAYOUT_NO_WINDOW)?;
            tried.push(ui.id);
            let result = self.confirm_layout(caller, &ui, json.clone(), deadline);
            // This reply guarantees that the desktop made no layout changes.
            // Other rejections must reach the caller so it can close the new panes.
            if result.committed || result.error.as_deref() != Some(thurm_proto::LAYOUT_NO_WINDOW) {
                return Ok(result);
            }
        }
    }

    fn confirm_layout(
        &self,
        caller: u64,
        ui: &Client,
        json: String,
        deadline: Instant,
    ) -> thurm_proto::LayoutResult {
        if Instant::now() >= deadline {
            return thurm_proto::LayoutResult {
                committed: false,
                error: Some("desktop layout confirmation timed out".into()),
            };
        }
        let request_id = self.next_layout.fetch_add(1, Ordering::Relaxed);
        let (reply, receive) = crossbeam_channel::bounded(1);
        {
            let mut pending = self.pending_layouts.lock();
            if pending.len() >= 64 {
                return thurm_proto::LayoutResult {
                    committed: false,
                    error: Some("too many layout requests are pending".into()),
                };
            }
            pending.insert(
                request_id,
                PendingLayout {
                    ui: ui.id,
                    caller,
                    deadline,
                    committed: false,
                    replied: false,
                    reply,
                },
            );
        }
        ui.send(ServerMessage::Event(Event::Ui(
            thurm_proto::UiCommand::OpenLayout { json, request_id },
        )));
        let disconnected = {
            let clients = self.clients.lock();
            !clients.contains_key(&ui.id) || !clients.contains_key(&caller)
        };
        let result = if disconnected {
            Err("a client disconnected before layout confirmation".into())
        } else {
            match receive.recv_deadline(deadline) {
                Ok(result) => result,
                Err(crossbeam_channel::RecvTimeoutError::Timeout) => {
                    Err("desktop layout confirmation timed out".into())
                }
                Err(crossbeam_channel::RecvTimeoutError::Disconnected) => {
                    Err("layout confirmation channel closed".into())
                }
            }
        };
        // Removing the request and reading its commit decision under one lock makes
        // cancellation atomic with CommitLayout. A late desktop cannot install it.
        let pending = self.pending_layouts.lock().remove(&request_id).unwrap();
        thurm_proto::LayoutResult {
            committed: pending.committed,
            error: result.err(),
        }
    }

    /// Wakes any pending layout confirmation involving `client` (either UI or caller) on
    /// disconnect. Must be called without holding `self.clients` lock (`pending_layouts` ->
    /// `clients` ordering).
    pub(super) fn cancel_pending_layouts_for(&self, client: u64) {
        let mut pending = self.pending_layouts.lock();
        for req in pending.values_mut() {
            if (req.ui == client || req.caller == client) && !req.replied {
                let _ = req.reply.try_send(Err(
                    "a client disconnected before layout confirmation".into()
                ));
                req.replied = true;
            }
        }
    }

    pub(super) fn commit_layout(&self, client: u64, request_id: u64) -> Result<(), String> {
        let mut pending = self.pending_layouts.lock();
        let request = pending
            .get_mut(&request_id)
            .ok_or("layout request is no longer pending")?;
        if request.ui != client {
            return Err("only the selected desktop client can commit this layout".into());
        }
        if request.replied
            || Instant::now() >= request.deadline
            || !self.clients.lock().contains_key(&request.caller)
        {
            return Err("layout request was cancelled before installation".into());
        }
        request.committed = true;
        Ok(())
    }

    pub(super) fn layout_applied(
        &self,
        client: u64,
        request_id: u64,
        error: Option<String>,
    ) -> Result<(), String> {
        let mut pending = self.pending_layouts.lock();
        let request = pending
            .get_mut(&request_id)
            .ok_or("layout request is no longer pending")?;
        if request.ui != client {
            return Err("only the selected desktop client can confirm this layout".into());
        }
        if request.replied || (error.is_none() && !request.committed) {
            return Err("layout must be committed before installation is confirmed".into());
        }
        request
            .reply
            .try_send(error.map_or(Ok(()), Err))
            .map_err(|_| "layout request already has a reply".to_string())?;
        request.replied = true;
        Ok(())
    }
}
