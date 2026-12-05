//! Per-pane and named todo checklists stored in `thurmd` and persisted atomically to
//! `<state_dir>/todos.json`.
//!
//! Locking discipline:
//! - Never perform disk I/O while holding `Daemon::todos`.
//! - Never acquire `Daemon::panes` or `Daemon::clients` while holding `Daemon::todos`.
//! - Writes are coalesced via `Daemon::todo_save_pending` so rapid mutations always flush the
//!   latest snapshot in order without blocking request threads.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use thurm_proto::{
    Event, PaneId, ServerMessage, TODO_MAX_LISTS, TodoGroup, TodoList, TodoListKey, TodoOp,
};

use super::Daemon;

const TODOS_FILE: &str = "todos.json";

#[derive(Serialize, Deserialize, Default)]
struct PersistedTodos {
    #[serde(default)]
    lists: Vec<TodoList>,
}

pub(super) struct TodoStore {
    lists: BTreeMap<TodoListKey, TodoList>,
    path: PathBuf,
}

impl TodoStore {
    pub(super) fn load(state_dir: &Path) -> Self {
        let path = state_dir.join(TODOS_FILE);
        let mut lists = BTreeMap::new();
        if let Ok(raw) = std::fs::read(&path) {
            match serde_json::from_slice::<PersistedTodos>(&raw) {
                Ok(parsed) => {
                    for mut list in parsed.lists {
                        if lists.len() >= TODO_MAX_LISTS {
                            break;
                        }
                        if list.is_empty() {
                            continue;
                        }
                        if list.normalize_and_validate().is_ok() {
                            lists.insert(list.list.clone(), list);
                        }
                    }
                }
                Err(e) => {
                    log::warn!("ignoring unreadable {}: {e}", path.display());
                }
            }
        }
        Self { lists, path }
    }

    pub(super) fn list_all(&self) -> Vec<TodoList> {
        self.lists.values().cloned().collect()
    }

    pub(super) fn get(&self, key: &TodoListKey) -> Option<TodoList> {
        self.lists.get(key).cloned()
    }

    pub(super) fn set(
        &mut self,
        key: TodoListKey,
        groups: Vec<TodoGroup>,
        next_id: Option<u64>,
    ) -> Result<Option<TodoList>, String> {
        key.validate()?;
        if groups.is_empty() {
            self.lists.remove(&key);
            return Ok(None);
        }
        if !self.lists.contains_key(&key) && self.lists.len() >= TODO_MAX_LISTS {
            return Err(format!("too many todo lists (max {TODO_MAX_LISTS})"));
        }
        let prev_rev = self.lists.get(&key).map_or(0, |l| l.rev);
        let mut list = TodoList {
            list: key.clone(),
            groups,
            next_id: next_id.unwrap_or(1),
            rev: prev_rev.saturating_add(1),
            updated_at_ms: now_ms(),
        };
        list.normalize_and_validate()?;
        self.lists.insert(key, list.clone());
        Ok(Some(list))
    }

    pub(super) fn mutate(
        &mut self,
        key: TodoListKey,
        op: TodoOp,
    ) -> Result<(TodoList, Option<u64>), String> {
        key.validate()?;
        if !self.lists.contains_key(&key) && self.lists.len() >= TODO_MAX_LISTS {
            return Err(format!("too many todo lists (max {TODO_MAX_LISTS})"));
        }
        let mut working = self
            .lists
            .get(&key)
            .cloned()
            .unwrap_or_else(|| TodoList::new(key.clone()));
        let added_id = working.apply_op(op)?;
        working.normalize_and_validate()?;
        working.rev = working.rev.saturating_add(1);
        working.updated_at_ms = now_ms();
        if working.is_empty() {
            self.lists.remove(&key);
        } else {
            self.lists.insert(key, working.clone());
        }
        Ok((working, added_id))
    }

    pub(super) fn clear(&mut self, key: &TodoListKey) -> Result<bool, String> {
        key.validate()?;
        Ok(self.lists.remove(key).is_some())
    }

    pub(super) fn remove_pane(&mut self, pane: PaneId) -> bool {
        self.lists.remove(&TodoListKey::Pane(pane)).is_some()
    }

    /// Drop any `TodoListKey::Pane(id)` whose pane is not in `live_panes`, preserving all
    /// `TodoListKey::Named` lists. Returns the number of pruned entries.
    pub(super) fn prune_orphan_panes(&mut self, live_panes: &std::collections::HashSet<PaneId>) -> usize {
        let before = self.lists.len();
        self.lists.retain(|key, _| match key {
            TodoListKey::Pane(id) => live_panes.contains(id),
            TodoListKey::Named(_) => true,
        });
        before - self.lists.len()
    }

