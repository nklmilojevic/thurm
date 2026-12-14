//! `thurm task` — unified local + remote worktree task orchestrator, compare arena, and
//! cross-agent handoff CLI.

use std::io::Read;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::{Duration, Instant};

use clap::{Args, Subcommand, ValueEnum};
use thurm_client::{Client, ClientError};
use thurm_config::Config;
use thurm_config::project::TaskBackend;
use thurm_proto::{
    AgentPromptOutcome, CAP_AGENT_HISTORY, CAP_AGENT_STREAM, CAP_GIT_DIFF, CAP_GIT_DIFF_SCOPES,
    CAP_TODO, CreatePane, GitDiff, GitDiffFile, GitDiffScope, GitFileStatus, PaneId, Request,
    Response, SplitDir, TodoListKey, UiCommand,
};
use thurm_remote::handoff::{self, Host, SshHost};
use thurm_remote::handoff_bundle::{self, HandoffBundleInput, HandoffMode};
use thurm_remote::task::{
    self, CleanupTaskOptions, CreateTaskOptions, MergeStrategy, MergeTaskOptions, TaskBackendKind,
    TaskDiffResult, TaskRecord, TaskStores,
};

const PROMPT_READY_POLL_INTERVAL: Duration = Duration::from_millis(200);
const PROMPT_READY_TIMEOUT: Duration = Duration::from_secs(30);
const DEFAULT_PROMPT_WAIT_TIMEOUT_MS: u64 = 300_000;

#[derive(Subcommand)]
pub enum TaskCmd {
    /// Create a new task worktree, open its pane, and optionally prompt an agent.
    New(NewArgs),
    /// Launch 2–3 agent presets in parallel worktrees with equalized split panes.
    Compare(CompareArgs),
    /// List active and merged tasks.
    #[command(alias = "ls")]
    List,
    /// Show commits and unified diff for a task worktree against its base.
    Diff(DiffArgs),
    /// Merge a task branch back into the main repository.
    Merge(MergeArgs),
    /// Clean up a task worktree (and merged branch, or unmerged with --force).
    Cleanup(CleanupArgs),
    /// Hand off an active pane's transcript, todos, and scoped diff to another agent.
    Handoff(HandoffArgs),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, ValueEnum)]
pub enum BackendArg {
    #[default]
    Auto,
    Cow,
    GitWorktree,
    JjWorkspace,
}

