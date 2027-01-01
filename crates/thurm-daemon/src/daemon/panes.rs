//! Pane lifecycle, PTY I/O loops, terminal event processing, paste, and title helpers.

use super::*;

/// `len` bytes read in parts, each with the foreground process group when it was read (from
/// its offset on), as `(start, end, group)`. Bytes before the first part have no group.
pub(super) fn read_groups(
    len: usize,
    groups: &[(usize, Option<u32>)],
) -> Vec<(usize, usize, Option<u32>)> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut group = None;
    for &(at, g) in groups {
        let at = at.min(len);
        if at > start {
            out.push((start, at, group));
        }
        start = start.max(at);
        group = g;
    }
    if len > start || out.is_empty() {
        out.push((start, len, group));
    }
    out
}

/// A shell without integration sends no prompt mark when a program it started ends (Ctrl+C),
/// so the terminal coming back to the shell (the pane's, or the one behind its PTY proxy) ends
/// what the program reported. Not for a program that is the pane's process itself, nor for
/// records the shell reported itself.
pub(super) fn shell_took_the_terminal_back(st: &PaneState) -> bool {
    let is_shell = |pgrp: Option<u32>| {
        pgrp.and_then(procinfo::process_info)
            .is_some_and(|p| procinfo::is_shell(&p.name))
    };
    let shell = st.pty.foreground_pgrp();
    st.programs_pgrp.is_some()
        && st.programs_pgrp != st.info.pid
        && st.programs_pgrp != shell
        && st.pty.terminal_pgrp() == st.info.pid
        && is_shell(shell)
        && is_shell(st.info.pid)
}

/// Whether the pane command `cmd` starts the same program with the same arguments as `program`
/// `args` (the configured shell): the same file, whether named by path or looked up on `PATH`,
/// by the same name (a shell reads its name: `sh` linked to Bash runs Bash as a POSIX shell).
pub(super) fn same_invocation(cmd: &[String], program: &str, args: &[String]) -> bool {
    let name = |prog: &str| Path::new(prog).file_name().map(|n| n.to_owned());
    let resolve = |prog: &str| -> Option<std::path::PathBuf> {
        let found = if prog.contains('/') {
            std::path::PathBuf::from(prog)
        } else {
            let path = std::env::var_os("PATH")?;
            std::env::split_paths(&path)
                .filter(|d| d.is_absolute())
                .map(|d| d.join(prog))
                .find(|c| c.is_file())?
        };
        std::fs::canonicalize(found).ok()
    };
    match cmd.split_first() {
        Some((first, rest)) => {
            rest == args
                && name(first).is_some()
                && name(first) == name(program)
                && resolve(first).is_some_and(|a| resolve(program) == Some(a))
        }
        None => false,
    }
}

/// How `create_pane_with_resume_and_uid` initializes `PaneState::uid`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum PaneUidInit {
    /// Mint a fresh 128-bit CSPRNG identity (normal pane creation).
    MintFresh,
    /// Reuse a validated, already-persisted identity.
    Preserve(String),
    /// Hold a freshly migrated identity privately until a subsequent `Store::save` succeeds.
    Pending(String),
    /// Restore without advertising a pane identity (e.g. entropy unavailable during migration).
    Omit,
}

impl Daemon {
    // -----------------------------------------------------------------------------------------

    /// The command forking the agent session in pane `src`, and that pane's directory.
    pub(super) fn fork_command(
        &self,
        src: PaneId,
    ) -> anyhow::Result<(Vec<String>, Option<String>)> {
        let pane = self
            .pane(src)
            .ok_or_else(|| anyhow::anyhow!("no such pane: {src}"))?;
        let (agent, cwd) = {
            let st = pane.state.lock();
            (st.info.agent.clone(), st.info.cwd.clone())
        };
        let agent = agent.ok_or_else(|| anyhow::anyhow!("no agent is running in pane {src}"))?;
        let session = agent.session_id.clone().ok_or_else(|| {
            anyhow::anyhow!(
                "{} hasn't reported its session id; install the hooks with `thurm hooks install`",
                agent.name
            )
        })?;
        let template = self
            .agent_defs
            .read()
            .iter()
            .find(|d| d.kind == agent.kind)
            .and_then(|d| d.fork_session.clone())
            .ok_or_else(|| anyhow::anyhow!("{} can't fork sessions", agent.name))?;
        let cmd = template
            .iter()
            .map(|a| a.replace("{session}", &session))
            .collect();
        Ok((cmd, cwd))
    }

    pub(super) fn resolve_command(&self, req: &CreatePane) -> Option<Vec<String>> {
        if let Some(name) = &req.agent_preset {
            let cfg = self.config.read();
            if let Some(p) = cfg.agent_presets().into_iter().find(|p| &p.name == name) {
                return Some(p.command);
            }
            if let Some(d) = cfg
                .agent_defs()
                .into_iter()
                .find(|d| &d.kind == name || &d.name == name)
            {
                return d.launch;
            }
        }
        req.command.clone()
    }

    /// Create a pane. `restore` carries the id when restoring a session.
    pub fn create_pane(
        self: &Arc<Self>,
        req: CreatePane,
        restore: Option<PaneId>,
    ) -> anyhow::Result<PaneId> {
        self.create_pane_with_resume_and_uid(
            req,
            restore,
            PaneUidInit::MintFresh,
            RestoreLaunch::Normal,
        )
    }

    pub(super) fn create_pane_with_resume(
        self: &Arc<Self>,
        req: CreatePane,
        restore: Option<PaneId>,
        resume_launch: RestoreLaunch<'_>,
    ) -> anyhow::Result<PaneId> {
        self.create_pane_with_resume_and_uid(req, restore, PaneUidInit::MintFresh, resume_launch)
    }

    pub(super) fn create_pane_with_resume_and_uid(
        self: &Arc<Self>,
        req: CreatePane,
        restore: Option<PaneId>,
        uid_init: PaneUidInit,
        resume_launch: RestoreLaunch<'_>,
    ) -> anyhow::Result<PaneId> {
        let id = match restore {
            Some(id) => {
                self.next_pane.fetch_max(id + 1, Ordering::Relaxed);
                id
            }
            None => self.next_pane.fetch_add(1, Ordering::Relaxed),
        };
        let mut req = req;
        if let Some(src) = req.fork_from {
            let (cmd, cwd) = self.fork_command(src)?;
            req.command = Some(cmd);
            req.agent_preset = None;
            if req.cwd.is_none() {
                req.cwd = cwd;
            }
        }
        let mut command = self.resolve_command(&req);
        let cwd = req.cwd.clone().or_else(|| {
            let from = self.pane(req.inherit_cwd_from?)?;
            let st = from.state.lock();
            st.info.cwd.clone()
        });
        let size = sanitize_size(req.size);
        let cfg = self.config.read().clone();
        if restore.is_none() && cfg.agents.install_hooks {
            ensure_hooks(command.as_deref());
        }
        let token = shell_token()?;
        let (uid, pending_uid) = match uid_init {
            PaneUidInit::MintFresh => (Some(generate_pane_uid()?), None),
            PaneUidInit::Preserve(u) if thurm_proto::is_valid_pane_uid(&u) => (Some(u), None),
            PaneUidInit::Preserve(_) => (Some(generate_pane_uid()?), None),
            PaneUidInit::Pending(u) if thurm_proto::is_valid_pane_uid(&u) => (None, Some(u)),
            PaneUidInit::Pending(_) | PaneUidInit::Omit => (None, None),
        };
        let resume_token = (!program_resume::is_root())
            .then(program_resume::generate_token)
            .transpose()?;
        let (
            spawn_command,
            resume_hook,
            title_override,
            launcher,
            direct_launcher_agent,
            direct_launcher_full_access,
        ) = match resume_launch {
            RestoreLaunch::Normal => (command.clone(), None, None, None, None, false),
            RestoreLaunch::Hook { exec, ticket } => {
                (None, Some((exec, ticket)), None, None, None, false)
            }
            RestoreLaunch::FirstProcess {
                exec,
                ticket,
                title,
                shell,
            } => (
                Some(
                    vec![
                        exec.display().to_string(),
                        "--exec-resume".into(),
                        ticket.to_owned(),
                        "--or-shell".into(),
                    ]
                    .into_iter()
                    .chain(shell.iter().cloned())
                    .collect(),
                ),
                None,
                Some(title),
                None,
                None,
                false,
            ),
            RestoreLaunch::DirectCommand {
                client,
                builtin_codex,
                title,
                provider_kind,
                full_access,
            } => (
                command.clone(),
                None,
                Some(title),
                Some((client, builtin_codex)),
                Some(provider_kind),
                full_access,
            ),
        };
        let opts = if let Some((_, builtin_codex)) = launcher {
            let cmd = spawn_command
                .filter(|c| !c.is_empty())
                .ok_or_else(|| anyhow::anyhow!("direct command launch requires a program"))?;
            let mut parts = cmd.into_iter();
            let program = parts
                .next()
                .ok_or_else(|| anyhow::anyhow!("direct command launch requires a program"))?;
            let args: Vec<String> = parts.collect();
            let pane_launch = shell::PaneLaunch {
                id,
                command: None,
                cwd: cwd.clone(),
                extra_env: req.env.clone(),
                size,
                config: &cfg,
                socket: &self.socket,
                integration_dir: self.integration_dir.as_deref(),
                token: &token,
                resume_token: resume_token.as_deref(),
                resume_hook,
            };
            let mut opts = shell::direct_spawn_options(pane_launch, program, args)
                .map_err(|e| anyhow::anyhow!(e))?;
            if builtin_codex
                && let Some(path) = opts.native_path.as_deref()
                && launcher::codex_supports_no_daemon(Path::new(&opts.program), path)
            {
                opts.args.insert(0, "--no-daemon".into());
                if let Some(command) = &mut command {
                    command.insert(1, "--no-daemon".into());
                }
            }
            opts
        } else {
            shell::spawn_options(shell::PaneLaunch {
                id,
                command: spawn_command,
                cwd: cwd.clone(),
                extra_env: req.env.clone(),
                size,
                config: &cfg,
                socket: &self.socket,
                integration_dir: self.integration_dir.as_deref(),
                token: &token,
                resume_token: resume_token.as_deref(),
                resume_hook,
            })
        };
        let mut term = Terminal::new(size, self.engine.read().clone());
        term.set_shell_token(Some(token));
        let restored = restore.is_some();
        if restored {
            term.print(&format!(
                "\r\n\x1b[2m── session restored · {} ──\x1b[0m\r\n",
                cwd.as_deref().unwrap_or("~")
            ));
        }
        // Wait for the client before pinning policy. Only the publication guard
        // survives spawn, so shutdown never waits for a probe or a busy client.
        let mut publication = None;
        let pty = if let Some((client, _)) = launcher {
            #[cfg(test)]
            if let Some(hook) = self.test_before_launch_exit.lock().clone() {
                hook(id);
            }
            let _exit = client.exit.lock();
            if client.disconnected_for_launch() || client.is_share_or_pending() {
                anyhow::bail!("agent launch cancelled");
            }
            let policy = direct_launcher_full_access.then(|| self.config.read());
            if let Some(current) = &policy
                && !self.full_access_allowed_for_client(current, client)
            {
                anyhow::bail!("full access is no longer allowed");
            }
            publication = self.launch_publication.try_read();
            if publication.is_none() || self.launches_closed() {
                anyhow::bail!("agent launch cancelled during shutdown");
            }
            Pty::spawn(opts)?
        } else {
            Pty::spawn(opts)?
        };
        let pid = pty.pid();
        let info = PaneInfo {
            id,
            title: title_override
                .or_else(|| command.as_ref().and_then(|c| c.first().cloned()))
                .unwrap_or_else(|| "shell".into()),
            cwd: cwd.clone(),
            pid: Some(pid),
            alive: true,
            size,
            restored,
            ..Default::default()
        };
        let resolved_shell = command
            .as_ref()
            .and_then(|c| c.first().cloned())
            .or_else(|| Some(shell::interactive_shell(&cfg).0));
        #[cfg(test)]
        if launcher.is_some()
            && let Some(hook) = self.test_before_launch_publish.lock().clone()
        {
            hook(id);
        }
        self.install_pane(
            InstallPane {
                term,
                pty,
                info,
                uid,
                pending_uid,
                command,
                direct_launcher: launcher.is_some(),
                direct_launcher_agent,
                direct_launcher_full_access,
                shell: resolved_shell,
                hold: req.hold,
                osc_cwd: None,
                shell_integration_seen: false,
                carry: Vec::new(),
                forwarded_carry: Vec::new(),
                programs_pgrp: None,
                program_root_pgrp: None,
                resume: ProgramResumeState::with_token(resume_token),
                pending_input: None,
                pending_waits: 0,
                typed: false,
            },
            true,
        )?;
        drop(publication);
        log::info!("pane {id} created (pid {pid})");
        if restore.is_none()
            && let Some(p) = self.pane(id)
        {
            let (info, out) = {
                let mut st = p.state.lock();
                (st.info.clone(), Outgoing::pane_info(&mut st))
            };
            self.emit("pane_created", Some(&info), serde_json::json!({}));
            self.broadcast_outgoing(out, true);
        }
        Ok(id)
    }