    pub(super) fn snapshot(&self) -> Result<(PathBuf, Vec<u8>), String> {
        let payload = PersistedTodos {
            lists: self.lists.values().cloned().collect(),
        };
        let bytes = serde_json::to_vec(&payload).map_err(|e| format!("serialize todos: {e}"))?;
        Ok((self.path.clone(), bytes))
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis().min(u64::MAX as u128) as u64)
}

impl Daemon {
    fn ensure_todo_key_not_quarantined(&self, list: &TodoListKey) -> Result<(), String> {
        if let TodoListKey::Pane(id) = list
            && self.undo_quarantine.contains_pane(*id)
        {
            return Err(format!("no such pane: {id}"));
        }
        Ok(())
    }

    pub(super) fn todo_list_all(&self) -> Vec<TodoList> {
        let quarantined = self.undo_quarantine.quarantined_pane_ids();
        self.todos
            .lock()
            .list_all()
            .into_iter()
            .filter(|list| match list.list {
                TodoListKey::Pane(id) => !quarantined.contains(&id),
                TodoListKey::Named(_) => true,
            })
            .collect()
    }

    pub(super) fn todo_get(&self, list: &TodoListKey) -> Result<Option<TodoList>, String> {
        list.validate()?;
        self.ensure_todo_key_not_quarantined(list)?;
        Ok(self.todos.lock().get(list))
    }

    pub(super) fn todo_set(
        self: &Arc<Self>,
        list: TodoListKey,
        groups: Vec<TodoGroup>,
        next_id: Option<u64>,
    ) -> Result<Option<TodoList>, String> {
        list.validate()?;
        self.ensure_todo_key_not_quarantined(&list)?;
        let state = self.todos.lock().set(list.clone(), groups, next_id)?;
        self.schedule_todo_save();
        self.broadcast_todo_changed(list, state.clone());
        Ok(state)
    }

    pub(super) fn todo_mutate(
        self: &Arc<Self>,
        list: TodoListKey,
        op: TodoOp,
    ) -> Result<(TodoList, Option<u64>), String> {
        list.validate()?;
        self.ensure_todo_key_not_quarantined(&list)?;
        let (updated, added_id) = self.todos.lock().mutate(list.clone(), op)?;
        self.schedule_todo_save();
        let broadcast_state = (!updated.is_empty()).then(|| updated.clone());
        self.broadcast_todo_changed(list, broadcast_state);
        Ok((updated, added_id))
    }

    pub(super) fn todo_clear(self: &Arc<Self>, list: TodoListKey) -> Result<(), String> {
        list.validate()?;
        self.ensure_todo_key_not_quarantined(&list)?;
        let removed = self.todos.lock().clear(&list)?;
        if removed {
            self.schedule_todo_save();
            self.broadcast_todo_changed(list, None);
        }
        Ok(())
    }

    pub(super) fn remove_pane_todo(&self, pane: PaneId) {
        if !self.todos.lock().remove_pane(pane) {
            return;
        }
        self.todo_save_pending.store(true, Ordering::Release);
        self.broadcast_todo_changed(TodoListKey::Pane(pane), None);
    }

    /// Prune persisted `TodoListKey::Pane(id)` lists whose panes did not survive startup/restore
    /// or adopt, so old checklists cannot attach to newly created panes that reuse those IDs.
    /// Acquires `panes` and drops it before locking `todos` to respect lock ordering.
    pub fn prune_orphan_pane_todos(self: &Arc<Self>) {
        let live: std::collections::HashSet<PaneId> = self.panes.lock().keys().copied().collect();
        let pruned = self.todos.lock().prune_orphan_panes(&live);
        if pruned > 0 {
            self.schedule_todo_save();
        }
    }

    pub(super) fn schedule_todo_save(self: &Arc<Self>) {
        self.todo_save_pending.store(true, Ordering::Release);
        if self.todo_save_scheduled.swap(true, Ordering::AcqRel) {
            return;
        }
        let d = Arc::clone(self);
        if self
            .save_pool
            .try_submit(move || {
                d.drain_todo_saves();
            })
            .is_err()
        {
            self.todo_save_scheduled.store(false, Ordering::Release);
        }
    }

    /// Flush any pending todo persistence synchronously (called from `save_pool`, monitor ticks,
    /// and daemon shutdown).
    pub(super) fn flush_todos(&self) {
        if !self.todo_save_pending.load(Ordering::Acquire) {
            return;
        }
        self.drain_todo_saves();
    }