impl From<BackendArg> for TaskBackend {
    fn from(b: BackendArg) -> Self {
        match b {
            BackendArg::Auto => TaskBackend::Auto,
            BackendArg::Cow => TaskBackend::Cow,
            BackendArg::GitWorktree => TaskBackend::GitWorktree,
            BackendArg::JjWorkspace => TaskBackend::JjWorkspace,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, ValueEnum)]
pub enum StrategyArg {
    #[default]
    Merge,
    Squash,
    FfOnly,
}

impl From<StrategyArg> for MergeStrategy {
    fn from(s: StrategyArg) -> Self {
        match s {
            StrategyArg::Merge => MergeStrategy::Merge,
            StrategyArg::Squash => MergeStrategy::Squash,
            StrategyArg::FfOnly => MergeStrategy::FfOnly,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, ValueEnum)]
pub enum HandoffModeArg {
    Review,
    #[default]
    Continue,
}

impl From<HandoffModeArg> for HandoffMode {
    fn from(m: HandoffModeArg) -> Self {
        match m {
            HandoffModeArg::Review => HandoffMode::Review,
            HandoffModeArg::Continue => HandoffMode::Continue,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, ValueEnum)]
pub enum HandoffScopeArg {
    #[default]
    Working,
    Staged,
    Unstaged,
}

impl From<HandoffScopeArg> for GitDiffScope {
    fn from(s: HandoffScopeArg) -> Self {
        match s {
            HandoffScopeArg::Working => GitDiffScope::Working,
            HandoffScopeArg::Staged => GitDiffScope::Staged,
            HandoffScopeArg::Unstaged => GitDiffScope::Unstaged,
        }
    }
}

#[derive(Args)]
pub struct NewArgs {
    /// Agent preset to start in the new pane (default: user shell).
    #[arg(long)]
    pub preset: Option<String>,
    /// Branch name (`agent/NAME`, default: generated slug).
    #[arg(long)]
    pub branch: Option<String>,
    /// Base commit/branch reference (default: current HEAD + WIP snapshot).
    #[arg(long, value_name = "REF")]
    pub base: Option<String>,
    /// Local worktree backend.
    #[arg(long, value_enum, default_value = "auto")]
    pub backend: BackendArg,
    /// Repository path (default: current directory).
    #[arg(long, value_name = "DIR")]
    pub path: Option<PathBuf>,
    /// Prompt text to send once the agent is ready (use `-` for stdin).
    #[arg(long, value_name = "TEXT")]
    pub prompt: Option<String>,
    /// Wait for the submitted prompt turn to finish.
    #[arg(long, requires = "prompt")]
    pub wait: bool,
    /// Trust `.thurm.toml` setup/teardown commands for this repository.
    #[arg(long)]
    pub trust: bool,
    /// Skip `.thurm.toml` setup commands without recording trust.
    #[arg(long, conflicts_with = "trust")]
    pub no_setup: bool,
    /// Leave focus and the selected tab where they are.
    #[arg(long)]
    pub background: bool,
}

#[derive(Args)]
pub struct CompareArgs {
    /// Comma-separated list of 2–3 agent presets (e.g. `claude,codex`).
    #[arg(long, value_delimiter = ',', required = true, value_name = "P1,P2[,P3]")]
    pub presets: Vec<String>,
    /// Base commit/branch reference (default: current HEAD + WIP snapshot).
    #[arg(long, value_name = "REF")]
    pub base: Option<String>,
    /// Repository path (default: current directory).
    #[arg(long, value_name = "DIR")]
    pub path: Option<PathBuf>,
    /// Local worktree backend.
    #[arg(long, value_enum, default_value = "auto")]
    pub backend: BackendArg,
    /// Prompt text to send to every candidate once ready (use `-` for stdin).
    #[arg(long, value_name = "TEXT")]
    pub prompt: Option<String>,
    /// Trust `.thurm.toml` setup/teardown commands for this repository.
    #[arg(long)]
    pub trust: bool,
    /// Skip `.thurm.toml` setup commands without recording trust.
    #[arg(long, conflicts_with = "trust")]
    pub no_setup: bool,
    /// Leave focus and the selected tab where they are.
    #[arg(long)]
    pub background: bool,
}

#[derive(Args)]
pub struct DiffArgs {
    /// Task ID (see `thurm task list`).
    pub id: String,
    /// Show file summary without patch hunks.
    #[arg(long)]
    pub stat: bool,
}

#[derive(Args)]
pub struct MergeArgs {
    /// Task ID (see `thurm task list`).
    pub id: String,
    /// Merge strategy.
    #[arg(long, value_enum, default_value = "merge")]
    pub strategy: StrategyArg,
    /// Target branch in main repo (default: current checked-out branch).
    #[arg(long, value_name = "BRANCH")]
    pub into: Option<String>,
    /// Merge even if the task worktree has uncommitted changes.
    #[arg(long)]
    pub force: bool,
    /// Clean up the task worktree after a successful merge.
    #[arg(long)]
    pub cleanup: bool,
}

#[derive(Args)]
pub struct CleanupArgs {
    /// Task ID (see `thurm task list`).
    pub id: String,
    /// Remove even if there are uncommitted or unmerged changes, or untrusted teardown.
    #[arg(long)]
    pub force: bool,
    /// Skip running `.thurm.toml` teardown commands.
    #[arg(long)]
    pub no_teardown: bool,
}

#[derive(Args)]
pub struct HandoffArgs {
    /// Target agent preset to launch.
    #[arg(long, value_name = "PRESET")]
    pub to: String,
    /// Source pane ID (defaults to `$THURM_PANE_ID`, required with `--remote`).
    #[arg(long, value_name = "ID")]
    pub from_pane: Option<PaneId>,
    /// Handoff directive mode.
    #[arg(long, value_enum, default_value = "continue")]
    pub mode: HandoffModeArg,
    /// Review the transcript on the controlling terminal. Fetch older items on supported hosts.
    #[arg(long)]
    pub review_history: bool,
    /// Additional instruction included in the handoff bundle.
    #[arg(long, value_name = "TEXT")]
    pub instruction: Option<String>,
    /// Create a new task worktree for the target agent instead of sharing the source directory.
    #[arg(long)]
    pub new_worktree: bool,
    /// Diff scope to include in the handoff bundle.
    #[arg(long, value_enum, default_value = "working")]
    pub scope: HandoffScopeArg,
    /// Split direction from `--from-pane` (opens a new tab when omitted).
    #[arg(long, value_enum)]
    pub split: Option<crate::Dir>,
    /// Local worktree backend (used with `--new-worktree`).
    #[arg(long, value_enum, default_value = "auto", requires = "new_worktree")]
    pub backend: BackendArg,
    /// Trust `.thurm.toml` setup/teardown commands (used with `--new-worktree`).
    #[arg(long, requires = "new_worktree")]
    pub trust: bool,
    /// Skip `.thurm.toml` setup commands (used with `--new-worktree`).
    #[arg(long, conflicts_with = "trust", requires = "new_worktree")]
    pub no_setup: bool,
    /// Leave focus and the selected tab where they are.
    #[arg(long)]
    pub background: bool,
}

struct RemoteHostEndpoint {
    ssh_host: SshHost,
    _wg_bridge: Option<thurm_remote::wireguard::WgTcpBridge>,
}

fn remote_host_for(name: &str) -> Result<RemoteHostEndpoint, Box<dyn std::error::Error>> {
    let cfg = Config::load()?;
    let ep = thurm_remote::wireguard::ssh_endpoint_for_config(&cfg, name)?;
    Ok(RemoteHostEndpoint {
        ssh_host: SshHost {
            name: ep.remote.name,
            ssh: ep.ssh,
        },
        _wg_bridge: ep._wg_bridge,
    })
}

fn connect_for_task(remote: Option<&str>) -> Result<Arc<Client>, Box<dyn std::error::Error>> {
    match remote {
        Some(name) => crate::remote::connect_remote(name),
        None => Ok(crate::connect(true)?),
    }
}

fn read_prompt_value(raw: Option<String>) -> Result<Option<String>, Box<dyn std::error::Error>> {
    let Some(val) = raw else {
        return Ok(None);
    };
    let text = if val == "-" {
        let mut buf = String::new();
        std::io::stdin().read_to_string(&mut buf)?;
        buf
    } else {
        val
    };
    if text.trim().is_empty() {
        return Err("prompt cannot be empty".into());
    }
    Ok(Some(text))
}

fn is_fatal_prompt_error(msg: &str) -> bool {
    msg == "the agent needs input; answer its request first"
        || msg == "the pane has an input request; answer its request first"
        || msg == "the pane has an input request; answer it first"
        || msg == "an agent prompt is already pending"
        || msg.contains("needs input")
        || msg.contains("input request")
        || msg.contains("already pending")
        || msg.starts_with("prompt must contain")
        || msg.starts_with("prompt timeout must be")
}

fn is_transient_prompt_startup_error(msg: &str) -> bool {
    msg == "pane is not ready for an agent prompt"
        || msg == "cannot identify the foreground process"
        || msg == "the foreground process is a shell, not an agent"
        || msg == "cannot identify the foreground process start time"
        || msg == "no agent is running in this pane"
        || msg == "the agent must enable bracketed paste for a multiline prompt"
        || msg == "the agent is working"
}

/// Polls `Request::AgentPrompt` with 200ms backoff up to `ready_timeout` (default 30s).
///
/// Never trusts `WaitCondition::AgentFree` (which returns immediately before the agent launches
/// while `agent == None && at_prompt`). Retries transient startup errors while failing fast on
/// fatal pending/input-request errors.
pub fn submit_prompt_when_ready(
    client: &Client,
    pane: PaneId,
    prompt: &str,
    wait: bool,
    ready_timeout: Duration,
    wait_timeout_ms: u64,
) -> Result<AgentPromptOutcome, String> {
    let deadline = Instant::now() + ready_timeout;
    let timeout_ms = wait_timeout_ms.clamp(1, 86_400_000);
    loop {
        match client.request(Request::AgentPrompt {
            pane,
            text: prompt.to_owned(),
            wait,
            timeout_ms,
        }) {
            Ok(Response::AgentPrompt(outcome)) => return Ok(outcome),
            Ok(other) => return Err(format!("unexpected response {other:?}")),
            Err(ClientError::Daemon(msg)) => {
                if is_fatal_prompt_error(&msg) {
                    return Err(msg);
                }
                if is_transient_prompt_startup_error(&msg) {
                    if Instant::now() >= deadline {
                        return Err(format!(
                            "timed out waiting for agent in pane {pane} to become ready: {msg}"
                        ));
                    }
                    std::thread::sleep(PROMPT_READY_POLL_INTERVAL);
                    continue;
                }
                return Err(msg);
            }
            Err(e) => return Err(e.to_string()),
        }
    }
}

fn send_ui_tolerating_no_window(c: &Client, cmd: UiCommand) -> Result<(), String> {
    match c.request(Request::Ui(cmd)) {
        Ok(_) => Ok(()),
        Err(ClientError::Daemon(e)) if e == thurm_proto::LAYOUT_NO_WINDOW => {
            eprintln!("thurm: pane created but not shown: {e}");
            Ok(())
        }
        Err(ClientError::Daemon(e)) => Err(e),
        Err(e) => Err(e.to_string()),
    }
}

fn open_pane_in_tab(
    c: &Client,
    pane: PaneId,
    target: Option<PaneId>,
    background: bool,
) {
    let cmd = UiCommand::Open {
        pane,
        split: None,
        target,
        new_window: false,
        percent: None,
        background,
    };
    match c.request(Request::Ui(cmd)) {
        Ok(_) => {}
        Err(ClientError::Daemon(e)) if e == thurm_proto::LAYOUT_NO_WINDOW => {
            eprintln!("thurm: pane created but not shown: {e}");
        }
        Err(e) => {
            eprintln!("thurm: {e}; opening tab directly");
            let _ = send_ui_tolerating_no_window(
                c,
                UiCommand::NewTab {
                    pane,
                    new_window: false,
                },
            );
        }
    }
}

fn create_task_pane(
    c: &Client,
    worktree: &str,
    preset: Option<String>,
    inherit_cwd_from: Option<PaneId>,
    task_id: Option<&str>,
) -> Result<PaneId, Box<dyn std::error::Error>> {
    let req = CreatePane {
        command: None,
        cwd: Some(worktree.to_owned()),
        env: Vec::new(),
        size: crate::pane_size_default(),
        agent_preset: preset,
        inherit_cwd_from,
        hold: false,
        fork_from: None,
    };
    match c.request(Request::CreatePane(req)) {
        Ok(Response::PaneCreated { pane }) => Ok(pane),
        Ok(other) => Err(match task_id {
            Some(id) => format!(
                "unexpected response {other:?} (task {id} kept; clean up with `thurm task cleanup {id}`)"
            )
            .into(),
            None => format!("unexpected response {other:?}").into(),
        }),
        Err(e) => Err(match task_id {
            Some(id) => format!(
                "creating pane: {e} (task {id} kept; clean up with `thurm task cleanup {id}`)"
            )
            .into(),
            None => format!("creating pane: {e}").into(),
        }),
    }
}

fn resolve_repo_path(path: Option<PathBuf>) -> Result<PathBuf, Box<dyn std::error::Error>> {
    match path {
        Some(p) => Ok(p),
        None => Ok(std::env::current_dir()?),
    }
}

fn backend_label(b: TaskBackendKind) -> &'static str {
    match b {
        TaskBackendKind::ApfsCow => "cow",
        TaskBackendKind::GitWorktree => "git-worktree",
        TaskBackendKind::JjWorkspace => "jj-workspace",
        TaskBackendKind::RemoteHandoff => "remote",
    }
}

fn status_label(s: task::TaskStatus) -> &'static str {
    match s {
        task::TaskStatus::Active => "active",
        task::TaskStatus::Completed => "completed",
        task::TaskStatus::Merged => "merged",
        task::TaskStatus::Failed => "failed",
    }
}

fn generate_compare_group() -> String {
    let seed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(1)
        ^ ((std::process::id() as u64) << 32)
        ^ task::next_seq();
    let slug = handoff::pick_slug(&[], seed);
    format!("arena-{slug}")
}

pub fn run(action: TaskCmd, json: bool, remote: Option<&str>) -> crate::R {
    let stores = TaskStores::default();
    match action {
        TaskCmd::New(args) => run_new(args, json, remote, &stores),
        TaskCmd::Compare(args) => run_compare(args, json, remote, &stores),
        TaskCmd::List => run_list(json, &stores),
        TaskCmd::Diff(args) => run_diff(args, json, &stores),
        TaskCmd::Merge(args) => run_merge(args, json, &stores),
        TaskCmd::Cleanup(args) => run_cleanup(args, json, &stores),
        TaskCmd::Handoff(args) => run_handoff(args, json, remote, &stores),
    }
}

fn check_trust_before_connect(
    path: &std::path::Path,
    trust: bool,
    no_setup: bool,
    stores: &TaskStores,
) -> Result<(), String> {
    if trust || no_setup {
        return Ok(());
    }
    let info = task::trust_project(path, stores)?;
    if info.has_config && (!info.setup.is_empty() || !info.teardown.is_empty()) && !info.trusted {
        return Err(format!(
            ".thurm.toml in {} defines setup/teardown commands that are not trusted yet; pass --trust or --no-setup",
            path.display()
        ));
    }
    Ok(())
}

fn run_new(
    args: NewArgs,
    json: bool,
    remote: Option<&str>,
    stores: &TaskStores,
) -> crate::R {
    let prompt = read_prompt_value(args.prompt)?;
    if let Some(ref b) = args.branch {
        handoff::validate_branch(b)?;
    }
    if let Some(ref b) = args.base {
        thurm_config::project::validate_base_ref(b)?;
    }
    let path = resolve_repo_path(args.path)?;
    check_trust_before_connect(&path, args.trust, args.no_setup, stores)?;
    let ep = remote.map(remote_host_for).transpose()?;
    let client = connect_for_task(remote)?;

    let opts = CreateTaskOptions {
        path,
        host: remote.map(str::to_owned),
        branch: args.branch,
        base: args.base,
        backend: args.backend.into(),
        preset: args.preset.clone(),
        prompt: prompt.clone(),
        compare_group: None,
        trust: args.trust,
        no_setup: args.no_setup,
    };
    let mut record = task::create_task(
        &opts,
        ep.as_ref().map(|e| &e.ssh_host as &dyn Host),
        stores,
    )?;

    let pane = create_task_pane(
        &client,
        &record.worktree,
        args.preset,
        (!crate::remote_mode())
            .then(|| crate::current_pane(None).ok())
            .flatten(),
        Some(&record.id),
    )?;
    record = task::set_task_pane(&record.id, Some(pane), stores)?;

    let target = (!crate::remote_mode())
        .then(|| crate::current_pane(None).ok())
        .flatten();
    open_pane_in_tab(&client, pane, target, args.background);

    let prompt_outcome = if let Some(ref text) = prompt {
        Some(submit_prompt_when_ready(
            &client,
            pane,
            text,
            args.wait,
            PROMPT_READY_TIMEOUT,
            DEFAULT_PROMPT_WAIT_TIMEOUT_MS,
        )?)
    } else {
        None
    };

    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "task": record,
                "pane": pane,
                "prompt_outcome": prompt_outcome.map(|o| format!("{o:?}")),
            }))?
        );
    } else {
        println!(
            "Created task {} (pane {pane}, {}, branch {})",
            record.id,
            backend_label(record.backend),
            record.branch
        );
        println!("Worktree: {}", record.worktree);
        if let Some(outcome) = prompt_outcome {
            println!("Prompt: {outcome:?}");
        }
    }

    Ok(match prompt_outcome {
        Some(AgentPromptOutcome::NeedsInput) => ExitCode::from(3),
        Some(AgentPromptOutcome::Timeout) => ExitCode::from(124),
        Some(AgentPromptOutcome::Exited) => ExitCode::from(2),
        _ => ExitCode::SUCCESS,
    })
}

