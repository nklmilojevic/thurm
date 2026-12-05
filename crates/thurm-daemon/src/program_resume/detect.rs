//! Owner process inspection, lineage classification, and per-pane OSC 7577 record tracking.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use thurm_config::{ResumeProgramsMode, ResumeRule};
use thurm_proto::ResumeRecordInfo;

use crate::persist::{self, SavedProgramResume};
use crate::procinfo;

use super::trust::{
    interpreter_script, is_interpreter, launch_args_start, matching_rule, process_matches_command,
};
use super::*;

/// Maximum replay timestamps remembered per pane (independent of the record count).
pub(super) const MAX_LAST_TIMES: usize = 256;

/// Live OS metadata for a validated owning process.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct OwnerSnapshot {
    pub pid: u32,
    pub birth: u64,
    /// For diagnostics only: on Linux the process can rename itself.
    pub process_name: String,
    /// Canonical executable path from the OS; empty when unavailable.
    pub process_exe: String,
    pub process_argv: Vec<String>,
    /// The canonical file an interpreter's script operand named when the report was accepted:
    /// restore pins the program to its directory, not to wherever the launcher points by then.
    pub script_target: Option<String>,
    pub process_cwd: Option<String>,
    pub ancestors: Vec<u32>,
    pub first_process: bool,
    pub wrapped: bool,
    pub uid: u32,
}

/// What the daemon knows about the pane a report arrived on, taken under the pane's lock.
#[derive(Clone, Debug, Default)]
pub struct PaneContext {
    /// The pane's first process, only while it is verifiably the process the daemon started
    /// (not reaped, same birth): once it is gone its pid may belong to anything.
    pub leader: Option<u32>,
    /// Device number of the pane's PTY slave.
    pub tty_rdev: Option<u64>,
    /// Session of the pane's terminal (Linux: from the PTY master), for the terminal fallback.
    pub tty_session: Option<u32>,
    /// Foreground process group of the pane when the report's bytes were read.
    pub foreground_pgrp: Option<u32>,
    pub has_explicit_command: bool,
    /// Canonical paths of the shells the user configured (the pane's shell and the login
    /// shell): trusted as shells wherever they are installed.
    pub trusted_shells: Vec<PathBuf>,
}

impl PaneContext {
    /// Canonical paths of the configured shell (`terminal.shell[0]`, a bare name looked up on
    /// the daemon's `PATH`) and the user's login shell.
    pub fn resolve_trusted_shells(configured: Option<&str>) -> Vec<PathBuf> {
        let login = crate::shell::user_shell();
        let mut out = Vec::new();
        for prog in configured.into_iter().chain([login.as_str()]) {
            let found = if prog.contains('/') {
                Some(PathBuf::from(prog))
            } else {
                std::env::var_os("PATH").and_then(|path| {
                    std::env::split_paths(&path)
                        .filter(|d| d.is_absolute())
                        .map(|d| d.join(prog))
                        .find(|c| c.is_file())
                })
            };
            if let Some(canon) = found.and_then(|f| std::fs::canonicalize(f).ok())
                && !out.contains(&canon)
            {
                out.push(canon);
            }
        }
        out
    }
}

/// Whether `pid` is in the pane's foreground process group: OSC 7577 only proves a report came
/// from the pane, so the pid it names must at least be in front when its bytes were read.
fn in_foreground(pid: u32, foreground_pgrp: Option<u32>) -> bool {
    in_foreground_with(pid, foreground_pgrp, |p| {
        let g = unsafe { libc::getpgid(p as libc::pid_t) };
        (g > 0).then_some(g as u32)
    })
}

pub(super) fn in_foreground_with(
    pid: u32,
    foreground_pgrp: Option<u32>,
    pgrp_of: impl Fn(u32) -> Option<u32>,
) -> bool {
    foreground_pgrp.is_some_and(|fg| pgrp_of(pid) == Some(fg))
}

