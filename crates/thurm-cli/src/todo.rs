//! `thurm todo`: live interactive todo checklists stored in `thurmd` and rendered natively in
//! the macOS, iOS, and web apps.

use std::io::Read;
use std::process::ExitCode;

use clap::{Args, Subcommand};
use serde_json::Value;
use thurm_client::Client;
use thurm_proto::todo::parse_markdown;
use thurm_proto::{
    CAP_TODO, PaneId, Request, Response, TodoGroup, TodoItem, TodoList, TodoListKey, TodoOp,
    TodoStatus, UiCommand,
};

const ENV_TODO_LIST: &str = "THURM_TODO_LIST";

#[derive(Args)]
pub struct TodoArgs {
    /// Target a specific pane's checklist (default: current `$THURM_PANE_ID`).
    #[arg(short, long, global = true, conflicts_with = "list")]
    pub pane: Option<PaneId>,
    /// Target a shared named checklist instead of a pane's list (also `$THURM_TODO_LIST`).
    #[arg(short, long, global = true)]
    pub list: Option<String>,
    #[command(subcommand)]
    pub action: TodoCmd,
}

#[derive(Subcommand)]
pub enum TodoCmd {
    /// Replace the checklist from stdin (Markdown checklist, or JSON with `--json-input`).
    Set {
        /// Read JSON (`{"groups":[{"title":"...","items":[{"text":"...","status":"..."}]}]}`)
        /// from stdin instead of Markdown.
        #[arg(long = "json-input", alias = "from-json")]
        json_input: bool,
    },
    /// Print the checklist with `{#ID}` markers (or JSON with global `--json`).
    Get,
    /// List every non-empty checklist on this daemon.
    Lists,
    /// Clear (delete) the checklist.
    Clear,
    /// Open the todo inspector drawer in Thurm without stealing terminal focus.
    Show,
    /// Close the todo inspector drawer in Thurm.
    Hide,
    /// Toggle the todo inspector drawer in Thurm.
    Toggle,
    /// Add a new group; subsequent `add` commands append to it by default.
    Group { title: Vec<String> },
    /// Add an item (to `-g GROUP`, or the last group) and print its ID.
    Add {
        /// Group title, title prefix, or 1-based group index.
        #[arg(short, long)]
        group: Option<String>,
        text: Vec<String>,
    },
    /// Make an item active (demoting any other active item back to pending).
    Start { id: u64 },
    /// Mark items done (with no IDs, marks the currently active item done).
    Done { ids: Vec<u64> },
    /// Finish the currently active item and start the next pending item.
    Next,
    /// Mark items pending again.
    Undo { ids: Vec<u64> },
    /// Edit an item's text.
    Edit { id: u64, text: Vec<String> },
    /// Remove one or more items by ID.
    Rm { ids: Vec<u64> },
    /// Pin a group's progress ring (`0`..`100`) or restore automatic counting (`auto`).
    Progress {
        /// Group title, title prefix, or 1-based group index.
        group: String,
        /// Percentage `0`..`100`, or `auto`.
        value: String,
    },
}

pub(crate) fn parse_json_set(input: &str) -> Result<(Vec<TodoGroup>, Option<u64>), String> {
    let val: Value = serde_json::from_str(input).map_err(|e| format!("invalid JSON: {e}"))?;
    let next_id = val.get("next_id").and_then(Value::as_u64);
    let raw_groups = val
        .get("groups")
        .and_then(Value::as_array)
        .ok_or_else(|| "JSON input must contain a \"groups\" array".to_owned())?;
    let mut groups = Vec::with_capacity(raw_groups.len());
    for g in raw_groups {
        let title = g
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let progress = g
            .get("progress")
            .and_then(Value::as_f64)
            .map(|p| p as f32);
        let mut items = Vec::new();
        if let Some(arr) = g.get("items").and_then(Value::as_array) {
            for it in arr {
                let text = it
                    .get("text")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "each todo item must have a \"text\" string".to_owned())?
                    .to_owned();
                let id = it.get("id").and_then(Value::as_u64).unwrap_or(0);
                let status = it
                    .get("status")
                    .and_then(Value::as_str)
                    .map(TodoStatus::parse_loose)
                    .unwrap_or_default();
                items.push(TodoItem { id, text, status });
            }
        }
        groups.push(TodoGroup {
            title,
            progress,
            items,
        });
    }
    Ok((groups, next_id))
}