fn run_compare(
    args: CompareArgs,
    json: bool,
    remote: Option<&str>,
    stores: &TaskStores,
) -> crate::R {
    let presets: Vec<String> = args
        .presets
        .into_iter()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .collect();
    if !(2..=3).contains(&presets.len()) {
        return Err("`thurm task compare` requires 2 or 3 presets (e.g. `--presets claude,codex`)".into());
    }

    let prompt = read_prompt_value(args.prompt)?;
    if let Some(ref b) = args.base {
        thurm_config::project::validate_base_ref(b)?;
    }
    let path = resolve_repo_path(args.path)?;
    check_trust_before_connect(&path, args.trust, args.no_setup, stores)?;
    let ep = remote.map(remote_host_for).transpose()?;
    let client = connect_for_task(remote)?;

    let group = generate_compare_group();
    let mut records: Vec<TaskRecord> = Vec::with_capacity(presets.len());

    for preset in &presets {
        let opts = CreateTaskOptions {
            path: path.clone(),
            host: remote.map(str::to_owned),
            branch: None,
            base: args.base.clone(),
            backend: args.backend.into(),
            preset: Some(preset.clone()),
            prompt: prompt.clone(),
            compare_group: Some(group.clone()),
            trust: args.trust,
            no_setup: args.no_setup,
        };
        match task::create_task(
            &opts,
            ep.as_ref().map(|e| &e.ssh_host as &dyn Host),
            stores,
        ) {
            Ok(rec) => records.push(rec),
            Err(e) => {
                for created in &records {
                    let _ = task::cleanup_task(
                        &created.id,
                        &CleanupTaskOptions {
                            force: true,
                            run_teardown: false,
                            defer_on_offline: false,
                        },
                        ep.as_ref().map(|x| &x.ssh_host as &dyn Host),
                        stores,
                    );
                }
                return Err(e.into());
            }
        }
    }

    let mut panes: Vec<PaneId> = Vec::with_capacity(records.len());
    for rec in &mut records {
        let pane = create_task_pane(
            &client,
            &rec.worktree,
            rec.preset.clone(),
            None,
            Some(&rec.id),
        )?;
        *rec = task::set_task_pane(&rec.id, Some(pane), stores)?;
        panes.push(pane);
    }

    let pane0 = panes[0];
    let target = (!crate::remote_mode())
        .then(|| crate::current_pane(None).ok())
        .flatten();
    open_pane_in_tab(&client, pane0, target, args.background);

    let mut prev_pane = pane0;
    for &pane_i in &panes[1..] {
        if let Err(e) = send_ui_tolerating_no_window(
            &client,
            UiCommand::Split {
                target: Some(prev_pane),
                pane: pane_i,
                dir: SplitDir::Right,
            },
        ) {
            eprintln!("thurm: pane {pane_i} created but not split: {e}");
        }
        prev_pane = pane_i;
    }
    if panes.len() > 1
        && let Err(e) = send_ui_tolerating_no_window(&client, UiCommand::Equalize { pane: pane0 })
    {
        eprintln!("thurm: could not equalize compare splits: {e}");
    }

    let mut prompt_results: Vec<Option<String>> = Vec::with_capacity(panes.len());
    if let Some(ref text) = prompt {
        let results: Vec<Result<AgentPromptOutcome, String>> = std::thread::scope(|s| {
            let handles: Vec<_> = panes
                .iter()
                .map(|&pane| {
                    let c = Arc::clone(&client);
                    s.spawn(move || {
                        submit_prompt_when_ready(
                            &c,
                            pane,
                            text,
                            false,
                            PROMPT_READY_TIMEOUT,
                            DEFAULT_PROMPT_WAIT_TIMEOUT_MS,
                        )
                    })
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });
        let mut first_err: Option<String> = None;
        for res in results {
            match res {
                Ok(outcome) => prompt_results.push(Some(format!("{outcome:?}"))),
                Err(e) => {
                    if first_err.is_none() {
                        first_err = Some(e.clone());
                    }
                    prompt_results.push(Some(format!("error: {e}")));
                }
            }
        }
        if let Some(err) = first_err {
            return Err(format!("compare group {group} created, but prompt failed: {err}").into());
        }
    } else {
        prompt_results.resize(panes.len(), None);
    }

    if json {
        let candidates: Vec<_> = records
            .iter()
            .zip(panes.iter())
            .zip(prompt_results.iter())
            .map(|((rec, pane), outcome)| {
                serde_json::json!({
                    "task": rec,
                    "pane": pane,
                    "prompt_outcome": outcome,
                })
            })
            .collect();
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "compare_group": group,
                "candidates": candidates,
            }))?
        );
    } else {
        println!("Started compare arena {group} ({} candidates):", records.len());
        for (rec, pane) in records.iter().zip(panes.iter()) {
            println!(
                "  {}  pane {}  {}  {}",
                rec.preset.as_deref().unwrap_or("-"),
                pane,
                rec.id,
                rec.worktree
            );
        }
    }

    Ok(ExitCode::SUCCESS)
}