    /// Registers a pane around its terminal and PTY and starts its threads (the reader only
    /// when `read` is set: an exited pane has nothing left to read).
    pub(super) fn install_pane(self: &Arc<Self>, p: InstallPane, read: bool) -> anyhow::Result<()> {
        let id = p.info.id;
        let direct_launcher = p.direct_launcher;
        let reader = p.pty.reader()?;
        let writer = p.pty.writer()?;
        pty::set_nonblocking(&writer)?;
        let pty_writer = writer.try_clone()?;
        let pty_outbox = Arc::new(PtyOutbox {
            mu: Mutex::new(PtyOutboxInner {
                user_typed: p.typed,
                ..PtyOutboxInner::default()
            }),
            cv: Condvar::new(),
        });
        let attachment_owner = Arc::new(AtomicU64::new(0));
        let size_owner = Arc::new(AtomicU64::new(0));
        let suspended_flag = Arc::new(AtomicBool::new(false));
        let typed_init = p.typed;
        let initial_size = p.info.size;
        let mut agent = AgentTracker::with_titles(self.config.read().agents.session_titles);
        agent.program_root_pgrp = p.program_root_pgrp;
        let pane = Arc::new(Pane {
            id,
            agent_stream: Mutex::new(None),
            wake_lock: Mutex::new(()),
            transcript_poll_queued: AtomicBool::new(false),
            agent_stream_queued: AtomicBool::new(false),
            agent_stream_dirty: AtomicBool::new(false),
            agent_stream_deferred: AtomicBool::new(false),
            last_agent_stream_wake_ms: AtomicU64::new(0),
            watch_lifecycle: Arc::new(crate::transcript_watch::WatchLifecycle::new()),
            lens_epoch: AtomicU64::new(0),
            lens_closed: AtomicBool::new(false),
            lens_quarantined: AtomicBool::new(false),
            pty_writer,
            pty_nonblocking: true,
            pty_outbox: pty_outbox.clone(),
            attachment_owner: attachment_owner.clone(),
            size_owner: size_owner.clone(),
            typed_flag: AtomicBool::new(typed_init),
            suspended_flag: suspended_flag.clone(),
            pending_meta: Mutex::new(None),
            meta_flush_queued: AtomicBool::new(false),
            pipe: Arc::new(ReadAhead::default()),
            clip_spool: Mutex::new(clip::ClipboardSpool::new(Arc::clone(&self.spool_bytes))),
            state: Mutex::new(PaneState {
                shell_title: raw_term_title(&p.term),
                last_broadcast_shell_title: None,
                term: p.term,
                pty: p.pty,
                info: p.info,
                uid: p.uid,
                pending_uid: p.pending_uid,
                command: p.command,
                direct_launcher: p.direct_launcher,
                direct_launcher_agent: p.direct_launcher_agent,
                direct_launcher_full_access: p.direct_launcher_full_access,
                shell: p.shell,
                pending_osc52_read: None,
                hold: p.hold,
                closed: false,
                quarantined: false,
                restoring: false,
                quarantine_gen: 0,
                subscribers: HashMap::new(),
                agent_subscribers: HashMap::new(),
                pending_agent_subscribes: 0,
                terminal_attachment: None,
                attachment_owner_atomic: attachment_owner,
                wanted: HashMap::new(),
                size_owner: None,
                size_owner_atomic: size_owner,
                size_held_by: None,
                size_claimed_by: None,
                size_requested_by: Vec::new(),
                agent,
                osc_cwd: p.osc_cwd,
                command_started: None,
                command_line: None,
                last_lens_block_id: None,
                carry: p.carry,
                forwarded_carry: p.forwarded_carry,
                pending_input: p.pending_input,
                pending_waits: p.pending_waits,
                typed: p.typed,
                shell_integration_seen: p.shell_integration_seen,
                git_probe: None,
                git_pending: false,
                osc_progress: None,
                program_alerts: Vec::new(),
                program_name: None,
                program_command: None,
                command_check: None,
                programs_pgrp: p.programs_pgrp,
                output_pgrp: None,
                resume: p.resume,
                compress_activity: 0,
                compress_done: false,
                next_attach_gen: 0,
                ring: OutputRing::new(),
                replay: crate::replay::ReplayRing::new(initial_size),
                last_activity: Instant::now(),
                suspend_epoch: 0,
                suspend: suspend::SuspendState::Active,
                suspended_flag,
                suspend_failures: 0,
                suspend_retry_after: None,
                persisted_scrollback: None,
                nvim_owner: None,
            }),
        });
        {
            let mut panes = self.panes.lock();
            // A timed-out publisher either precedes the snapshot's map read or
            // drops its unpublished PTY here. Never insert after that read.
            if direct_launcher && self.launch_drain_timed_out.load(Ordering::Acquire) {
                anyhow::bail!("agent launch exceeded shutdown deadline");
            }
            panes.insert(id, pane.clone());
        }
        self.session_dirty.store(true, Ordering::Relaxed);
        self.ports.poke();

        spawn_writer(id, writer, pty_outbox);
        if read {
            let daemon = self.clone();
            std::thread::Builder::new()
                .name(format!("pane-{id}-reader"))
                .spawn(move || daemon.reader_loop(pane, reader))?;
        }
        Ok(())
    }