/// Validates that `pid` is alive, owned by the daemon's user, belongs to this pane, and shares
/// the same root directory, returning a snapshot of its process metadata.
pub fn inspect_owner(pid: u32, pane: &PaneContext) -> Result<OwnerSnapshot, &'static str> {
    let my_euid = unsafe { libc::geteuid() };
    let (birth, ancestors, is_descendant) = pane_member(pid, pane)?;
    let info = procinfo::process_info(pid);
    let process_name = info.as_ref().map(|p| p.name.clone()).unwrap_or_default();
    let process_argv = info.map(|p| p.argv).unwrap_or_default();
    // Kept exactly: one that isn't UTF-8 is unknown (empty), never spelled as another path.
    let process_exe = procinfo::exe_path(pid)
        .and_then(|p| {
            std::fs::canonicalize(&p)
                .unwrap_or(p)
                .into_os_string()
                .into_string()
                .ok()
        })
        .unwrap_or_default();
    let process_cwd = procinfo::cwd(pid);
    let mut process_argv = process_argv;
    // An interpreter's script, made absolute: restore re-checks it without the owner's cwd.
    if is_interpreter(thurm_config::executable_name(&process_exe))
        && let Some(k) = interpreter_script(&process_exe, &process_argv)
        && !process_argv[k].starts_with('/')
    {
        match &process_cwd {
            Some(dir) => {
                process_argv[k] = Path::new(dir).join(&process_argv[k]).display().to_string();
            }
            None => process_argv.truncate(k),
        }
    }
    let script_target = interpreter_script(&process_exe, &process_argv)
        .map(|k| process_argv[k].as_str())
        .filter(|s| s.starts_with('/'))
        .and_then(|s| std::fs::canonicalize(s).ok())
        .and_then(|p| p.into_os_string().into_string().ok());
    let kind_of = |p: u32| classify_ancestor(p, &pane.trusted_shells);
    let owner_is_shell = kind_of(pid) == AncestorKind::Shell;

    let (first_process, wrapped) = classify_lineage(
        pid,
        // No pid matches 0: without a verified leader there is no lineage to the pane.
        pane.leader.unwrap_or(0),
        &ancestors,
        is_descendant,
        pane.has_explicit_command,
        owner_is_shell,
        kind_of,
    );

    Ok(OwnerSnapshot {
        pid,
        birth,
        process_name,
        process_exe,
        process_argv,
        script_target,
        process_cwd,
        ancestors,
        first_process,
        wrapped,
        uid: my_euid,
    })
}

/// Checks that `pid` is alive (not a zombie), runs as the daemon's user, belongs to the pane (a
/// descendant of its verified first process, or in the session of its terminal) and shares the
/// daemon's root directory and mount namespace. Returns its birth time, its ancestors up to the
/// pane's first process, and whether it descends from it.
fn pane_member(pid: u32, pane: &PaneContext) -> Result<(u64, Vec<u32>, bool), &'static str> {
    let my_uid = unsafe { libc::getuid() };
    let my_euid = unsafe { libc::geteuid() };
    if my_uid == 0 || my_euid == 0 {
        return Err("running as root");
    }
    let birth = procinfo::live_process_birth(pid).ok_or("owner process not alive")?;
    let (ruid, euid) = procinfo::process_uids(pid).ok_or("cannot read owner uid")?;
    if ruid != my_uid || euid != my_euid {
        return Err("owner uid differs");
    }
    let (ancestors, is_descendant) = match pane.leader {
        Some(leader) => procinfo::ancestors(pid, leader),
        None => (Vec::new(), false),
    };
    if !is_descendant && !on_pane_terminal(pid, pane) {
        return Err("owner does not belong to pane");
    }
    // With the leader gone, compare with the daemon's own root.
    if !procinfo::same_root(pid, pane.leader.unwrap_or_else(std::process::id)) {
        return Err("owner root directory differs");
    }
    if !procinfo::same_mount_ns(pid) {
        return Err("owner mount namespace differs");
    }
    Ok((birth, ancestors, is_descendant))
}

/// The terminal fallback for a process outside the pane's tree: its controlling terminal is the
/// pane's. On Linux two `devpts` instances can number their terminals alike, so the process must
/// also be in the session that terminal belongs to; when that cannot be read, only ancestry
/// counts.
fn on_pane_terminal(pid: u32, pane: &PaneContext) -> bool {
    if pane.tty_rdev.is_none() || procinfo::controlling_tty(pid) != pane.tty_rdev {
        return false;
    }
    if cfg!(target_os = "linux") {
        return pane.tty_session.is_some() && procinfo::session_id(pid) == pane.tty_session;
    }
    true
}

/// What an ancestor of a reporting process is, judged by its OS executable path (a process
/// name can be changed by the process itself).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum AncestorKind {
    Shell,
    PtyProxy,
    /// macOS `/usr/bin/login`, which Thurm starts the user's shell through.
    Login,
    Other,
}

