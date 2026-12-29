//! Exclusive terminal attachment, released when its connection closes.

use super::*;

impl Daemon {
    pub(super) fn with_input_pane<T>(
        &self,
        client: u64,
        pane: PaneId,
        f: impl FnOnce(&Arc<Pane>, &mut PaneState) -> T,
    ) -> Result<T, String> {
        self.with_pane(pane, |p, st| {
            if st
                .terminal_attachment
                .is_some_and(|(owner, _)| owner != client)
            {
                return Err("pane input belongs to an attached terminal".into());
            }
            self.flush_pending_meta(p, st);
            Ok(f(p, st))
        })?
    }

    pub(super) fn with_awake_input_pane<T>(
        &self,
        client: u64,
        pane: PaneId,
        f: impl FnOnce(&Arc<Pane>, &mut PaneState) -> T,
    ) -> Result<T, String> {
        self.with_awake_pane(pane, |p, st| {
            if st
                .terminal_attachment
                .is_some_and(|(owner, _)| owner != client)
            {
                return Err("pane input belongs to an attached terminal".into());
            }
            self.flush_pending_meta(p, st);
            Ok(f(p, st))
        })?
    }

    pub(super) fn attach_terminal(
        &self,
        client: &Arc<Client>,
        pane: PaneId,
        size: PaneSize,
    ) -> Result<Response, String> {
        let pending = self.with_awake_pane(pane, |p, st| -> Result<Option<PendingAttach>, String> {
            self.flush_pending_meta(p, st);
            if !st.info.alive {
                return Err("cannot attach: the pane process has exited".into());
            }
            if st.terminal_attachment.is_some() {
                return Err("a terminal is already attached to this pane".into());
            }
            if st.pending_input.is_some() || st.agent.prompt.is_pending() {
                return Err("cannot attach while pane input is pending".into());
            }
            let original = st.info.size;
            let size = sanitize_size(size);
            st.pty
                .resize(size)
                .map_err(|e| format!("cannot resize pane: {e}"))?;
            st.agent.prompt.interrupted();
            st.terminal_attachment = Some((client.id, original));
            st.attachment_owner_atomic.store(client.id, Ordering::Release);
            st.note_activity();
            st.cancel_suspending();
            st.term.resize(size);
            st.info.size = size;
            st.ring.push_resize(size);
            st.replay.push_resize(size);
            self.send_subscribers(st, Event::Resized { pane, size });
            client.add_attached(pane);
            let pending = st.prepare_attach(p, vec![(client.clone(), false)]);
            self.state_notify.notify();
            Ok(pending)
        })??;
        if let Some(pending) = pending {
            pending.commit();
        }
        Ok(Response::Ok)
    }

    pub(super) fn release_terminal(&self, st: &mut PaneState, client: u64) {
        if let Some((owner, size)) = st.terminal_attachment
            && owner == client
        {
            st.terminal_attachment = None;
            st.attachment_owner_atomic.store(0, Ordering::Release);
            if let Err(e) = st.pty.resize(size) {
                log::warn!("restore pane size after detach: {e}");
            }
            st.note_activity();
            st.cancel_suspending();
            st.term.resize(size);
            st.info.size = size;
            st.ring.push_resize(size);
            st.replay.push_resize(size);
            self.send_subscribers(
                st,
                Event::Resized {
                    pane: st.info.id,
                    size,
                },
            );
            self.state_notify.notify();
        }
    }

    pub(super) fn detach_terminal(&self, client: &Client, pane: PaneId) -> Result<Response, String> {
        client.remove_attached(pane);
        self.with_pane(pane, |_, st| {
            if st
                .terminal_attachment
                .is_some_and(|(owner, _)| owner != client.id)
            {
                return Err("this connection does not own the terminal attachment".into());
            }
            st.subscribers.remove(&client.id);
            self.release_terminal(st, client.id);
            Ok(Response::Ok)
        })?
    }
}