    /// Reads the PTY as fast as it delivers, into the read-ahead; parsing happens on a
    /// second thread, so the program never waits for the parser.
    pub(super) fn reader_loop(self: Arc<Self>, pane: Arc<Pane>, mut reader: File) {
        interactive_qos();
        self.readers.enter();
        struct Leave<'a>(&'a ReaderGate);
        impl Drop for Leave<'_> {
            fn drop(&mut self) {
                self.0.leave();
            }
        }
        let _leave = Leave(&self.readers);
        let pipe = pane.pipe.clone();
        let parser = {
            let (daemon, pane, pipe) = (self.clone(), pane.clone(), pipe.clone());
            std::thread::Builder::new()
                .name(format!("pane-{}-parser", pane.id))
                .spawn(move || daemon.parser_loop(pane, pipe))
        };
        if let Err(e) = parser {
            log::warn!("pane {}: cannot start parser: {e}", pane.id);
            return self.pane_exited(&pane);
        }
        if let Err(e) = pty::set_nonblocking(&reader) {
            log::warn!("pane {}: PTY stays blocking: {e}", pane.id);
        }
        const PGRP_THROTTLE: Duration = Duration::from_millis(50);
        let mut buf = vec![0u8; 64 * 1024];
        let mut last_read = Instant::now();
        let mut reports = ReportScan::new(ReportScan::STATUS);
        let mut resumes = ReportScan::new(ReportScan::RESUME);
        let mut notices = [
            ReportScan::new(b"]9;"),
            ReportScan::new(b"]99;"),
            ReportScan::new(b"]777;"),
        ];
        let mut cached_group: Option<u32> = None;
        let mut last_pgrp_at = Instant::now() - PGRP_THROTTLE;
        let mut resolve_group = |reader: &File, chunk: &[u8], quiet: bool| -> (Option<u32>, bool) {
            // A standalone notification needs the same fresh inner group as
            // a report. Advance all scanners even when one marker matched.
            let mut has_report = reports.read(chunk) | resumes.read(chunk);
            // Skip the extra scans for ordinary output unless a marker,
            // payload or ST terminator spans this read boundary.
            if memchr::memchr(b']', chunk).is_some()
                || notices
                    .iter()
                    .any(|n| n.open || n.esc_pending || n.tail.contains(&b']'))
            {
                for notice in &mut notices {
                    has_report |= notice.read(chunk);
                }
            }
            let group = if has_report || quiet || last_pgrp_at.elapsed() >= PGRP_THROTTLE {
                let mut g = pty::foreground_of(reader);
                cached_group = g;
                last_pgrp_at = Instant::now();
                if has_report {
                    g = g.map(procinfo::behind_proxy);
                }
                g
            } else {
                cached_group
            };
            (group, has_report)
        };
        loop {
            self.readers.park_if_paused();
            let n = match pty::read_pty(&mut reader, &mut buf, self.readers.wake_fd()) {
                // Woken by the gate: park.
                Ok(None) => continue,
                Ok(Some(0)) => break,
                Ok(Some(n)) => n,
                Err(e) => {
                    log::warn!("pane {} read error: {e}", pane.id);
                    break;
                }
            };
            let quiet = last_read.elapsed() >= QUIET;
            let (group, mut saw_report) = resolve_group(&reader, &buf[..n], quiet);
            last_read = Instant::now();
            {
                let st = pipe.state.lock();
                if quiet && st.data.is_empty() && !st.parsing {
                    // Output after a pause (an echo, a prompt): parse it right here rather than
                    // waking the parser, which is idle and has nothing queued. Nothing else can be
                    // appended meanwhile, so the order holds.
                    drop(st);
                    self.parse_guarded(&pane, &buf[..n], &[(0, group)]);
                    continue;
                }
            }

            // Active burst: coalesce small non-blocking PTY chunks (at least COALESCE_MIN within
            // COALESCE_WINDOW) so downstream deflation and frame batching see full reads.
            let mut filled = n;
            let mut chunk_groups = vec![(0usize, group)];
            let mut hit_eof = false;
            let deadline = Instant::now() + COALESCE_WINDOW;
            while filled < buf.len() {
                use std::io::Read;
                match reader.read(&mut buf[filled..]) {
                    Ok(0) => {
                        hit_eof = true;
                        break;
                    }
                    Ok(m) => {
                        let (g, has_report) =
                            resolve_group(&reader, &buf[filled..filled + m], false);
                        saw_report |= has_report;
                        if chunk_groups.last().is_none_or(|&(_, prev)| prev != g) {
                            chunk_groups.push((filled, g));
                        }
                        filled += m;
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(e) if e.raw_os_error() == Some(libc::EIO) => {
                        hit_eof = true;
                        break;
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        // A synchronized redraw is complete at DECRST 2026. Forward it without
                        // waiting for another PTY write.
                        if filled >= COALESCE_MIN
                            || saw_report
                            || buf[..filled].ends_with(b"\x1b[?2026l")
                        {
                            break;
                        }
                        let remaining = deadline.saturating_duration_since(Instant::now());
                        if remaining.is_zero() {
                            break;
                        }
                        let ms = remaining.as_millis().clamp(1, 1) as libc::c_int;
                        match pty::wait_readable_or_wake_timeout(
                            &reader,
                            self.readers.wake_fd(),
                            ms,
                        ) {
                            Ok(pty::PollReady::Readable) => continue,
                            Ok(pty::PollReady::Wake | pty::PollReady::Timeout) | Err(_) => break,
                        }
                    }
                    Err(e) => {
                        log::warn!("pane {} read error: {e}", pane.id);
                        hit_eof = true;
                        break;
                    }
                }
            }
            last_read = Instant::now();

            let mut st = pipe.state.lock();
            if pipe.should_park_for_len(st.data.len()) {
                st.parked = true;
                pipe.parked.store(true, Ordering::Release);
                while st.parked {
                    pipe.room.wait(&mut st);
                }
            }
            // A burst outgrew the small buffer: go straight to the full size in one allocation
            // (doubling would leave a trail of freed blocks the allocator keeps; one big block
            // is its own mapping, returned to the system when freed).
            if st.data.len() + filled > st.data.capacity() && st.data.capacity() >= KEEP_BUFFER {
                let len = st.data.len();
                st.data
                    .reserve_exact((READ_AHEAD + buf.len()).saturating_sub(len));
            }
            let base = st.data.len();
            for (off, g) in chunk_groups {
                if st.groups.last().is_none_or(|&(_, prev)| prev != g) {
                    st.groups.push((base + off, g));
                }
            }
            st.data.extend_from_slice(&buf[..filled]);
            pipe.ready.notify_one();
            if hit_eof {
                break;
            }
        }
        pipe.state.lock().eof = true;
        pipe.ready.notify_one();
    }

    /// Parses what the reader collected, a batch at a time.
    pub(super) fn parser_loop(self: Arc<Self>, pane: Arc<Pane>, pipe: Arc<ReadAhead>) {
        interactive_qos();
        const IDLE_BUFFER_RECLAIM: Duration = Duration::from_millis(50);
        let mut batch = Vec::new();
        let mut groups = Vec::new();
        loop {
            {
                let mut st = pipe.state.lock();
                st.parsing = false;
                pipe.maybe_unpark_locked(&mut st, 0);
                if st.data.is_empty() && !st.eof {
                    if batch.capacity() > KEEP_BUFFER || st.data.capacity() > KEEP_BUFFER {
                        let _ = pipe.ready.wait_for(&mut st, IDLE_BUFFER_RECLAIM);
                        if st.data.is_empty() && !st.eof {
                            let old_batch = std::mem::take(&mut batch);
                            let old_data = (st.data.capacity() > KEEP_BUFFER)
                                .then(|| std::mem::take(&mut st.data));
                            drop(st);
                            drop((old_batch, old_data));
                            st = pipe.state.lock();
                        }
                    }
                    while st.data.is_empty() && !st.eof {
                        pipe.ready.wait(&mut st);
                    }
                }
                if st.data.is_empty() {
                    break;
                }
                // Swap buffers: the reader keeps appending into the (emptied) previous batch.
                std::mem::swap(&mut st.data, &mut batch);
                std::mem::swap(&mut st.groups, &mut groups);
                st.parsing = true;
                pipe.in_flight.store(batch.len(), Ordering::Release);
                pipe.maybe_unpark_locked(&mut st, batch.len());
            }
            self.parse_guarded(&pane, &batch, &groups);
            pipe.in_flight.store(0, Ordering::Release);
            batch.clear();
            groups.clear();
        }
        self.pane_exited(&pane);
    }

    /// [`Daemon::parse_output`], surviving a panic in the terminal code: the pane goes on with
    /// the next output instead of freezing with a dead parser thread.
    pub(super) fn parse_guarded(
        self: &Arc<Self>,
        pane: &Arc<Pane>,
        bytes: &[u8],
        groups: &[(usize, Option<u32>)],
    ) {
        let parsed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            for (start, end, group) in read_groups(bytes.len(), groups) {
                self.parse_output(pane, &bytes[start..end], group);
            }
        }));
        if parsed.is_err() {
            log::error!(
                "pane {}: the terminal panicked on {} bytes of output",
                pane.id,
                bytes.len()
            );
        }
    }

    /// Minimum interval between PTY-output-triggered agent stream delta wakes for one pane.
    pub(super) const AGENT_STREAM_PTY_WAKE_MS: u64 = 40;

    /// Pure 40 ms coalescing decision for a PTY chunk arriving at `now_ms` after `prev_ms`.
    pub(super) fn pty_wake_decision(prev_ms: u64, now_ms: u64) -> PtyWakeDecision {
        if prev_ms == 0 {
            return PtyWakeDecision::Immediate;
        }
        let elapsed = now_ms.saturating_sub(prev_ms);
        if elapsed >= Self::AGENT_STREAM_PTY_WAKE_MS {
            PtyWakeDecision::Immediate
        } else {
            PtyWakeDecision::DeferMs(Self::AGENT_STREAM_PTY_WAKE_MS - elapsed)
        }
    }

    /// Coalesced PTY-output wake: fires immediately when at least 40 ms elapsed since the last
    /// wake, or schedules one trailing wake at the end of the 40 ms window so the tail of a PTY
    /// burst is never delayed until the 500 ms monitor tick.
    pub(super) fn maybe_wake_agent_stream_from_pty(self: &Arc<Self>, pane: &Arc<Pane>) -> bool {
        let now_ms = self.monotonic_ms_nonzero();
        let mut prev = pane.last_agent_stream_wake_ms.load(Ordering::Relaxed);
        loop {
            match Self::pty_wake_decision(prev, now_ms) {
                PtyWakeDecision::DeferMs(wait_ms) => {
                    if let Some(fire_at) =
                        Instant::now().checked_add(Duration::from_millis(wait_ms))
                    {
                        self.pty_wake_scheduler.schedule_trailing(pane.id, fire_at);
                    }
                    return false;
                }
                PtyWakeDecision::Immediate => {
                    match pane.last_agent_stream_wake_ms.compare_exchange_weak(
                        prev,
                        now_ms,
                        Ordering::AcqRel,
                        Ordering::Relaxed,
                    ) {
                        Ok(_) => {
                            self.pty_wake_scheduler.cancel(pane.id);
                            self.schedule_agent_stream_delta(pane);
                            return true;
                        }
                        Err(actual) => prev = actual,
                    }
                }
            }
        }
    }

    /// Invoked by [`PtyWakeScheduler`] at the end of a coalesced 40 ms window for `pane_id`.
    pub(super) fn on_trailing_pty_wake(self: &Arc<Self>, pane_id: PaneId) {
        if self.shutting_down.load(Ordering::Acquire) || self.shutdown.load(Ordering::Acquire) {
            return;
        }
        let Some(pane) = self.pane(pane_id) else {
            return;
        };
        let has_subs = {
            let st = pane.state.lock();
            !st.is_hidden() && st.info.alive && !st.agent_subscribers.is_empty()
        };
        if !has_subs {
            return;
        }
        pane.last_agent_stream_wake_ms
            .store(self.monotonic_ms_nonzero(), Ordering::Release);
        self.schedule_agent_stream_delta(&pane);
    }

    /// Feeds PTY output to the pane's terminal and forwards it to subscribers, a slice per
    /// lock so that requests for the pane are not held up by a long batch.
    /// `group` is the foreground process group when `bytes` were read.
    pub(super) fn parse_output(self: &Arc<Self>, pane: &Arc<Pane>, bytes: &[u8], group: Option<u32>) {
        for slice in bytes.chunks(PARSE_SLICE) {
            if pane.suspended_flag.load(Ordering::Acquire) {
                let wake_kitty = {
                    let st = pane.state.lock();
                    matches!(st.suspend, suspend::SuspendState::Suspended(_))
                        && st.term.may_receive_kitty_apc(slice)
                };
                if wake_kitty {
                    self.wake_pane(pane);
                }
            }
            let (
                events,
                pending_attach,
                quiet,
                has_agent_subs,
                stale_seal,
                stale_persist,
                wake_kitty_after,
                snap_lens_epoch,
            ) = {
                let mut st = pane.state.lock();
                if !slice.is_empty() {
                    st.note_activity();
                }
                st.output_pgrp = group;
                let quiet = st.is_hidden();
                let lens_enabled = !quiet && self.config.read().terminal.command_lenses;
                st.term.set_lens_capture_enabled(lens_enabled);
                // Forwarded even without subscribers: one may attach inside a sequence.
                let data = st.term.advance_forward(slice);
                let (stale_seal, stale_persist, cleared_surviving_blocks) =
                    if st.term.take_scrollback_cleared() {
                        pane.lens_epoch.fetch_add(1, Ordering::Release);
                        let surviving = st.term.command_block_ids();
                        // Serialize invalidation and clear notice ordering under pane.state
                        // (`pane.state -> lenses_notice_lock -> lenses`); file removal stays outside.
                        self.retain_pane_lenses(pane.id, &surviving);
                        (
                            st.take_suspended_file(),
                            st.take_persisted_scrollback(),
                            Some(surviving),
                        )
                    } else {
                        (None, None, None)
                    };
                let wake_kitty_after = matches!(st.suspend, suspend::SuspendState::Suspended(_))
                    && st.term.has_kitty_graphics();
                update_carry(&mut st.forwarded_carry, &data);
                if !data.is_empty() {
                    st.ring.push_output(&data);
                }
                let password_mode = st.info.password_input || st.pty.password_mode();
                st.replay.push_output(&data, password_mode);
                let pending_attach = if !quiet && !st.subscribers.is_empty() {
                    self.forward_output(pane, &mut st, data)
                } else {
                    None
                };
                let has_agent_subs = !quiet && !slice.is_empty() && !st.agent_subscribers.is_empty();
                update_carry(&mut st.carry, slice);
                self.flush_pending_meta(pane, &mut st);
                let snap_lens_epoch = pane.lens_epoch.load(Ordering::Acquire);
                let (mut events, writes) = st.term.drain_events_with_root_writes();
                if let Some(ref surviving) = cleared_surviving_blocks {
                    events.retain(|ev| match ev {
                        TermEvent::CommandLensReady(snap) => surviving.contains(&snap.block_id),
                        _ => true,
                    });
                }
                (
                    (events, writes),
                    pending_attach,
                    quiet,
                    has_agent_subs,
                    stale_seal,
                    stale_persist,
                    wake_kitty_after,
                    snap_lens_epoch,
                )
            };
            if stale_seal.is_some() {
                self.remove_sealed_file(stale_seal);
            }
            if stale_persist.is_some() {
                self.remove_persistent_sealed_file(stale_persist);
                self.session_dirty.store(true, Ordering::Relaxed);
            }
            if wake_kitty_after {
                self.wake_pane(pane);
            }
            if let Some(pending) = pending_attach {
                pending.commit();
            }
            pane.pipe.finish_slice(slice.len());
            if has_agent_subs {
                self.maybe_wake_agent_stream_from_pty(pane);
            }
            if !slice.is_empty() && !quiet {
                self.state_notify.notify();
            }
            self.handle_term_events(pane, events, snap_lens_epoch);
        }
    }

    /// Sends PTY output to the pane's subscribers, in stream order (called with the pane
    /// locked). A client that falls behind is re-attached with fresh state once it caught up,
    /// rather than getting a stream with holes; subscribers currently attaching off-lock buffer
    /// output chunks in `pending` until serialization finishes.
    pub(super) fn forward_output(
        &self,
        pane: &Arc<Pane>,
        st: &mut PaneState,
        data: Vec<u8>,
    ) -> Option<PendingAttach> {
        let mut output_targets = Vec::new();
        let mut recover_targets = Vec::new();
        {
            let clients = self.clients.lock();
            for (cid, sub) in st.subscribers.iter_mut() {
                let Some(c) = clients.get(cid) else { continue };
                match &mut sub.state {
                    SubState::Active => {
                        if c.backlogged() {
                            log::warn!("client {cid} fell behind on pane {}; re-syncing", pane.id);
                            sub.state = SubState::Resync;
                        } else if !data.is_empty() {
                            output_targets.push(c.clone());
                        }
                    }
                    SubState::Resync => {
                        if c.caught_up() {
                            recover_targets.push((c.clone(), false));
                        }
                    }
                    SubState::Attaching {
                        pending,
                        pending_bytes,
                        ..
                    } => {
                        if !data.is_empty() {
                            if pending.len() < OUTPUT_BACKLOG
                                && pending_bytes.saturating_add(data.len()) <= OUTPUT_BACKLOG_BYTES
                            {
                                *pending_bytes += data.len();
                                pending.push_back(data.clone());
                            } else {
                                log::warn!(
                                    "client {cid} fell behind while attaching on pane {}; re-syncing",
                                    pane.id
                                );
                                sub.state = SubState::Resync;
                            }
                        }
                    }
                }
            }
        }
        let pending_attach = st.prepare_attach(pane, recover_targets);
        let last_output = output_targets.len().saturating_sub(1);
        let mut data = Some(data);
        for (i, c) in output_targets.into_iter().enumerate() {
            let chunk = if i == last_output {
                data.take().unwrap_or_default()
            } else {
                data.as_ref().cloned().unwrap_or_default()
            };
            c.send(ServerMessage::Event(Event::Output {
                pane: pane.id,
                data: chunk,
            }));
        }
        pending_attach
    }

    /// Captures state to re-attach `pane`'s subscribers that were switched to re-sync and have
    /// caught up; serialization runs off `pane.state` via [`PendingAttach::commit`].
    pub(super) fn recover_subscribers(
        &self,
        pane: &Arc<Pane>,
        st: &mut PaneState,
    ) -> Option<PendingAttach> {
        if !st
            .subscribers
            .values()
            .any(|s| matches!(s.state, SubState::Resync))
        {
            return None;
        }
        let mut ready = Vec::new();
        {
            let clients = self.clients.lock();
            for (cid, sub) in st.subscribers.iter() {
                if let Some(c) = clients.get(cid)
                    && matches!(sub.state, SubState::Resync)
                    && c.caught_up()
                {
                    ready.push((c.clone(), false));
                }
            }
        }
        st.prepare_attach(pane, ready)
    }

    /// Re-sends the full state to a pane's subscribers after a change that isn't part of the
    /// output stream (clearing the scrollback, a reset, a resize).
    pub(super) fn send_subscribers(&self, st: &mut PaneState, ev: Event) {
        let is_resize = matches!(ev, Event::Resized { .. });
        let targets: Vec<Arc<Client>> = {
            let clients = self.clients.lock();
            let mut out = Vec::with_capacity(st.subscribers.len());
            for (cid, sub) in st.subscribers.iter_mut() {
                if is_resize && matches!(sub.state, SubState::Attaching { .. }) {
                    sub.state = SubState::Resync;
                    continue;
                }
                if let Some(c) = clients.get(cid) {
                    out.push(c.clone());
                }
            }
            out
        };
        let last = targets.len().saturating_sub(1);
        let mut ev = Some(ev);
        for (i, c) in targets.into_iter().enumerate() {
            let event = if i == last {
                ev.take()
            } else {
                ev.as_ref().cloned()
            };
            if let Some(event) = event {
                c.send(ServerMessage::Event(event));
            }
        }
    }

    pub(super) fn reattach(&self, pane: PaneId) {
        let Some(p) = self.pane(pane) else { return };
        let pending = {
            let mut st = p.state.lock();
            if st.subscribers.is_empty() {
                return;
            }
            let targets: Vec<(Arc<Client>, bool)> = {
                let clients = self.clients.lock();
                st.subscribers
                    .keys()
                    .filter_map(|cid| clients.get(cid).cloned())
                    .map(|c| (c, false))
                    .collect()
            };
            st.prepare_attach(&p, targets)
        };
        if let Some(pending) = pending {
            pending.commit();
        }
    }

    pub(super) fn handle_term_events(
        &self,
        pane: &Arc<Pane>,
        (events, root_writes): (Vec<TermEvent>, Vec<bool>),
        snap_lens_epoch: u64,
    ) {
        let mut root_writes = root_writes.into_iter();
        if events.is_empty() {
            return;
        }
        let (cfg, configured_shell, resume_mode, resume_rules, has_resume) = {
            let c = self.config.read();
            let has_resume = events
                .iter()
                .any(|e| matches!(e, TermEvent::ProgramResume { .. }));
            let shell = has_resume
                .then(|| c.terminal.shell.as_ref().and_then(|s| s.first()).cloned())
                .flatten();
            let rules = if has_resume {
                c.resume_rules()
            } else {
                Vec::new()
            };
            (
                c.notifications.clone(),
                shell,
                c.session.resume_programs,
                rules,
                has_resume,
            )
        };
        let trusted_shells = if has_resume {
            program_resume::PaneContext::resolve_trusted_shells(configured_shell.as_deref())
        } else {
            Vec::new()
        };
        enum TermBroadcast {
            Event(Box<Outgoing>),
            ClipboardCopy(String),
        }
        let mut info_changed = false;
        let mut shell_title_changed = false;
        let mut resume_changed = false;
        let mut outgoing: Vec<TermBroadcast> = Vec::new();
        let mut direct_events: Vec<(Arc<Client>, Event)> = Vec::new();
        let quiet = {
            let mut guard = Some(pane.state.lock());
            for ev in events {
                let quiet = guard
                    .get_or_insert_with(|| pane.state.lock())
                    .is_hidden();
                match ev {
                    TermEvent::PtyWrite(b) => {
                        let st = guard.get_or_insert_with(|| pane.state.lock());
                        if !st.closed {
                            pane.write(b);
                        }
                    }
                    TermEvent::Title(_) => {
                        let st = guard.get_or_insert_with(|| pane.state.lock());
                        let next_shell = raw_shell_title(st);
                        if next_shell != st.shell_title {
                            st.shell_title = next_shell;
                            shell_title_changed = true;
                        }
                        // Through `pane_title`: an agent's session topic stays put while the
                        // agent repaints its own title ("◑ Fix login bug") with every frame.
                        let title = pane_title(st, st.info.foreground.as_ref());
                        if title != st.info.title {
                            st.info.title = title;
                            info_changed = true;
                        }
                    }
                    TermEvent::Bell => {
                        if !quiet {
                            outgoing.push(TermBroadcast::Event(Box::new(Outgoing::from(
                                Event::Bell { pane: pane.id },
                            ))));
                        }
                    }
                    TermEvent::ClipboardStore(text) => {
                        if !quiet {
                            outgoing.push(TermBroadcast::ClipboardCopy(text));
                        }
                    }
                    TermEvent::ClipboardLoad => {
                        let st = guard.get_or_insert_with(|| pane.state.lock());
                        if quiet {
                            st.pending_osc52_read = None;
                            st.term.clear_clipboard_load();
                        } else {
                            match self.clipboard_ui(pane.id) {
                                Ok(ui) => {
                                    st.pending_osc52_read = Some(ui.id);
                                    direct_events
                                        .push((ui, Event::ClipboardRequest { pane: pane.id }));
                                }
                                Err(_) => {
                                    st.pending_osc52_read = None;
                                    st.term.clear_clipboard_load();
                                }
                            }
                        }
                    }
                    TermEvent::Notify { title, body } => {
                        let st = guard.get_or_insert_with(|| pane.state.lock());
                        let group = st.output_pgrp.or_else(|| st.pty.foreground_pgrp());
                        let st = &mut **st;
                        st.agent.flag_attention(group, &title, &body);
                        st.agent
                            .resolve_codex_preview(st.agent.program_root_pgrp, &st.info.programs);
                        if !quiet && cfg.enabled && cfg.program_notifications {
                            let title = if title.is_empty() {
                                st.agent
                                    .state()
                                    .map(|a| a.name.clone())
                                    .unwrap_or_else(|| st.info.title.clone())
                            } else {
                                title
                            };
                            outgoing.push(TermBroadcast::Event(Box::new(Outgoing::from(
                                Event::Notify {
                                    pane: pane.id,
                                    title,
                                    body,
                                    permission: None,
                                    sound: None,
                                },
                            ))));
                        }
                    }
                    TermEvent::Cwd(d) => {
                        let st = guard.get_or_insert_with(|| pane.state.lock());
                        st.shell_integration_seen = true;
                        if st.osc_cwd.as_deref() != Some(&d) {
                            st.osc_cwd = Some(d.clone());
                            agents::update_pane_cwd(st, d);
                            info_changed = true;
                        }
                    }
                    TermEvent::PromptStart => {
                        let st = guard.get_or_insert_with(|| pane.state.lock());
                        st.shell_integration_seen = true;
                        if !st.info.at_prompt {
                            st.info.at_prompt = true;
                            info_changed = true;
                        }
                        // Whatever reported progress is done (or died without clearing it).
                        if st.osc_progress.take().is_some() {
                            st.info.progress = None;
                            info_changed = true;
                        }
                        if let Some((_, input)) = st.pending_input.take() {
                            // At its prompt the shell reads it, unless someone started typing
                            // a line it would join.
                            if st.typed || pane.typed_flag.load(Ordering::Acquire) {
                                self.resume_tickets.lock().retain(|t| t.pane != pane.id);
                                st.term.print(
                                    "\r\n[automatic resume skipped: the terminal was busy]\r\n",
                                );
                                st.invalidate_ring();
                            } else {
                                pane.write(input);
                            }
                        }
                    }
                    TermEvent::CommandStart => {
                        let st = guard.get_or_insert_with(|| pane.state.lock());
                        if !quiet {
                            self.ports.poke();
                        }
                        st.info.at_prompt = false;
                        st.command_started = Some(Instant::now());
                        info_changed = true;
                    }
                    TermEvent::CommandLine(c) => {
                        let st = guard.get_or_insert_with(|| pane.state.lock());
                        st.command_line = Some(c);
                    }
                    TermEvent::CommandFinished(code) => {
                        let st = guard.get_or_insert_with(|| pane.state.lock());
                        if !quiet {
                            self.ports.poke();
                        }
                        st.info.last_exit_status = code;
                        info_changed = true;
                        let started = st.command_started.take();
                        if !quiet {
                            if let Some(start) = started {
                                let secs = cfg.command_finished_secs;
                                if cfg.enabled
                                    && secs > 0
                                    && start.elapsed() >= Duration::from_secs(secs)
                                {
                                    // Only the command's name: its arguments can hold secrets.
                                    let what = st
                                        .command_line
                                        .as_deref()
                                        .and_then(command_name)
                                        .unwrap_or("Command");
                                    let status = match code {
                                        Some(0) | None => "finished".to_owned(),
                                        Some(c) => format!("failed (exit {c})"),
                                    };
                                    outgoing.push(TermBroadcast::Event(Box::new(Outgoing::from(
                                        Event::Notify {
                                            pane: pane.id,
                                            title: format!("{what} {status}"),
                                            body: format!("after {}s", start.elapsed().as_secs()),
                                            permission: None,
                                            sound: None,
                                        },
                                    ))));
                                }
                            }
                            let secs = started.map_or(0, |s| s.elapsed().as_secs());
                            // The command line goes to the user's own hooks only: it may hold a
                            // secret typed as an argument.
                            self.emit_with_private(
                                HookEvent::CommandFinished.name(),
                                Some(&st.info),
                                serde_json::json!({
                                    "exit_code": code,
                                    "duration_secs": secs,
                                }),
                                serde_json::json!({ "command": st.command_line }),
                            );
                        }
                        st.command_line = None;
                    }
                    TermEvent::CommandLensReady(snap) => {
                        if quiet || !self.config.read().terminal.command_lenses {
                            continue;
                        }
                        let st = guard.get_or_insert_with(|| pane.state.lock());
                        if st.last_lens_block_id == Some(snap.block_id) {
                            continue;
                        }
                        st.last_lens_block_id = Some(snap.block_id);
                        drop(guard.take());
                        self.evaluate_command_lens(pane, snap_lens_epoch, *snap);
                    }
                    TermEvent::Progress(p) => {
                        let st = guard.get_or_insert_with(|| pane.state.lock());
                        st.osc_progress = p;
                        st.info.progress =
                            p.or_else(|| crate::agents::program::progress(&st.info.programs));
                        info_changed = true;
                    }
                    // Each report in turn: a request answered within the same read still
                    // notifies.
                    TermEvent::ProgramStatus(records) => {
                        let st = guard.get_or_insert_with(|| pane.state.lock());
                        // Whose report: the group in the foreground when its bytes were read.
                        st.programs_pgrp = st.output_pgrp.or_else(|| st.pty.foreground_pgrp());
                        if root_writes.next() == Some(true) {
                            st.agent.program_root_pgrp = st.programs_pgrp;
                        }
                        if quiet {
                            self.apply_programs(st, records);
                        } else {
                            outgoing.extend(
                                self.sync_programs(pane.id, st, records)
                                    .into_iter()
                                    .map(|ev| TermBroadcast::Event(Box::new(ev))),
                            );
                        }
                        info_changed = true;
                    }
                    TermEvent::ProgramResume { body, total_len } => {
                        let snap = {
                            let st = guard.get_or_insert_with(|| pane.state.lock());
                            if st.closed {
                                None
                            } else {
                                let ctx = program_resume::PaneContext {
                                    leader: st.pty.live_leader(),
                                    tty_rdev: st.pty.slave_rdev(),
                                    tty_session: st.pty.terminal_session(),
                                    // Who is in front when the report's bytes were read.
                                    foreground_pgrp: st
                                        .output_pgrp
                                        .or_else(|| st.pty.foreground_pgrp()),
                                    has_explicit_command: st.command.is_some(),
                                    trusted_shells: trusted_shells.clone(),
                                };
                                st.resume.prepare_report_snapshot(ctx)
                            }
                        };
                        // Drop `pane.state.lock()` before `/proc`/`sysctl`/filesystem inspection.
                        drop(guard.take());
                        if let Some(snap) = snap {
                            let prepared =
                                program_resume::ProgramResumeState::evaluate_report_unlocked(
                                    &body,
                                    total_len,
                                    &snap,
                                    resume_mode,
                                    &resume_rules,
                                );
                            let st = guard.get_or_insert_with(|| pane.state.lock());
                            if !st.closed
                                && st.resume.apply_prepared_report(prepared)
                                && !st.is_hidden()
                            {
                                resume_changed = true;
                            }
                        }
                    }
                    // Subscribers run their own copy of the terminal and free images there.
                    TermEvent::ImageFreed(_) => {}
                }
            }
            let st = guard.get_or_insert_with(|| pane.state.lock());
            let quiet = st.is_hidden();
            if !quiet {
                if info_changed {
                    outgoing.push(TermBroadcast::Event(Box::new(Outgoing::pane_info(st))));
                } else if shell_title_changed
                    && st.info.agent.is_none()
                    && st.shell_title != st.last_broadcast_shell_title
                {
                    outgoing.push(TermBroadcast::Event(Box::new(Outgoing::pane_titles(st))));
                }
                for item in outgoing {
                    match item {
                        TermBroadcast::Event(ev) => self.broadcast_outgoing(*ev, true),
                        TermBroadcast::ClipboardCopy(text) => {
                            self.broadcast_clipboard_copy(pane, text)
                        }
                    }
                }
            }
            quiet
        };
        if !quiet {
            for (ui, ev) in direct_events {
                ui.send(ServerMessage::Event(ev));
            }
            if resume_changed
                && self.config.read().session.resume_programs
                    != thurm_config::ResumeProgramsMode::Off
            {
                // Spec SHOULD: save each resume record and each removal when it happens. The
                // monitor does it within a tick, so this thread never waits on the disk.
                self.session_dirty.store(true, Ordering::Relaxed);
                self.resume_save_due.store(true, Ordering::Relaxed);
            }
            self.state_notify.notify();
        }
    }

    pub(super) fn pane_exited(&self, pane: &Arc<Pane>) {
        // Give the kernel a moment to deliver the exit status, without holding the pane's
        // lock while waiting.
        let mut code = None;
        for _ in 0..50 {
            if let Some(c) = pane.state.lock().pty.try_wait() {
                code = c;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        if self.stopping.load(Ordering::Relaxed) || self.shutting_down.load(Ordering::Relaxed) {
            log::info!("pane {} ended with the daemon", pane.id);
            return;
        }
        let (hold, info, closed, quarantined, restoring, unwatch_token) = {
            let mut st = pane.state.lock();
            st.info.alive = false;
            st.info.exit_code = code;
            st.nvim_owner = None;
            self.pty_wake_scheduler.cancel(pane.id);
            let unwatch_token = pane.watch_lifecycle.retire();
            let quiet = st.is_hidden();
            // Closed, quarantined, or mid-restore: a PaneInfo or notification now would bring the
            // pane back to clients that already dropped it or race with restore finalization.
            if st.term.program_exited() {
                let records = st.term.program_status();
                if quiet {
                    self.apply_programs(&mut st, records);
                } else {
                    let events = self.sync_programs(pane.id, &mut st, records);
                    self.broadcast_pane_info(&mut st, false);
                    for ev in events {
                        self.broadcast_outgoing(ev, true);
                    }
                }
            }
            if st.hold {
                let msg = match code {
                    Some(c) => format!("\r\n\x1b[2m[process exited with code {c}]\x1b[0m"),
                    None => "\r\n\x1b[2m[process exited]\x1b[0m".to_owned(),
                };
                st.note_activity();
                st.cancel_suspending();
                st.term.print(&msg);
                st.invalidate_ring();
            }
            // The exit hook hears what exited, agent included.
            let info = st.info.clone();
            // A held pane outlives its process, not its agent: its state would hold the badge
            // and the agent lists with nothing left to answer. The title stays what it was at
            // the exit (the session's topic, say), not what the agent last set on the terminal.
            if st.hold && st.info.agent.is_some() {
                st.agent = AgentTracker::default();
                st.info.agent = None;
                if !quiet {
                    self.broadcast_pane_info(&mut st, false);
                }
            }
            (
                st.hold,
                info,
                st.closed,
                st.quarantined,
                st.restoring,
                unwatch_token,
            )
        };
        self.transcript_watcher.unwatch(pane.id, &unwatch_token);
        if quarantined {
            if !hold && let Some(p) = self.undo_quarantine.remove_pane(pane.id) {
                self.finalize_quarantined_pane(p);
            }
            return;
        }
        // A close that took the pane out of the map may not have taken its lock yet, or `undo_close`
        // is mid-restore (Step 3 will detect `!alive && !hold` and finalize cleanly).
        if closed || restoring || self.pane(pane.id).is_none() {
            // Closed explicitly or mid-restore; ClosePane/undo_close handles teardown.
            return;
        }
        log::info!("pane {} exited ({code:?})", pane.id);
        self.acp.close_pane_and_notify(self, pane.id);
        self.emit(
            HookEvent::PaneExited.name(),
            Some(&info),
            serde_json::json!({ "exit_code": code }),
        );
        self.prune_expired_just_exited();
        {
            self.just_exited.lock().push((pane.clone(), Instant::now()));
        }
        self.broadcast(
            Event::PaneExited {
                pane: pane.id,
                code,
            },
            false,
        );
        if hold {
        } else {
            // When persistent encrypted scrollback is active, keep both ephemeral `Suspended` and
            // `persisted_scrollback` intact while inside `just_exited` so a concurrent SIGTERM
            // within `TEARDOWN_GRACE` can still wake/persist full scrollback. Otherwise unlink now.
            let defer_seal_cleanup =
                self.stopping.load(Ordering::Relaxed) || self.persistent_seal.lock().is_some();
            if !defer_seal_cleanup {
                let (stale_seal, stale_persist) = {
                    let mut st = pane.state.lock();
                    (st.take_suspended_file(), st.take_persisted_scrollback())
                };
                self.remove_sealed_file(stale_seal);
                self.remove_persistent_sealed_file(stale_persist);
            }
            pane.lens_closed.store(true, Ordering::Release);
            pane.lens_quarantined.store(false, Ordering::Release);
            pane.lens_epoch.fetch_add(1, Ordering::Release);
            self.panes.lock().remove(&pane.id);
            self.idempotency.invalidate_pane(pane.id);
            pane.clip_spool.lock().clear();
            self.session_dirty.store(true, Ordering::Relaxed);
            self.broadcast(Event::PaneClosed { pane: pane.id }, false);
            if !self.stopping.load(Ordering::Relaxed) {
                self.remove_pane_todo(pane.id);
                self.clear_pane_lenses(pane.id);
            }
        }
        self.state_notify.notify();
    }

    pub(super) fn prune_expired_just_exited(&self) {
        if self.stopping.load(Ordering::Relaxed) {
            return;
        }
        let expired: Vec<Arc<Pane>> = {
            let mut recent = self.just_exited.lock();
            let mut expired = Vec::new();
            let mut i = 0;
            while i < recent.len() {
                if recent[i].1.elapsed() >= TEARDOWN_GRACE {
                    expired.push(recent.swap_remove(i).0);
                } else {
                    i += 1;
                }
            }
            expired
        };
        for p in expired {
            let (stale_seal, stale_persist) = {
                let mut st = p.state.lock();
                if st.info.alive || st.hold {
                    (None, None)
                } else {
                    (st.take_suspended_file(), st.take_persisted_scrollback())
                }
            };
            self.remove_sealed_file(stale_seal);
            self.remove_persistent_sealed_file(stale_persist);
        }
    }

    /// Panes whose shell died within `TEARDOWN_GRACE` of a SIGTERM/SIGINT: part of the
    /// teardown, so they stay in the saved session. Empty unless the daemon is stopping.
    pub(super) fn teardown_exits(&self) -> Vec<Arc<Pane>> {
        if !self.stopping.load(Ordering::Relaxed) {
            return Vec::new();
        }
        let stopped = *self.stopped_at.get_or_init(Instant::now);
        self.just_exited
            .lock()
            .iter()
            .filter(|(_, at)| stopped.saturating_duration_since(*at) < TEARDOWN_GRACE)
            .map(|(p, _)| p.clone())
            .collect()
    }

    pub fn close_pane(&self, id: PaneId) -> bool {
        let Some(pane) = self.panes.lock().remove(&id) else {
            return false;
        };
        self.finish_immediate_close(pane);
        true
    }

    pub(super) fn hangup_all_panes(&self) {
        for pane in self.all_panes() {
            pane.state.lock().pty.hangup();
        }
    }

    /// Serializes final client liveness + pane availability check, upload commit/publication, and
    /// PTY paste under a single `client.exit` guard so `remove_client` cannot race between
    /// preflight, commit gate, and paste.
    pub(crate) fn commit_and_paste_for<T>(
        &self,
        client: u64,
        pane: PaneId,
        commit: impl FnOnce() -> CommitAction<T>,
    ) -> CommitAndPasteOutcome<T> {
        let gone = || "the app sending the files went away".to_owned();
        let Some(asker) = self.clients.lock().get(&client).cloned() else {
            return CommitAndPasteOutcome::PreflightFailed(gone());
        };
        let _exit = asker.exit.lock();
        if asker.gone.load(Ordering::SeqCst) {
            return CommitAndPasteOutcome::PreflightFailed(gone());
        }
        let preflight = self.with_input_pane(client, pane, |_, st| {
            if !st.info.alive {
                return Err("This terminal has closed.".to_owned());
            }
            Ok(())
        });
        match preflight {
            Ok(Ok(())) => {}
            Ok(Err(e)) | Err(e) => return CommitAndPasteOutcome::PreflightFailed(e),
        }
        match commit() {
            CommitAction::Aborted => CommitAndPasteOutcome::AbortedBeforeCommit,
            CommitAction::Failed { error, published } => {
                CommitAndPasteOutcome::FailedAfterCommit { error, published }
            }
            CommitAction::Paste {
                value,
                published,
                text,
            } => {
                let pasted = self.with_awake_input_pane(client, pane, |p, st| {
                    if !st.info.alive {
                        return Err("This terminal has closed.".to_owned());
                    }
                    self.paste_text(&asker, pane, p, st, &text);
                    Ok(())
                });
                match pasted {
                    Ok(Ok(())) => CommitAndPasteOutcome::Pasted(value),
                    Ok(Err(error)) | Err(error) => {
                        CommitAndPasteOutcome::FailedAfterCommit { error, published }
                    }
                }
            }
        }
    }

    /// Pastes `text` into `pane` as [`Request::Paste`] does, for `client`, unless it has gone
    /// since it asked: files it uploaded, once they landed.
    pub(crate) fn paste_for(&self, client: u64, pane: PaneId, text: &str) -> Result<(), String> {
        self.paste_for_then(client, pane, text, || {})
    }

    /// [`Daemon::paste_for`], running `between` after the client is checked and before the
    /// write (tests).
    pub(super) fn paste_for_then(
        &self,
        client: u64,
        pane: PaneId,
        text: &str,
        between: impl FnOnce(),
    ) -> Result<(), String> {
        let gone = || "the app sending the files went away".to_owned();
        let asker = self.clients.lock().get(&client).cloned().ok_or_else(gone)?;
        // The client stays from this check through the write: `remove_client` waits for it. A
        // client that went away asked for nothing more (it is marked before its uploads fail).
        let _exit = asker.exit.lock();
        if asker.gone.load(Ordering::SeqCst) {
            return Err(gone());
        }
        between();
        self.with_awake_input_pane(client, pane, |p, st| {
            // A program that ended while its files came has nothing to type them to.
            if !st.info.alive {
                return Err("This terminal has closed.".to_owned());
            }
            self.paste_text(&asker, pane, p, st, text);
            Ok(())
        })?
    }

    /// Types `text` into pane `pane` as a paste for `client`: what [`Request::Paste`] and the
    /// paste of uploaded files' paths both do.
    pub(super) fn paste_text(
        &self,
        client: &Client,
        pane: PaneId,
        p: &Arc<Pane>,
        st: &mut PaneState,
        text: &str,
    ) {
        self.used_by(client, st);
        if !text.is_empty() {
            st.typed = true;
            p.typed_flag.store(true, Ordering::Release);
            st.agent.prompt.interrupted();
            self.state_notify.notify();
        }
        st.agent.user_input();
        self.acknowledge_programs(pane, st);
        if !text.is_empty() {
            self.pane_read(pane);
            p.write_user_input(st.term.paste(text));
        }
    }
}

/// Decision returned by the commit callback passed to [`Daemon::commit_and_paste_for`].
pub(crate) enum CommitAction<T> {
    /// Batch was aborted before publication (for example, cancelled at the commit gate).
    Aborted,
    /// Roots were published and quoted; paste `text` into the pane and return `value`.
    Paste {
        value: T,
        published: Vec<String>,
        text: String,
    },
    /// Publication or quoting failed after entering commit.
    Failed {
        error: String,
        published: Vec<String>,
    },
}

/// Outcome of [`Daemon::commit_and_paste_for`].
pub(crate) enum CommitAndPasteOutcome<T> {
    /// Preflight failed before the commit callback ran (sender departed, pane closed, or input
    /// held by another attached client). Nothing was published.
    PreflightFailed(String),
    /// The commit callback aborted cleanly before publication.
    AbortedBeforeCommit,
    /// The commit callback published roots and the daemon pasted the resulting paths.
    Pasted(T),
    /// Publication, quoting, or final paste failed after entering commit.
    FailedAfterCommit {
        error: String,
        published: Vec<String>,
    },
}

/// Keeps the unterminated end of the output parsed so far in `carry`, given the next `slice`.
pub(super) fn update_carry(carry: &mut Vec<u8>, slice: &[u8]) {
    if carry.is_empty() {
        let start = thurm_term::filter::unterminated_tail(slice);
        if slice.len() - start <= MAX_CARRY {
            carry.extend_from_slice(&slice[start..]);
        }
        return;
    }
    // The sequence may go on (or end) in this slice.
    carry.extend_from_slice(slice);
    let start = thurm_term::filter::unterminated_tail(carry);
    if carry.len() - start > MAX_CARRY {
        carry.clear();
    } else {
        carry.drain(..start);
    }
}

/// A random token for a pane's shell integration (see `Terminal::set_shell_token`). No pane
/// is created without one: a guessable token would let program output set the PATH again.
pub(super) fn shell_token() -> anyhow::Result<String> {
    use std::io::Read;
    let mut bytes = [0u8; 16];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut bytes))
        .map_err(|e| anyhow::anyhow!("no random source for the shell token: {e}"))?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