/// A shell or PTY proxy only counts when its executable is a trusted installation (see
/// [`procinfo::is_trusted_install`]) or one of the user's configured shells: a basename is
/// whatever whoever placed the file chose.
fn classify_ancestor(pid: u32, trusted_shells: &[PathBuf]) -> AncestorKind {
    if let Some(exe) = procinfo::exe_path(pid) {
        let exe = exe.display().to_string();
        // Linux marks an executable replaced on disk (a package upgrade) this way.
        let exe = exe.strip_suffix(" (deleted)").unwrap_or(&exe);
        // Exactly macOS login(1), before any name-based check.
        if cfg!(target_os = "macos") && exe == "/usr/bin/login" {
            return AncestorKind::Login;
        }
        let name = thurm_config::executable_name(exe);
        let shell = procinfo::is_shell_program(name);
        let proxy = procinfo::is_pty_proxy(name);
        if !shell && !proxy {
            return AncestorKind::Other;
        }
        let canon = std::fs::canonicalize(exe).unwrap_or_else(|_| PathBuf::from(exe));
        let verified =
            procinfo::is_trusted_install(&canon) || (shell && trusted_shells.contains(&canon));
        return match (verified, shell) {
            (false, _) => AncestorKind::Other,
            (true, true) => AncestorKind::Shell,
            (true, false) => AncestorKind::PtyProxy,
        };
    }
    // login(1) runs as root: its path may be unreadable, but a root-owned process named
    // `login` is not something the user's own programs can start.
    if cfg!(target_os = "macos")
        && procinfo::process_uids(pid) == Some((0, 0))
        && procinfo::process_info(pid).is_some_and(|p| p.name == "login")
    {
        return AncestorKind::Login;
    }
    AncestorKind::Other
}

pub(super) fn classify_lineage(
    pid: u32,
    pane_pid: u32,
    ancestors: &[u32],
    is_descendant: bool,
    pane_has_explicit_command: bool,
    owner_is_shell: bool,
    mut kind_of: impl FnMut(u32) -> AncestorKind,
) -> (bool, bool) {
    if pid == pane_pid {
        return (true, false);
    }
    if !is_descendant {
        // Detached from pane's process tree (reparented to PID 1, matched via tty): treat as wrapped.
        return (false, true);
    }
    // Check macOS `login(1) -> exec program` (the user ran `exec prog` replacing their shell).
    if !pane_has_explicit_command
        && ancestors == [pane_pid]
        && !owner_is_shell
        && kind_of(pane_pid) == AncestorKind::Login
    {
        return (true, false);
    }
    // Every ancestor between `pid` and `pane_pid` (inclusive) must be a shell, a known PTY proxy,
    // or the login(1) Thurm starts a shell pane with; anything else (sandbox, sudo, nix develop,
    // an agent, or a non-shell the pane's shell `exec`ed) means `pid` runs under a wrapper.
    let wrapped = ancestors.iter().any(|&anc| match kind_of(anc) {
        AncestorKind::Shell | AncestorKind::PtyProxy => false,
        AncestorKind::Login => anc != pane_pid || pane_has_explicit_command,
        AncestorKind::Other => true,
    });
    (false, wrapped)
}

/// One accepted OSC 7577 record held in memory for a pane.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ResumeRecord {
    pub pid: u32,
    pub birth: u64,
    pub reported_at: u64,
    pub argv: Vec<String>,
    /// Resolved working directory (report's `cwd` key if given, else OS cwd of owner at accept).
    pub cwd: Option<String>,
    /// True when `cwd` came from the report's `cwd` key (must exist on restore).
    pub cwd_from_report: bool,
    pub first_process: bool,
    pub uid: u32,
    pub process_name: String,
    pub process_exe: String,
    pub process_argv: Vec<String>,
    /// See [`OwnerSnapshot::script_target`].
    #[serde(default)]
    pub script_target: Option<String>,
    pub ancestors: Vec<u32>,
    pub wrapped: bool,
    /// [`monotonic_ms`] when the daemon first observed the owning process dead; `None` while
    /// alive. Local to one daemon process: cleared in the upgrade handoff.
    #[serde(default)]
    pub exited_at_ms: Option<u64>,
    /// Monotonic counter so ties prefer the most recently reported record.
    pub order: u64,
    /// Allowlisted environment variables captured at accept/detect time.
    #[serde(default)]
    pub env: Vec<(String, String)>,
    /// True when synthesized from live foreground process detection (`detect = true`).
    #[serde(default)]
    pub detected: bool,
}

