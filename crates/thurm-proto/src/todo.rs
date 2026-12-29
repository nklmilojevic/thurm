//! Native interactive todo checklists (`CAP_TODO`).
//!
//! Each pane gets its own checklist by default (`TodoListKey::Pane(pane_id)`), and agents or users
//! can also share named checklists (`TodoListKey::Named("name")`) across panes.

use std::fmt::Write as _;

use serde::{Deserialize, Serialize};

use crate::PaneId;

/// Maximum distinct checklists retained by a daemon.
pub const TODO_MAX_LISTS: usize = 512;
/// Maximum groups in a single checklist.
pub const TODO_MAX_GROUPS: usize = 64;
/// Maximum total items across all groups in a single checklist.
pub const TODO_MAX_ITEMS: usize = 500;
/// Maximum UTF-8 byte length of a single item's text.
pub const TODO_MAX_TEXT_BYTES: usize = 2048;
/// Maximum UTF-8 byte length of a group title.
pub const TODO_MAX_TITLE_BYTES: usize = 256;
/// Maximum UTF-8 byte length of a named checklist key.
pub const TODO_MAX_NAME_BYTES: usize = 128;

/// Identifies a checklist on a daemon: either bound to a pane (`Pane`) or shared by name (`Named`).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum TodoListKey {
    Pane(PaneId),
    Named(String),
}

impl Default for TodoListKey {
    fn default() -> Self {
        Self::Named("default".into())
    }
}