/// Generates a non-reused 128-bit per-pane session identifier (32 lowercase hex chars)
/// using OS cryptographic randomness (`getrandom(2)` on Linux, `getentropy(2)` on other Unix
/// platforms, falling back to `/dev/urandom` if the kernel call fails, and failing closed if both
/// OS randomness sources fail — never falling back to guessable time/PID/counter inputs).
pub(super) fn generate_pane_uid() -> anyhow::Result<String> {
    generate_pane_uid_with(fill_os_random)
}

fn fill_os_random(buf: &mut [u8]) -> std::io::Result<()> {
    fill_os_random_with(buf, fill_kernel_random, fill_urandom)
}

#[cfg(any(target_os = "linux", test))]
pub(super) fn fill_getrandom_with(
    buf: &mut [u8],
    mut getrandom_fn: impl FnMut(&mut [u8]) -> std::io::Result<usize>,
) -> std::io::Result<()> {
    let mut filled = 0;
    while filled < buf.len() {
        let rest = &mut buf[filled..];
        match getrandom_fn(rest) {
            Ok(0) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "getrandom returned 0 bytes",
                ));
            }
            Ok(n) if n > rest.len() => {
                return Err(std::io::Error::other(
                    "getrandom returned more bytes than requested",
                ));
            }
            Ok(n) => filled += n,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn fill_kernel_random(buf: &mut [u8]) -> std::io::Result<()> {
    fill_getrandom_with(buf, |rest| {
        // SAFETY: `rest` is a valid writable slice; `libc::getrandom` writes at most `rest.len()`
        // bytes into it and returns the byte count written or -1 with `errno` set.
        let n = unsafe { libc::getrandom(rest.as_mut_ptr().cast(), rest.len(), 0) };
        if n < 0 {
            Err(std::io::Error::last_os_error())
        } else {
            Ok(usize::try_from(n).expect("non-negative getrandom return fits usize"))
        }
    })
}