/// Sanitizes `argv` according to `rule` (stripping `drop_flags`/`drop_value_flags`/`keep_flags`,
/// and optionally applying `replace_flags`).
pub fn sanitize_record_argv(
    argv: &[String],
    detected: bool,
    rule: Option<&ResumeRule>,
    apply_replacements: bool,
) -> Vec<String> {
    let Some(r) = rule else {
        return argv.to_vec();
    };
    if detected {
        let after_prog = argv.get(1..).unwrap_or(&[]);
        let raw_args = if !r.resume_args.is_empty() && after_prog.starts_with(&r.resume_args) {
            &after_prog[r.resume_args.len()..]
        } else {
            after_prog
        };
        r.synthesize_detected_argv(raw_args, apply_replacements)
    } else {
        r.rewrite_osc_argv(argv, apply_replacements)
    }
}

/// Filters captured `env` against `rule`'s `env_allowlist` (returns empty if no rule matches).
pub fn filter_record_env(
    env: &[(String, String)],
    rule: Option<&ResumeRule>,
) -> Vec<(String, String)> {
    let Some(r) = rule else {
        return Vec::new();
    };
    thurm_config::filter_allowed_env(
        &r.env_allowlist,
        env.iter().map(|(k, v)| (k.as_str(), v.as_str())),
    )
}

fn capture_allowed_env(pid: u32, rule: Option<&ResumeRule>) -> Vec<(String, String)> {
    let Some(r) = rule.filter(|r| !r.env_allowlist.is_empty()) else {
        return Vec::new();
    };
    let Some(vars) = procinfo::env_vars(pid) else {
        return Vec::new();
    };
    thurm_config::filter_allowed_env(&r.env_allowlist, vars)
}

/// Fast in-memory check for whether a foreground process could match any enabled `detect = true` rule.
pub fn has_detect_candidate(rules: &[ResumeRule], executable: &str, argv: &[String]) -> bool {
    let exe_base = thurm_config::executable_name(executable);
    let interp = is_interpreter(exe_base);
    let arg0_base = argv.first().map(|a| thurm_config::executable_name(a));
    rules.iter().any(|r| {
        if !r.enabled || !r.detect || r.command.is_empty() {
            return false;
        }
        let want_base = thurm_config::executable_name(&r.command[0]);
        exe_base == want_base || interp || arg0_base == Some(want_base)
    })
}

/// Inspects a live foreground process (`pid`) outside the pane lock and synthesizes a
/// `ResumeRecord` if it matches an enabled `detect = true` rule and is not wrapped.
pub fn detect_foreground_process(
    pid: u32,
    pane: &PaneContext,
    rules: &[ResumeRule],
) -> Option<ResumeRecord> {
    if is_root() {
        return None;
    }
    let owner = inspect_owner(pid, pane).ok()?;
    if owner.wrapped {
        return None;
    }
    let rule = rules.iter().find(|r| {
        r.enabled
            && r.detect
            && !r.command.is_empty()
            && process_matches_command(
                &r.command[0],
                &owner.process_exe,
                owner.process_argv.first().map(String::as_str),
                owner.script_target.as_deref(),
            )
    })?;
    let start = launch_args_start(&owner.process_exe, &owner.process_argv);
    let raw_args = owner.process_argv.get(start..).unwrap_or(&[]);
    let argv = rule.synthesize_detected_argv(raw_args, false);
    if !validate_argv(&argv) {
        return None;
    }
    let env = capture_allowed_env(owner.pid, Some(rule));
    Some(ResumeRecord {
        pid: owner.pid,
        birth: owner.birth,
        reported_at: persist::now_secs(),
        argv,
        cwd: owner.process_cwd,
        cwd_from_report: false,
        first_process: owner.first_process,
        uid: owner.uid,
        process_name: owner.process_name,
        process_exe: owner.process_exe,
        process_argv: owner.process_argv,
        script_target: owner.script_target,
        ancestors: owner.ancestors,
        wrapped: owner.wrapped,
        exited_at_ms: None,
        order: 0,
        env,
        detected: true,
    })
}