impl TodoListKey {
    /// Normalize and validate a named list key. Returns `Err` if empty or invalid.
    pub fn named(raw: &str) -> Result<Self, String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err("todo list name cannot be empty".into());
        }
        if trimmed.len() > TODO_MAX_NAME_BYTES {
            return Err(format!(
                "todo list name exceeds {TODO_MAX_NAME_BYTES} bytes"
            ));
        }
        if trimmed.chars().any(|c| c.is_control() || c == '/' || c == '\\') {
            return Err("todo list name contains disallowed characters".into());
        }
        Ok(Self::Named(trimmed.to_owned()))
    }

    pub fn validate(&self) -> Result<(), String> {
        match self {
            Self::Pane(_) => Ok(()),
            Self::Named(name) => {
                let checked = Self::named(name)?;
                if &checked != self {
                    return Err("todo list name must not have leading/trailing whitespace".into());
                }
                Ok(())
            }
        }
    }

    /// Stable string key suitable for JSON maps / UI identifiers.
    pub fn storage_key(&self) -> String {
        match self {
            Self::Pane(id) => format!("pane:{id}"),
            Self::Named(name) => format!("named:{name}"),
        }
    }

    pub fn display_label(&self) -> String {
        match self {
            Self::Pane(id) => format!("Pane {id}"),
            Self::Named(name) => name.clone(),
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum TodoStatus {
    #[default]
    Pending,
    Active,
    Done,
}

impl TodoStatus {
    /// Parse relaxed status strings (e.g. from hand-written JSON or Markdown).
    pub fn parse_loose(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "active" | "in_progress" | "in-progress" | "doing" | "working" => Self::Active,
            "done" | "completed" | "complete" | "checked" => Self::Done,
            _ => Self::Pending,
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct TodoItem {
    #[serde(default)]
    pub id: u64,
    pub text: String,
    #[serde(default)]
    pub status: TodoStatus,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct TodoGroup {
    #[serde(default)]
    pub title: String,
    /// Optional 0.0..=1.0 override for the group's progress ring (`None` = auto from items).
    #[serde(default)]
    pub progress: Option<f32>,
    #[serde(default)]
    pub items: Vec<TodoItem>,
}

impl TodoGroup {
    /// Progress fraction in `0.0..=1.0` (done = 1.0, active = 0.5, or explicit override).
    pub fn progress_fraction(&self) -> f32 {
        if let Some(p) = self.progress {
            return if p.is_finite() {
                p.clamp(0.0, 1.0)
            } else {
                0.0
            };
        }
        if self.items.is_empty() {
            return 0.0;
        }
        let mut score = 0.0_f32;
        for item in &self.items {
            match item.status {
                TodoStatus::Done => score += 1.0,
                TodoStatus::Active => score += 0.5,
                TodoStatus::Pending => {}
            }
        }
        (score / self.items.len() as f32).clamp(0.0, 1.0)
    }
}

fn default_next_id() -> u64 {
    1
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
pub struct TodoList {
    pub list: TodoListKey,
    #[serde(default)]
    pub groups: Vec<TodoGroup>,
    #[serde(default = "default_next_id")]
    pub next_id: u64,
    #[serde(default)]
    pub rev: u64,
    #[serde(default)]
    pub updated_at_ms: u64,
}

/// Compact summary for pane headers, tab sidebar rows, and mobile badges.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct TodoSummary {
    pub done: u32,
    pub active: u32,
    pub total: u32,
    pub progress: f32,
    #[serde(default)]
    pub active_text: Option<String>,
}

impl TodoList {
    pub fn new(list: TodoListKey) -> Self {
        Self {
            list,
            groups: Vec::new(),
            next_id: 1,
            rev: 0,
            updated_at_ms: 0,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.groups.is_empty()
    }

    pub fn total_items(&self) -> usize {
        self.groups.iter().map(|g| g.items.len()).sum()
    }

    pub fn summary(&self) -> TodoSummary {
        let mut done = 0u32;
        let mut active = 0u32;
        let mut total = 0u32;
        let mut active_text = None;
        for g in &self.groups {
            for item in &g.items {
                total = total.saturating_add(1);
                match item.status {
                    TodoStatus::Done => done = done.saturating_add(1),
                    TodoStatus::Active => {
                        active = active.saturating_add(1);
                        if active_text.is_none() {
                            active_text = Some(item.text.clone());
                        }
                    }
                    TodoStatus::Pending => {}
                }
            }
        }
        let progress = if total == 0 {
            if self.groups.is_empty() {
                0.0
            } else {
                let sum: f32 = self.groups.iter().map(TodoGroup::progress_fraction).sum();
                (sum / self.groups.len() as f32).clamp(0.0, 1.0)
            }
        } else {
            ((done as f32 + 0.5 * active as f32) / total as f32).clamp(0.0, 1.0)
        };
        TodoSummary {
            done,
            active,
            total,
            progress,
            active_text,
        }
    }

    /// Normalize IDs, progress overrides, and enforce bounds. Returns `Err` if bounds are exceeded.
    pub fn normalize_and_validate(&mut self) -> Result<(), String> {
        self.list.validate()?;
        if self.groups.len() > TODO_MAX_GROUPS {
            return Err(format!("too many todo groups (max {TODO_MAX_GROUPS})"));
        }
        let mut total_items = 0usize;
        let mut max_id = 0u64;
        for g in &mut self.groups {
            g.title = g.title.trim().to_owned();
            if g.title.len() > TODO_MAX_TITLE_BYTES {
                return Err(format!(
                    "todo group title exceeds {TODO_MAX_TITLE_BYTES} bytes"
                ));
            }
            if let Some(p) = g.progress {
                if !p.is_finite() {
                    return Err("todo group progress must be finite".into());
                }
                g.progress = Some(p.clamp(0.0, 1.0));
            }
            total_items = total_items.saturating_add(g.items.len());
            if total_items > TODO_MAX_ITEMS {
                return Err(format!("too many todo items (max {TODO_MAX_ITEMS})"));
            }
            for item in &mut g.items {
                item.text = item.text.trim().to_owned();
                if item.text.is_empty() {
                    return Err("todo item text cannot be empty".into());
                }
                if item.text.len() > TODO_MAX_TEXT_BYTES {
                    return Err(format!(
                        "todo item text exceeds {TODO_MAX_TEXT_BYTES} bytes"
                    ));
                }
                if item.id > max_id {
                    max_id = item.id;
                }
            }
        }
        if self.next_id <= max_id {
            self.next_id = max_id.saturating_add(1);
        }
        if self.next_id == 0 {
            self.next_id = 1;
        }
        // Assign missing or duplicate IDs deterministically.
        let mut seen = std::collections::HashSet::with_capacity(total_items);
        for g in &mut self.groups {
            for item in &mut g.items {
                if item.id == 0 || !seen.insert(item.id) {
                    while !seen.insert(self.next_id) {
                        self.next_id = self.next_id.saturating_add(1);
                    }
                    item.id = self.next_id;
                    self.next_id = self.next_id.saturating_add(1);
                }
            }
        }
        Ok(())
    }

    /// Find group index by 1-based numeric index, exact case-insensitive title, or case-insensitive prefix.
    pub fn find_group_index(&self, selector: &str) -> Option<usize> {
        let trimmed = selector.trim();
        if trimmed.is_empty() {
            return None;
        }
        if let Ok(n) = trimmed.parse::<usize>()
            && n >= 1
            && n <= self.groups.len()
        {
            return Some(n - 1);
        }
        let lower = trimmed.to_ascii_lowercase();
        if let Some(i) = self
            .groups
            .iter()
            .position(|g| g.title.to_ascii_lowercase() == lower)
        {
            return Some(i);
        }
        self.groups
            .iter()
            .position(|g| g.title.to_ascii_lowercase().starts_with(&lower))
    }

    /// Apply an atomic mutation operation to this list.
    /// Returns the newly created item ID when `op` is [`TodoOp::AddItem`].
    pub fn apply_op(&mut self, op: TodoOp) -> Result<Option<u64>, String> {
        match op {
            TodoOp::AddGroup { title } => {
                let title = title.trim().to_owned();
                if title.len() > TODO_MAX_TITLE_BYTES {
                    return Err(format!(
                        "todo group title exceeds {TODO_MAX_TITLE_BYTES} bytes"
                    ));
                }
                if self.groups.len() >= TODO_MAX_GROUPS {
                    return Err(format!("too many todo groups (max {TODO_MAX_GROUPS})"));
                }
                self.groups.push(TodoGroup {
                    title,
                    progress: None,
                    items: Vec::new(),
                });
                Ok(None)
            }
            TodoOp::AddItem { group, text } => {
                let text = text.trim().to_owned();
                if text.is_empty() {
                    return Err("todo item text cannot be empty".into());
                }
                if text.len() > TODO_MAX_TEXT_BYTES {
                    return Err(format!(
                        "todo item text exceeds {TODO_MAX_TEXT_BYTES} bytes"
                    ));
                }
                if self.total_items() >= TODO_MAX_ITEMS {
                    return Err(format!("too many todo items (max {TODO_MAX_ITEMS})"));
                }
                let gi = match group {
                    Some(ref sel) if !sel.trim().is_empty() => {
                        if let Some(idx) = self.find_group_index(sel) {
                            idx
                        } else {
                            if self.groups.len() >= TODO_MAX_GROUPS {
                                return Err(format!(
                                    "too many todo groups (max {TODO_MAX_GROUPS})"
                                ));
                            }
                            let title = sel.trim().to_owned();
                            if title.len() > TODO_MAX_TITLE_BYTES {
                                return Err(format!(
                                    "todo group title exceeds {TODO_MAX_TITLE_BYTES} bytes"
                                ));
                            }
                            self.groups.push(TodoGroup {
                                title,
                                progress: None,
                                items: Vec::new(),
                            });
                            self.groups.len() - 1
                        }
                    }
                    _ => {
                        if self.groups.is_empty() {
                            self.groups.push(TodoGroup {
                                title: String::new(),
                                progress: None,
                                items: Vec::new(),
                            });
                        }
                        self.groups.len() - 1
                    }
                };
                if self.next_id == 0 {
                    self.next_id = 1;
                }
                let id = self.next_id;
                self.next_id = self.next_id.saturating_add(1);
                self.groups[gi].items.push(TodoItem {
                    id,
                    text,
                    status: TodoStatus::Pending,
                });
                Ok(Some(id))
            }
            TodoOp::SetStatus { ids, status } => {
                if ids.is_empty() {
                    if status == TodoStatus::Done {
                        let mut changed = false;
                        for g in &mut self.groups {
                            for item in &mut g.items {
                                if item.status == TodoStatus::Active {
                                    item.status = TodoStatus::Done;
                                    changed = true;
                                }
                            }
                        }
                        if !changed {
                            return Err("no active todo item".into());
                        }
                        return Ok(None);
                    }
                    return Err("no todo item IDs provided".into());
                }
                if status == TodoStatus::Active {
                    // Only one item stays active; demote other active items back to pending.
                    let target = *ids.last().unwrap();
                    let mut found = false;
                    for g in &mut self.groups {
                        for item in &mut g.items {
                            if item.id == target {
                                item.status = TodoStatus::Active;
                                found = true;
                            } else if item.status == TodoStatus::Active {
                                item.status = TodoStatus::Pending;
                            }
                        }
                    }
                    if !found {
                        return Err(format!("todo item #{target} not found"));
                    }
                    return Ok(None);
                }
                for id in ids {
                    let mut found = false;
                    for g in &mut self.groups {
                        for item in &mut g.items {
                            if item.id == id {
                                item.status = status;
                                found = true;
                                break;
                            }
                        }
                        if found {
                            break;
                        }
                    }
                    if !found {
                        return Err(format!("todo item #{id} not found"));
                    }
                }
                Ok(None)
            }
            TodoOp::ToggleItem { id } => {
                for g in &mut self.groups {
                    for item in &mut g.items {
                        if item.id == id {
                            item.status = match item.status {
                                TodoStatus::Done => TodoStatus::Pending,
                                TodoStatus::Pending | TodoStatus::Active => TodoStatus::Done,
                            };
                            return Ok(None);
                        }
                    }
                }
                Err(format!("todo item #{id} not found"))
            }
            TodoOp::Next => {
                // Finish any active item(s), remembering the position after the last active item.
                let mut after_pos: Option<(usize, usize)> = None;
                for (gi, g) in self.groups.iter_mut().enumerate() {
                    for (ii, item) in g.items.iter_mut().enumerate() {
                        if item.status == TodoStatus::Active {
                            item.status = TodoStatus::Done;
                            after_pos = Some((gi, ii));
                        }
                    }
                }
                // Start the next pending item after the active one, wrapping around if needed.
                let mut started = false;
                if let Some((start_g, start_i)) = after_pos {
                    'outer: for (gi, g) in self.groups.iter_mut().enumerate().skip(start_g) {
                        let skip_i = if gi == start_g { start_i + 1 } else { 0 };
                        for item in g.items.iter_mut().skip(skip_i) {
                            if item.status == TodoStatus::Pending {
                                item.status = TodoStatus::Active;
                                started = true;
                                break 'outer;
                            }
                        }
                    }
                }
                if !started {
                    'wrap: for g in &mut self.groups {
                        for item in &mut g.items {
                            if item.status == TodoStatus::Pending {
                                item.status = TodoStatus::Active;
                                break 'wrap;
                            }
                        }
                    }
                }
                Ok(None)
            }
            TodoOp::EditItem { id, text } => {
                let text = text.trim().to_owned();
                if text.is_empty() {
                    return Err("todo item text cannot be empty".into());
                }
                if text.len() > TODO_MAX_TEXT_BYTES {
                    return Err(format!(
                        "todo item text exceeds {TODO_MAX_TEXT_BYTES} bytes"
                    ));
                }
                for g in &mut self.groups {
                    for item in &mut g.items {
                        if item.id == id {
                            item.text = text;
                            return Ok(None);
                        }
                    }
                }
                Err(format!("todo item #{id} not found"))
            }
            TodoOp::RemoveItems { ids } => {
                if ids.is_empty() {
                    return Err("no todo item IDs provided".into());
                }
                let set: std::collections::HashSet<u64> = ids.into_iter().collect();
                let mut removed = 0usize;
                for g in &mut self.groups {
                    let before = g.items.len();
                    g.items.retain(|it| !set.contains(&it.id));
                    removed += before - g.items.len();
                }
                if removed == 0 {
                    return Err("no matching todo items found".into());
                }
                Ok(None)
            }
            TodoOp::SetGroupProgress { group, progress } => {
                let idx = self
                    .find_group_index(&group)
                    .ok_or_else(|| format!("todo group '{group}' not found"))?;
                if let Some(p) = progress {
                    if !p.is_finite() {
                        return Err("todo group progress must be finite".into());
                    }
                    self.groups[idx].progress = Some(p.clamp(0.0, 1.0));
                } else {
                    self.groups[idx].progress = None;
                }
                Ok(None)
            }
            TodoOp::RenameGroup { group, title } => {
                let idx = self
                    .find_group_index(&group)
                    .ok_or_else(|| format!("todo group '{group}' not found"))?;
                let title = title.trim().to_owned();
                if title.len() > TODO_MAX_TITLE_BYTES {
                    return Err(format!(
                        "todo group title exceeds {TODO_MAX_TITLE_BYTES} bytes"
                    ));
                }
                self.groups[idx].title = title;
                Ok(None)
            }
            TodoOp::RemoveGroup { group } => {
                let idx = self
                    .find_group_index(&group)
                    .ok_or_else(|| format!("todo group '{group}' not found"))?;
                self.groups.remove(idx);
                Ok(None)
            }
        }
    }

    /// Format this checklist as Markdown (matching the format [`parse_markdown`] accepts).
    pub fn to_markdown(&self, with_ids: bool) -> String {
        let mut out = String::new();
        for (gi, g) in self.groups.iter().enumerate() {
            if gi > 0 {
                out.push('\n');
            }
            if !g.title.is_empty() {
                let _ = writeln!(out, "# {}", g.title);
            }
            for item in &g.items {
                let mark = match item.status {
                    TodoStatus::Pending => ' ',
                    TodoStatus::Active => '~',
                    TodoStatus::Done => 'x',
                };
                if with_ids {
                    let _ = writeln!(out, "- [{mark}] {} {{#{}}}", item.text, item.id);
                } else {
                    let _ = writeln!(out, "- [{mark}] {}", item.text);
                }
            }
        }
        out
    }
}

/// Atomic mutation operation for [`crate::Request::TodoMutate`].
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum TodoOp {
    AddGroup {
        title: String,
    },
    AddItem {
        #[serde(default)]
        group: Option<String>,
        text: String,
    },
    SetStatus {
        #[serde(default)]
        ids: Vec<u64>,
        status: TodoStatus,
    },
    ToggleItem {
        id: u64,
    },
    Next,
    EditItem {
        id: u64,
        text: String,
    },
    RemoveItems {
        ids: Vec<u64>,
    },
    SetGroupProgress {
        group: String,
        progress: Option<f32>,
    },
    RenameGroup {
        group: String,
        title: String,
    },
    RemoveGroup {
        group: String,
    },
}

/// Parse a rexpad-compatible Markdown checklist into [`TodoGroup`]s.
///
/// Missing or duplicate item IDs are assigned later by [`TodoList::normalize_and_validate`].
///
/// Format:
/// ```markdown
/// # Group title
/// - [ ] pending item
/// - [~] active item (also [>] and [/])
/// - [x] done item (also [X])
/// ```
/// Optional trailing `{#ID}` suffixes preserve existing item IDs.
pub fn parse_markdown(input: &str) -> Result<Vec<TodoGroup>, String> {
    let mut groups: Vec<TodoGroup> = Vec::new();
    for raw_line in input.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        // Group heading: `# Title` (one or more `#` followed by whitespace)
        if let Some(rest) = line.strip_prefix('#') {
            let rest = rest.trim_start_matches('#');
            if rest.starts_with(char::is_whitespace) || rest.is_empty() {
                let title = rest.trim().to_owned();
                groups.push(TodoGroup {
                    title,
                    progress: None,
                    items: Vec::new(),
                });
                continue;
            }
        }
        // Checklist item: `- [ ] text`, `* [~] text`, `+ [x] text`
        if let Some((status, body)) = parse_checklist_line(line) {
            let (text, id) = strip_trailing_id(body);
            let text = text.trim().to_owned();
            if text.is_empty() {
                continue;
            }
            if groups.is_empty() {
                groups.push(TodoGroup {
                    title: String::new(),
                    progress: None,
                    items: Vec::new(),
                });
            }
            groups.last_mut().unwrap().items.push(TodoItem {
                id: id.unwrap_or(0),
                text,
                status,
            });
            continue;
        }
        // Plain bullet without checkbox (`- text` / `* text`) treated as pending item
        if let Some(body) = line
            .strip_prefix("- ")
            .or_else(|| line.strip_prefix("* "))
            .or_else(|| line.strip_prefix("+ "))
        {
            let (text, id) = strip_trailing_id(body);
            let text = text.trim().to_owned();
            if !text.is_empty() {
                if groups.is_empty() {
                    groups.push(TodoGroup {
                        title: String::new(),
                        progress: None,
                        items: Vec::new(),
                    });
                }
                groups.last_mut().unwrap().items.push(TodoItem {
                    id: id.unwrap_or(0),
                    text,
                    status: TodoStatus::Pending,
                });
            }
        }
    }
    Ok(groups)
}

fn parse_checklist_line(line: &str) -> Option<(TodoStatus, &str)> {
    let rest = line
        .strip_prefix("- ")
        .or_else(|| line.strip_prefix("* "))
        .or_else(|| line.strip_prefix("+ "))?;
    let rest = rest.trim_start();
    let after_open = rest.strip_prefix('[')?;
    let close = after_open.find(']')?;
    let mark = after_open[..close].trim();
    let status = match mark {
        "" | " " => TodoStatus::Pending,
        "~" | ">" | "/" => TodoStatus::Active,
        "x" | "X" => TodoStatus::Done,
        _ => return None,
    };
    let body = after_open[close + 1..].trim_start();
    Some((status, body))
}

fn strip_trailing_id(s: &str) -> (&str, Option<u64>) {
    let trimmed = s.trim_end();
    if let Some(inner) = trimmed.strip_suffix('}')
        && let Some(idx) = inner.rfind("{#")
    {
        let digits = &inner[idx + 2..];
        if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())
            && let Ok(id) = digits.parse::<u64>()
        {
            return (trimmed[..idx].trim_end(), Some(id));
        }
    }
    (trimmed, None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn markdown_roundtrip_and_ids() {
        let md = "\
# Reproduce
- [x] Run failing test {#10}
- [~] Capture stack trace {#11}
- [>] Another active marker

# Fix
- [ ] Guard nil session
* [/] Slash active
+ [X] Upper done
";
        let groups = parse_markdown(md).unwrap();
        let mut list = TodoList {
            list: TodoListKey::Pane(7),
            groups,
            next_id: 1,
            rev: 0,
            updated_at_ms: 0,
        };
        list.normalize_and_validate().unwrap();
        assert_eq!(list.groups.len(), 2);
        assert_eq!(list.groups[0].title, "Reproduce");
        assert_eq!(list.groups[0].items[0].id, 10);
        assert_eq!(list.groups[0].items[0].status, TodoStatus::Done);
        assert_eq!(list.groups[0].items[1].id, 11);
        assert_eq!(list.groups[0].items[1].status, TodoStatus::Active);
        assert_eq!(list.groups[0].items[2].id, 12);
        assert_eq!(list.groups[0].items[2].status, TodoStatus::Active);
        assert_eq!(list.groups[1].items[0].id, 13);
        assert_eq!(list.groups[1].items[0].status, TodoStatus::Pending);
        assert_eq!(list.groups[1].items[1].status, TodoStatus::Active);
        assert_eq!(list.groups[1].items[2].status, TodoStatus::Done);

        let rendered = list.to_markdown(true);
        assert!(rendered.contains("- [x] Run failing test {#10}"));
        assert!(rendered.contains("- [~] Capture stack trace {#11}"));
        assert!(rendered.contains("- [ ] Guard nil session {#13}"));
    }

    #[test]
    fn ops_next_start_toggle_and_progress() {
        let mut list = TodoList::new(TodoListKey::Pane(1));
        list.apply_op(TodoOp::AddGroup {
            title: "Build".into(),
        })
        .unwrap();
        let id1 = list
            .apply_op(TodoOp::AddItem {
                group: None,
                text: "Step 1".into(),
            })
            .unwrap()
            .unwrap();
        let id2 = list
            .apply_op(TodoOp::AddItem {
                group: Some("bui".into()),
                text: "Step 2".into(),
            })
            .unwrap()
            .unwrap();
        assert_eq!((id1, id2), (1, 2));

        list.apply_op(TodoOp::SetStatus {
            ids: vec![1],
            status: TodoStatus::Active,
        })
        .unwrap();
        assert_eq!(list.summary().progress, 0.25);

        // Next finishes 1 and starts 2.
        list.apply_op(TodoOp::Next).unwrap();
        assert_eq!(list.groups[0].items[0].status, TodoStatus::Done);
        assert_eq!(list.groups[0].items[1].status, TodoStatus::Active);
        assert_eq!(list.summary().progress, 0.75);

        // Toggle 2 -> Done, then back to Pending.
        list.apply_op(TodoOp::ToggleItem { id: 2 }).unwrap();
        assert_eq!(list.groups[0].items[1].status, TodoStatus::Done);
        assert_eq!(list.summary().progress, 1.0);
        list.apply_op(TodoOp::ToggleItem { id: 2 }).unwrap();
        assert_eq!(list.groups[0].items[1].status, TodoStatus::Pending);

        // Progress override
        list.apply_op(TodoOp::SetGroupProgress {
            group: "1".into(),
            progress: Some(0.8),
        })
        .unwrap();
        assert!((list.groups[0].progress_fraction() - 0.8).abs() < 1e-6);
    }

    #[test]
    fn validates_name_and_bounds() {
        assert!(TodoListKey::named("").is_err());
        assert!(TodoListKey::named("a/b").is_err());
        assert!(TodoListKey::named("a\nb").is_err());
        assert!(TodoListKey::named("auth-refactor").is_ok());

        let mut list = TodoList::new(TodoListKey::Pane(1));
        for i in 0..TODO_MAX_GROUPS {
            list.groups.push(TodoGroup {
                title: format!("g{i}"),
                progress: None,
                items: Vec::new(),
            });
        }
        assert!(
            list.apply_op(TodoOp::AddGroup {
                title: "overflow".into()
            })
            .is_err()
        );
    }
}