#[cfg(not(target_os = "linux"))]
fn fill_kernel_random(buf: &mut [u8]) -> std::io::Result<()> {
    for chunk in buf.chunks_mut(256) {
        // SAFETY: `libc::getentropy` fills `chunk` (1..=256 bytes) with kernel CSPRNG output.
        let rc = unsafe { libc::getentropy(chunk.as_mut_ptr().cast(), chunk.len()) };
        if rc != 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(())
}

fn fill_urandom(buf: &mut [u8]) -> std::io::Result<()> {
    use std::io::Read;
    std::fs::File::open("/dev/urandom")?.read_exact(buf)
}

pub(super) fn fill_os_random_with(
    buf: &mut [u8],
    primary: impl FnOnce(&mut [u8]) -> std::io::Result<()>,
    fallback: impl FnOnce(&mut [u8]) -> std::io::Result<()>,
) -> std::io::Result<()> {
    match primary(buf) {
        Ok(()) => Ok(()),
        Err(primary_err) => fallback(buf).map_err(|fallback_err| {
            std::io::Error::new(
                fallback_err.kind(),
                format!(
                    "kernel CSPRNG failed ({primary_err}); /dev/urandom failed ({fallback_err})"
                ),
            )
        }),
    }
}

pub(super) fn generate_pane_uid_with(
    mut fill: impl FnMut(&mut [u8]) -> std::io::Result<()>,
) -> anyhow::Result<String> {
    let mut bytes = [0u8; 16];
    fill(&mut bytes)
        .map_err(|e| anyhow::anyhow!("no OS random source for pane identity: {e}"))?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

/// PTY/socket threads run at interactive priority: on Apple Silicon, daemon threads otherwise may
/// land on efficiency cores and throttle output.
pub(crate) fn interactive_qos() {
    #[cfg(target_vendor = "apple")]
    unsafe {
        libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_USER_INTERACTIVE, 0);
    }
}

pub(super) fn raw_term_title(term: &Terminal) -> Option<String> {
    term.title()
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(str::to_owned)
}

pub(super) fn raw_shell_title(st: &PaneState) -> Option<String> {
    raw_term_title(&st.term)
}

pub(super) fn pane_title(st: &PaneState, fg: Option<&thurm_proto::ProcessInfo>) -> String {
    // What the agent session is about beats the agent's own generic title ("✳ Claude Code").
    if let Some(topic) = st.agent.state().and_then(|a| a.topic.as_ref()) {
        return topic.clone();
    }
    let program = st
        .program_name
        .as_deref()
        .filter(|_| st.agent.state().is_none());
    if let Some(t) = st.term.title().filter(|t| !t.trim().is_empty()) {
        return match (program, fg) {
            (Some(name), Some(p)) => with_program_name(t, p, name, st.program_command.as_deref()),
            _ => t.to_owned(),
        };
    }
    if let Some(a) = st.agent.state() {
        return a.name.clone();
    }
    if let Some(p) = fg
        && !procinfo::is_shell(&p.name)
    {
        return program.unwrap_or(&p.name).to_owned();
    }
    match &st.info.cwd {
        Some(c) => {
            let home = std::env::var("HOME").unwrap_or_default();
            if !home.is_empty() && c == &home {
                "~".into()
            } else {
                c.rsplit('/')
                    .next()
                    .filter(|s| !s.is_empty())
                    .unwrap_or(c)
                    .to_owned()
            }
        }
        None => fg.map(|p| p.name.clone()).unwrap_or_else(|| "shell".into()),
    }
}

/// The command a title starts with, as the shell shows what runs ("nvim" in "nvim ~/src").
pub(super) fn command_word(title: &str) -> &str {
    let first = title.split_whitespace().next().unwrap_or("");
    first.rsplit('/').next().unwrap_or(first)
}

/// The command the shell's command line `line` runs, past variable assignments (`FOO=1 lg`).
pub(super) fn command_name(line: &str) -> Option<&str> {
    line.split_whitespace()
        .find(|w| {
            !w.split_once('=')
                .is_some_and(|(k, _)| !k.is_empty() && !k.contains('/'))
        })
        .map(command_word)
}

/// Whether the shell's command line `line` runs `word` (a title's command).
pub(super) fn starts_command(line: &str, word: &str) -> bool {
    !word.is_empty() && command_name(line) == Some(word)
}

/// Whether `word` (a title's command) starts the foreground program `def`, which runs as
/// `executable`: one of the process' own names, another of the program's commands, or a
/// command on `path` that resolves to the same executable (a `vim` linked to Neovim, or a
/// wrapper script beside the binary it runs).
pub(super) fn names_program(
    word: &str,
    def: &ProgramDef,
    fg: &thurm_proto::ProcessInfo,
    executable: &str,
    programs: &[ProgramDef],
    path: Option<&str>,
) -> bool {
    if word.is_empty() {
        return false;
    }
    let own = [Some(fg.name.as_str()), fg.argv.first().map(String::as_str)];
    if own.into_iter().flatten().any(|n| command_word(n) == word) {
        return true;
    }
    if thurm_config::identify(programs, word, &[]).is_some_and(|d| d.id == def.id) {
        return true;
    }
    let executable = thurm_config::executable_name(executable);
    path.into_iter()
        .flat_map(std::env::split_paths)
        .map(|dir| dir.join(word))
        .find(|p| p.is_file())
        .and_then(|p| std::fs::canonicalize(p).ok())
        .is_some_and(|p| {
            p.file_name()
                .is_some_and(|n| thurm_config::executable_name(&n.to_string_lossy()) == executable)
        })
}

/// `title` with its leading command word replaced by the foreground program's display name,
/// when that word is the program (`command`, see `names_program`) or the process itself.
pub(super) fn with_program_name(
    title: &str,
    fg: &thurm_proto::ProcessInfo,
    name: &str,
    command: Option<&str>,
) -> String {
    let (first, rest) = title.split_at(title.find(char::is_whitespace).unwrap_or(title.len()));
    let first_base = first.rsplit('/').next().unwrap_or(first);
    let is_process = [Some(fg.name.as_str()), fg.argv.first().map(String::as_str)]
        .into_iter()
        .flatten()
        .any(|p| p.rsplit('/').next() == Some(first_base));
    if (is_process || command == Some(first_base)) && !first_base.is_empty() {
        format!("{name}{rest}")
    } else {
        title.to_owned()
    }
}

/// The panes of an `OwnPanes` or `DisownPanes`, each once, in the order first named.
pub(super) fn claim_list(panes: Vec<PaneId>) -> Result<Vec<PaneId>, String> {
    if panes.len() > MAX_CLAIMED_PANES {
        return Err(format!(
            "too many panes: {} (at most {MAX_CLAIMED_PANES})",
            panes.len()
        ));
    }
    let mut seen = HashSet::new();
    Ok(panes.into_iter().filter(|p| seen.insert(*p)).collect())
}

pub(super) fn sanitize_size(mut s: PaneSize) -> PaneSize {
    s.cols = s.cols.clamp(2, 2000);
    s.rows = s.rows.clamp(1, 1000);
    if s.cell_width == 0 {
        s.cell_width = 8;
    }
    if s.cell_height == 0 {
        s.cell_height = 16;
    }
    s
}

pub(super) fn spawn_writer(id: PaneId, mut writer: File, outbox: Arc<PtyOutbox>) {
    let worker_outbox = outbox.clone();
    let spawned = std::thread::Builder::new()
        .name(format!("pane-{id}-writer"))
        .spawn(move || {
            interactive_qos();
            loop {
                let (data, offset) = {
                    let mut ob = worker_outbox.mu.lock();
                    loop {
                        if ob.closed && ob.queue.is_empty() {
                            return;
                        }
                        if !ob.writer_busy
                            && let Some(item) = ob.queue.pop_front()
                        {
                            ob.queued_bytes = ob
                                .queued_bytes
                                .saturating_sub(item.0.len().saturating_sub(item.1));
                            ob.writer_busy = true;
                            break item;
                        }
                        worker_outbox.cv.wait(&mut ob);
                    }
                };
                if let Err(e) = pty::write_all(&mut writer, &data[offset..]) {
                    log::debug!("pane {id} write failed: {e}");
                    worker_outbox.close();
                    worker_outbox.mu.lock().writer_busy = false;
                    return;
                }
                worker_outbox.mu.lock().writer_busy = false;
            }
        });
    if let Err(e) = spawned {
        log::warn!("pane {id}: failed to spawn writer: {e}");
        outbox.close();
    }
}

/// Before an agent starts (`claude`, `codex`): its status hooks, so a host where the agent
/// was installed after Thurm reports Working / Needs input without `thurm hooks install`.
/// Only adds our entries (a backup of the file is kept); `agents.install_hooks = false`
/// turns it off.
pub(super) fn ensure_hooks(command: Option<&[String]>) {
    let Some(agent) = command.and_then(thurm_config::hooks::agent_for_command) else {
        return;
    };
    let path = agent.settings_path();
    match thurm_config::hooks::ensure_at(agent, &path) {
        Ok(true) => log::info!("installed {} hooks in {}", agent.name, path.display()),
        Ok(false) => {}
        Err(e) => log::warn!("{} hooks: {e}", agent.name),
    }
}

/// Pure outcome of the 40 ms PTY-output coalescing window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PtyWakeDecision {
    Immediate,
    DeferMs(u64),
}

