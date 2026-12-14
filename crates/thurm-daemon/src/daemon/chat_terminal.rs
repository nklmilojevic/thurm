//! A terminal is a view onto a journal thread, never a second provider process.
//! Managed requests run FIFO on one worker, including lookup and pane creation.
use super::*;
use serde_json::{Value, json};

fn cli_path() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    crate::bundle::find_helper(&exe, "thurm")
}

impl Daemon {
    // Use only daemon-created handles. Titles, OSC reports, and the command
    // supplied to CreatePane are not evidence that a pane owns a chat view.
    fn live_chat_terminals(&self) -> Vec<(String, PaneId)> {
        let candidates = {
            let mut views = self.chat_terminals.lock();
            // A quarantined pane can return via Undo after a replacement opens.
            views.retain(|(_, pane)| pane.strong_count() > 0);
            views.clone()
        };
        candidates
            .into_iter()
            .filter_map(|(id, weak)| {
                let pane = weak.upgrade()?;
                let state = pane.state.lock();
                (state.info.alive && !state.is_hidden()).then_some((id, pane.id))
            })
            .collect()
    }

    pub(super) fn finish_chat_terminal(
        self: &Arc<Self>,
        client: &Client,
        op: &str,
        reply: &mut Value,
    ) -> Result<(), String> {
        if op == "list" {
            let mut panes = json!({});
            for (thread, pane) in self.live_chat_terminals() {
                panes[pane.to_string()] = json!(thread);
            }
            reply["terminal_panes"] = panes;
            if cli_path().is_some() {
                reply["features"]
                    .as_array_mut()
                    .ok_or("invalid chat catalog")?
                    .push(json!("terminal"));
            }
        } else if op == "terminal" {
            let id = reply["thread_id"]
                .as_str()
                .filter(|id| id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit()))
                .ok_or("invalid terminal thread")?;
            self.managed_access(client)
                .ok_or("managed chat is unavailable")?;
            let pane = if let Some((_, pane)) = self
                .live_chat_terminals()
                .into_iter()
                .find(|(key, _)| key == id)
            {
                pane
            } else {
                let cli = cli_path().ok_or("chat terminal requires the companion thurm CLI")?;
                let pane = self
                    .create_pane_with_resume(
                        CreatePane {
                            cwd: Some(reply["cwd"].as_str().ok_or("missing chat project")?.into()),
                            ..Default::default()
                        },
                        None,
                        RestoreLaunch::ChatTerminal {
                            cli: cli.to_str().ok_or("invalid CLI path")?,
                            thread: id,
                        },
                    )
                    .map_err(|e| e.to_string())?;
                let handle = self.pane(pane).ok_or("chat terminal exited")?;
                self.chat_terminals
                    .lock()
                    .push((id.to_owned(), Arc::downgrade(&handle)));
                pane
            };
            *reply = json!({"pane":pane});
        }
        Ok(())
    }
}
