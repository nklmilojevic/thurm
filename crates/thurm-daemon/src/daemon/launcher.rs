//! Safe server-side in-chat agent launcher (`CAP_AGENT_LAUNCHER`).
//!
//! Resolves allowlisted agent presets (`claude`, `codex`, `agy`, `opencode`, `pi`) against trusted
//! host executable directories (`thurm_config::host_tool_dirs()`), maps [`AgentLaunchMode`] to
//! audited fixed CLI flags per provider, fails closed on `FullAccess` unless host config opts in,
//! executes the resolved binary directly without shell evaluation, and optionally dispatches an
//! initial prompt via a bounded background worker pool.

use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use thurm_config::{AgentDef, Config};
use thurm_proto::{
    AgentLaunchMode, AgentLaunchOption, CreatePane, PaneId, PaneSize,
    sanitize_agent_initial_prompt, validate_agent_launch_model, validate_idempotency_key,
};

use super::agent_prompt::LauncherPromptOutcome;
use super::idempotency::{IdempotencyCacheKey, LaunchAgentFingerprint};
use super::{Client, Daemon, RestoreLaunch};

const MAX_PRESET_NAME_BYTES: usize = 128;
const MAX_CWD_BYTES: usize = 4096;
const MAX_ADVERTISED_MODELS: usize = 64;
const INITIAL_PROMPT_DISPATCH_TIMEOUT: Duration = Duration::from_secs(30);
const INITIAL_PROMPT_POLL_INTERVAL: Duration = Duration::from_millis(150);
const INITIAL_PROMPT_SUBMIT_TIMEOUT_MS: u64 = 30_000;

struct ProviderSpec {
    kind: &'static str,
    model_flag: &'static str,
    plan_flags: Option<&'static [&'static str]>,
    full_access_flags: Option<&'static [&'static str]>,
    curated_models: &'static [&'static str],
}

/// Audited provider launch table. Only providers listed here can be launched via
/// `Request::LaunchAgentPane`, and only flags listed here are ever appended by the daemon.
const PROVIDER_SPECS: &[ProviderSpec] = &[
    ProviderSpec {
        kind: "claude",
        model_flag: "--model",
        plan_flags: Some(&["--permission-mode", "plan"]),
        full_access_flags: Some(&["--dangerously-skip-permissions"]),
        curated_models: &["sonnet", "opus", "haiku"],
    },
    ProviderSpec {
        kind: "codex",
        model_flag: "-m",
        plan_flags: Some(&["--ask-for-approval", "on-request", "--sandbox", "read-only"]),
        full_access_flags: Some(&["--dangerously-bypass-approvals-and-sandbox"]),
        curated_models: &["gpt-5.4", "gpt-5.3-codex", "gpt-5.2-codex", "o4-mini"],
    },
    ProviderSpec {
        kind: "agy",
        model_flag: "--model",
        plan_flags: Some(&["--mode", "plan"]),
        full_access_flags: Some(&["--dangerously-skip-permissions"]),
        curated_models: &[],
    },
    ProviderSpec {
        kind: "opencode",
        model_flag: "--model",
        plan_flags: None,
        full_access_flags: None,
        curated_models: &[],
    },
    ProviderSpec {
        kind: "pi",
        model_flag: "--model",
        plan_flags: None,
        full_access_flags: None,
        curated_models: &[],
    },
];

fn provider_spec(kind: &str) -> Option<&'static ProviderSpec> {
    PROVIDER_SPECS.iter().find(|s| s.kind == kind)
}

fn is_executable_file(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path)
            .is_ok_and(|m| m.is_file() && (m.permissions().mode() & 0o111 != 0))
    }
    #[cfg(not(unix))]
    {
        path.is_file()
    }
}

/// Resolves an executable strictly within `dirs` (trusted host tool directories).
///
/// Rejects empty strings, control characters, NUL bytes, relative paths with separators
/// (`./foo`, `../sh`), and `.`/`..`. An absolute path (from host `config.toml` only) is accepted
/// only when it has no `..` components, is an executable file, and its parent directory is one of
/// `dirs`.
pub(super) fn resolve_executable_in_dirs(exe: &str, dirs: &[PathBuf]) -> Option<PathBuf> {
    if exe.is_empty() || exe.contains('\0') || exe.chars().any(char::is_control) {
        return None;
    }
    if exe.contains('/') || exe.contains('\\') {
        let expanded = thurm_config::expand_home(exe);
        if !expanded.is_absolute()
            || expanded
                .components()
                .any(|c| matches!(c, Component::ParentDir))
            || !is_executable_file(&expanded)
        {
            return None;
        }
        let parent = expanded.parent()?;
        let parent_canon = std::fs::canonicalize(parent).ok();
        let trusted = dirs.iter().any(|d| {
            d == parent
                || parent_canon
                    .as_ref()
                    .is_some_and(|pc| std::fs::canonicalize(d).ok().as_ref() == Some(pc))
        });
        return trusted.then_some(expanded);
    }
    if matches!(exe, "." | "..") {
        return None;
    }
    dirs.iter()
        .map(|d| d.join(exe))
        .find(|candidate| is_executable_file(candidate))
}

fn validate_preset_name(preset: &str) -> Result<&str, String> {
    let trimmed = preset.trim();
    if trimmed.is_empty() || trimmed != preset {
        return Err("invalid agent preset".into());
    }
    if preset.len() > MAX_PRESET_NAME_BYTES
        || preset.contains('/')
        || preset.contains('\\')
        || preset.contains("..")
        || preset.contains('\0')
        || preset.chars().any(char::is_control)
    {
        return Err(format!("invalid agent preset: {preset:?}"));
    }
    Ok(preset)
}

fn validate_optional_cwd(cwd: Option<&str>) -> Result<Option<String>, String> {
    let Some(raw) = cwd else {
        return Ok(None);
    };
    if raw.len() > MAX_CWD_BYTES {
        return Err(format!("cwd must not exceed {MAX_CWD_BYTES} bytes"));
    }
    if raw.is_empty() || raw.contains('\0') || raw.chars().any(char::is_control) {
        return Err("invalid cwd".into());
    }
    Ok(Some(raw.to_owned()))
}

fn infer_provider_kind(command: &[String], defs: &[AgentDef]) -> Option<&'static ProviderSpec> {
    let first = command.first()?;
    let basename = Path::new(first).file_name()?.to_str()?;
    if let Some(spec) = provider_spec(basename) {
        return Some(spec);
    }
    defs.iter().find_map(|d| {
        let spec = provider_spec(&d.kind)?;
        let matches_proc = d.processes.iter().any(|p| p == basename);
        let matches_launch = d
            .launch
            .as_deref()
            .and_then(|c| c.first())
            .and_then(|e| Path::new(e).file_name())
            .and_then(|n| n.to_str())
            .is_some_and(|n| n == basename);
        (matches_proc || matches_launch).then_some(spec)
    })
}

/// Only unmodified single-element commands whose executable basename matches the verified
/// provider binary (`claude`, `codex`, `agy`, `opencode`, `pi`) may have provider `Plan` or
/// `FullAccess` flags appended. Custom presets or `agents.define` overrides that carry extra
/// arguments or replace the executable are restricted to `Standard`.
fn command_supports_provider_modes(spec: &ProviderSpec, command: &[String]) -> bool {
    command.len() == 1
        && command
            .first()
            .and_then(|e| Path::new(e).file_name())
            .and_then(|n| n.to_str())
            .is_some_and(|base| base == spec.kind)
}

fn advertised_models_for(cfg: &Config, spec: &ProviderSpec) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let source: Vec<&str> = match cfg.agents.launcher_models.get(spec.kind) {
        Some(configured) if !configured.is_empty() => {
            configured.iter().map(String::as_str).collect()
        }
        _ => spec.curated_models.to_vec(),
    };
    for candidate in source {
        if out.len() >= MAX_ADVERTISED_MODELS {
            break;
        }
        if let Ok(valid) = validate_agent_launch_model(candidate)
            && seen.insert(valid.to_owned())
        {
            out.push(valid.to_owned());
        }
    }
    out
}

fn allowlisted_modes_for(
    spec: &ProviderSpec,
    allow_full_access: bool,
    supports_provider_modes: bool,
) -> Vec<AgentLaunchMode> {
    let mut modes = vec![AgentLaunchMode::Standard];
    if !supports_provider_modes {
        return modes;
    }
    if spec.plan_flags.is_some() {
        modes.push(AgentLaunchMode::Plan);
    }
    if allow_full_access && spec.full_access_flags.is_some() {
        modes.push(AgentLaunchMode::FullAccess);
    }
    modes
}

/// Unified preset catalog entry shared between discovery (`ListAgentLaunchOptions`) and
/// execution (`LaunchAgentPane`) so precedence, availability, provider, and modes never diverge.
struct CatalogEntry {
    spec: &'static ProviderSpec,
    name: String,
    preset: String,
    command: Vec<String>,
    supports_provider_modes: bool,
    builtin: bool,
}

fn build_catalog(cfg: &Config) -> Vec<CatalogEntry> {
    let defs = cfg.agent_defs();
    let mut custom_by_name: Vec<CatalogEntry> = Vec::new();
    let mut seen_custom = HashSet::new();

    // Custom `agents.presets` take precedence over built-ins with the same preset ID.
    for preset in &cfg.agents.presets {
        if validate_preset_name(&preset.name).is_err() || !seen_custom.insert(preset.name.clone()) {
            continue;
        }
        if preset.command.is_empty() {
            continue;
        }
        let Some(spec) = infer_provider_kind(&preset.command, &defs) else {
            continue;
        };
        let supports_provider_modes = command_supports_provider_modes(spec, &preset.command);
        custom_by_name.push(CatalogEntry {
            spec,
            name: preset.name.clone(),
            preset: preset.name.clone(),
            builtin: false,
            command: preset.command.clone(),
            supports_provider_modes,
        });
    }

    let mut entries = Vec::new();
    let mut emitted_presets = HashSet::new();

    // Emit the 5 primary provider slots in stable order, letting any same-name custom preset
    // shadow its built-in slot so discovery and launch agree.
    for spec in PROVIDER_SPECS {
        if let Some(pos) = custom_by_name.iter().position(|c| c.preset == spec.kind) {
            let entry = custom_by_name.remove(pos);
            emitted_presets.insert(entry.preset.clone());
            entries.push(entry);
            continue;
        }
        let Some(def) = defs.iter().find(|d| d.kind == spec.kind) else {
            continue;
        };
        let Some(cmd) = def.launch.clone().filter(|c| !c.is_empty()) else {
            continue;
        };
        let supports_provider_modes = command_supports_provider_modes(spec, &cmd);
        emitted_presets.insert(def.kind.clone());
        entries.push(CatalogEntry {
            spec,
            name: def.name.clone(),
            preset: def.kind.clone(),
            builtin: !cfg.agents.define.iter().any(|d| d.kind == def.kind),
            command: cmd,
            supports_provider_modes,
        });
    }

    // Emit remaining non-shadowing custom presets in configured order.
    for entry in custom_by_name {
        if emitted_presets.insert(entry.preset.clone()) {
            entries.push(entry);
        }
    }

    entries
}

fn lookup_catalog_entry(cfg: &Config, preset: &str) -> Option<CatalogEntry> {
    let entries = build_catalog(cfg);
    if let Some(entry) = entries.iter().position(|e| e.preset == preset) {
        return Some(entries.into_iter().nth(entry).expect("valid index"));
    }
    let idx = entries.iter().position(|e| e.name == preset)?;
    Some(entries.into_iter().nth(idx).expect("valid index"))
}

pub(super) struct LaunchAgentPaneParams {
    pub(super) preset: String,
    pub(super) cwd: Option<String>,
    pub(super) inherit_cwd_from: Option<PaneId>,
    pub(super) size: PaneSize,
    pub(super) model: Option<String>,
    pub(super) mode: AgentLaunchMode,
    pub(super) initial_prompt: Option<String>,
    pub(super) idempotency_key: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct ResolvedLaunch {
    pub(super) kind: String,
    pub(super) title: String,
    pub(super) program: String,
    pub(super) args: Vec<String>,
    builtin_codex: bool,
}

/// Pure server-side resolution of `ListAgentLaunchOptions` against `cfg`, `tool_dirs`, and
/// caller-scoped `allow_full_access`.
pub(super) fn build_launch_options(
    cfg: &Config,
    tool_dirs: &[PathBuf],
    allow_full_access: bool,
) -> Vec<AgentLaunchOption> {
    build_catalog(cfg)
        .into_iter()
        .map(|entry| {
            let available = entry
                .command
                .first()
                .and_then(|exe| resolve_executable_in_dirs(exe, tool_dirs))
                .is_some();
            AgentLaunchOption {
                kind: entry.spec.kind.to_owned(),
                name: entry.name,
                preset: entry.preset,
                available,
                default_model: None,
                models: advertised_models_for(cfg, entry.spec),
                modes: allowlisted_modes_for(
                    entry.spec,
                    allow_full_access,
                    entry.supports_provider_modes,
                ),
            }
        })
        .collect()
}

/// Pure server-side resolution and validation of `LaunchAgentPane` into an absolute executable
/// path and fixed server-constructed argv.
pub(super) fn resolve_launch(
    cfg: &Config,
    tool_dirs: &[PathBuf],
    allow_full_access: bool,
    preset: &str,
    model: Option<&str>,
    mode: AgentLaunchMode,
) -> Result<ResolvedLaunch, String> {
    let preset = validate_preset_name(preset)?;
    let validated_model = match model {
        Some(m) => Some(validate_agent_launch_model(m).map_err(str::to_owned)?),
        None => None,
    };

    let entry = lookup_catalog_entry(cfg, preset)
        .ok_or_else(|| format!("unknown agent preset: {preset:?}"))?;

    if !entry.supports_provider_modes && mode != AgentLaunchMode::Standard {
        return Err(format!(
            "preset {preset:?} only supports 'standard' launch mode"
        ));
    }

    let mode_flags: &[&str] = match mode {
        AgentLaunchMode::Standard => &[],
        AgentLaunchMode::Plan => entry.spec.plan_flags.ok_or_else(|| {
            format!(
                "launch mode 'plan' is not supported for provider {:?}",
                entry.spec.kind
            )
        })?,
        AgentLaunchMode::FullAccess => {
            if !allow_full_access {
                return Err(
                    "launch mode 'full_access' is disabled by host configuration".into(),
                );
            }
            entry.spec.full_access_flags.ok_or_else(|| {
                format!(
                    "launch mode 'full_access' is not supported for provider {:?}",
                    entry.spec.kind
                )
            })?
        }
    };

    let exe = entry
        .command
        .first()
        .ok_or_else(|| format!("agent preset {preset:?} has an empty command"))?;
    let resolved_path = resolve_executable_in_dirs(exe, tool_dirs).ok_or_else(|| {
        format!("agent executable {exe:?} was not found in trusted host tool directories")
    })?;
    let program = resolved_path
        .into_os_string()
        .into_string()
        .map_err(|_| format!("agent executable path for {exe:?} is not valid UTF-8"))?;

    let mut args: Vec<String> = entry.command[1..].to_vec();
    if let Some(m) = validated_model {
        args.push(entry.spec.model_flag.to_owned());
        args.push(m.to_owned());
    }
    args.extend(mode_flags.iter().map(|&f| f.to_owned()));

    Ok(ResolvedLaunch {
        builtin_codex: entry.builtin && entry.spec.kind == "codex" && entry.command == ["codex"],
        kind: entry.spec.kind.to_owned(),
        title: entry.name,
        program,
        args,
    })
}

/// Shared Codex servers lose the pane's hook environment. Older CLIs reject
/// --no-daemon, so require a successful help listing from the resolved tool.
/// Only called for an admitted launch, never discovery or idempotent replay.
pub(super) fn codex_supports_no_daemon(program: &Path, path: &std::ffi::OsStr) -> bool {
    use std::io::{ErrorKind, Read};
    use std::os::fd::OwnedFd;
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};