fn run_list(json: bool, stores: &TaskStores) -> crate::R {
    let tasks = task::list_tasks(stores);
    if json {
        println!("{}", serde_json::to_string_pretty(&tasks)?);
        return Ok(ExitCode::SUCCESS);
    }
    if tasks.is_empty() {
        println!("no tasks");
        return Ok(ExitCode::SUCCESS);
    }
    println!(
        "{:<36} {:<10} {:<12} {:<10} {:<6} {:<20} WORKTREE",
        "ID", "HOST", "BACKEND", "STATUS", "PANE", "BRANCH"
    );
    for t in tasks {
        let pane = t
            .pane
            .map(|p| p.to_string())
            .unwrap_or_else(|| "-".into());
        println!(
            "{:<36} {:<10} {:<12} {:<10} {:<6} {:<20} {}",
            t.id,
            t.host,
            backend_label(t.backend),
            status_label(t.status),
            pane,
            t.branch,
            t.worktree
        );
    }
    Ok(ExitCode::SUCCESS)
}

fn task_remote_endpoint(
    id: &str,
    stores: &TaskStores,
) -> Result<Option<RemoteHostEndpoint>, Box<dyn std::error::Error>> {
    let Some(t) = stores.tasks.get(id) else {
        return Ok(None);
    };
    if t.backend == TaskBackendKind::RemoteHandoff {
        Ok(Some(remote_host_for(&t.host)?))
    } else {
        Ok(None)
    }
}

fn status_badge(status: GitFileStatus) -> &'static str {
    match status {
        GitFileStatus::Modified => "M",
        GitFileStatus::Added => "A",
        GitFileStatus::Deleted => "D",
        GitFileStatus::Renamed => "R",
        GitFileStatus::Untracked => "?",
        GitFileStatus::Unmerged => "U",
        GitFileStatus::Copied => "C",
        GitFileStatus::TypeChanged => "T",
        GitFileStatus::Other => "·",
    }
}

fn format_file_path(file: &GitDiffFile) -> String {
    match file.old_path.as_deref() {
        Some(old) if !old.is_empty() && old != file.path => format!("{old} -> {}", file.path),
        _ => file.path.clone(),
    }
}