struct PtyWakeInner {
    pending: HashMap<PaneId, Instant>,
    shutdown: bool,
}

/// Bounded single-thread trailing timer for PTY bursts suppressed within the 40 ms window.
/// Spawns lazily on the first suppressed chunk and exits cleanly on daemon shutdown.
pub(super) struct PtyWakeScheduler {
    inner: Mutex<PtyWakeInner>,
    cv: parking_lot::Condvar,
    thread: Mutex<Option<std::thread::JoinHandle<()>>>,
    on_wake: Arc<dyn Fn(PaneId) + Send + Sync>,
}

impl PtyWakeScheduler {
    const MAX_PENDING_PANES: usize = 512;

    pub(super) fn new(on_wake: Arc<dyn Fn(PaneId) + Send + Sync>) -> Self {
        Self {
            inner: Mutex::new(PtyWakeInner {
                pending: HashMap::new(),
                shutdown: false,
            }),
            cv: parking_lot::Condvar::new(),
            thread: Mutex::new(None),
            on_wake,
        }
    }

    pub(super) fn schedule_trailing(self: &Arc<Self>, pane: PaneId, fire_at: Instant) {
        let should_spawn = {
            let mut inner = self.inner.lock();
            if inner.shutdown {
                return;
            }
            if let Some(existing) = inner.pending.get_mut(&pane) {
                if fire_at < *existing {
                    *existing = fire_at;
                    self.cv.notify_one();
                }
                false
            } else {
                if inner.pending.len() >= Self::MAX_PENDING_PANES {
                    return;
                }
                inner.pending.insert(pane, fire_at);
                self.cv.notify_one();
                true
            }
        };
        if should_spawn {
            self.ensure_started();
        }
    }

