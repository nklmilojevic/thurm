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

use super::idempotency::{IdempotencyCacheKey, LaunchAgentFingerprint};
use super::{Client, Daemon, RestoreLaunch};

const MAX_PRESET_NAME_BYTES: usize = 128;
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
    if raw.is_empty() || raw.contains('\0') || raw.chars().any(char::is_control) {
        return Err("invalid cwd".into());
    }
    Ok(Some(raw.to_owned()))
}

/// Fail-closed authorization check for [`AgentLaunchMode::FullAccess`].
///
/// - Always `false` unless `[agents] launcher_allow_full_access = true` in `config.toml`.
/// - Always `false` for share sessions and extensions/plugins.
/// - Remote callers (Tailscale, WireGuard, Iroh, mobile, passive remote desktop UI) additionally
///   require `[agents] launcher_allow_remote_full_access = true`.
pub(super) fn full_access_allowed_for_client(cfg: &Config, client: &Client) -> bool {
    if !cfg.agents.launcher_allow_full_access {
        return false;
    }
    if client.is_share_or_pending() || client.plugin.lock().is_some() {
        return false;
    }
    let is_local_owner = client.is_verified_local_peer()
        && !client.mobile.load(Ordering::Relaxed)
        && !client.passive_ui.load(Ordering::Relaxed);
    if is_local_owner {
        return true;
    }
    cfg.agents.launcher_allow_remote_full_access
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
    preset_has_custom_args: bool,
) -> Vec<AgentLaunchMode> {
    let mut modes = vec![AgentLaunchMode::Standard];
    if preset_has_custom_args {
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
}

/// Pure server-side resolution of `ListAgentLaunchOptions` against `cfg`, `tool_dirs`, and
/// caller-scoped `allow_full_access`.
pub(super) fn build_launch_options(
    cfg: &Config,
    tool_dirs: &[PathBuf],
    allow_full_access: bool,
) -> Vec<AgentLaunchOption> {
    let defs = cfg.agent_defs();
    let mut options = Vec::new();
    let mut used_presets = HashSet::new();

    for spec in PROVIDER_SPECS {
        let Some(def) = defs.iter().find(|d| d.kind == spec.kind) else {
            continue;
        };
        let available = def
            .launch
            .as_deref()
            .and_then(|c| c.first())
            .and_then(|exe| resolve_executable_in_dirs(exe, tool_dirs))
            .is_some();
        used_presets.insert(def.kind.clone());
        options.push(AgentLaunchOption {
            kind: def.kind.clone(),
            name: def.name.clone(),
            preset: def.kind.clone(),
            available,
            default_model: None,
            models: advertised_models_for(cfg, spec),
            modes: allowlisted_modes_for(spec, allow_full_access, false),
        });
    }

    for preset in &cfg.agents.presets {
        if validate_preset_name(&preset.name).is_err() || used_presets.contains(&preset.name) {
            continue;
        }
        let Some(spec) = infer_provider_kind(&preset.command, &defs) else {
            continue;
        };
        let Some(exe) = preset.command.first() else {
            continue;
        };
        let available = resolve_executable_in_dirs(exe, tool_dirs).is_some();
        let has_custom_args = preset.command.len() > 1;
        used_presets.insert(preset.name.clone());
        options.push(AgentLaunchOption {
            kind: spec.kind.to_owned(),
            name: preset.name.clone(),
            preset: preset.name.clone(),
            available,
            default_model: None,
            models: advertised_models_for(cfg, spec),
            modes: allowlisted_modes_for(spec, allow_full_access, has_custom_args),
        });
    }

    options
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

    let defs = cfg.agent_defs();
    let (spec, title, base_cmd, preset_has_custom_args) = if let Some(custom) = cfg
        .agents
        .presets
        .iter()
        .find(|p| p.name == preset)
    {
        let Some(spec) = infer_provider_kind(&custom.command, &defs) else {
            return Err(format!("agent preset {preset:?} is not a supported launcher provider"));
        };
        let has_custom_args = custom.command.len() > 1;
        (spec, custom.name.clone(), custom.command.clone(), has_custom_args)
    } else if let Some((spec, def)) = PROVIDER_SPECS.iter().find_map(|spec| {
        let def = defs.iter().find(|d| d.kind == spec.kind)?;
        (def.kind == preset || def.name == preset).then_some((spec, def))
    }) {
        let cmd = def
            .launch
            .clone()
            .filter(|c| !c.is_empty())
            .ok_or_else(|| format!("agent preset {preset:?} has no launch command"))?;
        (spec, def.name.clone(), cmd, false)
    } else {
        return Err(format!("unknown agent preset: {preset:?}"));
    };

    if preset_has_custom_args && mode != AgentLaunchMode::Standard {
        return Err(format!(
            "custom preset {preset:?} only supports 'standard' launch mode"
        ));
    }

    let mode_flags: &[&str] = match mode {
        AgentLaunchMode::Standard => &[],
        AgentLaunchMode::Plan => spec.plan_flags.ok_or_else(|| {
            format!(
                "launch mode 'plan' is not supported for provider {:?}",
                spec.kind
            )
        })?,
        AgentLaunchMode::FullAccess => {
            if !allow_full_access {
                return Err(
                    "launch mode 'full_access' is disabled by host configuration".into(),
                );
            }
            spec.full_access_flags.ok_or_else(|| {
                format!(
                    "launch mode 'full_access' is not supported for provider {:?}",
                    spec.kind
                )
            })?
        }
    };

    let exe = base_cmd
        .first()
        .ok_or_else(|| format!("agent preset {preset:?} has an empty command"))?;
    let resolved_path = resolve_executable_in_dirs(exe, tool_dirs)
        .ok_or_else(|| format!("agent executable {exe:?} was not found in trusted host tool directories"))?;
    let program = resolved_path
        .into_os_string()
        .into_string()
        .map_err(|_| format!("agent executable path for {exe:?} is not valid UTF-8"))?;

    let mut args: Vec<String> = base_cmd[1..].to_vec();
    if let Some(m) = validated_model {
        args.push(spec.model_flag.to_owned());
        args.push(m.to_owned());
    }
    args.extend(mode_flags.iter().map(|&f| f.to_owned()));

    Ok(ResolvedLaunch {
        kind: spec.kind.to_owned(),
        title,
        program,
        args,
    })
}

impl Daemon {
    pub(super) fn list_agent_launch_options(&self, client: &Client) -> Vec<AgentLaunchOption> {
        let cfg = self.config.read().clone();
        let tool_dirs = thurm_config::host_tool_dirs();
        let allow_full_access = full_access_allowed_for_client(&cfg, client);
        build_launch_options(&cfg, &tool_dirs, allow_full_access)
    }

    pub(super) fn launch_agent_pane(
        self: &Arc<Self>,
        client: &Client,
        params: LaunchAgentPaneParams,
    ) -> Result<PaneId, String> {
        let tool_dirs = thurm_config::host_tool_dirs();
        self.launch_agent_pane_with_dirs(client, params, &tool_dirs)
    }

    pub(super) fn launch_agent_pane_with_dirs(
        self: &Arc<Self>,
        client: &Client,
        params: LaunchAgentPaneParams,
        tool_dirs: &[PathBuf],
    ) -> Result<PaneId, String> {
        let cwd = validate_optional_cwd(params.cwd.as_deref())?;
        let initial_prompt = match params.initial_prompt.as_deref() {
            Some(p) => sanitize_agent_initial_prompt(p).map_err(str::to_owned)?,
            None => None,
        };
        if let Some(ref key) = params.idempotency_key {
            validate_idempotency_key(key).map_err(str::to_owned)?;
        }

        let cfg = self.config.read().clone();
        let allow_full_access = full_access_allowed_for_client(&cfg, client);
        let resolved = resolve_launch(
            &cfg,
            tool_dirs,
            allow_full_access,
            &params.preset,
            params.model.as_deref(),
            params.mode,
        )?;

        let spawn_once = || -> Result<PaneId, String> {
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
            full_cmd.push(resolved.program.clone());
            full_cmd.extend(resolved.args.iter().cloned());

            let create_req = CreatePane {
                command: Some(full_cmd),
                cwd: cwd.clone(),
                env: Vec::new(),
                size: params.size,
                agent_preset: None,
                inherit_cwd_from: params.inherit_cwd_from,
                hold: false,
                fork_from: None,
            };

            let pane_id = self
                .create_pane_with_resume(
                    create_req,
                    None,
                    RestoreLaunch::DirectCommand {
                        title: resolved.title.clone(),
                    },
                )
                .map_err(|e| e.to_string())?;

            if let (Some(permit), Some(prompt)) = (prompt_permit, initial_prompt.clone()) {
                let daemon = Arc::clone(self);
                if let Err(e) = self.launcher_prompt_pool.submit_with_permit(permit, move || {
                    daemon.dispatch_initial_launcher_prompt(pane_id, prompt);
                }) {
                    log::warn!(
                        "pane {pane_id}: failed to schedule initial launcher prompt dispatch: {e}"
                    );
                }
            }
            Ok(pane_id)
        };

        let Some(key) = params.idempotency_key else {
            return spawn_once();
        };
        let cache_key = IdempotencyCacheKey::for_client(client, "launch_agent_pane", key);
        let fingerprint = LaunchAgentFingerprint {
            preset: params.preset,
            cwd: cwd.clone(),
            inherit_cwd_from: params.inherit_cwd_from,
            model: params.model,
            mode: params.mode,
            initial_prompt: initial_prompt.clone(),
        };
        self.idempotency.execute_live(
            cache_key,
            fingerprint,
            |pane| self.panes.lock().contains_key(&pane),
            spawn_once,
        )
    }

    /// Waits boundedly for a freshly launched agent pane to become detected and idle/ready,
    /// then submits `prompt` through the existing `AgentPrompt` pipeline.
    ///
    /// Cancels immediately if the pane closes/exits, the user types into the pane, or the daemon
    /// shuts down.
    pub(super) fn dispatch_initial_launcher_prompt(&self, pane: PaneId, prompt: String) {
        let deadline = Instant::now() + INITIAL_PROMPT_DISPATCH_TIMEOUT;
        let _waiter = self.state_notify.register();
        loop {
            let seen = self.state_notify.snapshot();
            if self.shutdown.load(Ordering::Acquire)
                || self.shutting_down.load(Ordering::Acquire)
                || self.stopping.load(Ordering::Acquire)
            {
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
                if st.typed {
                    log::debug!(
                        "pane {pane}: cancelling initial launcher prompt because user typed"
                    );
                    return;
                }
                st.pending_input.is_none() && st.terminal_attachment.is_none()
            };
            if should_try_submit {
                match self.submit_agent_prompt(pane, &prompt, INITIAL_PROMPT_SUBMIT_TIMEOUT_MS) {
                    Ok(_ticket) => {
                        log::info!("pane {pane}: dispatched initial launcher prompt");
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
        // Rejects traversal, relative paths, control chars, and untrusted absolute paths.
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
        // Absolute path inside trusted host_tool_dirs is accepted.
        assert_eq!(
            resolve_executable_in_dirs(claude.to_str().unwrap(), &dirs),
            Some(claude)
        );
        // Absolute path containing `..` is rejected even if it would normalize into `dirs`.
        let traversal = format!("{}/../{}/claude", dir.display(), dir.file_name().unwrap().to_str().unwrap());
        assert_eq!(resolve_executable_in_dirs(&traversal, &dirs), None);

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&untrusted);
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

        // Standard + model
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

        // Plan flags per verified provider
        let r = resolve_launch(
            &cfg,
            &dirs,
            false,
            "claude",
            None,
            AgentLaunchMode::Plan,
        )
        .unwrap();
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

        // Unsupported (provider, mode) rejected server-side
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
            resolve_launch(&cfg, &dirs, false, "pi", Some("sonnet:high"), AgentLaunchMode::Standard)
                .unwrap(),
            ResolvedLaunch {
                kind: "pi".into(),
                title: "Pi".into(),
                program: pi.display().to_string(),
                args: vec!["--model".into(), "sonnet:high".into()],
            }
        );

        // FullAccess fails closed when allow_full_access == false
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

        // FullAccess succeeds with verified flags when allow_full_access == true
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

        // Rejects unknown presets, path traversal presets, and flag-injection models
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

        // Launch options omit FullAccess unless allow_full_access is true, and omit Plan for opencode/pi.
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
    fn full_access_policy_fails_closed_for_local_remote_share_and_plugin() {
        let dir = temp_bin_dir("policy");
        let daemon = Daemon::new(
            Config::default(),
            dir.join("s.sock"),
            dir.join("state"),
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        );

        let (local_client, _) = daemon.add_client();
        *local_client.principal.lock() = Some(Principal {
            kind: PrincipalKind::Peer,
            uid: Some(unsafe { libc::getuid() }),
            display: "local".into(),
            ..Default::default()
        });

        let (tailnet_client, _) = daemon.add_client();
        *tailnet_client.principal.lock() = Some(Principal {
            kind: PrincipalKind::Tailscale,
            user_id: Some(42),
            node: Some("phone".into()),
            display: "user@example".into(),
            ..Default::default()
        });

        let (mobile_ssh_client, _) = daemon.add_client();
        *mobile_ssh_client.principal.lock() = Some(Principal {
            kind: PrincipalKind::Peer,
            uid: Some(unsafe { libc::getuid() }),
            display: "ssh-phone".into(),
            ..Default::default()
        });
        mobile_ssh_client.mobile.store(true, Ordering::Relaxed);

        let (plugin_client, _) = daemon.add_client();
        *plugin_client.principal.lock() = Some(Principal {
            kind: PrincipalKind::Peer,
            uid: Some(unsafe { libc::getuid() }),
            display: "plugin".into(),
            ..Default::default()
        });
        *plugin_client.plugin.lock() = Some("my-plugin".into());

        // Default config: everyone denied.
        let mut cfg = Config::default();
        assert!(!full_access_allowed_for_client(&cfg, &local_client));
        assert!(!full_access_allowed_for_client(&cfg, &tailnet_client));
        assert!(!full_access_allowed_for_client(&cfg, &mobile_ssh_client));
        assert!(!full_access_allowed_for_client(&cfg, &plugin_client));

        // Local opt-in only: local owner allowed, remote/mobile/plugin still denied.
        cfg.agents.launcher_allow_full_access = true;
        assert!(full_access_allowed_for_client(&cfg, &local_client));
        assert!(!full_access_allowed_for_client(&cfg, &tailnet_client));
        assert!(!full_access_allowed_for_client(&cfg, &mobile_ssh_client));
        assert!(!full_access_allowed_for_client(&cfg, &plugin_client));

        // Remote opt-in without host opt-in: still denied (must enable both).
        cfg.agents.launcher_allow_full_access = false;
        cfg.agents.launcher_allow_remote_full_access = true;
        assert!(!full_access_allowed_for_client(&cfg, &local_client));
        assert!(!full_access_allowed_for_client(&cfg, &tailnet_client));

        // Both enabled: local and remote allowed, plugin still denied.
        cfg.agents.launcher_allow_full_access = true;
        assert!(full_access_allowed_for_client(&cfg, &local_client));
        assert!(full_access_allowed_for_client(&cfg, &tailnet_client));
        assert!(full_access_allowed_for_client(&cfg, &mobile_ssh_client));
        assert!(!full_access_allowed_for_client(&cfg, &plugin_client));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn protected_launcher_settings_and_share_and_ext_acls_fail_closed() {
        use thurm_proto::{Request, ShareMode, ShareScope};

        let dir = temp_bin_dir("acls");
        let daemon = Daemon::new(
            Config::default(),
            dir.join("s.sock"),
            dir.join("state"),
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        );

        let (local, _) = daemon.add_client();
        *local.principal.lock() = Some(Principal {
            kind: PrincipalKind::Peer,
            uid: Some(unsafe { libc::getuid() }),
            display: "local".into(),
            ..Default::default()
        });

        let (remote, _) = daemon.add_client();
        *remote.principal.lock() = Some(Principal {
            kind: PrincipalKind::Tailscale,
            user_id: Some(77),
            node: Some("iphone".into()),
            display: "user@example".into(),
            ..Default::default()
        });

        // Protected launcher keys cannot be flipped by remote clients, non-CLI local clients,
        // or extensions.
        for key in [
            "agents.launcher_allow_full_access",
            "agents.launcher_allow_remote_full_access",
        ] {
            assert!(super::super::dispatch::is_protected_agent_setting_key(key));
            let req = Request::SetSetting {
                key: key.into(),
                value: "true".into(),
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

        // Share connections (even interactive) are explicitly denied both launcher RPCs.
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
            thurm_proto::Response::ShareCreated { share, secret } => (share.id, secret),
            other => panic!("expected ShareCreated, got {other:?}"),
        };
        let (guest, _) = daemon.add_client();
        guest.share_pending.store(true, Ordering::Release);
        *guest.expected_share_id.lock() = Some(share_id.clone());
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
    fn launch_agent_pane_idempotency_and_direct_exec_and_background_prompt_dispatch() {
        use thurm_proto::{Request, Response};

        let dir = temp_bin_dir("e2e");
        let bin_dir = dir.join("bin");
        let argv_file = dir.join("argv.txt");
        let prompt_file = dir.join("prompt.txt");

        // Create a fake `claude` executable inside `bin_dir` that records its argv and then
        // `exec`s `head -n 1` (a non-shell foreground process) to capture the dispatched initial
        // prompt line.
        std::fs::create_dir_all(&bin_dir).unwrap();
        let fake_claude = bin_dir.join("claude");
        let script = format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\nexec head -n 1 > '{}'\n",
            argv_file.display(),
            prompt_file.display()
        );
        std::fs::write(&fake_claude, script).unwrap();
        std::fs::set_permissions(&fake_claude, std::fs::Permissions::from_mode(0o755)).unwrap();

        // Point host preset `claude` to the fake binary inside a trusted tool dir (we register
        // `bin_dir` via a config with short idle_after_ms and run with a custom preset).
        // Because `host_tool_dirs()` reads process PATH, test the pure resolver with `bin_dir`
        // AND test live daemon `LaunchAgentPane` using a binary placed in a PATH-visible dir OR
        // via `launch_agent_pane_with_dirs`!
        let mut cfg = Config::default();
        cfg.agents.idle_after_ms = 50;
        cfg.agents.install_hooks = false;
        let daemon = Daemon::new(
            cfg,
            dir.join("s.sock"),
            dir.join("state"),
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        );
        let (local, _) = daemon.add_client();
        *local.principal.lock() = Some(Principal {
            kind: PrincipalKind::Peer,
            uid: Some(unsafe { libc::getuid() }),
            display: "local".into(),
            ..Default::default()
        });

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
        // Must return promptly without blocking on agent boot/prompt dispatch!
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

        // Reusing the same key with a different model or mode or prompt errors cleanly.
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
        assert!(mismatch.contains("different LaunchAgentPane parameters"), "{mismatch}");

        // Verify direct exec passed exact server-side flags without shell mangling.
        let deadline = Instant::now() + Duration::from_secs(5);
        while !argv_file.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        let argv_recorded = std::fs::read_to_string(&argv_file).unwrap();
        assert_eq!(
            argv_recorded.lines().collect::<Vec<_>>(),
            vec!["--model", "sonnet", "--permission-mode", "plan"]
        );

        // Verify `ListAgentLaunchOptions` dispatch returns a valid Response variant.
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

        // Send a session-start hook (just as Claude Code does on startup) so agent detection
        // marks the fake `/bin/sh` script as a hooked idle Claude session and the background
        // prompt dispatcher submits `initial_prompt`!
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
}