fn format_task_diff_human(res: &TaskDiffResult, stat_only: bool) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    let diff: &GitDiff = &res.diff;
    let total_added: u64 = diff.files.iter().map(|f| u64::from(f.added)).sum();
    let total_removed: u64 = diff.files.iter().map(|f| u64::from(f.removed)).sum();
    let _ = writeln!(
        out,
        "{} ({}, {}, {} commit(s) ahead, dirty={}) · {} file(s) (+{total_added} -{total_removed})",
        res.task.id,
        res.task.branch,
        backend_label(res.task.backend),
        res.ahead,
        res.dirty,
        diff.files.len()
    );
    for c in &res.commits {
        let _ = writeln!(out, "  {}  {}  ({})", c.short_oid, c.summary, c.author);
    }
    if diff.files.is_empty() {
        let _ = writeln!(out, "No file changes.");
        return out;
    }
    for file in &diff.files {
        let badge = status_badge(file.status);
        let path = format_file_path(file);
        let stats = if file.binary {
            "BIN".to_owned()
        } else {
            format!("+{} -{}", file.added, file.removed)
        };
        let _ = writeln!(out, "{badge} {path}  {stats}");
        if stat_only || file.binary || file.patch.is_empty() {
            continue;
        }
        for line in file.patch.lines() {
            let _ = writeln!(out, "{line}");
        }
    }
    out
}

fn run_diff(args: DiffArgs, json: bool, stores: &TaskStores) -> crate::R {
    let ep = task_remote_endpoint(&args.id, stores)?;
    let res = task::diff_task(
        &args.id,
        ep.as_ref().map(|e| &e.ssh_host as &dyn Host),
        stores,
    )?;
    if json {
        println!("{}", serde_json::to_string_pretty(&res)?);
    } else {
        print!("{}", format_task_diff_human(&res, args.stat));
    }
    Ok(ExitCode::SUCCESS)
}