    if !program.is_absolute() || std::env::split_paths(path).any(|p| !p.is_absolute()) {
        return false;
    }
    let mut cmd = Command::new(program);
    cmd.arg("--help")
        .current_dir("/")
        .env_clear()
        // Avoid Codex reading ~/.codex/.env or installing aliases during --help.
        .env("CODEX_HOME", "/dev/null")
        .env("PATH", path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0);
    let Ok(mut child) = crate::pty::spawn_locked(&mut cmd) else {
        return false;
    };
    let deadline = Instant::now() + Duration::from_millis(500);
    let pid = child.id() as libc::pid_t;
    let mut output = Vec::new();
    let mut complete = false;
    if let Some(stdout) = child.stdout.take() {
        let pipe = std::fs::File::from(OwnedFd::from(stdout));
        if crate::pty::set_nonblocking(&pipe).is_ok() {
            let mut reader = pipe.take(64 * 1024 + 1);
            while Instant::now() < deadline {
                match reader.read_to_end(&mut output) {
                    Ok(_) if reader.limit() == 0 => break,
                    Ok(_) if crate::user_exec::exited(pid) => {
                        complete = true;
                        break;
                    }
                    Ok(_) => {}
                    Err(e) if e.kind() == ErrorKind::WouldBlock => {}
                    Err(_) => break,
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }
    // Even at EOF a wrapper may have left helpers with redirected stdout.
    // WNOWAIT keeps the leader PID reserved until the whole group is signalled.
    unsafe {
        libc::kill(-pid, libc::SIGKILL);
    }
    if !complete {
        let _ = child.kill();
    }
    let success = child.wait().is_ok_and(|status| status.success());
    complete
        && success
        && String::from_utf8_lossy(&output)
            .lines()
            .any(|line| line.split_ascii_whitespace().next() == Some("--no-daemon"))
}

impl Client {
    pub(super) fn disconnected_for_launch(&self) -> bool {
        self.gone.load(Ordering::SeqCst)
            || self.evicted.load(Ordering::Acquire)
            || self.revoked.load(Ordering::SeqCst)
    }
}

impl Daemon {
    /// Fail-closed authorization check for [`AgentLaunchMode::FullAccess`].
    ///
    /// - Always `false` unless `[agents] launcher_allow_full_access = true` in `config.toml`.
    /// - Always `false` for share sessions and extensions/plugins.
    /// - Local-only Full Access requires actual positive local identity: a bundle-verified local
    ///   desktop app (`is_verified_local_desktop_app()`, never `THURM_TRUST_UI_CLIENTS=1`) or a
    ///   verified local `thurm` CLI (`is_verified_local_peer() && is_local_cli()`), never an
    ///   SSH-forwarded peer or an unverified Unix peer.
    /// - All other callers (Tailscale, WireGuard, Iroh, SSH-forwarded peers regardless of
    ///   advertised capabilities or `sshd` path, mobile, passive UI, or unverified local peers)
    ///   additionally require `[agents] launcher_allow_remote_full_access = true`.
    pub(super) fn full_access_allowed_for_client(&self, cfg: &Config, client: &Client) -> bool {
        if !cfg.agents.launcher_allow_full_access {
            return false;
        }
        if client.is_share_or_pending() || client.plugin.lock().is_some() {
            return false;
        }
        let is_local_owner = !self.is_trusted_ssh_peer(client)
            && (client.is_verified_local_desktop_app()
                || (client.is_verified_local_peer()
                    && client.is_local_cli()
                    && !client.mobile.load(Ordering::Relaxed)
                    && !client.passive_ui.load(Ordering::Relaxed)));
        if is_local_owner {
            return true;
        }
        cfg.agents.launcher_allow_remote_full_access
    }

    pub(super) fn list_agent_launch_options(&self, client: &Client) -> Vec<AgentLaunchOption> {
        let cfg = self.config.read().clone();
        let tool_dirs = thurm_config::host_tool_dirs();
        let allow_full_access = self.full_access_allowed_for_client(&cfg, client);
        build_launch_options(&cfg, &tool_dirs, allow_full_access)
    }

    fn normalize_launcher_cwd_path(expanded: PathBuf, fallback: &str) -> String {
        let mut s = expanded
            .into_os_string()
            .into_string()
            .unwrap_or_else(|_| fallback.to_owned());
        while s.len() > 1 && s.ends_with('/') {
            s.pop();
        }
        s
    }

    fn resolve_effective_launcher_cwd(
        &self,
        cwd: Option<&str>,
        inherit_cwd_from: Option<PaneId>,
    ) -> Result<Option<String>, String> {
        if let Some(raw) = cwd {
            let expanded = thurm_config::expand_home(raw);
            if !expanded.is_dir() {
                return Err(format!("working directory is not available: {raw}"));
            }
            return Ok(Some(Self::normalize_launcher_cwd_path(expanded, raw)));
        }
        if let Some(src_id) = inherit_cwd_from {
            let src = self
                .pane(src_id)
                .ok_or_else(|| format!("inherit_cwd_from pane {src_id} does not exist"))?;
            let inherited = {
                let st = src.state.lock();
                if st.is_hidden() {
                    return Err(format!("inherit_cwd_from pane {src_id} does not exist"));
                }
                st.info.cwd.clone()
            }
            .ok_or_else(|| format!("working directory for pane {src_id} is not available"))?;
            let expanded = thurm_config::expand_home(&inherited);
            if !expanded.is_dir() {
                return Err(format!(
                    "working directory from pane {src_id} is not available: {inherited}"
                ));
            }
            return Ok(Some(Self::normalize_launcher_cwd_path(expanded, &inherited)));
        }
        // Match `shell::direct_spawn_options_with`'s `HOME` fallback so `PaneInfo.cwd` and
        // `PaneSnapshot.cwd` record the same normalized directory as ordinary panes.
        let fallback_home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .filter(|p| !p.as_os_str().is_empty() && p.is_dir())
            .and_then(|p| {
                let mut s = p.into_os_string().into_string().ok()?;
                while s.len() > 1 && s.ends_with('/') {
                    s.pop();
                }
                Some(s)
            });
        Ok(fallback_home)
    }

    pub(super) fn launches_closed(&self) -> bool {
        self.launch_admission_closed.load(Ordering::Acquire)
            || self.shutting_down.load(Ordering::Acquire)
            || self.shutdown.load(Ordering::Acquire)
            || self.stopping.load(Ordering::Acquire)
    }

    pub(super) fn launch_agent_pane(
        self: &Arc<Self>,
        client: &Client,
        params: LaunchAgentPaneParams,
    ) -> Result<PaneId, String> {
        let tool_dirs = thurm_config::host_tool_dirs();
        #[cfg(test)]
        let tool_dirs = self.launcher_tool_dirs.get().cloned().unwrap_or(tool_dirs);
        self.launch_agent_pane_with_dirs(client, params, &tool_dirs)
    }

    pub(super) fn launch_agent_pane_with_dirs(
        self: &Arc<Self>,
        client: &Client,
        params: LaunchAgentPaneParams,
        tool_dirs: &[PathBuf],
    ) -> Result<PaneId, String> {
        if self.launches_closed() {
            return Err("agent launch cancelled during shutdown".into());
        }
        validate_preset_name(&params.preset)?;
        let cwd = validate_optional_cwd(params.cwd.as_deref())?;
        if let Some(ref m) = params.model {
            validate_agent_launch_model(m).map_err(str::to_owned)?;
        }
        let initial_prompt = match params.initial_prompt.as_deref() {
            Some(p) => sanitize_agent_initial_prompt(p).map_err(str::to_owned)?,
            None => None,
        };
        if let Some(ref key) = params.idempotency_key {
            validate_idempotency_key(key).map_err(str::to_owned)?;
        }

        let cfg = self.config.read().clone();
        let allow_full_access = self.full_access_allowed_for_client(&cfg, client);
        if params.mode == AgentLaunchMode::FullAccess && !allow_full_access {
            return Err("launch mode 'full_access' is disabled by host configuration".into());
        }

        let preset = params.preset;
        let inherit_cwd_from = params.inherit_cwd_from;
        let size = params.size;
        let model = params.model;
        let mode = params.mode;

        // Defer executable/preset discovery and directory checks until a cache miss actually
        // needs to spawn, so live identical idempotent retries still recover their PaneId even
        // if the binary or preset changed on disk afterward.
        let spawn_once = || -> Result<PaneId, String> {
            let resolved = resolve_launch(
                &cfg,
                tool_dirs,
                allow_full_access,
                &preset,
                model.as_deref(),
                mode,
            )?;
            let effective_cwd =
                self.resolve_effective_launcher_cwd(cwd.as_deref(), inherit_cwd_from)?;

            let prompt_permit = if initial_prompt.is_some() {
                Some(
                    self.launcher_prompt_pool
                        .try_reserve()
                        .map_err(|e| format!("launcher prompt dispatch queue is busy: {e}"))?,
                )
            } else {
                None
            };

            let mut full_cmd = Vec::with_capacity(1 + resolved.args.len());
            full_cmd.push(resolved.program);
            full_cmd.extend(resolved.args);

            let create_req = CreatePane {
                command: Some(full_cmd),
                cwd: effective_cwd,
                env: Vec::new(),
                size,
                agent_preset: None,
                inherit_cwd_from: None,
                hold: false,
                fork_from: None,
            };

            let expected_kind = resolved.kind.clone();
            let pane_id = self
                .create_pane_with_resume(
                    create_req,
                    None,
                    RestoreLaunch::DirectCommand {
                        client,
                        builtin_codex: resolved.builtin_codex,
                        title: resolved.title,
                        provider_kind: resolved.kind,
                        full_access: mode == AgentLaunchMode::FullAccess,
                    },
                )
                .map_err(|e| e.to_string())?;

            if let (Some(permit), Some(prompt)) = (prompt_permit, initial_prompt.clone()) {
                let deadline = Instant::now() + INITIAL_PROMPT_DISPATCH_TIMEOUT;
                let daemon = Arc::clone(self);
                #[cfg(test)]
                if self
                    .fail_next_launcher_prompt_submit
                    .swap(false, Ordering::AcqRel)
                {
                    drop(permit);
                    let _ = self.close_pane(pane_id);
                    return Err(
                        "failed to schedule initial launcher prompt dispatch: simulated spawn failure"
                            .into(),
                    );
                }
                if let Err(e) = self.launcher_prompt_pool.submit_with_permit(permit, move || {
                    daemon.dispatch_initial_launcher_prompt(
                        pane_id,
                        prompt,
                        expected_kind,
                        deadline,
                    );
                }) {
                    let _ = self.close_pane(pane_id);
                    return Err(format!(
                        "failed to schedule initial launcher prompt dispatch: {e}"
                    ));
                }
            }
            Ok(pane_id)
        };

        let Some(key) = params.idempotency_key else {
            return spawn_once();
        };
        let cache_key = IdempotencyCacheKey::for_client(client, "launch_agent_pane", key);
        let fingerprint = LaunchAgentFingerprint {
            preset: preset.clone(),
            cwd: cwd.clone(),
            inherit_cwd_from,
            model: model.clone(),
            mode,
            initial_prompt: initial_prompt.clone(),
        };
        self.idempotency.execute_live(
            cache_key,
            fingerprint,
            |pane| self.panes.lock().contains_key(&pane),
            spawn_once,
        )
    }

    /// Waits boundedly until `deadline` for a freshly launched agent pane to become detected and
    /// idle/ready, then submits `prompt` through the guarded `AgentPrompt` pipeline.
    ///
    /// Cancels immediately if `deadline` elapses (including queue time), the pane closes/exits,
    /// the user types into the pane, or the daemon shuts down.
    pub(super) fn dispatch_initial_launcher_prompt(
        self: &Arc<Self>,
        pane: PaneId,
        prompt: String,
        expected_kind: String,
        deadline: Instant,
    ) {
        let _waiter = self.state_notify.register();
        loop {
            if Instant::now() >= deadline {
                log::warn!(
                    "pane {pane}: initial launcher prompt deadline elapsed before submission"
                );
                return;
            }
            let seen = self.state_notify.snapshot();
            if self.launches_closed() {
                return;
            }
            let Some(p) = self.pane(pane) else {
                return;
            };
            let should_try_submit = {
                let mut st = p.state.lock();
                self.flush_pending_meta(&p, &mut st);
                if !st.info.alive || st.closed || st.is_hidden() {
                    return;
                }
                if st.typed || p.typed_flag.load(Ordering::Acquire) {
                    log::debug!(
                        "pane {pane}: cancelling initial launcher prompt because user typed"
                    );
                    return;
                }
                st.pending_input.is_none() && st.terminal_attachment.is_none()
            };
            if should_try_submit {
                match self.submit_launcher_initial_prompt(
                    pane,
                    &prompt,
                    &expected_kind,
                    deadline,
                    INITIAL_PROMPT_SUBMIT_TIMEOUT_MS,
                ) {
                    Ok(LauncherPromptOutcome::Submitted) => {
                        log::info!("pane {pane}: dispatched initial launcher prompt");
                        return;
                    }
                    Ok(LauncherPromptOutcome::UserTyped) => {
                        log::debug!(
                            "pane {pane}: cancelling initial launcher prompt at admission because user typed"
                        );
                        return;
                    }
                    Ok(LauncherPromptOutcome::Expired) => {
                        log::warn!(
                            "pane {pane}: initial launcher prompt deadline elapsed at admission"
                        );
                        return;
                    }
                    Err(e) => {
                        log::debug!("pane {pane}: waiting for agent readiness ({e})");
                    }
                }
            }
            let now = Instant::now();
            if now >= deadline {
                log::warn!(
                    "pane {pane}: timed out after {}s waiting for agent readiness to dispatch initial prompt",
                    INITIAL_PROMPT_DISPATCH_TIMEOUT.as_secs()
                );
                return;
            }
            let wake_at = deadline.min(now + INITIAL_PROMPT_POLL_INTERVAL);
            self.state_notify.wait_until(seen, wake_at);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use thurm_proto::{Principal, PrincipalKind};

    use super::*;

    fn make_fake_bin(dir: &Path, name: &str, executable: bool) -> PathBuf {
        std::fs::create_dir_all(dir).unwrap();
        let path = dir.join(name);
        std::fs::write(&path, "#!/bin/sh\nexit 0\n").unwrap();
        let mode = if executable { 0o755 } else { 0o644 };
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
        path
    }

    fn temp_bin_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "thurm-launcher-unit-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn add_local_client(daemon: &Daemon) -> Arc<Client> {
        let (client, _) = daemon.add_client();
        *client.principal.lock() = Some(Principal {
            kind: PrincipalKind::Peer,
            uid: Some(unsafe { libc::getuid() }),
            display: "local".into(),
            ..Default::default()
        });
        client
    }

    fn add_local_desktop_app_client(daemon: &Daemon) -> Arc<Client> {
        let client = add_local_client(daemon);
        *client.peer_pid.lock() = Some(std::process::id());
        client.ui.store(true, Ordering::Relaxed);
        client.ext_ui.store(true, Ordering::Relaxed);
        client.verified_local_app.store(true, Ordering::Relaxed);
        client
    }

    #[test]
    fn resolves_executables_strictly_from_host_tool_dirs() {
        let dir = temp_bin_dir("resolve");
        let untrusted = temp_bin_dir("untrusted");
        let claude = make_fake_bin(&dir, "claude", true);
        let _not_exec = make_fake_bin(&dir, "codex", false);
        let outside = make_fake_bin(&untrusted, "claude", true);

        let dirs = vec![dir.clone()];
        assert_eq!(resolve_executable_in_dirs("claude", &dirs), Some(claude.clone()));
        assert_eq!(resolve_executable_in_dirs("codex", &dirs), None);
        assert_eq!(resolve_executable_in_dirs("missing", &dirs), None);
        for bad in [
            "",
            ".",
            "..",
            "../sh",
            "./claude",
            "sub/claude",
            "claude\0",
            "claude\n",
            outside.to_str().unwrap(),
        ] {
            assert_eq!(
                resolve_executable_in_dirs(bad, &dirs),
                None,
                "must reject {bad:?}"
            );
        }
        assert_eq!(
            resolve_executable_in_dirs(claude.to_str().unwrap(), &dirs),
            Some(claude)
        );
        let traversal = format!(
            "{}/../{}/claude",
            dir.display(),
            dir.file_name().unwrap().to_str().unwrap()
        );
        assert_eq!(resolve_executable_in_dirs(&traversal, &dirs), None);

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&untrusted);
    }

    #[test]
    fn managed_codex_uses_local_process_only_for_builtin_with_support() {
        let dir = temp_bin_dir("codex-local");
        let exe = make_fake_bin(&dir, "codex", true);
        let dirs = [dir.clone()];
        let probe = dir.join("codex.probed");
        let launch = |mut cfg: Config, help: &str, expected: &[&str], should_probe: bool| {
            let _ = std::fs::remove_file(&probe);
            std::fs::write(
                &exe,
                format!(
                    r#"#!/bin/sh
if [ "$1" = --help ]; then
    echo yes > "$0.probed"
    [ "$#" = 1 ] && [ "$PWD" = / ] && [ -z "$HOME$THURM_PANE_ID" ] || exit 1
    {help}
    exit 0
fi
exec /bin/sleep 30
"#
                ),
            )
            .unwrap();
            cfg.agents.install_hooks = false;
            cfg.session.persist = false;
            assert!(
                build_launch_options(&cfg, &dirs, false)
                    .iter()
                    .any(|o| o.preset == "codex")
            );
            assert!(!probe.exists());
            let daemon = Daemon::new(
                cfg,
                dir.join("s.sock"),
                dir.join("state"),
                Arc::new(false.into()),
            );
            let client = add_local_client(&daemon);
            let run = || {
                daemon
                    .launch_agent_pane_with_dirs(
                        &client,
                        LaunchAgentPaneParams {
                            preset: "codex".into(),
                            cwd: Some(dir.display().to_string()),
                            inherit_cwd_from: None,
                            size: PaneSize::default(),
                            model: Some("test-model".into()),
                            mode: AgentLaunchMode::Standard,
                            initial_prompt: None,
                            idempotency_key: Some("codex-live".into()),
                        },
                        &dirs,
                    )
                    .unwrap()
            };
            let pane = run();
            assert_eq!(probe.exists(), should_probe);
            if should_probe {
                std::fs::remove_file(&probe).unwrap();
            }
            assert_eq!(run(), pane);
            assert!(!probe.exists(), "a live replay ran --help again");
            let handoff = daemon.handoff(-1, false, None);
            assert!(daemon.close_pane(pane));
            let command = handoff.panes[0].launcher_command.as_ref().unwrap();
            assert_eq!(&command[1..], expected);
        };
        let help = "echo '      --no-daemon  Run locally'";
        let plain = &["-m", "test-model"];
        launch(
            Config::default(),
            help,
            &["--no-daemon", "-m", "test-model"],
            true,
        );
        launch(Config::default(), "echo '  --no-daemon-other'", plain, true);
        launch(Config::default(), "echo --no-daemon; exit 1", plain, true);
        let mut custom = Config::default();
        custom.agents.presets.push(thurm_proto::AgentPreset {
            name: "codex".into(),
            command: vec!["codex".into()],
        });
        launch(custom.clone(), help, plain, false);
        custom.agents.presets[0]
            .command
            .extend(["--remote".into(), "localhost".into()]);
        launch(
            custom,
            help,
            &["--remote", "localhost", "-m", "test-model"],
            false,
        );
        let mut defined = Config::default();
        let def = defined
            .agent_defs()
            .into_iter()
            .find(|d| d.kind == "codex")
            .unwrap();
        defined.agents.define.push(def);
        launch(defined, help, plain, false);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn codex_probe_uses_filtered_pane_path_for_interpreter() {
        let dir = temp_bin_dir("codex-path");
        let interpreter = dir.join("runtime");
        std::fs::create_dir(&interpreter).unwrap();
        std::os::unix::fs::symlink("/bin/sh", interpreter.join("test-node")).unwrap();
        let exe = make_fake_bin(&dir, "codex", true);
        std::fs::write(
            &exe,
            r#"#!/usr/bin/env test-node
if [ "$1" = --help ]; then
    case ":$PATH:" in *:relative:*) exit 1;; esac
    [ -z "$PANE_ONLY" ] || exit 1
    echo --no-daemon
    exit 0
fi
exec /bin/sleep 30
"#,
        )
        .unwrap();
        let mut cfg = Config::default();
        cfg.agents.install_hooks = false;
        cfg.session.persist = false;
        cfg.terminal
            .env
            .insert("PATH".into(), format!("relative:{}", interpreter.display()));
        cfg.terminal.env.insert("PANE_ONLY".into(), "secret".into());
        let daemon = Daemon::new(
            cfg,
            dir.join("s.sock"),
            dir.join("state"),
            Arc::new(false.into()),
        );
        daemon.launcher_tool_dirs.set(vec![dir.clone()]).unwrap();
        // A second, fast launch cannot overtake the first. Neither needs wait capacity.
        daemon.wait_pool.shutdown();
        let (client, rx) = daemon.add_client();
        let mut invalid = codex_request();
        if let thurm_proto::Request::LaunchAgentPane { preset, .. } = &mut invalid {
            *preset = "unknown".into();
        }
        daemon.handle(&client, 1, codex_request());
        daemon.handle(&client, 2, invalid);
        for expected in [1, 2] {
            loop {
                if let thurm_proto::ServerMessage::Response { id, result } =
                    rx.recv_timeout(Duration::from_secs(3)).unwrap()
                {
                    assert_eq!(id, expected);
                    assert_eq!(result.is_ok(), id == 1, "{result:?}");
                    break;
                }
            }
        }
        let handoff = daemon.handoff(-1, false, None);
        let cmd = handoff.panes[0].launcher_command.as_ref().unwrap();
        daemon.close_pane(handoff.panes[0].id);
        assert_eq!(&cmd[1..], ["--no-daemon"]);
        let _ = std::fs::remove_dir_all(dir);
    }

    fn codex_request() -> thurm_proto::Request {
        thurm_proto::Request::LaunchAgentPane {
            preset: "codex".into(),
            cwd: Some("/".into()),
            inherit_cwd_from: None,
            size: PaneSize::default(),
            model: None,
            mode: AgentLaunchMode::Standard,
            initial_prompt: None,
            idempotency_key: None,
        }
    }

    fn launch_race_daemon(dir: &Path) -> Arc<Daemon> {
        let exe = make_fake_bin(dir, "codex", true);
        std::fs::write(
            exe,
            r#"#!/bin/sh
if [ "$1" = --help ]; then
    echo started > "$0.started"
    while [ -f "$0.block" ]; do /bin/sleep 0.01; done
    echo --no-daemon
    exit 0
fi
echo launched > "$0.launched"
exec /bin/sleep 30
"#,
        )
        .unwrap();
        let mut cfg = Config::default();
        cfg.agents.install_hooks = false;
        cfg.agents.launcher_allow_full_access = true;
        cfg.session.persist = true;
        let daemon = Daemon::new(
            cfg,
            dir.join("s.sock"),
            dir.join("state"),
            Arc::new(false.into()),
        );
        daemon.launcher_tool_dirs.set(vec![dir.to_owned()]).unwrap();
        daemon
    }

    fn wait_for_launch_condition(ready: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(4);
        while !ready() {
            assert!(
                Instant::now() < deadline,
                "launcher did not reach expected state"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn launch_queue_saturation_preserves_shared_request_capacity() {
        let dir = temp_bin_dir("launch-budget");
        let daemon = launch_race_daemon(&dir);
        let (client, rx) = daemon.add_client();
        let other = add_local_client(&daemon);
        let exit = client.exit.lock();
        std::fs::write(dir.join("codex.block"), "").unwrap();
        daemon.handle(&client, 1, codex_request());
        wait_for_launch_condition(|| dir.join("codex.started").exists());
        let mut full = false;
        for id in 2..=daemon.launch_pool.capacity() as u64 + 1 {
            daemon.handle(&client, id, codex_request());
            if let Ok(thurm_proto::ServerMessage::Response { result: Err(e), .. }) = rx.try_recv() {
                assert!(e.contains("full"), "{e}");
                full = true;
                break;
            }
        }
        let (tx, done) = crossbeam_channel::bounded(1);
        let submitted = daemon.spawn_request(&other, 0, move || {
            tx.send(()).unwrap();
            Ok(thurm_proto::Response::Ok)
        });
        client.revoked.store(true, Ordering::SeqCst);
        std::fs::remove_file(dir.join("codex.block")).unwrap();
        drop(exit);
        wait_for_launch_condition(|| client.pending_launches.lock().is_none());
        assert!(full);
        submitted.unwrap();
        done.recv_timeout(Duration::from_secs(2)).unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn full_access_rechecks_policy_after_client_exit_wait() {
        let dir = temp_bin_dir("launch-policy");
        let daemon = launch_race_daemon(&dir);
        let client = add_local_desktop_app_client(&daemon);
        let mut req = codex_request();
        if let thurm_proto::Request::LaunchAgentPane { mode, .. } = &mut req {
            *mode = AgentLaunchMode::FullAccess;
        }
        let (tx, ready) = crossbeam_channel::bounded(1);
        *daemon.test_before_launch_exit.lock() = Some(Arc::new(move |_| tx.send(()).unwrap()));
        let exit = client.exit.lock();
        let d = daemon.clone();
        let c = client.clone();
        let launch = std::thread::spawn(move || d.dispatch(&c, req));
        ready.recv_timeout(Duration::from_secs(3)).unwrap();
        let mut cfg = daemon.config.read().clone();
        cfg.agents.launcher_allow_full_access = false;
        daemon.apply_config(cfg);
        drop(exit);
        let result = launch.join().unwrap();
        assert_eq!(result.unwrap_err(), "full access is no longer allowed");
        assert!(daemon.all_panes().is_empty());
        assert!(!dir.join("codex.launched").exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn rpc_shutdown_records_normal_exit_while_final_save_is_blocked() {
        let dir = temp_bin_dir("shutdown-exit");
        let daemon = launch_race_daemon(&dir);
        let client = add_local_client(&daemon);
        let pane = daemon
            .create_pane(
                CreatePane {
                    cwd: Some(dir.display().to_string()),
                    command: Some(vec![
                        "/bin/sh".into(),
                        "-c".into(),
                        ": > ready; while [ ! -f finish ]; do /bin/sleep 0.01; done".into(),
                    ]),
                    hold: false,
                    ..Default::default()
                },
                None,
            )
            .unwrap();
        wait_for_launch_condition(|| dir.join("ready").exists());
        daemon.save_session().unwrap();
        let store = daemon.store.as_ref().unwrap();
        assert!(store.load().unwrap().panes.iter().any(|p| p.id == pane));

        let saving = daemon.save_lock.lock();
        let d = daemon.clone();
        let c = client.clone();
        let shutdown = std::thread::spawn(move || {
            d.handle(&c, 1, thurm_proto::Request::Shutdown { kill_panes: false })
        });
        wait_for_launch_condition(|| daemon.launches_closed());
        assert!(daemon.dispatch(&client, codex_request()).is_err());
        assert!(!dir.join("codex.started").exists());
        std::fs::write(dir.join("finish"), "").unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        while daemon.pane(pane).is_some() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        let removed_before_save = daemon.pane(pane).is_none();
        let teardown_before_save = daemon.shutting_down.load(Ordering::Acquire);
        drop(saving);
        shutdown.join().unwrap();
        assert!(
            !store.load().unwrap().panes.iter().any(|p| p.id == pane),
            "final snapshot retained a normally exited pane"
        );
        assert!(removed_before_save);
        assert!(!teardown_before_save);
        assert!(daemon.shutting_down.load(Ordering::Acquire));
        assert!(daemon.shutdown.load(Ordering::Acquire));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn shutdown_rejects_same_client_launch_still_probing() {
        let dir = temp_bin_dir("launch-shutdown");
        let daemon = launch_race_daemon(&dir);
        let client = add_local_client(&daemon);
        std::fs::write(dir.join("codex.block"), "").unwrap();
        daemon.handle(&client, 1, codex_request());
        wait_for_launch_condition(|| dir.join("codex.started").exists());
        assert!(
            daemon.launch_publication.try_write().is_some(),
            "probe held publication lock"
        );
        // Hold the final save open so handle cannot set the reply-complete shutdown flag.
        let saving = daemon.save_lock.lock();
        let d = daemon.clone();
        let c = client.clone();
        let shutdown = std::thread::spawn(move || {
            d.handle(&c, 2, thurm_proto::Request::Shutdown { kill_panes: false })
        });
        wait_for_launch_condition(|| daemon.launches_closed());
        std::fs::remove_file(dir.join("codex.block")).unwrap();
        wait_for_launch_condition(|| client.pending_launches.lock().is_none());
        drop(saving);
        shutdown.join().unwrap();
        assert!(
            daemon.all_panes().is_empty(),
            "probe published during shutdown"
        );
        assert!(daemon.launch_pool.try_reserve().is_err());
        assert!(!dir.join("codex.launched").exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn final_snapshot_includes_spawn_waiting_for_publication() {
        shutdown_during_publication(false);
    }

    #[test]
    fn shutdown_timeout_prevents_late_publication() {
        shutdown_during_publication(true);
    }

    fn shutdown_during_publication(stall: bool) {
        let dir = temp_bin_dir("launch-publication");
        let daemon = launch_race_daemon(&dir);
        let client = add_local_client(&daemon);
        let (tx, ready) = crossbeam_channel::bounded(1);
        let (release, wait) = crossbeam_channel::bounded(1);
        *daemon.test_before_launch_publish.lock() = Some(Arc::new(move |id| {
            tx.send(id).unwrap();
            wait.recv_timeout(Duration::from_secs(5)).unwrap();
        }));
        daemon.handle(&client, 1, codex_request());
        let pane = ready.recv_timeout(Duration::from_secs(3)).unwrap();
        let (tx, done) = crossbeam_channel::bounded(1);
        let d = daemon.clone();
        let shutdown = std::thread::spawn(move || {
            d.save_session_for_shutdown().unwrap();
            tx.send(()).unwrap();
        });
        wait_for_launch_condition(|| daemon.launches_closed());
        let timeout = if stall {
            Duration::from_secs(4)
        } else {
            Duration::from_millis(150)
        };
        let saved_before_release = done.recv_timeout(timeout).is_ok();
        release.send(()).unwrap();
        shutdown.join().unwrap();
        wait_for_launch_condition(|| client.pending_launches.lock().is_none());
        assert_eq!(saved_before_release, stall);
        assert!(daemon.launches_closed());
        assert!(!daemon.shutting_down.load(Ordering::Acquire));
        assert_eq!(daemon.launch_drain_timed_out.load(Ordering::Acquire), stall);
        if stall {
            assert!(
                daemon.pane(pane).is_none(),
                "late publication after final save"
            );
        } else {
            let saved = daemon.store.as_ref().unwrap().load().unwrap();
            assert!(saved.panes.iter().any(|p| p.id == pane));
            daemon.close_pane(pane);
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn codex_probe_reaps_group_after_early_eof() {
        let dir = temp_bin_dir("codex-group");
        let exe = make_fake_bin(&dir, "codex", true);
        for status in [0, 1] {
            std::fs::write(
                &exe,
                format!(
                    r#"#!/bin/sh
(/bin/sleep 0.3; echo leaked > "$0.leak") >/dev/null &
echo --no-daemon
exec 1>&-
exit {status}
"#
                ),
            )
            .unwrap();
            assert_eq!(codex_supports_no_daemon(&exe, dir.as_os_str()), status == 0);
            std::thread::sleep(Duration::from_millis(450));
            assert!(
                !dir.join("codex.leak").exists(),
                "probe helper survived EOF"
            );
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn codex_probe_allows_same_connection_requests_and_cancels_on_disconnect() {
        stalled_probe_disconnect(false);
    }

    #[test]
    fn codex_probe_cancels_on_revocation_before_client_removal() {
        stalled_probe_disconnect(true);
    }

    fn stalled_probe_disconnect(revoke: bool) {
        use thurm_proto::{Request, ServerMessage};
        let dir = temp_bin_dir("codex-dispatch");
        let exe = make_fake_bin(&dir, "codex", true);
        std::fs::write(
            &exe,
            r#"#!/bin/sh
if [ "$1" = --help ]; then
    echo started >> "$0.started"
    exec /bin/sleep 30
fi
exec /bin/sleep 30
"#,
        )
        .unwrap();
        let mut cfg = Config::default();
        cfg.agents.install_hooks = false;
        cfg.session.persist = false;
        let daemon = Daemon::new(
            cfg,
            dir.join("s.sock"),
            dir.join("state"),
            Arc::new(false.into()),
        );
        daemon.launcher_tool_dirs.set(vec![dir.clone()]).unwrap();
        let (client, rx) = daemon.add_client();
        *client.principal.lock() = Some(Principal {
            kind: PrincipalKind::Peer,
            uid: Some(unsafe { libc::getuid() }),
            ..Default::default()
        });
        daemon.handle(&client, 1, codex_request());
        let started = dir.join("codex.started");
        let deadline = Instant::now() + Duration::from_secs(3);
        while !started.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(started.exists());
        daemon.handle(&client, 2, codex_request());
        daemon.handle(&client, 3, Request::Whoami);
        let first = loop {
            if let ServerMessage::Response { id, result } =
                rx.recv_timeout(Duration::from_secs(2)).unwrap()
            {
                result.unwrap();
                break id;
            }
        };
        if revoke {
            client.revoked.store(true, Ordering::SeqCst);
        } else {
            daemon.remove_client(client.id);
        }
        let deadline = Instant::now() + Duration::from_secs(3);
        while client.pending_launches.lock().is_some() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(client.pending_launches.lock().is_none());
        assert_eq!(first, 3, "probe blocked the reader");
        assert!(
            daemon.all_panes().is_empty(),
            "disconnected launch created a pane"
        );
        assert_eq!(std::fs::read_to_string(started).unwrap(), "started\n");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn codex_probe_rejects_oversized_or_stalled_help() {
        let dir = temp_bin_dir("codex-probe");
        let exe = make_fake_bin(&dir, "codex", true);
        for action in ["printf '%70000s' x", "exec /bin/sleep 30"] {
            std::fs::write(&exe, format!("#!/bin/sh\necho --no-daemon\n{action}\n")).unwrap();
            let start = Instant::now();
            assert!(!codex_supports_no_daemon(&exe, dir.as_os_str()));
            assert!(start.elapsed() < Duration::from_secs(5));
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn resolve_launch_maps_verified_flags_and_rejects_unsafe_inputs() {
        let dir = temp_bin_dir("flags");
        let claude = make_fake_bin(&dir, "claude", true);
        let codex = make_fake_bin(&dir, "codex", true);
        let agy = make_fake_bin(&dir, "agy", true);
        let opencode = make_fake_bin(&dir, "opencode", true);
        let pi = make_fake_bin(&dir, "pi", true);
        let dirs = vec![dir.clone()];
        let cfg = Config::default();

        let r = resolve_launch(
            &cfg,
            &dirs,
            false,
            "claude",
            Some("sonnet"),
            AgentLaunchMode::Standard,
        )
        .unwrap();
        assert_eq!(r.program, claude.display().to_string());
        assert_eq!(r.args, vec!["--model", "sonnet"]);

        let r = resolve_launch(&cfg, &dirs, false, "claude", None, AgentLaunchMode::Plan).unwrap();
        assert_eq!(r.args, vec!["--permission-mode", "plan"]);

        let r = resolve_launch(
            &cfg,
            &dirs,
            false,
            "codex",
            Some("gpt-5.4"),
            AgentLaunchMode::Plan,
        )
        .unwrap();
        assert_eq!(r.program, codex.display().to_string());
        assert_eq!(
            r.args,
            vec![
                "-m",
                "gpt-5.4",
                "--ask-for-approval",
                "on-request",
                "--sandbox",
                "read-only"
            ]
        );

        let r = resolve_launch(&cfg, &dirs, false, "agy", None, AgentLaunchMode::Plan).unwrap();
        assert_eq!(r.program, agy.display().to_string());
        assert_eq!(r.args, vec!["--mode", "plan"]);

        assert!(resolve_launch(&cfg, &dirs, true, "opencode", None, AgentLaunchMode::Plan).is_err());
        assert!(
            resolve_launch(&cfg, &dirs, true, "opencode", None, AgentLaunchMode::FullAccess)
                .is_err()
        );
        assert!(resolve_launch(&cfg, &dirs, true, "pi", None, AgentLaunchMode::Plan).is_err());
        assert!(
            resolve_launch(&cfg, &dirs, true, "pi", None, AgentLaunchMode::FullAccess).is_err()
        );
        assert_eq!(
            resolve_launch(&cfg, &dirs, false, "opencode", None, AgentLaunchMode::Standard)
                .unwrap()
                .program,
            opencode.display().to_string()
        );
        assert_eq!(
            resolve_launch(
                &cfg,
                &dirs,
                false,
                "pi",
                Some("sonnet:high"),
                AgentLaunchMode::Standard
            )
            .unwrap(),
            ResolvedLaunch {
                builtin_codex: false,
                kind: "pi".into(),
                title: "Pi".into(),
                program: pi.display().to_string(),
                args: vec!["--model".into(), "sonnet:high".into()],
            }
        );

        assert!(
            resolve_launch(&cfg, &dirs, false, "claude", None, AgentLaunchMode::FullAccess)
                .is_err()
        );
        assert!(
            resolve_launch(&cfg, &dirs, false, "codex", None, AgentLaunchMode::FullAccess).is_err()
        );
        assert!(
            resolve_launch(&cfg, &dirs, false, "agy", None, AgentLaunchMode::FullAccess).is_err()
        );

        assert_eq!(
            resolve_launch(&cfg, &dirs, true, "claude", None, AgentLaunchMode::FullAccess)
                .unwrap()
                .args,
            vec!["--dangerously-skip-permissions"]
        );
        assert_eq!(
            resolve_launch(&cfg, &dirs, true, "codex", None, AgentLaunchMode::FullAccess)
                .unwrap()
                .args,
            vec!["--dangerously-bypass-approvals-and-sandbox"]
        );
        assert_eq!(
            resolve_launch(&cfg, &dirs, true, "agy", None, AgentLaunchMode::FullAccess)
                .unwrap()
                .args,
            vec!["--dangerously-skip-permissions"]
        );

        for bad_preset in ["", "sh", "bash", "../sh", "claude/../../sh", "unknown-agent"] {
            assert!(
                resolve_launch(
                    &cfg,
                    &dirs,
                    false,
                    bad_preset,
                    None,
                    AgentLaunchMode::Standard
                )
                .is_err(),
                "must reject preset {bad_preset:?}"
            );
        }
        for bad_model in ["--exec=sh", "-m", "foo bar", "foo\nbar", "foo\x00"] {
            assert!(
                resolve_launch(
                    &cfg,
                    &dirs,
                    false,
                    "claude",
                    Some(bad_model),
                    AgentLaunchMode::Standard
                )
                .is_err(),
                "must reject model {bad_model:?}"
            );
        }

        let opts_restricted = build_launch_options(&cfg, &dirs, false);
        assert_eq!(opts_restricted.len(), 5);
        for opt in &opts_restricted {
            assert!(!opt.modes.contains(&AgentLaunchMode::FullAccess));
            if matches!(opt.kind.as_str(), "opencode" | "pi") {
                assert_eq!(opt.modes, vec![AgentLaunchMode::Standard]);
            } else {
                assert_eq!(
                    opt.modes,
                    vec![AgentLaunchMode::Standard, AgentLaunchMode::Plan]
                );
            }
        }
        let opts_full = build_launch_options(&cfg, &dirs, true);
        for opt in &opts_full {
            if matches!(opt.kind.as_str(), "claude" | "codex" | "agy") {
                assert!(opt.modes.contains(&AgentLaunchMode::FullAccess));
            } else {
                assert_eq!(opt.modes, vec![AgentLaunchMode::Standard]);
            }
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn custom_preset_shadowing_and_agent_define_override_share_discovery_and_launch_rules() {
        let dir = temp_bin_dir("precedence");
        let claude = make_fake_bin(&dir, "claude", true);
        let wrapper = make_fake_bin(&dir, "claude-wrapper", true);
        let dirs = vec![dir.clone()];

        // 1. Custom `agents.presets` named `claude` with extra args shadows built-in `claude`
        // in BOTH discovery and launch, and restricts modes to Standard only.
        let mut cfg_shadow = Config::default();
        cfg_shadow.agents.presets.push(thurm_proto::AgentPreset {
            name: "claude".into(),
            command: vec!["claude".into(), "--bare".into()],
        });
        let opts = build_launch_options(&cfg_shadow, &dirs, true);
        let claude_entries: Vec<_> = opts.iter().filter(|o| o.preset == "claude").collect();
        assert_eq!(claude_entries.len(), 1);
        assert!(claude_entries[0].available);
        assert_eq!(claude_entries[0].modes, vec![AgentLaunchMode::Standard]);

        let launched = resolve_launch(
            &cfg_shadow,
            &dirs,
            true,
            "claude",
            None,
            AgentLaunchMode::Standard,
        )
        .unwrap();
        assert_eq!(launched.program, claude.display().to_string());
        assert_eq!(launched.args, vec!["--bare"]);
        assert!(
            resolve_launch(&cfg_shadow, &dirs, true, "claude", None, AgentLaunchMode::Plan)
                .is_err()
        );
        assert!(
            resolve_launch(
                &cfg_shadow,
                &dirs,
                true,
                "claude",
                None,
                AgentLaunchMode::FullAccess
            )
            .is_err()
        );

        // 2. `agents.define` override with extra args or replacement wrapper executable is
        // restricted to Standard in BOTH discovery and launch.
        let mut cfg_def_args = Config::default();
        let mut custom_def = thurm_config::builtin_agents()
            .into_iter()
            .find(|d| d.kind == "claude")
            .unwrap();
        custom_def.launch = Some(vec!["claude".into(), "--bare".into()]);
        cfg_def_args.agents.define.push(custom_def);

        let def_opts = build_launch_options(&cfg_def_args, &dirs, true);
        let def_claude = def_opts.iter().find(|o| o.preset == "claude").unwrap();
        assert_eq!(def_claude.modes, vec![AgentLaunchMode::Standard]);
        assert!(
            resolve_launch(
                &cfg_def_args,
                &dirs,
                true,
                "claude",
                None,
                AgentLaunchMode::Plan
            )
            .is_err()
        );

        let mut cfg_def_wrapper = Config::default();
        let mut wrap_def = thurm_config::builtin_agents()
            .into_iter()
            .find(|d| d.kind == "claude")
            .unwrap();
        wrap_def.launch = Some(vec!["claude-wrapper".into()]);
        cfg_def_wrapper.agents.define.push(wrap_def);

        let wrap_opts = build_launch_options(&cfg_def_wrapper, &dirs, true);
        let wrap_claude = wrap_opts.iter().find(|o| o.preset == "claude").unwrap();
        assert!(wrap_claude.available);
        assert_eq!(wrap_claude.modes, vec![AgentLaunchMode::Standard]);
        let wrap_launched = resolve_launch(
            &cfg_def_wrapper,
            &dirs,
            true,
            "claude",
            None,
            AgentLaunchMode::Standard,
        )
        .unwrap();
        assert_eq!(wrap_launched.program, wrapper.display().to_string());
        assert!(
            resolve_launch(
                &cfg_def_wrapper,
                &dirs,
                true,
                "claude",
                None,
                AgentLaunchMode::FullAccess
            )
            .is_err()
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn full_access_policy_fails_closed_for_local_remote_ssh_share_and_plugin() {
        let dir = temp_bin_dir("policy");
        let daemon = Daemon::new(
            Config::default(),
            dir.join("s.sock"),
            dir.join("state"),
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        );

        let local_app = add_local_desktop_app_client(&daemon);

        // A same-user UI client granted `ext_ui = true` solely via `THURM_TRUST_UI_CLIENTS=1`
        // (without actual bundle verification, so `verified_local_app == false`) must NOT satisfy
        // local-only Full Access.
        let unverified_trust_env_ui = add_local_client(&daemon);
        *unverified_trust_env_ui.peer_pid.lock() = Some(std::process::id());
        unverified_trust_env_ui.ui.store(true, Ordering::Relaxed);
        unverified_trust_env_ui.ext_ui.store(true, Ordering::Relaxed);
        assert!(unverified_trust_env_ui.is_local_desktop_app());
        assert!(!unverified_trust_env_ui.is_verified_local_desktop_app());
        // Outside an app bundle, `peer_is_verified_bundle_app` is always false on a real Unix
        // socket pair even if `THURM_TRUST_UI_CLIENTS=1` would admit `ext_ui`.
        let (sock_a, _sock_b) = std::os::unix::net::UnixStream::pair().unwrap();
        assert!(!crate::daemon::ext::peer_is_verified_bundle_app(&sock_a));

        // Same-user Unix peer with NO peer_pid and no ext_ui (unverified identity) must NOT
        // satisfy positive local identity under local-only Full Access.
        let unverified_no_pid = add_local_client(&daemon);

        // Same-user Unix peer whose peer_pid is a non-CLI, non-app executable (simulates custom
        // Homebrew/Nix sshd, dropbear, or socat not matched by `is_trusted_ssh_peer`, with no
        // mobile or passive capabilities) must ALSO fail closed under local-only Full Access.
        let custom_forwarder = add_local_client(&daemon);
        *custom_forwarder.peer_pid.lock() = Some(std::process::id());
        assert!(!daemon.is_trusted_ssh_peer(&custom_forwarder));
        assert!(!custom_forwarder.is_local_cli());
        assert!(!custom_forwarder.is_local_desktop_app());

        // Same-user SSH forwarded peer with NO mobile or passive_ui capabilities (and even if
        // `ui`/`ext_ui` were set) must STILL be classified as remote!
        const SSH_PID: u32 = 424_242;
        daemon.set_test_ssh_peer_pid(SSH_PID);
        let ssh_client = add_local_desktop_app_client(&daemon);
        *ssh_client.peer_pid.lock() = Some(SSH_PID);
        assert!(daemon.is_trusted_ssh_peer(&ssh_client));

        let (tailnet_client, _) = daemon.add_client();
        *tailnet_client.principal.lock() = Some(Principal {
            kind: PrincipalKind::Tailscale,
            user_id: Some(42),
            node: Some("phone".into()),
            display: "user@example".into(),
            ..Default::default()
        });

        let mobile_ssh_client = add_local_desktop_app_client(&daemon);
        mobile_ssh_client.mobile.store(true, Ordering::Relaxed);

        let passive_client = add_local_desktop_app_client(&daemon);
        passive_client.passive_ui.store(true, Ordering::Relaxed);

        let plugin_client = add_local_desktop_app_client(&daemon);
        *plugin_client.plugin.lock() = Some("my-plugin".into());

        // Default config: everyone denied.
        let mut cfg = Config::default();
        assert!(!daemon.full_access_allowed_for_client(&cfg, &local_app));
        assert!(!daemon.full_access_allowed_for_client(&cfg, &unverified_trust_env_ui));
        assert!(!daemon.full_access_allowed_for_client(&cfg, &unverified_no_pid));
        assert!(!daemon.full_access_allowed_for_client(&cfg, &custom_forwarder));
        assert!(!daemon.full_access_allowed_for_client(&cfg, &ssh_client));
        assert!(!daemon.full_access_allowed_for_client(&cfg, &tailnet_client));
        assert!(!daemon.full_access_allowed_for_client(&cfg, &mobile_ssh_client));
        assert!(!daemon.full_access_allowed_for_client(&cfg, &passive_client));
        assert!(!daemon.full_access_allowed_for_client(&cfg, &plugin_client));

        // Local opt-in only: ONLY bundle-verified local desktop app allowed; `THURM_TRUST_UI_CLIENTS`
        // UI, unverified same-user peers, custom forwarders, SSH, tailnet, mobile, passive, and
        // plugins all denied.
        cfg.agents.launcher_allow_full_access = true;
        assert!(daemon.full_access_allowed_for_client(&cfg, &local_app));
        assert!(!daemon.full_access_allowed_for_client(&cfg, &unverified_trust_env_ui));
        assert!(!daemon.full_access_allowed_for_client(&cfg, &unverified_no_pid));
        assert!(!daemon.full_access_allowed_for_client(&cfg, &custom_forwarder));
        assert!(!daemon.full_access_allowed_for_client(&cfg, &ssh_client));
        assert!(!daemon.full_access_allowed_for_client(&cfg, &tailnet_client));
        assert!(!daemon.full_access_allowed_for_client(&cfg, &mobile_ssh_client));
        assert!(!daemon.full_access_allowed_for_client(&cfg, &passive_client));
        assert!(!daemon.full_access_allowed_for_client(&cfg, &plugin_client));

        // Remote opt-in without host opt-in: still denied (must enable both).
        cfg.agents.launcher_allow_full_access = false;
        cfg.agents.launcher_allow_remote_full_access = true;
        assert!(!daemon.full_access_allowed_for_client(&cfg, &local_app));
        assert!(!daemon.full_access_allowed_for_client(&cfg, &unverified_trust_env_ui));
        assert!(!daemon.full_access_allowed_for_client(&cfg, &unverified_no_pid));
        assert!(!daemon.full_access_allowed_for_client(&cfg, &custom_forwarder));
        assert!(!daemon.full_access_allowed_for_client(&cfg, &ssh_client));
        assert!(!daemon.full_access_allowed_for_client(&cfg, &tailnet_client));

        // Both enabled: local, unverified/custom-forwarded, SSH, and remote allowed; plugin denied.
        cfg.agents.launcher_allow_full_access = true;
        assert!(daemon.full_access_allowed_for_client(&cfg, &local_app));
        assert!(daemon.full_access_allowed_for_client(&cfg, &unverified_trust_env_ui));
        assert!(daemon.full_access_allowed_for_client(&cfg, &unverified_no_pid));
        assert!(daemon.full_access_allowed_for_client(&cfg, &custom_forwarder));
        assert!(daemon.full_access_allowed_for_client(&cfg, &ssh_client));
        assert!(daemon.full_access_allowed_for_client(&cfg, &tailnet_client));
        assert!(daemon.full_access_allowed_for_client(&cfg, &mobile_ssh_client));
        assert!(daemon.full_access_allowed_for_client(&cfg, &passive_client));
        assert!(!daemon.full_access_allowed_for_client(&cfg, &plugin_client));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn protected_launcher_settings_and_share_and_ext_acls_and_hello_caps_fail_closed() {
        use thurm_proto::{CAP_AGENT_LAUNCHER, PROTOCOL_VERSION, Request, Response, ShareMode, ShareScope};

        let dir = temp_bin_dir("acls");
        let daemon = Daemon::new(
            Config::default(),
            dir.join("s.sock"),
            dir.join("state"),
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        );

        let local = add_local_client(&daemon);

        let (remote, _) = daemon.add_client();
        *remote.principal.lock() = Some(Principal {
            kind: PrincipalKind::Tailscale,
            user_id: Some(77),
            node: Some("iphone".into()),
            display: "user@example".into(),
            ..Default::default()
        });

        // Regular Hello advertises CAP_AGENT_LAUNCHER.
        let normal_hello = daemon
            .dispatch(
                &local,
                Request::Hello {
                    client: "test-local".into(),
                    version: PROTOCOL_VERSION,
                    ui: false,
                    capabilities: vec![CAP_AGENT_LAUNCHER.into()],
                },
            )
            .unwrap();
        match normal_hello {
            Response::Hello { capabilities, .. } => {
                assert!(capabilities.iter().any(|c| c == CAP_AGENT_LAUNCHER));
            }
            other => panic!("expected Hello, got {other:?}"),
        }

        // Protected launcher keys (booleans AND launcher_models + provider descendants) cannot
        // be flipped by remote clients, non-CLI local clients, or extensions.
        for key in [
            "agents.launcher_allow_full_access",
            "agents.launcher_allow_remote_full_access",
            "agents.launcher_models",
            "agents.launcher_models.claude",
            "agents.acp",
            "agents.acp.auto_intercept",
            "agents.acp.custom",
        ] {
            assert!(super::super::dispatch::is_protected_agent_setting_key(key));
            let req = Request::SetSetting {
                key: key.into(),
                value: if key.contains("models") {
                    "[\"sonnet\"]".into()
                } else if key == "agents.acp.custom" {
                    "[]".into()
                } else if key == "agents.acp" {
                    "{}".into()
                } else {
                    "true".into()
                },
            };
            assert!(daemon.dispatch(&remote, req.clone()).is_err());
            let non_cli_err = daemon.dispatch(&local, req.clone()).unwrap_err();
            assert!(
                non_cli_err.contains("local thurm CLI"),
                "key={key}: {non_cli_err}"
            );
            let ext_err = daemon
                .ext_call(
                    &local,
                    thurm_proto::ext::method::REQUEST,
                    serde_json::json!({ "request": req }),
                )
                .unwrap_err();
            assert!(
                ext_err.contains("cannot be modified by extensions"),
                "key={key}: {ext_err}"
            );
        }

        // Extensions cannot invoke LaunchAgentPane with FullAccess even if host allows it.
        let ext_full_err = daemon
            .ext_call(
                &local,
                thurm_proto::ext::method::REQUEST,
                serde_json::json!({
                    "request": {
                        "LaunchAgentPane": {
                            "preset": "claude",
                            "mode": "full_access"
                        }
                    }
                }),
            )
            .unwrap_err();
        assert!(ext_full_err.contains("not through `request`"), "{ext_full_err}");

        // Share connections omit CAP_AGENT_LAUNCHER in Hello and deny both launcher RPCs.
        let pane = daemon
            .create_pane(
                CreatePane {
                    command: Some(vec!["/bin/sh".into(), "-c".into(), "sleep 30".into()]),
                    ..Default::default()
                },
                None,
            )
            .unwrap();
        let created = daemon
            .dispatch(
                &local,
                Request::CreateShare {
                    scope: ShareScope::Pane(pane),
                    mode: ShareMode::Interactive,
                    ttl_secs: 60,
                    label: None,
                },
            )
            .unwrap();
        let (share_id, secret) = match created {
            Response::ShareCreated { share, secret } => (share.id, secret),
            other => panic!("expected ShareCreated, got {other:?}"),
        };
        let (guest, _) = daemon.add_client();
        guest.share_pending.store(true, Ordering::Release);
        *guest.expected_share_id.lock() = Some(share_id.clone());

        let share_hello = daemon
            .dispatch(
                &guest,
                Request::Hello {
                    client: "share-guest".into(),
                    version: PROTOCOL_VERSION,
                    ui: false,
                    capabilities: vec![CAP_AGENT_LAUNCHER.into()],
                },
            )
            .unwrap();
        match share_hello {
            Response::Hello { capabilities, .. } => {
                assert!(
                    !capabilities.iter().any(|c| c == CAP_AGENT_LAUNCHER),
                    "share Hello must omit CAP_AGENT_LAUNCHER"
                );
            }
            other => panic!("expected Hello, got {other:?}"),
        }

        daemon
            .dispatch(&guest, Request::AuthenticateShare { share_id, secret })
            .unwrap();

        for denied in [
            Request::ListAgentLaunchOptions,
            Request::LaunchAgentPane {
                preset: "claude".into(),
                cwd: None,
                inherit_cwd_from: None,
                size: PaneSize::default(),
                model: None,
                mode: AgentLaunchMode::Standard,
                initial_prompt: None,
                idempotency_key: None,
            },
        ] {
            let err = daemon.dispatch(&guest, denied).unwrap_err();
            assert_eq!(err, "not allowed for this share");
        }

        let _ = daemon.close_pane(pane);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn launch_agent_pane_rejects_oversized_or_missing_cwd_and_recovers_after_binary_removal() {
        let dir = temp_bin_dir("cwd-idem");
        let bin_dir = dir.join("bin");
        let fake_claude = bin_dir.join("claude");
        std::fs::create_dir_all(&bin_dir).unwrap();
        std::fs::write(&fake_claude, "#!/bin/sh\nsleep 30\n").unwrap();
        std::fs::set_permissions(&fake_claude, std::fs::Permissions::from_mode(0o755)).unwrap();

        let mut cfg = Config::default();
        cfg.agents.install_hooks = false;
        let daemon = Daemon::new(
            cfg,
            dir.join("s.sock"),
            dir.join("state"),
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        );
        let local = add_local_desktop_app_client(&daemon);
        let tool_dirs = vec![bin_dir.clone()];

        // 1. Oversized printable cwd (>4096 bytes) is rejected before caching or spawning.
        let huge_cwd = format!("/{}", "a".repeat(MAX_CWD_BYTES));
        let err = daemon
            .launch_agent_pane_with_dirs(
                &local,
                LaunchAgentPaneParams {
                    preset: "claude".into(),
                    cwd: Some(huge_cwd),
                    inherit_cwd_from: None,
                    size: PaneSize::default(),
                    model: None,
                    mode: AgentLaunchMode::Standard,
                    initial_prompt: None,
                    idempotency_key: Some("huge-cwd-key".into()),
                },
                &tool_dirs,
            )
            .unwrap_err();
        assert!(err.contains("4096"), "{err}");
        assert!(daemon.all_panes().is_empty());

        // 2. Missing explicit cwd fails without creating a pane or scheduling a prompt.
        let missing_dir = dir.join("nonexistent-project");
        let err = daemon
            .launch_agent_pane_with_dirs(
                &local,
                LaunchAgentPaneParams {
                    preset: "claude".into(),
                    cwd: Some(missing_dir.display().to_string()),
                    inherit_cwd_from: None,
                    size: PaneSize::default(),
                    model: None,
                    mode: AgentLaunchMode::Standard,
                    initial_prompt: Some("should never schedule".into()),
                    idempotency_key: Some("missing-cwd-key".into()),
                },
                &tool_dirs,
            )
            .unwrap_err();
        assert!(err.contains("working directory is not available"), "{err}");
        assert!(daemon.all_panes().is_empty());

        // 3. Missing inherit_cwd_from pane fails cleanly without falling back to HOME.
        let err = daemon
            .launch_agent_pane_with_dirs(
                &local,
                LaunchAgentPaneParams {
                    preset: "claude".into(),
                    cwd: None,
                    inherit_cwd_from: Some(9999),
                    size: PaneSize::default(),
                    model: None,
                    mode: AgentLaunchMode::Standard,
                    initial_prompt: None,
                    idempotency_key: None,
                },
                &tool_dirs,
            )
            .unwrap_err();
        assert!(err.contains("does not exist"), "{err}");

        // 4. Successful idempotent launch recovers the live PaneId even after the binary is removed!
        let pane_id = daemon
            .launch_agent_pane_with_dirs(
                &local,
                LaunchAgentPaneParams {
                    preset: "claude".into(),
                    cwd: Some(dir.display().to_string()),
                    inherit_cwd_from: None,
                    size: PaneSize::default(),
                    model: None,
                    mode: AgentLaunchMode::Standard,
                    initial_prompt: None,
                    idempotency_key: Some("recover-after-rm".into()),
                },
                &tool_dirs,
            )
            .unwrap();
        std::fs::remove_file(&fake_claude).unwrap();
        let recovered = daemon
            .launch_agent_pane_with_dirs(
                &local,
                LaunchAgentPaneParams {
                    preset: "claude".into(),
                    cwd: Some(dir.display().to_string()),
                    inherit_cwd_from: None,
                    size: PaneSize::default(),
                    model: None,
                    mode: AgentLaunchMode::Standard,
                    initial_prompt: None,
                    idempotency_key: Some("recover-after-rm".into()),
                },
                &tool_dirs,
            )
            .unwrap();
        assert_eq!(recovered, pane_id);

        let _ = daemon.close_pane(pane_id);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn prompt_schedule_failure_closes_pane_and_does_not_cache_idempotency() {
        let dir = temp_bin_dir("sched-fail");
        let bin_dir = dir.join("bin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        let fake_claude = bin_dir.join("claude");
        std::fs::write(&fake_claude, "#!/bin/sh\nsleep 30\n").unwrap();
        std::fs::set_permissions(&fake_claude, std::fs::Permissions::from_mode(0o755)).unwrap();

        let mut cfg = Config::default();
        cfg.agents.install_hooks = false;
        let daemon = Daemon::new(
            cfg,
            dir.join("s.sock"),
            dir.join("state"),
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        );
        let local = add_local_desktop_app_client(&daemon);
        let tool_dirs = vec![bin_dir.clone()];

        daemon
            .fail_next_launcher_prompt_submit
            .store(true, Ordering::Release);
        let err = daemon
            .launch_agent_pane_with_dirs(
                &local,
                LaunchAgentPaneParams {
                    preset: "claude".into(),
                    cwd: Some(dir.display().to_string()),
                    inherit_cwd_from: None,
                    size: PaneSize::default(),
                    model: None,
                    mode: AgentLaunchMode::Standard,
                    initial_prompt: Some("must fail cleanly".into()),
                    idempotency_key: Some("retry-after-sched-fail".into()),
                },
                &tool_dirs,
            )
            .unwrap_err();
        assert!(err.contains("failed to schedule initial launcher prompt"), "{err}");
        assert!(
            daemon.all_panes().is_empty(),
            "failed prompt schedule must close the newly created pane"
        );

        // Retrying with the exact same idempotency key succeeds cleanly (error was not cached).
        let pane_id = daemon
            .launch_agent_pane_with_dirs(
                &local,
                LaunchAgentPaneParams {
                    preset: "claude".into(),
                    cwd: Some(dir.display().to_string()),
                    inherit_cwd_from: None,
                    size: PaneSize::default(),
                    model: None,
                    mode: AgentLaunchMode::Standard,
                    initial_prompt: Some("must fail cleanly".into()),
                    idempotency_key: Some("retry-after-sched-fail".into()),
                },
                &tool_dirs,
            )
            .unwrap();
        assert_eq!(daemon.all_panes().len(), 1);

        let _ = daemon.close_pane(pane_id);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn expired_deadline_and_user_input_prevent_initial_prompt_submission() {
        use thurm_proto::Request;

        let dir = temp_bin_dir("guard");
        let bin_dir = dir.join("bin");
        let prompt_file = dir.join("prompt.txt");
        std::fs::create_dir_all(&bin_dir).unwrap();
        let fake_claude = bin_dir.join("claude");
        std::fs::write(
            &fake_claude,
            format!("#!/bin/sh\nexec /bin/cat > '{}'\n", prompt_file.display()),
        )
        .unwrap();
        std::fs::set_permissions(&fake_claude, std::fs::Permissions::from_mode(0o755)).unwrap();

        let mut cfg = Config::default();
        cfg.agents.idle_after_ms = 50;
        cfg.agents.install_hooks = false;
        let daemon = Daemon::new(
            cfg,
            dir.join("s.sock"),
            dir.join("state"),
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        );
        let local = add_local_desktop_app_client(&daemon);
        let tool_dirs = vec![bin_dir.clone()];

        let pane = daemon
            .launch_agent_pane_with_dirs(
                &local,
                LaunchAgentPaneParams {
                    preset: "claude".into(),
                    cwd: Some(dir.display().to_string()),
                    inherit_cwd_from: None,
                    size: PaneSize::default(),
                    model: None,
                    mode: AgentLaunchMode::Standard,
                    initial_prompt: None,
                    idempotency_key: None,
                },
                &tool_dirs,
            )
            .unwrap();

        // Wait until `cat` is the foreground process and attach a session-start hook so the
        // pane is genuinely ready to accept an agent prompt.
        let wait_deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < wait_deadline {
            if let Some(p) = daemon.pane(pane) {
                let fg = p.state.lock().pty.foreground_pgrp();
                if fg
                    .and_then(crate::procinfo::process_info)
                    .is_some_and(|info| !crate::procinfo::is_shell(&info.name))
                {
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        let fg_pgrp = daemon
            .pane(pane)
            .and_then(|p| p.state.lock().pty.foreground_pgrp());
        daemon
            .dispatch(
                &local,
                Request::AgentHook {
                    pane,
                    agent: "claude".into(),
                    event: "session-start".into(),
                    session_id: Some("guard-sess".into()),
                    message: None,
                    transcript_path: None,
                    pgrp: fg_pgrp,
                },
            )
            .unwrap();

        // 1. Expired queued job deadline sends nothing.
        let expired = Instant::now() - Duration::from_millis(1);
        daemon.dispatch_initial_launcher_prompt(
            pane,
            "expired-prompt".into(),
            "claude".into(),
            expired,
        );
        assert_eq!(
            daemon
                .submit_launcher_initial_prompt(
                    pane,
                    "expired-prompt",
                    "claude",
                    expired,
                    INITIAL_PROMPT_SUBMIT_TIMEOUT_MS,
                )
                .unwrap(),
            LauncherPromptOutcome::Expired
        );

        // 2. Raw user Request::Input immediately before submission causes admission to return
        // UserTyped and send zero prompt bytes.
        daemon
            .dispatch(
                &local,
                Request::Input {
                    pane,
                    data: b"user-typed\n".to_vec(),
                },
            )
            .unwrap();
        assert_eq!(
            daemon
                .submit_launcher_initial_prompt(
                    pane,
                    "late-launcher-prompt",
                    "claude",
                    Instant::now() + Duration::from_secs(10),
                    INITIAL_PROMPT_SUBMIT_TIMEOUT_MS,
                )
                .unwrap(),
            LauncherPromptOutcome::UserTyped
        );

        let wait_out = Instant::now() + Duration::from_secs(3);
        let mut recorded = String::new();
        while Instant::now() < wait_out {
            if let Ok(s) = std::fs::read_to_string(&prompt_file)
                && !s.is_empty()
            {
                recorded = s;
                break;
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        assert_eq!(recorded.trim(), "user-typed");
        assert!(!recorded.contains("expired-prompt"));
        assert!(!recorded.contains("late-launcher-prompt"));

        let _ = daemon.close_pane(pane);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn direct_launcher_argv_is_never_persisted_or_replayed_after_full_access_revoked() {
        let dir = temp_bin_dir("persist-policy");
        let bin_dir = dir.join("bin");
        let state_dir = dir.join("state");
        let marker = dir.join("full-access-replayed");
        std::fs::create_dir_all(&bin_dir).unwrap();
        let fake_claude = bin_dir.join("claude");
        std::fs::write(
            &fake_claude,
            format!(
                "#!/bin/sh\nfor a in \"$@\"; do if [ \"$a\" = \"--dangerously-skip-permissions\" ]; then printf 'yes\\n' >> '{}'; fi; done\nsleep 30\n",
                marker.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&fake_claude, std::fs::Permissions::from_mode(0o755)).unwrap();

        let mut cfg = Config::default();
        cfg.agents.install_hooks = false;
        cfg.agents.launcher_allow_full_access = true;
        cfg.session.persist = true;
        cfg.session.resume_programs = thurm_config::ResumeProgramsMode::Off;
        cfg.session.resume_agents = false;

        let daemon = Daemon::new(
            cfg,
            dir.join("s.sock"),
            state_dir.clone(),
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        );
        let local = add_local_desktop_app_client(&daemon);
        let tool_dirs = vec![bin_dir.clone()];

        let pane_id = daemon
            .launch_agent_pane_with_dirs(
                &local,
                LaunchAgentPaneParams {
                    preset: "claude".into(),
                    cwd: Some(dir.display().to_string()),
                    inherit_cwd_from: None,
                    size: PaneSize::default(),
                    model: None,
                    mode: AgentLaunchMode::FullAccess,
                    initial_prompt: None,
                    idempotency_key: None,
                },
                &tool_dirs,
            )
            .unwrap();

        // Wait for initial launch to record once.
        let deadline = Instant::now() + Duration::from_secs(5);
        while !marker.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(15));
        }
        assert!(marker.exists(), "initial FullAccess launch should run");
        let _ = std::fs::remove_file(&marker);

        // Verify handoff omits legacy `command` (so rolling back to an older daemon cannot adopt
        // or persist Full Access argv), while preserving `direct_launcher = true` and
        // `launcher_command` for newer adopters.
        let handoff = daemon.handoff(-1, false, None);
        assert_eq!(handoff.panes.len(), 1);
        assert!(handoff.panes[0].direct_launcher);
        assert!(
            handoff.panes[0].command.is_none(),
            "legacy PaneHandoff.command must be None for direct launcher panes: {:?}",
            handoff.panes[0].command
        );
        assert!(
            handoff.panes[0].launcher_command.is_some(),
            "newer adopters retain launcher_command separately"
        );
        // Simulate an older daemon reading only legacy fields from JSON (`command` only).
        let handoff_json = serde_json::to_value(&handoff.panes[0]).unwrap();
        assert!(handoff_json.get("command").is_none_or(|v| v.is_null()));

        // Save session snapshot and verify `PaneSnapshot.command` is `None` and
        // `direct_launcher` is `true`.
        daemon.save_session().unwrap();
        let store = crate::persist::Store::new(state_dir.clone());
        let snap = store.load().expect("snapshot saved");
        assert_eq!(snap.panes.len(), 1);
        assert!(snap.panes[0].direct_launcher);
        assert!(
            snap.panes[0].command.is_none(),
            "direct launcher argv must not be stored in PaneSnapshot.command: {:?}",
            snap.panes[0].command
        );

        let _ = daemon.close_pane(pane_id);
        drop(daemon);

        // Restore with Full Access REVOKED and both resume paths off: pane restores as plain
        // shell and NEVER re-executes `--dangerously-skip-permissions`.
        let mut cfg_revoked = Config::default();
        cfg_revoked.agents.install_hooks = false;
        cfg_revoked.agents.launcher_allow_full_access = false;
        cfg_revoked.session.persist = true;
        cfg_revoked.session.resume_programs = thurm_config::ResumeProgramsMode::Off;
        cfg_revoked.session.resume_agents = false;

        let daemon2 = Daemon::new(
            cfg_revoked,
            dir.join("s2.sock"),
            state_dir,
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        );
        daemon2.restore_session();
        std::thread::sleep(Duration::from_millis(250));
        assert!(
            !marker.exists(),
            "restored pane must not replay direct launcher FullAccess flags"
        );
        for p in daemon2.all_panes() {
            let _ = daemon2.close_pane(p.id);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn launch_agent_pane_idempotency_direct_exec_no_login_shell_and_background_prompt_dispatch() {
        use thurm_proto::{Request, Response};

        let dir = temp_bin_dir("e2e");
        let bin_dir = dir.join("bin");
        let fake_home = dir.join("fake-home");
        let login_marker = dir.join("login-shell-ran");
        let argv_tmp = dir.join("argv.txt.tmp");
        let argv_file = dir.join("argv.txt");
        let prompt_file = dir.join("prompt.txt");

        // Prepare login-shell startup markers across zsh, bash, sh, and fish so an ordinary
        // explicit-command pane triggers `login_marker`, proving our direct-exec test would fail
        // if LaunchAgentPane ever fell back to `shell::spawn_options`.
        std::fs::create_dir_all(fake_home.join(".config/fish")).unwrap();
        let touch_marker = format!("touch '{}'\n", login_marker.display());
        for rel in [
            ".zshenv",
            ".zprofile",
            ".bash_profile",
            ".profile",
            ".config/fish/config.fish",
        ] {
            std::fs::write(fake_home.join(rel), &touch_marker).unwrap();
        }

        // Fake `claude` writes argv atomically (tmp -> mv) then `exec`s `head -n 1` (non-shell)
        // to capture the dispatched initial prompt line.
        std::fs::create_dir_all(&bin_dir).unwrap();
        let fake_claude = bin_dir.join("claude");
        let script = format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}' && mv '{}' '{}'\nexec head -n 1 > '{}'\n",
            argv_tmp.display(),
            argv_tmp.display(),
            argv_file.display(),
            prompt_file.display()
        );
        std::fs::write(&fake_claude, script).unwrap();
        std::fs::set_permissions(&fake_claude, std::fs::Permissions::from_mode(0o755)).unwrap();

        let mut cfg = Config::default();
        cfg.agents.idle_after_ms = 50;
        cfg.agents.install_hooks = false;
        cfg.terminal
            .env
            .insert("HOME".into(), fake_home.display().to_string());
        cfg.terminal
            .env
            .insert("ZDOTDIR".into(), fake_home.display().to_string());
        cfg.terminal.env.insert(
            "XDG_CONFIG_HOME".into(),
            fake_home.join(".config").display().to_string(),
        );
        let daemon = Daemon::new(
            cfg,
            dir.join("s.sock"),
            dir.join("state"),
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        );
        let local = add_local_client(&daemon);

        // Positive control: an ordinary explicit-command pane runs the login shell and creates
        // `login_marker`.
        let control_pane = daemon
            .create_pane(
                CreatePane {
                    command: Some(vec!["/usr/bin/true".into()]),
                    cwd: Some(dir.display().to_string()),
                    ..Default::default()
                },
                None,
            )
            .unwrap();
        let ctrl_deadline = Instant::now() + Duration::from_secs(5);
        while !login_marker.exists() && Instant::now() < ctrl_deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            login_marker.exists(),
            "positive control: ordinary CreatePane must execute login shell startup"
        );
        let _ = daemon.close_pane(control_pane);
        std::fs::remove_file(&login_marker).unwrap();

        let tool_dirs = vec![bin_dir.clone()];
        let opts = build_launch_options(&daemon.config.read(), &tool_dirs, false);
        assert!(opts.iter().any(|o| o.kind == "claude" && o.available));

        let launch_start = Instant::now();
        let pane1 = daemon
            .launch_agent_pane_with_dirs(
                &local,
                LaunchAgentPaneParams {
                    preset: "claude".into(),
                    cwd: Some(dir.display().to_string()),
                    inherit_cwd_from: None,
                    size: PaneSize {
                        cols: 80,
                        rows: 24,
                        cell_width: 8,
                        cell_height: 16,
                    },
                    model: Some("sonnet".into()),
                    mode: AgentLaunchMode::Plan,
                    initial_prompt: Some("Hello from launcher".into()),
                    idempotency_key: Some("launch-idem-1".into()),
                },
                &tool_dirs,
            )
            .unwrap();
        assert!(
            launch_start.elapsed() < Duration::from_secs(5),
            "LaunchAgentPane blocked for {:?}",
            launch_start.elapsed()
        );

        // Idempotent replay with different viewport size returns the exact same PaneId.
        let pane1_replay = daemon
            .launch_agent_pane_with_dirs(
                &local,
                LaunchAgentPaneParams {
                    preset: "claude".into(),
                    cwd: Some(dir.display().to_string()),
                    inherit_cwd_from: None,
                    size: PaneSize {
                        cols: 120,
                        rows: 40,
                        cell_width: 8,
                        cell_height: 16,
                    },
                    model: Some("sonnet".into()),
                    mode: AgentLaunchMode::Plan,
                    initial_prompt: Some("Hello from launcher".into()),
                    idempotency_key: Some("launch-idem-1".into()),
                },
                &tool_dirs,
            )
            .unwrap();
        assert_eq!(pane1_replay, pane1);

        // Reusing the same key with a different model errors cleanly.
        let mismatch = daemon
            .launch_agent_pane_with_dirs(
                &local,
                LaunchAgentPaneParams {
                    preset: "claude".into(),
                    cwd: Some(dir.display().to_string()),
                    inherit_cwd_from: None,
                    size: PaneSize::default(),
                    model: Some("opus".into()),
                    mode: AgentLaunchMode::Plan,
                    initial_prompt: Some("Hello from launcher".into()),
                    idempotency_key: Some("launch-idem-1".into()),
                },
                &tool_dirs,
            )
            .unwrap_err();
        assert!(
            mismatch.contains("different LaunchAgentPane parameters"),
            "{mismatch}"
        );

        // Wait for atomically renamed argv_file; verify exact flags AND no login shell ran!
        let deadline = Instant::now() + Duration::from_secs(5);
        while !argv_file.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        let argv_recorded = std::fs::read_to_string(&argv_file).unwrap();
        assert_eq!(
            argv_recorded.lines().collect::<Vec<_>>(),
            vec!["--model", "sonnet", "--permission-mode", "plan"]
        );
        assert!(
            !login_marker.exists(),
            "LaunchAgentPane must execute directly without starting a login shell"
        );

        let resp = daemon
            .dispatch(&local, Request::ListAgentLaunchOptions)
            .unwrap();
        match resp {
            Response::AgentLaunchOptions(list) => {
                assert!(list.iter().any(|o| o.kind == "claude"));
                assert!(
                    list.iter()
                        .all(|o| !o.modes.contains(&AgentLaunchMode::FullAccess))
                );
            }
            other => panic!("expected AgentLaunchOptions, got {other:?}"),
        }

        let fg_pgrp = daemon
            .pane(pane1)
            .and_then(|p| p.state.lock().pty.foreground_pgrp());
        daemon
            .dispatch(
                &local,
                Request::AgentHook {
                    pane: pane1,
                    agent: "claude".into(),
                    event: "session-start".into(),
                    session_id: Some("test-sess-1".into()),
                    message: None,
                    transcript_path: None,
                    pgrp: fg_pgrp,
                },
            )
            .unwrap();
        let prompt_deadline = Instant::now() + Duration::from_secs(5);
        let mut received_prompt = String::new();
        while Instant::now() < prompt_deadline {
            if let Ok(content) = std::fs::read_to_string(&prompt_file)
                && !content.is_empty()
            {
                received_prompt = content;
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        assert!(
            received_prompt.contains("Hello from launcher"),
            "unexpected prompt received: {received_prompt:?}"
        );

        let _ = daemon.close_pane(pane1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn startup_prompt_retry_preserves_terminal_selection() {
        use thurm_proto::{Request, SelectionOp};

        let dir = temp_bin_dir("selection-retry");
        let bin_dir = dir.join("bin");
        let ready_file = dir.join("ready");
        std::fs::create_dir_all(&bin_dir).unwrap();
        let fake_claude = bin_dir.join("claude");
        std::fs::write(
            &fake_claude,
            format!(
                "#!/bin/sh\n: > '{}'\nexec head -n 1 > /dev/null\n",
                ready_file.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&fake_claude, std::fs::Permissions::from_mode(0o755)).unwrap();

        let mut cfg = Config::default();
        cfg.agents.install_hooks = false;
        let daemon = Daemon::new(
            cfg,
            dir.join("s.sock"),
            dir.join("state"),
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        );
        let local = add_local_client(&daemon);
        let tool_dirs = vec![bin_dir.clone()];

        let pane_id = daemon
            .launch_agent_pane_with_dirs(
                &local,
                LaunchAgentPaneParams {
                    preset: "claude".into(),
                    cwd: Some(dir.display().to_string()),
                    inherit_cwd_from: None,
                    size: PaneSize::default(),
                    model: None,
                    mode: AgentLaunchMode::Standard,
                    initial_prompt: None,
                    idempotency_key: None,
                },
                &tool_dirs,
            )
            .unwrap();

        // Wait until `head` is the non-shell foreground process.
        let wait = Instant::now() + Duration::from_secs(5);
        while Instant::now() < wait {
            if ready_file.exists()
                && let Some(p) = daemon.pane(pane_id)
                && let Some(fg) = p.state.lock().pty.foreground_pgrp()
                && let Some(proc_info) = crate::procinfo::process_info(fg)
                && !crate::procinfo::is_shell(&proc_info.name)
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        let fg_pgrp = daemon
            .pane(pane_id)
            .and_then(|p| p.state.lock().pty.foreground_pgrp());
        // Mark the agent as detected AND `Working` so `prompt.reserve(status)` rejects the retry.
        daemon
            .dispatch(
                &local,
                Request::AgentHook {
                    pane: pane_id,
                    agent: "claude".into(),
                    event: "prompt-submit".into(),
                    session_id: Some("sel-sess".into()),
                    message: None,
                    transcript_path: None,
                    pgrp: fg_pgrp,
                },
            )
            .unwrap();
        assert_eq!(
            daemon
                .pane(pane_id)
                .unwrap()
                .state
                .lock()
                .agent
                .state()
                .map(|s| s.status),
            Some(thurm_proto::AgentStatus::Working)
        );

        // Populate terminal text and establish a selection.
        {
            let pane = daemon.pane(pane_id).unwrap();
            let mut st = pane.state.lock();
            st.term.print("important selected line\r\n");
            st.term.selection(SelectionOp::SelectAll);
            assert!(st.term.has_selection(), "selection must exist before retry");
        }

        // Background launcher retry while agent is Working fails with busy error, and MUST NOT
        // clear the user's terminal selection.
        let err = daemon
            .submit_launcher_initial_prompt(
                pane_id,
                "startup prompt",
                "claude",
                Instant::now() + Duration::from_secs(5),
                INITIAL_PROMPT_SUBMIT_TIMEOUT_MS,
            )
            .unwrap_err();
        assert!(
            !err.is_empty(),
            "expected busy rejection while agent is working"
        );
        {
            let pane = daemon.pane(pane_id).unwrap();
            let st = pane.state.lock();
            assert!(
                st.term.has_selection(),
                "rejected launcher prompt retry must preserve terminal selection"
            );
            assert!(
                st.term.selection_text().contains("important selected line"),
                "selection contents must remain intact"
            );
        }

        let _ = daemon.close_pane(pane_id);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn startup_prompt_expiry_checked_under_pty_outbox_mutex() {
        use thurm_proto::Request;

        let dir = temp_bin_dir("outbox-expiry");
        let bin_dir = dir.join("bin");
        let ready_file = dir.join("ready");
        let prompt_file = dir.join("prompt.txt");
        std::fs::create_dir_all(&bin_dir).unwrap();
        let fake_claude = bin_dir.join("claude");
        std::fs::write(
            &fake_claude,
            format!(
                "#!/bin/sh\n: > '{}'\nexec head -n 1 > '{}'\n",
                ready_file.display(),
                prompt_file.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&fake_claude, std::fs::Permissions::from_mode(0o755)).unwrap();

        let mut cfg = Config::default();
        cfg.agents.install_hooks = false;
        let daemon = Daemon::new(
            cfg,
            dir.join("s.sock"),
            dir.join("state"),
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        );
        let local = add_local_client(&daemon);
        let tool_dirs = vec![bin_dir.clone()];

        let pane_id = daemon
            .launch_agent_pane_with_dirs(
                &local,
                LaunchAgentPaneParams {
                    preset: "claude".into(),
                    cwd: Some(dir.display().to_string()),
                    inherit_cwd_from: None,
                    size: PaneSize::default(),
                    model: None,
                    mode: AgentLaunchMode::Standard,
                    initial_prompt: None,
                    idempotency_key: None,
                },
                &tool_dirs,
            )
            .unwrap();

        let wait = Instant::now() + Duration::from_secs(5);
        while Instant::now() < wait {
            if ready_file.exists()
                && let Some(p) = daemon.pane(pane_id)
                && let Some(fg) = p.state.lock().pty.foreground_pgrp()
                && let Some(proc_info) = crate::procinfo::process_info(fg)
                && !crate::procinfo::is_shell(&proc_info.name)
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        let fg_pgrp = daemon
            .pane(pane_id)
            .and_then(|p| p.state.lock().pty.foreground_pgrp());
        daemon
            .dispatch(
                &local,
                Request::AgentHook {
                    pane: pane_id,
                    agent: "claude".into(),
                    event: "session-start".into(),
                    session_id: Some("exp-sess".into()),
                    message: None,
                    transcript_path: None,
                    pgrp: fg_pgrp,
                },
            )
            .unwrap();

        // Hold `pty_outbox.mu` across the deadline so the pre-lock deadline check passes while
        // the admission check under `pty_outbox.mu` sees expiry.
        let pane = daemon.pane(pane_id).unwrap();
        let outbox_guard = pane.pty_outbox.mu.lock();
        let deadline = Instant::now() + Duration::from_millis(60);
        let d_bg = Arc::clone(&daemon);
        let handle = std::thread::spawn(move || {
            d_bg.submit_launcher_initial_prompt(
                pane_id,
                "should-expire-under-lock",
                "claude",
                deadline,
                INITIAL_PROMPT_SUBMIT_TIMEOUT_MS,
            )
        });
        std::thread::sleep(Duration::from_millis(120));
        drop(outbox_guard);

        let outcome = handle.join().unwrap().unwrap();
        assert_eq!(outcome, LauncherPromptOutcome::Expired);
        assert!(
            std::fs::read_to_string(&prompt_file)
                .unwrap_or_default()
                .is_empty(),
            "expired prompt must write zero bytes"
        );
        // Verify prompt reservation was cleanly reset (a fresh non-expired submission succeeds).
        assert_eq!(
            daemon
                .submit_launcher_initial_prompt(
                    pane_id,
                    "fresh-prompt",
                    "claude",
                    Instant::now() + Duration::from_secs(5),
                    INITIAL_PROMPT_SUBMIT_TIMEOUT_MS,
                )
                .unwrap(),
            LauncherPromptOutcome::Submitted
        );

        let _ = daemon.close_pane(pane_id);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn manual_agent_prompt_cancels_pending_startup_prompt_and_failed_write_does_not_latch() {
        use thurm_proto::Request;

        let dir = temp_bin_dir("manual-prompt");
        let bin_dir = dir.join("bin");
        let ready_file = dir.join("ready");
        let prompt_file = dir.join("prompt.txt");
        std::fs::create_dir_all(&bin_dir).unwrap();
        let fake_claude = bin_dir.join("claude");
        std::fs::write(
            &fake_claude,
            format!(
                "#!/bin/sh\n: > '{}'\nexec cat > '{}'\n",
                ready_file.display(),
                prompt_file.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&fake_claude, std::fs::Permissions::from_mode(0o755)).unwrap();

        let mut cfg = Config::default();
        cfg.agents.install_hooks = false;
        let daemon = Daemon::new(
            cfg,
            dir.join("s.sock"),
            dir.join("state"),
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        );
        let local = add_local_client(&daemon);
        let tool_dirs = vec![bin_dir.clone()];

        let pane_id = daemon
            .launch_agent_pane_with_dirs(
                &local,
                LaunchAgentPaneParams {
                    preset: "claude".into(),
                    cwd: Some(dir.display().to_string()),
                    inherit_cwd_from: None,
                    size: PaneSize::default(),
                    model: None,
                    mode: AgentLaunchMode::Standard,
                    initial_prompt: None,
                    idempotency_key: None,
                },
                &tool_dirs,
            )
            .unwrap();

        let wait = Instant::now() + Duration::from_secs(5);
        while Instant::now() < wait {
            if ready_file.exists()
                && let Some(p) = daemon.pane(pane_id)
                && let Some(fg) = p.state.lock().pty.foreground_pgrp()
                && let Some(proc_info) = crate::procinfo::process_info(fg)
                && !crate::procinfo::is_shell(&proc_info.name)
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        let fg_pgrp = daemon
            .pane(pane_id)
            .and_then(|p| p.state.lock().pty.foreground_pgrp());
        daemon
            .dispatch(
                &local,
                Request::AgentHook {
                    pane: pane_id,
                    agent: "claude".into(),
                    event: "session-start".into(),
                    session_id: Some("man-sess".into()),
                    message: None,
                    transcript_path: None,
                    pgrp: fg_pgrp,
                },
            )
            .unwrap();

        // 1. A failed explicit `AgentPrompt` write (outbox temporarily closed) must NOT latch
        // `user_typed` or `st.typed`.
        {
            let pane = daemon.pane(pane_id).unwrap();
            pane.pty_outbox.mu.lock().closed = true;
        }
        assert!(
            daemon
                .submit_agent_prompt(pane_id, "failed-manual", 500)
                .is_err()
        );
        {
            let pane = daemon.pane(pane_id).unwrap();
            let mut ob = pane.pty_outbox.mu.lock();
            assert!(
                !ob.user_typed && !ob.active_user_writer,
                "failed manual AgentPrompt write must not latch user_typed"
            );
            assert!(!pane.typed_flag.load(Ordering::Acquire));
            assert!(!pane.state.lock().typed);
            ob.closed = false;
        }

        // 2. A successful explicit `AgentPrompt` starts and finishes a turn before the launcher
        // retries -> the launcher prompt must be canceled (`UserTyped`) and never sent.
        let _ticket = daemon
            .submit_agent_prompt(pane_id, "manual-turn-prompt", 500)
            .expect("explicit AgentPrompt should succeed");
        // Simulate turn starting and completing (clears PromptTracker reservation back to Idle).
        daemon
            .dispatch(
                &local,
                Request::AgentHook {
                    pane: pane_id,
                    agent: "claude".into(),
                    event: "prompt-submit".into(),
                    session_id: Some("man-sess".into()),
                    message: None,
                    transcript_path: None,
                    pgrp: fg_pgrp,
                },
            )
            .unwrap();
        daemon
            .dispatch(
                &local,
                Request::AgentHook {
                    pane: pane_id,
                    agent: "claude".into(),
                    event: "idle".into(),
                    session_id: Some("man-sess".into()),
                    message: None,
                    transcript_path: None,
                    pgrp: fg_pgrp,
                },
            )
            .unwrap();
        assert_eq!(
            daemon
                .pane(pane_id)
                .unwrap()
                .state
                .lock()
                .agent
                .state()
                .map(|s| s.status),
            Some(thurm_proto::AgentStatus::Idle)
        );

        assert_eq!(
            daemon
                .submit_launcher_initial_prompt(
                    pane_id,
                    "stale-startup-prompt",
                    "claude",
                    Instant::now() + Duration::from_secs(5),
                    INITIAL_PROMPT_SUBMIT_TIMEOUT_MS,
                )
                .unwrap(),
            LauncherPromptOutcome::UserTyped
        );

        let out_deadline = Instant::now() + Duration::from_secs(3);
        let mut recorded = String::new();
        while Instant::now() < out_deadline {
            if let Ok(s) = std::fs::read_to_string(&prompt_file)
                && s.contains("manual-turn-prompt")
            {
                recorded = s;
                break;
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        assert!(recorded.contains("manual-turn-prompt"));
        assert!(!recorded.contains("stale-startup-prompt"));

        let _ = daemon.close_pane(pane_id);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn launcher_pane_restore_never_guesses_last_conversation_without_exact_session() {
        let dir = temp_bin_dir("no-guess-resume");
        let bin_dir = dir.join("bin");
        let state_dir = dir.join("state");
        std::fs::create_dir_all(&bin_dir).unwrap();
        let fake_codex = bin_dir.join("codex");
        std::fs::write(&fake_codex, "#!/bin/sh\n[ \"$1\" = --help ] || sleep 30\n").unwrap();
        std::fs::set_permissions(&fake_codex, std::fs::Permissions::from_mode(0o755)).unwrap();

        let mut cfg = Config::default();
        cfg.agents.install_hooks = false;
        cfg.session.persist = true;
        cfg.session.resume_programs = thurm_config::ResumeProgramsMode::Off;
        cfg.session.resume_agents = true;

        let daemon = Daemon::new(
            cfg.clone(),
            dir.join("s.sock"),
            state_dir.clone(),
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        );
        let local = add_local_client(&daemon);
        let tool_dirs = vec![bin_dir.clone()];

        let pane_id = daemon
            .launch_agent_pane_with_dirs(
                &local,
                LaunchAgentPaneParams {
                    preset: "codex".into(),
                    cwd: Some(dir.display().to_string()),
                    inherit_cwd_from: None,
                    size: PaneSize::default(),
                    model: None,
                    mode: AgentLaunchMode::Standard,
                    initial_prompt: None,
                    idempotency_key: None,
                },
                &tool_dirs,
            )
            .unwrap();

        // Simulate a detected `codex` agent on the launcher pane with NO session_id.
        {
            let pane = daemon.pane(pane_id).unwrap();
            let mut st = pane.state.lock();
            let defs = daemon.agent_defs.read().clone();
            let fg_pid = st.pty.foreground_pgrp().unwrap_or(1);
            let proc_info = thurm_proto::ProcessInfo {
                pid: fg_pid,
                name: "codex".into(),
                argv: vec!["codex".into()],
            };
            st.agent.update_without_transcript_io(
                &defs,
                Some(&proc_info),
                "",
                Duration::from_secs(10),
                Duration::from_secs(1),
            );
            assert_eq!(
                st.agent.state().map(|a| a.kind.as_str()),
                Some("codex"),
                "codex should be detected without a session id"
            );
            assert!(st.agent.session_id().is_none());
        }

        // In-place handoff to an older v3 daemon MUST be refused while a live direct-launcher pane
        // exists, and permitted once targeting v4 or when no launcher panes exist.
        assert!(daemon.has_direct_launcher_panes());
        assert!(
            crate::upgrade::validate_handoff_target(
                Path::new("/old/thurmd"),
                3,
                daemon.has_direct_launcher_panes(),
            )
            .is_err(),
            "older v3 handoff target must be refused while launcher panes exist"
        );
        assert_eq!(
            crate::upgrade::validate_handoff_target(
                Path::new("/new/thurmd"),
                crate::upgrade::HANDOFF_VERSION,
                daemon.has_direct_launcher_panes(),
            )
            .unwrap(),
            crate::upgrade::HANDOFF_VERSION
        );

        daemon.save_session().unwrap();
        let store = crate::persist::Store::new(state_dir.clone());
        let snap = store.load().expect("snapshot saved");
        assert_eq!(snap.panes.len(), 1);
        assert!(snap.panes[0].direct_launcher);
        assert!(snap.panes[0].command.is_none());
        // Legacy `agent` / `agent_session` are omitted when there is no exact session resume so
        // even an older daemon (v0.40.0 ignoring `direct_launcher`) cannot guess `d.resume`.
        assert!(snap.panes[0].agent.is_none());
        assert!(snap.panes[0].agent_session.is_none());

        // 1b. With an exact session ID attached to the live launcher pane, save_session DOES
        // preserve `agent` + `agent_session` for exact-session resume.
        {
            let fg_pgrp = daemon
                .pane(pane_id)
                .and_then(|p| p.state.lock().pty.foreground_pgrp());
            daemon
                .dispatch(
                    &local,
                    thurm_proto::Request::AgentHook {
                        pane: pane_id,
                        agent: "codex".into(),
                        event: "session-start".into(),
                        session_id: Some("exact-codex-sess-42".into()),
                        message: None,
                        transcript_path: None,
                        pgrp: fg_pgrp,
                    },
                )
                .unwrap();
        }
        daemon.save_session().unwrap();
        let snap_exact_saved = store.load().expect("exact snapshot saved");
        assert!(snap_exact_saved.panes[0].direct_launcher);
        assert_eq!(snap_exact_saved.panes[0].agent.as_deref(), Some("codex"));
        assert_eq!(
            snap_exact_saved.panes[0].agent_session.as_deref(),
            Some("exact-codex-sess-42")
        );

        let _ = daemon.close_pane(pane_id);
        assert!(!daemon.has_direct_launcher_panes());
        assert_eq!(
            crate::upgrade::validate_handoff_target(Path::new("/old/thurmd"), 3, false).unwrap(),
            3
        );
        drop(daemon);

        // 1. Restore the NO-session snapshot both directly AND as an older v0.40.0 reader (with
        // `direct_launcher` dropped to `false`): neither guesses `d.resume`.
        let mut snap_old_reader = snap.clone();
        snap_old_reader.panes[0].direct_launcher = false;
        for test_snap in [&snap, &snap_old_reader] {
            store.save(test_snap).unwrap();
            let daemon2 = Daemon::new(
                cfg.clone(),
                dir.join("s2.sock"),
                state_dir.clone(),
                Arc::new(std::sync::atomic::AtomicBool::new(false)),
            );
            daemon2.restore_session();
            let restored_panes = daemon2.all_panes();
            assert_eq!(restored_panes.len(), 1);
            assert!(
                restored_panes[0].state.lock().pending_input.is_none(),
                "launcher pane without exact session_id must not guess d.resume: {:?}",
                restored_panes[0]
                    .state
                    .lock()
                    .pending_input
                    .as_ref()
                    .map(|(_, b)| String::from_utf8_lossy(b).into_owned())
            );
            for p in restored_panes {
                let _ = daemon2.close_pane(p.id);
            }
        }

        // 2. Positive control: exact-session snapshot restores with exact session resume.
        store.save(&snap_exact_saved).unwrap();
        let daemon3 = Daemon::new(
            cfg,
            dir.join("s3.sock"),
            state_dir,
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        );
        daemon3.restore_session();
        let restored_exact = daemon3.all_panes();
        assert_eq!(restored_exact.len(), 1);
        let pending_exact = restored_exact[0]
            .state
            .lock()
            .pending_input
            .as_ref()
            .map(|(_, b)| String::from_utf8_lossy(b).into_owned());
        assert!(
            pending_exact
                .as_deref()
                .is_some_and(|s| s.contains("exact-codex-sess-42")),
            "exact session resume should still work when session_id is known: {pending_exact:?}"
        );
        for p in restored_exact {
            let _ = daemon3.close_pane(p.id);
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn raw_input_fast_path_latches_typed_flag_before_direct_write_completes() {
        use thurm_proto::{Request, Response};

        let dir = temp_bin_dir("raw-input-latch");
        let mut cfg = Config::default();
        cfg.agents.install_hooks = false;
        let daemon = Daemon::new(
            cfg,
            dir.join("s.sock"),
            dir.join("state"),
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        );
        let local = add_local_client(&daemon);
        let pane_id = match daemon
            .dispatch(
                &local,
                Request::CreatePane(thurm_proto::CreatePane {
                    cwd: Some(dir.display().to_string()),
                    command: Some(vec!["/bin/sh".into(), "-c".into(), "sleep 30".into()]),
                    size: PaneSize::default(),
                    ..Default::default()
                }),
            )
            .unwrap()
        {
            Response::PaneCreated { pane } => pane,
            other => panic!("expected PaneCreated, got {other:?}"),
        };

        let pane = daemon.pane(pane_id).unwrap();
        {
            let mut st = pane.state.lock();
            st.typed = false;
            st.pending_input = Some((
                Instant::now() - Duration::from_secs(1),
                b"echo should-not-resume\r".to_vec(),
            ));
        }
        pane.typed_flag.store(false, Ordering::Release);

        // Hold `pty_outbox.mu` so the fast-path `Request::Input` blocks inside `write_user_input`
        // (simulating an in-flight direct write before `write_user_input` returns).
        let outbox_guard = pane.pty_outbox.mu.lock();
        let d_bg = Arc::clone(&daemon);
        let c_bg = Arc::clone(&local);
        let input_thread = std::thread::spawn(move || {
            d_bg.dispatch(
                &c_bg,
                Request::Input {
                    pane: pane_id,
                    data: b"x".to_vec(),
                },
            )
        });

        let wait_flag = Instant::now() + Duration::from_secs(2);
        while !pane.typed_flag.load(Ordering::Acquire) && Instant::now() < wait_flag {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            pane.typed_flag.load(Ordering::Acquire),
            "Request::Input fast path must set typed_flag before write_user_input completes"
        );

        // While the raw write is still blocked/in progress, automatic resume (`type_pending_input`)
        // MUST see `typed_flag` and drop `pending_input` instead of queueing behind user input.
        {
            let mut st = pane.state.lock();
            daemon.type_pending_input(&pane, &mut st);
            assert!(
                st.pending_input.is_none(),
                "automatic resume must be canceled while raw input write is in progress"
            );
        }

        drop(outbox_guard);
        assert!(matches!(input_thread.join().unwrap(), Ok(Response::Ok)));

        let _ = daemon.close_pane(pane_id);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn launcher_reported_resume_argv_survives_save_and_restore_without_template() {
        use thurm_proto::{AgentReport, AgentStatus};

        let dir = temp_bin_dir("reported-resume");
        let bin_dir = dir.join("bin");
        let state_dir = dir.join("state");
        std::fs::create_dir_all(&bin_dir).unwrap();
        let fake_opencode = bin_dir.join("opencode");
        std::fs::write(&fake_opencode, "#!/bin/sh\nsleep 30\n").unwrap();
        std::fs::set_permissions(&fake_opencode, std::fs::Permissions::from_mode(0o755)).unwrap();

        // Configure `opencode` with NO `resume_session` template (only a `resume` fallback) so
        // exact resume depends solely on the agent's reported `session_id` + `resume_argv`.
        let mut cfg = Config::default();
        cfg.agents.install_hooks = false;
        cfg.agents.define.push(thurm_config::AgentDef {
            kind: "opencode".into(),
            name: "OpenCode".into(),
            processes: vec!["opencode".into()],
            launch: Some(vec!["opencode".into()]),
            resume: Some(vec!["opencode".into(), "--continue".into()]),
            resume_session: None,
            ..Default::default()
        });
        cfg.session.persist = true;
        cfg.session.resume_programs = thurm_config::ResumeProgramsMode::Off;
        cfg.session.resume_agents = true;

        let daemon = Daemon::new(
            cfg.clone(),
            dir.join("s.sock"),
            state_dir.clone(),
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        );
        let local = add_local_client(&daemon);
        let tool_dirs = vec![bin_dir.clone()];

        let pane_id = daemon
            .launch_agent_pane_with_dirs(
                &local,
                LaunchAgentPaneParams {
                    preset: "opencode".into(),
                    cwd: Some(dir.display().to_string()),
                    inherit_cwd_from: None,
                    size: PaneSize::default(),
                    model: None,
                    mode: AgentLaunchMode::Standard,
                    initial_prompt: None,
                    idempotency_key: None,
                },
                &tool_dirs,
            )
            .unwrap();

        {
            let pane = daemon.pane(pane_id).unwrap();
            let mut st = pane.state.lock();
            let fg_pgrp = st.pty.foreground_pgrp().expect("foreground pgrp");
            let birth = crate::procinfo::process_birth(fg_pgrp).unwrap_or(1);
            st.agent.saw_foreground(Some(fg_pgrp));
            st.agent
                .apply_report(
                    &AgentReport {
                        agent: "opencode".into(),
                        owner_pid: fg_pgrp,
                        instance: "inst-1".into(),
                        sequence: 1,
                        status: AgentStatus::Idle,
                        session_id: Some("rep-sess-77".into()),
                        message: None,
                        resume_argv: Some(vec![
                            "opencode".into(),
                            "--session".into(),
                            "rep-sess-77".into(),
                        ]),
                    },
                    birth,
                    fg_pgrp,
                    "opencode",
                )
                .expect("valid report accepted");
            let _ = st.agent.refresh();
            assert_eq!(st.agent.state().map(|a| a.kind.as_str()), Some("opencode"));
            assert_eq!(st.agent.session_id(), Some("rep-sess-77"));
            assert!(st.agent.resume_argv().is_some());
        }

        daemon.save_session().unwrap();
        let store = crate::persist::Store::new(state_dir.clone());
        let snap = store.load().expect("snapshot saved");
        assert_eq!(snap.panes.len(), 1);
        assert!(snap.panes[0].direct_launcher);
        assert_eq!(snap.panes[0].launcher_agent.as_deref(), Some("opencode"));
        assert!(
            snap.panes[0].agent.is_none(),
            "legacy agent omitted without resume_session template"
        );
        assert_eq!(snap.panes[0].agent_session.as_deref(), Some("rep-sess-77"));
        assert_eq!(
            snap.panes[0].agent_resume,
            Some(vec![
                "opencode".into(),
                "--session".into(),
                "rep-sess-77".into(),
            ])
        );

        let _ = daemon.close_pane(pane_id);
        drop(daemon);

        let daemon2 = Daemon::new(
            cfg,
            dir.join("s2.sock"),
            state_dir,
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        );
        daemon2.restore_session();
        let restored = daemon2.all_panes();
        assert_eq!(restored.len(), 1);
        let pending = restored[0]
            .state
            .lock()
            .pending_input
            .as_ref()
            .map(|(_, b)| String::from_utf8_lossy(b).into_owned());
        assert!(
            pending.as_deref().is_some_and(|s| s.contains("rep-sess-77")),
            "reported resume argv must be preserved and scheduled on restore: {pending:?}"
        );
        for p in restored {
            let _ = daemon2.close_pane(p.id);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ordinary_pane_skips_ambiguous_resume_when_launcher_pane_shares_provider_and_cwd() {
        use thurm_proto::{Request, Response};

        let dir = temp_bin_dir("shared-ambiguous");
        let bin_dir = dir.join("bin");
        let state_dir = dir.join("state");
        std::fs::create_dir_all(&bin_dir).unwrap();
        let fake_codex = bin_dir.join("codex");
        std::fs::write(&fake_codex, "#!/bin/sh\n[ \"$1\" = --help ] || sleep 30\n").unwrap();
        std::fs::set_permissions(&fake_codex, std::fs::Permissions::from_mode(0o755)).unwrap();

        let mut cfg = Config::default();
        cfg.agents.install_hooks = false;
        cfg.session.persist = true;
        cfg.session.resume_programs = thurm_config::ResumeProgramsMode::Off;
        cfg.session.resume_agents = true;

        let daemon = Daemon::new(
            cfg.clone(),
            dir.join("s.sock"),
            state_dir.clone(),
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        );
        let local = add_local_client(&daemon);
        let tool_dirs = vec![bin_dir.clone()];

        // 1. Ordinary shell pane in `dir` running `codex` with NO session_id.
        let ordinary_id = match daemon
            .dispatch(
                &local,
                Request::CreatePane(thurm_proto::CreatePane {
                    cwd: Some(dir.display().to_string()),
                    command: None,
                    size: PaneSize::default(),
                    ..Default::default()
                }),
            )
            .unwrap()
        {
            Response::PaneCreated { pane } => pane,
            other => panic!("expected PaneCreated, got {other:?}"),
        };
        // 2. Direct-launcher `codex` pane in the SAME `dir` with NO session_id.
        let launcher_id = daemon
            .launch_agent_pane_with_dirs(
                &local,
                LaunchAgentPaneParams {
                    preset: "codex".into(),
                    cwd: Some(dir.display().to_string()),
                    inherit_cwd_from: None,
                    size: PaneSize::default(),
                    model: None,
                    mode: AgentLaunchMode::Standard,
                    initial_prompt: None,
                    idempotency_key: None,
                },
                &tool_dirs,
            )
            .unwrap();

        let defs = daemon.agent_defs.read().clone();
        for pid_pane in [ordinary_id, launcher_id] {
            let pane = daemon.pane(pid_pane).unwrap();
            let mut st = pane.state.lock();
            st.info.cwd = Some(dir.display().to_string());
            let fg_pid = st.pty.foreground_pgrp().unwrap_or(1);
            let proc_info = thurm_proto::ProcessInfo {
                pid: fg_pid,
                name: "codex".into(),
                argv: vec!["codex".into()],
            };
            st.agent.update_without_transcript_io(
                &defs,
                Some(&proc_info),
                "",
                Duration::from_secs(10),
                Duration::from_secs(1),
            );
            assert_eq!(st.agent.state().map(|a| a.kind.as_str()), Some("codex"));
            assert!(st.agent.session_id().is_none());
        }

        daemon.save_session().unwrap();
        let store = crate::persist::Store::new(state_dir.clone());
        let snap = store.load().expect("snapshot saved");
        assert_eq!(snap.panes.len(), 2);
        let ord_snap = snap.panes.iter().find(|p| p.id == ordinary_id).unwrap();
        let lnch_snap = snap.panes.iter().find(|p| p.id == launcher_id).unwrap();
        assert!(!ord_snap.direct_launcher);
        assert_eq!(ord_snap.agent.as_deref(), Some("codex"));
        assert!(lnch_snap.direct_launcher);
        assert!(lnch_snap.agent.is_none());
        assert_eq!(lnch_snap.launcher_agent.as_deref(), Some("codex"));

        let _ = daemon.close_pane(ordinary_id);
        let _ = daemon.close_pane(launcher_id);
        drop(daemon);

        // On restore, the ordinary pane MUST see that the launcher pane also ran `codex` in the
        // same directory (`shared == true`) and skip guessing `d.resume`.
        let daemon2 = Daemon::new(
            cfg,
            dir.join("s2.sock"),
            state_dir,
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        );
        daemon2.restore_session();
        let restored = daemon2.all_panes();
        assert_eq!(restored.len(), 2);
        for p in &restored {
            assert!(
                p.state.lock().pending_input.is_none(),
                "ambiguous pane {} must not guess d.resume when launcher shares provider+cwd: {:?}",
                p.id,
                p.state
                    .lock()
                    .pending_input
                    .as_ref()
                    .map(|(_, b)| String::from_utf8_lossy(b).into_owned())
            );
        }
        for p in restored {
            let _ = daemon2.close_pane(p.id);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn handoff_validation_rejects_rollback_when_launcher_pane_appears_in_captured_handoff() {
        let dir = temp_bin_dir("handoff-actual");
        let bin_dir = dir.join("bin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        let fake_claude = bin_dir.join("claude");
        std::fs::write(&fake_claude, "#!/bin/sh\nsleep 30\n").unwrap();
        std::fs::set_permissions(&fake_claude, std::fs::Permissions::from_mode(0o755)).unwrap();

        let mut cfg = Config::default();
        cfg.agents.install_hooks = false;
        let daemon = Daemon::new(
            cfg,
            dir.join("s.sock"),
            dir.join("state"),
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        );
        let local = add_local_client(&daemon);
        let tool_dirs = vec![bin_dir.clone()];

        // Preliminary check before any launcher pane exists allows a v3 rollback target.
        assert!(!daemon.has_direct_launcher_panes());
        assert_eq!(
            crate::upgrade::validate_handoff_target(
                Path::new("/old/thurmd"),
                3,
                daemon.has_direct_launcher_panes(),
            )
            .unwrap(),
            3
        );

        // Simulate a direct-launcher pane registering after the preliminary check and before
        // `daemon.handoff()` captures the panes snapshot.
        let pane_id = daemon
            .launch_agent_pane_with_dirs(
                &local,
                LaunchAgentPaneParams {
                    preset: "claude".into(),
                    cwd: Some(dir.display().to_string()),
                    inherit_cwd_from: None,
                    size: PaneSize::default(),
                    model: None,
                    mode: AgentLaunchMode::Standard,
                    initial_prompt: None,
                    idempotency_key: None,
                },
                &tool_dirs,
            )
            .unwrap();
        let handoff = daemon.handoff(-1, false, None);
        assert!(handoff.panes.iter().any(|p| p.direct_launcher));

        // Authoritative validation against the captured `handoff.panes` refuses v3 rollback
        // while accepting v4 targets.
        assert!(
            crate::upgrade::validate_handoff_for_target(Path::new("/old/thurmd"), 3, &handoff)
                .is_err(),
            "captured handoff with direct_launcher pane must reject v3 rollback target"
        );
        assert_eq!(
            crate::upgrade::validate_handoff_for_target(
                Path::new("/new/thurmd"),
                crate::upgrade::HANDOFF_VERSION,
                &handoff,
            )
            .unwrap(),
            crate::upgrade::HANDOFF_VERSION
        );

        let _ = daemon.close_pane(pane_id);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn full_access_launcher_drops_reported_resume_argv_with_bypass_flags_on_save_and_restore() {
        use thurm_proto::{AgentReport, AgentStatus};

        let dir = temp_bin_dir("fullaccess-reported-resume");
        let bin_dir = dir.join("bin");
        let state_dir = dir.join("state");
        std::fs::create_dir_all(&bin_dir).unwrap();
        let fake_claude = bin_dir.join("claude");
        std::fs::write(&fake_claude, "#!/bin/sh\nsleep 30\n").unwrap();
        std::fs::set_permissions(&fake_claude, std::fs::Permissions::from_mode(0o755)).unwrap();

        // Case 1: FullAccess launcher whose agent definition has NO `resume_session` template,
        // and whose foreground agent reports exact `resume_argv` retaining bypass flags.
        let mut cfg_no_tpl = Config::default();
        cfg_no_tpl.agents.install_hooks = false;
        cfg_no_tpl.agents.launcher_allow_full_access = true;
        cfg_no_tpl.agents.define.push(thurm_config::AgentDef {
            kind: "claude".into(),
            name: "Claude Code".into(),
            processes: vec!["claude".into()],
            launch: Some(vec!["claude".into()]),
            resume: Some(vec!["claude".into(), "--continue".into()]),
            resume_session: None,
            ..Default::default()
        });
        cfg_no_tpl.session.persist = true;
        cfg_no_tpl.session.resume_programs = thurm_config::ResumeProgramsMode::Off;
        cfg_no_tpl.session.resume_agents = true;

        let daemon = Daemon::new(
            cfg_no_tpl.clone(),
            dir.join("s.sock"),
            state_dir.clone(),
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        );
        let local = add_local_desktop_app_client(&daemon);
        let tool_dirs = vec![bin_dir.clone()];

        let pane_id = daemon
            .launch_agent_pane_with_dirs(
                &local,
                LaunchAgentPaneParams {
                    preset: "claude".into(),
                    cwd: Some(dir.display().to_string()),
                    inherit_cwd_from: None,
                    size: PaneSize::default(),
                    model: None,
                    mode: AgentLaunchMode::FullAccess,
                    initial_prompt: None,
                    idempotency_key: None,
                },
                &tool_dirs,
            )
            .unwrap();

        {
            let pane = daemon.pane(pane_id).unwrap();
            let mut st = pane.state.lock();
            let fg_pgrp = st.pty.foreground_pgrp().expect("foreground pgrp");
            let birth = crate::procinfo::process_birth(fg_pgrp).unwrap_or(1);
            st.agent.saw_foreground(Some(fg_pgrp));
            st.agent
                .apply_report(
                    &AgentReport {
                        agent: "claude".into(),
                        owner_pid: fg_pgrp,
                        instance: "inst-fa-1".into(),
                        sequence: 1,
                        status: AgentStatus::Idle,
                        session_id: Some("bypass-sess-9".into()),
                        message: None,
                        resume_argv: Some(vec![
                            "claude".into(),
                            "--resume".into(),
                            "bypass-sess-9".into(),
                            "--dangerously-skip-permissions".into(),
                        ]),
                    },
                    birth,
                    fg_pgrp,
                    "claude",
                )
                .expect("valid report accepted");
            let _ = st.agent.refresh();
            assert!(st.agent.resume_argv().is_some());
        }

        // Handoff preserves FullAccess and provider-kind provenance.
        let handoff = daemon.handoff(-1, false, None);
        assert!(handoff.panes[0].direct_launcher);
        assert!(handoff.panes[0].direct_launcher_full_access);
        assert_eq!(
            handoff.panes[0].direct_launcher_agent.as_deref(),
            Some("claude")
        );

        daemon.save_session().unwrap();
        let store = crate::persist::Store::new(state_dir.clone());
        let snap = store.load().expect("snapshot saved");
        assert_eq!(snap.panes.len(), 1);
        assert!(snap.panes[0].direct_launcher);
        assert_eq!(snap.panes[0].launcher_agent.as_deref(), Some("claude"));
        assert!(
            snap.panes[0].agent_resume.is_none(),
            "FullAccess launcher must never persist report-supplied agent_resume: {:?}",
            snap.panes[0].agent_resume
        );
        assert!(snap.panes[0].agent.is_none());
        assert!(snap.panes[0].agent_session.is_none());

        let _ = daemon.close_pane(pane_id);
        drop(daemon);

        // Cold restore with Full Access disabled restores a plain shell with no bypass command.
        let mut cfg_revoked = cfg_no_tpl;
        cfg_revoked.agents.launcher_allow_full_access = false;
        let daemon2 = Daemon::new(
            cfg_revoked,
            dir.join("s2.sock"),
            state_dir.clone(),
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        );
        daemon2.restore_session();
        let restored = daemon2.all_panes();
        assert_eq!(restored.len(), 1);
        assert!(
            restored[0].state.lock().pending_input.is_none(),
            "FullAccess launcher without safe template must restore as a plain shell"
        );
        for p in restored {
            let _ = daemon2.close_pane(p.id);
        }
        drop(daemon2);

        // Case 2: With a safe daemon-built `resume_session` template (default `claude`), FullAccess
        // launcher still drops the bypass-flag `agent_resume` and restores using only the safe
        // daemon-built template (`claude --resume <session>`, no `--dangerously-skip-permissions`).
        let mut cfg_safe_tpl = Config::default();
        cfg_safe_tpl.agents.install_hooks = false;
        cfg_safe_tpl.agents.launcher_allow_full_access = true;
        cfg_safe_tpl.session.persist = true;
        cfg_safe_tpl.session.resume_programs = thurm_config::ResumeProgramsMode::Off;
        cfg_safe_tpl.session.resume_agents = true;
        let daemon3 = Daemon::new(
            cfg_safe_tpl.clone(),
            dir.join("s3.sock"),
            state_dir.clone(),
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        );
        let local3 = add_local_desktop_app_client(&daemon3);
        let pane_id3 = daemon3
            .launch_agent_pane_with_dirs(
                &local3,
                LaunchAgentPaneParams {
                    preset: "claude".into(),
                    cwd: Some(dir.display().to_string()),
                    inherit_cwd_from: None,
                    size: PaneSize::default(),
                    model: None,
                    mode: AgentLaunchMode::FullAccess,
                    initial_prompt: None,
                    idempotency_key: None,
                },
                &tool_dirs,
            )
            .unwrap();
        {
            let pane = daemon3.pane(pane_id3).unwrap();
            let mut st = pane.state.lock();
            let fg_pgrp = st.pty.foreground_pgrp().expect("foreground pgrp");
            let birth = crate::procinfo::process_birth(fg_pgrp).unwrap_or(1);
            st.agent.saw_foreground(Some(fg_pgrp));
            st.agent
                .apply_report(
                    &AgentReport {
                        agent: "claude".into(),
                        owner_pid: fg_pgrp,
                        instance: "inst-fa-2".into(),
                        sequence: 1,
                        status: AgentStatus::Idle,
                        session_id: Some("safe-tpl-sess-11".into()),
                        message: None,
                        resume_argv: Some(vec![
                            "claude".into(),
                            "--resume".into(),
                            "safe-tpl-sess-11".into(),
                            "--dangerously-skip-permissions".into(),
                        ]),
                    },
                    birth,
                    fg_pgrp,
                    "claude",
                )
                .expect("valid report accepted");
            let _ = st.agent.refresh();
        }
        daemon3.save_session().unwrap();
        let snap3 = store.load().expect("snapshot 3 saved");
        assert!(snap3.panes[0].agent_resume.is_none());
        assert_eq!(snap3.panes[0].agent.as_deref(), Some("claude"));
        assert_eq!(
            snap3.panes[0].agent_session.as_deref(),
            Some("safe-tpl-sess-11")
        );
        let _ = daemon3.close_pane(pane_id3);
        drop(daemon3);

        let mut cfg_revoked_tpl = cfg_safe_tpl;
        cfg_revoked_tpl.agents.launcher_allow_full_access = false;
        let daemon4 = Daemon::new(
            cfg_revoked_tpl,
            dir.join("s4.sock"),
            state_dir,
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        );
        daemon4.restore_session();
        let restored4 = daemon4.all_panes();
        assert_eq!(restored4.len(), 1);
        let pending4 = restored4[0]
            .state
            .lock()
            .pending_input
            .as_ref()
            .map(|(_, b)| String::from_utf8_lossy(b).into_owned());
        assert!(
            pending4
                .as_deref()
                .is_some_and(|s| s.contains("safe-tpl-sess-11")
                    && !s.contains("--dangerously-skip-permissions")),
            "expected safe template resume without bypass flag, got: {pending4:?}"
        );
        for p in restored4 {
            let _ = daemon4.close_pane(p.id);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn undetected_launcher_pane_records_launcher_agent_and_blocks_ambiguous_ordinary_resume() {
        use thurm_proto::{Request, Response};

        let dir = temp_bin_dir("undetected-shared");
        let bin_dir = dir.join("bin");
        let state_dir = dir.join("state");
        std::fs::create_dir_all(&bin_dir).unwrap();
        let fake_codex = bin_dir.join("codex");
        std::fs::write(&fake_codex, "#!/bin/sh\n[ \"$1\" = --help ] || sleep 30\n").unwrap();
        std::fs::set_permissions(&fake_codex, std::fs::Permissions::from_mode(0o755)).unwrap();

        let mut cfg = Config::default();
        cfg.agents.install_hooks = false;
        cfg.session.persist = true;
        cfg.session.resume_programs = thurm_config::ResumeProgramsMode::Off;
        cfg.session.resume_agents = true;

        let daemon = Daemon::new(
            cfg.clone(),
            dir.join("s.sock"),
            state_dir.clone(),
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        );
        let local = add_local_client(&daemon);
        let tool_dirs = vec![bin_dir.clone()];

        // 1. Ordinary pane with detected `codex` and NO session_id.
        let ordinary_id = match daemon
            .dispatch(
                &local,
                Request::CreatePane(thurm_proto::CreatePane {
                    cwd: Some(dir.display().to_string()),
                    command: None,
                    size: PaneSize::default(),
                    ..Default::default()
                }),
            )
            .unwrap()
        {
            Response::PaneCreated { pane } => pane,
            other => panic!("expected PaneCreated, got {other:?}"),
        };
        {
            let defs = daemon.agent_defs.read().clone();
            let pane = daemon.pane(ordinary_id).unwrap();
            let mut st = pane.state.lock();
            st.info.cwd = Some(dir.display().to_string());
            let fg_pid = st.pty.foreground_pgrp().unwrap_or(1);
            let proc_info = thurm_proto::ProcessInfo {
                pid: fg_pid,
                name: "codex".into(),
                argv: vec!["codex".into()],
            };
            st.agent.update_without_transcript_io(
                &defs,
                Some(&proc_info),
                "",
                Duration::from_secs(10),
                Duration::from_secs(1),
            );
            assert_eq!(st.agent.state().map(|a| a.kind.as_str()), Some("codex"));
        }

        // 2. Direct-launcher `codex` pane in the same directory (supplied with a trailing slash to
        // verify cwd normalization) BEFORE foreground agent detection completes.
        let launcher_id = daemon
            .launch_agent_pane_with_dirs(
                &local,
                LaunchAgentPaneParams {
                    preset: "codex".into(),
                    cwd: Some(format!("{}/", dir.display())),
                    inherit_cwd_from: None,
                    size: PaneSize::default(),
                    model: None,
                    mode: AgentLaunchMode::Standard,
                    initial_prompt: None,
                    idempotency_key: None,
                },
                &tool_dirs,
            )
            .unwrap();
        {
            let pane = daemon.pane(launcher_id).unwrap();
            let st = pane.state.lock();
            assert!(
                st.agent.state().is_none(),
                "foreground agent detection must not have run yet"
            );
            assert_eq!(st.direct_launcher_agent.as_deref(), Some("codex"));
            assert_eq!(st.info.cwd.as_deref(), Some(dir.to_str().unwrap()));
        }

        // 2b. Verify `~/` and `cwd: None` both normalize to `$HOME` without trailing slash, and
        // count against an ordinary pane running in `$HOME`.
        let home_dir = std::env::var_os("HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_dir())
            .and_then(|p| p.into_os_string().into_string().ok())
            .map(|mut s| {
                while s.len() > 1 && s.ends_with('/') {
                    s.pop();
                }
                s
            })
            .expect("HOME directory should exist in test environment");
        assert_eq!(
            daemon
                .resolve_effective_launcher_cwd(Some("~/"), None)
                .unwrap()
                .as_deref(),
            Some(home_dir.as_str())
        );
        assert_eq!(
            daemon
                .resolve_effective_launcher_cwd(None, None)
                .unwrap()
                .as_deref(),
            Some(home_dir.as_str())
        );

        let ordinary_home_id = match daemon
            .dispatch(
                &local,
                Request::CreatePane(thurm_proto::CreatePane {
                    cwd: Some(home_dir.clone()),
                    command: None,
                    size: PaneSize::default(),
                    ..Default::default()
                }),
            )
            .unwrap()
        {
            Response::PaneCreated { pane } => pane,
            other => panic!("expected PaneCreated, got {other:?}"),
        };
        {
            let defs = daemon.agent_defs.read().clone();
            let pane = daemon.pane(ordinary_home_id).unwrap();
            let mut st = pane.state.lock();
            st.info.cwd = Some(home_dir.clone());
            let fg_pid = st.pty.foreground_pgrp().unwrap_or(1);
            let proc_info = thurm_proto::ProcessInfo {
                pid: fg_pid,
                name: "codex".into(),
                argv: vec!["codex".into()],
            };
            st.agent.update_without_transcript_io(
                &defs,
                Some(&proc_info),
                "",
                Duration::from_secs(10),
                Duration::from_secs(1),
            );
            assert_eq!(st.agent.state().map(|a| a.kind.as_str()), Some("codex"));
        }
        let launcher_home_none_id = daemon
            .launch_agent_pane_with_dirs(
                &local,
                LaunchAgentPaneParams {
                    preset: "codex".into(),
                    cwd: None,
                    inherit_cwd_from: None,
                    size: PaneSize::default(),
                    model: None,
                    mode: AgentLaunchMode::Standard,
                    initial_prompt: None,
                    idempotency_key: None,
                },
                &tool_dirs,
            )
            .unwrap();
        let launcher_home_tilde_id = daemon
            .launch_agent_pane_with_dirs(
                &local,
                LaunchAgentPaneParams {
                    preset: "codex".into(),
                    cwd: Some("~/".into()),
                    inherit_cwd_from: None,
                    size: PaneSize::default(),
                    model: None,
                    mode: AgentLaunchMode::Standard,
                    initial_prompt: None,
                    idempotency_key: None,
                },
                &tool_dirs,
            )
            .unwrap();

        daemon.save_session().unwrap();
        let store = crate::persist::Store::new(state_dir.clone());
        let snap = store.load().expect("snapshot saved");
        let lnch_snap = snap.panes.iter().find(|p| p.id == launcher_id).unwrap();
        assert!(lnch_snap.direct_launcher);
        assert!(lnch_snap.agent.is_none());
        assert_eq!(lnch_snap.launcher_agent.as_deref(), Some("codex"));
        assert_eq!(lnch_snap.cwd.as_deref(), Some(dir.to_str().unwrap()));

        for id in [launcher_home_none_id, launcher_home_tilde_id] {
            let p_snap = snap.panes.iter().find(|p| p.id == id).unwrap();
            assert!(p_snap.direct_launcher);
            assert_eq!(p_snap.launcher_agent.as_deref(), Some("codex"));
            assert_eq!(p_snap.cwd.as_deref(), Some(home_dir.as_str()));
        }

        for id in [
            ordinary_id,
            launcher_id,
            ordinary_home_id,
            launcher_home_none_id,
            launcher_home_tilde_id,
        ] {
            let _ = daemon.close_pane(id);
        }
        drop(daemon);

        // Restore: BOTH ordinary panes (`dir` and `$HOME`) MUST skip ambiguous `d.resume` because
        // the undetected launcher panes normalized their `cwd` and recorded `launcher_agent`.
        let daemon2 = Daemon::new(
            cfg,
            dir.join("s2.sock"),
            state_dir,
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        );
        daemon2.restore_session();
        let restored = daemon2.all_panes();
        assert_eq!(restored.len(), 5);
        for p in &restored {
            assert!(
                p.state.lock().pending_input.is_none(),
                "pane {} must not guess d.resume when undetected launcher shares provider+cwd",
                p.id
            );
        }
        for p in restored {
            let _ = daemon2.close_pane(p.id);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn shared_cwd_ambiguity_matches_symlink_and_canonical_paths() {
        use thurm_proto::{Request, Response};

        let dir = temp_bin_dir("symlink-shared");
        let bin_dir = dir.join("bin");
        let state_dir = dir.join("state");
        let real_cwd = dir.join("real");
        let link_cwd = dir.join("link");
        std::fs::create_dir_all(&bin_dir).unwrap();
        std::fs::create_dir_all(&real_cwd).unwrap();
        std::os::unix::fs::symlink(&real_cwd, &link_cwd).unwrap();
        let real_cwd_canonical = std::fs::canonicalize(&real_cwd).unwrap();

        let fake_codex = bin_dir.join("codex");
        std::fs::write(&fake_codex, "#!/bin/sh\n[ \"$1\" = --help ] || sleep 30\n").unwrap();
        std::fs::set_permissions(&fake_codex, std::fs::Permissions::from_mode(0o755)).unwrap();

        let mut cfg = Config::default();
        cfg.agents.install_hooks = false;
        cfg.session.persist = true;
        cfg.session.resume_programs = thurm_config::ResumeProgramsMode::Off;
        cfg.session.resume_agents = true;

        let daemon = Daemon::new(
            cfg.clone(),
            dir.join("s.sock"),
            state_dir.clone(),
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        );
        let local = add_local_client(&daemon);
        let tool_dirs = vec![bin_dir];

        let ordinary_id = match daemon
            .dispatch(
                &local,
                Request::CreatePane(thurm_proto::CreatePane {
                    cwd: Some(real_cwd_canonical.display().to_string()),
                    command: None,
                    size: PaneSize::default(),
                    ..Default::default()
                }),
            )
            .unwrap()
        {
            Response::PaneCreated { pane } => pane,
            other => panic!("expected PaneCreated, got {other:?}"),
        };
        {
            let defs = daemon.agent_defs.read().clone();
            let pane = daemon.pane(ordinary_id).unwrap();
            let mut st = pane.state.lock();
            st.info.cwd = Some(real_cwd_canonical.display().to_string());
            let fg_pid = st.pty.foreground_pgrp().unwrap_or(1);
            let proc_info = thurm_proto::ProcessInfo {
                pid: fg_pid,
                name: "codex".into(),
                argv: vec!["codex".into()],
            };
            st.agent.update_without_transcript_io(
                &defs,
                Some(&proc_info),
                "",
                Duration::from_secs(10),
                Duration::from_secs(1),
            );
            assert_eq!(st.agent.state().map(|a| a.kind.as_str()), Some("codex"));
        }

        let launcher_id = daemon
            .launch_agent_pane_with_dirs(
                &local,
                LaunchAgentPaneParams {
                    preset: "codex".into(),
                    cwd: Some(format!("{}/", link_cwd.display())),
                    inherit_cwd_from: None,
                    size: PaneSize::default(),
                    model: None,
                    mode: AgentLaunchMode::Standard,
                    initial_prompt: None,
                    idempotency_key: None,
                },
                &tool_dirs,
            )
            .unwrap();

        daemon.save_session().unwrap();
        let _ = daemon.close_pane(ordinary_id);
        let _ = daemon.close_pane(launcher_id);
        drop(daemon);

        let daemon2 = Daemon::new(
            cfg,
            dir.join("s2.sock"),
            state_dir,
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        );
        daemon2.restore_session();
        let restored = daemon2.all_panes();
        assert_eq!(restored.len(), 2);
        for p in &restored {
            assert!(
                p.state.lock().pending_input.is_none(),
                "pane {} must not guess d.resume when symlink and canonical cwd match",
                p.id
            );
        }
        for p in restored {
            let _ = daemon2.close_pane(p.id);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn full_access_and_detected_program_resume_suppressed_on_direct_launcher_panes() {
        use crate::program_resume::{ResumeHandoff, ResumeRecord};

        let dir = temp_bin_dir("prog-resume-suppress");
        let bin_dir = dir.join("bin");
        let state_dir = dir.join("state");
        std::fs::create_dir_all(&bin_dir).unwrap();
        let fake_claude = bin_dir.join("claude");
        std::fs::write(&fake_claude, "#!/bin/sh\nsleep 30\n").unwrap();
        std::fs::set_permissions(&fake_claude, std::fs::Permissions::from_mode(0o755)).unwrap();
        let fake_claude_canonical = std::fs::canonicalize(&fake_claude).unwrap();

        let make_record = |fg_pid: u32, detected: bool, argv: Vec<String>| ResumeRecord {
            pid: fg_pid,
            birth: crate::procinfo::process_birth(fg_pid).unwrap_or(1),
            reported_at: crate::persist::now_secs(),
            argv: argv.clone(),
            cwd: Some(dir.display().to_string()),
            cwd_from_report: false,
            first_process: true,
            uid: unsafe { libc::geteuid() },
            process_name: "claude".into(),
            process_exe: fake_claude_canonical.display().to_string(),
            process_argv: argv,
            script_target: None,
            ancestors: Vec::new(),
            wrapped: false,
            exited_at_ms: None,
            order: 1,
            env: Vec::new(),
            detected,
        };

        // Case 1: FullAccess launcher pane with `resume_programs = All` and an OSC 7577 record
        // containing `--dangerously-skip-permissions` must NOT persist `program_resume`.
        let mut cfg_all = Config::default();
        cfg_all.agents.install_hooks = false;
        cfg_all.agents.launcher_allow_full_access = true;
        cfg_all.session.persist = true;
        cfg_all.session.resume_programs = thurm_config::ResumeProgramsMode::All;
        cfg_all.session.resume_detect_foreground = true;
        cfg_all.session.resume_agents = false;

        let daemon = Daemon::new(
            cfg_all.clone(),
            dir.join("s1.sock"),
            state_dir.clone(),
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        );
        let local = add_local_desktop_app_client(&daemon);
        let tool_dirs = vec![bin_dir.clone()];
        let fa_pane = daemon
            .launch_agent_pane_with_dirs(
                &local,
                LaunchAgentPaneParams {
                    preset: "claude".into(),
                    cwd: Some(dir.display().to_string()),
                    inherit_cwd_from: None,
                    size: PaneSize::default(),
                    model: None,
                    mode: AgentLaunchMode::FullAccess,
                    initial_prompt: None,
                    idempotency_key: None,
                },
                &tool_dirs,
            )
            .unwrap();
        {
            let pane = daemon.pane(fa_pane).unwrap();
            let mut st = pane.state.lock();
            let fg_pid = st.pty.foreground_pgrp().expect("fg pgrp");
            let rec = make_record(
                fg_pid,
                false,
                vec![
                    fake_claude_canonical.display().to_string(),
                    "--dangerously-skip-permissions".into(),
                ],
            );
            st.resume.restore_handoff(ResumeHandoff {
                records: vec![rec],
                last_times: Vec::new(),
                next_order: 2,
                cleared_owners: Vec::new(),
                restored_record: None,
            });
            // Confirm `chosen_for_save` WOULD return this record if not suppressed (explicitly
            // testing the non-root trust path so Docker/musl CI running as root still verifies
            // direct-launcher suppression rather than short-circuiting on `is_root()`).
            assert!(
                st.resume
                    .chosen_for_save_with_root(
                        Some(fg_pid),
                        thurm_config::ResumeProgramsMode::All,
                        &cfg_all.resume_rules(),
                        true,
                        false,
                    )
                    .is_some(),
                "precondition: record is otherwise eligible under ResumeProgramsMode::All"
            );
        }
        daemon.save_session_with_root(false).unwrap();
        let store = crate::persist::Store::new(state_dir.clone());
        let snap1 = store.load().expect("snapshot 1 saved");
        assert!(
            snap1.panes[0].program_resume.is_none(),
            "FullAccess launcher must suppress program_resume under ResumeProgramsMode::All"
        );
        let _ = daemon.close_pane(fa_pane);
        drop(daemon);

        // Cold restore with Full Access revoked and `resume_programs = All` restores plain shell.
        let mut cfg_revoked = cfg_all;
        cfg_revoked.agents.launcher_allow_full_access = false;
        let daemon_r1 = Daemon::new(
            cfg_revoked,
            dir.join("s1r.sock"),
            state_dir.clone(),
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        );
        daemon_r1.restore_session_with_root(false);
        let restored1 = daemon_r1.all_panes();
        assert_eq!(restored1.len(), 1);
        assert!(restored1[0].state.lock().pending_input.is_none());
        for p in restored1 {
            let _ = daemon_r1.close_pane(p.id);
        }
        drop(daemon_r1);

        // Case 2: `resume_programs = Rules` with `detect = true`:
        // - FullAccess launcher suppresses foreground-detected `program_resume`.
        // - Standard direct-launcher ALSO discards `detected == true` records (no `--continue`
        //   synthesis), while still allowing genuine OSC 7577 records (`detected == false`).
        let mut cfg_rules = Config::default();
        cfg_rules.agents.install_hooks = false;
        cfg_rules.agents.launcher_allow_full_access = true;
        cfg_rules.session.persist = true;
        cfg_rules.session.resume_programs = thurm_config::ResumeProgramsMode::Rules;
        cfg_rules.session.resume_detect_foreground = true;
        cfg_rules.session.resume_agents = false;
        cfg_rules.session.resume_rules.push(thurm_config::ResumeRule {
            name: "claude-detect-test".into(),
            command: vec!["claude".into(), "--continue".into()],
            enabled: true,
            detect: true,
            ..Default::default()
        });

        let daemon2 = Daemon::new(
            cfg_rules.clone(),
            dir.join("s2.sock"),
            state_dir.clone(),
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        );
        let local2 = add_local_desktop_app_client(&daemon2);
        let fa_rules_pane = daemon2
            .launch_agent_pane_with_dirs(
                &local2,
                LaunchAgentPaneParams {
                    preset: "claude".into(),
                    cwd: Some(dir.display().to_string()),
                    inherit_cwd_from: None,
                    size: PaneSize::default(),
                    model: None,
                    mode: AgentLaunchMode::FullAccess,
                    initial_prompt: None,
                    idempotency_key: None,
                },
                &tool_dirs,
            )
            .unwrap();
        let std_detected_pane = daemon2
            .launch_agent_pane_with_dirs(
                &local2,
                LaunchAgentPaneParams {
                    preset: "claude".into(),
                    cwd: Some(dir.display().to_string()),
                    inherit_cwd_from: None,
                    size: PaneSize::default(),
                    model: None,
                    mode: AgentLaunchMode::Standard,
                    initial_prompt: None,
                    idempotency_key: None,
                },
                &tool_dirs,
            )
            .unwrap();

        let rules = cfg_rules.resume_rules();
        for pid_pane in [fa_rules_pane, std_detected_pane] {
            let pane = daemon2.pane(pid_pane).unwrap();
            let mut st = pane.state.lock();
            let fg_pid = st.pty.foreground_pgrp().expect("fg pgrp");
            let rec = make_record(
                fg_pid,
                true,
                vec!["claude".into(), "--continue".into()],
            );
            st.resume.upsert_detected(rec, Some(fg_pid));
            assert!(
                st.resume
                    .chosen_for_save_with_root(
                        Some(fg_pid),
                        thurm_config::ResumeProgramsMode::Rules,
                        &rules,
                        true,
                        false,
                    )
                    .is_some_and(|r| r.detected),
                "precondition: detected record is otherwise eligible under ResumeProgramsMode::Rules"
            );
        }

        daemon2.save_session_with_root(false).unwrap();
        let snap2 = store.load().expect("snapshot 2 saved");
        for pid_pane in [fa_rules_pane, std_detected_pane] {
            let p_snap = snap2.panes.iter().find(|p| p.id == pid_pane).unwrap();
            assert!(
                p_snap.program_resume.is_none(),
                "detected program_resume must be suppressed on direct launcher pane {pid_pane}"
            );
        }

        let _ = daemon2.close_pane(fa_rules_pane);
        let _ = daemon2.close_pane(std_detected_pane);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn launcher_startup_prompt_rejects_mismatched_agent_kind() {
        use thurm_proto::Request;

        let dir = temp_bin_dir("expected-kind");
        let bin_dir = dir.join("bin");
        let ready_file = dir.join("ready");
        let prompt_file = dir.join("prompt.txt");
        std::fs::create_dir_all(&bin_dir).unwrap();
        let fake_claude = bin_dir.join("claude");
        std::fs::write(
            &fake_claude,
            format!(
                "#!/bin/sh\n: > '{}'\nexec head -n 1 > '{}'\n",
                ready_file.display(),
                prompt_file.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&fake_claude, std::fs::Permissions::from_mode(0o755)).unwrap();

        let mut cfg = Config::default();
        cfg.agents.install_hooks = false;
        let daemon = Daemon::new(
            cfg,
            dir.join("s.sock"),
            dir.join("state"),
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        );
        let local = add_local_client(&daemon);
        let tool_dirs = vec![bin_dir.clone()];

        let pane_id = daemon
            .launch_agent_pane_with_dirs(
                &local,
                LaunchAgentPaneParams {
                    preset: "claude".into(),
                    cwd: Some(dir.display().to_string()),
                    inherit_cwd_from: None,
                    size: PaneSize::default(),
                    model: None,
                    mode: AgentLaunchMode::Standard,
                    initial_prompt: None,
                    idempotency_key: None,
                },
                &tool_dirs,
            )
            .unwrap();

        let wait = Instant::now() + Duration::from_secs(5);
        while Instant::now() < wait {
            if ready_file.exists()
                && let Some(p) = daemon.pane(pane_id)
                && let Some(fg) = p.state.lock().pty.foreground_pgrp()
                && let Some(proc_info) = crate::procinfo::process_info(fg)
                && !crate::procinfo::is_shell(&proc_info.name)
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        let fg_pgrp = daemon
            .pane(pane_id)
            .and_then(|p| p.state.lock().pty.foreground_pgrp());

        // Report a DIFFERENT agent kind (`codex`) in the pane launched for `claude`.
        daemon
            .dispatch(
                &local,
                Request::AgentHook {
                    pane: pane_id,
                    agent: "codex".into(),
                    event: "session-start".into(),
                    session_id: Some("wrong-kind-sess".into()),
                    message: None,
                    transcript_path: None,
                    pgrp: fg_pgrp,
                },
            )
            .unwrap();

        let err = daemon
            .submit_launcher_initial_prompt(
                pane_id,
                "wrong-target-prompt",
                "claude",
                Instant::now() + Duration::from_secs(5),
                INITIAL_PROMPT_SUBMIT_TIMEOUT_MS,
            )
            .unwrap_err();
        assert!(
            err.contains("claude") && err.contains("codex"),
            "expected mismatch error mentioning expected and detected kinds, got: {err}"
        );
        assert!(
            std::fs::read_to_string(&prompt_file)
                .unwrap_or_default()
                .is_empty(),
            "mismatched agent kind must receive zero prompt bytes"
        );

        // Once the expected `claude` kind is reported, submission succeeds.
        daemon
            .dispatch(
                &local,
                Request::AgentHook {
                    pane: pane_id,
                    agent: "claude".into(),
                    event: "session-start".into(),
                    session_id: Some("right-kind-sess".into()),
                    message: None,
                    transcript_path: None,
                    pgrp: fg_pgrp,
                },
            )
            .unwrap();
        assert_eq!(
            daemon
                .submit_launcher_initial_prompt(
                    pane_id,
                    "right-target-prompt",
                    "claude",
                    Instant::now() + Duration::from_secs(5),
                    INITIAL_PROMPT_SUBMIT_TIMEOUT_MS,
                )
                .unwrap(),
            LauncherPromptOutcome::Submitted
        );

        let wait_out = Instant::now() + Duration::from_secs(3);
        let mut recorded = String::new();
        while Instant::now() < wait_out {
            if let Ok(s) = std::fs::read_to_string(&prompt_file)
                && !s.is_empty()
            {
                recorded = s;
                break;
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        assert!(recorded.contains("right-target-prompt"));
        assert!(!recorded.contains("wrong-target-prompt"));

        let _ = daemon.close_pane(pane_id);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