    fn drain_todo_saves(&self) {
        loop {
            while self.todo_save_pending.swap(false, Ordering::AcqRel) {
                // Hold `todo_save_lock` across snapshot + write_atomic (releasing `todos` before
                // disk I/O) so concurrent callers (save_pool vs flush_todos) can never write an
                // older snapshot over a newer one.
                let _guard = self.todo_save_lock.lock();
                let snap = self.todos.lock().snapshot();
                match snap {
                    Ok((path, bytes)) => {
                        if let Some(parent) = path.parent() {
                            let _ = std::fs::create_dir_all(parent);
                        }
                        if let Err(e) = crate::persist::write_atomic(&path, &bytes) {
                            log::warn!("could not save {}: {e}", path.display());
                        }
                    }
                    Err(e) => log::warn!("{e}"),
                }
            }
            self.todo_save_scheduled.store(false, Ordering::Release);
            // Re-check after clearing `scheduled` to avoid losing a concurrent producer.
            if !self.todo_save_pending.load(Ordering::Acquire)
                || self.todo_save_scheduled.swap(true, Ordering::AcqRel)
            {
                break;
            }
        }
    }

    pub(super) fn broadcast_todo_changed(&self, list: TodoListKey, state: Option<TodoList>) {
        let targets: Vec<Arc<super::Client>> = {
            let clients = self.clients.lock();
            clients
                .values()
                .filter(|c| !c.gone.load(Ordering::Relaxed) && c.todo.load(Ordering::Relaxed))
                .cloned()
                .collect()
        };
        if targets.is_empty() {
            return;
        }
        let ev = Event::TodoChanged { list, state };
        for c in targets {
            c.send(ServerMessage::Event(ev.clone()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use thurm_proto::{TodoItem, TodoStatus};

    #[test]
    fn store_persists_and_reloads_atomically() {
        let dir = std::env::temp_dir().join(format!("thurm-todos-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let mut store = TodoStore::load(&dir);
        let list = store
            .set(
                TodoListKey::Named("sprint".into()),
                vec![TodoGroup {
                    title: "Core".into(),
                    progress: None,
                    items: vec![TodoItem {
                        id: 0,
                        text: "Add daemon store".into(),
                        status: TodoStatus::Active,
                    }],
                }],
                None,
            )
            .unwrap()
            .unwrap();
        assert_eq!(list.rev, 1);
        assert_eq!(list.groups[0].items[0].id, 1);

        let (updated, added_id) = store
            .mutate(
                TodoListKey::Pane(42),
                TodoOp::AddItem {
                    group: Some("Ship".into()),
                    text: "Write tests".into(),
                },
            )
            .unwrap();
        assert_eq!(added_id, Some(1));
        assert_eq!(updated.groups[0].title, "Ship");

        let (path, bytes) = store.snapshot().unwrap();
        crate::persist::write_atomic(&path, &bytes).unwrap();

        let reloaded = TodoStore::load(&dir);
        assert_eq!(reloaded.list_all().len(), 2);
        assert!(reloaded.get(&TodoListKey::Named("sprint".into())).is_some());
        assert!(reloaded.get(&TodoListKey::Pane(42)).is_some());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn store_rejects_bad_names_and_empty_clears() {
        let dir = std::env::temp_dir().join(format!("thurm-todos-err-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let mut store = TodoStore::load(&dir);
        assert!(
            store
                .set(TodoListKey::Named("../escape".into()), vec![], None)
                .is_err()
        );
        let res = store
            .set(
                TodoListKey::Pane(5),
                vec![TodoGroup {
                    title: "A".into(),
                    progress: None,
                    items: vec![TodoItem {
                        id: 1,
                        text: "Do thing".into(),
                        status: TodoStatus::Pending,
                    }],
                }],
                None,
            )
            .unwrap();
        assert!(res.is_some());
        // Setting empty groups clears the list.
        let cleared = store.set(TodoListKey::Pane(5), vec![], None).unwrap();
        assert!(cleared.is_none());
        assert!(store.get(&TodoListKey::Pane(5)).is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn prune_orphan_panes_drops_dead_panes_and_keeps_live_and_named() {
        let dir = std::env::temp_dir().join(format!("thurm-todos-prune-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let mut store = TodoStore::load(&dir);
        let group = vec![TodoGroup {
            title: "Work".into(),
            progress: None,
            items: vec![TodoItem {
                id: 1,
                text: "Task".into(),
                status: TodoStatus::Pending,
            }],
        }];
        store.set(TodoListKey::Pane(1), group.clone(), None).unwrap();
        store.set(TodoListKey::Pane(2), group.clone(), None).unwrap();
        store
            .set(TodoListKey::Named("shared".into()), group, None)
            .unwrap();

        let live: std::collections::HashSet<PaneId> = [2].into_iter().collect();
        assert_eq!(store.prune_orphan_panes(&live), 1);
        assert!(store.get(&TodoListKey::Pane(1)).is_none());
        assert!(store.get(&TodoListKey::Pane(2)).is_some());
        assert!(store.get(&TodoListKey::Named("shared".into())).is_some());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