impl ResumeRecord {
    /// The record as saved in `session.json`, with only what `rules` need of its launch to
    /// re-check trust on restore (see [`launch_evidence`]), flag values digested with `key`.
    pub fn to_saved(&self, rules: &[ResumeRule], key: &[u8; 32]) -> SavedProgramResume {
        let matched = matching_rule(&self.argv, self.detected, rules);
        let argv = sanitize_record_argv(&self.argv, self.detected, matched, false);
        let env = filter_record_env(&self.env, matched);
        SavedProgramResume {
            argv: argv.clone(),
            cwd: self.cwd.clone(),
            cwd_from_report: self.cwd_from_report,
            first_process: self.first_process,
            uid: self.uid,
            reported_at: self.reported_at,
            process_name: self.process_name.clone(),
            process_exe: self.process_exe.clone(),
            launch: Some({
                let mut launch = launch_evidence(
                    &self.process_exe,
                    &self.process_argv,
                    &argv,
                    rules,
                    key,
                );
                launch.script_target = launch.script.as_ref().and(self.script_target.clone());
                launch
            }),
            wrapped: self.wrapped,
            attempted: false,
            env,
            detected: self.detected,
        }
    }
}

/// Serializable state for an in-place daemon upgrade (`upgrade.rs`).
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ResumeHandoff {
    pub records: Vec<ResumeRecord>,
    /// `(pid, birth, last_accepted_time_secs)`.
    pub last_times: Vec<(u32, u64, u64)>,
    pub next_order: u64,
}

/// Per-pane OSC 7577 state held by the daemon.
#[derive(Clone, Debug, Default)]
pub struct ProgramResumeState {
    /// Per-pane secret token (`None` when running as root).
    token: Option<String>,
    pub(super) records: Vec<ResumeRecord>,
    /// `pid -> (birth, last_accepted_time_secs)` to block out-of-order replays within the window.
    pub(super) last_times: HashMap<u32, (u64, u64)>,
    next_order: u64,
    /// `(pid, birth)` of the record [`Self::chosen_for_save`] last picked (`None` when it
    /// picked none): a repeated report that changes the pick is still worth saving.
    pub(super) saved_winner: Option<(u32, u64)>,
    /// Last foreground `(pid, argv)` probed by the monitor, to avoid redundant `/proc` or `sysctl`
    /// inspections while the foreground process has not changed.
    last_fg_probe: Option<(u32, Vec<String>)>,
}

impl ProgramResumeState {
    pub fn with_token(token: Option<String>) -> Self {
        Self {
            token,
            records: Vec::new(),
            last_times: HashMap::new(),
            next_order: 1,
            saved_winner: None,
            last_fg_probe: None,
        }
    }

    pub fn token(&self) -> Option<&str> {
        self.token.as_deref()
    }

    pub fn handoff(&self) -> ResumeHandoff {
        ResumeHandoff {
            // The next image's monotonic clock starts over: an exit seen here gets a fresh grace
            // period there.
            records: self
                .records
                .iter()
                .cloned()
                .map(|r| ResumeRecord {
                    exited_at_ms: None,
                    ..r
                })
                .collect(),
            last_times: self
                .last_times
                .iter()
                .map(|(&pid, &(birth, t))| (pid, birth, t))
                .collect(),
            next_order: self.next_order,
        }
    }

    pub fn restore_handoff(&mut self, h: ResumeHandoff) {
        self.records = h.records;
        self.last_times = h
            .last_times
            .into_iter()
            .map(|(pid, birth, t)| (pid, (birth, t)))
            .collect();
        self.next_order = h.next_order.max(1);
    }

    /// Whether `(fg_pid, fg_argv)` should be inspected by foreground detection (`detect = true`).
    /// Skips if an OSC 7577 record already exists for `fg_pid` or if we already probed the same
    /// `(fg_pid, fg_argv)`.
    pub fn needs_foreground_probe(&self, fg_pid: u32, fg_argv: &[String]) -> bool {
        if self
            .records
            .iter()
            .any(|r| r.pid == fg_pid && !r.detected)
        {
            return false;
        }
        !self
            .last_fg_probe
            .as_ref()
            .is_some_and(|(p, a)| *p == fg_pid && a == fg_argv)
    }

    pub fn mark_foreground_probed(&mut self, fg_pid: u32, fg_argv: Vec<String>) {
        self.last_fg_probe = Some((fg_pid, fg_argv));
    }

    pub fn clear_foreground_probe(&mut self) {
        self.last_fg_probe = None;
    }

