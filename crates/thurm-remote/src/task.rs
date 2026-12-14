//! Unified local + remote worktree task orchestrator (`thurm task`).
//!
//! Supports four backends behind one [`TaskRecord`] lifecycle:
//! - [`TaskBackendKind::ApfsCow`]: local APFS Copy-on-Write (`fclonefileat` / `FICLONE` / fallback)
//!   with `O_NOFOLLOW` cloning and `--skip-worktree` secret exclusion.
//! - [`TaskBackendKind::GitWorktree`]: standard local `git worktree`.
//! - [`TaskBackendKind::JjWorkspace`]: Jujutsu (`jj`) workspace.
//! - [`TaskBackendKind::RemoteHandoff`]: delegates to [`crate::handoff`] and keeps
//!   `handoffs.json` and `tasks.json` synchronized.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thurm_config::project::{
    PROJECT_CONFIG_FILENAME, ProjectConfig, TaskBackend, is_secret_path, parse_project_config,
    read_project_config_bytes, validate_base_ref, validate_cache_symlink_rel_path,
};
use thurm_proto::{GitCommitInfo, GitDiff, GitDiffFile, GitFileStatus};

use crate::git_safety::{
    GIT_OP_TIMEOUT, GIT_PROBE_TIMEOUT, MAX_GIT_DIFF_BYTES, MAX_GIT_META_BYTES, SafeFileLock,
    clone_regular_file_nofollow, ensure_dirs_nofollow_within, ensure_repo_safe,
    entry_exists_nofollow, hardened_git, open_dir_nofollow_within, read_private_file_nofollow,
    remove_dir_all_nofollow, run_cmd_bounded, run_cmd_bounded_with_input, run_git_checked,
    run_git_path_checked,
    supports_clonefile, symlinkat_file, write_private_file_atomic,
};
use crate::handoff::{self, CleanupOutcome, Host};

const MAX_HOOK_OUTPUT_BYTES: usize = 1024 * 1024;
const HOOK_TIMEOUT: Duration = Duration::from_secs(120);

// Diff caps matching `crates/thurm-daemon/src/git.rs`.
const MAX_TOTAL_PATCH_BYTES: usize = 512 * 1024;
const MAX_RAW_DIFF_BYTES: usize = 1024 * 1024;
const MAX_FILE_PATCH_BYTES: usize = 64 * 1024;
const MAX_NUMSTAT_LINES_PER_FILE: u32 = 2_000;
const MAX_UNTRACKED_FILE_BYTES: u64 = 32 * 1024;
const MAX_DIFF_FILES: usize = 200;

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum TaskBackendKind {
    ApfsCow,
    GitWorktree,
    JjWorkspace,
    RemoteHandoff,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatus {
    #[default]
    Active,
    Completed,
    Merged,
    Failed,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "kebab-case")]