fn run_merge(args: MergeArgs, json: bool, stores: &TaskStores) -> crate::R {
    let ep = task_remote_endpoint(&args.id, stores)?;
    let host_ref = ep.as_ref().map(|e| &e.ssh_host as &dyn Host);
    let strategy: MergeStrategy = args.strategy.into();
    let outcome = task::merge_task(
        &args.id,
        &MergeTaskOptions {
            strategy,
            target_branch: args.into,
            force: args.force,
        },
        host_ref,
        stores,
    )?;
    let cleanup = if args.cleanup && outcome.merged {
        let cleanup_opts = CleanupTaskOptions {
            force: false,
            run_teardown: true,
            defer_on_offline: false,
        };
        Some(task::cleanup_task(&args.id, &cleanup_opts, host_ref, stores)?)
    } else {
        None
    };

    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "merge": outcome,
                "cleanup": cleanup,
            }))?
        );
    } else {
        println!("{}", outcome.message);
        if let Some(ref c) = cleanup {
            println!("{}", c.message);
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn run_cleanup(args: CleanupArgs, json: bool, stores: &TaskStores) -> crate::R {
    let ep = task_remote_endpoint(&args.id, stores)?;
    let outcome = task::cleanup_task(
        &args.id,
        &CleanupTaskOptions {
            force: args.force,
            run_teardown: !args.no_teardown,
            defer_on_offline: false,
        },
        ep.as_ref().map(|e| &e.ssh_host as &dyn Host),
        stores,
    )?;
    if json {
        println!("{}", serde_json::to_string_pretty(&outcome)?);
    } else {
        println!("{}", outcome.message);
    }
    Ok(ExitCode::SUCCESS)
}

/// Read contiguous pages from one transcript. A retained suffix alone cannot
/// establish which prompt started the conversation.
fn handoff_history(
    pane: PaneId,
    review_history: bool,
    mut page: impl FnMut(
        Option<u64>,
        Duration,
    ) -> Option<(Option<u64>, thurm_proto::AgentStreamSnapshot)>,
) -> (Option<String>, Vec<thurm_proto::AgentItem>, bool) {
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut remaining = 2 * 1024 * 1024usize;
    let mut before: Option<u64> = None;
    let mut session = None;
    let mut generation = None;
    let mut agent = None;
    let mut items = Vec::new();
    let mut complete = false;
    let page_limit = if review_history { 16 } else { 1 };
    'pages: for _ in 0..page_limit {
        let Some(timeout) = deadline.checked_duration_since(Instant::now()) else {
            break;
        };
        let Some((token, mut snap)) = page(before, timeout) else {
            break;
        };
        if !snap.supported || snap.pane != pane || snap.items.is_empty() {
            break;
        }
        if before.is_none() {
            generation = token;
            session = snap.session_id;
            agent = snap.agent_kind;
        } else {
            if generation != token
                || session != snap.session_id
                || agent != snap.agent_kind
                || snap.items.len() < 2
                || snap.items.last() != items.last()
            {
                break;
            }
            snap.items.pop();
        }
        let mut expected = before.map_or(snap.total_items, |seq| seq - 2);
        for item in snap.items.into_iter().rev().take(40) {
            if item.seq == 0 || item.seq != expected || Instant::now() >= deadline {
                break 'pages;
            }
            let Ok(bytes) = serde_json::to_vec(&item) else {
                break 'pages;
            };
            let Some(left) = remaining.checked_sub(bytes.len()) else {
                break 'pages;
            };
            remaining = left;
            before = item.seq.checked_add(1);
            expected -= 1;
            items.push(item);
        }
        if !snap.has_more || expected == 0 {
            complete = !snap.has_more && expected == 0;
            break;
        }
        if generation.is_none() || before.is_none() || session.as_deref().is_none_or(str::is_empty)
        {
            break;
        }
    }
    items.reverse();
    (agent, items, complete)
}

fn mark_incomplete(
    mut items: Vec<thurm_proto::AgentItem>,
    complete: bool,
) -> Vec<thurm_proto::AgentItem> {
    if !complete {
        // The shared formatter reserves the first user slot. Keep follow-ups
        // in the ordinary recent suffix when the original request is missing.
        items.insert(
            0,
            thurm_proto::AgentItem {
                seq: 0,
                timestamp_ms: None,
                kind: thurm_proto::AgentItemKind::User {
                    text: "[Original request unavailable, transcript incomplete]".into(),
                },
            },
        );
    }
    items
}

fn review_transcript(
    transcript_items: Vec<thurm_proto::AgentItem>,
    target: &str,
    input: impl Read,
    mut output: impl std::io::Write,
) -> Result<Vec<thurm_proto::AgentItem>, Box<dyn std::error::Error>> {
    let preview = HandoffBundleInput {
        transcript_items,
        ..Default::default()
    };
    let bundle = handoff_bundle::build_handoff_bundle(&preview);
    let transcript = bundle
        .prompt
        .split_once("\n\n")
        .map_or(bundle.prompt.as_str(), |(_, text)| text);
    writeln!(
        output,
        "Review transcript for {}. Check for credentials before sending.",
        crate::escape_resume_display(target)
    )?;
    for line in transcript.lines() {
        writeln!(output, "| {}", crate::escape_resume_display(line))?;
    }
    write!(
        output,
        "Type send to include this transcript, or press Enter to cancel: "
    )?;
    output.flush()?;
    let mut answer = String::new();
    std::io::BufRead::read_line(&mut std::io::BufReader::new(input.take(8)), &mut answer)?;
    if answer.trim() != "send" {
        return Err("handoff cancelled".into());
    }
    Ok(preview.transcript_items)
}

fn run_handoff(
    args: HandoffArgs,
    json: bool,
    remote: Option<&str>,
    stores: &TaskStores,
) -> crate::R {
    let from_pane = crate::current_pane(args.from_pane)?;
    let ep = if args.new_worktree {
        remote.map(remote_host_for).transpose()?
    } else {
        None
    };
    let client = connect_for_task(remote)?;

    let pane_info = match client.request(Request::PaneInfo { pane: from_pane }) {
        Ok(Response::PaneInfo(p)) => Some(p),
        _ => None,
    };

    let mut source_agent = pane_info
        .as_ref()
        .and_then(|p| p.agent.as_ref())
        .map(|a| a.kind.clone());
    let pane_title = pane_info.as_ref().map(|p| p.title.clone());
    let history = args.review_history && client.has_capability(CAP_AGENT_HISTORY);
    let transcript_items = if history || client.has_capability(CAP_AGENT_STREAM) {
        let (agent, items, complete) =
            handoff_history(from_pane, history, |before_seq, timeout| {
                let request = if history {
                    Request::AgentHistory {
                        pane: from_pane,
                        before_seq,
                        limit: Some(40),
                    }
                } else {
                    Request::AgentStreamPage {
                        pane: from_pane,
                        before_seq,
                        limit: Some(40),
                    }
                };
                match client.request_timeout(request, Some(timeout)) {
                    Ok(Response::AgentHistory {
                        generation,
                        snapshot,
                    }) if history => Some((Some(generation), snapshot)),
                    Ok(Response::AgentStream(snap)) if !history => Some((None, snap)),
                    _ => None,
                }
            });
        source_agent = source_agent.or(agent);
        let items = mark_incomplete(items, complete);
        if args.review_history {
            let tty = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open("/dev/tty")
                .map_err(|_| "--review-history requires a controlling terminal")?;
            review_transcript(items, &args.to, &tty, &tty)?
        } else {
            items
        }
    } else {
        Vec::new()
    };

    let todo = if client.has_capability(CAP_TODO) {
        match client.request(Request::TodoGet {
            list: TodoListKey::Pane(from_pane),
        }) {
            Ok(Response::TodoList(opt)) => opt,
            _ => None,
        }
    } else {
        None
    };

    let scope: GitDiffScope = args.scope.into();
    let diff = if client.has_capability(CAP_GIT_DIFF_SCOPES) {
        match client.request(Request::GitDiffScoped {
            pane: from_pane,
            scope,
        }) {
            Ok(Response::GitDiff(d)) => Some(d),
            _ => None,
        }
    } else if client.has_capability(CAP_GIT_DIFF)
        && matches!(args.scope, HandoffScopeArg::Working)
    {
        match client.request(Request::GitDiff { pane: from_pane }) {
            Ok(Response::GitDiff(d)) => Some(d),
            _ => None,
        }
    } else {
        None
    };

    let commits = if client.has_capability(CAP_GIT_DIFF_SCOPES) {
        match client.request(Request::GitCommits {
            pane: from_pane,
            limit: Some(5),
        }) {
            Ok(Response::GitCommits(cs)) => cs,
            _ => Vec::new(),
        }
    } else {
        Vec::new()
    };

    let source_cwd = pane_info
        .as_ref()
        .and_then(|p| p.cwd.clone())
        .or_else(|| diff.as_ref().map(|d| d.root.clone()));

    let mut created_task: Option<TaskRecord> = None;
    let (target_cwd, branch) = if args.new_worktree {
        let repo_path = match source_cwd.as_deref() {
            Some(c) if !c.trim().is_empty() => PathBuf::from(c),
            _ if !crate::remote_mode() => std::env::current_dir()?,
            _ => {
                return Err(
                    "cannot determine repository path from remote pane for --new-worktree".into(),
                );
            }
        };
        let rec = task::create_task(
            &CreateTaskOptions {
                path: repo_path,
                host: remote.map(str::to_owned),
                branch: None,
                base: None,
                backend: args.backend.into(),
                preset: Some(args.to.clone()),
                prompt: None,
                compare_group: None,
                trust: args.trust,
                no_setup: args.no_setup,
            },
            ep.as_ref().map(|e| &e.ssh_host as &dyn Host),
            stores,
        )?;
        let wt = rec.worktree.clone();
        let br = rec.branch.clone();
        created_task = Some(rec);
        (Some(wt), Some(br))
    } else {
        let br = diff
            .as_ref()
            .map(|d| d.branch.clone())
            .filter(|b| !b.is_empty());
        (source_cwd, br)
    };

    let bundle = handoff_bundle::build_handoff_bundle(&HandoffBundleInput {
        mode: args.mode.into(),
        source_agent,
        target_agent: args.to.clone(),
        pane_title,
        cwd: target_cwd.clone(),
        branch,
        instruction: args.instruction,
        transcript_items,
        todo,
        diff,
        commits,
    });

    let inherit = (!args.new_worktree).then_some(from_pane);
    let target_pane = create_task_pane(
        &client,
        target_cwd.as_deref().unwrap_or("."),
        Some(args.to.clone()),
        inherit,
        created_task.as_ref().map(|t| t.id.as_str()),
    )?;
    if let Some(ref mut rec) = created_task {
        *rec = task::set_task_pane(&rec.id, Some(target_pane), stores)?;
    }

    match args.split {
        Some(dir) => {
            if let Err(e) = send_ui_tolerating_no_window(
                &client,
                UiCommand::Split {
                    target: Some(from_pane),
                    pane: target_pane,
                    dir: dir.into(),
                },
            ) {
                eprintln!("thurm: pane {target_pane} created but not split: {e}");
            }
        }
        None => {
            open_pane_in_tab(&client, target_pane, Some(from_pane), args.background);
        }
    }

    let prompt_outcome = submit_prompt_when_ready(
        &client,
        target_pane,
        &bundle.prompt,
        false,
        PROMPT_READY_TIMEOUT,
        DEFAULT_PROMPT_WAIT_TIMEOUT_MS,
    )?;

    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "from_pane": from_pane,
                "pane": target_pane,
                "task": created_task,
                "bundle": {
                    "byte_len": bundle.byte_len,
                    "omitted_secret_files": bundle.omitted_secret_files,
                    "truncated": bundle.truncated,
                },
                "prompt_outcome": format!("{prompt_outcome:?}"),
            }))?
        );
    } else {
        println!(
            "Handed off pane {from_pane} -> pane {target_pane} ({}, {} bytes, {} secret file(s) omitted)",
            args.to, bundle.byte_len, bundle.omitted_secret_files
        );
        if let Some(ref rec) = created_task {
            println!("Task: {} ({})", rec.id, rec.worktree);
        }
    }
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[test]
    fn handoff_rejects_cross_session_pages_and_unverified_starts() {
        use thurm_proto::{AgentItem, AgentItemKind, AgentStreamSnapshot};
        for switched in [false, true] {
            let (_, items, complete) = handoff_history(5, true, |before, _| {
                let older = before.is_some();
                Some((
                    Some(1),
                    AgentStreamSnapshot {
                        pane: 5,
                        supported: true,
                        agent_kind: Some("codex".into()),
                        session_id: Some(if older { "other" } else { "initial" }.into()),
                        items: vec![AgentItem {
                            seq: if older { 1 } else { 2 },
                            timestamp_ms: None,
                            kind: AgentItemKind::User {
                                text: "recent".into(),
                            },
                        }],
                        has_more: switched && !older,
                        total_items: 2,
                    },
                ))
            });
            assert!(!complete);
            assert_eq!(items.len(), 1);
            assert_eq!(items[0].seq, 2);
        }
    }

    #[test]
    fn handoff_rejects_replaced_history_and_requires_review_for_older_text() {
        use thurm_proto::{AgentItem, AgentItemKind, AgentStreamSnapshot};
        let item = |seq, text: &str| AgentItem {
            seq,
            timestamp_ms: None,
            kind: AgentItemKind::User { text: text.into() },
        };
        for (review, reset) in [(false, false), (true, true), (true, false)] {
            let (_, items, complete) = handoff_history(5, review, |before, _| {
                let items = if let Some(cursor) = before {
                    assert!(review);
                    assert_eq!(cursor, 3);
                    vec![item(1, "old credential"), item(2, "follow-up")]
                } else {
                    vec![item(2, "follow-up")]
                };
                Some((
                    Some(if reset && before.is_some() { 2 } else { 1 }),
                    AgentStreamSnapshot {
                        pane: 5,
                        supported: true,
                        agent_kind: Some("codex".into()),
                        session_id: Some("same".into()),
                        items,
                        has_more: before.is_none(),
                        total_items: 2,
                    },
                ))
            });
            assert_eq!(complete, review && !reset);
            let items = mark_incomplete(items, complete);
            let mut preview = Vec::new();
            assert!(review_transcript(items.clone(), "pi", &b"no\n"[..], &mut preview).is_err());
            let shown = String::from_utf8(preview).unwrap();
            assert_eq!(shown.contains("old credential"), complete);
            assert_eq!(shown.contains("Original request unavailable"), !complete);
            assert_eq!(shown.matches("follow-up").count(), 1);
            assert_eq!(
                review_transcript(items.clone(), "pi", &b"send\n"[..], Vec::new()).unwrap(),
                items
            );
        }
    }

    #[test]
    fn incomplete_history_does_not_pin_a_follow_up_ahead_of_recent_context() {
        use thurm_proto::{AgentItem, AgentItemKind};
        let mut items = vec![AgentItem {
            seq: 2,
            timestamp_ms: None,
            kind: AgentItemKind::User {
                text: "unrelated follow-up".into(),
            },
        }];
        items.extend((3..=35).map(|seq| AgentItem {
            seq,
            timestamp_ms: None,
            kind: AgentItemKind::Assistant {
                text: format!("recent {seq} {}", "x".repeat(1000)),
            },
        }));
        let bundle = handoff_bundle::build_handoff_bundle(&HandoffBundleInput {
            transcript_items: mark_incomplete(items, false),
            ..Default::default()
        });
        let transcript = bundle
            .prompt
            .split_once("## Agent Transcript Summary")
            .unwrap()
            .1;
        assert!(transcript.contains("Original request unavailable"));
        assert!(!transcript.contains("unrelated follow-up"));
        assert!(transcript.contains("recent 35"));
    }

    #[test]
    fn cli_parses_task_subcommands_and_flags() {
        let cli = crate::Cli::try_parse_from([
            "thurm",
            "--json",
            "--remote",
            "devbox",
            "task",
            "new",
            "--preset",
            "codex",
            "--branch",
            "agent/auth",
            "--base",
            "main",
            "--backend",
            "cow",
            "--path",
            "/tmp/repo",
            "--prompt",
            "Implement auth",
            "--wait",
            "--trust",
            "--background",
        ])
        .unwrap();
        assert!(cli.json);
        assert_eq!(cli.remote.as_deref(), Some("devbox"));
        match cli.cmd {
            crate::Cmd::Task {
                action: TaskCmd::New(n),
            } => {
                assert_eq!(n.preset.as_deref(), Some("codex"));
                assert_eq!(n.branch.as_deref(), Some("agent/auth"));
                assert_eq!(n.base.as_deref(), Some("main"));
                assert_eq!(n.backend, BackendArg::Cow);
                assert_eq!(n.prompt.as_deref(), Some("Implement auth"));
                assert!(n.wait);
                assert!(n.trust);
                assert!(n.background);
            }
            _ => panic!("expected Task::New"),
        }

        let cli = crate::Cli::try_parse_from([
            "thurm",
            "task",
            "compare",
            "--presets",
            "claude,codex,pi",
            "--backend",
            "git-worktree",
            "--prompt",
            "Fix bug",
            "--no-setup",
        ])
        .unwrap();
        match cli.cmd {
            crate::Cmd::Task {
                action: TaskCmd::Compare(c),
            } => {
                assert_eq!(c.presets, vec!["claude", "codex", "pi"]);
                assert_eq!(c.backend, BackendArg::GitWorktree);
                assert_eq!(c.prompt.as_deref(), Some("Fix bug"));
                assert!(c.no_setup);
            }
            _ => panic!("expected Task::Compare"),
        }

        assert!(crate::Cli::try_parse_from(["thurm", "task", "ls"]).is_ok());
        assert!(
            crate::Cli::try_parse_from(["thurm", "task", "diff", "local/r/s", "--stat"]).is_ok()
        );
        assert!(
            crate::Cli::try_parse_from([
                "thurm",
                "task",
                "merge",
                "local/r/s",
                "--strategy",
                "ff-only",
                "--into",
                "main",
                "--force",
                "--cleanup",
            ])
            .is_ok()
        );
        assert!(
            crate::Cli::try_parse_from([
                "thurm",
                "task",
                "cleanup",
                "local/r/s",
                "--force",
                "--no-teardown",
            ])
            .is_ok()
        );
        let cli = crate::Cli::try_parse_from([
            "thurm",
            "task",
            "handoff",
            "--to",
            "codex",
            "--from-pane",
            "5",
            "--mode",
            "review",
            "--instruction",
            "Focus on safety",
            "--new-worktree",
            "--scope",
            "staged",
            "--split",
            "right",
        ])
        .unwrap();
        match cli.cmd {
            crate::Cmd::Task {
                action: TaskCmd::Handoff(h),
            } => {
                assert_eq!(h.to, "codex");
                assert_eq!(h.from_pane, Some(5));
                assert_eq!(h.mode, HandoffModeArg::Review);
                assert_eq!(h.scope, HandoffScopeArg::Staged);
                assert!(h.new_worktree);
                assert!(h.split.is_some());
            }
            _ => panic!("expected Task::Handoff"),
        }
    }

    #[test]
    fn run_merge_cleanup_handles_merge_ff_only_and_squash_without_force_hack() {
        let dir = std::env::temp_dir().join(format!(
            "thurm-cli-merge-cleanup-{}-{}",
            std::process::id(),
            task::next_seq()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let repo = dir.join("repo");
        let state = dir.join("state");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(&state).unwrap();

        let git = |cwd: &PathBuf, args: &[&str]| {
            let out = std::process::Command::new("git")
                .arg("-C")
                .arg(cwd)
                .args(args)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_AUTHOR_NAME", "Tester")
                .env("GIT_AUTHOR_EMAIL", "tester@example.org")
                .env("GIT_COMMITTER_NAME", "Tester")
                .env("GIT_COMMITTER_EMAIL", "tester@example.org")
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        git(&repo, &["init", "-q", "-b", "main"]);
        git(&repo, &["config", "user.name", "Tester"]);
        git(&repo, &["config", "user.email", "tester@example.org"]);
        std::fs::write(repo.join("README.md"), "hello\n").unwrap();
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-q", "-m", "init"]);

        let stores = TaskStores {
            tasks: task::TaskRegistry {
                path: state.join("tasks.json"),
            },
            handoffs: thurm_remote::handoff::Registry {
                path: state.join("handoffs.json"),
            },
            trusted: task::TrustedProjects {
                path: state.join("trusted-projects.json"),
            },
            worktrees_dir: state.join("worktrees"),
        };

        for (idx, strat) in [
            StrategyArg::Merge,
            StrategyArg::FfOnly,
            StrategyArg::Squash,
        ]
        .into_iter()
        .enumerate()
        {
            let rec = task::create_task(
                &CreateTaskOptions {
                    path: repo.clone(),
                    branch: Some(format!("agent/strat-{idx}")),
                    backend: thurm_config::project::TaskBackend::GitWorktree,
                    ..Default::default()
                },
                None,
                &stores,
            )
            .unwrap();
            let wt = PathBuf::from(&rec.worktree);
            std::fs::write(wt.join(format!("f{idx}.txt")), "ok\n").unwrap();
            git(&wt, &["add", "."]);
            git(&wt, &["commit", "-q", "-m", "work"]);

            let code = run_merge(
                MergeArgs {
                    id: rec.id.clone(),
                    strategy: strat,
                    into: None,
                    force: false,
                    cleanup: true,
                },
                true,
                &stores,
            )
            .unwrap();
            assert_eq!(code, ExitCode::SUCCESS);
            assert!(!wt.exists());
            assert!(stores.tasks.get(&rec.id).is_none());
        }

        // Failing trusted teardown after Squash must still fail when --force is false
        // (proving run_merge does not silently retry with force: true).
        std::fs::write(repo.join(".thurm.toml"), "[task]\nteardown = [\"exit 1\"]\n").unwrap();
        git(&repo, &["add", ".thurm.toml"]);
        git(&repo, &["commit", "-q", "-m", "add .thurm.toml"]);
        let rec = task::create_task(
            &CreateTaskOptions {
                path: repo.clone(),
                branch: Some("agent/squash-fail-td".into()),
                backend: thurm_config::project::TaskBackend::GitWorktree,
                trust: true,
                ..Default::default()
            },
            None,
            &stores,
        )
        .unwrap();
        let wt = PathBuf::from(&rec.worktree);
        std::fs::write(wt.join("td.txt"), "ok\n").unwrap();
        git(&wt, &["add", "."]);
        git(&wt, &["commit", "-q", "-m", "td work"]);

        let err = run_merge(
            MergeArgs {
                id: rec.id.clone(),
                strategy: StrategyArg::Squash,
                into: None,
                force: false,
                cleanup: true,
            },
            false,
            &stores,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("teardown command failed"), "{err}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn run_merge_force_cleanup_preserves_uncommitted_worktree_changes() {
        let dir = std::env::temp_dir().join(format!(
            "thurm-cli-merge-force-cleanup-{}-{}",
            std::process::id(),
            task::next_seq()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let repo = dir.join("repo");
        let state = dir.join("state");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(&state).unwrap();

        let git = |cwd: &PathBuf, args: &[&str]| {
            let out = std::process::Command::new("git")
                .arg("-C")
                .arg(cwd)
                .args(args)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_AUTHOR_NAME", "Tester")
                .env("GIT_AUTHOR_EMAIL", "tester@example.org")
                .env("GIT_COMMITTER_NAME", "Tester")
                .env("GIT_COMMITTER_EMAIL", "tester@example.org")
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        git(&repo, &["init", "-q", "-b", "main"]);
        git(&repo, &["config", "user.name", "Tester"]);
        git(&repo, &["config", "user.email", "tester@example.org"]);
        std::fs::write(repo.join("README.md"), "hello\n").unwrap();
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-q", "-m", "init"]);

        let stores = TaskStores {
            tasks: task::TaskRegistry {
                path: state.join("tasks.json"),
            },
            handoffs: thurm_remote::handoff::Registry {
                path: state.join("handoffs.json"),
            },
            trusted: task::TrustedProjects {
                path: state.join("trusted-projects.json"),
            },
            worktrees_dir: state.join("worktrees"),
        };

        let rec = task::create_task(
            &CreateTaskOptions {
                path: repo.clone(),
                branch: Some("agent/dirty-wt".into()),
                backend: thurm_config::project::TaskBackend::GitWorktree,
                ..Default::default()
            },
            None,
            &stores,
        )
        .unwrap();
        let wt = PathBuf::from(&rec.worktree);
        std::fs::write(wt.join("committed.txt"), "committed\n").unwrap();
        git(&wt, &["add", "committed.txt"]);
        git(&wt, &["commit", "-q", "-m", "work"]);
        std::fs::write(wt.join("uncommitted.txt"), "keep me\n").unwrap();

        let err = run_merge(
            MergeArgs {
                id: rec.id.clone(),
                strategy: StrategyArg::Merge,
                into: None,
                force: true,
                cleanup: true,
            },
            false,
            &stores,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("uncommitted changes"), "{err}");
        assert_eq!(
            std::fs::read_to_string(wt.join("uncommitted.txt")).unwrap(),
            "keep me\n"
        );
        assert!(repo.join("committed.txt").exists());
        assert!(stores.tasks.get(&rec.id).is_some());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