    /// Inserts or updates a foreground-detected record (`detected = true`), never overwriting an
    /// existing OSC 7577 record for the same `pid`.
    pub fn upsert_detected(
        &mut self,
        mut rec: ResumeRecord,
        foreground_pgrp: Option<u32>,
    ) -> bool {
        if self
            .records
            .iter()
            .any(|r| r.pid == rec.pid && !r.detected)
        {
            return false;
        }
        rec.detected = true;
        rec.order = self.next_order;
        self.next_order = self.next_order.saturating_add(1);
        self.accept(rec, foreground_pgrp)
    }

    /// Processes a raw OSC 7577 report for this pane. Returns `true` if the stored records
    /// changed in a way worth persisting (a repeated identical report returns `false`).
    pub fn handle_report(
        &mut self,
        body: &[u8],
        total_len: usize,
        pane: &PaneContext,
        rules: &[ResumeRule],
    ) -> bool {
        if is_root() {
            return false;
        }
        let Some(token) = self.token.as_deref() else {
            return false;
        };
        let now = persist::now_secs();
        let outcome = parse_report(body, total_len, token, now, |pid| {
            let &(stored_birth, last_t) = self.last_times.get(&pid)?;
            // If the PID was reused by a new process, its birth differs: do not carry over. An
            // owner that is gone (in its exit grace) keeps its time, so an older report queued
            // in the output cannot undo its newer one.
            let current_birth = procinfo::process_birth(pid);
            (current_birth.is_none() || current_birth == Some(stored_birth)).then_some(last_t)
        });
        match outcome {
            ParseOutcome::Ignore => false,
            ParseOutcome::Reject { pid, reason } => {
                log::debug!("OSC 7577 rejected (pid={pid:?}): {reason}");
                // Only a process in front may take its own record down.
                pid.is_some_and(|p| in_foreground(p, pane.foreground_pgrp) && self.remove_owner(p))
            }
            ParseOutcome::Accept(parsed) if !in_foreground(parsed.pid, pane.foreground_pgrp) => {
                log::debug!(
                    "OSC 7577 ignored: pid {} is not in the pane's foreground group",
                    parsed.pid
                );
                false
            }
            ParseOutcome::Accept(parsed) => match parsed.kind {
                ReportKind::Clear => {
                    // Remember the time for a live owner in this pane so replaying an earlier
                    // Set is ignored (nothing is kept for processes outside the pane).
                    match pane_member(parsed.pid, pane) {
                        Ok((birth, ..)) => self.record_time(parsed.pid, birth, parsed.time, now),
                        Err(reason) => {
                            log::debug!("OSC 7577 clear for pid {}: {reason}", parsed.pid);
                        }
                    }
                    self.remove_owner(parsed.pid)
                }
                ReportKind::Set { argv, cwd } => {
                    let owner = match inspect_owner(parsed.pid, pane) {
                        Ok(o) => o,
                        Err(reason) => {
                            log::debug!("OSC 7577 rejected pid {}: {reason}", parsed.pid);
                            return self.remove_owner(parsed.pid);
                        }
                    };
                    self.record_time(owner.pid, owner.birth, parsed.time, now);
                    let (resolved_cwd, cwd_from_report) = match cwd {
                        Some(dir) => (Some(dir), true),
                        None => (owner.process_cwd.clone(), false),
                    };
                    let matched = matching_rule(&argv, false, rules);
                    let sanitized_argv = sanitize_record_argv(&argv, false, matched, false);
                    let env = capture_allowed_env(owner.pid, matched);
                    let order = self.next_order;
                    self.next_order = self.next_order.saturating_add(1);
                    let rec = ResumeRecord {
                        pid: owner.pid,
                        birth: owner.birth,
                        reported_at: parsed.time,
                        argv: sanitized_argv,
                        cwd: resolved_cwd,
                        cwd_from_report,
                        first_process: owner.first_process,
                        uid: owner.uid,
                        process_name: owner.process_name,
                        process_exe: owner.process_exe,
                        process_argv: owner.process_argv,
                        script_target: owner.script_target,
                        ancestors: owner.ancestors,
                        wrapped: owner.wrapped,
                        exited_at_ms: None,
                        order,
                        env,
                        detected: false,
                    };
                    self.accept(rec, pane.foreground_pgrp)
                }
            },
        }
    }