    pub(super) fn cancel(&self, pane: PaneId) {
        let mut inner = self.inner.lock();
        if inner.pending.remove(&pane).is_some() {
            self.cv.notify_one();
        }
    }

    #[cfg(test)]
    pub(super) fn has_pending(&self, pane: PaneId) -> bool {
        self.inner.lock().pending.contains_key(&pane)
    }

    pub(super) fn shutdown(&self) {
        {
            let mut inner = self.inner.lock();
            inner.shutdown = true;
            inner.pending.clear();
            self.cv.notify_all();
        }
        let handle = self.thread.lock().take();
        if let Some(h) = handle
            && h.thread().id() != std::thread::current().id()
        {
            let _ = h.join();
        }
    }

    fn ensure_started(self: &Arc<Self>) {
        let mut guard = self.thread.lock();
        if guard.as_ref().is_some_and(|h| !h.is_finished()) {
            return;
        }
        if let Some(dead) = guard.take()
            && dead.thread().id() != std::thread::current().id()
        {
            let _ = dead.join();
        }
        if self.inner.lock().shutdown {
            return;
        }
        let sched = Arc::clone(self);
        match std::thread::Builder::new()
            .name("pty-wake-timer".into())
            .spawn(move || sched.run())
        {
            Ok(handle) => *guard = Some(handle),
            Err(e) => {
                log::warn!("pty wake timer: failed to spawn thread: {e}");
                self.inner.lock().pending.clear();
            }
        }
    }

    fn run(&self) {
        loop {
            let due: Vec<PaneId> = {
                let mut inner = self.inner.lock();
                loop {
                    if inner.shutdown {
                        return;
                    }
                    let next = inner.pending.values().copied().min();
                    match next {
                        None => {
                            self.cv.wait(&mut inner);
                        }
                        Some(at) => {
                            let now = Instant::now();
                            if at > now {
                                self.cv.wait_until(&mut inner, at);
                                continue;
                            }
                            let mut ready = Vec::new();
                            inner.pending.retain(|&pid, &mut deadline| {
                                if deadline <= now {
                                    ready.push(pid);
                                    false
                                } else {
                                    true
                                }
                            });
                            break ready;
                        }
                    }
                }
            };
            for pid in due {
                (self.on_wake)(pid);
            }
        }
    }
}

impl Drop for PtyWakeScheduler {
    fn drop(&mut self) {
        self.shutdown();
    }
}