pub enum MergeStrategy {
    #[default]
    Merge,
    Squash,
    FfOnly,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct TaskRecord {
    pub id: String,
    pub host: String,
    pub repo: String,
    pub repo_id: String,
    pub slug: String,
    pub branch: String,
    pub worktree: String,
    pub base: String,
    pub wip: bool,
    pub backend: TaskBackendKind,
    #[serde(default)]
    pub preset: Option<String>,
    #[serde(default)]
    pub prompt: Option<String>,
    #[serde(default)]
    pub pane: Option<u64>,
    #[serde(default)]
    pub compare_group: Option<String>,
    #[serde(default)]
    pub handoff_id: Option<String>,
    pub created: u64,
    #[serde(default)]
    pub status: TaskStatus,
    #[serde(default)]
    pub pending_cleanup: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct TaskDiffResult {
    pub task: TaskRecord,
    pub diff: GitDiff,
    pub commits: Vec<GitCommitInfo>,
    pub dirty: bool,
    pub ahead: u32,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct TaskMergeOutcome {
    pub merged: bool,
    pub target_branch: String,
    pub strategy: MergeStrategy,
    pub commit: Option<String>,
    pub message: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct TrustedProjectEntry {
    pub repo_root: String,
    pub config_sha256: String,
    pub trusted_at: u64,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct ProjectTrustInfo {
    pub has_config: bool,
    pub trusted: bool,
    pub sha256: Option<String>,
    pub backend: TaskBackend,
    pub base: Option<String>,
    pub setup: Vec<String>,
    pub teardown: Vec<String>,
    pub cache_symlinks: Vec<String>,
    pub warnings: Vec<String>,
}

#[derive(Clone, Debug, Default)]
pub struct CreateTaskOptions {
    pub path: PathBuf,
    pub host: Option<String>,
    pub branch: Option<String>,
    pub base: Option<String>,
    pub backend: TaskBackend,
    pub preset: Option<String>,
    pub prompt: Option<String>,
    pub compare_group: Option<String>,
    pub trust: bool,
    pub no_setup: bool,
}

#[derive(Clone, Debug, Default)]
pub struct MergeTaskOptions {
    pub strategy: MergeStrategy,
    pub target_branch: Option<String>,
    pub force: bool,
}

#[derive(Clone, Debug, Default)]
pub struct CleanupTaskOptions {
    pub force: bool,
    pub run_teardown: bool,
    pub defer_on_offline: bool,
}

/// Persisted state stores used by the task orchestrator (overrideable in tests).
#[derive(Clone, Debug)]
pub struct TaskStores {
    pub tasks: TaskRegistry,
    pub handoffs: handoff::Registry,
    pub trusted: TrustedProjects,
    pub worktrees_dir: PathBuf,
}

impl Default for TaskStores {
    fn default() -> Self {
        Self {
            tasks: TaskRegistry::default(),
            handoffs: handoff::Registry::default(),
            trusted: TrustedProjects::default(),
            worktrees_dir: thurm_config::state_dir().join("worktrees"),
        }
    }
}

/// Persists SHA-256-pinned `.thurm.toml` trust decisions at `<state_dir>/trusted-projects.json`.
#[derive(Clone, Debug)]
pub struct TrustedProjects {
    pub path: PathBuf,
}

#[derive(Serialize, Deserialize, Default)]
struct TrustedProjectsFile {
    #[serde(default)]
    projects: Vec<TrustedProjectEntry>,
}

impl Default for TrustedProjects {
    fn default() -> Self {
        Self {
            path: thurm_config::state_dir().join("trusted-projects.json"),
        }
    }
}

impl TrustedProjects {
    fn load(&self) -> Result<Vec<TrustedProjectEntry>, String> {
        match read_private_file_nofollow(&self.path, 4 * 1024 * 1024, true)? {
            Some(bytes) => {
                let text = String::from_utf8(bytes)
                    .map_err(|e| format!("{} is not valid UTF-8: {e}", self.path.display()))?;
                serde_json::from_str::<TrustedProjectsFile>(&text)
                    .map(|f| f.projects)
                    .map_err(|e| format!("{} is invalid JSON: {e}", self.path.display()))
            }
            None => Ok(Vec::new()),
        }
    }

    /// Fails closed (returns `false`) if the trust file is missing, tampered, non-private, or
    /// its recorded SHA-256 does not match `sha256_hex`.
    pub fn is_trusted(&self, canonical_repo_root: &str, sha256_hex: &str) -> bool {
        let Ok(entries) = self.load() else {
            return false;
        };
        entries.iter().any(|e| {
            e.repo_root == canonical_repo_root && e.config_sha256.eq_ignore_ascii_case(sha256_hex)
        })
    }

    pub fn set_trusted(&self, canonical_repo_root: &str, sha256_hex: &str) -> Result<(), String> {
        let norm_hex = sha256_hex.trim().to_ascii_lowercase();
        if norm_hex.len() != 64 || !norm_hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err("invalid SHA-256 hex digest".into());
        }
        let _lock = SafeFileLock::acquire(&self.path.with_extension("json.lock"))?;
        let mut entries = match read_private_file_nofollow(&self.path, 4 * 1024 * 1024, true) {
            Ok(Some(bytes)) => {
                let text = String::from_utf8(bytes)
                    .map_err(|e| format!("{} is not valid UTF-8: {e}", self.path.display()))?;
                serde_json::from_str::<TrustedProjectsFile>(&text)
                    .map(|f| f.projects)
                    .map_err(|e| format!("{} is unreadable: {e}", self.path.display()))?
            }
            Ok(None) => Vec::new(),
            Err(e) => return Err(e),
        };
        let now = crate::tunnel::now_secs();
        if let Some(existing) = entries.iter_mut().find(|e| e.repo_root == canonical_repo_root) {
            existing.config_sha256 = norm_hex;
            existing.trusted_at = now;
        } else {
            entries.push(TrustedProjectEntry {
                repo_root: canonical_repo_root.to_owned(),
                config_sha256: norm_hex,
                trusted_at: now,
            });
        }
        let json = serde_json::to_string_pretty(&TrustedProjectsFile { projects: entries })
            .map_err(|e| e.to_string())?;
        write_private_file_atomic(&self.path, json.as_bytes())
    }
}

/// Registry of active/completed tasks at `<state_dir>/tasks.json`.
#[derive(Clone, Debug)]
pub struct TaskRegistry {
    pub path: PathBuf,
}

#[derive(Serialize, Deserialize, Default)]
struct TaskRegistryFile {
    #[serde(default)]
    tasks: Vec<TaskRecord>,
}

impl Default for TaskRegistry {
    fn default() -> Self {
        Self {
            path: thurm_config::state_dir().join("tasks.json"),
        }
    }
}

impl TaskRegistry {
    pub fn list(&self) -> Vec<TaskRecord> {
        self.load().unwrap_or_default()
    }

    pub fn list_checked(&self) -> Result<Vec<TaskRecord>, String> {
        self.load()
    }

    fn load(&self) -> Result<Vec<TaskRecord>, String> {
        match read_private_file_nofollow(&self.path, 16 * 1024 * 1024, false)? {
            Some(bytes) => {
                let text = String::from_utf8(bytes).map_err(|e| {
                    format!(
                        "{} is not valid UTF-8 ({e}); fix or remove it",
                        self.path.display()
                    )
                })?;
                serde_json::from_str::<TaskRegistryFile>(&text)
                    .map(|f| f.tasks)
                    .map_err(|e| {
                        format!(
                            "{} is unreadable ({e}); fix or remove it",
                            self.path.display()
                        )
                    })
            }
            None => Ok(Vec::new()),
        }
    }

    pub fn get(&self, id: &str) -> Option<TaskRecord> {
        self.list().into_iter().find(|t| t.id == id)
    }

    pub fn put(&self, task: &TaskRecord) -> Result<(), String> {
        self.edit(|all| match all.iter_mut().find(|x| x.id == task.id) {
            Some(x) => *x = task.clone(),
            None => all.push(task.clone()),
        })
    }

    pub fn update(
        &self,
        id: &str,
        f: impl FnOnce(&mut TaskRecord),
    ) -> Result<Option<TaskRecord>, String> {
        let mut out = None;
        self.edit(|all| {
            if let Some(t) = all.iter_mut().find(|t| t.id == id) {
                f(t);
                out = Some(t.clone());
            }
        })?;
        Ok(out)
    }

    pub fn remove(&self, id: &str) -> Result<(), String> {
        self.edit(|all| all.retain(|t| t.id != id))
    }

    pub fn remove_by_handoff_id(&self, handoff_id: &str) -> Result<bool, String> {
        let mut removed = false;
        self.edit(|all| {
            let before = all.len();
            all.retain(|t| t.handoff_id.as_deref() != Some(handoff_id) && t.id != handoff_id);
            removed = all.len() != before;
        })?;
        Ok(removed)
    }

    /// Reconciles `RemoteHandoff` records against `handoffs.json`: removes any remote task whose
    /// `handoff_id` is no longer present in `handoffs.json`.
    ///
    /// Acquires `handoffs.json.lock` before `tasks.json.lock` (canonical lock order) so a
    /// concurrent `create_task` (`RemoteHandoff`) or `cleanup_task` cannot race with a stale
    /// `handoffs.json` snapshot.
    pub fn reconcile_handoffs(&self, handoffs: &handoff::Registry) -> Result<Vec<TaskRecord>, String> {
        let _handoffs_lock = SafeFileLock::acquire(&handoffs.path.with_extension("json.lock"))?;
        let handoff_bytes = read_private_file_nofollow(&handoffs.path, 16 * 1024 * 1024, false)?;
        let active_ids: HashSet<String> = match handoff_bytes {
            Some(bytes) => {
                #[derive(Deserialize)]
                struct HF {
                    #[serde(default)]
                    handoffs: Vec<handoff::Handoff>,
                }
                let text = String::from_utf8(bytes)
                    .map_err(|e| format!("{} is invalid UTF-8: {e}", handoffs.path.display()))?;
                let parsed: HF = serde_json::from_str(&text)
                    .map_err(|e| format!("{} is unreadable: {e}", handoffs.path.display()))?;
                parsed.handoffs.into_iter().map(|h| h.id).collect()
            }
            None => HashSet::new(),
        };
        let _tasks_lock = SafeFileLock::acquire(&self.path.with_extension("json.lock"))?;
        let mut all = self.load()?;
        let before = all.len();
        all.retain(|t| {
            if t.backend == TaskBackendKind::RemoteHandoff {
                let hid = t.handoff_id.as_deref().unwrap_or(&t.id);
                active_ids.contains(hid)
            } else {
                true
            }
        });
        if all.len() != before {
            let json = serde_json::to_string_pretty(&TaskRegistryFile { tasks: all.clone() })
                .map_err(|e| e.to_string())?;
            write_private_file_atomic(&self.path, json.as_bytes())?;
        }
        Ok(all)
    }

    fn edit(&self, f: impl FnOnce(&mut Vec<TaskRecord>)) -> Result<(), String> {
        let _lock = SafeFileLock::acquire(&self.path.with_extension("json.lock"))?;
        let mut all = self.load()?;
        f(&mut all);
        let json = serde_json::to_string_pretty(&TaskRegistryFile { tasks: all })
            .map_err(|e| e.to_string())?;
        write_private_file_atomic(&self.path, json.as_bytes())
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn resolve_jj_bin() -> Option<PathBuf> {
    if let Some(over) = std::env::var_os("THURM_JJ") {
        if over.is_empty() {
            return None;
        }
        if let Some(s) = over.to_str() {
            return thurm_config::which(s);
        }
        let p = PathBuf::from(&over);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            return (p.is_absolute()
                && std::fs::metadata(&p)
                    .is_ok_and(|m| m.is_file() && (m.permissions().mode() & 0o111 != 0)))
            .then_some(p);
        }
        #[cfg(not(unix))]
        return (p.is_absolute() && p.is_file()).then_some(p);
    }
    thurm_config::which("jj")
}

fn has_real_jj_dir(repo_root: &Path) -> bool {
    std::fs::symlink_metadata(repo_root.join(".jj"))
        .is_ok_and(|m| !m.file_type().is_symlink() && m.file_type().is_dir())
}

fn has_git_marker(repo_root: &Path) -> bool {
    std::fs::symlink_metadata(repo_root.join(".git")).is_ok()
}

struct RepoLocation {
    repo_root: PathBuf,
    has_git: bool,
    has_jj: bool,
}

fn resolve_repo_location(path: &Path) -> Result<RepoLocation, String> {
    let canon = std::fs::canonicalize(path)
        .map_err(|e| format!("cannot resolve path {}: {e}", path.display()))?;
    if let Ok(top) = run_git_path_checked(&canon, &["rev-parse", "--show-toplevel"])
        && !top.is_empty()
    {
        let root = std::fs::canonicalize(Path::new(&top))
            .map_err(|e| format!("cannot canonicalize repository root {top:?}: {e}"))?;
        ensure_repo_safe(&root)?;
        let has_jj = has_real_jj_dir(&root);
        return Ok(RepoLocation {
            repo_root: root,
            has_git: true,
            has_jj,
        });
    }
    // Walk ancestors for pure non-git `.jj` directory (rejecting symlinked `.jj`).
    let mut cur = Some(canon.as_path());
    while let Some(dir) = cur {
        if has_real_jj_dir(dir) {
            return Ok(RepoLocation {
                repo_root: dir.to_path_buf(),
                has_git: has_git_marker(dir),
                has_jj: true,
            });
        }
        cur = dir.parent();
    }
    Err(format!(
        "{} is not inside a git or jj repository",
        path.display()
    ))
}

fn run_jj_checked(jj: &Path, repo: &Path, args: &[&str], timeout: Duration) -> Result<String, String> {
    let mut cmd = Command::new(jj);
    thurm_config::configure_command_path(&mut cmd);
    cmd.arg("--repository").arg(repo).args(args);
    let out = run_cmd_bounded(cmd, timeout, MAX_GIT_META_BYTES, MAX_GIT_META_BYTES)?;
    if out.timed_out {
        return Err("jj command timed out".into());
    }
    if out.stdout_capped || out.stderr_capped {
        return Err("jj command output exceeded size limit".into());
    }
    if out.code == Some(0) {
        Ok(out.stdout_lossy().trim().to_owned())
    } else {
        let err = out.stderr_lossy();
        let trimmed = err.trim();
        if trimmed.is_empty() {
            Err(format!("jj exited with status {:?}", out.code))
        } else {
            Err(trimmed.to_owned())
        }
    }
}

fn sanitize_id_part(s: &str) -> String {
    let out: String = s
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = out.trim_matches(|c| c == '.' || c == '-').to_owned();
    if trimmed.is_empty() {
        "repo".into()
    } else {
        trimmed
    }
}

fn jj_repo_id(jj: &Path, repo_root: &Path) -> String {
    let name = repo_root
        .file_name()
        .and_then(|n| n.to_str())
        .map(sanitize_id_part)
        .unwrap_or_else(|| "repo".into());
    let root_commit = run_jj_checked(
        jj,
        repo_root,
        &[
            "log",
            "-r",
            "root()+",
            "--no-graph",
            "-T",
            "commit_id ++ \"\\n\"",
            "--limit",
            "1",
        ],
        GIT_PROBE_TIMEOUT,
    )
    .ok()
    .and_then(|s| s.lines().find(|l| !l.trim().is_empty()).map(str::to_owned));
    let digest_input = root_commit.unwrap_or_else(|| repo_root.display().to_string());
    let hash = sha256_hex(digest_input.as_bytes());
    format!("{name}-jj-{}", &hash[..12])
}

/// Resolves the effective backend kind for a repository given requested and project backends.
pub fn resolve_backend(
    repo_root: &Path,
    has_git: bool,
    has_jj: bool,
    is_remote: bool,
    requested: TaskBackend,
    project_cfg: &ProjectConfig,
) -> Result<TaskBackendKind, String> {
    if is_remote {
        return Ok(TaskBackendKind::RemoteHandoff);
    }
    let effective = if requested != TaskBackend::Auto {
        requested
    } else {
        project_cfg.task.backend
    };
    let jj_bin = resolve_jj_bin();
    match effective {
        TaskBackend::Cow => {
            if !has_git {
                return Err("CoW backend requires a git repository".into());
            }
            Ok(TaskBackendKind::ApfsCow)
        }
        TaskBackend::GitWorktree => {
            if !has_git {
                return Err("git-worktree backend requires a git repository".into());
            }
            Ok(TaskBackendKind::GitWorktree)
        }
        TaskBackend::JjWorkspace => {
            if !has_jj || jj_bin.is_none() {
                return Err(
                    "jj-workspace backend requires a .jj repository and `jj` installed on PATH"
                        .into(),
                );
            }
            Ok(TaskBackendKind::JjWorkspace)
        }
        TaskBackend::Auto => {
            if has_jj && jj_bin.is_some() {
                Ok(TaskBackendKind::JjWorkspace)
            } else if has_git {
                if cfg!(target_os = "macos") && supports_clonefile(repo_root) {
                    Ok(TaskBackendKind::ApfsCow)
                } else {
                    Ok(TaskBackendKind::GitWorktree)
                }
            } else {
                Err("repository is neither a git repository nor a jj workspace".into())
            }
        }
    }
}

/// Inspects `<repo_root>/.thurm.toml` and returns trust + bootstrap details.
pub fn trust_project(path: &Path, stores: &TaskStores) -> Result<ProjectTrustInfo, String> {
    let loc = resolve_repo_location(path)?;
    let canon = loc.repo_root.display().to_string();
    let Some(bytes) = read_project_config_bytes(&loc.repo_root)? else {
        return Ok(ProjectTrustInfo {
            has_config: false,
            trusted: true,
            sha256: None,
            backend: TaskBackend::Auto,
            base: None,
            setup: Vec::new(),
            teardown: Vec::new(),
            cache_symlinks: Vec::new(),
            warnings: Vec::new(),
        });
    };
    let sha = sha256_hex(&bytes);
    let text = std::str::from_utf8(&bytes)
        .map_err(|_| format!("{PROJECT_CONFIG_FILENAME} is not valid UTF-8"))?;
    let (cfg, warnings) = parse_project_config(text)?;
    let needs_trust = !cfg.task.setup.is_empty() || !cfg.task.teardown.is_empty();
    let trusted = !needs_trust || stores.trusted.is_trusted(&canon, &sha);
    Ok(ProjectTrustInfo {
        has_config: true,
        trusted,
        sha256: Some(sha),
        backend: cfg.task.backend,
        base: cfg.task.base,
        setup: cfg.task.setup,
        teardown: cfg.task.teardown,
        cache_symlinks: cfg.task.cache_symlinks,
        warnings,
    })
}

/// Records trust for `<repo_root>/.thurm.toml` after verifying the file hash still matches
/// `expected_sha256` (defending against TOCTOU edits between preview and consent).
pub fn set_project_trusted(
    path: &Path,
    expected_sha256: &str,
    stores: &TaskStores,
) -> Result<(), String> {
    let loc = resolve_repo_location(path)?;
    let canon = loc.repo_root.display().to_string();
    let bytes = read_project_config_bytes(&loc.repo_root)?.ok_or_else(|| {
        format!(
            "no {PROJECT_CONFIG_FILENAME} found in {}",
            loc.repo_root.display()
        )
    })?;
    let actual_sha = sha256_hex(&bytes);
    if !actual_sha.eq_ignore_ascii_case(expected_sha256.trim()) {
        return Err(format!(
            "{PROJECT_CONFIG_FILENAME} changed on disk (expected {expected_sha256}, got {actual_sha}); please review again"
        ));
    }
    let text = std::str::from_utf8(&bytes)
        .map_err(|_| format!("{PROJECT_CONFIG_FILENAME} is not valid UTF-8"))?;
    let _ = parse_project_config(text)?;
    stores.trusted.set_trusted(&canon, &actual_sha)
}

fn seed() -> u64 {
    let t = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(1);
    t ^ ((std::process::id() as u64) << 32)
}

/// Creates a new local or remote task worktree, applies `cache_symlinks`, runs trusted `setup`
/// commands (rolling back on failure), and persists the [`TaskRecord`].
pub fn create_task(
    opts: &CreateTaskOptions,
    remote_host: Option<&dyn Host>,
    stores: &TaskStores,
) -> Result<TaskRecord, String> {
    let loc = resolve_repo_location(&opts.path)?;
    let canon_repo = loc.repo_root.display().to_string();

    let (project_cfg, config_sha) = match read_project_config_bytes(&loc.repo_root)? {
        Some(bytes) => {
            let sha = sha256_hex(&bytes);
            let text = std::str::from_utf8(&bytes)
                .map_err(|_| format!("{PROJECT_CONFIG_FILENAME} is not valid UTF-8"))?;
            let (cfg, _) = parse_project_config(text)?;
            (cfg, Some(sha))
        }
        None => (ProjectConfig::default(), None),
    };

    let has_hooks = !project_cfg.task.setup.is_empty() || !project_cfg.task.teardown.is_empty();
    if has_hooks && !opts.no_setup {
        let sha = config_sha
            .as_deref()
            .expect("config_sha present when hooks exist");
        let already_trusted = stores.trusted.is_trusted(&canon_repo, sha);
        if !opts.trust && !already_trusted {
            return Err(format!(
                "{PROJECT_CONFIG_FILENAME} in {} defines setup/teardown commands that are not trusted yet; pass --trust or --no-setup",
                loc.repo_root.display()
            ));
        }
    }

    let base_override = match opts.base.as_deref().or(project_cfg.task.base.as_deref()) {
        Some(b) => Some(validate_base_ref(b)?),
        None => None,
    };

    let is_remote = remote_host.is_some() && opts.host.as_deref().is_none_or(|h| h != "local");
    let backend = resolve_backend(
        &loc.repo_root,
        loc.has_git,
        loc.has_jj,
        is_remote,
        opts.backend,
        &project_cfg,
    )?;

    if let Some(ref b) = opts.branch {
        handoff::validate_branch(b)?;
    }

    // Persist trust only after pre-checks succeed and before hooks run.
    if opts.trust
        && !opts.no_setup
        && let Some(ref sha) = config_sha
    {
        stores.trusted.set_trusted(&canon_repo, sha)?;
    }

    let host_name = match remote_host {
        Some(h) if is_remote => h.name().to_owned(),
        _ => "local".to_owned(),
    };

    let mut record = match backend {
        TaskBackendKind::RemoteHandoff => {
            let host = remote_host.ok_or_else(|| "missing remote host".to_owned())?;
            if base_override.is_some() {
                return Err("--base override is not supported for remote handoff tasks".into());
            }
            let h = handoff::prepare_registered(
                host,
                &loc.repo_root,
                opts.branch.as_deref(),
                &stores.handoffs,
            )?;
            TaskRecord {
                id: h.id.clone(),
                host: host.name().to_owned(),
                repo: canon_repo.clone(),
                repo_id: h.repo_id.clone(),
                slug: h.slug.clone(),
                branch: h.branch.clone(),
                worktree: h.worktree.clone(),
                base: h.base.clone(),
                wip: h.wip,
                backend: TaskBackendKind::RemoteHandoff,
                preset: opts.preset.clone(),
                prompt: opts.prompt.clone(),
                pane: None,
                compare_group: opts.compare_group.clone(),
                handoff_id: Some(h.id),
                created: h.created,
                status: TaskStatus::Active,
                pending_cleanup: false,
            }
        }
        TaskBackendKind::GitWorktree | TaskBackendKind::ApfsCow => {
            let repo_id = handoff::repo_id(&loc.repo_root)?;
            let slug = pick_local_slug(
                &loc.repo_root,
                &repo_id,
                &host_name,
                opts.branch.as_deref(),
                &stores.tasks,
                &stores.worktrees_dir,
                None,
            )?;
            let branch = format!("agent/{slug}");
            let (base_commit, wip) = match base_override.as_deref() {
                Some(b) => {
                    let spec = format!("{b}^{{commit}}");
                    let oid = run_git_checked(
                        &loc.repo_root,
                        &["rev-parse", "--verify", "-q", "--end-of-options", &spec],
                    )
                    .map_err(|_| format!("unknown base reference {b:?}"))?;
                    (oid, false)
                }
                None => {
                    let snap = handoff::snapshot(&loc.repo_root)?;
                    (snap.commit, snap.wip)
                }
            };

            let worktree = stores.worktrees_dir.join(&repo_id).join(&slug);
            ensure_worktree_parent(&stores.worktrees_dir, &repo_id)?;

            let setup_res = match backend {
                TaskBackendKind::GitWorktree => {
                    run_git_checked(
                        &loc.repo_root,
                        &[
                            "worktree",
                            "add",
                            "-q",
                            "-b",
                            &branch,
                            worktree.to_string_lossy().as_ref(),
                            &base_commit,
                        ],
                    )?;
                    Ok(())
                }
                TaskBackendKind::ApfsCow => populate_apfs_cow_worktree(
                    &loc.repo_root,
                    &stores.worktrees_dir,
                    &repo_id,
                    &slug,
                    &branch,
                    &base_commit,
                    wip || base_override.is_some(),
                ),
                _ => unreachable!(),
            };

            if let Err(e) = setup_res {
                let _ = rollback_local_git_worktree(&loc.repo_root, &worktree, &branch, backend);
                return Err(e);
            }

            if let Err(e) =
                apply_cache_symlinks(&loc.repo_root, &worktree, &project_cfg.task.cache_symlinks)
            {
                let _ = rollback_local_git_worktree(&loc.repo_root, &worktree, &branch, backend);
                return Err(e);
            }

            TaskRecord {
                id: format!("local/{repo_id}/{slug}"),
                host: "local".into(),
                repo: canon_repo.clone(),
                repo_id,
                slug,
                branch,
                worktree: worktree.display().to_string(),
                base: base_commit,
                wip,
                backend,
                preset: opts.preset.clone(),
                prompt: opts.prompt.clone(),
                pane: None,
                compare_group: opts.compare_group.clone(),
                handoff_id: None,
                created: crate::tunnel::now_secs(),
                status: TaskStatus::Active,
                pending_cleanup: false,
            }
        }
        TaskBackendKind::JjWorkspace => {
            let jj = resolve_jj_bin()
                .ok_or_else(|| "`jj` executable not found on PATH".to_owned())?;
            let repo_id = if loc.has_git {
                handoff::repo_id(&loc.repo_root)?
            } else {
                jj_repo_id(&jj, &loc.repo_root)
            };
            let slug = pick_local_slug(
                &loc.repo_root,
                &repo_id,
                &host_name,
                opts.branch.as_deref(),
                &stores.tasks,
                &stores.worktrees_dir,
                Some(&jj),
            )?;
            let branch = format!("agent/{slug}");
            let worktree = stores.worktrees_dir.join(&repo_id).join(&slug);
            ensure_worktree_parent(&stores.worktrees_dir, &repo_id)?;

            let wt_str = worktree.to_string_lossy().into_owned();
            let mut args = vec!["workspace", "add", "--name", &slug];
            if let Some(ref b) = base_override {
                args.push("--revision");
                args.push(b.as_str());
            }
            args.push(&wt_str);
            if let Err(e) = run_jj_checked(&jj, &loc.repo_root, &args, GIT_OP_TIMEOUT) {
                let _ = remove_dir_all_nofollow(&worktree);
                return Err(format!("jj workspace add failed: {e}"));
            }

            let base_commit = run_jj_checked(
                &jj,
                &worktree,
                &["log", "-r", "@-", "--no-graph", "-T", "commit_id"],
                GIT_PROBE_TIMEOUT,
            )
            .ok()
            .filter(|s| !s.is_empty())
            .or_else(|| {
                run_jj_checked(
                    &jj,
                    &worktree,
                    &["log", "-r", "root()", "--no-graph", "-T", "commit_id"],
                    GIT_PROBE_TIMEOUT,
                )
                .ok()
            })
            .unwrap_or_default();

            if let Err(e) =
                apply_cache_symlinks(&loc.repo_root, &worktree, &project_cfg.task.cache_symlinks)
            {
                let _ = run_jj_checked(&jj, &loc.repo_root, &["workspace", "forget", &slug], GIT_PROBE_TIMEOUT);
                let _ = remove_dir_all_nofollow(&worktree);
                return Err(e);
            }

            TaskRecord {
                id: format!("local/{repo_id}/{slug}"),
                host: "local".into(),
                repo: canon_repo.clone(),
                repo_id,
                slug,
                branch,
                worktree: wt_str,
                base: base_commit,
                wip: false,
                backend: TaskBackendKind::JjWorkspace,
                preset: opts.preset.clone(),
                prompt: opts.prompt.clone(),
                pane: None,
                compare_group: opts.compare_group.clone(),
                handoff_id: None,
                created: crate::tunnel::now_secs(),
                status: TaskStatus::Active,
                pending_cleanup: false,
            }
        }
    };

    if !opts.no_setup && !project_cfg.task.setup.is_empty() {
        let hook_res = if record.backend == TaskBackendKind::RemoteHandoff {
            let host = remote_host.ok_or_else(|| "missing remote host".to_owned())?;
            run_hook_commands_remote(host, &project_cfg.task.setup, &record)
                .map_err(|e| e.to_string())
        } else {
            run_hook_commands_local(&project_cfg.task.setup, &record)
        };
        if let Err(e) = hook_res {
            let _ = rollback_task_on_failure(&record, remote_host, stores);
            return Err(format!("setup command failed: {e}"));
        }
    }

    if let Err(e) = stores.tasks.put(&record) {
        let _ = rollback_task_on_failure(&record, remote_host, stores);
        return Err(format!(
            "cannot record task in {}: {e}",
            stores.tasks.path.display()
        ));
    }

    // Reconcile stale remote records cleanly.
    let _ = stores.tasks.reconcile_handoffs(&stores.handoffs);
    record.pending_cleanup = false;
    Ok(record)
}

fn rollback_task_on_failure(
    record: &TaskRecord,
    remote_host: Option<&dyn Host>,
    stores: &TaskStores,
) -> Result<(), String> {
    match record.backend {
        TaskBackendKind::RemoteHandoff => {
            if let Some(host) = remote_host
                && let Some(ref hid) = record.handoff_id
                && let Some(mut h) = stores.handoffs.get(hid)
            {
                let _ = handoff::cleanup(host, &mut h, true);
                let _ = stores.handoffs.remove(hid);
            }
        }
        TaskBackendKind::GitWorktree | TaskBackendKind::ApfsCow => {
            rollback_local_git_worktree(
                Path::new(&record.repo),
                Path::new(&record.worktree),
                &record.branch,
                record.backend,
            )?;
        }
        TaskBackendKind::JjWorkspace => {
            if let Some(jj) = resolve_jj_bin() {
                let _ = run_jj_checked(
                    &jj,
                    Path::new(&record.repo),
                    &["workspace", "forget", &record.slug],
                    GIT_PROBE_TIMEOUT,
                );
            }
            let _ = remove_dir_all_nofollow(Path::new(&record.worktree));
        }
    }
    Ok(())
}

fn rollback_local_git_worktree(
    repo: &Path,
    worktree: &Path,
    branch: &str,
    backend: TaskBackendKind,
) -> Result<(), String> {
    match backend {
        TaskBackendKind::GitWorktree => {
            let _ = run_git_checked(
                repo,
                &[
                    "worktree",
                    "remove",
                    "--force",
                    worktree.to_string_lossy().as_ref(),
                ],
            );
            let _ = remove_dir_all_nofollow(worktree);
            let _ = run_git_checked(repo, &["worktree", "prune"]);
            let _ = run_git_checked(repo, &["branch", "-D", branch]);
        }
        TaskBackendKind::ApfsCow => {
            let _ = remove_dir_all_nofollow(worktree);
        }
        _ => {}
    }
    Ok(())
}

fn ensure_worktree_parent(worktrees_dir: &Path, repo_id: &str) -> Result<(), String> {
    std::fs::create_dir_all(worktrees_dir)
        .map_err(|e| format!("cannot create {}: {e}", worktrees_dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(worktrees_dir, std::fs::Permissions::from_mode(0o700));
    }
    let _ = ensure_dirs_nofollow_within(worktrees_dir, repo_id)?;
    Ok(())
}

fn pick_local_slug(
    repo_root: &Path,
    repo_id: &str,
    host: &str,
    branch: Option<&str>,
    tasks: &TaskRegistry,
    worktrees_dir: &Path,
    jj: Option<&Path>,
) -> Result<String, String> {
    let mut taken: Vec<String> = tasks
        .list()
        .into_iter()
        .filter(|t| t.host == host && t.repo_id == repo_id)
        .map(|t| t.slug)
        .collect();
    if let Ok(entries) = std::fs::read_dir(worktrees_dir.join(repo_id)) {
        for e in entries.flatten() {
            if let Some(name) = e.file_name().to_str() {
                taken.push(name.to_owned());
            }
        }
    }
    if let Ok(refs) = run_git_checked(
        repo_root,
        &[
            "for-each-ref",
            "--format=%(refname:strip=3)",
            "refs/heads/agent/",
        ],
    ) {
        for line in refs.lines() {
            let s = line.trim();
            if !s.is_empty() {
                taken.push(s.to_owned());
            }
        }
    }
    if let Some(jj_bin) = jj
        && let Ok(ws) = run_jj_checked(jj_bin, repo_root, &["workspace", "list"], GIT_PROBE_TIMEOUT)
    {
        for line in ws.lines() {
            if let Some((name, _)) = line.split_once(':') {
                let n = name.trim();
                if !n.is_empty() {
                    taken.push(n.to_owned());
                }
            }
        }
    }
    match branch {
        Some(b) => {
            let slug = handoff::validate_branch(b)?;
            if taken.contains(&slug) {
                return Err(format!("task branch agent/{slug} already exists"));
            }
            Ok(slug)
        }
        None => Ok(handoff::pick_slug(&taken, seed())),
    }
}

fn populate_apfs_cow_worktree(
    repo_root: &Path,
    worktrees_dir: &Path,
    repo_id: &str,
    slug: &str,
    branch: &str,
    base_commit: &str,
    checkout_from_git: bool,
) -> Result<(), String> {
    let worktree = worktrees_dir.join(repo_id).join(slug);
    let _wt_fd = ensure_dirs_nofollow_within(worktrees_dir, &format!("{repo_id}/{slug}"))?;

    run_git_checked(&worktree, &["init", "-q", "-b", branch])?;
    for key in ["user.name", "user.email"] {
        if let Ok(val) = run_git_checked(repo_root, &["config", key]) {
            let trimmed = val.trim();
            if !trimmed.is_empty() && !trimmed.chars().any(|c| c.is_control()) {
                let _ = run_git_checked(&worktree, &["config", key, trimmed]);
            }
        }
    }

    let refspec = format!("{base_commit}:refs/heads/{branch}");
    run_git_checked(
        &worktree,
        &[
            "fetch",
            "--quiet",
            "--no-tags",
            "--update-head-ok",
            repo_root.to_string_lossy().as_ref(),
            &refspec,
        ],
    )?;

    // Enumerate tree entries at base_commit safely.
    let mut ls_cmd = hardened_git(repo_root);
    ls_cmd.args(["ls-tree", "-r", "-z", base_commit]);
    let ls_out = run_cmd_bounded(
        ls_cmd,
        GIT_OP_TIMEOUT,
        MAX_GIT_DIFF_BYTES,
        MAX_GIT_META_BYTES,
    )?;
    if !ls_out.success() {
        return Err(format!(
            "ls-tree failed: {}",
            ls_out.stderr_lossy().trim()
        ));
    }

    run_git_checked(&worktree, &["read-tree", base_commit])?;

    let mut secret_paths: Vec<String> = Vec::new();
    let mut regular_paths: Vec<String> = Vec::new();
    let mut other_paths: Vec<String> = Vec::new();

    for rec in ls_out.stdout.split(|b| *b == 0).filter(|s| !s.is_empty()) {
        let rec_str = String::from_utf8_lossy(rec);
        let Some((meta, rel)) = rec_str.split_once('\t') else {
            continue;
        };
        if rel.is_empty() || rel.starts_with('/') || rel.contains('\\') {
            continue;
        }
        if is_secret_path(rel) {
            secret_paths.push(rel.to_owned());
            continue;
        }
        let mode = meta.split_whitespace().next().unwrap_or("");
        if matches!(mode, "100644" | "100755") {
            regular_paths.push(rel.to_owned());
        } else {
            other_paths.push(rel.to_owned());
        }
    }

    if !checkout_from_git {
        let mut fallback_checkout = Vec::new();
        for rel in &regular_paths {
            let (parent_rel, file_name) = match rel.rsplit_once('/') {
                Some((p, f)) => (p, f),
                None => ("", rel.as_str()),
            };
            let cloned = (|| -> Result<(), String> {
                let src_dir = if parent_rel.is_empty() {
                    ensure_dirs_nofollow_within(repo_root, "")
                } else {
                    open_dir_nofollow_within(repo_root, parent_rel)
                }?;
                let dst_dir = ensure_dirs_nofollow_within(&worktree, parent_rel)?;
                clone_regular_file_nofollow(&src_dir, file_name, &dst_dir, file_name).map(|_| ())
            })();
            if cloned.is_err() {
                fallback_checkout.push(rel.clone());
            }
        }
        other_paths.extend(fallback_checkout);
    } else {
        other_paths.extend(regular_paths);
    }

    if !other_paths.is_empty() {
        let mut payload = Vec::new();
        for p in &other_paths {
            payload.extend_from_slice(p.as_bytes());
            payload.push(0);
        }
        let mut co_cmd = hardened_git(&worktree);
        co_cmd.args(["checkout-index", "-f", "-z", "--stdin"]);
        let co_out = run_cmd_bounded_with_input(
            co_cmd,
            Some(&payload),
            GIT_OP_TIMEOUT,
            MAX_GIT_META_BYTES,
            MAX_GIT_META_BYTES,
        )?;
        if !co_out.success() {
            return Err(format!(
                "checkout-index failed: {}",
                co_out.stderr_lossy().trim()
            ));
        }
    }

    if !secret_paths.is_empty() {
        let mut payload = Vec::new();
        for p in &secret_paths {
            payload.extend_from_slice(p.as_bytes());
            payload.push(0);
        }
        let mut ui_cmd = hardened_git(&worktree);
        ui_cmd.args(["update-index", "--skip-worktree", "-z", "--stdin"]);
        let ui_out = run_cmd_bounded_with_input(
            ui_cmd,
            Some(&payload),
            GIT_OP_TIMEOUT,
            MAX_GIT_META_BYTES,
            MAX_GIT_META_BYTES,
        )?;
        if !ui_out.success() {
            return Err(format!(
                "update-index --skip-worktree failed: {}",
                ui_out.stderr_lossy().trim()
            ));
        }
    }

    // Refresh stat cache for CoW-cloned files (skip-worktree entries are left untouched).
    let mut refresh = hardened_git(&worktree);
    refresh.args(["update-index", "--refresh", "-q"]);
    let _ = run_cmd_bounded(refresh, GIT_OP_TIMEOUT, MAX_GIT_META_BYTES, MAX_GIT_META_BYTES);

    Ok(())
}

/// Applies `cache_symlinks` from `repo_root` into `worktree` using `O_NOFOLLOW` directory walks.
fn apply_cache_symlinks(
    repo_root: &Path,
    worktree: &Path,
    cache_symlinks: &[String],
) -> Result<(), String> {
    for raw in cache_symlinks {
        let rel = validate_cache_symlink_rel_path(raw)?;
        let src_dir_fd = match open_dir_nofollow_within(repo_root, &rel) {
            Ok(fd) => fd,
            Err(e) => {
                if e.starts_with("refusing to traverse symlink") {
                    return Err(e);
                }
                // Cache directory does not exist yet in the main repo (e.g. cold `target`).
                if std::fs::symlink_metadata(repo_root.join(&rel)).is_err() {
                    continue;
                }
                return Err(e);
            }
        };
        drop(src_dir_fd);

        let (parent_rel, link_name) = match rel.rsplit_once('/') {
            Some((p, n)) => (p, n),
            None => ("", rel.as_str()),
        };
        let dst_parent_fd = ensure_dirs_nofollow_within(worktree, parent_rel)?;
        if entry_exists_nofollow(&dst_parent_fd, link_name)? {
            return Err(format!(
                "cache_symlinks target {} already exists in worktree",
                rel
            ));
        }
        let target = repo_root.join(&rel);
        symlinkat_file(&target, &dst_parent_fd, link_name)?;
    }
    Ok(())
}

fn validate_no_nul(name: &str, value: &str) -> Result<(), String> {
    if value.contains('\0') {
        return Err(format!("{name} contains a NUL byte"));
    }
    Ok(())
}

fn posix_sh_single_quote(s: &str) -> Result<String, String> {
    if s.contains('\0') {
        return Err("value contains NUL byte".into());
    }
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for ch in s.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    Ok(out)
}

fn run_hook_commands_local(commands: &[String], record: &TaskRecord) -> Result<(), String> {
    let worktree = Path::new(&record.worktree);
    for cmd_str in commands {
        validate_no_nul("hook command", cmd_str)?;
        let mut cmd = Command::new("/bin/sh");
        thurm_config::configure_command_path(&mut cmd);
        cmd.arg("-c")
            .arg(cmd_str)
            .current_dir(worktree)
            .env("THURM_TASK_ID", &record.id)
            .env("THURM_TASK_SLUG", &record.slug)
            .env("THURM_TASK_BRANCH", &record.branch)
            .env("THURM_REPO_ROOT", &record.repo)
            .env("THURM_WORKTREE", &record.worktree);
        let out = run_cmd_bounded(
            cmd,
            HOOK_TIMEOUT,
            MAX_HOOK_OUTPUT_BYTES,
            MAX_HOOK_OUTPUT_BYTES,
        )?;
        if out.timed_out {
            return Err(format!("hook timed out after {}s: {cmd_str}", HOOK_TIMEOUT.as_secs()));
        }
        if out.stdout_capped || out.stderr_capped {
            return Err(format!("hook output exceeded 1 MiB: {cmd_str}"));
        }
        if out.code != Some(0) {
            let stderr = out.stderr_lossy();
            let detail = stderr.trim();
            return Err(if detail.is_empty() {
                format!("command {cmd_str:?} exited with {:?}", out.code)
            } else {
                format!("command {cmd_str:?} failed: {detail}")
            });
        }
    }
    Ok(())
}

fn build_remote_hook_payload(cmd_str: &str, record: &TaskRecord) -> Result<Vec<u8>, String> {
    validate_no_nul("hook command", cmd_str)?;
    let q_id = posix_sh_single_quote(&record.id)?;
    let q_slug = posix_sh_single_quote(&record.slug)?;
    let q_branch = posix_sh_single_quote(&record.branch)?;
    let q_repo = posix_sh_single_quote(&record.repo)?;
    let q_wt = posix_sh_single_quote(&record.worktree)?;
    Ok(format!(
        "set -e\n\
         export THURM_TASK_ID={q_id}\n\
         export THURM_TASK_SLUG={q_slug}\n\
         export THURM_TASK_BRANCH={q_branch}\n\
         export THURM_REPO_ROOT={q_repo}\n\
         export THURM_WORKTREE={q_wt}\n\
         cd {q_wt}\n\
         {cmd_str}\n"
    )
    .into_bytes())
}

#[derive(Debug)]
enum RemoteHookError {
    Host {
        cmd: String,
        host: String,
        err: String,
    },
    Invalid(String),
}

impl std::fmt::Display for RemoteHookError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RemoteHookError::Host { cmd, host, err } => {
                write!(f, "command {cmd:?} failed on {host}: {err}")
            }
            RemoteHookError::Invalid(msg) => f.write_str(msg),
        }
    }
}

impl RemoteHookError {
    fn offline_detail(&self) -> Option<&str> {
        match self {
            RemoteHookError::Host { err, .. } if is_offline_error(err) => Some(err.as_str()),
            _ => None,
        }
    }
}

fn run_hook_commands_remote(
    host: &dyn Host,
    commands: &[String],
    record: &TaskRecord,
) -> Result<(), RemoteHookError> {
    for cmd_str in commands {
        let payload =
            build_remote_hook_payload(cmd_str, record).map_err(RemoteHookError::Invalid)?;
        host.run_with_input("/bin/sh -s", &[], Some(&payload))
            .map_err(|err| RemoteHookError::Host {
                cmd: cmd_str.clone(),
                host: host.name().to_owned(),
                err,
            })?;
    }
    Ok(())
}

pub fn list_tasks(stores: &TaskStores) -> Vec<TaskRecord> {
    stores
        .tasks
        .reconcile_handoffs(&stores.handoffs)
        .unwrap_or_else(|_| stores.tasks.list())
}

pub fn get_task(id: &str, stores: &TaskStores) -> Option<TaskRecord> {
    let _ = stores.tasks.reconcile_handoffs(&stores.handoffs);
    stores.tasks.get(id)
}

pub fn set_task_pane(
    id: &str,
    pane: Option<u64>,
    stores: &TaskStores,
) -> Result<TaskRecord, String> {
    let updated = stores
        .tasks
        .update(id, |t| t.pane = pane)?
        .ok_or_else(|| format!("task {id:?} not found"))?;
    if updated.backend == TaskBackendKind::RemoteHandoff
        && let Some(ref hid) = updated.handoff_id
    {
        let _ = stores.handoffs.update(hid, |h| h.pane = pane);
    }
    Ok(updated)
}

/// Computes the diff, commits, dirty state, and ahead count for `id`.
pub fn diff_task(
    id: &str,
    remote_host: Option<&dyn Host>,
    stores: &TaskStores,
) -> Result<TaskDiffResult, String> {
    let task = stores
        .tasks
        .get(id)
        .ok_or_else(|| format!("task {id:?} not found"))?;

    match task.backend {
        TaskBackendKind::GitWorktree | TaskBackendKind::ApfsCow => {
            let wt = Path::new(&task.worktree);
            ensure_repo_safe(wt)?;
            let status_out = run_git_checked(wt, &["status", "--porcelain", "-z"])
                .unwrap_or_default();
            let dirty = !status_out.is_empty();
            let unmerged = parse_unmerged_porcelain_z(&status_out);
            let ahead = run_git_checked(
                wt,
                &["rev-list", "--count", &format!("{}..HEAD", task.base)],
            )
            .ok()
            .and_then(|s| s.trim().parse::<u32>().ok())
            .unwrap_or(0);
            let commits = git_commits_range(wt, &format!("{}..HEAD", task.base), 20);
            let mut diff = git_diff_against_base(wt, &task.branch, &task.base, &unmerged, true)?;
            diff.files
                .retain(|f| !is_secret_path(&f.path) && !f.old_path.as_deref().is_some_and(is_secret_path));
            Ok(TaskDiffResult {
                task,
                diff,
                commits,
                dirty,
                ahead,
            })
        }
        TaskBackendKind::RemoteHandoff => {
            let host = remote_host.ok_or_else(|| {
                format!("remote host {:?} is required to diff remote task", task.host)
            })?;
            let hid = task.handoff_id.as_deref().unwrap_or(&task.id);
            let mut h = stores
                .handoffs
                .get(hid)
                .ok_or_else(|| format!("linked handoff {hid:?} not found"))?;
            let _ = handoff::fetch(host, &mut h)?;
            let _ = stores.handoffs.record_fetch(&h);
            let check = handoff::check_cleanup(host, &h).unwrap_or_default();
            let repo = Path::new(&task.repo);
            ensure_repo_safe(repo)?;
            let tracking = h.tracking_ref();
            let range = format!("{}..{}", task.base, tracking);
            let ahead = run_git_checked(repo, &["rev-list", "--count", &range])
                .ok()
                .and_then(|s| s.trim().parse::<u32>().ok())
                .unwrap_or(0);
            let commits = git_commits_range(repo, &range, 20);
            let mut diff =
                git_diff_two_refs(repo, &task.branch, &task.base, &tracking)?;
            diff.files
                .retain(|f| !is_secret_path(&f.path) && !f.old_path.as_deref().is_some_and(is_secret_path));
            Ok(TaskDiffResult {
                task,
                diff,
                commits,
                dirty: check.uncommitted,
                ahead,
            })
        }
        TaskBackendKind::JjWorkspace => {
            let jj = resolve_jj_bin()
                .ok_or_else(|| "`jj` executable not found on PATH".to_owned())?;
            let wt = Path::new(&task.worktree);
            let st = run_jj_checked(&jj, wt, &["status"], GIT_PROBE_TIMEOUT).unwrap_or_default();
            let empty_wc = run_jj_checked(
                &jj,
                wt,
                &["log", "-r", "@", "--no-graph", "-T", "empty"],
                GIT_PROBE_TIMEOUT,
            )
            .ok()
            .is_some_and(|s| s.trim() == "true");
            let dirty = !empty_wc || st.contains("Working copy changes:");

            let rev_expr = format!("{}@", task.slug);
            let mut diff_cmd = Command::new(&jj);
            thurm_config::configure_command_path(&mut diff_cmd);
            diff_cmd
                .arg("--repository")
                .arg(wt)
                .args(["diff", "--git", "-r", &rev_expr]);
            let raw_out = run_cmd_bounded(
                diff_cmd,
                GIT_OP_TIMEOUT,
                MAX_RAW_DIFF_BYTES,
                MAX_GIT_META_BYTES,
            )?;
            let mut files = Vec::new();
            let mut total_bytes = 0usize;
            let mut truncated = raw_out.stdout_capped || raw_out.timed_out;
            if raw_out.code == Some(0) || raw_out.stdout_capped {
                let raw = raw_out.stdout_lossy();
                let slice = if raw_out.stdout_capped {
                    raw.rfind('\n').map_or("", |pos| &raw[..pos])
                } else {
                    &raw
                };
                parse_unified_diff(
                    slice,
                    &HashSet::new(),
                    &mut files,
                    &mut total_bytes,
                    &mut truncated,
                );
            }
            files.retain(|f| {
                !is_secret_path(&f.path) && !f.old_path.as_deref().is_some_and(is_secret_path)
            });

            let commits = jj_commits_range(&jj, wt, &task.base, &task.slug);
            let ahead = commits.len() as u32;
            Ok(TaskDiffResult {
                diff: GitDiff {
                    root: task.worktree.clone(),
                    branch: task.branch.clone(),
                    files,
                    truncated,
                },
                task,
                commits,
                dirty,
                ahead,
            })
        }
    }
}

/// Merges `id`'s branch/changes back into the main repository.
pub fn merge_task(
    id: &str,
    opts: &MergeTaskOptions,
    remote_host: Option<&dyn Host>,
    stores: &TaskStores,
) -> Result<TaskMergeOutcome, String> {
    let task = stores
        .tasks
        .get(id)
        .ok_or_else(|| format!("task {id:?} not found"))?;
    let repo = Path::new(&task.repo);

    if task.backend == TaskBackendKind::JjWorkspace {
        let jj = resolve_jj_bin()
            .ok_or_else(|| "`jj` executable not found on PATH".to_owned())?;
        let main_empty = run_jj_checked(
            &jj,
            repo,
            &["log", "-r", "@", "--no-graph", "-T", "empty"],
            GIT_PROBE_TIMEOUT,
        )
        .ok()
        .is_some_and(|s| s.trim() == "true");
        if !main_empty {
            return Err("main jj repository has uncommitted changes in @; commit or squash them before merging".into());
        }
        let explicit_target = opts
            .target_branch
            .as_deref()
            .map(validate_base_ref)
            .transpose()?;
        let target_label = explicit_target
            .clone()
            .unwrap_or_else(|| "@".to_owned());
        let rev_expr = format!("{}@", task.slug);
        match opts.strategy {
            MergeStrategy::Merge | MergeStrategy::FfOnly => {
                run_jj_checked(&jj, repo, &["rebase", "-r", &rev_expr, "-d", "@"], GIT_OP_TIMEOUT)
                    .map_err(|e| {
                        let _ = run_jj_checked(&jj, repo, &["op", "undo"], GIT_PROBE_TIMEOUT);
                        format!("jj rebase failed: {e}")
                    })?;
            }
            MergeStrategy::Squash => {
                run_jj_checked(
                    &jj,
                    repo,
                    &["squash", "--from", &rev_expr, "--into", "@"],
                    GIT_OP_TIMEOUT,
                )
                .map_err(|e| {
                    let _ = run_jj_checked(&jj, repo, &["op", "undo"], GIT_PROBE_TIMEOUT);
                    format!("jj squash failed: {e}")
                })?;
            }
        }
        let has_conflict = run_jj_checked(
            &jj,
            repo,
            &["log", "-r", "@", "--no-graph", "-T", "conflict"],
            GIT_PROBE_TIMEOUT,
        )
        .ok()
        .is_some_and(|s| s.trim() == "true");
        if has_conflict {
            let _ = run_jj_checked(&jj, repo, &["op", "undo"], GIT_PROBE_TIMEOUT);
            return Err("jj merge produced conflicts; aborted cleanly".into());
        }
        if let Some(ref bookmark) = explicit_target {
            run_jj_checked(
                &jj,
                repo,
                &["bookmark", "set", bookmark, "-r", "@"],
                GIT_OP_TIMEOUT,
            )?;
        }
        let commit = run_jj_checked(
            &jj,
            repo,
            &["log", "-r", "@", "--no-graph", "-T", "commit_id"],
            GIT_PROBE_TIMEOUT,
        )
        .ok();
        let _ = stores.tasks.update(id, |t| t.status = TaskStatus::Merged);
        return Ok(TaskMergeOutcome {
            merged: true,
            target_branch: target_label.clone(),
            strategy: opts.strategy,
            commit,
            message: format!("Merged jj workspace {} into {target_label}.", task.slug),
        });
    }

    ensure_repo_safe(repo)?;
    let main_dirty = !run_git_checked(repo, &["status", "--porcelain"])?.is_empty();
    if main_dirty {
        return Err(
            "main repository has uncommitted changes; commit or stash them before merging".into(),
        );
    }

    let source_ref = match task.backend {
        TaskBackendKind::GitWorktree => {
            let wt = Path::new(&task.worktree);
            ensure_repo_safe(wt)?;
            if !opts.force && !run_git_checked(wt, &["status", "--porcelain"])?.is_empty() {
                return Err(
                    "task worktree has uncommitted changes; commit them or pass --force".into(),
                );
            }
            task.branch.clone()
        }
        TaskBackendKind::ApfsCow => {
            let wt = Path::new(&task.worktree);
            ensure_repo_safe(wt)?;
            if !opts.force && !run_git_checked(wt, &["status", "--porcelain"])?.is_empty() {
                return Err(
                    "task worktree has uncommitted changes; commit them or pass --force".into(),
                );
            }
            let local_ref = format!("refs/thurm/tasks/{}", task.slug);
            let refspec = format!("refs/heads/{}:{local_ref}", task.branch);
            run_git_checked(
                repo,
                &["fetch", "--quiet", "--no-tags", &task.worktree, &refspec],
            )?;
            local_ref
        }
        TaskBackendKind::RemoteHandoff => {
            let host = remote_host.ok_or_else(|| {
                format!(
                    "remote host {:?} is required to merge remote task",
                    task.host
                )
            })?;
            let hid = task.handoff_id.as_deref().unwrap_or(&task.id);
            let mut h = stores
                .handoffs
                .get(hid)
                .ok_or_else(|| format!("linked handoff {hid:?} not found"))?;
            handoff::fetch(host, &mut h)?;
            let _ = stores.handoffs.record_fetch(&h);
            if !opts.force {
                let check = handoff::check_cleanup(host, &h)?;
                if check.uncommitted {
                    return Err(
                        "remote worktree has uncommitted changes; commit them or pass --force"
                            .into(),
                    );
                }
            }
            h.tracking_ref()
        }
        TaskBackendKind::JjWorkspace => unreachable!(),
    };

    let original_branch = run_git_checked(repo, &["rev-parse", "--abbrev-ref", "HEAD"])
        .unwrap_or_else(|_| "HEAD".to_owned());
    let original_oid = (original_branch == "HEAD")
        .then(|| run_git_checked(repo, &["rev-parse", "--verify", "HEAD"]).ok())
        .flatten();
    let mut checked_out_target = false;
    let target_branch = match opts.target_branch.as_deref() {
        Some(b) => {
            let validated = validate_base_ref(b)?;
            if validated != original_branch {
                run_git_checked(repo, &["checkout", "-q", &validated])?;
                checked_out_target = true;
            }
            validated
        }
        None => original_branch.clone(),
    };

    let merge_res = match opts.strategy {
        MergeStrategy::Merge => {
            let msg = format!("Merge task {} ({})", task.slug, task.branch);
            run_git_checked(
                repo,
                &[
                    "merge",
                    "--no-ff",
                    "--no-verify",
                    "--no-gpg-sign",
                    "-m",
                    &msg,
                    &source_ref,
                ],
            )
            .map(|_| ())
        }
        MergeStrategy::FfOnly => {
            run_git_checked(repo, &["merge", "--ff-only", &source_ref]).map(|_| ())
        }
        MergeStrategy::Squash => {
            run_git_checked(repo, &["merge", "--squash", &source_ref])?;
            let has_staged = run_git_checked(
                repo,
                &["diff", "--cached", "--quiet", "--no-ext-diff", "--no-textconv"],
            )
            .is_err();
            if has_staged {
                let msg = format!("Squash task {} ({})", task.slug, task.branch);
                run_git_checked(
                    repo,
                    &["commit", "--no-verify", "--no-gpg-sign", "-m", &msg],
                )
                .map(|_| ())
            } else {
                Ok(())
            }
        }
    };

    if let Err(e) = merge_res {
        let _ = run_git_checked(repo, &["merge", "--abort"]);
        let _ = run_git_checked(repo, &["reset", "--merge"]);
        if checked_out_target {
            if original_branch != "HEAD" {
                let _ = run_git_checked(repo, &["checkout", "-q", &original_branch]);
            } else if let Some(ref oid) = original_oid {
                let _ = run_git_checked(repo, &["checkout", "-q", "--detach", oid]);
            }
        }
        return Err(format!("merge failed (aborted cleanly): {e}"));
    }

    let commit = run_git_checked(repo, &["rev-parse", "HEAD"]).ok();
    let _ = stores.tasks.update(id, |t| t.status = TaskStatus::Merged);
    Ok(TaskMergeOutcome {
        merged: true,
        target_branch: target_branch.clone(),
        strategy: opts.strategy,
        commit,
        message: format!("Merged {} into {target_branch}.", task.branch),
    })
}

/// Cleans up a task worktree, verifying clean/merged state (unless `force`), running TOCTOU-safe
/// trusted `teardown` hooks from `<repo_root>/.thurm.toml`, and removing the record.
pub fn cleanup_task(
    id: &str,
    opts: &CleanupTaskOptions,
    remote_host: Option<&dyn Host>,
    stores: &TaskStores,
) -> Result<CleanupOutcome, String> {
    let task = stores
        .tasks
        .get(id)
        .ok_or_else(|| format!("task {id:?} not found"))?;
    let repo = Path::new(&task.repo);
    let wt = Path::new(&task.worktree);

    let mut teardown_cmds: Vec<String> = Vec::new();
    let mut teardown_warning: Option<String> = None;

    if task.backend != TaskBackendKind::RemoteHandoff {
        // Pre-check uncommitted/unmerged work before running teardown or deletion.
        match task.backend {
            TaskBackendKind::GitWorktree => {
                ensure_repo_safe(repo)?;
                if wt.exists() {
                    ensure_repo_safe(wt)?;
                    if !opts.force {
                        if !run_git_checked(wt, &["status", "--porcelain"])?.is_empty() {
                            return Err(
                                "worktree has uncommitted changes; commit them or pass --force"
                                    .into(),
                            );
                        }
                        if task.status != TaskStatus::Merged {
                            let branch_oid =
                                run_git_checked(repo, &["rev-parse", "-q", "--verify", &task.branch])
                                    .unwrap_or_default();
                            if branch_oid != task.base {
                                let ahead = run_git_checked(
                                    repo,
                                    &["rev-list", "--count", &format!("HEAD..{}", task.branch)],
                                )
                                .ok()
                                .and_then(|s| s.trim().parse::<u32>().ok())
                                .unwrap_or(0);
                                if ahead > 0 {
                                    return Err(format!(
                                        "branch {} has {ahead} unmerged commit(s); merge or pass --force",
                                        task.branch
                                    ));
                                }
                            }
                        }
                    }
                }
            }
            TaskBackendKind::ApfsCow => {
                ensure_repo_safe(repo)?;
                if wt.exists() {
                    ensure_repo_safe(wt)?;
                    if !opts.force {
                        if !run_git_checked(wt, &["status", "--porcelain"])?.is_empty() {
                            return Err(
                                "worktree has uncommitted changes; commit them or pass --force"
                                    .into(),
                            );
                        }
                        if task.status != TaskStatus::Merged
                            && let Ok(wt_head) =
                                run_git_checked(wt, &["rev-parse", "-q", "--verify", "HEAD"])
                            && wt_head != task.base
                        {
                            let mut mb = hardened_git(repo);
                            mb.args(["merge-base", "--is-ancestor", &wt_head, "HEAD"]);
                            let is_merged = run_cmd_bounded(
                                mb,
                                GIT_PROBE_TIMEOUT,
                                MAX_GIT_META_BYTES,
                                MAX_GIT_META_BYTES,
                            )
                            .is_ok_and(|o| o.code == Some(0));
                            if !is_merged {
                                let ahead = run_git_checked(
                                    wt,
                                    &["rev-list", "--count", &format!("{}..HEAD", task.base)],
                                )
                                .ok()
                                .and_then(|s| s.trim().parse::<u32>().ok())
                                .unwrap_or(1);
                                return Err(format!(
                                    "worktree has {ahead} unmerged commit(s); merge or pass --force"
                                ));
                            }
                        }
                    }
                }
            }
            TaskBackendKind::JjWorkspace => {
                let jj = resolve_jj_bin()
                    .ok_or_else(|| "`jj` executable not found on PATH".to_owned())?;
                if wt.exists() && !opts.force && task.status != TaskStatus::Merged {
                    let st =
                        run_jj_checked(&jj, wt, &["status"], GIT_PROBE_TIMEOUT).unwrap_or_default();
                    if st.contains("Working copy changes:") {
                        return Err(
                            "jj workspace has uncommitted changes; commit them or pass --force"
                                .into(),
                        );
                    }
                    let rev = format!("{}@ & ~empty()", task.slug);
                    let unmerged = run_jj_checked(
                        &jj,
                        wt,
                        &["log", "-r", &rev, "--no-graph", "-T", "commit_id"],
                        GIT_PROBE_TIMEOUT,
                    )
                    .unwrap_or_default();
                    if !unmerged.trim().is_empty() {
                        return Err(format!(
                            "jj workspace {} has non-empty unmerged commit(s); merge or pass --force",
                            task.slug
                        ));
                    }
                }
            }
            TaskBackendKind::RemoteHandoff => unreachable!(),
        }
    }

    // TOCTOU-safe teardown verification: ALWAYS read from <repo_root>/.thurm.toml, never <worktree>.
    if opts.run_teardown
        && let Some(bytes) = read_project_config_bytes(repo)?
    {
        let sha = sha256_hex(&bytes);
        let text = std::str::from_utf8(&bytes)
            .map_err(|_| format!("{PROJECT_CONFIG_FILENAME} is not valid UTF-8"))?;
        let (cfg, _) = parse_project_config(text)?;
        if !cfg.task.teardown.is_empty() {
            let canon_repo = std::fs::canonicalize(repo)
                .map(|p| p.display().to_string())
                .unwrap_or_else(|_| task.repo.clone());
            if stores.trusted.is_trusted(&canon_repo, &sha) {
                teardown_cmds = cfg.task.teardown;
            } else if opts.force {
                teardown_warning = Some(format!(
                    "skipped untrusted {PROJECT_CONFIG_FILENAME} teardown commands"
                ));
            } else {
                return Err(format!(
                    "refusing to run untrusted {PROJECT_CONFIG_FILENAME} teardown commands (config changed or never trusted); pass --force or --no-teardown"
                ));
            }
        }
    }

    if !teardown_cmds.is_empty() {
        if task.backend == TaskBackendKind::RemoteHandoff {
            let host = remote_host.ok_or_else(|| {
                format!(
                    "remote host {:?} is required to run teardown on remote task",
                    task.host
                )
            })?;
            if let Err(e) = run_hook_commands_remote(host, &teardown_cmds, &task) {
                if opts.defer_on_offline
                    && !opts.force
                    && let Some(raw_err) = e.offline_detail()
                {
                    return defer_remote_cleanup(&task, host.name(), raw_err, stores);
                }
                if !opts.force {
                    return Err(format!("teardown command failed: {e}"));
                }
                teardown_warning = Some(format!("teardown failed (forced cleanup): {e}"));
            }
        } else if wt.exists()
            && let Err(e) = run_hook_commands_local(&teardown_cmds, &task)
        {
            if !opts.force {
                return Err(format!("teardown command failed: {e}"));
            }
            teardown_warning = Some(format!("teardown failed (forced cleanup): {e}"));
        }
    }

    let mut outcome = match task.backend {
        TaskBackendKind::GitWorktree => {
            if wt.exists() {
                let mut args = vec!["worktree", "remove"];
                if opts.force {
                    args.push("--force");
                }
                let wt_str = wt.to_string_lossy().into_owned();
                args.push(&wt_str);
                if run_git_checked(repo, &args).is_err() {
                    remove_dir_all_nofollow(wt)?;
                }
            }
            let _ = run_git_checked(repo, &["worktree", "prune"]);
            let merged = {
                let mut mb = hardened_git(repo);
                mb.args(["merge-base", "--is-ancestor", &task.branch, "HEAD"]);
                run_cmd_bounded(mb, GIT_PROBE_TIMEOUT, MAX_GIT_META_BYTES, MAX_GIT_META_BYTES)
                    .is_ok_and(|o| o.code == Some(0))
            };
            let branch_deleted = if merged {
                run_git_checked(repo, &["branch", "-d", &task.branch]).is_ok()
            } else if opts.force || task.status == TaskStatus::Merged {
                run_git_checked(repo, &["branch", "-D", &task.branch]).is_ok()
            } else {
                false
            };
            CleanupOutcome {
                branch_deleted,
                message: if branch_deleted {
                    format!("Removed worktree and branch {}.", task.branch)
                } else {
                    format!("Removed worktree; {} kept (unmerged).", task.branch)
                },
                deferred: false,
            }
        }
        TaskBackendKind::ApfsCow => {
            let branch_deleted = if wt.exists() {
                task.status == TaskStatus::Merged
                    || run_git_checked(wt, &["rev-parse", "-q", "--verify", "HEAD"])
                        .ok()
                        .is_some_and(|wt_head| {
                            let mut mb = hardened_git(repo);
                            mb.args(["merge-base", "--is-ancestor", &wt_head, "HEAD"]);
                            run_cmd_bounded(
                                mb,
                                GIT_PROBE_TIMEOUT,
                                MAX_GIT_META_BYTES,
                                MAX_GIT_META_BYTES,
                            )
                            .is_ok_and(|o| o.code == Some(0))
                        })
            } else {
                false
            };
            remove_dir_all_nofollow(wt)?;
            let _ = run_git_checked(
                repo,
                &["update-ref", "-d", &format!("refs/thurm/tasks/{}", task.slug)],
            );
            CleanupOutcome {
                branch_deleted,
                message: format!("Removed APFS CoW worktree for {}.", task.slug),
                deferred: false,
            }
        }
        TaskBackendKind::JjWorkspace => {
            let jj = resolve_jj_bin()
                .ok_or_else(|| "`jj` executable not found on PATH".to_owned())?;
            let _ = run_jj_checked(
                &jj,
                repo,
                &["workspace", "forget", &task.slug],
                GIT_PROBE_TIMEOUT,
            );
            remove_dir_all_nofollow(wt)?;
            CleanupOutcome {
                branch_deleted: true,
                message: format!("Removed jj workspace {}.", task.slug),
                deferred: false,
            }
        }
        TaskBackendKind::RemoteHandoff => {
            let host = remote_host.ok_or_else(|| {
                format!(
                    "remote host {:?} is required to clean up remote task",
                    task.host
                )
            })?;
            let hid = task.handoff_id.as_deref().unwrap_or(&task.id);
            let mut h = stores
                .handoffs
                .get(hid)
                .ok_or_else(|| format!("linked handoff {hid:?} not found"))?;
            match handoff::cleanup(host, &mut h, opts.force) {
                Ok(out) => {
                    let _ = stores.handoffs.remove(hid);
                    out
                }
                Err(e) if opts.defer_on_offline && is_offline_error(&e) => {
                    return defer_remote_cleanup(&task, host.name(), &e, stores);
                }
                Err(e) => return Err(e),
            }
        }
    };

    if let Some(w) = teardown_warning {
        outcome.message = format!("{} ({w})", outcome.message);
    }
    stores.tasks.remove(id)?;
    Ok(outcome)
}

fn defer_remote_cleanup(
    task: &TaskRecord,
    host_name: &str,
    err: &str,
    stores: &TaskStores,
) -> Result<CleanupOutcome, String> {
    let hid = task.handoff_id.as_deref().unwrap_or(&task.id);
    if stores.handoffs.update(hid, |x| x.pending_cleanup = true)?.is_none() {
        return Err(format!("linked handoff {hid:?} not found"));
    }
    stores.tasks.update(&task.id, |t| t.pending_cleanup = true)?;
    Ok(CleanupOutcome {
        branch_deleted: false,
        message: format!(
            "Deferred cleanup for {} (host {host_name} unreachable: {err}).",
            task.slug
        ),
        deferred: true,
    })
}

fn is_offline_error(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    lower.contains("unreachable")
        || lower.contains("timed out")
        || lower.contains("connection refused")
        || lower.contains("connection closed")
        || lower.contains("could not resolve hostname")
        || lower.contains("no route to host")
        || lower.contains("offline")
}

// --- Diff & Commit Helpers (bounded identically to `crates/thurm-daemon/src/git.rs`) ---

fn git_commits_range(repo: &Path, range: &str, limit: u32) -> Vec<GitCommitInfo> {
    let count = limit.clamp(1, 50).to_string();
    let mut cmd = hardened_git(repo);
    cmd.args([
        "log",
        "-n",
        &count,
        "--format=%H%x1f%h%x1f%s%x1f%an%x1f%ct%x1e",
        range,
    ]);
    let Ok(out) = run_cmd_bounded(cmd, GIT_OP_TIMEOUT, MAX_RAW_DIFF_BYTES, MAX_GIT_META_BYTES)
    else {
        return Vec::new();
    };
    if out.code != Some(0) && !out.stdout_capped {
        return Vec::new();
    }
    let raw = out.stdout_lossy();
    let slice = if out.stdout_capped {
        match raw.rfind('\x1e') {
            Some(pos) => &raw[..pos],
            None => "",
        }
    } else {
        &raw
    };
    let mut commits = Vec::new();
    for rec in slice.split('\x1e') {
        let rec = rec.trim_matches(|c| c == '\n' || c == '\r');
        if rec.is_empty() {
            continue;
        }
        let mut fields = rec.splitn(5, '\x1f');
        let (Some(oid), Some(short_oid), Some(summary), Some(author), Some(ts)) = (
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
        ) else {
            continue;
        };
        if oid.is_empty() {
            continue;
        }
        commits.push(GitCommitInfo {
            oid: oid.to_owned(),
            short_oid: short_oid.to_owned(),
            summary: summary.to_owned(),
            author: author.to_owned(),
            timestamp: ts.trim().parse::<u64>().unwrap_or(0),
        });
    }
    commits
}

fn jj_commits_range(jj: &Path, wt: &Path, base: &str, slug: &str) -> Vec<GitCommitInfo> {
    let rev = if base.trim().is_empty() {
        format!("{slug}@")
    } else {
        format!("{base}..{slug}@")
    };
    let Ok(raw) = run_jj_checked(
        jj,
        wt,
        &[
            "log",
            "-r",
            &rev,
            "--no-graph",
            "-T",
            "commit_id ++ \"\\x1f\" ++ commit_id.short() ++ \"\\x1f\" ++ description.first_line() ++ \"\\x1f\" ++ author.name() ++ \"\\x1f\" ++ author.timestamp().unix() ++ \"\\x1e\"",
        ],
        GIT_PROBE_TIMEOUT,
    ) else {
        return Vec::new();
    };
    let mut commits = Vec::new();
    for rec in raw.split('\x1e') {
        let rec = rec.trim_matches(|c| c == '\n' || c == '\r');
        if rec.is_empty() {
            continue;
        }
        let mut fields = rec.splitn(5, '\x1f');
        let (Some(oid), Some(short_oid), Some(summary), Some(author), Some(ts)) = (
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
        ) else {
            continue;
        };
        if oid.is_empty() {
            continue;
        }
        commits.push(GitCommitInfo {
            oid: oid.to_owned(),
            short_oid: short_oid.to_owned(),
            summary: summary.to_owned(),
            author: author.to_owned(),
            timestamp: ts.trim().parse::<u64>().unwrap_or(0),
        });
    }
    commits
}

fn git_diff_two_refs(
    repo: &Path,
    branch: &str,
    base: &str,
    head_ref: &str,
) -> Result<GitDiff, String> {
    let range = format!("{base}..{head_ref}");
    git_diff_against_base(repo, branch, &range, &HashSet::new(), false)
}

fn git_diff_against_base(
    root: &Path,
    branch: &str,
    base_spec: &str,
    unmerged: &HashSet<String>,
    include_untracked: bool,
) -> Result<GitDiff, String> {
    let mut files = Vec::new();
    let mut total_bytes = 0usize;
    let mut truncated = false;

    let mut excluded_specs: Vec<String> = Vec::new();
    let mut oversized_files: Vec<GitDiffFile> = Vec::new();

    let mut numstat_cmd = hardened_git(root);
    numstat_cmd.args([
        "diff",
        "--numstat",
        "-z",
        "--no-ext-diff",
        "--no-textconv",
        "-M",
        base_spec,
    ]);
    if let Ok(ns_out) = run_cmd_bounded(
        numstat_cmd,
        GIT_OP_TIMEOUT,
        MAX_RAW_DIFF_BYTES,
        MAX_GIT_META_BYTES,
    ) && (ns_out.code == Some(0) || ns_out.stdout_capped)
    {
        let raw = ns_out.stdout_lossy();
        let slice = if ns_out.stdout_capped {
            truncated = true;
            trim_incomplete_nul_record(&raw)
        } else {
            &raw
        };
        for entry in parse_numstat_z(slice) {
            if entry.added.saturating_add(entry.removed) > MAX_NUMSTAT_LINES_PER_FILE {
                truncated = true;
                excluded_specs.push(format!(":(exclude,literal){}", entry.path));
                if let Some(ref old) = entry.old_path {
                    excluded_specs.push(format!(":(exclude,literal){old}"));
                }
                let status = if unmerged.contains(&entry.path) {
                    GitFileStatus::Unmerged
                } else if entry.old_path.is_some() {
                    GitFileStatus::Renamed
                } else {
                    GitFileStatus::Modified
                };
                oversized_files.push(GitDiffFile {
                    path: entry.path,
                    old_path: entry.old_path,
                    status,
                    added: entry.added,
                    removed: entry.removed,
                    patch: String::new(),
                    binary: entry.binary,
                    truncated: true,
                });
            }
        }
    }

    let mut diff_cmd = hardened_git(root);
    diff_cmd.args([
        "diff",
        "--no-ext-diff",
        "--no-textconv",
        "--no-color",
        "-M",
        "-U3",
        base_spec,
        "--",
        ".",
    ]);
    for spec in &excluded_specs {
        diff_cmd.arg(spec);
    }
    diff_cmd.args(handoff::SECRET_PATHSPECS);

    if let Ok(diff_out) = run_cmd_bounded(
        diff_cmd,
        GIT_OP_TIMEOUT,
        MAX_RAW_DIFF_BYTES,
        MAX_GIT_META_BYTES,
    ) && (diff_out.code == Some(0) || diff_out.stdout_capped)
    {
        let raw = diff_out.stdout_lossy();
        let slice = if diff_out.stdout_capped {
            truncated = true;
            raw.rfind('\n').map_or("", |pos| &raw[..pos])
        } else {
            &raw
        };
        parse_unified_diff(slice, unmerged, &mut files, &mut total_bytes, &mut truncated);
    }

    for entry in oversized_files {
        if files.len() >= MAX_DIFF_FILES {
            truncated = true;
            break;
        }
        if !files.iter().any(|f| f.path == entry.path) {
            files.push(entry);
        }
    }

    if include_untracked {
        let mut ls_cmd = hardened_git(root);
        ls_cmd.args(["ls-files", "--others", "--exclude-standard", "-z"]);
        if let Ok(ls_out) = run_cmd_bounded(
            ls_cmd,
            GIT_OP_TIMEOUT,
            MAX_RAW_DIFF_BYTES,
            MAX_GIT_META_BYTES,
        ) && (ls_out.code == Some(0) || ls_out.stdout_capped)
        {
            let raw = ls_out.stdout_lossy();
            let slice = if ls_out.stdout_capped {
                truncated = true;
                trim_incomplete_nul_record(&raw)
            } else {
                &raw
            };
            for rel in slice.split('\0').filter(|s| !s.is_empty()) {
                if is_secret_path(rel) {
                    continue;
                }
                if files.len() >= MAX_DIFF_FILES {
                    truncated = true;
                    break;
                }
                if files.iter().any(|f| f.path == rel) {
                    continue;
                }
                files.push(untracked_file_diff(
                    root,
                    rel,
                    &mut total_bytes,
                    &mut truncated,
                ));
            }
        }
    }

    Ok(GitDiff {
        root: root.display().to_string(),
        branch: branch.to_owned(),
        files,
        truncated,
    })
}

fn trim_incomplete_nul_record(raw: &str) -> &str {
    match raw.rfind('\0') {
        Some(pos) => &raw[..pos],
        None => "",
    }
}

fn parse_unmerged_porcelain_z(raw: &str) -> HashSet<String> {
    let mut out = HashSet::new();
    let mut parts = raw.split('\0');
    while let Some(entry) = parts.next() {
        let bytes = entry.as_bytes();
        if bytes.len() < 4 || bytes[2] != b' ' {
            continue;
        }
        let (x, y) = (bytes[0], bytes[1]);
        let path = &entry[3..];
        if matches!(x, b'R' | b'C') || matches!(y, b'R' | b'C') {
            let _ = parts.next();
        }
        if matches!((x, y), (b'U', _) | (_, b'U') | (b'A', b'A') | (b'D', b'D')) {
            out.insert(path.to_owned());
        }
    }
    out
}

struct NumstatEntry {
    path: String,
    old_path: Option<String>,
    added: u32,
    removed: u32,
    binary: bool,
}

fn parse_numstat_z(raw: &str) -> Vec<NumstatEntry> {
    let mut out = Vec::new();
    let mut parts = raw.split('\0');
    while let Some(head) = parts.next() {
        if head.is_empty() {
            continue;
        }
        let mut fields = head.splitn(3, '\t');
        let (Some(a_str), Some(r_str), Some(path_part)) =
            (fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        let binary = a_str == "-" && r_str == "-";
        let added = a_str.parse::<u32>().unwrap_or(0);
        let removed = r_str.parse::<u32>().unwrap_or(0);
        let (old_path, path) = if path_part.is_empty() {
            let Some(old) = parts.next() else { break };
            let Some(new) = parts.next() else { break };
            (Some(old.to_owned()), new.to_owned())
        } else {
            (None, path_part.to_owned())
        };
        if !path.is_empty() {
            out.push(NumstatEntry {
                path,
                old_path,
                added,
                removed,
                binary,
            });
        }
    }
    out
}

fn parse_unified_diff(
    raw: &str,
    unmerged: &HashSet<String>,
    out: &mut Vec<GitDiffFile>,
    total_bytes: &mut usize,
    total_truncated: &mut bool,
) {
    let mut starts = Vec::new();
    let bytes = raw.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if (i == 0 || bytes[i - 1] == b'\n')
            && (raw[i..].starts_with("diff --git ")
                || raw[i..].starts_with("diff --cc ")
                || raw[i..].starts_with("diff --combined "))
        {
            starts.push(i);
        }
        match raw[i..].find('\n') {
            Some(nl) => i += nl + 1,
            None => break,
        }
    }
    for idx in 0..starts.len() {
        if out.len() >= MAX_DIFF_FILES {
            *total_truncated = true;
            break;
        }
        let chunk_start = starts[idx];
        let chunk_end = starts.get(idx + 1).copied().unwrap_or(raw.len());
        if let Some(file) =
            parse_file_chunk(&raw[chunk_start..chunk_end], unmerged, total_bytes, total_truncated)
        {
            out.push(file);
        }
    }
}

fn parse_file_chunk(
    chunk: &str,
    unmerged: &HashSet<String>,
    total_bytes: &mut usize,
    total_truncated: &mut bool,
) -> Option<GitDiffFile> {
    let mut lines = chunk.lines();
    let header = lines.next()?;
    let is_combined = header.starts_with("diff --cc ") || header.starts_with("diff --combined ");
    let (hdr_old, hdr_new) = if let Some(path) = header
        .strip_prefix("diff --cc ")
        .or_else(|| header.strip_prefix("diff --combined "))
    {
        let p = unquote_git_path(path);
        (Some(p.clone()), Some(p))
    } else {
        parse_diff_git_header(header)
    };

    let mut status = if is_combined {
        GitFileStatus::Unmerged
    } else {
        GitFileStatus::Modified
    };
    let mut old_path: Option<String> = None;
    let mut new_path: Option<String> = None;
    let mut old_mode: Option<&str> = None;
    let mut new_mode: Option<&str> = None;
    let mut binary = false;
    let mut added = 0u32;
    let mut removed = 0u32;
    let mut in_hunk = false;
    let mut patch_start: Option<usize> = None;

    let mut offset = header.len();
    if chunk.as_bytes().get(offset) == Some(&b'\n') {
        offset += 1;
    }

    for line in lines {
        if !in_hunk {
            if line.starts_with("new file mode ") {
                status = GitFileStatus::Added;
            } else if line.starts_with("deleted file mode ") {
                status = GitFileStatus::Deleted;
            } else if let Some(m) = line.strip_prefix("old mode ") {
                old_mode = Some(m.trim());
            } else if let Some(m) = line.strip_prefix("new mode ") {
                new_mode = Some(m.trim());
            } else if let Some(from) = line.strip_prefix("rename from ") {
                status = GitFileStatus::Renamed;
                old_path = Some(unquote_git_path(from));
            } else if let Some(to) = line.strip_prefix("rename to ") {
                status = GitFileStatus::Renamed;
                new_path = Some(unquote_git_path(to));
            } else if let Some(from) = line.strip_prefix("copy from ") {
                status = GitFileStatus::Copied;
                old_path = Some(unquote_git_path(from));
            } else if let Some(to) = line.strip_prefix("copy to ") {
                status = GitFileStatus::Copied;
                new_path = Some(unquote_git_path(to));
            } else if let Some(p) = line.strip_prefix("--- ") {
                if p != "/dev/null" {
                    let clean = unquote_git_path(p);
                    old_path.get_or_insert_with(|| {
                        clean.strip_prefix("a/").unwrap_or(&clean).to_owned()
                    });
                }
            } else if let Some(p) = line.strip_prefix("+++ ") {
                if p != "/dev/null" {
                    let clean = unquote_git_path(p);
                    new_path.get_or_insert_with(|| {
                        clean.strip_prefix("b/").unwrap_or(&clean).to_owned()
                    });
                }
            } else if line.starts_with("Binary files ") || line == "GIT binary patch" {
                binary = true;
            } else if line.starts_with("@@ ") || line.starts_with("@@@ ") {
                in_hunk = true;
                patch_start = Some(offset);
            }
        } else if line.starts_with('+') {
            added += 1;
        } else if line.starts_with('-') {
            removed += 1;
        }
        offset += line.len();
        if chunk.as_bytes().get(offset) == Some(&b'\n') {
            offset += 1;
        }
    }

    if status == GitFileStatus::Modified
        && let (Some(om), Some(nm)) = (old_mode, new_mode)
        && om.get(..2) != nm.get(..2)
    {
        status = GitFileStatus::TypeChanged;
    }

    let path = match status {
        GitFileStatus::Deleted => old_path.clone().or(hdr_old.clone()).unwrap_or_default(),
        _ => new_path
            .or(hdr_new)
            .or_else(|| old_path.clone())
            .unwrap_or_default(),
    };
    if path.is_empty() {
        return None;
    }
    if unmerged.contains(&path) {
        status = GitFileStatus::Unmerged;
    }
    let old_path = if matches!(status, GitFileStatus::Renamed | GitFileStatus::Copied) {
        old_path.or(hdr_old).filter(|p| p != &path)
    } else {
        None
    };

    let mut file_truncated = false;
    let patch = if binary {
        String::new()
    } else if let Some(start) = patch_start {
        let raw_patch = chunk[start..].trim_end_matches('\n');
        let remaining = MAX_TOTAL_PATCH_BYTES.saturating_sub(*total_bytes);
        let budget = remaining.min(MAX_FILE_PATCH_BYTES);
        if raw_patch.len() <= budget {
            *total_bytes += raw_patch.len();
            raw_patch.to_owned()
        } else {
            file_truncated = true;
            if raw_patch.len() > remaining {
                *total_truncated = true;
            }
            let mut end = budget;
            while end > 0 && !raw_patch.is_char_boundary(end) {
                end -= 1;
            }
            if let Some(nl) = raw_patch[..end].rfind('\n') {
                end = nl;
            }
            *total_bytes += end;
            raw_patch[..end].to_owned()
        }
    } else {
        String::new()
    };

    Some(GitDiffFile {
        path,
        old_path,
        status,
        added,
        removed,
        patch,
        binary,
        truncated: file_truncated,
    })
}

fn split_diff_git_tokens(rest: &str) -> Option<(&str, &str)> {
    if rest.starts_with('"') {
        let bytes = rest.as_bytes();
        let mut i = 1;
        while i < bytes.len() {
            match bytes[i] {
                b'\\' => i += 2,
                b'"' => {
                    let first = &rest[..=i];
                    let second = rest[i + 1..].strip_prefix(' ')?.trim_start();
                    return (!second.is_empty()).then_some((first, second));
                }
                _ => i += 1,
            }
        }
        return None;
    }
    if rest.ends_with('"')
        && let Some(q) = rest.find('"')
        && let Some(before) = rest[..q].strip_suffix(' ')
    {
        return Some((before, &rest[q..]));
    }
    if rest.len() % 2 == 1 {
        let mid = rest.len() / 2;
        if rest.as_bytes().get(mid) == Some(&b' ') {
            let (left, right) = (&rest[..mid], &rest[mid + 1..]);
            if let (Some(a), Some(b)) = (left.strip_prefix("a/"), right.strip_prefix("b/"))
                && a == b
            {
                return Some((left, right));
            }
        }
    }
    rest.find(" b/").map(|idx| (&rest[..idx], &rest[idx + 1..]))
}

fn parse_diff_git_header(header: &str) -> (Option<String>, Option<String>) {
    let rest = header.strip_prefix("diff --git ").unwrap_or(header);
    let Some((raw_old, raw_new)) = split_diff_git_tokens(rest) else {
        return (None, None);
    };
    let old = unquote_git_path(raw_old);
    let new = unquote_git_path(raw_new);
    let old = old.strip_prefix("a/").unwrap_or(&old).to_owned();
    let new = new.strip_prefix("b/").unwrap_or(&new).to_owned();
    (Some(old), Some(new))
}

fn unquote_git_path(s: &str) -> String {
    let s = s.trim();
    if !(s.len() >= 2 && s.starts_with('"') && s.ends_with('"')) {
        return s.to_owned();
    }
    let bytes = &s.as_bytes()[1..s.len() - 1];
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            if i + 1 >= bytes.len() {
                out.push(b'\\');
                break;
            }
            match bytes[i + 1] {
                b'\\' => {
                    out.push(b'\\');
                    i += 2;
                }
                b'"' => {
                    out.push(b'"');
                    i += 2;
                }
                b'a' => {
                    out.push(0x07);
                    i += 2;
                }
                b'b' => {
                    out.push(0x08);
                    i += 2;
                }
                b'f' => {
                    out.push(0x0c);
                    i += 2;
                }
                b'n' => {
                    out.push(b'\n');
                    i += 2;
                }
                b'r' => {
                    out.push(b'\r');
                    i += 2;
                }
                b't' => {
                    out.push(b'\t');
                    i += 2;
                }
                b'v' => {
                    out.push(0x0b);
                    i += 2;
                }
                b'0'..=b'3'
                    if i + 3 < bytes.len()
                        && (b'0'..=b'7').contains(&bytes[i + 2])
                        && (b'0'..=b'7').contains(&bytes[i + 3]) =>
                {
                    let b = ((bytes[i + 1] - b'0') << 6)
                        | ((bytes[i + 2] - b'0') << 3)
                        | (bytes[i + 3] - b'0');
                    out.push(b);
                    i += 4;
                }
                other => {
                    out.push(b'\\');
                    out.push(other);
                    i += 2;
                }
            }
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn untracked_file_diff(
    root: &Path,
    rel: &str,
    total_bytes: &mut usize,
    total_truncated: &mut bool,
) -> GitDiffFile {
    let empty = GitDiffFile {
        path: rel.to_owned(),
        old_path: None,
        status: GitFileStatus::Untracked,
        added: 0,
        removed: 0,
        patch: String::new(),
        binary: false,
        truncated: false,
    };
    let (parent_rel, file_name) = match rel.rsplit_once('/') {
        Some((p, f)) => (p, f),
        None => ("", rel),
    };
    let Ok(parent_fd) = (if parent_rel.is_empty() {
        ensure_dirs_nofollow_within(root, "")
    } else {
        open_dir_nofollow_within(root, parent_rel)
    }) else {
        return empty;
    };
    use std::ffi::CString;
    use std::io::Read;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    let Ok(c_name) = CString::new(file_name.as_bytes()) else {
        return empty;
    };
    let raw = unsafe {
        libc::openat(
            parent_fd.as_raw_fd(),
            c_name.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if raw < 0 {
        return empty;
    }
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd.as_raw_fd(), &mut st) } != 0
        || (st.st_mode & libc::S_IFMT) != libc::S_IFREG
    {
        return empty;
    }
    let fl = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETFL) };
    if fl >= 0 && (fl & libc::O_NONBLOCK) != 0 {
        let _ = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, fl & !libc::O_NONBLOCK) };
    }
    let too_big = (st.st_size as u64) > MAX_UNTRACKED_FILE_BYTES;
    let file = std::fs::File::from(fd);
    let mut buf = Vec::new();
    let _ = file.take(MAX_UNTRACKED_FILE_BYTES).read_to_end(&mut buf);
    if buf.contains(&0) {
        return GitDiffFile {
            binary: true,
            ..empty
        };
    }
    let text = String::from_utf8_lossy(&buf);
    let lines: Vec<&str> = text.lines().collect();
    let added = lines.len() as u32;
    let mut synth = format!("@@ -0,0 +1,{added} @@\n");
    for line in lines {
        synth.push('+');
        synth.push_str(line);
        synth.push('\n');
    }
    let synth = synth.trim_end_matches('\n');
    let remaining = MAX_TOTAL_PATCH_BYTES.saturating_sub(*total_bytes);
    let budget = remaining.min(MAX_FILE_PATCH_BYTES);
    let mut file_truncated = too_big;
    let patch = if synth.len() <= budget {
        *total_bytes += synth.len();
        synth.to_owned()
    } else {
        file_truncated = true;
        if synth.len() > remaining {
            *total_truncated = true;
        }
        let mut end = budget;
        while end > 0 && !synth.is_char_boundary(end) {
            end -= 1;
        }
        if let Some(nl) = synth[..end].rfind('\n') {
            end = nl;
        }
        *total_bytes += end;
        synth[..end].to_owned()
    };

    GitDiffFile {
        path: rel.to_owned(),
        old_path: None,
        status: GitFileStatus::Untracked,
        added,
        removed: 0,
        patch,
        binary: false,
        truncated: file_truncated,
    }
}

/// Helper used by `TaskRegistry` tests & callers to generate unique test/temp IDs cleanly.
pub fn next_seq() -> u64 {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    SEQ.fetch_add(1, Ordering::Relaxed)
}