    fn record_time(&mut self, pid: u32, birth: u64, report_time: u64, now_secs: u64) {
        self.last_times
            .retain(|_, &mut (_, t)| now_secs.abs_diff(t) <= TIME_WINDOW_SECS + 10);
        if self.last_times.len() >= MAX_LAST_TIMES
            && !self.last_times.contains_key(&pid)
            && let Some(oldest) = self
                .last_times
                .iter()
                .min_by_key(|(_, (_, t))| *t)
                .map(|(&p, _)| p)
        {
            self.last_times.remove(&oldest);
        }
        self.last_times.insert(pid, (birth, report_time));
    }

    pub(super) fn remove_owner(&mut self, pid: u32) -> bool {
        let before = self.records.len();
        self.records.retain(|r| r.pid != pid);
        self.records.len() != before
    }

    /// Stores an accepted report: `true` when it is worth saving, a new record or one that
    /// changes which record the pane's save would pick (an owner back in front repeating
    /// itself after a sibling's record was saved).
    fn accept(&mut self, rec: ResumeRecord, foreground_pgrp: Option<u32>) -> bool {
        self.accept_with(rec, foreground_pgrp, current_pgrp)
    }

    pub(super) fn accept_with(
        &mut self,
        rec: ResumeRecord,
        foreground_pgrp: Option<u32>,
        pgrp_of: impl Fn(&ResumeRecord) -> Option<u32>,
    ) -> bool {
        let changed = self.upsert(rec);
        changed || self.winner_unsaved(foreground_pgrp, pgrp_of)
    }

    /// Whether the record chosen now differs from the one the last save picked.
    fn winner_unsaved(
        &self,
        foreground_pgrp: Option<u32>,
        pgrp_of: impl Fn(&ResumeRecord) -> Option<u32>,
    ) -> bool {
        let now = self
            .chosen_with(foreground_pgrp, pgrp_of)
            .map(|r| (r.pid, r.birth));
        now != self.saved_winner
    }

    /// Stores `rec` as its owner's newest record. Returns `false` when it only repeats the
    /// newest record (its time and order move on, nothing worth saving changed).
    pub(super) fn upsert(&mut self, rec: ResumeRecord) -> bool {
        let repeat = self.records.last().is_some_and(|last| {
            last.exited_at_ms.is_none()
                && ResumeRecord {
                    reported_at: rec.reported_at,
                    order: rec.order,
                    ..last.clone()
                } == rec
        });
        self.records.retain(|r| r.pid != rec.pid);
        if self.records.len() >= MAX_RECORDS_PER_PANE {
            self.records.remove(0);
        }
        self.records.push(rec);
        !repeat
    }

    /// Checks owning process liveness, expiring records whose owners have been gone longer than
    /// `EXIT_GRACE_MS`. `now_ms` is [`monotonic_ms`]. Returns `true` if any record was removed.
    pub fn poll_liveness(&mut self, now_ms: u64) -> bool {
        self.poll_liveness_with(now_ms, procinfo::live_process_birth)
    }

    pub(super) fn poll_liveness_with(
        &mut self,
        now_ms: u64,
        mut birth_of: impl FnMut(u32) -> Option<u64>,
    ) -> bool {
        let before = self.records.len();
        self.records.retain_mut(|r| {
            let alive = birth_of(r.pid) == Some(r.birth);
            if alive {
                r.exited_at_ms = None;
                true
            } else {
                let first_gone = *r.exited_at_ms.get_or_insert(now_ms);
                now_ms.saturating_sub(first_gone) < EXIT_GRACE_MS
            }
        });
        self.records.len() != before
    }

    /// Selects the winning record for this pane:
    /// - Ancestors beat their descendants (spec SHOULD).
    /// - Among top-level records, one in the current foreground process group wins if present;
    ///   otherwise the most recently reported one wins.
    pub fn chosen(&self, foreground_pgrp: Option<u32>) -> Option<&ResumeRecord> {
        self.chosen_with(foreground_pgrp, current_pgrp)
    }