fn resolve_list_key(pane: Option<PaneId>, list: Option<&str>) -> Result<TodoListKey, String> {
    if let Some(name) = list {
        return TodoListKey::named(name);
    }
    if let Some(id) = pane {
        return Ok(TodoListKey::Pane(id));
    }
    if let Ok(env_name) = std::env::var(ENV_TODO_LIST)
        && !env_name.trim().is_empty()
    {
        return TodoListKey::named(&env_name);
    }
    let id = crate::current_pane(None).map_err(|_| {
        "no target checklist: run inside a Thurm pane or pass --pane ID / --list NAME".to_owned()
    })?;
    Ok(TodoListKey::Pane(id))
}

fn print_list(list: Option<&TodoList>, json: bool) -> Result<(), Box<dyn std::error::Error>> {
    if json {
        println!("{}", serde_json::to_string_pretty(&list)?);
    } else if let Some(l) = list {
        print!("{}", l.to_markdown(true));
    }
    Ok(())
}

pub fn run(c: &Client, args: TodoArgs, json: bool) -> crate::R {
    if !c.has_capability(CAP_TODO) {
        return Err("daemon does not support `thurm todo` (upgrade thurmd)".into());
    }
    match args.action {
        TodoCmd::Lists => {
            let Response::TodoLists(lists) = c.request(Request::TodoListAll)? else {
                return Err("unexpected daemon response".into());
            };
            if json {
                println!("{}", serde_json::to_string_pretty(&lists)?);
            } else if lists.is_empty() {
                println!("(no checklists)");
            } else {
                for l in lists {
                    let s = l.summary();
                    let active = s
                        .active_text
                        .as_deref()
                        .map(|t| format!("  [~] {t}"))
                        .unwrap_or_default();
                    println!(
                        "{:<24} {:>3}/{:<3} ({:>3}%){}",
                        l.list.storage_key(),
                        s.done,
                        s.total,
                        (s.progress * 100.0).round() as u32,
                        active
                    );
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        TodoCmd::Show | TodoCmd::Hide | TodoCmd::Toggle => {
            let open = match args.action {
                TodoCmd::Show => Some(true),
                TodoCmd::Hide => Some(false),
                TodoCmd::Toggle => None,
                _ => unreachable!(),
            };
            let explicit_list = args
                .list
                .as_deref()
                .map(TodoListKey::named)
                .transpose()
                .map_err(|e| -> Box<dyn std::error::Error> { e.into() })?
                .or_else(|| {
                    std::env::var(ENV_TODO_LIST)
                        .ok()
                        .filter(|s| !s.trim().is_empty())
                        .and_then(|s| TodoListKey::named(&s).ok())
                });
            let pane = args.pane.or_else(|| crate::current_pane(None).ok());
            c.request(Request::Ui(UiCommand::TodoInspector {
                pane,
                list: explicit_list,
                open,
            }))?;
            Ok(ExitCode::SUCCESS)
        }
        TodoCmd::Get => {
            let key = resolve_list_key(args.pane, args.list.as_deref())?;
            let Response::TodoList(list) = c.request(Request::TodoGet { list: key })? else {
                return Err("unexpected daemon response".into());
            };
            print_list(list.as_ref(), json)?;
            Ok(ExitCode::SUCCESS)
        }
        TodoCmd::Clear => {
            let key = resolve_list_key(args.pane, args.list.as_deref())?;
            c.request(Request::TodoClear { list: key })?;
            Ok(ExitCode::SUCCESS)
        }
        TodoCmd::Set { json_input } => {
            let key = resolve_list_key(args.pane, args.list.as_deref())?;
            let mut input = String::new();
            std::io::stdin().read_to_string(&mut input)?;
            let (groups, next_id) = if json_input {
                parse_json_set(&input)?
            } else {
                (parse_markdown(&input)?, None)
            };
            let Response::TodoList(updated) = c.request(Request::TodoSet {
                list: key,
                groups,
                next_id,
            })?
            else {
                return Err("unexpected daemon response".into());
            };
            print_list(updated.as_ref(), json)?;
            Ok(ExitCode::SUCCESS)
        }
        TodoCmd::Group { title } => {
            let key = resolve_list_key(args.pane, args.list.as_deref())?;
            let title = title.join(" ");
            let Response::TodoMutated { list, .. } = c.request(Request::TodoMutate {
                list: key,
                op: TodoOp::AddGroup { title },
            })?
            else {
                return Err("unexpected daemon response".into());
            };
            if json {
                print_list(Some(&list), true)?;
            }
            Ok(ExitCode::SUCCESS)
        }
        TodoCmd::Add { group, text } => {
            let key = resolve_list_key(args.pane, args.list.as_deref())?;
            let text = text.join(" ");
            let Response::TodoMutated { list, added_id } = c.request(Request::TodoMutate {
                list: key,
                op: TodoOp::AddItem { group, text },
            })?
            else {
                return Err("unexpected daemon response".into());
            };
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "id": added_id,
                        "list": list,
                    }))?
                );
            } else if let Some(id) = added_id {
                println!("{id}");
            }
            Ok(ExitCode::SUCCESS)
        }
        TodoCmd::Start { id } => {
            let key = resolve_list_key(args.pane, args.list.as_deref())?;
            let Response::TodoMutated { list, .. } = c.request(Request::TodoMutate {
                list: key,
                op: TodoOp::SetStatus {
                    ids: vec![id],
                    status: TodoStatus::Active,
                },
            })?
            else {
                return Err("unexpected daemon response".into());
            };
            if json {
                print_list(Some(&list), true)?;
            }
            Ok(ExitCode::SUCCESS)
        }
        TodoCmd::Done { ids } => {
            let key = resolve_list_key(args.pane, args.list.as_deref())?;
            let Response::TodoMutated { list, .. } = c.request(Request::TodoMutate {
                list: key,
                op: TodoOp::SetStatus {
                    ids,
                    status: TodoStatus::Done,
                },
            })?
            else {
                return Err("unexpected daemon response".into());
            };
            if json {
                print_list(Some(&list), true)?;
            }
            Ok(ExitCode::SUCCESS)
        }
        TodoCmd::Next => {
            let key = resolve_list_key(args.pane, args.list.as_deref())?;
            let Response::TodoMutated { list, .. } = c.request(Request::TodoMutate {
                list: key,
                op: TodoOp::Next,
            })?
            else {
                return Err("unexpected daemon response".into());
            };
            if json {
                print_list(Some(&list), true)?;
            }
            Ok(ExitCode::SUCCESS)
        }
        TodoCmd::Undo { ids } => {
            let key = resolve_list_key(args.pane, args.list.as_deref())?;
            let Response::TodoMutated { list, .. } = c.request(Request::TodoMutate {
                list: key,
                op: TodoOp::SetStatus {
                    ids,
                    status: TodoStatus::Pending,
                },
            })?
            else {
                return Err("unexpected daemon response".into());
            };
            if json {
                print_list(Some(&list), true)?;
            }
            Ok(ExitCode::SUCCESS)
        }
        TodoCmd::Edit { id, text } => {
            let key = resolve_list_key(args.pane, args.list.as_deref())?;
            let text = text.join(" ");
            let Response::TodoMutated { list, .. } = c.request(Request::TodoMutate {
                list: key,
                op: TodoOp::EditItem { id, text },
            })?
            else {
                return Err("unexpected daemon response".into());
            };
            if json {
                print_list(Some(&list), true)?;
            }
            Ok(ExitCode::SUCCESS)
        }
        TodoCmd::Rm { ids } => {
            let key = resolve_list_key(args.pane, args.list.as_deref())?;
            let Response::TodoMutated { list, .. } = c.request(Request::TodoMutate {
                list: key,
                op: TodoOp::RemoveItems { ids },
            })?
            else {
                return Err("unexpected daemon response".into());
            };
            if json {
                print_list(Some(&list), true)?;
            }
            Ok(ExitCode::SUCCESS)
        }
        TodoCmd::Progress { group, value } => {
            let key = resolve_list_key(args.pane, args.list.as_deref())?;
            let progress = if value.eq_ignore_ascii_case("auto") {
                None
            } else {
                let pct: f32 = value
                    .trim_end_matches('%')
                    .parse()
                    .map_err(|_| format!("invalid progress '{value}' (expected 0..100 or auto)"))?;
                if !pct.is_finite() || !(0.0..=100.0).contains(&pct) {
                    return Err(format!("progress must be between 0 and 100, got {pct}").into());
                }
                Some(pct / 100.0)
            };
            let Response::TodoMutated { list, .. } = c.request(Request::TodoMutate {
                list: key,
                op: TodoOp::SetGroupProgress { group, progress },
            })?
            else {
                return Err("unexpected daemon response".into());
            };
            if json {
                print_list(Some(&list), true)?;
            }
            Ok(ExitCode::SUCCESS)
        }
    }
}