    pub(super) fn chosen_with(
        &self,
        foreground_pgrp: Option<u32>,
        pgrp_of: impl Fn(&ResumeRecord) -> Option<u32>,
    ) -> Option<&ResumeRecord> {
        if self.records.is_empty() {
            return None;
        }
        let pids: HashSet<u32> = self.records.iter().map(|r| r.pid).collect();
        // Exclude any record that has an ancestor also holding a record.
        let top: Vec<&ResumeRecord> = self
            .records
            .iter()
            .filter(|r| !r.ancestors.iter().any(|a| pids.contains(a)))
            .collect();
        let candidates = if top.is_empty() {
            self.records.iter().collect()
        } else {
            top
        };
        if let Some(fg) = foreground_pgrp
            && let Some(&r) = candidates
                .iter()
                .filter(|r| pgrp_of(r) == Some(fg))
                .max_by_key(|r| r.order)
        {
            return Some(r);
        }
        candidates.into_iter().max_by_key(|r| r.order)
    }

    /// Builds diagnostic info for `Request::ResumeRecords`.
    pub fn inspect(
        &self,
        foreground_pgrp: Option<u32>,
        mode: ResumeProgramsMode,
        rules: &[ResumeRule],
        detect_foreground: bool,
    ) -> Vec<ResumeRecordInfo> {
        let chosen_pid = self.chosen(foreground_pgrp).map(|r| r.pid);
        self.records
            .iter()
            .map(|r| {
                let matched = matching_rule(&r.argv, r.detected, rules);
                let argv_sanitized = sanitize_record_argv(&r.argv, r.detected, matched, false);
                let trust = evaluate_trust(
                    &TrustSubject {
                        argv: &argv_sanitized,
                        cwd: r.cwd.as_deref(),
                        process_exe: &r.process_exe,
                        launch: Launch::Live(&r.process_argv),
                        wrapped: r.wrapped,
                        detected: r.detected,
                    },
                    mode,
                    rules,
                    false,
                    detect_foreground,
                );
                let (trusted, rule, untrusted_reason) = match trust {
                    TrustVerdict::Trusted { rule, .. } => (true, rule, None),
                    TrustVerdict::Untrusted(reason) => (false, None, Some(reason.to_owned())),
                };
                let display_argv = if trusted {
                    sanitize_record_argv(&argv_sanitized, r.detected, matched, true)
                } else {
                    argv_sanitized
                };
                let env_keys = filter_record_env(&r.env, matched)
                    .into_iter()
                    .map(|(k, _)| k)
                    .collect();
                ResumeRecordInfo {
                    pid: r.pid,
                    process_name: r.process_name.clone(),
                    argv: display_argv,
                    cwd: r.cwd.clone(),
                    cwd_from_report: r.cwd_from_report,
                    first_process: r.first_process,
                    reported_at: r.reported_at,
                    chosen: chosen_pid == Some(r.pid),
                    trusted,
                    rule,
                    untrusted_reason,
                    detected: r.detected,
                    env_keys,
                }
            })
            .collect()
    }

    /// Returns the chosen record as a [`SavedProgramResume`] if currently trusted for persistence.
    pub fn chosen_for_save(
        &mut self,
        foreground_pgrp: Option<u32>,
        mode: ResumeProgramsMode,
        rules: &[ResumeRule],
        detect_foreground: bool,
    ) -> Option<SavedProgramResume> {
        self.saved_winner = self.chosen(foreground_pgrp).map(|r| (r.pid, r.birth));
        if mode == ResumeProgramsMode::Off || is_root() {
            return None;
        }
        let chosen = self.chosen(foreground_pgrp)?;
        let matched = matching_rule(&chosen.argv, chosen.detected, rules);
        let argv_sanitized = sanitize_record_argv(&chosen.argv, chosen.detected, matched, false);
        let trust = evaluate_trust(
            &TrustSubject {
                argv: &argv_sanitized,
                cwd: chosen.cwd.as_deref(),
                process_exe: &chosen.process_exe,
                launch: Launch::Live(&chosen.process_argv),
                wrapped: chosen.wrapped,
                detected: chosen.detected,
            },
            mode,
            rules,
            false,
            detect_foreground,
        );
        match trust {
            // Without the key, the evidence restore needs cannot be saved: nothing is.
            TrustVerdict::Trusted { .. } => Some(chosen.to_saved(rules, &evidence_key()?)),
            TrustVerdict::Untrusted(_) => None,
        }
    }
}

/// The current process group of a record's owner, if it is still the same process.
fn current_pgrp(r: &ResumeRecord) -> Option<u32> {
    let pgrp = unsafe { libc::getpgid(r.pid as libc::pid_t) };
    (pgrp > 0 && procinfo::process_birth(r.pid) == Some(r.birth)).then_some(pgrp as u32)
}
