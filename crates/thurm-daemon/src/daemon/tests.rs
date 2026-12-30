use super::*;

#[test]
fn claim_lists_are_bounded_and_name_each_pane_once() {
    assert_eq!(claim_list(vec![3, 4, 3, 3, 5, 4]).unwrap(), [3, 4, 5]);
    assert_eq!(claim_list(vec![7; MAX_CLAIMED_PANES]).unwrap(), [7]);
    let err = claim_list(vec![7; MAX_CLAIMED_PANES + 1]).unwrap_err();
    assert!(err.contains("too many panes"), "{err}");
}

fn agent(status: AgentStatus, permission: Option<u64>) -> AgentState {
    AgentState {
        updated_at_ms: None,
        status_since_ms: None,
        name: "Claude Code".into(),
        kind: "claude".into(),
        status,
        session_id: None,
        message: None,
        turn_ms: None,
        turns: 0,
        hooked: false,
        topic: None,
        permission,
    }
}

#[test]
fn output_keeps_the_group_it_was_read_under() {
    // A job's report, then the shell's prompt, read in one batch.
    assert_eq!(
        read_groups(10, &[(0, Some(7)), (6, Some(100))]),
        vec![(0, 6, Some(7)), (6, 10, Some(100))]
    );
    assert_eq!(read_groups(4, &[(0, Some(7))]), vec![(0, 4, Some(7))]);
    // Nothing recorded: no group, and the report falls back to the terminal's now.
    assert_eq!(read_groups(4, &[]), vec![(0, 4, None)]);
    assert_eq!(read_groups(0, &[]), vec![(0, 0, None)]);
}

/// A client leaving while files are pasted for it waits for the paste: nothing is typed for
/// a client after it is gone.
#[test]
fn a_client_leaves_only_after_a_paste_for_it() {
    let dir = std::env::temp_dir().join(format!("thurm-paste-exit-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let daemon = Daemon::new(
        Config::default(),
        dir.join("s.sock"),
        dir.join("state"),
        Arc::new(AtomicBool::new(false)),
    );
    let pane = daemon
        .create_pane(
            CreatePane {
                command: Some(vec!["cat".into()]),
                ..Default::default()
            },
            None,
        )
        .unwrap();
    let (client, _rx) = daemon.add_client();
    let id = client.id;
    let (checked_tx, checked) = crossbeam_channel::bounded(1);
    let (release_tx, release) = crossbeam_channel::bounded::<()>(1);
    let pasting = {
        let daemon = daemon.clone();
        std::thread::spawn(move || {
            daemon.paste_for_then(id, pane, "a.txt ", || {
                checked_tx.send(()).unwrap();
                let _ = release.recv();
            })
        })
    };
    checked.recv().unwrap();
    let (left_tx, left) = crossbeam_channel::bounded(1);
    {
        let daemon = daemon.clone();
        std::thread::spawn(move || {
            daemon.remove_client(id);
            let _ = left_tx.send(());
        });
    }
    // The paste holds the client: its leaving waits.
    assert!(
        left.recv_timeout(Duration::from_millis(300)).is_err(),
        "the client left while a paste for it was being written"
    );
    release_tx.send(()).unwrap();
    assert!(pasting.join().unwrap().is_ok());
    left.recv_timeout(Duration::from_secs(5))
        .expect("the client never left");
    // Gone, it is pasted for no more.
    assert!(daemon.paste_for(id, pane, "b.txt ").is_err());
    daemon.close_pane(pane);
    let _ = std::fs::remove_dir_all(&dir);
}

/// An upload asked for by a client that has gone by the time it is handled admits nothing.
#[test]
fn an_upload_handled_after_its_client_left_is_refused() {
    let dir = std::env::temp_dir().join(format!("thurm-upload-gone-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let daemon = Daemon::new(
        Config::default(),
        dir.join("s.sock"),
        dir.join("state"),
        Arc::new(AtomicBool::new(false)),
    );
    let pane = daemon
        .create_pane(
            CreatePane {
                command: Some(vec!["cat".into()]),
                ..Default::default()
            },
            None,
        )
        .unwrap();
    let (client, _rx) = daemon.add_client();
    daemon.remove_client(client.id);
    let got = daemon.dispatch(
        &client,
        Request::UploadBegin {
            pane,
            name: "a.txt".into(),
            size: 1,
            batch: None,
        },
    );
    assert!(matches!(&got, Err(e) if e.contains("went away")), "{got:?}");
    assert!(!dir.join("state/drops").join(pane.to_string()).exists());
    daemon.close_pane(pane);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Client disconnect is serialized with `PaneCwd` publication and paste under one `client.exit`
/// guard: a sender removed before the commit gate stops the batch before any publication runs,
/// while a disconnect arriving once commit has begun waits until paste completes.
#[test]
fn commit_and_paste_serializes_client_disconnect_with_commit_gate() {
    let dir = std::env::temp_dir().join(format!("thurm-commit-exit-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let daemon = Daemon::new(
        Config::default(),
        dir.join("s.sock"),
        dir.join("state"),
        Arc::new(AtomicBool::new(false)),
    );
    let pane = daemon
        .create_pane(
            CreatePane {
                command: Some(vec!["cat".into()]),
                ..Default::default()
            },
            None,
        )
        .unwrap();

    // Case 1: Sender removed from `clients` and marked `gone` BEFORE `transfers.client_gone`
    // runs (the exact mid-`remove_client` window before the commit gate). The commit closure MUST
    // NOT run at all.
    let (departing, _rx1) = daemon.add_client();
    let departing_id = departing.id;
    {
        let _exit = departing.exit.lock();
        daemon.clients.lock().remove(&departing_id);
        departing.gone.store(true, Ordering::SeqCst);
    }
    let commit_ran = Arc::new(AtomicBool::new(false));
    let commit_ran_inner = commit_ran.clone();
    let res = daemon.commit_and_paste_for(departing_id, pane, move || {
        commit_ran_inner.store(true, Ordering::SeqCst);
        CommitAction::Paste {
            value: vec!["should-not-publish".to_owned()],
            published: vec!["should-not-publish".to_owned()],
            text: "should-not-publish ".to_owned(),
        }
    });
    assert!(
        matches!(res, CommitAndPasteOutcome::PreflightFailed(ref e) if e.contains("went away")),
        "expected PreflightFailed for departed sender"
    );
    assert!(
        !commit_ran.load(Ordering::SeqCst),
        "commit gate and publication must never run once the sender has been removed"
    );

    // Case 2: Once `commit_and_paste_for` acquires `client.exit`, a concurrent `remove_client`
    // waits until both publication and paste finish cleanly.
    let (active, _rx2) = daemon.add_client();
    let active_id = active.id;
    let (in_commit_tx, in_commit) = crossbeam_channel::bounded(1);
    let (release_tx, release) = crossbeam_channel::bounded::<()>(1);
    let worker = {
        let daemon = daemon.clone();
        std::thread::spawn(move || {
            daemon.commit_and_paste_for(active_id, pane, || {
                in_commit_tx.send(()).unwrap();
                let _ = release.recv();
                CommitAction::Paste {
                    value: vec!["published.txt".to_owned()],
                    published: vec!["published.txt".to_owned()],
                    text: "published.txt ".to_owned(),
                }
            })
        })
    };
    in_commit.recv().unwrap();
    let (left_tx, left) = crossbeam_channel::bounded(1);
    {
        let daemon = daemon.clone();
        std::thread::spawn(move || {
            daemon.remove_client(active_id);
            let _ = left_tx.send(());
        });
    }
    assert!(
        left.recv_timeout(Duration::from_millis(250)).is_err(),
        "remove_client must wait until commit and paste finish under client.exit"
    );
    release_tx.send(()).unwrap();
    assert!(matches!(
        worker.join().unwrap(),
        CommitAndPasteOutcome::Pasted(paths) if paths == vec!["published.txt".to_owned()]
    ));
    left.recv_timeout(Duration::from_secs(5))
        .expect("remove_client did not finish after commit_and_paste_for dropped exit guard");

    daemon.close_pane(pane);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A job that reports and exits at once can have given the terminal back by the time its
/// bytes are parsed: the report is the group's that had it when they were read.
#[test]
fn a_report_belongs_to_the_group_it_was_read_under() {
    let dir = std::env::temp_dir().join(format!("thurm-report-group-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let daemon = Daemon::new(
        Config::default(),
        dir.join("s.sock"),
        dir.join("state"),
        Arc::new(AtomicBool::new(false)),
    );
    // A pane that prints nothing, so its own parser doesn't run meanwhile.
    let id = daemon
        .create_pane(
            CreatePane {
                command: Some(vec!["sleep".into(), "30".into()]),
                size: PaneSize {
                    cols: 80,
                    rows: 24,
                    cell_width: 8,
                    cell_height: 16,
                },
                ..Default::default()
            },
            None,
        )
        .unwrap();
    let pane = daemon.pane(id).unwrap();
    let job = 1_000_000;
    assert_ne!(pane.state.lock().pty.foreground_pgrp(), Some(job));
    daemon.parse_output(&pane, b"\x1b]7501;state=working:app=x\x1b\\", Some(job));
    assert_eq!(pane.state.lock().programs_pgrp, Some(job));
    daemon.close_pane(id);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Closing a pane hangs up its pty, and its reader then sees the program end. Clients have
/// dropped the pane by then: a PaneInfo would bring it back to them, with its agent still
/// counted on the Dock badge.
#[test]
fn a_closed_pane_is_not_heard_of_again() {
    let dir = std::env::temp_dir().join(format!("thurm-closed-quiet-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let daemon = Daemon::new(
        Config::default(),
        dir.join("s.sock"),
        dir.join("state"),
        Arc::new(AtomicBool::new(false)),
    );
    let id = daemon
        .create_pane(
            CreatePane {
                command: Some(vec!["sleep".into(), "30".into()]),
                size: PaneSize {
                    cols: 80,
                    rows: 24,
                    cell_width: 8,
                    cell_height: 16,
                },
                ..Default::default()
            },
            None,
        )
        .unwrap();
    let pane = daemon.pane(id).unwrap();
    daemon.parse_output(&pane, b"\x1b]7501;state=working:app=x\x1b\\", None);
    let (client, rx) = daemon.add_client();
    client.ui.store(true, Ordering::Relaxed);
    daemon.close_pane(id);
    let mut closed = false;
    let mut after = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        match rx.recv_timeout(Duration::from_millis(50)) {
            Ok(ServerMessage::Event(Event::PaneClosed { pane })) if pane == id => closed = true,
            Ok(ServerMessage::Event(ev)) if closed => after.push(ev),
            _ => {}
        }
    }
    assert!(closed);
    assert!(after.is_empty(), "heard after PaneClosed: {after:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// The exit can have looked at the pane before a close took it away: whether it speaks is
/// decided under the pane's lock, where the close marks it, not by the pane map.
#[test]
fn an_exit_that_saw_the_pane_before_its_close_stays_quiet() {
    let dir = std::env::temp_dir().join(format!("thurm-closed-race-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let daemon = Daemon::new(
        Config::default(),
        dir.join("s.sock"),
        dir.join("state"),
        Arc::new(AtomicBool::new(false)),
    );
    let id = daemon
        .create_pane(
            CreatePane {
                command: Some(vec!["sleep".into(), "30".into()]),
                size: PaneSize {
                    cols: 80,
                    rows: 24,
                    cell_width: 8,
                    cell_height: 16,
                },
                ..Default::default()
            },
            None,
        )
        .unwrap();
    let pane = daemon.pane(id).unwrap();
    daemon.parse_output(&pane, b"\x1b]7501;state=working:app=x\x1b\\", None);
    let (client, rx) = daemon.add_client();
    client.ui.store(true, Ordering::Relaxed);
    daemon.close_pane(id);
    // The map as the exit saw it before the close.
    daemon.panes.lock().insert(id, pane.clone());
    daemon.pane_exited(&pane);
    daemon.panes.lock().remove(&id);
    let mut closed = false;
    let mut after = Vec::new();
    while let Ok(msg) = rx.recv_timeout(Duration::from_millis(200)) {
        match msg {
            ServerMessage::Event(Event::PaneClosed { pane }) if pane == id && !closed => {
                closed = true
            }
            ServerMessage::Event(ev) if closed => after.push(ev),
            _ => {}
        }
    }
    assert!(closed);
    assert!(after.is_empty(), "heard after PaneClosed: {after:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// The program in front of a pane whose shell runs behind a PTY proxy (`atuin pty-proxy`,
/// here `script`) is the one on the proxy's terminal, not the proxy.
#[test]
fn the_foreground_is_seen_through_a_pty_proxy() {
    let dir = std::env::temp_dir().join(format!("thurm-pty-proxy-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let daemon = Daemon::new(
        Config::default(),
        dir.join("s.sock"),
        dir.join("state"),
        Arc::new(AtomicBool::new(false)),
    );
    let foreground = |script: &str| {
        let id = daemon
            .create_pane(
                CreatePane {
                    command: Some(vec!["sh".into(), "-c".into(), script.into()]),
                    size: PaneSize {
                        cols: 80,
                        rows: 24,
                        cell_width: 8,
                        cell_height: 16,
                    },
                    ..Default::default()
                },
                None,
            )
            .unwrap();
        let pane = daemon.pane(id).unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut name = None;
        while Instant::now() < deadline {
            name = pane
                .state
                .lock()
                .pty
                .foreground_pgrp()
                .and_then(procinfo::process_info)
                .map(|p| p.name);
            if name.as_deref() == Some("sleep") {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        daemon.close_pane(id);
        name
    };
    #[cfg(target_os = "macos")]
    let proxied = "script -q /dev/null /bin/sleep 30";
    #[cfg(not(target_os = "macos"))]
    let proxied = "script -qc 'exec /bin/sleep 30' /dev/null";
    assert_eq!(foreground(proxied).as_deref(), Some("sleep"));
    // Without job control the shell's job is in the shell's group: no proxy, the shell.
    let plain = foreground("/bin/sleep 30; :");
    assert!(
        plain.as_deref().is_some_and(procinfo::is_shell),
        "{plain:?}"
    );
    // A proxy in the shell's group but in the background, its input a pipe: the shell
    // still reads the pane, and is what is in front.
    #[cfg(target_os = "macos")]
    let background = "/bin/sleep 30 | script -q /dev/null /bin/sleep 30 & wait";
    #[cfg(not(target_os = "macos"))]
    let background = "/bin/sleep 30 | script -qc 'exec /bin/sleep 30' /dev/null & wait";
    let behind = foreground(background);
    assert!(
        behind.as_deref().is_some_and(procinfo::is_shell),
        "{behind:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// However the reads split a report, the read its end is in (where the terminal sees it)
/// is looked at; output without reports never is.
#[test]
fn reports_are_found_across_reads() {
    let stream = b"ab\x1b]7501;state=working:app=x\x1b\\cd\x1b]7501;app=y\x07ef";
    // Where each report is complete (and parsed): its BEL, or the backslash of its ST
    // (`ESC \`), which a read may split from the ESC.
    let ends: Vec<usize> = memchr::memmem::find_iter(stream, ReportScan::STATUS)
        .map(|m| {
            let at = m + stream[m..]
                .iter()
                .position(|&b| b == 0x1b || b == 0x07)
                .unwrap();
            if stream[at] == 0x1b { at + 1 } else { at }
        })
        .collect();
    assert_eq!(ends.len(), 2);
    let check = |cuts: &[usize]| {
        let mut scan = ReportScan::new(ReportScan::STATUS);
        let mut start = 0;
        for &end in cuts.iter().chain([&stream.len()]) {
            let touched = scan.read(&stream[start..end]);
            for &e in &ends {
                if (start..end).contains(&e) {
                    assert!(
                        touched,
                        "report end {e} missed in {start}..{end} ({cuts:?})"
                    );
                }
            }
            start = end;
        }
    };
    for a in 0..=stream.len() {
        check(&[a]);
        for b in a..=stream.len() {
            check(&[a, b]);
        }
    }
    let mut scan = ReportScan::new(ReportScan::STATUS);
    for chunk in b"plain ]750 output\x1b]0;title\x07 and 1;7501;".chunks(3) {
        assert!(!scan.read(chunk), "{chunk:?}");
    }
    // Program resume reports are followed alike, each kind by its own scan.
    let mut resume = ReportScan::new(ReportScan::RESUME);
    let mut status = ReportScan::new(ReportScan::STATUS);
    let parts: [&[u8]; 3] = [b"x\x1b]75", b"77;v=1;pid=4;argv=", b"YQ==\x07y"];
    let touched: Vec<bool> = parts.iter().map(|p| resume.read(p)).collect();
    assert_eq!(touched, [false, true, true]);
    assert!(parts.iter().all(|p| !status.read(p)));
}

/// A program behind a PTY proxy reports, then ends without a prompt mark: its report is
/// over once the shell behind the proxy has the terminal back.
#[test]
fn a_report_behind_a_pty_proxy_ends_with_its_program() {
    let dir = std::env::temp_dir().join(format!("thurm-proxy-report-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let report = dir.join("report.sh");
    std::fs::write(
        &report,
        "printf '\\033]7501;state=working:app=x\\033\\\\'\nsleep 1\n",
    )
    .unwrap();
    let daemon = Daemon::new(
        Config::default(),
        dir.join("s.sock"),
        dir.join("state"),
        Arc::new(AtomicBool::new(false)),
    );
    // An interactive shell (job control) behind `script`.
    #[cfg(target_os = "macos")]
    let proxied = "script -q /dev/null /bin/sh -i; :";
    #[cfg(not(target_os = "macos"))]
    let proxied = "script -qc '/bin/sh -i' /dev/null; :";
    let id = daemon
        .create_pane(
            CreatePane {
                command: Some(vec!["sh".into(), "-c".into(), proxied.into()]),
                size: PaneSize {
                    cols: 80,
                    rows: 24,
                    cell_width: 8,
                    cell_height: 16,
                },
                ..Default::default()
            },
            None,
        )
        .unwrap();
    let pane = daemon.pane(id).unwrap();
    let wait_for = |what: &str, done: &dyn Fn(&PaneState) -> bool| {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !done(&pane.state.lock()) {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    let pane_pid = pane.state.lock().info.pid;
    let inner_shell = |st: &PaneState| {
        let fg = st.pty.foreground_pgrp();
        fg != pane_pid
            && fg
                .and_then(procinfo::process_info)
                .is_some_and(|p| procinfo::is_shell(&p.name))
    };
    wait_for("the shell behind the proxy", &inner_shell);
    pane.write(format!("sh {}\n", report.display()).into_bytes());
    wait_for("the report", &|st| {
        st.programs_pgrp.is_some() && st.programs_pgrp != pane_pid
    });
    assert!(!shell_took_the_terminal_back(&pane.state.lock()));
    wait_for("the shell to have the terminal back", &|st| {
        shell_took_the_terminal_back(st)
    });
    daemon.close_pane(id);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_prompt_going_away_while_still_waiting_is_news() {
    let blocked = agent(AgentStatus::NeedsInput, Some(7));
    let waiting = agent(AgentStatus::NeedsInput, None);
    assert!(Daemon::is_agent_news(Some(&blocked), &waiting));
    assert!(!Daemon::is_agent_news(Some(&waiting), &waiting));
    assert!(Daemon::is_agent_news(Some(&waiting), &blocked));
    // A different prompt while already blocked is news; the same one is not.
    assert!(Daemon::is_agent_news(
        Some(&blocked),
        &agent(AgentStatus::NeedsInput, Some(8))
    ));
    assert!(!Daemon::is_agent_news(Some(&blocked), &blocked));
    let working = agent(AgentStatus::Working, None);
    assert!(Daemon::is_agent_news(Some(&working), &waiting));
    assert!(!Daemon::is_agent_news(
        Some(&working),
        &agent(AgentStatus::Working, None)
    ));
    assert!(Daemon::is_agent_news_for(
        Some(NoticeState::Waiting),
        None,
        NoticeState::Blocked,
        None
    ));
    assert!(Daemon::is_agent_news_for(
        Some(NoticeState::Blocked),
        None,
        NoticeState::Waiting,
        None
    ));
    assert!(!Daemon::is_agent_news_for(
        Some(NoticeState::Blocked),
        None,
        NoticeState::Blocked,
        None
    ));
}

#[test]
fn program_name_replaces_the_command_word() {
    let fg = thurm_proto::ProcessInfo {
        pid: 1,
        name: "nvim".into(),
        argv: vec!["/opt/homebrew/bin/nvim".into(), "package.json".into()],
    };
    let t = |title| with_program_name(title, &fg, "Neovim", Some("vim"));
    assert_eq!(t("nvim ~/apps/replay-web"), "Neovim ~/apps/replay-web");
    assert_eq!(t("nvim"), "Neovim");
    assert_eq!(t("/opt/homebrew/bin/nvim x"), "Neovim x");
    // The program's own title is left alone.
    assert_eq!(
        t("package.json (~/apps) - NVIM"),
        "package.json (~/apps) - NVIM"
    );
    assert_eq!(t("nvimx y"), "nvimx y");
    // The command that started Neovim (see names_program).
    assert_eq!(t("vim -R Cargo.toml ~/src"), "Neovim -R Cargo.toml ~/src");
    // Other words stay, another program's included (a title Neovim set).
    assert_eq!(t("cd ~/src"), "cd ~/src");
    assert_eq!(t("git status"), "git status");
}

#[test]
fn command_line_names_its_command() {
    assert!(starts_command("lg", "lg"));
    assert!(starts_command("lg --debug", "lg"));
    assert!(starts_command("FOO=1 BAR=x lg", "lg"));
    assert!(starts_command("~/bin/lg", "lg"));
    assert!(!starts_command("git status", "lg"));
    assert!(!starts_command("", ""));
    assert!(!starts_command("lg", ""));
    assert_eq!(
        command_name("TOKEN=s3cret curl -H 'Authorization: x' url"),
        Some("curl")
    );
    assert_eq!(command_name("FOO=1"), None);
}

#[test]
fn title_commands_name_only_the_foreground_program() {
    let programs = thurm_config::builtin_programs();
    let neovim = programs.iter().find(|d| d.id == "neovim").unwrap();
    let fg = thurm_proto::ProcessInfo {
        pid: 1,
        name: "nvim".into(),
        argv: vec!["/nix/store/x-neovim-unwrapped/bin/nvim".into()],
    };
    // A PATH where vim is a link to a wrapper named nvim (as Nix installs Neovim).
    let dir = std::env::temp_dir().join(format!("thurm-names-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("bin")).unwrap();
    std::fs::write(dir.join("nvim"), "#!/bin/sh\n").unwrap();
    std::os::unix::fs::symlink(dir.join("nvim"), dir.join("bin/vim")).unwrap();
    std::fs::write(dir.join("bin/vi"), "#!/bin/sh\n").unwrap();
    let path = dir.join("bin").display().to_string();
    let names = |word| names_program(word, neovim, &fg, "nvim", &programs, Some(&path));
    assert!(names("nvim"));
    assert!(names("vim"));
    // A vi of its own, another program, or a word no program has.
    assert!(!names("vi"));
    assert!(!names("git"));
    assert!(!names("cd"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn client_backlog_counts_bytes() {
    let queue = ClientSendQueue::new();
    let _rx = ClientReceiver {
        queue: queue.clone(),
    };
    let c = Client::new_with_queue(1, queue);
    // A few big outputs are a backlog, not only thousands of messages.
    for _ in 0..70 {
        c.send(ServerMessage::Event(Event::Output {
            pane: 1,
            data: vec![0; 256 * 1024],
        }));
    }
    assert!(c.backlogged() && !c.caught_up());
    c.queued.store(0, Ordering::Relaxed);
    assert!(!c.backlogged());
}

/// A large copy queued for a client counts against the clipboard bytes held, not its output
/// backlog: its panes do not fall back to re-sync because of it.
#[test]
fn a_large_copy_is_no_output_backlog() {
    let dir = std::env::temp_dir().join(format!("thurm-clip-backlog-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let daemon = Daemon::new(
        Config::default(),
        dir.join("s.sock"),
        dir.join("state"),
        Arc::new(AtomicBool::new(false)),
    );
    let (client, _rx) = daemon.add_client();
    client.send(ServerMessage::Event(Event::ClipboardWrite {
        pane: 1,
        id: 1,
        text: Some("x".repeat(thurm_proto::CLIP_MAX)),
    }));
    assert!(!client.backlogged());
    assert_eq!(
        client.clip_queued.load(Ordering::SeqCst),
        thurm_proto::CLIP_MAX
    );
    // An OSC 52 copy, sent to every app and phone, is not the tools' to count: a phone
    // that stops reading must not stop them.
    client.send(ServerMessage::Event(Event::ClipboardStore {
        pane: 1,
        text: "y".repeat(1000),
    }));
    assert_eq!(
        client.clip_queued.load(Ordering::SeqCst),
        thurm_proto::CLIP_MAX
    );
    assert_eq!(
        message_weights(&ServerMessage::Event(Event::ClipboardStore {
            pane: 1,
            text: "x".repeat(4096),
        })),
        (false, 4096)
    );
    assert_eq!(
        message_weights(&ServerMessage::Event(Event::ClipboardWrite {
            pane: 1,
            id: 2,
            text: Some("y".repeat(2048)),
        })),
        (false, 2048)
    );
    assert_eq!(
        message_weights(&ServerMessage::Response {
            id: 3,
            result: Ok(Response::ClipboardData {
                data: vec![0u8; 8192],
            }),
        }),
        (false, 8192)
    );
    assert_eq!(
        message_weights(&ServerMessage::Event(Event::ClipboardSpoolReady {
            pane: 1,
            id: 0,
            bytes: 4096,
            inline: Some("z".repeat(4096)),
        })),
        (false, 4096)
    );
    assert_eq!(
        message_weights(&ServerMessage::Event(Event::ClipboardSpoolReady {
            pane: 1,
            id: 2,
            bytes: 1_000_000,
            inline: None,
        })),
        (false, 256)
    );
    assert_eq!(
        message_weights(&ServerMessage::Response {
            id: 4,
            result: Ok(Response::ClipboardChunk {
                data: vec![1u8; 16384],
                eof: false,
            }),
        }),
        (false, 16384)
    );
    assert_eq!(
        classify_outbound(
            &client,
            &ServerMessage::Event(Event::ClipboardSpoolReady {
                pane: 1,
                id: 2,
                bytes: 1_000_000,
                inline: None,
            }),
            false,
            256,
        ),
        Lane::Normal
    );
    assert_eq!(
        classify_outbound(
            &client,
            &ServerMessage::Response {
                id: 5,
                result: Ok(Response::ClipboardChunk {
                    data: vec![1u8; 4096],
                    eof: true,
                }),
            },
            false,
            4096,
        ),
        Lane::Normal
    );
    assert_eq!(
        classify_outbound(
            &client,
            &ServerMessage::Response {
                id: 6,
                result: Ok(Response::ClipboardChunk {
                    data: vec![1u8; 65 * 1024],
                    eof: false,
                }),
            },
            false,
            65 * 1024,
        ),
        Lane::Bulk
    );
    let _ = std::fs::remove_dir_all(dir);
}

/// Clipboard bytes queued for a client are counted until written, and once its writer has
/// stopped, none are: a send failing after that cannot take the count below zero.
#[test]
fn clipboard_bytes_queued_are_counted_once() {
    let dir = std::env::temp_dir().join(format!("thurm-clip-queued-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let daemon = Daemon::new(
        Config::default(),
        dir.join("s.sock"),
        dir.join("state"),
        Arc::new(AtomicBool::new(false)),
    );
    let (client, rx) = daemon.add_client();
    let data = |n| ServerMessage::Response {
        id: 1,
        result: Ok(Response::ClipboardData { data: vec![0; n] }),
    };
    client.send(data(100));
    client.send(ServerMessage::Event(Event::ClipboardWrite {
        pane: 1,
        id: 2,
        text: Some("x".repeat(30)),
    }));
    assert_eq!(client.clip_queued.load(Ordering::SeqCst), 130);
    let first = rx.recv().unwrap();
    client.clip_written(&first);
    assert_eq!(client.clip_queued.load(Ordering::SeqCst), 30);
    // The writer stops with a message still queued, and a send fails after it.
    drop(rx);
    client.writer_ended();
    client.send(data(50));
    assert_eq!(
        client.clip_queued.load(Ordering::SeqCst),
        0,
        "not wrapped, not 50"
    );
    client.clip_written(&data(10));
    assert_eq!(
        client.clip_queued.load(Ordering::SeqCst),
        0,
        "never below zero"
    );
    let _ = std::fs::remove_dir_all(dir);
}

/// The main loop exits soon after it sees `shutdown`, waiting only for queued replies, so the
/// flag must not go up before the reply to the shutdown request is queued.
#[test]
fn shutdown_reply_is_queued_before_the_flag() {
    let dir = std::env::temp_dir().join(format!("thurm-shutdown-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let daemon = Daemon::new(
        Config::default(),
        dir.join("s.sock"),
        dir.join("state"),
        Arc::new(AtomicBool::new(false)),
    );
    let (client, rx) = daemon.add_client();
    let watcher = {
        let daemon = daemon.clone();
        let client = client.clone();
        std::thread::spawn(move || {
            while !daemon.shutdown.load(Ordering::Acquire) {
                std::hint::spin_loop();
            }
            client.unflushed.load(Ordering::Acquire)
        })
    };
    daemon.handle(&client, 7, Request::Shutdown { kill_panes: false });
    assert!(
        watcher.join().unwrap() > 0,
        "shutdown was visible before its reply"
    );
    assert!(matches!(
        rx.try_recv(),
        Ok(ServerMessage::Response {
            id: 7,
            result: Ok(Response::Ok)
        })
    ));
    let _ = std::fs::remove_dir_all(&dir);
}

/// The last plugin to hear of ports unsubscribes: the watch stops at once, not at its next
/// look (seconds or minutes away).
#[test]
fn the_port_watch_stops_when_its_last_subscriber_leaves() {
    let dir = std::env::temp_dir().join(format!("thurm-ports-leave-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let daemon = Daemon::new(
        Config::default(),
        dir.join("s.sock"),
        dir.join("state"),
        Arc::new(AtomicBool::new(false)),
    );
    let (client, _rx) = daemon.add_client();
    client.ext.store(true, Ordering::SeqCst);
    let ext = |method: &str| Request::Ext {
        method: method.into(),
        params: r#"{"names":["ports_changed"]}"#.into(),
    };
    let wait = |idle: bool| {
        let deadline = Instant::now() + Duration::from_secs(3);
        while daemon.ports.idle() != idle {
            assert!(Instant::now() < deadline, "the watch is not idle={idle}");
            std::thread::sleep(Duration::from_millis(10));
        }
    };
    daemon.handle(&client, 1, ext(thurm_proto::ext::method::EVENTS_SUBSCRIBE));
    wait(false);
    // Its first look is done: the next is the shortest wait away.
    std::thread::sleep(Duration::from_millis(500));
    daemon.handle(
        &client,
        2,
        ext(thurm_proto::ext::method::EVENTS_UNSUBSCRIBE),
    );
    wait(true);
    let _ = std::fs::remove_dir_all(&dir);
}

/// The watch stops as soon as its last subscriber goes without unsubscribing, too.
#[test]
fn the_port_watch_stops_when_its_last_subscriber_goes() {
    let dir = std::env::temp_dir().join(format!("thurm-ports-gone-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let daemon = Daemon::new(
        Config::default(),
        dir.join("s.sock"),
        dir.join("state"),
        Arc::new(AtomicBool::new(false)),
    );
    let (client, _rx) = daemon.add_client();
    client.ext.store(true, Ordering::SeqCst);
    let wait = |idle: bool| {
        let deadline = Instant::now() + Duration::from_secs(3);
        while daemon.ports.idle() != idle {
            assert!(Instant::now() < deadline, "the watch is not idle={idle}");
            std::thread::sleep(Duration::from_millis(10));
        }
    };
    daemon.handle(
        &client,
        1,
        Request::Ext {
            method: thurm_proto::ext::method::EVENTS_SUBSCRIBE.into(),
            params: r#"{"names":["ports_changed"]}"#.into(),
        },
    );
    wait(false);
    // Its first look is done: the next is the shortest wait away.
    std::thread::sleep(Duration::from_millis(500));
    daemon.remove_client(client.id);
    wait(true);
    let _ = std::fs::remove_dir_all(&dir);
}

/// An older version's plain-text scrollback goes at start-up even when sessions are not
/// saved.
#[test]
fn old_scrollback_is_removed_without_persistence() {
    let dir = std::env::temp_dir().join(format!("thurm-old-scrollback-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let old = dir.join("state").join("scrollback");
    std::fs::create_dir_all(&old).unwrap();
    std::fs::write(old.join("3.ansi"), b"export TOKEN=secret\r\n").unwrap();
    let mut config = Config::default();
    config.session.persist = false;
    let daemon = Daemon::new(
        config,
        dir.join("s.sock"),
        dir.join("state"),
        Arc::new(AtomicBool::new(false)),
    );
    assert!(daemon.store.is_none());
    assert!(!old.exists());
    let _ = std::fs::remove_dir_all(&dir);
}

/// Only agent notices go to phones: a program's own notification (OSC 9 / 99 / 777) and a
/// finished command have no state sound and stay on the desktop.
#[test]
fn only_agent_notices_are_pushed() {
    use std::io::{BufRead, BufReader, Read, Write};
    let dir = std::env::temp_dir().join(format!("thurm-push-agent-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let relay = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let (tx, posts) = unbounded();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut len = 0;
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                    break;
                }
                if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    len = v.trim().parse().unwrap_or(0);
                }
            }
            let mut body = vec![0; len];
            let _ = reader.read_exact(&mut body);
            let _ = stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
            let _ = tx.send(String::from_utf8_lossy(&body).into_owned());
        }
    });
    let mut config = Config::default();
    config.push.relay = "https://push.example.net".into();
    let daemon = Daemon::new(
        config,
        dir.join("s.sock"),
        dir.join("state"),
        Arc::new(AtomicBool::new(false)),
    );
    daemon
        .push
        .register(crate::push::Device {
            device: "d1".into(),
            relay,
            secret: "s".repeat(32),
            host: "studio".into(),
            name: "iPhone".into(),
            ..Default::default()
        })
        .unwrap();
    let notify = |pane, sound: Option<&str>| Event::Notify {
        pane,
        title: "Build".into(),
        body: "done".into(),
        permission: None,
        sound: sound.map(str::to_owned),
    };
    daemon.broadcast(notify(1, None), true);
    daemon.broadcast(notify(2, Some("default")), true);
    let body: serde_json::Value =
        serde_json::from_str(&posts.recv_timeout(Duration::from_secs(10)).unwrap()).unwrap();
    assert_eq!(body["pane"], 2, "{body}");
    assert!(
        posts.recv_timeout(Duration::from_millis(500)).is_err(),
        "a program notification was pushed"
    );
    // Both are unread all the same: reading the pane takes either down on the desktops.
    assert!(
        daemon.unread.lock().contains(&1),
        "a program notification is not unread"
    );
    assert!(daemon.unread.lock().contains(&2));
    let _ = std::fs::remove_dir_all(&dir);
}

/// A program's notification is unread until its pane is read, once.
#[test]
fn a_program_notification_is_unread_until_read() {
    let dir = std::env::temp_dir().join(format!("thurm-unread-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let daemon = Daemon::new(
        Config::default(),
        dir.join("s.sock"),
        dir.join("state"),
        Arc::new(AtomicBool::new(false)),
    );
    daemon.broadcast(
        Event::Notify {
            pane: 1,
            title: "make finished".into(),
            body: "after 20s".into(),
            permission: None,
            sound: None,
        },
        true,
    );
    assert!(daemon.unread.lock().contains(&1));
    daemon.pane_read(1);
    assert!(!daemon.unread.lock().contains(&1));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn old_temporary_files_are_pruned() {
    let dir = std::env::temp_dir().join(format!("thurm-prune-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let old = dir.join("old.png");
    let new = dir.join("new.png");
    std::fs::write(&old, "x").unwrap();
    std::fs::write(&new, "x").unwrap();
    let two_days_ago = std::time::SystemTime::now() - Duration::from_secs(2 * 24 * 60 * 60);
    std::fs::File::options()
        .write(true)
        .open(&old)
        .unwrap()
        .set_modified(two_days_ago)
        .unwrap();
    prune_old_files(&dir, Duration::from_secs(24 * 60 * 60));
    assert!(!old.exists() && new.exists());
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn get_pending_prompt_returns_active_prompt_and_none_after_answer() {
    let dir = std::env::temp_dir().join(format!("thurm-get-prompt-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let daemon = Daemon::new(
        Config::default(),
        dir.join("s.sock"),
        dir.join("state"),
        Arc::new(AtomicBool::new(false)),
    );
    let (client, _rx) = daemon.add_client();
    let pane = daemon
        .create_pane(
            CreatePane {
                command: Some(vec!["cat".into()]),
                ..Default::default()
            },
            None,
        )
        .unwrap();

    assert!(matches!(
        daemon
            .dispatch(&client, Request::GetPendingPrompt { pane })
            .unwrap(),
        Response::PendingPrompt(None)
    ));

    {
        let p = daemon.pane(pane).unwrap();
        let mut st = p.state.lock();
        st.agent.saw_foreground(Some(1));
        st.agent.apply_hook(
            Some(1),
            "claude",
            "Claude Code",
            "permission-prompt",
            Some("s1".into()),
            Some("Bash: cargo check".into()),
        );
        st.agent.refresh();
    }

    let resp = daemon
        .dispatch(&client, Request::GetPendingPrompt { pane })
        .unwrap();
    let Response::PendingPrompt(Some(prompt)) = resp else {
        panic!("expected PendingPrompt(Some), got {resp:?}");
    };
    assert_eq!(prompt.pane, pane);
    assert_eq!(prompt.title, "Claude Code");
    assert_eq!(prompt.body, "Bash: cargo check");
    assert_eq!(prompt.request.as_deref(), Some("Bash: cargo check"));

    // Verify Hello advertises CAP_PENDING_PROMPT and NotifyPrompt downgrades for legacy clients.
    let (legacy, legacy_rx) = daemon.add_client();
    legacy.ui.store(true, Ordering::Relaxed);
    let (modern, modern_rx) = daemon.add_client();
    modern.ui.store(true, Ordering::Relaxed);
    let hello = daemon
        .dispatch(
            &modern,
            Request::Hello {
                client: "test".into(),
                version: PROTOCOL_VERSION,
                ui: true,
                capabilities: vec![thurm_proto::CAP_PENDING_PROMPT.into()],
            },
        )
        .unwrap();
    let Response::Hello { capabilities, .. } = hello else {
        panic!("expected Hello");
    };
    assert!(
        capabilities
            .iter()
            .any(|c| c == thurm_proto::CAP_PENDING_PROMPT)
    );
    daemon.broadcast(
        Event::NotifyPrompt {
            pane,
            title: "Claude Code".into(),
            body: "Bash: cargo check".into(),
            permission: Some(prompt.prompt),
            sound: Some("default".into()),
            request: Some("Bash: cargo check".into()),
        },
        true,
    );
    assert!(matches!(
        legacy_rx.try_recv(),
        Ok(ServerMessage::Event(Event::Notify {
            pane: p,
            permission: Some(id),
            ..
        })) if p == pane && id == prompt.prompt
    ));
    assert!(matches!(
        modern_rx.try_recv(),
        Ok(ServerMessage::Event(Event::NotifyPrompt {
            pane: p,
            permission: Some(id),
            request: Some(ref r),
            ..
        })) if p == pane && id == prompt.prompt && r == "Bash: cargo check"
    ));

    assert!(matches!(
        daemon
            .dispatch(
                &client,
                Request::AnswerPermission {
                    pane,
                    prompt: prompt.prompt,
                    allow: true,
                },
            )
            .unwrap(),
        Response::Ok
    ));
    assert!(matches!(
        daemon
            .dispatch(&client, Request::GetPendingPrompt { pane })
            .unwrap(),
        Response::PendingPrompt(None)
    ));

    daemon.close_pane(pane);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn notify_prompt_downgrades_for_legacy_clients_and_get_pending_prompt_answers() {
    let dir = std::env::temp_dir().join(format!("thurm-pending-prompt-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let daemon = Daemon::new(
        Config::default(),
        dir.join("s.sock"),
        dir.join("state"),
        Arc::new(AtomicBool::new(false)),
    );
    let (legacy, legacy_rx) = daemon.add_client();
    legacy.ui.store(true, Ordering::Relaxed);
    let (modern, modern_rx) = daemon.add_client();
    modern.ui.store(true, Ordering::Relaxed);
    modern.pending_prompt.store(true, Ordering::Relaxed);

    // Hello advertises CAP_PENDING_PROMPT.
    let hello = daemon
        .dispatch(
            &modern,
            Request::Hello {
                client: "test".into(),
                version: PROTOCOL_VERSION,
                ui: true,
                capabilities: vec![thurm_proto::CAP_PENDING_PROMPT.into()],
            },
        )
        .unwrap();
    let Response::Hello { capabilities, .. } = hello else {
        panic!("expected Hello");
    };
    assert!(
        capabilities
            .iter()
            .any(|c| c == thurm_proto::CAP_PENDING_PROMPT)
    );

    // NotifyPrompt downgrades to Notify for clients without CAP_PENDING_PROMPT.
    daemon.broadcast(
        Event::NotifyPrompt {
            pane: 3,
            title: "Claude Code".into(),
            body: "Bash: git status".into(),
            permission: Some(7),
            sound: Some("default".into()),
            request: Some("Bash: git status".into()),
        },
        true,
    );
    assert!(matches!(
        legacy_rx.try_recv(),
        Ok(ServerMessage::Event(Event::Notify {
            pane: 3,
            permission: Some(7),
            ..
        }))
    ));
    assert!(matches!(
        modern_rx.try_recv(),
        Ok(ServerMessage::Event(Event::NotifyPrompt {
            pane: 3,
            permission: Some(7),
            request: Some(ref r),
            ..
        })) if r == "Bash: git status"
    ));

    // GetPendingPrompt returns active prompt for a real pane, then None once cleared.
    let pane = daemon
        .create_pane(
            CreatePane {
                command: Some(vec!["cat".into()]),
                ..Default::default()
            },
            None,
        )
        .unwrap();
    {
        let p = daemon.pane(pane).unwrap();
        let mut st = p.state.lock();
        st.agent.saw_foreground(Some(1));
        st.agent.apply_hook(
            Some(1),
            "claude",
            "Claude Code",
            "permission-prompt",
            Some("s1".into()),
            Some("Bash: cargo check".into()),
        );
        st.agent.refresh();
    }
    let resp = daemon
        .dispatch(&modern, Request::GetPendingPrompt { pane })
        .unwrap();
    let Response::PendingPrompt(Some(prompt)) = resp else {
        panic!("expected PendingPrompt(Some)");
    };
    assert_eq!(prompt.pane, pane);
    assert_eq!(prompt.request.as_deref(), Some("Bash: cargo check"));

    {
        let p = daemon.pane(pane).unwrap();
        let mut st = p.state.lock();
        st.agent.user_input();
        st.agent.refresh();
    }
    assert!(matches!(
        daemon
            .dispatch(&modern, Request::GetPendingPrompt { pane })
            .unwrap(),
        Response::PendingPrompt(None)
    ));
    daemon.close_pane(pane);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn push_relay_notice_omits_private_agent_topic() {
    use std::io::{BufRead, BufReader, Read, Write};
    let dir = std::env::temp_dir().join(format!("thurm-push-priv-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let relay = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let (tx, rx) = crossbeam_channel::unbounded::<String>();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut len = 0usize;
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) <= 2 {
                    break;
                }
                if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    len = v.trim().parse().unwrap_or(0);
                }
            }
            let mut body = vec![0u8; len];
            let _ = reader.read_exact(&mut body);
            let _ = stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
            let _ = tx.send(String::from_utf8_lossy(&body).into_owned());
        }
    });

    let mut cfg = Config::default();
    cfg.push.relay = relay.clone();
    let daemon = Daemon::new(
        cfg,
        dir.join("s.sock"),
        dir.join("state"),
        Arc::new(AtomicBool::new(false)),
    );
    daemon
        .push
        .register(crate::push::Device {
            device: "d1".into(),
            relay,
            secret: "s".repeat(32),
            host: "studio".into(),
            name: "iPhone-7f3a".into(),
            ..Default::default()
        })
        .unwrap();

    let pane = daemon
        .create_pane(
            CreatePane {
                command: Some(vec!["cat".into()]),
                ..Default::default()
            },
            None,
        )
        .unwrap();
    let events = {
        let p = daemon.pane(pane).unwrap();
        let mut st = p.state.lock();
        st.info.title = "previous-secret-shell-title".into();
        st.agent.saw_foreground(Some(1));
        st.agent.apply_hook(
            Some(1),
            "claude",
            "Claude Code",
            "session-title",
            Some("s1".into()),
            Some("Deploy API_KEY=supersecret".into()),
        );
        st.agent.apply_hook(
            Some(1),
            "claude",
            "Claude Code",
            "permission-prompt",
            Some("s1".into()),
            Some("Bash: curl -H 'Authorization: Bearer supersecret'".into()),
        );
        let new = st.agent.refresh().flatten();
        daemon.agent_notifications(pane, &st, None, new.as_ref())
    };
    assert!(!events.is_empty());
    for ev in events {
        daemon.broadcast_outgoing(ev, true);
    }

    let raw = rx
        .recv_timeout(Duration::from_secs(10))
        .expect("push posted");
    let json: serde_json::Value = serde_json::from_str(&raw).unwrap();
    assert!(
        json.get("topic").is_none(),
        "relay payload leaked topic: {raw}"
    );
    assert!(
        !raw.contains("supersecret"),
        "relay payload leaked secret: {raw}"
    );
    assert!(
        !raw.contains("previous-secret-shell-title"),
        "relay payload leaked pane title: {raw}"
    );
    assert_eq!(json["body"], "asks for permission");

    daemon.close_pane(pane);
    let _ = std::fs::remove_dir_all(dir);
}

fn test_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("thurm-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn cat_pane(daemon: &Arc<Daemon>) -> PaneId {
    daemon
        .create_pane(
            CreatePane {
                command: Some(vec!["cat".into()]),
                ..Default::default()
            },
            None,
        )
        .unwrap()
}

fn ticket_for(pane: PaneId, ticket: &str, policy: String) -> ResumeTicket {
    ResumeTicket {
        ticket: ticket.to_owned(),
        pane,
        spec: ResumeExecSpec {
            argv: vec!["/bin/true".into()],
            cwd: None,
            require_cwd: false,
            cwd_id: None,
            exe_dirs: Vec::new(),
            env: Vec::new(),
        },
        expires: Instant::now() + Duration::from_secs(60),
        policy,
    }
}

/// A pane command names the configured shell only when it is the same file with the same
/// arguments: another shell of the same name is not interchangeable with it.
#[test]
fn a_shell_of_the_same_name_elsewhere_is_another_command() {
    let dir = test_dir("same-invocation");
    for d in ["a", "b", "c"] {
        std::fs::create_dir_all(dir.join(d)).unwrap();
    }
    let a = dir.join("a/sh");
    let b = dir.join("b/sh");
    std::fs::write(&a, "#!/bin/sh\n").unwrap();
    std::fs::write(&b, "#!/bin/sh\n").unwrap();
    std::os::unix::fs::symlink(&a, dir.join("c/sh")).unwrap();
    let s = |p: &Path| p.display().to_string();
    let a_s = s(&a);
    assert!(same_invocation(std::slice::from_ref(&a_s), &a_s, &[]));
    // The same file by another path.
    assert!(same_invocation(&[s(&dir.join("c/sh"))], &a_s, &[]));
    // The same file by another name (`sh` linked to `bash`): it may run differently.
    std::os::unix::fs::symlink(&a, dir.join("c/bash")).unwrap();
    assert!(!same_invocation(&[s(&dir.join("c/bash"))], &a_s, &[]));
    assert!(!same_invocation(
        std::slice::from_ref(&a_s),
        &s(&dir.join("c/bash")),
        &[]
    ));
    assert!(!same_invocation(&[s(&b)], &a_s, &[]));
    // The configured arguments must come along, and nothing else.
    assert!(!same_invocation(
        std::slice::from_ref(&a_s),
        &a_s,
        &["-l".into()]
    ));
    assert!(same_invocation(
        &[a_s.clone(), "-l".into()],
        &a_s,
        &["-l".into()]
    ));
    assert!(!same_invocation(&[a_s.clone(), "-x".into()], &a_s, &[]));
    assert!(!same_invocation(&[], &a_s, &[]));
    let _ = std::fs::remove_dir_all(dir);
}

/// A resume record's change that fails to save stays to be saved: the next tick retries
/// instead of waiting for the snapshot interval.
#[test]
fn a_resume_save_that_fails_is_retried() {
    let dir = test_dir("resume-save-retry");
    let daemon = Daemon::new(
        Config::default(),
        dir.join("s.sock"),
        dir.join("state"),
        Arc::new(AtomicBool::new(false)),
    );
    assert!(daemon.store.is_some());
    // Nothing can replace a non-empty directory where the snapshot goes.
    std::fs::create_dir_all(dir.join("state/session.json/x")).unwrap();
    daemon.session_dirty.store(false, Ordering::Relaxed);
    assert!(daemon.save_session_now().is_err());
    assert!(daemon.session_dirty.load(Ordering::Relaxed));
    let _ = std::fs::remove_dir_all(dir);
}

/// A ticket is redeemed only under the resume settings it was issued under: a reload that
/// changes them forgets it (and its line to type), and one from another configuration (an
/// upgrade's previous image) is refused.
#[test]
fn resume_tickets_follow_the_resume_settings() {
    let dir = test_dir("ticket-policy");
    let mut cfg = Config::default();
    cfg.session.resume_programs = thurm_config::ResumeProgramsMode::All;
    let daemon = Daemon::new(
        cfg.clone(),
        dir.join("s.sock"),
        dir.join("state"),
        Arc::new(AtomicBool::new(false)),
    );
    let id = cat_pane(&daemon);
    let pane = daemon.pane(id).unwrap();
    let t1 = "a1".repeat(16);
    daemon
        .resume_tickets
        .lock()
        .push(ticket_for(id, &t1, resume_policy(&cfg)));
    pane.state.lock().pending_input = Some((
        Instant::now() + Duration::from_secs(600),
        b" thurmd --exec-resume x\r".to_vec(),
    ));
    // A reload that leaves them alone keeps it.
    daemon.apply_config(cfg.clone());
    assert_eq!(daemon.resume_tickets.lock().len(), 1);
    assert!(pane.state.lock().pending_input.is_some());
    let mut off = cfg.clone();
    off.session.resume_programs = thurm_config::ResumeProgramsMode::Off;
    daemon.apply_config(off.clone());
    assert!(daemon.resume_tickets.lock().is_empty());
    assert!(pane.state.lock().pending_input.is_none());
    // Redeemed from the pane itself: its `cat` stands for the shell's helper.
    let (client, _rx) = daemon.add_client();
    *client.peer_pid.lock() = pane.state.lock().info.pid;
    let got = daemon.dispatch(&client, Request::TakeResume { ticket: t1 });
    assert!(got.is_err(), "{got:?}");

    // Issued under other settings than these: refused when redeemed.
    let t2 = "b2".repeat(16);
    daemon
        .resume_tickets
        .lock()
        .push(ticket_for(id, &t2, resume_policy(&cfg)));
    let got = daemon.dispatch(&client, Request::TakeResume { ticket: t2 });
    assert!(
        matches!(&got, Err(e) if e.contains("settings changed")),
        "{got:?}"
    );
    // Under these settings: redeemed.
    let t3 = "c3".repeat(16);
    daemon
        .resume_tickets
        .lock()
        .push(ticket_for(id, &t3, resume_policy(&off)));
    let got = daemon.dispatch(&client, Request::TakeResume { ticket: t3 });
    assert!(matches!(&got, Ok(Response::Text(_))), "{got:?}");
    daemon.close_pane(id);
    let _ = std::fs::remove_dir_all(dir);
}

/// A resume ticket is redeemed only from its own pane: a process on another terminal, one
/// on none (a socket forwarded over SSH comes from `sshd`) or an unknown one is refused,
/// and the ticket stays for the pane's shell.
#[test]
fn a_resume_ticket_is_redeemed_only_from_its_pane() {
    let dir = test_dir("ticket-pane");
    let daemon = Daemon::new(
        Config::default(),
        dir.join("s.sock"),
        dir.join("state"),
        Arc::new(AtomicBool::new(false)),
    );
    let id = cat_pane(&daemon);
    let other = cat_pane(&daemon);
    let ticket = "f6".repeat(16);
    let policy = resume_policy(&daemon.config.read());
    daemon
        .resume_tickets
        .lock()
        .push(ticket_for(id, &ticket, policy));
    let take = |client: &Arc<Client>| {
        daemon.dispatch(
            client,
            Request::TakeResume {
                ticket: ticket.clone(),
            },
        )
    };
    let refused = |got: &Result<Response, String>| matches!(got, Err(e) if e == "not allowed");
    let (unknown, _rx) = daemon.add_client();
    assert!(refused(&take(&unknown)));
    let (elsewhere, _rx2) = daemon.add_client();
    *elsewhere.peer_pid.lock() = daemon.pane(other).unwrap().state.lock().info.pid;
    assert!(refused(&take(&elsewhere)));
    let (no_terminal, _rx3) = daemon.add_client();
    *no_terminal.peer_pid.lock() = Some(std::process::id());
    if crate::procinfo::controlling_tty(std::process::id()).is_none() {
        assert!(refused(&take(&no_terminal)));
    }
    assert_eq!(daemon.resume_tickets.lock().len(), 1);
    let (in_pane, _rx4) = daemon.add_client();
    *in_pane.peer_pid.lock() = daemon.pane(id).unwrap().state.lock().info.pid;
    let got = take(&in_pane);
    assert!(matches!(&got, Ok(Response::Text(_))), "{got:?}");
    for p in [id, other] {
        daemon.close_pane(p);
    }
    let _ = std::fs::remove_dir_all(dir);
}

/// The resume records hold programs' arguments (credentials too): only the `thurm` CLI of
/// this user on this machine may list them; not a tailnet or mobile client, nor a same-user
/// connection from another program (an SSH socket forward comes from `sshd`).
#[test]
fn resume_records_are_for_the_local_cli_only() {
    use std::path::Path;
    assert!(is_cli_executable(Path::new("/usr/local/bin/thurm")));
    assert!(is_cli_executable(Path::new(
        "/Applications/Thurm.app/Contents/MacOS/thurm"
    )));
    assert!(!is_cli_executable(Path::new("/usr/sbin/sshd")));
    assert!(!is_cli_executable(Path::new("/usr/libexec/sshd-session")));
    assert!(!is_cli_executable(Path::new("/opt/thurm/thurmd")));

    let dir = test_dir("records-local");
    let daemon = Daemon::new(
        Config::default(),
        dir.join("s.sock"),
        dir.join("state"),
        Arc::new(AtomicBool::new(false)),
    );
    let records =
        |client: &Arc<Client>| daemon.dispatch(client, Request::ResumeRecords { pane: None });
    let refused = |got: &Result<Response, String>| matches!(got, Err(e) if e == "not allowed");
    // A local peer whose process is unknown, or is not the CLI (this test binary).
    let (unknown, _rx) = daemon.add_client();
    assert!(refused(&records(&unknown)));
    let (other, _rx2) = daemon.add_client();
    *other.peer_pid.lock() = Some(std::process::id());
    assert!(refused(&records(&other)));
    // A tailnet caller, whatever its process.
    let (remote, _rx3) = daemon.add_client();
    *remote.principal.lock() = Some(thurm_proto::Principal {
        kind: thurm_proto::PrincipalKind::Tailscale,
        ..Default::default()
    });
    *remote.peer_pid.lock() = Some(std::process::id());
    assert!(refused(&records(&remote)));
    let _ = std::fs::remove_dir_all(dir);
}

/// An upgrade hands over no pending resume: the next image only notes it as skipped. They
/// stay pending here, untouched while the panes are handed over, so an upgrade that gives
/// up after capturing them leaves them to resume as before.
#[test]
fn pending_resumes_stay_here_and_are_not_handed_over() {
    let dir = test_dir("upgrade-resumes");
    let daemon = Daemon::new(
        Config::default(),
        dir.join("s.sock"),
        dir.join("state"),
        Arc::new(AtomicBool::new(false)),
    );
    let waiting = cat_pane(&daemon);
    let ticketed = cat_pane(&daemon);
    let plain = cat_pane(&daemon);
    assert!(!daemon.resumes_pending());
    // An expired ticket waits for nothing.
    let mut stale = ticket_for(plain, &"e5".repeat(16), String::new());
    stale.expires = Instant::now();
    daemon.resume_tickets.lock().push(stale);
    assert!(!daemon.resumes_pending());
    let due = Instant::now();
    daemon.pane(waiting).unwrap().state.lock().pending_input = Some((due, b"x\r".to_vec()));
    let policy = resume_policy(&daemon.config.read());
    daemon
        .resume_tickets
        .lock()
        .push(ticket_for(ticketed, &"d4".repeat(16), policy));
    assert!(daemon.resumes_pending());

    daemon.set_handing_over(true);
    let h = daemon.handoff(-1, false, None);
    let mut skipped = h.resumes_skipped.clone();
    skipped.sort_unstable();
    assert_eq!(skipped, vec![waiting, ticketed]);
    // Nothing resumes here meanwhile: the due line stays untyped.
    let pane = daemon.pane(waiting).unwrap();
    daemon.type_pending_input(&pane, &mut pane.state.lock());
    let line = Some((due, b"x\r".to_vec()));
    assert_eq!(pane.state.lock().pending_input, line);

    // A redemption meanwhile waits for the outcome, however long the hand-off takes.
    let (client, _rx) = daemon.add_client();
    *client.peer_pid.lock() = daemon.pane(ticketed).unwrap().state.lock().info.pid;
    std::thread::scope(|s| {
        let redeem = s.spawn(|| {
            daemon.dispatch(
                &client,
                Request::TakeResume {
                    ticket: "d4".repeat(16),
                },
            )
        });
        std::thread::sleep(Duration::from_millis(300));
        assert!(!redeem.is_finished());
        let tickets = daemon.resume_tickets.lock();
        assert!(tickets.iter().any(|t| t.pane == ticketed));
        drop(tickets);

        // The upgrade gave up: the redemption goes on, and the rest is serviced again.
        daemon.set_handing_over(false);
        let got = redeem.join().unwrap();
        assert!(matches!(&got, Ok(Response::Text(_))), "{got:?}");
    });
    let tickets = daemon.resume_tickets.lock();
    assert!(!tickets.iter().any(|t| t.pane == ticketed));
    drop(tickets);
    assert!(daemon.resumes_pending());
    daemon.type_pending_input(&pane, &mut pane.state.lock());
    {
        // `cat` is no shell: the line waits for one.
        let st = pane.state.lock();
        assert_eq!(st.pending_waits, 1);
        assert!(st.pending_input.as_ref().is_some_and(|(d, _)| *d > due));
    }
    for id in [waiting, ticketed, plain] {
        daemon.close_pane(id);
    }
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn subscribe_agent_streams_transcript_without_taking_size_owner() {
    use std::io::Write;
    let dir = std::env::temp_dir().join(format!("thurm-agent-stream-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let transcript = dir.join("session.jsonl");
    std::fs::write(
        &transcript,
        concat!(
            r#"{"type":"user","isSidechain":false,"message":{"role":"user","content":"Hello agent"}}"#, "\n",
            r#"{"type":"assistant","isSidechain":false,"message":{"role":"assistant","content":[{"type":"text","text":"Hi there!"}]}}"#, "\n",
        ),
    )
    .unwrap();

    let daemon = Daemon::new(
        Config::default(),
        dir.join("thurmd.sock"),
        dir.join("state"),
        Arc::new(AtomicBool::new(false)),
    );
    let pane = daemon
        .create_pane(
            CreatePane {
                command: Some(vec!["/bin/sleep".into(), "30".into()]),
                cwd: Some(dir.to_string_lossy().into_owned()),
                ..Default::default()
            },
            None,
        )
        .unwrap();

    // Desktop owns the pane size first.
    let (desktop, _drx) = daemon.add_client();
    let _ = daemon
        .dispatch(
            &desktop,
            Request::Hello {
                client: "desktop".into(),
                version: PROTOCOL_VERSION,
                ui: true,
                capabilities: vec![
                    thurm_proto::CAP_ACTIVE_SIZE.into(),
                    thurm_proto::CAP_PANE_OWNER.into(),
                ],
            },
        )
        .unwrap();
    let _ = daemon
        .dispatch(
            &desktop,
            Request::OwnPanes {
                panes: vec![pane],
                mode: thurm_proto::OwnMode::Take,
            },
        )
        .unwrap();
    let _ = daemon
        .dispatch(
            &desktop,
            Request::Resize {
                pane,
                size: PaneSize {
                    cols: 140,
                    rows: 40,
                    cell_width: 8,
                    cell_height: 16,
                },
            },
        )
        .unwrap();

    // Hook attaches transcript path & Done status.
    let _ = daemon
        .dispatch(
            &desktop,
            Request::AgentHook {
                pane,
                agent: "claude".into(),
                event: "session-start".into(),
                session_id: Some("sess-42".into()),
                message: None,
                transcript_path: Some(transcript.to_string_lossy().into_owned()),
                pgrp: None,
            },
        )
        .unwrap();
    let _ = daemon
        .dispatch(
            &desktop,
            Request::AgentHook {
                pane,
                agent: "claude".into(),
                event: "stop".into(),
                session_id: Some("sess-42".into()),
                message: None,
                transcript_path: Some(transcript.to_string_lossy().into_owned()),
                pgrp: None,
            },
        )
        .unwrap();

    // Mobile connects with CAP_AGENT_STREAM and subscribes to the agent stream.
    let (mobile, mrx) = daemon.add_client();
    let Response::Hello { capabilities, .. } = daemon
        .dispatch(
            &mobile,
            Request::Hello {
                client: "ios".into(),
                version: PROTOCOL_VERSION,
                ui: false,
                capabilities: vec![
                    thurm_proto::CAP_MOBILE.into(),
                    thurm_proto::CAP_PANE_OWNER.into(),
                    thurm_proto::CAP_AGENT_STREAM.into(),
                ],
            },
        )
        .unwrap()
    else {
        panic!("expected Hello");
    };
    assert!(
        capabilities
            .iter()
            .any(|c| c == thurm_proto::CAP_AGENT_STREAM)
    );
    assert!(capabilities.iter().any(|c| c == thurm_proto::CAP_GIT_DIFF));

    let Response::AgentStream(snap) = daemon
        .dispatch(
            &mobile,
            Request::SubscribeAgent {
                pane,
                limit: Some(1),
            },
        )
        .unwrap()
    else {
        panic!("expected AgentStream");
    };
    assert!(snap.supported);
    assert_eq!(snap.agent_kind.as_deref(), Some("claude"));
    assert_eq!(snap.session_id.as_deref(), Some("sess-42"));
    assert_eq!(snap.items.len(), 1);
    assert_eq!(snap.items[0].seq, 2);
    assert!(snap.has_more);

    // Desktop still owns the pane size (SubscribeAgent did NOT steal OwnPanes!).
    {
        let p = daemon.pane(pane).unwrap();
        let st = p.state.lock();
        assert_eq!(st.size_owner, Some(desktop.id));
        assert_eq!(st.size_claimed_by, Some(desktop.id));
    }

    // Load older history upward.
    let Response::AgentStream(older) = daemon
        .dispatch(
            &mobile,
            Request::AgentStreamPage {
                pane,
                before_seq: Some(2),
                limit: Some(10),
            },
        )
        .unwrap()
    else {
        panic!("expected AgentStream page");
    };
    assert_eq!(older.items.len(), 1);
    assert_eq!(older.items[0].seq, 1);
    assert!(!older.has_more);

    // Drain any prior events (e.g. PaneInfo from Done->Idle acknowledge).
    while mrx.try_recv().is_ok() {}

    // Append a new assistant entry and fire a hook: mobile receives an incremental delta.
    {
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&transcript)
            .unwrap();
        writeln!(
            f,
            r#"{{"type":"assistant","isSidechain":false,"message":{{"role":"assistant","content":[{{"type":"text","text":"Next reply"}}]}}}}"#
        )
        .unwrap();
    }
    let _ = daemon
        .dispatch(
            &desktop,
            Request::AgentHook {
                pane,
                agent: "claude".into(),
                event: "stop".into(),
                session_id: Some("sess-42".into()),
                message: None,
                transcript_path: None,
                pgrp: None,
            },
        )
        .unwrap();
    let mut got_delta = None;
    while let Ok(msg) = mrx.try_recv() {
        if let ServerMessage::Event(Event::AgentStream(delta)) = msg {
            got_delta = Some(delta);
        }
    }
    let delta = got_delta.expect("expected live AgentStream delta");
    assert!(!delta.reset);
    assert_eq!(delta.items.len(), 1);
    assert_eq!(delta.items[0].seq, 3);

    // Unsubscribe removes the subscriber while keeping the cached stream warm until TTL.
    assert!(matches!(
        daemon.dispatch(&mobile, Request::UnsubscribeAgent { pane }),
        Ok(Response::Ok)
    ));
    {
        let p = daemon.pane(pane).unwrap();
        assert!(p.state.lock().agent_subscribers.is_empty());
        assert!(p.agent_stream.lock().is_some());
        // Expire the cache and verify the sweep reclaims it cleanly.
        if let Some(cached) = p.agent_stream.lock().as_mut() {
            cached.last_used = Instant::now() - AGENT_STREAM_CACHE_TTL - Duration::from_secs(1);
        }
        sweep_expired_agent_stream(&p);
        assert!(p.agent_stream.lock().is_none());
    }

    // Unsubscribed AgentStreamPage warms the cache rather than discarding it each page.
    let Response::AgentStream(page_unsub) = daemon
        .dispatch(
            &mobile,
            Request::AgentStreamPage {
                pane,
                before_seq: Some(3),
                limit: Some(1),
            },
        )
        .unwrap()
    else {
        panic!("expected unsubscribed AgentStream page");
    };
    assert_eq!(page_unsub.items.len(), 1);
    assert_eq!(page_unsub.items[0].seq, 2);
    {
        let p = daemon.pane(pane).unwrap();
        assert!(p.agent_stream.lock().is_some());
    }

    daemon.close_pane(pane);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn ext_ui_and_forwards_remain_false_when_client_socket_is_none() {
    let dir = std::env::temp_dir().join(format!("thurm-ext-ui-none-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let daemon = Daemon::new(
        Config::default(),
        dir.join("s.sock"),
        dir.join("state"),
        Arc::new(AtomicBool::new(false)),
    );
    let (client, _rx) = daemon.add_client();
    assert!(client.socket.lock().is_none());
    let resp = daemon
        .dispatch(
            &client,
            Request::Hello {
                client: "desktop".into(),
                version: PROTOCOL_VERSION,
                ui: true,
                capabilities: vec![
                    thurm_proto::CAP_EXT_UI.into(),
                    thurm_proto::CAP_EXT_FORWARDS.into(),
                ],
            },
        )
        .unwrap();
    assert!(matches!(resp, Response::Hello { .. }));
    assert!(!client.ext_ui.load(Ordering::Relaxed));
    assert!(!client.ext_forwards.load(Ordering::Relaxed));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn tailnet_principal_is_denied_privileged_requests_but_allowed_safe_requests() {
    let dir = std::env::temp_dir().join(format!("thurm-tailnet-auth-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let daemon = Daemon::new(
        Config::default(),
        dir.join("s.sock"),
        dir.join("state"),
        Arc::new(AtomicBool::new(false)),
    );
    let (client, rx) = daemon.add_client();
    *client.principal.lock() = Some(thurm_proto::Principal {
        kind: thurm_proto::PrincipalKind::Tailscale,
        display: "remote@example.com".into(),
        user_id: Some(99),
        ..Default::default()
    });

    let denied = || {
        vec![
            Request::RunCommand {
                name: "build".into(),
                pane: None,
            },
            Request::SetSetting {
                key: "font.size".into(),
                value: "14".into(),
            },
            Request::SetTheme {
                spec: "dark:catppuccin-mocha".into(),
            },
            Request::ReloadConfig,
            Request::Shutdown { kill_panes: true },
            Request::RevokePhone {
                name: "iPhone".into(),
            },
            Request::TailscaleStatus,
            Request::TailscaleEnable {
                hostname: None,
                allow_tailnet_members: false,
                advertise_tags: vec![],
                auth_key: None,
            },
            Request::TailscaleDisable,
            Request::TailscaleLogin,
            Request::TailscaleLogout,
            Request::TailscaleRename {
                hostname: "evil".into(),
            },
        ]
    };

    for req in denied() {
        assert!(
            daemon.dispatch(&client, req).is_err(),
            "dispatch should deny tailnet privileged request"
        );
    }
    assert!(!daemon.shutdown.load(Ordering::Acquire));

    for (i, req) in [
        Request::Shutdown { kill_panes: true },
        Request::RevokePhone {
            name: "iPhone".into(),
        },
        Request::TailscaleEnable {
            hostname: None,
            allow_tailnet_members: false,
            advertise_tags: vec![],
            auth_key: None,
        },
        Request::TailscaleDisable,
        Request::TailscaleLogin,
        Request::TailscaleLogout,
        Request::TailscaleRename {
            hostname: "evil".into(),
        },
    ]
    .into_iter()
    .enumerate()
    {
        let id = (i + 1) as u64;
        daemon.handle(&client, id, req);
        let msg = rx
            .recv_timeout(Duration::from_secs(2))
            .expect("handle reply");
        assert!(
            matches!(msg, ServerMessage::Response { id: got, result: Err(_) } if got == id),
            "expected Err response for id {id}, got {msg:?}"
        );
    }
    assert!(!daemon.shutdown.load(Ordering::Acquire));

    // Legitimate tailnet requests continue to succeed.
    assert!(matches!(
        daemon.dispatch(&client, Request::Ping),
        Ok(Response::Ok)
    ));
    assert!(matches!(
        daemon.dispatch(&client, Request::ListPanes),
        Ok(Response::Panes(_))
    ));
    assert!(matches!(
        daemon.dispatch(&client, Request::Whoami),
        Ok(Response::Whoami(p)) if p.kind == thurm_proto::PrincipalKind::Tailscale
    ));

    // Extension API settings.get and SetSetting via ext request must fail closed over tailnet.
    assert!(
        daemon
            .ext_call(
                &client,
                thurm_proto::ext::method::SETTINGS_GET,
                serde_json::json!({ "key": "window.focus_follows_mouse" })
            )
            .is_err()
    );
    assert!(
        daemon
            .ext_call(
                &client,
                thurm_proto::ext::method::REQUEST,
                serde_json::json!({ "request": { "SetSetting": { "key": "window.focus_follows_mouse", "value": "true" } } })
            )
            .is_err()
    );

    // Local client succeeds for settings.get and fails cleanly on invalid key.
    let (local_client, _) = daemon.add_client();
    let got = daemon
        .ext_call(
            &local_client,
            thurm_proto::ext::method::SETTINGS_GET,
            serde_json::json!({ "key": "window.focus_follows_mouse" }),
        )
        .unwrap();
    assert_eq!(got["value"], serde_json::json!(false));
    assert!(
        daemon
            .ext_call(
                &local_client,
                thurm_proto::ext::method::SETTINGS_GET,
                serde_json::json!({ "key": "window.does_not_exist" }),
            )
            .is_err()
    );

    // Tailnet caller cannot register arbitrary loopback HTTP relays even in test mode.
    daemon.push.set_enabled(true);
    assert!(
        daemon
            .dispatch(
                &client,
                Request::RegisterPushDevice {
                    device: "d-remote".into(),
                    relay: "http://127.0.0.1:8080".into(),
                    secret: "s".repeat(32),
                    host: "studio".into(),
                    name: "Phone".into(),
                }
            )
            .is_err()
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn subscribe_agent_and_page_broadcast_sync_deltas_and_order_snapshot_before_live_deltas() {
    use std::io::Write;
    let dir = std::env::temp_dir().join(format!("thurm-stream-order-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let transcript = dir.join("claude.jsonl");
    std::fs::write(
        &transcript,
        "{\"type\":\"user\",\"isSidechain\":false,\"message\":{\"role\":\"user\",\"content\":\"one\"}}\n",
    )
    .unwrap();

    let daemon = Daemon::new(
        Config::default(),
        dir.join("s.sock"),
        dir.join("state"),
        Arc::new(AtomicBool::new(false)),
    );
    let pane = daemon
        .create_pane(
            CreatePane {
                command: Some(vec!["cat".into()]),
                ..Default::default()
            },
            None,
        )
        .unwrap();
    let (desktop, _) = daemon.add_client();
    daemon
        .dispatch(
            &desktop,
            Request::AgentHook {
                pane,
                agent: "claude".into(),
                event: "session-start".into(),
                session_id: Some("sess-order".into()),
                message: None,
                transcript_path: Some(transcript.to_string_lossy().into_owned()),
                pgrp: None,
            },
        )
        .unwrap();

    let (sub1, rx1) = daemon.add_client();
    sub1.agent_stream.store(true, Ordering::Relaxed);
    let Response::AgentStream(snap1) = daemon
        .dispatch(
            &sub1,
            Request::SubscribeAgent {
                pane,
                limit: Some(10),
            },
        )
        .unwrap()
    else {
        panic!("expected AgentStream snapshot");
    };
    assert_eq!(snap1.items.len(), 1);
    while rx1.try_recv().is_ok() {}

    // Append line 2, then a second client calls SubscribeAgent: sub1 must receive delta for seq 2.
    {
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&transcript)
            .unwrap();
        writeln!(
            f,
            r#"{{"type":"assistant","isSidechain":false,"message":{{"role":"assistant","content":[{{"type":"text","text":"two"}}]}}}}"#
        )
        .unwrap();
    }
    let (sub2, rx2) = daemon.add_client();
    sub2.agent_stream.store(true, Ordering::Relaxed);
    daemon.handle(
        &sub2,
        42,
        Request::SubscribeAgent {
            pane,
            limit: Some(10),
        },
    );
    let reply2 = rx2
        .recv_timeout(Duration::from_secs(2))
        .expect("sub2 SubscribeAgent reply");
    assert!(matches!(
        reply2,
        ServerMessage::Response {
            id: 42,
            result: Ok(Response::AgentStream(ref s))
        } if s.items.len() == 2 && s.items[1].seq == 2
    ));
    let delta_to_sub1 = loop {
        match rx1.recv_timeout(Duration::from_secs(2)) {
            Ok(ServerMessage::Event(Event::AgentStream(d))) => break d,
            Ok(_) => continue,
            Err(e) => panic!("sub1 did not receive delta from sub2 SubscribeAgent: {e}"),
        }
    };
    assert_eq!(delta_to_sub1.items.len(), 1);
    assert_eq!(delta_to_sub1.items[0].seq, 2);
    // sub2 already received seq 2 in its snapshot, so it must NOT get a duplicate delta.
    assert!(rx2.try_recv().is_err());

    // Append line 3, then call AgentStreamPage: ALL subscribers (including requester) get delta 3.
    {
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&transcript)
            .unwrap();
        writeln!(
            f,
            r#"{{"type":"user","isSidechain":false,"message":{{"role":"user","content":"three"}}}}"#
        )
        .unwrap();
    }
    let Response::AgentStream(page) = daemon
        .dispatch(
            &sub2,
            Request::AgentStreamPage {
                pane,
                before_seq: Some(2),
                limit: Some(10),
            },
        )
        .unwrap()
    else {
        panic!("expected AgentStream page");
    };
    assert_eq!(page.items.len(), 1);
    assert_eq!(page.items[0].seq, 1);
    for (label, rx) in [("sub1", &rx1), ("sub2", &rx2)] {
        let d = loop {
            match rx.recv_timeout(Duration::from_secs(2)) {
                Ok(ServerMessage::Event(Event::AgentStream(d))) => break d,
                Ok(_) => continue,
                Err(e) => panic!("{label} missing delta from AgentStreamPage: {e}"),
            }
        };
        assert_eq!(d.items.len(), 1);
        assert_eq!(d.items[0].seq, 3);
    }

    // Verify snapshot precedes live delta even when push_agent_stream_delta races with SubscribeAgent.
    let p = daemon.pane(pane).unwrap();
    let (sub3, rx3) = daemon.add_client();
    sub3.agent_stream.store(true, Ordering::Relaxed);
    let guard = p.agent_stream.lock();
    daemon.handle(
        &sub3,
        99,
        Request::SubscribeAgent {
            pane,
            limit: Some(10),
        },
    );
    {
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&transcript)
            .unwrap();
        writeln!(
            f,
            r#"{{"type":"assistant","isSidechain":false,"message":{{"role":"assistant","content":[{{"type":"text","text":"four"}}]}}}}"#
        )
        .unwrap();
    }
    let pusher = {
        let daemon = daemon.clone();
        let p = p.clone();
        std::thread::spawn(move || daemon.push_agent_stream_delta(&p, false))
    };
    std::thread::sleep(Duration::from_millis(30));
    drop(guard);
    pusher.join().unwrap();

    // Wait for SubscribeAgent's snapshot response first (asserting no live delta raced ahead of it),
    // so appending line 5 below is guaranteed to run after `sub3` is registered as a subscriber.
    let mut saw_snap = false;
    let mut saw_delta_after_snap = false;
    let snap_deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < snap_deadline && !saw_snap {
        match rx3.recv_timeout(Duration::from_millis(200)) {
            Ok(ServerMessage::Response {
                id: 99,
                result: Ok(Response::AgentStream(_)),
            }) => {
                saw_snap = true;
            }
            Ok(ServerMessage::Event(Event::AgentStream(_))) => {
                panic!("received Event::AgentStream before Response::AgentStream snapshot");
            }
            Ok(_) => {}
            Err(_) => {}
        }
    }
    assert!(saw_snap, "timed out waiting for SubscribeAgent snapshot");

    // Append line 5 after SubscribeAgent has registered `sub3` and push again.
    {
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&transcript)
            .unwrap();
        writeln!(
            f,
            r#"{{"type":"user","isSidechain":false,"message":{{"role":"user","content":"five"}}}}"#
        )
        .unwrap();
    }
    daemon.push_agent_stream_delta(&p, false);

    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline && !saw_delta_after_snap {
        match rx3.recv_timeout(Duration::from_millis(200)) {
            Ok(ServerMessage::Event(Event::AgentStream(_))) => {
                saw_delta_after_snap = true;
            }
            Ok(_) => {}
            Err(_) => {}
        }
    }
    assert!(saw_snap && saw_delta_after_snap);

    daemon.close_pane(pane);
    let _ = std::fs::remove_dir_all(dir);
}

fn run_subscribe_agent_v2_streaming_check(assert_under_50ms: bool) {
    use std::io::Write;
    let dir = std::env::temp_dir().join(format!(
        "thurm-agent-stream-v2-fast-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let transcript = dir.join("sess-fast.jsonl");

    let daemon = Daemon::new(
        Config::default(),
        dir.join("test.sock"),
        dir.clone(),
        Arc::new(AtomicBool::new(false)),
    );
    let pane = daemon
        .create_pane(
            CreatePane {
                command: Some(vec!["/bin/cat".into()]),
                ..Default::default()
            },
            None,
        )
        .unwrap();

    // Hook transcript path BEFORE the file exists on disk; monitor() is NOT running.
    let (hook_client, _hrx) = daemon.add_client();
    daemon
        .dispatch(
            &hook_client,
            Request::AgentHook {
                pane,
                agent: "claude".into(),
                event: "session-start".into(),
                session_id: Some("sess-fast".into()),
                message: None,
                transcript_path: Some(transcript.to_string_lossy().into_owned()),
                pgrp: None,
            },
        )
        .unwrap();

    let (sub1, rx1) = daemon.add_client();
    let _ = daemon
        .dispatch(
            &sub1,
            Request::Hello {
                version: thurm_proto::PROTOCOL_VERSION,
                client: "ios-fast".into(),
                ui: true,
                capabilities: vec![
                    thurm_proto::CAP_AGENT_STREAM.into(),
                    thurm_proto::CAP_AGENT_MEDIA.into(),
                ],
            },
        )
        .unwrap();

    let Response::AgentStreamV2(snap) = daemon
        .dispatch(
            &sub1,
            Request::SubscribeAgentV2 {
                pane,
                limit: Some(50),
            },
        )
        .unwrap()
    else {
        panic!("expected AgentStreamV2 snapshot");
    };
    assert!(snap.supported);
    assert!(snap.items.is_empty());
    assert_eq!(daemon.transcript_watcher.watched_pane_count(), 1);
    while rx1.try_recv().is_ok() {}

    let recv_delta_v2 =
        |rx: &ClientReceiver, expected_seq: u64| -> (thurm_proto::AgentStreamV2Delta, Instant) {
            let deadline = Instant::now() + Duration::from_secs(2);
            loop {
                let rem = deadline.saturating_duration_since(Instant::now());
                match rx.recv_timeout(rem) {
                    Ok(ServerMessage::Event(Event::AgentStreamV2(delta)))
                        if delta.items.iter().any(|it| it.seq == expected_seq) =>
                    {
                        return (delta, Instant::now());
                    }
                    Ok(_) => continue,
                    Err(e) => {
                        panic!("timed out waiting for AgentStreamV2 seq {expected_seq}: {e}")
                    }
                }
            }
        };

    // 1) File creation triggers Event::AgentStreamV2 (no monitor tick!).
    let t_create = Instant::now();
    std::fs::write(
        &transcript,
        "{\"type\":\"user\",\"isSidechain\":false,\"message\":{\"role\":\"user\",\"content\":\"hello fast\"}}\n",
    )
    .unwrap();
    let (delta1, seen1) = recv_delta_v2(&rx1, 1);
    let create_latency = seen1.duration_since(t_create);
    assert!(!delta1.reset);
    if assert_under_50ms {
        assert!(
            create_latency < Duration::from_millis(50),
            "file creation AgentStreamV2 latency exceeded 50ms: {create_latency:?}"
        );
    }

    // 2) Multiple consecutive JSONL appends each deliver via the OS watcher.
    let lines = [
        r#"{"type":"assistant","isSidechain":false,"message":{"role":"assistant","content":[{"type":"text","text":"reply one"}]}}"#,
        r#"{"type":"user","isSidechain":false,"message":{"role":"user","content":"follow up"}}"#,
        r#"{"type":"assistant","isSidechain":false,"message":{"role":"assistant","content":[{"type":"text","text":"reply two"}]}}"#,
    ];
    let mut append_latencies = Vec::with_capacity(lines.len());
    for (idx, line) in lines.iter().enumerate() {
        let expected_seq = (idx as u64) + 2;
        let t_append = Instant::now();
        {
            let mut f = std::fs::OpenOptions::new()
                .append(true)
                .open(&transcript)
                .unwrap();
            writeln!(f, "{line}").unwrap();
        }
        let (delta, seen) = recv_delta_v2(&rx1, expected_seq);
        let latency = seen.duration_since(t_append);
        assert!(!delta.reset);
        if assert_under_50ms {
            assert!(
                latency < Duration::from_millis(50),
                "append seq {expected_seq} latency exceeded 50ms: {latency:?}"
            );
        }
        append_latencies.push(latency);
    }

    // 3) Atomic file rotation (temp file + rename) triggers reset delta and re-registers new inode.
    let tmp = dir.join("sess-fast.jsonl.tmp");
    std::fs::write(
        &tmp,
        "{\"type\":\"user\",\"isSidechain\":false,\"message\":{\"role\":\"user\",\"content\":\"rotated\"}}\n",
    )
    .unwrap();
    let t_rotate = Instant::now();
    std::fs::rename(&tmp, &transcript).unwrap();
    let (rot_delta, seen_rot) = recv_delta_v2(&rx1, 1);
    let rotate_latency = seen_rot.duration_since(t_rotate);
    assert!(rot_delta.reset, "rotation should emit a reset delta");
    if assert_under_50ms {
        assert!(
            rotate_latency < Duration::from_millis(50),
            "rotation AgentStreamV2 latency exceeded 50ms: {rotate_latency:?}"
        );
    }

    daemon.transcript_watcher.flush();
    let t_post_rot = Instant::now();
    {
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&transcript)
            .unwrap();
        writeln!(
            f,
            r#"{{"type":"assistant","isSidechain":false,"message":{{"role":"assistant","content":[{{"type":"text","text":"after rotation"}}]}}}}"#
        )
        .unwrap();
    }
    let (_, seen_post) = recv_delta_v2(&rx1, 2);
    let post_rot_latency = seen_post.duration_since(t_post_rot);
    if assert_under_50ms {
        assert!(
            post_rot_latency < Duration::from_millis(50),
            "post-rotation append latency exceeded 50ms: {post_rot_latency:?}"
        );
    }

    eprintln!(
        "measured AgentStreamV2 latencies: create={create_latency:?}, appends={append_latencies:?}, rotate={rotate_latency:?}, post_rotate={post_rot_latency:?}"
    );

    // 4) Unwatch triggers only when the LAST subscriber unsubscribes, and on pane close.
    let (sub2, _rx2) = daemon.add_client();
    sub2.agent_stream.store(true, Ordering::Relaxed);
    let _ = daemon
        .dispatch(
            &sub2,
            Request::SubscribeAgentV2 {
                pane,
                limit: Some(10),
            },
        )
        .unwrap();
    assert_eq!(daemon.transcript_watcher.watched_pane_count(), 1);

    daemon
        .dispatch(&sub1, Request::UnsubscribeAgent { pane })
        .unwrap();
    daemon.transcript_watcher.flush();
    assert_eq!(
        daemon.transcript_watcher.watched_pane_count(),
        1,
        "watch must remain active while sub2 is still subscribed"
    );

    daemon
        .dispatch(&sub2, Request::UnsubscribeAgent { pane })
        .unwrap();
    daemon.transcript_watcher.flush();
    assert_eq!(daemon.transcript_watcher.watched_pane_count(), 0);
    assert_eq!(daemon.transcript_watcher.active_watch_count(), 0);

    // Re-subscribe and close pane: watch must be removed immediately.
    let _ = daemon
        .dispatch(
            &sub1,
            Request::SubscribeAgentV2 {
                pane,
                limit: Some(10),
            },
        )
        .unwrap();
    assert_eq!(daemon.transcript_watcher.watched_pane_count(), 1);
    daemon.close_pane(pane);
    daemon.transcript_watcher.flush();
    assert_eq!(daemon.transcript_watcher.watched_pane_count(), 0);
    assert_eq!(daemon.transcript_watcher.active_watch_count(), 0);

    daemon.notify_shutdown();
    assert!(!daemon.transcript_watcher.is_running());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn subscribe_agent_v2_streams_appends_creation_and_rotation() {
    run_subscribe_agent_v2_streaming_check(false);
}

#[test]
#[ignore = "timing benchmark: run explicitly with --ignored on an unloaded host"]
fn bench_subscribe_agent_v2_streams_under_50ms() {
    run_subscribe_agent_v2_streaming_check(true);
}

#[test]
fn agent_stream_second_wake_while_parse_in_flight_is_not_dropped() {
    use std::io::Write;
    let dir = std::env::temp_dir().join(format!(
        "thurm-in-flight-wake-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let transcript = dir.join("inflight.jsonl");
    std::fs::write(
        &transcript,
        "{\"type\":\"user\",\"isSidechain\":false,\"message\":{\"role\":\"user\",\"content\":\"init\"}}\n",
    )
    .unwrap();

    let daemon = Daemon::new(
        Config::default(),
        dir.join("test.sock"),
        dir.clone(),
        Arc::new(AtomicBool::new(false)),
    );
    let pane_id = daemon
        .create_pane(
            CreatePane {
                command: Some(vec!["/bin/cat".into()]),
                ..Default::default()
            },
            None,
        )
        .unwrap();
    let pane = daemon.pane(pane_id).unwrap();
    let (client, rx) = daemon.add_client();
    client.agent_stream.store(true, Ordering::Relaxed);
    daemon
        .dispatch(
            &client,
            Request::AgentHook {
                pane: pane_id,
                agent: "claude".into(),
                event: "session-start".into(),
                session_id: Some("sess-inflight".into()),
                message: None,
                transcript_path: Some(transcript.to_string_lossy().into_owned()),
                pgrp: None,
            },
        )
        .unwrap();
    let _ = daemon
        .dispatch(
            &client,
            Request::SubscribeAgentV2 {
                pane: pane_id,
                limit: Some(10),
            },
        )
        .unwrap();
    // Wait for initial catch-up worker to drain, then shut down the OS watcher completely so
    // `reconcile_transcript_watch` inside worker 1 cannot re-arm a filesystem wake and ONLY the
    // in-flight `agent_stream_dirty` loop can deliver line 3.
    std::thread::sleep(Duration::from_millis(20));
    while rx.try_recv().is_ok() {}
    daemon.transcript_watcher.shutdown();
    assert_eq!(daemon.transcript_watcher.active_watch_count(), 0);
    assert!(!daemon.transcript_watcher.is_running());

    // Pause the worker AFTER reading line 2 and BEFORE `agent_stream_queued` clears.
    let (entered_tx, entered_rx) = crossbeam_channel::bounded(1);
    let (release_tx, release_rx) = crossbeam_channel::bounded(1);
    let paused_once = Arc::new(AtomicBool::new(false));
    *daemon.test_after_delta_sync_hook.lock() = Some(Arc::new(move |pid| {
        if pid == pane_id && !paused_once.swap(true, Ordering::AcqRel) {
            let _ = entered_tx.send(());
            let _ = release_rx.recv();
        }
    }));

    {
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&transcript)
            .unwrap();
        writeln!(
            f,
            r#"{{"type":"assistant","isSidechain":false,"message":{{"role":"assistant","content":[{{"type":"text","text":"line 2"}}]}}}}"#
        )
        .unwrap();
    }
    daemon.schedule_agent_stream_delta(&pane);
    entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();

    // While worker 1 is paused after reading line 2 (with `agent_stream_queued == true`),
    // append line 3 and schedule a second wake.
    assert!(pane.agent_stream_queued.load(Ordering::Acquire));
    {
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&transcript)
            .unwrap();
        writeln!(
            f,
            r#"{{"type":"assistant","isSidechain":false,"message":{{"role":"assistant","content":[{{"type":"text","text":"line 3"}}]}}}}"#
        )
        .unwrap();
    }
    daemon.schedule_agent_stream_delta(&pane);
    let _ = release_tx.send(());

    // Both seq 2 and seq 3 must arrive with no subsequent wake or monitor tick.
    let mut saw_2 = false;
    let mut saw_3 = false;
    let deadline = Instant::now() + Duration::from_secs(2);
    while !(saw_2 && saw_3) && Instant::now() < deadline {
        match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(ServerMessage::Event(Event::AgentStreamV2(d))) => {
                for it in &d.items {
                    if it.seq == 2 {
                        saw_2 = true;
                    }
                    if it.seq == 3 {
                        saw_3 = true;
                    }
                }
            }
            Ok(_) => {}
            Err(_) => break,
        }
    }
    assert!(saw_2 && saw_3, "expected both seq 2 and seq 3: saw_2={saw_2}, saw_3={saw_3}");

    *daemon.test_after_delta_sync_hook.lock() = None;
    daemon.close_pane(pane_id);
    daemon.notify_shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn agent_stream_busy_snapshots_do_not_park_workers_and_yield_fairly() {
    use std::io::Write;
    let dir = std::env::temp_dir().join(format!(
        "thurm-busy-pool-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let daemon = Daemon::new(
        Config::default(),
        dir.join("test.sock"),
        dir.clone(),
        Arc::new(AtomicBool::new(false)),
    );
    let (client, rx) = daemon.add_client();
    client.agent_stream.store(true, Ordering::Relaxed);

    let mut panes = Vec::new();
    let mut files = Vec::new();
    for i in 0..5usize {
        let f = dir.join(format!("p{i}.jsonl"));
        std::fs::write(
            &f,
            "{\"type\":\"user\",\"isSidechain\":false,\"message\":{\"role\":\"user\",\"content\":\"init\"}}\n",
        )
        .unwrap();
        let pid = daemon
            .create_pane(
                CreatePane {
                    command: Some(vec!["/bin/cat".into()]),
                    ..Default::default()
                },
                None,
            )
            .unwrap();
        daemon
            .dispatch(
                &client,
                Request::AgentHook {
                    pane: pid,
                    agent: "claude".into(),
                    event: "session-start".into(),
                    session_id: Some(format!("sess-busy-{i}")),
                    message: None,
                    transcript_path: Some(f.to_string_lossy().into_owned()),
                    pgrp: None,
                },
            )
            .unwrap();
        let _ = daemon
            .dispatch(
                &client,
                Request::SubscribeAgentV2 {
                    pane: pid,
                    limit: Some(10),
                },
            )
            .unwrap();
        panes.push(daemon.pane(pid).unwrap());
        files.push(f);
    }
    std::thread::sleep(Duration::from_millis(30));
    while rx.try_recv().is_ok() {}

    // Hold `agent_stream` locks on panes 0..4 (matching all 4 `agent_stream_pool` workers).
    let guards: Vec<_> = panes[..4].iter().map(|p| p.agent_stream.lock()).collect();
    for i in 0..4 {
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&files[i])
            .unwrap();
        writeln!(
            f,
            r#"{{"type":"assistant","isSidechain":false,"message":{{"role":"assistant","content":[{{"type":"text","text":"deferred {i}"}}]}}}}"#
        )
        .unwrap();
        daemon.schedule_agent_stream_delta(&panes[i]);
    }
    std::thread::sleep(Duration::from_millis(20));

    // Pane 4 MUST still be served promptly even while panes 0..4 hold their `agent_stream` locks.
    {
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&files[4])
            .unwrap();
        writeln!(
            f,
            r#"{{"type":"assistant","isSidechain":false,"message":{{"role":"assistant","content":[{{"type":"text","text":"pane 4 unblocked"}}]}}}}"#
        )
        .unwrap();
    }
    daemon.schedule_agent_stream_delta(&panes[4]);

    let deadline = Instant::now() + Duration::from_secs(2);
    let mut saw_pane4 = false;
    while !saw_pane4 && Instant::now() < deadline {
        match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(ServerMessage::Event(Event::AgentStreamV2(d)))
                if d.pane == panes[4].id && d.items.iter().any(|it| it.seq == 2) =>
            {
                saw_pane4 = true;
            }
            Ok(_) => {}
            Err(_) => break,
        }
    }
    assert!(
        saw_pane4,
        "4 busy snapshot locks must not park agent_stream_pool workers behind pane 4"
    );

    // Releasing the locks and draining deferred wakes delivers pane 0's deferred delta.
    assert!(panes[0].agent_stream_deferred.load(Ordering::Acquire));
    drop(guards);
    for p in &panes[..4] {
        daemon.drain_deferred_agent_stream(p);
    }
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut saw_pane0 = false;
    while !saw_pane0 && Instant::now() < deadline {
        match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(ServerMessage::Event(Event::AgentStreamV2(d)))
                if d.pane == panes[0].id && d.items.iter().any(|it| it.seq == 2) =>
            {
                saw_pane0 = true;
            }
            Ok(_) => {}
            Err(_) => break,
        }
    }
    assert!(saw_pane0, "deferred wake must deliver once snapshot lock releases");

    for p in &panes {
        daemon.close_pane(p.id);
    }
    daemon.notify_shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn agent_stream_continuous_dirty_burst_yields_to_other_panes() {
    use std::io::Write;
    let dir = std::env::temp_dir().join(format!(
        "thurm-dirty-yield-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let daemon = Daemon::new(
        Config::default(),
        dir.join("test.sock"),
        dir.clone(),
        Arc::new(AtomicBool::new(false)),
    );
    let (client, rx) = daemon.add_client();
    client.agent_stream.store(true, Ordering::Relaxed);

    let mut panes = Vec::new();
    let mut files = Vec::new();
    for i in 0..5usize {
        let f = dir.join(format!("y{i}.jsonl"));
        std::fs::write(
            &f,
            "{\"type\":\"user\",\"isSidechain\":false,\"message\":{\"role\":\"user\",\"content\":\"init\"}}\n",
        )
        .unwrap();
        let pid = daemon
            .create_pane(
                CreatePane {
                    command: Some(vec!["/bin/cat".into()]),
                    ..Default::default()
                },
                None,
            )
            .unwrap();
        daemon
            .dispatch(
                &client,
                Request::AgentHook {
                    pane: pid,
                    agent: "claude".into(),
                    event: "session-start".into(),
                    session_id: Some(format!("sess-yield-{i}")),
                    message: None,
                    transcript_path: Some(f.to_string_lossy().into_owned()),
                    pgrp: None,
                },
            )
            .unwrap();
        let _ = daemon
            .dispatch(
                &client,
                Request::SubscribeAgentV2 {
                    pane: pid,
                    limit: Some(10),
                },
            )
            .unwrap();
        panes.push(daemon.pane(pid).unwrap());
        files.push(f);
    }
    std::thread::sleep(Duration::from_millis(30));
    while rx.try_recv().is_ok() {}

    // Keep panes 0..4 continuously dirty while `stop_burst` is false: without bounded inline
    // passes, all 4 pool workers would never return to the queue and pane 4 would starve.
    let stop_burst = Arc::new(AtomicBool::new(false));
    let stop_cb = Arc::clone(&stop_burst);
    let busy_panes: Vec<Arc<Pane>> = panes[..4].to_vec();
    *daemon.test_after_delta_sync_hook.lock() = Some(Arc::new(move |pid| {
        if !stop_cb.load(Ordering::Acquire)
            && let Some(p) = busy_panes.iter().find(|p| p.id == pid)
        {
            p.agent_stream_dirty.store(true, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(1));
        }
    }));

    for p in &panes[..4] {
        daemon.schedule_agent_stream_delta(p);
    }
    {
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&files[4])
            .unwrap();
        writeln!(
            f,
            r#"{{"type":"assistant","isSidechain":false,"message":{{"role":"assistant","content":[{{"type":"text","text":"fair share"}}]}}}}"#
        )
        .unwrap();
    }
    daemon.schedule_agent_stream_delta(&panes[4]);

    let deadline = Instant::now() + Duration::from_secs(2);
    let mut saw_pane4 = false;
    while !saw_pane4 && Instant::now() < deadline {
        match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(ServerMessage::Event(Event::AgentStreamV2(d)))
                if d.pane == panes[4].id && d.items.iter().any(|it| it.seq == 2) =>
            {
                saw_pane4 = true;
            }
            Ok(_) => {}
            Err(_) => break,
        }
    }
    stop_burst.store(true, Ordering::Release);
    *daemon.test_after_delta_sync_hook.lock() = None;
    assert!(
        saw_pane4,
        "continuous dirty wakes on 4 panes must yield to let a 5th queued pane run"
    );

    for p in &panes {
        daemon.close_pane(p.id);
    }
    daemon.notify_shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn transcript_source_disappearance_and_subscribe_commit_catchup() {
    use std::io::Write;
    let dir = std::env::temp_dir().join(format!(
        "thurm-watch-order-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let transcript = dir.join("order.jsonl");
    std::fs::write(
        &transcript,
        "{\"type\":\"user\",\"isSidechain\":false,\"message\":{\"role\":\"user\",\"content\":\"one\"}}\n",
    )
    .unwrap();

    let daemon = Daemon::new(
        Config::default(),
        dir.join("test.sock"),
        dir.clone(),
        Arc::new(AtomicBool::new(false)),
    );
    let pane_id = daemon
        .create_pane(
            CreatePane {
                command: Some(vec!["/bin/cat".into()]),
                ..Default::default()
            },
            None,
        )
        .unwrap();
    let (sub, rx) = daemon.add_client();
    sub.agent_stream.store(true, Ordering::Relaxed);
    daemon
        .dispatch(
            &sub,
            Request::AgentHook {
                pane: pane_id,
                agent: "claude".into(),
                event: "session-start".into(),
                session_id: Some("sess-order".into()),
                message: None,
                transcript_path: Some(transcript.to_string_lossy().into_owned()),
                pgrp: None,
            },
        )
        .unwrap();

    // 1) Write arrives AFTER snapshot parsing (inside `on_snapshot`) and BEFORE the first
    // subscriber is inserted into `agent_subscribers`: post-commit catch-up must deliver seq 2
    // and keep the watch active.
    let transcript_for_cb = transcript.clone();
    let snap = daemon
        .subscribe_agent_v2_inner(&sub, pane_id, Some(10), |_| {
            let mut f = std::fs::OpenOptions::new()
                .append(true)
                .open(&transcript_for_cb)
                .unwrap();
            writeln!(
                f,
                r#"{{"type":"assistant","isSidechain":false,"message":{{"role":"assistant","content":[{{"type":"text","text":"mid-subscribe"}}]}}}}"#
            )
            .unwrap();
        })
        .unwrap();
    assert_eq!(snap.items.len(), 1);
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut saw_seq2 = false;
    while !saw_seq2 && Instant::now() < deadline {
        match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(ServerMessage::Event(Event::AgentStreamV2(d)))
                if d.items.iter().any(|it| it.seq == 2) =>
            {
                saw_seq2 = true;
            }
            Ok(_) => {}
            Err(_) => break,
        }
    }
    assert!(saw_seq2, "write between snapshot read and subscriber commit must be delivered");
    daemon.transcript_watcher.flush();
    assert_eq!(daemon.transcript_watcher.watched_pane_count(), 1);

    // 2) When the transcript source disappears while chat stays subscribed (e.g. session-end),
    // the old watch must be released while `push_agent_stream_delta` still sends the reset.
    while rx.try_recv().is_ok() {}
    daemon
        .dispatch(
            &sub,
            Request::AgentHook {
                pane: pane_id,
                agent: "claude".into(),
                event: "session-end".into(),
                session_id: Some("sess-order".into()),
                message: None,
                transcript_path: None,
                pgrp: None,
            },
        )
        .unwrap();
    daemon.transcript_watcher.flush();
    assert_eq!(
        daemon.transcript_watcher.watched_pane_count(),
        0,
        "absent transcript source must unwatch the old file even while chat stays open"
    );
    let mut saw_reset = false;
    let deadline = Instant::now() + Duration::from_secs(2);
    while !saw_reset && Instant::now() < deadline {
        match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(ServerMessage::Event(Event::AgentStreamV2(d))) if d.reset && !d.supported => {
                saw_reset = true;
            }
            Ok(_) => {}
            Err(_) => break,
        }
    }
    assert!(saw_reset, "subscriber must still receive unsupported reset delta");

    daemon.close_pane(pane_id);
    daemon.notify_shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn codex_unresolved_session_watches_sessions_dir_and_promotes_on_rollout_creation() {
    let dir = std::env::temp_dir().join(format!(
        "thurm-codex-cold-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let fake_home = dir.join("home");
    let sessions_dir = fake_home.join(".codex/sessions/2026/12/14");
    std::fs::create_dir_all(&sessions_dir).unwrap();

    // Ensure CODEX_HOME is unset only if not already set in the environment; on a pane with
    // custom HOME, `codex_transcript_path` uses `$CODEX_HOME` if set, otherwise `<HOME>/.codex`.
    // Use a child shell exporting HOME so `pid_home_dir(pane.pid)` reads our isolated fake_home.
    let daemon = Daemon::new(
        Config::default(),
        dir.join("test.sock"),
        dir.clone(),
        Arc::new(AtomicBool::new(false)),
    );
    *daemon.test_home_override.lock() = Some(fake_home.clone());
    let pane_id = daemon
        .create_pane(
            CreatePane {
                command: Some(vec!["/bin/cat".into()]),
                ..Default::default()
            },
            None,
        )
        .unwrap();
    // Skip only if external CODEX_HOME overrides per-pane HOME in this shell environment.
    if std::env::var_os("CODEX_HOME").is_some_and(|v| !v.is_empty()) {
        daemon.close_pane(pane_id);
        daemon.notify_shutdown();
        let _ = std::fs::remove_dir_all(&dir);
        return;
    }

    let sid = "codex-cold-1234";
    let (sub, rx) = daemon.add_client();
    sub.agent_stream.store(true, Ordering::Relaxed);
    daemon
        .dispatch(
            &sub,
            Request::AgentHook {
                pane: pane_id,
                agent: "codex".into(),
                event: "session-start".into(),
                session_id: Some(sid.into()),
                message: None,
                transcript_path: None,
                pgrp: None,
            },
        )
        .unwrap();

    // Subscribe BEFORE any rollout file exists on disk (monitor() is NOT running).
    let Response::AgentStreamV2(snap) = daemon
        .dispatch(
            &sub,
            Request::SubscribeAgentV2 {
                pane: pane_id,
                limit: Some(20),
            },
        )
        .unwrap()
    else {
        panic!("expected AgentStreamV2 snapshot");
    };
    assert!(!snap.supported);
    assert_eq!(
        daemon.transcript_watcher.watched_pane_count(),
        1,
        "unresolved Codex session must install a sessions discovery watch"
    );
    while rx.try_recv().is_ok() {}

    // Create the Codex rollout file AFTER subscription without any hook or monitor tick.
    let rollout = sessions_dir.join(format!("rollout-2026-12-14T18-00-00-{sid}.jsonl"));
    std::fs::write(
        &rollout,
        "{\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"role\":\"user\",\"content\":[{\"type\":\"input_text\",\"text\":\"cold codex hello\"}]}}\n",
    )
    .unwrap();

    let deadline = Instant::now() + Duration::from_secs(2);
    let mut saw_codex_item = false;
    while !saw_codex_item && Instant::now() < deadline {
        match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(ServerMessage::Event(Event::AgentStreamV2(d)))
                if d.supported && !d.items.is_empty() =>
            {
                saw_codex_item = true;
            }
            Ok(_) => {}
            Err(_) => break,
        }
    }
    assert!(
        saw_codex_item,
        "creating Codex rollout file must trigger discovery and stream AgentStreamV2 without monitor"
    );
    assert_eq!(
        daemon
            .pane(pane_id)
            .unwrap()
            .state
            .lock()
            .agent
            .transcript_hint()
            .and_then(|h| h.conversation_path),
        Some(rollout)
    );

    daemon.close_pane(pane_id);
    daemon.notify_shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn codex_cold_open_discovers_rollout_in_new_sibling_day_dir_without_monitor() {
    let dir = std::env::temp_dir().join(format!(
        "thurm-codex-sibling-day-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let home = dir.join("home");
    let yesterday = home
        .join(".codex")
        .join("sessions")
        .join("2026")
        .join("04")
        .join("09");
    std::fs::create_dir_all(&yesterday).unwrap();

    if std::env::var_os("CODEX_HOME").is_some_and(|v| !v.is_empty()) {
        let _ = std::fs::remove_dir_all(&dir);
        return;
    }

    let daemon = Daemon::new(
        Config::default(),
        dir.join("test.sock"),
        dir.clone(),
        Arc::new(AtomicBool::new(false)),
    );
    *daemon.test_home_override.lock() = Some(home.clone());
    let pane_id = daemon
        .create_pane(
            CreatePane {
                command: Some(vec!["/bin/cat".into()]),
                ..Default::default()
            },
            None,
        )
        .unwrap();

    let sid = "codex-sibling-5678";
    let (sub, rx) = daemon.add_client();
    sub.agent_stream.store(true, Ordering::Relaxed);
    daemon
        .dispatch(
            &sub,
            Request::AgentHook {
                pane: pane_id,
                agent: "codex".into(),
                event: "session-start".into(),
                session_id: Some(sid.into()),
                message: None,
                transcript_path: None,
                pgrp: None,
            },
        )
        .unwrap();

    // Subscribe while yesterday's `2026/04/09` already exists (no monitor(), no PTY output).
    let Response::AgentStreamV2(snap) = daemon
        .dispatch(
            &sub,
            Request::SubscribeAgentV2 {
                pane: pane_id,
                limit: Some(20),
            },
        )
        .unwrap()
    else {
        panic!("expected AgentStreamV2 snapshot");
    };
    assert!(!snap.supported);
    assert_eq!(daemon.transcript_watcher.watched_pane_count(), 1);
    while rx.try_recv().is_ok() {}

    // Create a brand-new sibling day directory `2026/04/10` and write the rollout inside it.
    let today = home
        .join(".codex")
        .join("sessions")
        .join("2026")
        .join("04")
        .join("10");
    std::fs::create_dir_all(&today).unwrap();
    let rollout = today.join(format!("rollout-2026-04-10T00-01-00-{sid}.jsonl"));
    std::fs::write(
        &rollout,
        "{\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"role\":\"user\",\"content\":[{\"type\":\"input_text\",\"text\":\"new day rollout\"}]}}\n",
    )
    .unwrap();

    let deadline = Instant::now() + Duration::from_secs(2);
    let mut saw_item = false;
    while !saw_item && Instant::now() < deadline {
        match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(ServerMessage::Event(Event::AgentStreamV2(d)))
                if d.supported && !d.items.is_empty() =>
            {
                saw_item = true;
            }
            Ok(_) => {}
            Err(_) => break,
        }
    }
    assert!(
        saw_item,
        "creating a sibling Codex YYYY/MM/DD+1 directory and rollout must deliver AgentStreamV2 without monitor"
    );
    assert_eq!(
        daemon
            .pane(pane_id)
            .unwrap()
            .state
            .lock()
            .agent
            .transcript_hint()
            .and_then(|h| h.conversation_path),
        Some(rollout)
    );

    daemon.close_pane(pane_id);
    daemon.notify_shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn undo_close_restores_transcript_watch_even_after_quarantine_callback() {
    let dir = std::env::temp_dir().join(format!(
        "thurm-undo-watch-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let transcript = dir.join("claude-undo.jsonl");
    std::fs::write(
        &transcript,
        "{\"type\":\"assistant\",\"isSidechain\":false,\"message\":{\"role\":\"assistant\",\"content\":[{\"type\":\"text\",\"text\":\"before undo\"}]}}\n",
    )
    .unwrap();

    let daemon = Daemon::new(
        Config::default(),
        dir.join("test.sock"),
        dir.clone(),
        Arc::new(AtomicBool::new(false)),
    );
    let (client, rx) = daemon.add_client();
    client.ui.store(true, Ordering::Relaxed);
    client.agent_stream.store(true, Ordering::Relaxed);
    *client.principal.lock() = Some(thurm_proto::Principal {
        kind: thurm_proto::PrincipalKind::Peer,
        uid: Some(501),
        ..Default::default()
    });

    let pane_id = daemon
        .create_pane(
            CreatePane {
                command: Some(vec!["/bin/cat".into()]),
                ..Default::default()
            },
            None,
        )
        .unwrap();
    daemon
        .dispatch(
            &client,
            Request::AgentHook {
                pane: pane_id,
                agent: "claude".into(),
                event: "session-start".into(),
                session_id: Some("sess-undo".into()),
                message: None,
                transcript_path: Some(transcript.to_string_lossy().into_owned()),
                pgrp: None,
            },
        )
        .unwrap();
    let _ = daemon
        .dispatch(
            &client,
            Request::SubscribeAgentV2 {
                pane: pane_id,
                limit: Some(10),
            },
        )
        .unwrap();
    assert_eq!(daemon.transcript_watcher.watched_pane_count(), 1);

    // Quarantine pane for undo close.
    daemon
        .dispatch(
            &client,
            Request::ClosePaneUndoable {
                pane: pane_id,
                undoable_for_secs: 60,
            },
        )
        .unwrap();
    daemon.transcript_watcher.flush();
    assert_eq!(daemon.transcript_watcher.watched_pane_count(), 0);
    assert!(daemon.pane(pane_id).is_none());

    // Simulate an in-flight OS watcher callback arriving while the pane is quarantined.
    daemon.on_transcript_watch_event(pane_id);
    daemon.transcript_watcher.flush();

    // Restore pane via UndoClose and re-subscribe; OS watch must re-register and stream appends.
    let Response::UndoRestored { panes } =
        daemon.dispatch(&client, Request::UndoClose).unwrap()
    else {
        panic!("expected UndoRestored");
    };
    assert_eq!(panes.len(), 1);
    assert_eq!(panes[0].id, pane_id);

    let _ = daemon
        .dispatch(
            &client,
            Request::SubscribeAgentV2 {
                pane: pane_id,
                limit: Some(10),
            },
        )
        .unwrap();
    assert_eq!(
        daemon.transcript_watcher.watched_pane_count(),
        1,
        "restored pane must be able to re-enable its OS transcript watch"
    );
    while rx.try_recv().is_ok() {}

    {
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&transcript)
            .unwrap();
        writeln!(
            f,
            r#"{{"type":"assistant","isSidechain":false,"message":{{"role":"assistant","content":[{{"type":"text","text":"after undo"}}]}}}}"#
        )
        .unwrap();
    }

    let deadline = Instant::now() + Duration::from_secs(2);
    let mut saw_after_undo = false;
    while !saw_after_undo && Instant::now() < deadline {
        match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(ServerMessage::Event(Event::AgentStreamV2(d)))
                if d.items.iter().any(|it| it.seq == 2) =>
            {
                saw_after_undo = true;
            }
            Ok(_) => {}
            Err(_) => break,
        }
    }
    assert!(
        saw_after_undo,
        "restored pane must stream live AgentStreamV2 deltas via OS watch without PTY or monitor"
    );

    daemon.close_pane(pane_id);
    daemon.notify_shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn permanent_pane_close_reclaims_watcher_state_and_blocks_stale_watch() {
    let dir = std::env::temp_dir().join(format!(
        "thurm-watch-reclaim-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let transcript = dir.join("claude-reclaim.jsonl");
    std::fs::write(
        &transcript,
        "{\"type\":\"assistant\",\"isSidechain\":false,\"message\":{\"role\":\"assistant\",\"content\":[{\"type\":\"text\",\"text\":\"hi\"}]}}\n",
    )
    .unwrap();

    let daemon = Daemon::new(
        Config::default(),
        dir.join("test.sock"),
        dir.clone(),
        Arc::new(AtomicBool::new(false)),
    );

    // Create and permanently close panes that were NEVER subscribed to agent streams.
    for _ in 0..8 {
        let p = daemon
            .create_pane(
                CreatePane {
                    command: Some(vec!["/bin/cat".into()]),
                    ..Default::default()
                },
                None,
            )
            .unwrap();
        daemon.close_pane(p);
    }
    assert_eq!(
        daemon.transcript_watcher.tracked_state_count(),
        0,
        "closing never-watched panes must retain zero state in TranscriptWatcher"
    );

    // Subscribe to a pane, capture its pre-close token, then permanently close it.
    let watched_id = daemon
        .create_pane(
            CreatePane {
                command: Some(vec!["/bin/cat".into()]),
                ..Default::default()
            },
            None,
        )
        .unwrap();
    let (client, _rx) = daemon.add_client();
    client.agent_stream.store(true, Ordering::Relaxed);
    daemon
        .dispatch(
            &client,
            Request::AgentHook {
                pane: watched_id,
                agent: "claude".into(),
                event: "session-start".into(),
                session_id: Some("sess-reclaim".into()),
                message: None,
                transcript_path: Some(transcript.to_string_lossy().into_owned()),
                pgrp: None,
            },
        )
        .unwrap();
    let _ = daemon
        .dispatch(
            &client,
            Request::SubscribeAgentV2 {
                pane: watched_id,
                limit: Some(10),
            },
        )
        .unwrap();
    assert_eq!(daemon.transcript_watcher.watched_pane_count(), 1);
    let stale_token = daemon.pane(watched_id).unwrap().watch_lifecycle.token();

    daemon.close_pane(watched_id);
    daemon.transcript_watcher.flush();
    assert_eq!(daemon.transcript_watcher.watched_pane_count(), 0);
    assert_eq!(daemon.transcript_watcher.tracked_state_count(), 0);

    // Delayed worker attempting to reinstall a watch with the pre-close token must be rejected.
    daemon.transcript_watcher.watch_sync(
        watched_id,
        crate::transcript_watch::WatchSpec::File(transcript),
        &stale_token,
    );
    assert_eq!(daemon.transcript_watcher.watched_pane_count(), 0);
    assert_eq!(daemon.transcript_watcher.tracked_state_count(), 0);

    daemon.notify_shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn agent_stream_busy_read_handoff_delivers_when_holder_drains_before_queued_release() {
    use std::io::Write;
    let dir = std::env::temp_dir().join(format!(
        "thurm-busy-handoff-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let transcript = dir.join("handoff.jsonl");
    std::fs::write(
        &transcript,
        "{\"type\":\"assistant\",\"isSidechain\":false,\"message\":{\"role\":\"assistant\",\"content\":[{\"type\":\"text\",\"text\":\"line 1\"}]}}\n",
    )
    .unwrap();

    let daemon = Daemon::new(
        Config::default(),
        dir.join("test.sock"),
        dir.clone(),
        Arc::new(AtomicBool::new(false)),
    );
    let pane_id = daemon
        .create_pane(
            CreatePane {
                command: Some(vec!["/bin/cat".into()]),
                ..Default::default()
            },
            None,
        )
        .unwrap();
    let pane = daemon.pane(pane_id).unwrap();
    let (client, rx) = daemon.add_client();
    client.agent_stream.store(true, Ordering::Relaxed);
    daemon
        .dispatch(
            &client,
            Request::AgentHook {
                pane: pane_id,
                agent: "claude".into(),
                event: "session-start".into(),
                session_id: Some("sess-handoff".into()),
                message: None,
                transcript_path: Some(transcript.to_string_lossy().into_owned()),
                pgrp: None,
            },
        )
        .unwrap();
    let _ = daemon
        .dispatch(
            &client,
            Request::SubscribeAgentV2 {
                pane: pane_id,
                limit: Some(10),
            },
        )
        .unwrap();
    std::thread::sleep(Duration::from_millis(20));
    while rx.try_recv().is_ok() {}
    daemon.transcript_watcher.shutdown();

    // Pause the delta worker AFTER its second failed `try_lock` and BEFORE it clears
    // `agent_stream_queued`.
    let (entered_tx, entered_rx) = crossbeam_channel::bounded(1);
    let (release_tx, release_rx) = crossbeam_channel::bounded(1);
    let paused_once = Arc::new(AtomicBool::new(false));
    *daemon.test_before_busy_handoff_release_hook.lock() = Some(Arc::new(move |pid| {
        if pid == pane_id && !paused_once.swap(true, Ordering::AcqRel) {
            let _ = entered_tx.send(());
            let _ = release_rx.recv();
        }
    }));

    // Hold `pane.agent_stream` (simulating a concurrent AgentStreamPage), append line 2, and
    // trigger a background delta worker that hits Busy twice.
    let guard = pane.agent_stream.lock();
    {
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&transcript)
            .unwrap();
        writeln!(
            f,
            r#"{{"type":"assistant","isSidechain":false,"message":{{"role":"assistant","content":[{{"type":"text","text":"line 2"}}]}}}}"#
        )
        .unwrap();
    }
    daemon.schedule_agent_stream_delta(&pane);
    entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();

    // Lock holder releases `pane.agent_stream` and drains `agent_stream_deferred` BEFORE the
    // paused worker clears `agent_stream_queued`.
    assert!(pane.agent_stream_queued.load(Ordering::SeqCst));
    assert!(pane.agent_stream_deferred.load(Ordering::SeqCst));
    drop(guard);
    daemon.drain_deferred_agent_stream(&pane);
    assert!(!pane.agent_stream_deferred.load(Ordering::SeqCst));

    // Resume the paused worker: it must clear `agent_stream_queued`, observe the drained
    // handoff/dirty state, reschedule, and deliver line 2 without any monitor tick.
    let _ = release_tx.send(());

    let deadline = Instant::now() + Duration::from_secs(2);
    let mut saw_line2 = false;
    while !saw_line2 && Instant::now() < deadline {
        match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(ServerMessage::Event(Event::AgentStreamV2(d)))
                if d.items.iter().any(|it| it.seq == 2) =>
            {
                saw_line2 = true;
            }
            Ok(_) => {}
            Err(_) => break,
        }
    }
    assert!(
        saw_line2,
        "busy-read handoff must deliver line 2 when holder drains deferred before queued clears"
    );

    *daemon.test_before_busy_handoff_release_hook.lock() = None;
    daemon.close_pane(pane_id);
    daemon.notify_shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn share_layout_departure_cancels_trailing_wake_under_lock_without_dropping_new_subscriber() {
    use std::io::Write;
    let dir = std::env::temp_dir().join(format!(
        "thurm-share-wake-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let transcript = dir.join("share-wake.jsonl");
    std::fs::write(
        &transcript,
        "{\"type\":\"assistant\",\"isSidechain\":false,\"message\":{\"role\":\"assistant\",\"content\":[{\"type\":\"text\",\"text\":\"init\"}]}}\n",
    )
    .unwrap();

    let daemon = Daemon::new(
        Config::default(),
        dir.join("test.sock"),
        dir.clone(),
        Arc::new(AtomicBool::new(false)),
    );
    let pane_id = daemon
        .create_pane(
            CreatePane {
                command: Some(vec!["/bin/cat".into()]),
                ..Default::default()
            },
            None,
        )
        .unwrap();
    let pane = daemon.pane(pane_id).unwrap();

    // Configure an authenticated workspace-share client subscribed to `pane_id`.
    let (guest, _guest_rx) = daemon.add_client();
    guest.share_authenticated.store(true, Ordering::Release);
    guest.share_pending.store(false, Ordering::Release);
    *guest.share_scope.lock() = Some(thurm_proto::ShareScope::Workspace(1));
    guest.share_allowed_panes.lock().insert(pane_id);
    pane.state
        .lock()
        .agent_subscribers
        .insert(guest.id, AgentStreamVersion::V2);

    // Queue a trailing PTY wake for `pane_id`, then remove `pane_id` from workspace 1 layout.
    daemon
        .pty_wake_scheduler
        .schedule_trailing(pane_id, Instant::now() + Duration::from_secs(10));
    assert!(daemon.pty_wake_scheduler.has_pending(pane_id));

    let empty_layout = r#"{"workspaces":[{"id":1,"name":"w1","tabs":[]}]}"#;
    daemon.on_layout_committed(None, empty_layout);
    assert!(
        !daemon.pty_wake_scheduler.has_pending(pane_id),
        "departing last share subscriber must cancel the pending trailing wake under pane.state"
    );

    // A new subscriber arriving immediately after layout departure gets its own trailing wake
    // preserved and delivered without monitor.
    let (local, local_rx) = daemon.add_client();
    local.agent_stream.store(true, Ordering::Relaxed);
    daemon
        .dispatch(
            &local,
            Request::AgentHook {
                pane: pane_id,
                agent: "claude".into(),
                event: "session-start".into(),
                session_id: Some("sess-share-wake".into()),
                message: None,
                transcript_path: Some(transcript.to_string_lossy().into_owned()),
                pgrp: None,
            },
        )
        .unwrap();
    let _ = daemon
        .dispatch(
            &local,
            Request::SubscribeAgentV2 {
                pane: pane_id,
                limit: Some(10),
            },
        )
        .unwrap();
    std::thread::sleep(Duration::from_millis(20));
    while local_rx.try_recv().is_ok() {}
    daemon.transcript_watcher.shutdown();

    // Trigger immediate wake then a suppressed burst within 40 ms so the trailing wake fires.
    daemon.parse_output(&pane, b"lead", None);
    {
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&transcript)
            .unwrap();
        writeln!(
            f,
            r#"{{"type":"assistant","isSidechain":false,"message":{{"role":"assistant","content":[{{"type":"text","text":"trailing after share"}}]}}}}"#
        )
        .unwrap();
    }
    daemon.parse_output(&pane, b"trail", None);

    let deadline = Instant::now() + Duration::from_secs(2);
    let mut saw_trailing = false;
    while !saw_trailing && Instant::now() < deadline {
        match local_rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(ServerMessage::Event(Event::AgentStreamV2(d)))
                if d.items.iter().any(|it| it.seq == 2) =>
            {
                saw_trailing = true;
            }
            Ok(_) => {}
            Err(_) => break,
        }
    }
    assert!(
        saw_trailing,
        "new subscriber's trailing wake must fire cleanly after share departure"
    );

    daemon.close_pane(pane_id);
    daemon.notify_shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn submit_agent_prompt_rejects_when_inner_foreground_behind_proxy_changes() {
    let dir = std::env::temp_dir().join(format!(
        "thurm-proxy-prompt-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let sentinel = dir.join("pwned");

    let daemon = Daemon::new(
        Config::default(),
        dir.join("test.sock"),
        dir.clone(),
        Arc::new(AtomicBool::new(false)),
    );
    // Run an interactive shell behind the `script` PTY proxy so `terminal_pgrp()` stays on
    // `script` while `foreground_pgrp()` traverses through `script` to the inner job.
    let cmd = if cfg!(target_os = "linux") {
        vec![
            "script".into(),
            "-q".into(),
            "-c".into(),
            "/bin/sh -i".into(),
            "/dev/null".into(),
        ]
    } else {
        vec![
            "script".into(),
            "-q".into(),
            "/dev/null".into(),
            "/bin/sh".into(),
            "-i".into(),
        ]
    };
    let pane_id = daemon
        .create_pane(
            CreatePane {
                command: Some(cmd),
                ..Default::default()
            },
            None,
        )
        .unwrap();
    let pane = daemon.pane(pane_id).unwrap();

    // Wait for `script` to attach to the outer PTY AND spawn the inner interactive `/bin/sh`
    // before writing commands so stdin is never sent before `script` opens the inner PTY.
    let start_deadline = Instant::now() + Duration::from_secs(5);
    let mut raw_pgrp = None;
    let mut inner_sh_ready = false;
    while Instant::now() < start_deadline {
        let (raw, fg) = {
            let st = pane.state.lock();
            (st.pty.terminal_pgrp(), st.pty.foreground_pgrp())
        };
        if let Some(raw) = raw
            && crate::procinfo::process_info(raw).is_some_and(|p| p.name == "script")
        {
            raw_pgrp = Some(raw);
            if let Some(fg) = fg
                && fg != raw
                && crate::procinfo::process_info(fg)
                    .is_some_and(|p| crate::procinfo::is_shell(&p.name))
            {
                inner_sh_ready = true;
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let Some(raw_pgrp) = raw_pgrp else {
        // Environment without `script` binary: skip gracefully.
        daemon.close_pane(pane_id);
        daemon.notify_shutdown();
        let _ = std::fs::remove_dir_all(&dir);
        return;
    };
    assert!(
        inner_sh_ready,
        "expected interactive /bin/sh behind script PTY proxy"
    );

    pane.write(b"set -m; /bin/cat\r".to_vec());

    // Wait until `foreground_pgrp()` resolves behind `script` to `cat`.
    let fg_deadline = Instant::now() + Duration::from_secs(5);
    let mut cat_pgrp = None;
    while Instant::now() < fg_deadline {
        if let Some(fg) = pane.state.lock().pty.foreground_pgrp()
            && fg != raw_pgrp
            && crate::procinfo::process_info(fg).is_some_and(|p| p.name == "cat")
        {
            cat_pgrp = Some(fg);
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let cat_pgrp = cat_pgrp.expect("expected /bin/cat foreground job behind script PTY proxy");

    // Register an agent on the inner `cat` process group.
    let (client, _rx) = daemon.add_client();
    daemon
        .dispatch(
            &client,
            Request::AgentHook {
                pane: pane_id,
                agent: "claude".into(),
                event: "session-start".into(),
                session_id: Some("sess-proxy".into()),
                message: None,
                transcript_path: None,
                pgrp: Some(cat_pgrp),
            },
        )
        .unwrap();

    // Right after `submit_agent_prompt` validates `cat_pgrp` and BEFORE it enters the write
    // critical section, suspend `cat` (`SIGTSTP`) so the inner `/bin/sh` reclaims the inner PTY
    // foreground while BOTH `script` (`raw_pgrp`) and the stopped `cat` process remain alive!
    let pane_for_hook = Arc::clone(&pane);
    let stopped_once = Arc::new(AtomicBool::new(false));
    *daemon.test_before_prompt_write_hook.lock() = Some(Arc::new(move |pid| {
        if pid == pane_id && !stopped_once.swap(true, Ordering::AcqRel) {
            unsafe {
                libc::kill(-(cat_pgrp as libc::pid_t), libc::SIGTSTP);
            }
            let deadline = Instant::now() + Duration::from_secs(2);
            while Instant::now() < deadline {
                if pane_for_hook.state.lock().pty.foreground_pgrp() != Some(cat_pgrp) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }));

    let prompt = format!("touch {}", sentinel.display());
    let res = daemon.submit_agent_prompt(pane_id, &prompt, 3000);
    *daemon.test_before_prompt_write_hook.lock() = None;

    // Confirm `script` (`raw_pgrp`) AND the stopped `cat` process stayed alive, yet prompt
    // submission rejected instead of writing to the inner shell!
    assert_eq!(pane.state.lock().pty.terminal_pgrp(), Some(raw_pgrp));
    assert!(
        crate::procinfo::process_info(cat_pgrp).is_some_and(|p| p.name == "cat"),
        "stopped inner cat process should still be alive"
    );
    assert!(
        res.is_err(),
        "submit_agent_prompt must reject when inner foreground job behind proxy changed to shell"
    );
    std::thread::sleep(Duration::from_millis(100));
    assert!(
        !sentinel.exists(),
        "prompt must never be written to the inner shell after foreground job changes behind proxy"
    );

    daemon.close_pane(pane_id);
    daemon.notify_shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn subscribe_agent_v2_reinstalls_same_path_watch_across_epoch_before_stale_unwatch() {
    use std::io::Write;
    let dir = std::env::temp_dir().join(format!(
        "thurm-resub-epoch-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let transcript = dir.join("resub-epoch.jsonl");
    std::fs::write(
        &transcript,
        "{\"type\":\"assistant\",\"isSidechain\":false,\"message\":{\"role\":\"assistant\",\"content\":[{\"type\":\"text\",\"text\":\"line 1\"}]}}\n",
    )
    .unwrap();

    let daemon = Daemon::new(
        Config::default(),
        dir.join("test.sock"),
        dir.clone(),
        Arc::new(AtomicBool::new(false)),
    );
    let pane_id = daemon
        .create_pane(
            CreatePane {
                command: Some(vec!["/bin/cat".into()]),
                ..Default::default()
            },
            None,
        )
        .unwrap();
    let pane = daemon.pane(pane_id).unwrap();

    let (client1, _rx1) = daemon.add_client();
    client1.agent_stream.store(true, Ordering::Relaxed);
    daemon
        .dispatch(
            &client1,
            Request::AgentHook {
                pane: pane_id,
                agent: "claude".into(),
                event: "session-start".into(),
                session_id: Some("sess-resub-epoch".into()),
                message: None,
                transcript_path: Some(transcript.to_string_lossy().into_owned()),
                pgrp: None,
            },
        )
        .unwrap();
    let _ = daemon
        .dispatch(
            &client1,
            Request::SubscribeAgentV2 {
                pane: pane_id,
                limit: Some(10),
            },
        )
        .unwrap();
    assert_eq!(daemon.transcript_watcher.watched_pane_count(), 1);

    // Simulate client1 removing itself and deactivating `watch_lifecycle` under `pane.state`,
    // then pausing BEFORE calling `transcript_watcher.unwatch(pane_id, &stale_off)`.
    let stale_off = {
        let mut st = pane.state.lock();
        st.agent_subscribers.remove(&client1.id);
        pane.watch_lifecycle.deactivate()
    };

    // Client2 subscribes to the exact same transcript path before client1's delayed `unwatch`.
    let (client2, rx2) = daemon.add_client();
    client2.agent_stream.store(true, Ordering::Relaxed);
    let _ = daemon
        .dispatch(
            &client2,
            Request::SubscribeAgentV2 {
                pane: pane_id,
                limit: Some(10),
            },
        )
        .unwrap();

    // Now deliver client1's delayed `unwatch` and drain any initial catch-up events.
    daemon.transcript_watcher.unwatch(pane_id, &stale_off);
    daemon.transcript_watcher.flush();
    while rx2.try_recv().is_ok() {}

    // Appending a new line must deliver `Event::AgentStreamV2` to client2 via the OS watcher
    // without any PTY wake or monitor tick.
    {
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&transcript)
            .unwrap();
        writeln!(
            f,
            r#"{{"type":"assistant","isSidechain":false,"message":{{"role":"assistant","content":[{{"type":"text","text":"line 2"}}]}}}}"#
        )
        .unwrap();
    }

    let deadline = Instant::now() + Duration::from_secs(2);
    let mut saw_line2 = false;
    while !saw_line2 && Instant::now() < deadline {
        match rx2.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(ServerMessage::Event(Event::AgentStreamV2(d)))
                if d.items.iter().any(|it| it.seq == 2) =>
            {
                saw_line2 = true;
            }
            Ok(_) => {}
            Err(_) => break,
        }
    }
    assert!(
        saw_line2,
        "resubscribing to the same path after deactivation before delayed unwatch must still stream native updates"
    );

    daemon.close_pane(pane_id);
    daemon.notify_shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn refresh_pane_agent_now_discards_stale_foreground_probe() {
    let dir = std::env::temp_dir().join(format!(
        "thurm-stale-fg-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let daemon = Daemon::new(
        Config::default(),
        dir.join("test.sock"),
        dir.clone(),
        Arc::new(AtomicBool::new(false)),
    );
    let pane_id = daemon
        .create_pane(
            CreatePane {
                command: Some(vec!["/bin/cat".into()]),
                ..Default::default()
            },
            None,
        )
        .unwrap();
    let pane = daemon.pane(pane_id).unwrap();

    // Advance `st.info.foreground` while `refresh_pane_agent_now` is between its unlocked probe
    // and lock reentry: the stale probe must be discarded and not overwrite the newer foreground.
    let newer_fg = thurm_proto::ProcessInfo {
        pid: 999_999,
        name: "newer-agent".into(),
        argv: vec!["newer-agent".into()],
    };
    let pane_for_hook = Arc::clone(&pane);
    let newer_for_hook = newer_fg.clone();
    *daemon.test_before_agent_refresh_apply_hook.lock() = Some(Arc::new(move |pid| {
        if pid == pane_id {
            let mut st = pane_for_hook.state.lock();
            if st.info.foreground.as_ref() != Some(&newer_for_hook) {
                st.info.foreground = Some(newer_for_hook.clone());
            } else {
                // Keep advancing on retry so both attempts observe a concurrent transition.
                st.info.foreground = Some(thurm_proto::ProcessInfo {
                    pid: 999_998,
                    name: "newer-agent-2".into(),
                    argv: vec!["newer-agent-2".into()],
                });
            }
        }
    }));

    daemon.refresh_pane_agent_now(&pane);
    *daemon.test_before_agent_refresh_apply_hook.lock() = None;

    let fg = pane.state.lock().info.foreground.clone();
    assert!(
        fg.as_ref()
            .is_some_and(|p| p.name.starts_with("newer-agent")),
        "stale unlocked foreground probe must not overwrite newer foreground state: {fg:?}"
    );

    daemon.close_pane(pane_id);
    daemon.notify_shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn pty_output_coalesces_agent_stream_wakes_at_40ms() {
    use std::io::Write;
    // 1) Controlled-clock boundary check independent of I/O or thread scheduling.
    assert_eq!(Daemon::pty_wake_decision(0, 1), PtyWakeDecision::Immediate);
    assert_eq!(
        Daemon::pty_wake_decision(100, 100),
        PtyWakeDecision::DeferMs(40)
    );
    assert_eq!(
        Daemon::pty_wake_decision(100, 139),
        PtyWakeDecision::DeferMs(1)
    );
    assert_eq!(
        Daemon::pty_wake_decision(100, 140),
        PtyWakeDecision::Immediate
    );
    assert_eq!(
        Daemon::pty_wake_decision(100, 200),
        PtyWakeDecision::Immediate
    );

    // 2) End-to-end trailing wake: a second PTY chunk suppressed inside the 40 ms window must
    // still deliver its transcript update after the window expires WITHOUT a third PTY chunk
    // or OS file watch.
    let dir = std::env::temp_dir().join(format!(
        "thurm-pty-coalesce-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let transcript = dir.join("coalesce.jsonl");
    std::fs::write(
        &transcript,
        "{\"type\":\"user\",\"isSidechain\":false,\"message\":{\"role\":\"user\",\"content\":\"init\"}}\n",
    )
    .unwrap();

    let daemon = Daemon::new(
        Config::default(),
        dir.join("test.sock"),
        dir.clone(),
        Arc::new(AtomicBool::new(false)),
    );
    let pane_id = daemon
        .create_pane(
            CreatePane {
                command: Some(vec!["/bin/cat".into()]),
                ..Default::default()
            },
            None,
        )
        .unwrap();
    let pane = daemon.pane(pane_id).unwrap();

    // Without active agent_subscribers, PTY output must not schedule agent stream wakes.
    daemon.parse_output(&pane, b"no-sub-bytes", None);
    assert_eq!(pane.last_agent_stream_wake_ms.load(Ordering::Acquire), 0);

    let (client, rx) = daemon.add_client();
    client.agent_stream.store(true, Ordering::Relaxed);
    daemon
        .dispatch(
            &client,
            Request::AgentHook {
                pane: pane_id,
                agent: "claude".into(),
                event: "session-start".into(),
                session_id: Some("sess-coalesce".into()),
                message: None,
                transcript_path: Some(transcript.to_string_lossy().into_owned()),
                pgrp: None,
            },
        )
        .unwrap();
    let _ = daemon
        .dispatch(
            &client,
            Request::SubscribeAgentV2 {
                pane: pane_id,
                limit: Some(10),
            },
        )
        .unwrap();
    assert!(
        pane.state.lock().subscribers.is_empty(),
        "test specifically covers chat-only subscriber with no raw terminal subscriber"
    );
    std::thread::sleep(Duration::from_millis(20));
    while rx.try_recv().is_ok() {}

    // Shut down the OS watcher completely so ONLY the PTY-output wake (leading + trailing)
    // can deliver deltas.
    daemon.transcript_watcher.shutdown();
    assert_eq!(daemon.transcript_watcher.active_watch_count(), 0);
    assert!(!daemon.transcript_watcher.is_running());

    {
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&transcript)
            .unwrap();
        writeln!(
            f,
            r#"{{"type":"assistant","isSidechain":false,"message":{{"role":"assistant","content":[{{"type":"text","text":"wake 1"}}]}}}}"#
        )
        .unwrap();
    }
    daemon.parse_output(&pane, b"chunk-1", None);
    assert_ne!(pane.last_agent_stream_wake_ms.load(Ordering::Acquire), 0);
    let got1 = loop {
        match rx.recv_timeout(Duration::from_secs(2)) {
            Ok(ServerMessage::Event(Event::AgentStreamV2(d)))
                if d.items.iter().any(|it| it.seq == 2) =>
            {
                break true;
            }
            Ok(_) => continue,
            Err(_) => break false,
        }
    };
    assert!(
        got1,
        "first PTY chunk must schedule immediate agent stream delta"
    );

    // Pin `last_agent_stream_wake_ms` to current monotonic ms so the second chunk is guaranteed
    // to land inside the 40 ms coalescing window regardless of how long wake 1 took.
    let pinned_now = daemon.monotonic_ms_nonzero();
    pane.last_agent_stream_wake_ms
        .store(pinned_now, Ordering::Release);
    {
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&transcript)
            .unwrap();
        writeln!(
            f,
            r#"{{"type":"assistant","isSidechain":false,"message":{{"role":"assistant","content":[{{"type":"text","text":"trailing wake 2"}}]}}}}"#
        )
        .unwrap();
    }
    // Second PTY chunk is suppressed within the 40 ms window, scheduling one trailing wake.
    // Do NOT send a third PTY chunk: the trailing wake must still deliver seq 3!
    daemon.parse_output(&pane, b"chunk-2-suppressed", None);
    let got2 = loop {
        match rx.recv_timeout(Duration::from_secs(2)) {
            Ok(ServerMessage::Event(Event::AgentStreamV2(d)))
                if d.items.iter().any(|it| it.seq == 3) =>
            {
                break true;
            }
            Ok(_) => continue,
            Err(_) => break false,
        }
    };
    assert!(
        got2,
        "suppressed PTY burst must deliver pending delta via trailing wake without a third chunk"
    );

    daemon.close_pane(pane_id);
    daemon.notify_shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn immediate_discovery_on_subscribe_agent_v2_and_agent_prompt() {
    let dir = std::env::temp_dir().join(format!(
        "thurm-immediate-discovery-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();

    let mut cfg = Config::default();
    cfg.agents.define.push(thurm_config::AgentDef {
        kind: "test-cat".into(),
        name: "TestCatAgent".into(),
        processes: vec!["cat".into()],
        argv: Vec::new(),
        working: Vec::new(),
        working_title: Vec::new(),
        attention: Vec::new(),
        launch: None,
        resume: None,
        resume_session: None,
        fork_session: None,
        interrupt_key: &[],
    });
    let daemon = Daemon::new(
        cfg,
        dir.join("test.sock"),
        dir.clone(),
        Arc::new(AtomicBool::new(false)),
    );
    let pane_id = daemon
        .create_pane(
            CreatePane {
                command: Some(vec!["/bin/cat".into()]),
                ..Default::default()
            },
            None,
        )
        .unwrap();
    let pane = daemon.pane(pane_id).unwrap();

    // Wait until /bin/cat is actually the foreground process (no monitor() running).
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        if let Some(fg) = pane.state.lock().pty.foreground_pgrp()
            && procinfo::process_info(fg).is_some_and(|info| info.name == "cat")
        {
            break;
        }
        assert!(Instant::now() < deadline, "cat did not become foreground");
        std::thread::sleep(Duration::from_millis(5));
    }
    // Confirm monitor never ran: agent and foreground are still None.
    {
        let st = pane.state.lock();
        assert!(st.info.agent.is_none());
        assert!(st.info.foreground.is_none());
    }

    // 1) SubscribeAgentV2 discovers foreground agent immediately without waiting for monitor.
    let (sub, _rx) = daemon.add_client();
    sub.agent_stream.store(true, Ordering::Relaxed);
    let _ = daemon
        .dispatch(
            &sub,
            Request::SubscribeAgentV2 {
                pane: pane_id,
                limit: Some(10),
            },
        )
        .unwrap();
    {
        let st = pane.state.lock();
        assert!(
            st.info.foreground.as_ref().is_some_and(|p| p.name == "cat"),
            "SubscribeAgentV2 must discover foreground process immediately"
        );
        assert!(
            st.info
                .agent
                .as_ref()
                .is_some_and(|a| a.name == "TestCatAgent"),
            "SubscribeAgentV2 must detect foreground agent immediately"
        );
    }

    // 2) On a hooked `agy` pane (whose `.pbtxt` hook path does not pre-populate
    // `conversation_path`) without prior monitor ticks, AgentPrompt must return `PromptTicket`
    // immediately even when background transcript discovery is stalled, and once discovery
    // unblocks it must cache `conversation_path` and register the OS watch.
    let agy_session_id = "sess-prompt-disc";
    let agy_pbtxt = dir
        .join("brain")
        .join(agy_session_id)
        .join("session.pbtxt");
    let agy_transcript = dir
        .join("brain")
        .join(agy_session_id)
        .join(".system_generated/logs/transcript.jsonl");
    std::fs::create_dir_all(agy_transcript.parent().unwrap()).unwrap();
    std::fs::write(&agy_pbtxt, "").unwrap();
    std::fs::write(&agy_transcript, "{}\n").unwrap();

    let daemon2 = Daemon::new(
        Config::default(),
        dir.join("test2.sock"),
        dir.clone(),
        Arc::new(AtomicBool::new(false)),
    );
    let pane2_id = daemon2
        .create_pane(
            CreatePane {
                command: Some(vec!["/bin/cat".into()]),
                ..Default::default()
            },
            None,
        )
        .unwrap();
    let pane2 = daemon2.pane(pane2_id).unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    let fg2 = loop {
        if let Some(fg) = pane2.state.lock().pty.foreground_pgrp()
            && procinfo::process_info(fg).is_some_and(|info| info.name == "cat")
        {
            break fg;
        }
        assert!(
            Instant::now() < deadline,
            "pane2 cat did not become foreground"
        );
        std::thread::sleep(Duration::from_millis(5));
    };
    let (sub2, _rx2) = daemon2.add_client();
    sub2.agent_stream.store(true, Ordering::Relaxed);
    daemon2
        .dispatch(
            &sub2,
            Request::AgentHook {
                pane: pane2_id,
                agent: "agy".into(),
                event: "session-start".into(),
                session_id: Some(agy_session_id.into()),
                message: None,
                transcript_path: Some(agy_pbtxt.to_string_lossy().into_owned()),
                pgrp: Some(fg2),
            },
        )
        .unwrap();
    pane2
        .state
        .lock()
        .agent_subscribers
        .insert(sub2.id, AgentStreamVersion::V2);
    assert!(
        pane2
            .state
            .lock()
            .agent
            .transcript_hint()
            .and_then(|h| h.conversation_path)
            .is_none()
    );
    assert!(pane2.state.lock().info.foreground.is_none());
    assert_eq!(daemon2.transcript_watcher.watched_pane_count(), 0);

    // Deliberately stall background transcript discovery: `submit_agent_prompt` must still
    // return `PromptTicket` immediately without waiting on discovery.
    let (disc_started_tx, disc_started_rx) = crossbeam_channel::bounded(1);
    let (disc_release_tx, disc_release_rx) = crossbeam_channel::bounded(1);
    *daemon2.test_prompt_discovery_hook.lock() = Some(Arc::new(move |pid| {
        if pid == pane2_id {
            let _ = disc_started_tx.send(());
            let _ = disc_release_rx.recv();
        }
    }));

    let submit_start = Instant::now();
    let ticket = daemon2
        .submit_agent_prompt(pane2_id, "run quick check", 5000)
        .expect("AgentPrompt should succeed immediately even when discovery is stalled");
    let _ = ticket;
    assert!(
        submit_start.elapsed() < Duration::from_millis(500),
        "submit_agent_prompt must not block on background transcript discovery"
    );
    assert!(
        pane2
            .state
            .lock()
            .info
            .foreground
            .as_ref()
            .is_some_and(|p| p.name == "cat"),
        "AgentPrompt must discover foreground process immediately"
    );

    // Wait for background discovery to enter the hook, then release it and assert transcript
    // caching and watch registration complete.
    disc_started_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("background prompt discovery should run");
    let _ = disc_release_tx.send(());
    let disc_deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let cached = pane2
            .state
            .lock()
            .agent
            .transcript_hint()
            .and_then(|h| h.conversation_path);
        daemon2.transcript_watcher.flush();
        if cached == Some(agy_transcript.clone())
            && daemon2.transcript_watcher.watched_pane_count() == 1
        {
            break;
        }
        assert!(
            Instant::now() < disc_deadline,
            "background prompt discovery did not cache transcript and register watch"
        );
        std::thread::sleep(Duration::from_millis(5));
    }

    *daemon2.test_prompt_discovery_hook.lock() = None;
    daemon.close_pane(pane_id);
    daemon.notify_shutdown();
    daemon2.close_pane(pane2_id);
    daemon2.notify_shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn write_temp_file_enforces_private_dir_caps_and_extension_formatting() {
    let base = std::env::temp_dir().join(format!("thurm-temp-caps-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).unwrap();

    // Symlinked temp directory is rejected.
    let target = base.join("real");
    std::fs::create_dir_all(&target).unwrap();
    let link = base.join("link");
    std::os::unix::fs::symlink(&target, &link).unwrap();
    assert!(write_temp_file(&link, "a.png", b"hi").is_err());

    let paste_dir = base.join("paste");
    // Empty filtered extension omits trailing dot.
    let no_dot = write_temp_file(&paste_dir, "foo.---", b"hello").unwrap();
    assert!(!no_dot.to_string_lossy().ends_with('.'));
    assert!(no_dot.extension().is_none());

    let dot_only = write_temp_file(&paste_dir, "foo.", b"hello").unwrap();
    assert!(!dot_only.to_string_lossy().ends_with('.'));

    let png = write_temp_file(&paste_dir, "img.png", b"png").unwrap();
    assert_eq!(png.extension().and_then(|e| e.to_str()), Some("png"));

    let bin = write_temp_file(&paste_dir, "noext", b"bin").unwrap();
    assert_eq!(bin.extension().and_then(|e| e.to_str()), Some("bin"));

    // Per-file cap rejects oversized payloads.
    assert!(write_temp_file_with_caps(&paste_dir, "big.bin", &[0u8; 64], 32, 1024).is_err());

    // Total directory cap rejects payloads that push usage over the limit.
    assert!(write_temp_file_with_caps(&paste_dir, "over.bin", &[0u8; 20], 100, 25).is_err());

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn shutdown_honors_kill_panes_flag() {
    let dir = std::env::temp_dir().join(format!("thurm-shutdown-kill-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let daemon = Daemon::new(
        Config::default(),
        dir.join("s.sock"),
        dir.join("state"),
        Arc::new(AtomicBool::new(false)),
    );
    let (client, _) = daemon.add_client();

    // kill_panes = false leaves running pane alive.
    let p_keep = daemon
        .create_pane(
            CreatePane {
                command: Some(vec!["/bin/sleep".into(), "60".into()]),
                ..Default::default()
            },
            None,
        )
        .unwrap();
    daemon
        .dispatch(&client, Request::Shutdown { kill_panes: false })
        .unwrap();
    std::thread::sleep(Duration::from_millis(100));
    {
        let pane = daemon.pane(p_keep).unwrap();
        assert!(pane.state.lock().pty.try_wait().is_none());
    }
    daemon.shutting_down.store(false, Ordering::Release);
    daemon.close_pane(p_keep);

    // kill_panes = true hangs up running panes.
    let p_kill = daemon
        .create_pane(
            CreatePane {
                command: Some(vec!["/bin/sleep".into(), "60".into()]),
                ..Default::default()
            },
            None,
        )
        .unwrap();
    daemon
        .dispatch(&client, Request::Shutdown { kill_panes: true })
        .unwrap();
    let pane = daemon.pane(p_kill).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while pane.state.lock().pty.try_wait().is_none() {
        assert!(
            Instant::now() < deadline,
            "pane was not hung up by Shutdown {{ kill_panes: true }}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wait_pool_caps_concurrency_and_agent_prompt_checks_before_submit() {
    let pool = WorkerPool::new("cap-test", 2, 0);
    let p1 = pool.try_reserve().unwrap();
    let p2 = pool.try_reserve().unwrap();
    assert!(matches!(
        pool.try_reserve(),
        Err(crate::worker_pool::PoolError::Full { capacity: 2, .. })
    ));
    drop(p1);
    let _p3 = pool.try_reserve().unwrap();
    drop(p2);

    // Verify panic safety releases permit.
    let panic_pool = Arc::new(WorkerPool::new("panic-test", 1, 0));
    let p_clone = Arc::clone(&panic_pool);
    let j = std::thread::spawn(move || {
        let _permit = p_clone.try_reserve().unwrap();
        panic!("intentional");
    });
    let _ = j.join();
    assert!(panic_pool.try_reserve().is_ok());

    // When wait_pool is full, AgentPrompt { wait: true } rejects before submitting input.
    let dir = std::env::temp_dir().join(format!("thurm-prompt-cap-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let daemon = Daemon::new(
        Config::default(),
        dir.join("s.sock"),
        dir.join("state"),
        Arc::new(AtomicBool::new(false)),
    );
    let pane = daemon
        .create_pane(
            CreatePane {
                command: Some(vec!["/bin/cat".into()]),
                ..Default::default()
            },
            None,
        )
        .unwrap();
    let (client, rx) = daemon.add_client();
    let mut held = Vec::new();
    while let Ok(permit) = daemon.wait_pool.try_reserve() {
        held.push(permit);
    }
    assert_eq!(held.len(), daemon.wait_pool.capacity());
    daemon.handle(
        &client,
        55,
        Request::AgentPrompt {
            pane,
            text: "should not be sent".into(),
            wait: true,
            timeout_ms: 1000,
        },
    );
    let msg = rx.recv_timeout(Duration::from_secs(2)).unwrap();
    assert!(matches!(
        msg,
        ServerMessage::Response {
            id: 55,
            result: Err(ref e)
        } if e.contains("worker pool \"wait\" is full")
    ));
    {
        let p = daemon.pane(pane).unwrap();
        assert!(
            !p.state
                .lock()
                .term
                .screen_text()
                .contains("should not be sent")
        );
    }
    drop(held);
    daemon.close_pane(pane);
    let _ = std::fs::remove_dir_all(&dir);
}

fn cat_agent_hook(daemon: &Daemon, pane: PaneId, fg: u32, agent: &str, event: &str) -> Request {
    // Keep agy's root-session presence probe inside the test directory.
    let transcript_path = (agent == "agy").then(|| {
        daemon
            .state_dir
            .join("brain/s-condvar/session.pbtxt")
            .to_string_lossy()
            .into_owned()
    });
    Request::AgentHook {
        pane,
        agent: agent.into(),
        event: event.into(),
        session_id: Some("s-condvar".into()),
        message: None,
        transcript_path,
        pgrp: Some(fg),
    }
}

fn setup_cat_pane(daemon: &Arc<Daemon>) -> (PaneId, u32) {
    let pane = daemon
        .create_pane(
            CreatePane {
                command: Some(vec!["/bin/cat".into()]),
                ..Default::default()
            },
            None,
        )
        .unwrap();
    let p = daemon.pane(pane).unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    let fg = loop {
        if let Some(fg) = p.state.lock().pty.foreground_pgrp()
            && procinfo::process_info(fg).is_some_and(|info| info.name == "cat")
        {
            break fg;
        }
        assert!(Instant::now() < deadline, "cat foreground process missing");
        std::thread::sleep(Duration::from_millis(5));
    };
    (pane, fg)
}

fn setup_hooked_cat_pane(daemon: &Arc<Daemon>, client: &Arc<Client>, agent: &str) -> (PaneId, u32) {
    let (pane, fg) = setup_cat_pane(daemon);
    daemon
        .dispatch(
            client,
            cat_agent_hook(daemon, pane, fg, agent, "session-start"),
        )
        .unwrap();
    (pane, fg)
}

fn recv_response(
    rx: &ClientReceiver,
    expected_id: u64,
    timeout: Duration,
) -> Result<Response, String> {
    let deadline = Instant::now() + timeout;
    loop {
        let rem = deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(rem) {
            Ok(ServerMessage::Response { id, result }) if id == expected_id => return result,
            Ok(ServerMessage::Event(_)) => continue,
            Ok(other) => panic!("unexpected server message for id {expected_id}: {other:?}"),
            Err(e) => panic!("timed out waiting for response id {expected_id}: {e}"),
        }
    }
}

fn wait_for_state_waiter(daemon: &Daemon, rx: &ClientReceiver, min_waiters: usize) {
    let deadline = Instant::now() + Duration::from_secs(2);
    while daemon.state_notify.waiters.load(Ordering::SeqCst) < min_waiters {
        if let Ok(ServerMessage::Response { id, result }) = rx.try_recv() {
            panic!("waiter returned early with response id={id}: {result:?}");
        }
        assert!(Instant::now() < deadline, "waiter did not register in time");
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn codex_cat_daemon(dir: &std::path::Path) -> Arc<Daemon> {
    let mut cfg = Config::default();
    cfg.agents.idle_after_ms = 0;
    let mut codex = thurm_config::builtin_agents()
        .into_iter()
        .find(|a| a.kind == "codex")
        .unwrap();
    codex.processes = vec!["cat".into()];
    cfg.agents.define.push(codex);
    Daemon::new(
        cfg,
        dir.join("s.sock"),
        dir.join("state"),
        Arc::new(AtomicBool::new(false)),
    )
}

fn codex_program(daemon: &Daemon, p: &Pane, group: Option<u32>, app: &str, state: &str) {
    let mut st = p.state.lock();
    st.term
        .advance(format!("\x1b]7501;state={state}:app={app}\x07").as_bytes());
    // Consume the synthetic report under the pane lock. Otherwise the PTY
    // reader can replay an older Idle event when cat echoes the prompt.
    let (mut events, writes) = st.term.drain_events_with_root_writes();
    assert_eq!(events.len(), 1);
    let Some(TermEvent::ProgramStatus(records)) = events.pop() else {
        panic!("expected an OSC 7501 program status event");
    };
    st.programs_pgrp = group;
    if writes == [true] {
        st.agent.program_root_pgrp = group;
    }
    daemon.apply_programs(&mut st, records);
}

fn codex_quiet_status(daemon: &Daemon, pane: &Pane, fg: u32) -> AgentStatus {
    let process = procinfo::process_info(fg).unwrap();
    let mut st = pane.state.lock();
    st.agent.update_without_transcript_io(
        &daemon.agent_defs.read(),
        Some(&process),
        "› Ask Codex",
        Duration::from_secs(5),
        Duration::from_secs(1),
    );
    st.info.agent = st.agent.state().cloned();
    st.info.agent.as_ref().unwrap().status
}

#[test]
fn codex_identical_root_write_replaces_owner_but_preserves_approval() {
    let dir = tempfile::tempdir().unwrap();
    let daemon = codex_cat_daemon(dir.path());
    for approval in [false, true] {
        let (pane, fg) = setup_cat_pane(&daemon);
        let p = daemon.pane(pane).unwrap();
        let done = b"\x1b]7501;state=done:app=codex\x07";
        codex_quiet_status(&daemon, &p, fg);
        daemon.parse_output(&p, done, Some(fg + 1));
        let old = p.state.lock().info.programs.clone();
        if approval {
            daemon.parse_output(&p, b"\x1b]9;Approval requested: run tests\x07", Some(fg));
        }
        daemon.parse_output(&p, done, Some(fg));
        assert_eq!(p.state.lock().info.programs, old);
        assert_eq!(p.state.lock().agent.program_root_pgrp, Some(fg));
        if approval {
            assert!(
                matches!(daemon.submit_agent_prompt(pane, "must not write", 2000),
                Err(e) if e.contains("needs input")),
                "unseen root bypassed the approval"
            );
        }
        daemon.acknowledge_programs(pane, &mut p.state.lock());
        daemon.parse_output(&p, b"\x1b]9;All checks passed.\x07", Some(fg));
        let status = codex_quiet_status(&daemon, &p, fg);
        assert_eq!(
            status,
            if approval {
                AgentStatus::NeedsInput
            } else {
                AgentStatus::Idle
            }
        );
        assert_eq!(
            daemon.submit_agent_prompt(pane, "follow up", 2000).is_ok(),
            !approval
        );
        daemon.close_pane(pane);
    }
}

#[test]
fn codex_root_handoff_preserves_writer_independently_of_last_child() {
    let dir = tempfile::tempdir().unwrap();
    for (legacy, seen) in [(false, true), (false, false), (true, true), (true, false)] {
        let source = codex_cat_daemon(dir.path());
        let (pane, fg) = setup_cat_pane(&source);
        let p = source.pane(pane).unwrap();
        source.parse_output(&p, b"\x1b]7501;state=done:app=codex\x07", Some(fg));
        if seen {
            source.acknowledge_programs(pane, &mut p.state.lock());
        }
        let child = if legacy { fg } else { fg + 1 };
        source.parse_output(
            &p,
            b"\x1b]7501;state=done:app=codex:id=child\x07",
            Some(child),
        );
        if seen {
            source.acknowledge_programs(pane, &mut p.state.lock());
        }
        assert!(source.quiesce_readers(Duration::from_secs(2), Duration::from_secs(5)));
        let mut json = serde_json::to_value(source.handoff(-1, false, None)).unwrap();
        assert_eq!(json["panes"][0]["program_root_pgrp"], fg);
        if legacy {
            json["panes"][0]
                .as_object_mut()
                .unwrap()
                .remove("program_root_pgrp");
        }
        let mut handoff: crate::upgrade::Handoff = serde_json::from_value(json).unwrap();
        // Give the adopter its own descriptor for the same isolated PTY.
        let entry = &mut handoff.panes[0];
        entry.fd = unsafe { libc::fcntl(entry.fd, libc::F_DUPFD_CLOEXEC, 3) };
        assert!(entry.fd >= 0);
        let adopted = codex_cat_daemon(dir.path());
        adopted.adopt(handoff);
        let q = adopted.pane(pane).unwrap();
        assert_eq!(q.state.lock().programs_pgrp, Some(child));
        assert_eq!(
            q.state.lock().agent.program_root_pgrp,
            (!legacy).then_some(fg)
        );
        adopted.acknowledge_programs(pane, &mut q.state.lock());
        assert_eq!(codex_quiet_status(&adopted, &q, fg), AgentStatus::Idle);
        adopted.parse_output(&q, b"\x1b]9;All checks passed.\x07", Some(fg));
        let status = codex_quiet_status(&adopted, &q, fg);
        assert_eq!(
            status,
            if legacy {
                AgentStatus::NeedsInput
            } else {
                AgentStatus::Idle
            }
        );
        assert_eq!(
            adopted.submit_agent_prompt(pane, "follow up", 2000).is_ok(),
            !legacy
        );
        adopted.close_pane(pane);
        source.resume_readers();
        source.close_pane(pane);
    }
}

#[test]
fn codex_legacy_attention_blocks_admission_under_finished_child() {
    let dir = tempfile::tempdir().unwrap();
    let daemon = codex_cat_daemon(dir.path());
    let (pane, fg) = setup_cat_pane(&daemon);
    let p = daemon.pane(pane).unwrap();
    assert_eq!(codex_quiet_status(&daemon, &p, fg), AgentStatus::Idle);
    daemon.parse_output(&p, b"\x1b]9;Review pending\x07", Some(fg));
    codex_program(&daemon, &p, Some(fg), "codex", "done:id=child");
    assert_eq!(codex_quiet_status(&daemon, &p, fg), AgentStatus::Done);
    assert!(
        matches!(daemon.submit_agent_prompt(pane, "must not write", 2000),
        Err(e) if e.contains("needs input")),
        "finished child admitted a legacy prompt"
    );
    assert!(!p.state.lock().agent.prompt.is_pending());
    daemon.close_pane(pane);
}

#[test]
fn codex_legacy_attention_survives_a_previous_groups_seen_root() {
    let dir = tempfile::tempdir().unwrap();
    let daemon = codex_cat_daemon(dir.path());
    for notify_first in [true, false] {
        let (pane, fg) = setup_cat_pane(&daemon);
        let p = daemon.pane(pane).unwrap();
        codex_program(&daemon, &p, Some(fg + 1), "codex", "done");
        daemon.acknowledge_programs(pane, &mut p.state.lock());
        assert!(p.state.lock().info.programs[0].seen);
        assert_eq!(codex_quiet_status(&daemon, &p, fg), AgentStatus::Idle);
        let notify = || daemon.parse_output(&p, b"\x1b]9;Review pending\x07", Some(fg));
        if notify_first {
            notify();
        }
        codex_program(&daemon, &p, Some(fg), "codex", "done:id=child");
        if !notify_first {
            notify();
        }
        daemon.acknowledge_programs(pane, &mut p.state.lock());
        assert_eq!(
            codex_quiet_status(&daemon, &p, fg),
            AgentStatus::NeedsInput,
            "notify_first={notify_first}"
        );
        codex_program(&daemon, &p, Some(fg), "codex", "done");
        daemon.acknowledge_programs(pane, &mut p.state.lock());
        assert_eq!(codex_quiet_status(&daemon, &p, fg), AgentStatus::Idle);
        codex_program(&daemon, &p, Some(fg), "codex", "clear");
        notify();
        assert_eq!(codex_quiet_status(&daemon, &p, fg), AgentStatus::NeedsInput);
        daemon.close_pane(pane);
    }
}

#[test]
fn codex_standalone_preview_behind_pty_proxy_allows_follow_up() {
    let dir = tempfile::tempdir().unwrap();
    let daemon = codex_cat_daemon(dir.path());
    let inner = "stty raw -echo; exec /bin/cat";
    #[cfg(target_os = "macos")]
    let cmd = vec!["script", "-q", "/dev/null", "/bin/sh", "-c", inner];
    #[cfg(not(target_os = "macos"))]
    let cmd = vec!["script", "-q", "-c", inner, "/dev/null"];
    let pane = daemon
        .create_pane(
            CreatePane {
                command: Some(cmd.into_iter().map(String::from).collect()),
                ..Default::default()
            },
            None,
        )
        .unwrap();
    let p = daemon.pane(pane).unwrap();
    let wait = |what: &str, ready: &dyn Fn(&mut PaneState) -> bool| {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !ready(&mut p.state.lock()) {
            assert!(Instant::now() < deadline, "waiting for {what}");
            std::thread::sleep(Duration::from_millis(10));
        }
    };
    wait("inner cat", &|st| {
        st.pty
            .foreground_pgrp()
            .and_then(procinfo::process_info)
            .is_some_and(|p| p.name == "cat")
    });
    let fg = p.state.lock().pty.foreground_pgrp().unwrap();
    assert_ne!(Some(fg), p.state.lock().pty.terminal_pgrp());
    assert_eq!(codex_quiet_status(&daemon, &p, fg), AgentStatus::Idle);
    p.write(b"start\x1b]9".to_vec());
    wait("split marker", &|st| {
        st.term.screen_text().contains("start")
    });
    p.write(b";All checks passed.\x07preview".to_vec());
    wait("standalone preview", &|st| {
        st.term.screen_text().contains("preview")
    });
    p.write(b"\x1b]7501;state=done:app=codex\x07".to_vec());
    wait("root", &|st| {
        st.info.programs.iter().any(|r| r.id.is_empty())
    });
    daemon.acknowledge_programs(pane, &mut p.state.lock());
    assert_eq!(codex_quiet_status(&daemon, &p, fg), AgentStatus::Idle);
    assert!(daemon.submit_agent_prompt(pane, "follow up", 2000).is_ok());
    daemon.close_pane(pane);
}

#[test]
fn codex_completion_notification_survives_ack_and_allows_follow_up() {
    let dir = tempfile::tempdir().unwrap();
    let daemon = codex_cat_daemon(dir.path());
    const PREVIEW: &str = "\x1b]9;All checks passed.\x07";
    const DONE: &str = "\x1b]7501;state=done:app=codex\x1b\\";
    let combined = format!("{PREVIEW}{DONE}");
    for order in [
        &[PREVIEW, "delay", DONE, "ack"][..],
        &[PREVIEW, DONE, "ack", PREVIEW, DONE, "ack", PREVIEW],
        &[PREVIEW, PREVIEW, DONE, "ack", PREVIEW],
        &[DONE, "ack", PREVIEW, PREVIEW],
        &[PREVIEW, DONE, "ack"],
        &[DONE, "ack", "delay", PREVIEW, PREVIEW],
        &[DONE, PREVIEW, "ack"],
        &[DONE, "ack", PREVIEW],
        &[combined.as_str(), "ack"],
        &[
            "\x1b]777;notify;Codex;All checks passed.\x1b\\",
            DONE,
            "ack",
        ],
    ] {
        let (pane, fg) = setup_cat_pane(&daemon);
        let p = daemon.pane(pane).unwrap();
        let tick = || codex_quiet_status(&daemon, &p, fg);
        tick();
        if !order.contains(&"delay") {
            codex_program(&daemon, &p, Some(fg), "codex", "working");
        }
        for &event in order {
            if event == "delay" {
                // Cross several monitor observations without relying on wall time.
                for _ in 0..10 {
                    tick();
                }
                continue;
            }
            if event == "ack" {
                assert_eq!(tick(), AgentStatus::Done);
                daemon.acknowledge_programs(pane, &mut p.state.lock());
            } else {
                let events = {
                    let mut st = p.state.lock();
                    st.term.advance(event.as_bytes());
                    st.term.drain_events_with_root_writes()
                };
                if event.contains("All checks") {
                    assert!(
                        events
                            .0
                            .iter()
                            .any(|e| matches!(e, TermEvent::Notify { title, body }
                        if matches!(title.as_str(), "" | "Codex") && body == "All checks passed."))
                    );
                }
                daemon.handle_term_events(&p, events, 0);
            }
            tick();
        }
        assert_eq!(tick(), AgentStatus::Idle, "{order:?}");
        assert!(p.state.lock().agent.state().unwrap().permission.is_none());
        assert!(daemon.submit_agent_prompt(pane, "follow up", 2000).is_ok());
        daemon.close_pane(pane);
    }
}

#[test]
fn first_codex_prompt_rejects_conflicting_program_status() {
    let dir = tempfile::tempdir().unwrap();
    let daemon = codex_cat_daemon(dir.path());
    let (client, _rx) = daemon.add_client();
    for (app, wrong_group, after_write) in [
        ("pi", false, false),
        ("codex", true, false),
        ("pi", false, true),
        ("codex", true, true),
    ] {
        let (pane, fg) = setup_cat_pane(&daemon);
        let p = daemon.pane(pane).unwrap();
        let group = Some(if wrong_group { fg + 1 } else { fg });
        if !after_write {
            codex_program(&daemon, &p, group, app, "idle");
        }
        let ticket = daemon.submit_agent_prompt(pane, "hello", 5000).unwrap();
        if after_write {
            codex_program(&daemon, &p, group, app, "idle");
        }
        daemon
            .dispatch(
                &client,
                cat_agent_hook(&daemon, pane, fg, "codex", "session-start"),
            )
            .unwrap();
        assert!(daemon.wait_agent_prompt(client.id, pane, ticket).is_err());
        daemon.close_pane(pane);
    }
}

fn codex_screen_working(daemon: &Daemon, p: &Pane) {
    let defs = daemon.agent_defs.read().clone();
    let mut st = p.state.lock();
    let fg = st.info.foreground.clone().unwrap();
    st.agent.update_without_transcript_io(
        &defs,
        Some(&fg),
        "",
        Duration::ZERO,
        Duration::from_secs(1),
    );
    let agent = st.agent.state().unwrap();
    assert_eq!(agent.status, AgentStatus::Working);
    assert!(!agent.hooked && agent.session_id.is_none());
    assert!(st.agent.prompt.is_pending());
}

#[test]
fn first_codex_prompt_acknowledging_retained_root_is_not_completion() {
    let dir = tempfile::tempdir().unwrap();
    let daemon = codex_cat_daemon(dir.path());
    let (client, _rx) = daemon.add_client();
    let (pane, fg) = setup_cat_pane(&daemon);
    let p = daemon.pane(pane).unwrap();
    let ticket = daemon.submit_agent_prompt(pane, "hello", 5000).unwrap();
    let program = |state| codex_program(&daemon, &p, Some(fg), "codex", state);
    // A result before any screen activity cannot belong to this turn.
    program("done");
    program("working:id=slow");
    {
        let mut st = p.state.lock();
        daemon.acknowledge_programs(pane, &mut st);
        assert!(st.info.programs.iter().any(|r| r.id.is_empty() && r.seen));
        assert!(st.agent.prompt.is_pending());
    }
    program("clear:id=slow");
    codex_screen_working(&daemon, &p);
    program("done:id=worker");
    assert!(p.state.lock().agent.prompt.is_pending());
    program("done");
    assert_eq!(
        daemon.wait_agent_prompt(client.id, pane, ticket),
        Ok(thurm_proto::AgentPromptOutcome::Completed)
    );
    daemon.close_pane(pane);
}

#[test]
fn first_codex_prompt_child_only_overlay_preserves_screen_transitions() {
    let dir = tempfile::tempdir().unwrap();
    let daemon = codex_cat_daemon(dir.path());
    let (client, _rx) = daemon.add_client();
    let (pane, fg) = setup_cat_pane(&daemon);
    let p = daemon.pane(pane).unwrap();
    let ticket = daemon.submit_agent_prompt(pane, "hello", 2000).unwrap();
    codex_program(&daemon, &p, Some(fg), "codex", "done:id=worker");
    let defs = daemon.agent_defs.read().clone();
    let screen = |idle| {
        let mut st = p.state.lock();
        let process = st.info.foreground.clone().unwrap();
        st.agent.update_without_transcript_io(
            &defs,
            Some(&process),
            "",
            idle,
            Duration::from_secs(1),
        );
        assert_eq!(st.agent.state().unwrap().status, AgentStatus::Done);
    };
    screen(Duration::ZERO);
    assert!(p.state.lock().agent.prompt.is_pending());
    screen(Duration::from_secs(2));
    assert!(
        !p.state.lock().agent.prompt.is_pending(),
        "hidden screen turn never finished"
    );
    assert_eq!(
        daemon.wait_agent_prompt(client.id, pane, ticket),
        Ok(thurm_proto::AgentPromptOutcome::Completed)
    );
    daemon.close_pane(pane);
}

#[test]
fn first_codex_prompt_child_done_cannot_mask_busy_screen_at_admission() {
    let dir = tempfile::tempdir().unwrap();
    let daemon = codex_cat_daemon(dir.path());
    let (pane, fg) = setup_cat_pane(&daemon);
    let p = daemon.pane(pane).unwrap();
    daemon.config.write().agents.idle_after_ms = 60_000;
    codex_program(&daemon, &p, Some(fg), "codex", "done:id=worker");
    assert!(daemon.submit_agent_prompt(pane, "duplicate", 2000).is_err());
    daemon.config.write().agents.idle_after_ms = 0;
    codex_program(&daemon, &p, Some(fg), "codex", "working");
    codex_program(&daemon, &p, Some(fg), "codex", "error:id=worker");
    assert_eq!(
        p.state.lock().agent.state().unwrap().status,
        AgentStatus::Error
    );
    assert!(daemon.submit_agent_prompt(pane, "duplicate", 2000).is_err());
    daemon.close_pane(pane);
}

#[test]
fn first_codex_prompt_child_cannot_replay_stale_root_over_new_hook() {
    let dir = tempfile::tempdir().unwrap();
    let daemon = codex_cat_daemon(dir.path());
    let (client, _rx) = daemon.add_client();
    let (pane, fg) = setup_cat_pane(&daemon);
    let p = daemon.pane(pane).unwrap();
    let ticket = daemon.submit_agent_prompt(pane, "hello", 5000).unwrap();
    let hook = |event| {
        daemon
            .dispatch(&client, cat_agent_hook(&daemon, pane, fg, "codex", event))
            .unwrap()
    };
    codex_program(&daemon, &p, Some(fg), "codex", "done");
    codex_program(&daemon, &p, Some(fg), "codex", "done:id=worker");
    hook("session-start");
    assert!(p.state.lock().agent.prompt.is_pending());
    hook("prompt-submit");
    {
        let st = p.state.lock();
        assert_eq!(st.agent.state().unwrap().status, AgentStatus::Done);
        assert_eq!(
            st.agent.prompt_status(st.agent.state().unwrap()),
            AgentStatus::Working
        );
    }
    assert!(daemon.submit_agent_prompt(pane, "duplicate", 2000).is_err());
    codex_program(&daemon, &p, Some(fg), "codex", "clear:id=worker");
    assert!(daemon.submit_agent_prompt(pane, "duplicate", 2000).is_err());
    hook("stop");
    assert_eq!(
        daemon.wait_agent_prompt(client.id, pane, ticket),
        Ok(thurm_proto::AgentPromptOutcome::Completed)
    );
    daemon.close_pane(pane);
}

#[test]
fn first_codex_prompt_root_approval_after_done_takes_priority() {
    let dir = tempfile::tempdir().unwrap();
    let daemon = codex_cat_daemon(dir.path());
    let (client, _rx) = daemon.add_client();
    let (pane, fg) = setup_cat_pane(&daemon);
    let p = daemon.pane(pane).unwrap();
    let ticket = daemon.submit_agent_prompt(pane, "hello", 2000).unwrap();
    for event in ["session-start", "prompt-submit"] {
        daemon
            .dispatch(&client, cat_agent_hook(&daemon, pane, fg, "codex", event))
            .unwrap();
    }
    codex_program(&daemon, &p, Some(fg), "codex", "done");
    assert!(p.state.lock().agent.prompt.has_root_result());
    codex_program(&daemon, &p, Some(fg), "codex", "blocked:kind=permission");
    assert_eq!(
        daemon.wait_agent_prompt(client.id, pane, ticket),
        Ok(thurm_proto::AgentPromptOutcome::NeedsInput)
    );
    daemon.close_pane(pane);
}

#[test]
fn first_codex_prompt_root_result_cannot_bypass_hook_input() {
    let dir = tempfile::tempdir().unwrap();
    let daemon = codex_cat_daemon(dir.path());
    let (client, _rx) = daemon.add_client();
    let (pane, fg) = setup_cat_pane(&daemon);
    let p = daemon.pane(pane).unwrap();
    let ticket = daemon.submit_agent_prompt(pane, "hello", 2000).unwrap();
    for event in ["session-start", "prompt-submit", "permission-prompt"] {
        daemon
            .dispatch(&client, cat_agent_hook(&daemon, pane, fg, "codex", event))
            .unwrap();
    }
    assert_eq!(
        p.state.lock().agent.state().unwrap().status,
        AgentStatus::NeedsInput
    );
    codex_program(&daemon, &p, Some(fg), "codex", "done");
    assert_eq!(
        daemon.wait_agent_prompt(client.id, pane, ticket),
        Ok(thurm_proto::AgentPromptOutcome::NeedsInput)
    );
    daemon.close_pane(pane);
}

#[test]
fn first_codex_prompt_fresh_root_finishes_matching_submit_without_stop() {
    let dir = tempfile::tempdir().unwrap();
    let daemon = codex_cat_daemon(dir.path());
    let (client, _rx) = daemon.add_client();
    for (result, retained) in [("done", false), ("error", false), ("done", true)] {
        let (pane, fg) = setup_cat_pane(&daemon);
        let p = daemon.pane(pane).unwrap();
        let ticket = daemon.submit_agent_prompt(pane, "hello", 2000).unwrap();
        let program = |state| codex_program(&daemon, &p, Some(fg), "codex", state);
        let hook = |event| {
            daemon
                .dispatch(&client, cat_agent_hook(&daemon, pane, fg, "codex", event))
                .unwrap()
        };
        hook("session-start");
        if retained {
            program(result);
        }
        hook("prompt-submit");
        if retained {
            program("working:id=slow");
            let mut st = p.state.lock();
            assert!(!st.agent.prompt.has_root_result());
            daemon.acknowledge_programs(pane, &mut st);
            assert!(!st.agent.prompt.has_root_result());
        }
        assert_eq!(
            p.state.lock().agent.state().unwrap().status,
            AgentStatus::Working
        );
        program(result);
        if retained {
            daemon.acknowledge_programs(pane, &mut p.state.lock());
        }
        assert_eq!(
            daemon.wait_agent_prompt(client.id, pane, ticket),
            Ok(thurm_proto::AgentPromptOutcome::Completed),
            "{result}"
        );
        daemon.close_pane(pane);
    }
}

#[test]
fn first_codex_prompt_root_done_outlives_slow_child_updates() {
    let dir = tempfile::tempdir().unwrap();
    let daemon = codex_cat_daemon(dir.path());
    let (client, _rx) = daemon.add_client();
    for action in ["none", "finish", "acknowledge", "error"] {
        let (pane, fg) = setup_cat_pane(&daemon);
        let p = daemon.pane(pane).unwrap();
        let ticket = daemon.submit_agent_prompt(pane, "hello", 5000).unwrap();
        codex_screen_working(&daemon, &p);
        let program = |state| codex_program(&daemon, &p, Some(fg), "codex", state);
        program("idle");
        program("working:id=slow");
        program("done:id=fast");
        assert!(p.state.lock().agent.prompt.is_pending());
        if action == "error" {
            program("error");
            daemon.acknowledge_programs(pane, &mut p.state.lock());
        } else {
            program("done");
        }
        assert_eq!(
            p.state.lock().agent.state().unwrap().status,
            AgentStatus::Working
        );
        if action == "finish" {
            program("done:id=slow");
        } else if action == "acknowledge" {
            daemon.acknowledge_programs(pane, &mut p.state.lock());
            program("working:id=other");
            let defs = daemon.agent_defs.read().clone();
            let mut st = p.state.lock();
            let process = st.info.foreground.clone().unwrap();
            // The child resumes output after a quiet interval.
            for idle in [Duration::from_secs(2), Duration::ZERO] {
                st.agent.update_without_transcript_io(
                    &defs,
                    Some(&process),
                    "",
                    idle,
                    Duration::from_secs(1),
                );
                assert_eq!(st.agent.state().unwrap().status, AgentStatus::Working);
            }
        }
        assert_eq!(
            daemon.wait_agent_prompt(client.id, pane, ticket),
            Ok(thurm_proto::AgentPromptOutcome::Completed)
        );
        assert!(!p.state.lock().agent.prompt.is_pending());
        daemon.close_pane(pane);
    }
}

#[test]
fn first_codex_prompt_child_result_holds_until_root_done() {
    let dir = tempfile::tempdir().unwrap();
    let daemon = codex_cat_daemon(dir.path());
    let (client, _rx) = daemon.add_client();
    for child in ["done", "error", "blocked:kind=question", "idle", "working"] {
        let (pane, fg) = setup_cat_pane(&daemon);
        let p = daemon.pane(pane).unwrap();
        let ticket = daemon.submit_agent_prompt(pane, "hello", 5000).unwrap();
        codex_screen_working(&daemon, &p);
        daemon.config.write().agents.idle_after_ms = 60_000;
        codex_program(
            &daemon,
            &p,
            Some(fg),
            "codex",
            &format!("{child}:id=worker"),
        );
        assert!(
            p.state.lock().agent.prompt.is_pending(),
            "{child} consumed the turn"
        );
        assert!(daemon.submit_agent_prompt(pane, "duplicate", 5000).is_err());
        daemon.config.write().agents.idle_after_ms = 0;
        codex_program(&daemon, &p, Some(fg), "codex", "done:id=worker");
        assert!(p.state.lock().agent.prompt.is_pending());
        codex_program(&daemon, &p, Some(fg), "codex", "done");
        assert!(
            !p.state.lock().agent.prompt.is_pending(),
            "{child} erased screen activity"
        );
        assert_eq!(
            daemon.wait_agent_prompt(client.id, pane, ticket),
            Ok(thurm_proto::AgentPromptOutcome::Completed)
        );
        assert!(daemon.submit_agent_prompt(pane, "follow up", 5000).is_ok());
        daemon.close_pane(pane);
    }
}

#[test]
fn first_codex_prompt_child_result_cannot_replace_session_start_or_submit() {
    let dir = tempfile::tempdir().unwrap();
    let daemon = codex_cat_daemon(dir.path());
    let (client, _rx) = daemon.add_client();
    let (pane, fg) = setup_cat_pane(&daemon);
    let p = daemon.pane(pane).unwrap();
    let ticket = daemon.submit_agent_prompt(pane, "hello", 5000).unwrap();
    codex_screen_working(&daemon, &p);
    let hook = |event| {
        daemon
            .dispatch(&client, cat_agent_hook(&daemon, pane, fg, "codex", event))
            .unwrap()
    };
    codex_program(&daemon, &p, Some(fg), "codex", "done:id=worker");
    hook("session-start");
    assert!(
        p.state.lock().agent.prompt.is_pending(),
        "child status lost the first binding"
    );
    hook("prompt-submit");
    codex_program(&daemon, &p, Some(fg), "codex", "done:id=second");
    assert!(daemon.submit_agent_prompt(pane, "duplicate", 5000).is_err());
    hook("stop");
    assert_eq!(
        daemon.wait_agent_prompt(client.id, pane, ticket),
        Ok(thurm_proto::AgentPromptOutcome::Completed)
    );
    daemon.close_pane(pane);
}

#[test]
fn first_codex_prompt_child_or_foreign_done_cannot_release_expired_reservation() {
    let dir = tempfile::tempdir().unwrap();
    let daemon = codex_cat_daemon(dir.path());
    let (client, _rx) = daemon.add_client();
    for expired in [false, true] {
        let (pane, fg) = setup_cat_pane(&daemon);
        let p = daemon.pane(pane).unwrap();
        let ticket = daemon
            .submit_agent_prompt(pane, "hello", if expired { 1 } else { 5000 })
            .unwrap();
        codex_screen_working(&daemon, &p);
        if expired {
            std::thread::sleep(Duration::from_millis(5));
        }
        codex_program(
            &daemon,
            &p,
            Some(if expired { fg } else { fg + 1 }),
            "codex",
            "done:id=worker",
        );
        codex_program(&daemon, &p, Some(fg), "codex", "done");
        assert!(
            p.state.lock().agent.prompt.is_pending(),
            "expired={expired}"
        );
        let outcome = daemon.wait_agent_prompt(client.id, pane, ticket);
        if expired {
            assert_eq!(outcome, Ok(thurm_proto::AgentPromptOutcome::Timeout));
        } else {
            assert!(outcome.is_err());
        }
        daemon.close_pane(pane);
    }
}

#[test]
fn first_codex_prompt_screen_working_then_program_done_releases_wait_and_latch() {
    let dir = tempfile::tempdir().unwrap();
    let daemon = codex_cat_daemon(dir.path());
    let (client, _rx) = daemon.add_client();
    for report_working in [false, true] {
        let (pane, fg) = setup_cat_pane(&daemon);
        let p = daemon.pane(pane).unwrap();
        let ticket = daemon.submit_agent_prompt(pane, "hello", 2000).unwrap();
        codex_screen_working(&daemon, &p);
        if report_working {
            codex_program(&daemon, &p, Some(fg), "codex", "working");
            assert!(p.state.lock().agent.prompt.is_pending());
        }
        codex_program(&daemon, &p, Some(fg), "codex", "done");
        {
            let st = p.state.lock();
            let agent = st.agent.state().unwrap();
            assert!(agent.hooked && agent.session_id.is_none());
            assert_eq!(agent.status, AgentStatus::Done);
        }
        assert_eq!(
            daemon.wait_agent_prompt(client.id, pane, ticket),
            Ok(thurm_proto::AgentPromptOutcome::Completed)
        );
        assert!(!p.state.lock().agent.prompt.is_pending());
        assert!(daemon.submit_agent_prompt(pane, "follow up", 2000).is_ok());
        daemon.close_pane(pane);
    }
}

#[test]
fn first_codex_prompt_program_done_requires_a_matching_unbound_screen_turn() {
    let dir = tempfile::tempdir().unwrap();
    let daemon = codex_cat_daemon(dir.path());
    let (client, _rx) = daemon.add_client();
    for case in [
        "no activity",
        "bound",
        "foreign group",
        "unknown group",
        "foreign program",
        "interrupted",
    ] {
        let (pane, fg) = setup_cat_pane(&daemon);
        let p = daemon.pane(pane).unwrap();
        let ticket = daemon.submit_agent_prompt(pane, "hello", 2000).unwrap();
        if case != "no activity" {
            codex_screen_working(&daemon, &p);
        }
        if case == "bound" {
            daemon
                .dispatch(
                    &client,
                    cat_agent_hook(&daemon, pane, fg, "codex", "session-start"),
                )
                .unwrap();
            assert!(p.state.lock().agent.state().unwrap().session_id.is_some());
        }
        if case == "interrupted" {
            p.state.lock().agent.prompt.interrupted();
        }
        let group = match case {
            "foreign group" => Some(fg + 1),
            "unknown group" => None,
            _ => Some(fg),
        };
        let app = if case == "foreign program" {
            "pi"
        } else {
            "codex"
        };
        codex_program(&daemon, &p, group, app, "done");
        assert!(p.state.lock().agent.prompt.is_pending(), "{case}");
        assert!(
            daemon.submit_agent_prompt(pane, "duplicate", 2000).is_err(),
            "{case}"
        );
        if case == "bound" {
            let mut submit = cat_agent_hook(&daemon, pane, fg, "codex", "prompt-submit");
            if let Request::AgentHook { session_id, .. } = &mut submit {
                *session_id = Some("other".into());
            }
            daemon.dispatch(&client, submit).unwrap();
        }
        if case != "no activity" {
            assert!(
                daemon.wait_agent_prompt(client.id, pane, ticket).is_err(),
                "{case}"
            );
        }
        daemon.close_pane(pane);
    }
}

#[test]
fn first_codex_prompt_blocked_after_masked_submit_needs_input() {
    let dir = tempfile::tempdir().unwrap();
    let daemon = codex_cat_daemon(dir.path());
    let (client, _rx) = daemon.add_client();
    let (pane, fg) = setup_cat_pane(&daemon);
    let p = daemon.pane(pane).unwrap();
    codex_program(&daemon, &p, Some(fg), "codex", "idle");
    let ticket = daemon.submit_agent_prompt(pane, "hello", 2000).unwrap();
    for event in ["session-start", "prompt-submit"] {
        daemon
            .dispatch(&client, cat_agent_hook(&daemon, pane, fg, "codex", event))
            .unwrap();
        let st = p.state.lock();
        assert_eq!(st.agent.state().unwrap().status, AgentStatus::Idle);
        assert!(st.agent.prompt.is_pending());
    }
    codex_program(&daemon, &p, Some(fg), "codex", "blocked:kind=question");
    assert_eq!(
        p.state.lock().agent.state().unwrap().status,
        AgentStatus::NeedsInput
    );
    assert_eq!(
        daemon.wait_agent_prompt(client.id, pane, ticket),
        Ok(thurm_proto::AgentPromptOutcome::NeedsInput)
    );
    daemon.close_pane(pane);
}

#[test]
fn first_codex_prompt_accepts_matching_program_status_before_hooks() {
    let dir = tempfile::tempdir().unwrap();
    let daemon = codex_cat_daemon(dir.path());
    let (client, _rx) = daemon.add_client();
    // Fresh output makes the screen detector report Working. Codex's OSC 7501
    // Idle wins, then becomes Working before SessionStart on the first send.
    daemon.config.write().agents.idle_after_ms = 60_000;
    for working_before_start in [true, false] {
        let (pane, fg) = setup_cat_pane(&daemon);
        let p = daemon.pane(pane).unwrap();
        let program = |state: &str| codex_program(&daemon, &p, Some(fg), "codex", state);
        let hook = |event| {
            daemon
                .dispatch(&client, cat_agent_hook(&daemon, pane, fg, "codex", event))
                .unwrap()
        };
        program("idle");
        let ticket = daemon.submit_agent_prompt(pane, "hello", 5000).unwrap();
        {
            let st = p.state.lock();
            let a = st.agent.state().unwrap();
            assert!(a.hooked && a.session_id.is_none() && a.turns == 0);
            assert_eq!(a.status, AgentStatus::Idle);
        }
        if working_before_start {
            program("working");
        }
        hook("session-start");
        assert!(
            p.state.lock().agent.prompt.is_pending(),
            "program status lost the reservation"
        );
        hook("prompt-submit");
        if !working_before_start {
            assert!(
                p.state.lock().agent.prompt.is_pending(),
                "OSC Idle masks Working"
            );
            program("working");
        }
        assert!(!p.state.lock().agent.prompt.is_pending());
        hook("stop");
        assert_eq!(
            p.state.lock().agent.state().unwrap().status,
            AgentStatus::Working
        );
        program("done");
        assert_eq!(
            daemon.wait_agent_prompt(client.id, pane, ticket),
            Ok(thurm_proto::AgentPromptOutcome::Completed)
        );
        assert!(daemon.submit_agent_prompt(pane, "follow up", 5000).is_ok());
        daemon.close_pane(pane);
    }
}

#[test]
fn first_codex_prompt_failed_write_and_cancelled_wait_cannot_bind() {
    let dir = tempfile::tempdir().unwrap();
    let daemon = codex_cat_daemon(dir.path());
    let (client, _rx) = daemon.add_client();
    let (pane, fg) = setup_cat_pane(&daemon);
    let p = daemon.pane(pane).unwrap();
    p.pty_outbox.mu.lock().closed = true;
    assert!(
        matches!(daemon.submit_agent_prompt(pane, "failed", 5000), Err(e) if e.contains("closed"))
    );
    assert!(!p.state.lock().agent.prompt.is_pending());
    p.pty_outbox.mu.lock().closed = false;

    let ticket = daemon.submit_agent_prompt(pane, "hello", 5000).unwrap();
    assert_eq!(
        daemon.wait_agent_prompt(u64::MAX, pane, ticket),
        Ok(thurm_proto::AgentPromptOutcome::Timeout)
    );
    assert!(p.state.lock().agent.prompt.is_pending());
    daemon
        .dispatch(
            &client,
            cat_agent_hook(&daemon, pane, fg, "codex", "session-start"),
        )
        .unwrap();
    assert!(!p.state.lock().agent.prompt.is_pending());
    daemon.close_pane(pane);
}

#[test]
fn first_codex_prompt_waits_through_lazy_session_start() {
    let dir = tempfile::tempdir().unwrap();
    let daemon = codex_cat_daemon(dir.path());
    let (client, _rx) = daemon.add_client();
    let (pane, fg) = setup_cat_pane(&daemon);
    let hook = |event| {
        daemon
            .dispatch(&client, cat_agent_hook(&daemon, pane, fg, "codex", event))
            .unwrap()
    };
    for turn in 0..2 {
        let ticket = daemon.submit_agent_prompt(pane, "hello", 5000).unwrap();
        if turn == 0 {
            let p = daemon.pane(pane).unwrap();
            let st = p.state.lock();
            let agent = st.agent.state().unwrap();
            assert_eq!(agent.kind, "codex");
            assert_eq!(agent.status, AgentStatus::Idle);
            assert!(!agent.hooked && agent.session_id.is_none());
            drop(st);
            hook("session-start");
            assert!(
                p.state.lock().agent.prompt.is_pending(),
                "session-start lost the pending first prompt"
            );
            assert!(daemon.submit_agent_prompt(pane, "duplicate", 5000).is_err());
            let polled = Arc::new(AtomicBool::new(false));
            let observed = polled.clone();
            let polling_pane = p.clone();
            daemon
                .handle_agent_hook_inner(
                    pane,
                    "codex".into(),
                    "prompt-submit".into(),
                    Some("s-condvar".into()),
                    None,
                    Some(dir.path().join("session.jsonl").display().to_string()),
                    Some(fg),
                    None,
                    false,
                    Some(Box::new(move || {
                        observed.store(true, Ordering::Relaxed);
                        let st = polling_pane.state.lock();
                        assert_eq!(st.agent.state().unwrap().status, AgentStatus::Idle);
                        assert!(st.agent.prompt.is_pending());
                    })),
                )
                .unwrap();
            assert!(polled.load(Ordering::Relaxed));
            let st = p.state.lock();
            assert_eq!(st.agent.state().unwrap().status, AgentStatus::Working);
            assert!(!st.agent.prompt.is_pending());
        } else {
            hook("prompt-submit");
        }
        hook("stop");
        assert_eq!(
            daemon.wait_agent_prompt(client.id, pane, ticket),
            Ok(thurm_proto::AgentPromptOutcome::Completed)
        );
    }
    daemon.close_pane(pane);
}

#[test]
fn provider_follow_up_prompts_reach_the_pty_and_complete() {
    for agent in ["agy", "claude", "codex", "pi"] {
        let dir = tempfile::tempdir().unwrap();
        let daemon = Daemon::new(
            Config::default(),
            dir.path().join("s.sock"),
            dir.path().join("state"),
            Arc::new(AtomicBool::new(false)),
        );
        let (client, rx) = daemon.add_client();
        let (pane, fg) = setup_hooked_cat_pane(&daemon, &client, agent);
        let p = daemon.pane(pane).unwrap();
        let hook = |event: &str| {
            daemon
                .dispatch(&client, cat_agent_hook(&daemon, pane, fg, agent, event))
                .unwrap();
        };
        for (id, text) in [(1, "first request"), (2, "follow up request")] {
            daemon.handle(
                &client,
                id,
                Request::AgentPrompt {
                    pane,
                    text: text.into(),
                    wait: true,
                    timeout_ms: 5000,
                },
            );
            wait_for_state_waiter(&daemon, &rx, 1);
            let deadline = Instant::now() + Duration::from_secs(2);
            while !p.state.lock().term.screen_text().contains(text) {
                assert!(Instant::now() < deadline, "{agent} PTY missing {text}");
                std::thread::sleep(Duration::from_millis(5));
            }
            hook("prompt-submit");
            if agent == "agy" {
                hook("prompt-submit");
            }
            hook("stop");
            let response = recv_response(&rx, id, Duration::from_secs(2));
            assert!(
                matches!(
                    response,
                    Ok(Response::AgentPrompt(
                        thurm_proto::AgentPromptOutcome::Completed
                    ))
                ),
                "{agent} {text}: {response:?}"
            );
        }
        daemon.close_pane(pane);
    }
}

#[test]
fn wait_agent_prompt_wakes_immediately_via_condvar() {
    const CONDVAR_WAKE_BOUND: Duration = Duration::from_millis(1500);
    let dir = test_dir("condvar-prompt-wake");
    let daemon = Daemon::new(
        Config::default(),
        dir.join("s.sock"),
        dir.join("state"),
        Arc::new(AtomicBool::new(false)),
    );
    let (client, rx) = daemon.add_client();
    let (pane, fg) = setup_hooked_cat_pane(&daemon, &client, "claude");

    // 1) Wakeup on agent state change (prompt-submit -> stop).
    daemon.handle(
        &client,
        1,
        Request::AgentPrompt {
            pane,
            text: "hello".into(),
            wait: true,
            timeout_ms: 5000,
        },
    );
    wait_for_state_waiter(&daemon, &rx, 1);
    daemon
        .dispatch(
            &client,
            Request::AgentHook {
                pane,
                agent: "claude".into(),
                event: "prompt-submit".into(),
                session_id: Some("s-condvar".into()),
                message: None,
                transcript_path: None,
                pgrp: Some(fg),
            },
        )
        .unwrap();
    let t0 = Instant::now();
    daemon
        .dispatch(
            &client,
            Request::AgentHook {
                pane,
                agent: "claude".into(),
                event: "stop".into(),
                session_id: Some("s-condvar".into()),
                message: None,
                transcript_path: None,
                pgrp: Some(fg),
            },
        )
        .unwrap();
    let res = recv_response(&rx, 1, CONDVAR_WAKE_BOUND);
    assert!(t0.elapsed() < CONDVAR_WAKE_BOUND);
    assert!(matches!(
        res,
        Ok(Response::AgentPrompt(
            thurm_proto::AgentPromptOutcome::Completed
        ))
    ));

    // 2) Wakeup on prompt interrupt (Input).
    daemon.handle(
        &client,
        2,
        Request::AgentPrompt {
            pane,
            text: "two".into(),
            wait: true,
            timeout_ms: 5000,
        },
    );
    wait_for_state_waiter(&daemon, &rx, 1);
    let t0 = Instant::now();
    daemon
        .dispatch(
            &client,
            Request::Input {
                pane,
                data: b"x".to_vec(),
            },
        )
        .unwrap();
    let res = recv_response(&rx, 2, CONDVAR_WAKE_BOUND);
    assert!(t0.elapsed() < CONDVAR_WAKE_BOUND);
    assert!(res.is_err());

    // Clear `pending` after the input interrupt before starting the next submission.
    daemon
        .dispatch(
            &client,
            Request::AgentHook {
                pane,
                agent: "claude".into(),
                event: "session-start".into(),
                session_id: Some("s-condvar".into()),
                message: None,
                transcript_path: None,
                pgrp: Some(fg),
            },
        )
        .unwrap();

    // 3) Wakeup on terminal attach (after prompt-submit clears pending).
    let (attacher, _) = daemon.add_client();
    daemon.handle(
        &client,
        3,
        Request::AgentPrompt {
            pane,
            text: "three".into(),
            wait: true,
            timeout_ms: 5000,
        },
    );
    wait_for_state_waiter(&daemon, &rx, 1);
    daemon
        .dispatch(
            &client,
            Request::AgentHook {
                pane,
                agent: "claude".into(),
                event: "prompt-submit".into(),
                session_id: Some("s-condvar".into()),
                message: None,
                transcript_path: None,
                pgrp: Some(fg),
            },
        )
        .unwrap();
    let t0 = Instant::now();
    daemon
        .dispatch(
            &attacher,
            Request::AttachTerminal {
                pane,
                size: PaneSize {
                    cols: 80,
                    rows: 24,
                    ..Default::default()
                },
            },
        )
        .unwrap();
    let res = recv_response(&rx, 3, CONDVAR_WAKE_BOUND);
    assert!(t0.elapsed() < CONDVAR_WAKE_BOUND);
    assert!(matches!(res, Err(ref e) if e.contains("attached terminal")));
    daemon
        .dispatch(&attacher, Request::DetachTerminal { pane })
        .unwrap();
    daemon
        .dispatch(
            &client,
            Request::AgentHook {
                pane,
                agent: "claude".into(),
                event: "stop".into(),
                session_id: Some("s-condvar".into()),
                message: None,
                transcript_path: None,
                pgrp: Some(fg),
            },
        )
        .unwrap();

    // 4) Wakeup on client disconnect (direct wait_agent_prompt call returns Timeout).
    let (ephemeral, erx) = daemon.add_client();
    let ticket = daemon.submit_agent_prompt(pane, "four", 5000).unwrap();
    let (tx4, rx4) = crossbeam_channel::bounded(1);
    {
        let d = Arc::clone(&daemon);
        let cid = ephemeral.id;
        std::thread::spawn(move || {
            let _ = tx4.send(d.wait_agent_prompt(cid, pane, ticket));
        });
    }
    wait_for_state_waiter(&daemon, &erx, 1);
    let t0 = Instant::now();
    daemon.remove_client(ephemeral.id);
    let res = rx4.recv_timeout(CONDVAR_WAKE_BOUND).unwrap();
    assert!(t0.elapsed() < CONDVAR_WAKE_BOUND);
    assert_eq!(res, Ok(thurm_proto::AgentPromptOutcome::Timeout));

    // Reset pending prompt before testing pane exit wakeup.
    daemon
        .dispatch(
            &client,
            Request::AgentHook {
                pane,
                agent: "claude".into(),
                event: "session-start".into(),
                session_id: Some("s-condvar".into()),
                message: None,
                transcript_path: None,
                pgrp: Some(fg),
            },
        )
        .unwrap();

    // 5) Wakeup on pane exit.
    daemon.handle(
        &client,
        5,
        Request::AgentPrompt {
            pane,
            text: "five".into(),
            wait: true,
            timeout_ms: 5000,
        },
    );
    wait_for_state_waiter(&daemon, &rx, 1);
    let t0 = Instant::now();
    assert!(daemon.close_pane(pane));
    let res = recv_response(&rx, 5, CONDVAR_WAKE_BOUND);
    assert!(t0.elapsed() < CONDVAR_WAKE_BOUND);
    assert!(matches!(
        res,
        Ok(Response::AgentPrompt(
            thurm_proto::AgentPromptOutcome::Exited
        ))
    ));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn request_wait_wakes_immediately_via_condvar() {
    const CONDVAR_WAKE_BOUND: Duration = Duration::from_millis(1500);
    let dir = test_dir("condvar-wait-wake");
    let daemon = Daemon::new(
        Config::default(),
        dir.join("s.sock"),
        dir.join("state"),
        Arc::new(AtomicBool::new(false)),
    );
    let (client, rx) = daemon.add_client();
    let (pane, fg) = setup_hooked_cat_pane(&daemon, &client, "claude");
    let p = daemon.pane(pane).unwrap();

    // 1) Wakeup on WaitCondition::Match via parse_output.
    daemon.handle(
        &client,
        10,
        Request::Wait {
            pane,
            until: WaitCondition::Match {
                regex: "CONDVAR_MATCH_TOKEN".into(),
            },
            timeout_ms: Some(5000),
        },
    );
    wait_for_state_waiter(&daemon, &rx, 1);
    let t0 = Instant::now();
    daemon.parse_output(&p, b"CONDVAR_MATCH_TOKEN\r\n", None);
    let res = recv_response(&rx, 10, CONDVAR_WAKE_BOUND);
    assert!(t0.elapsed() < CONDVAR_WAKE_BOUND);
    assert!(matches!(res, Ok(Response::Wait(WaitOutcome::Satisfied))));

    // 2) Wakeup on WaitCondition::AgentStatus via AgentHook.
    daemon.handle(
        &client,
        11,
        Request::Wait {
            pane,
            until: WaitCondition::AgentStatus(AgentStatus::Done),
            timeout_ms: Some(5000),
        },
    );
    wait_for_state_waiter(&daemon, &rx, 1);
    let t0 = Instant::now();
    daemon
        .dispatch(
            &client,
            Request::AgentHook {
                pane,
                agent: "claude".into(),
                event: "stop".into(),
                session_id: Some("s-condvar".into()),
                message: None,
                transcript_path: None,
                pgrp: Some(fg),
            },
        )
        .unwrap();
    let res = recv_response(&rx, 11, CONDVAR_WAKE_BOUND);
    assert!(t0.elapsed() < CONDVAR_WAKE_BOUND);
    assert!(matches!(res, Ok(Response::Wait(WaitOutcome::Satisfied))));

    // 3) Wakeup on client disconnect (direct wait call returns Timeout).
    let (ephemeral, erx) = daemon.add_client();
    let (tx3, rx3) = crossbeam_channel::bounded(1);
    {
        let d = Arc::clone(&daemon);
        let cid = ephemeral.id;
        std::thread::spawn(move || {
            let _ = tx3.send(d.wait(cid, pane, WaitCondition::Exit, Some(5000)));
        });
    }
    wait_for_state_waiter(&daemon, &erx, 1);
    let t0 = Instant::now();
    daemon.remove_client(ephemeral.id);
    let res = rx3.recv_timeout(CONDVAR_WAKE_BOUND).unwrap();
    assert!(t0.elapsed() < CONDVAR_WAKE_BOUND);
    assert_eq!(res, Ok(WaitOutcome::Timeout));

    // 4) Wakeup on WaitCondition::Exit via close_pane.
    daemon.handle(
        &client,
        12,
        Request::Wait {
            pane,
            until: WaitCondition::Exit,
            timeout_ms: Some(5000),
        },
    );
    wait_for_state_waiter(&daemon, &rx, 1);
    let t0 = Instant::now();
    assert!(daemon.close_pane(pane));
    let res = recv_response(&rx, 12, CONDVAR_WAKE_BOUND);
    assert!(t0.elapsed() < CONDVAR_WAKE_BOUND);
    assert!(matches!(
        res,
        Ok(Response::Wait(WaitOutcome::Exited { code: None }))
    ));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn push_toggle_off_then_read_clears_last_notice_and_notified() {
    use std::io::{BufRead, BufReader, Read, Write};
    let dir = test_dir("push-toggle-read");
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let relay = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let (tx, posts) = unbounded::<(String, serde_json::Value)>();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut first = String::new();
            let mut len = 0usize;
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                    break;
                }
                if first.is_empty() {
                    first = line.clone();
                }
                if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    len = v.trim().parse().unwrap_or(0);
                }
            }
            let mut body = vec![0; len];
            let _ = reader.read_exact(&mut body);
            let _ = stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
            let path = first.split(' ').nth(1).unwrap_or("").to_owned();
            let val: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
            let _ = tx.send((path, val));
        }
    });
    let mut config = Config::default();
    config.push.relay = "https://push.example.net".into();
    let daemon = Daemon::new(
        config,
        dir.join("s.sock"),
        dir.join("state"),
        Arc::new(AtomicBool::new(false)),
    );
    daemon
        .push
        .register(crate::push::Device {
            device: "d1".into(),
            relay,
            secret: "s".repeat(32),
            host: "studio".into(),
            name: "iPhone".into(),
            ..Default::default()
        })
        .unwrap();
    assert!(daemon.push.has_active_devices());
    assert!(daemon.push.has_registered_devices());

    let notify = || Event::Notify {
        pane: 1,
        title: "Claude Code".into(),
        body: "done".into(),
        permission: None,
        sound: Some("default".into()),
    };
    daemon.broadcast(notify(), true);
    let (path, val) = posts.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(path, "/v1/push");
    assert_eq!(val["pane"], 1);

    // Toggle push off, read the pane while off, wait for push_pool to process `read`.
    daemon.push.set_enabled(false);
    assert!(!daemon.push.has_active_devices());
    assert!(daemon.push.has_registered_devices());
    daemon.pane_read(1);
    let (barrier_tx, barrier_rx) = crossbeam_channel::bounded(1);
    daemon
        .push_pool
        .try_submit(move || {
            let _ = barrier_tx.send(());
        })
        .unwrap();
    barrier_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    assert!(
        posts.recv_timeout(Duration::from_millis(150)).is_err(),
        "read while disabled must not post to relay"
    );

    // Toggle push back on within 30s: the cleared `last_notice` allows the next notice at once.
    daemon.push.set_enabled(true);
    daemon.broadcast(notify(), true);
    let (path, val) = posts.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(path, "/v1/push");
    assert_eq!(val["pane"], 1);

    daemon.push.settle();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn agent_hook_phase_1_broadcasts_dead_report_owner_invalidation_before_poll() {
    let dir = test_dir("hook-phase1-invalidate");
    let daemon = Daemon::new(
        Config::default(),
        dir.join("s.sock"),
        dir.join("state"),
        Arc::new(AtomicBool::new(false)),
    );
    let (client, rx) = daemon.add_client();
    let pid_file = dir.join("child.pid");
    let pid_tmp = dir.join("child.pid.tmp");
    let script = format!(
        "sh -c 'printf \"%s\" \"$$\" > \"$1\" && mv \"$1\" \"$2\" && exec /bin/sleep 60' _ {} {}; exec /bin/sleep 60",
        crate::shell::shell_quote(&pid_tmp.display().to_string()),
        crate::shell::shell_quote(&pid_file.display().to_string()),
    );
    let pane = daemon
        .create_pane(
            CreatePane {
                command: Some(vec!["sh".into(), "-c".into(), script]),
                ..Default::default()
            },
            None,
        )
        .unwrap();
    let sh_pid = daemon.pane(pane).unwrap().state.lock().info.pid.unwrap();

    // Wait for the inner `sh` to atomically publish its PID and exec `/bin/sleep 60`.
    let deadline = Instant::now() + Duration::from_secs(5);
    let child_pid: u32 = loop {
        if let Ok(text) = std::fs::read_to_string(&pid_file)
            && let Ok(pid) = text.trim().parse::<u32>()
            && procinfo::process_info(pid).is_some_and(|p| p.name == "sleep")
        {
            break pid;
        }
        assert!(Instant::now() < deadline, "sleep child did not exec");
        std::thread::sleep(Duration::from_millis(10));
    };

    daemon
        .dispatch(
            &client,
            Request::AgentReport {
                pane,
                report: thurm_proto::AgentReport {
                    agent: "codex".into(),
                    owner_pid: child_pid,
                    instance: "inst-1".into(),
                    sequence: 1,
                    status: AgentStatus::Working,
                    session_id: None,
                    message: Some("running".into()),
                    resume_argv: None,
                },
            },
        )
        .unwrap();
    assert!(daemon.pane(pane).unwrap().state.lock().info.agent.is_some());

    // Kill the reporting child while `sh` moves to the second `sleep 60` so the pane stays alive.
    unsafe { libc::kill(child_pid as libc::pid_t, libc::SIGKILL) };
    let deadline = Instant::now() + Duration::from_secs(5);
    while procinfo::live_process_birth(child_pid).is_some() {
        assert!(Instant::now() < deadline, "dead report owner lingered");
        std::thread::sleep(Duration::from_millis(10));
    }
    while rx.try_recv().is_ok() {}

    // A hook that enters `HookPhase::Poll` (transcript_path present) must still broadcast the
    // invalidated dead report owner's `PaneInfo(agent: None)` immediately in Phase 1.
    let transcript = dir.join("claude-session.jsonl");
    std::fs::write(
        &transcript,
        "{\"type\":\"summary\",\"summary\":\"Topic\"}\n",
    )
    .unwrap();
    daemon
        .dispatch(
            &client,
            Request::AgentHook {
                pane,
                agent: "claude".into(),
                event: "session-start".into(),
                session_id: Some("s-phase1".into()),
                message: None,
                transcript_path: Some(transcript.display().to_string()),
                pgrp: Some(sh_pid),
            },
        )
        .unwrap();

    let mut pane_infos = Vec::new();
    while let Ok(msg) = rx.try_recv() {
        if let ServerMessage::Event(Event::PaneInfo(info)) = msg
            && info.id == pane
        {
            pane_infos.push(info.agent.map(|a| a.kind));
        }
    }
    assert!(
        pane_infos.len() >= 2
            && pane_infos[0].is_none()
            && pane_infos[1].as_deref() == Some("claude"),
        "expected Phase 1 invalidation PaneInfo(None) before Phase 2 PaneInfo(Some(claude)), got {pane_infos:?}"
    );

    daemon.close_pane(pane);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn osc7501_blocked_kind_routes_hooks_notifications_and_push_without_synthesizing_permission_id() {
    use std::io::{BufRead, BufReader, Read, Write};
    let dir = test_dir("osc7501-blocked-kind");
    let hook_log = dir.join("hooks.log");
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let relay = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let (tx, rx) = crossbeam_channel::unbounded::<String>();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut len = 0usize;
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) <= 2 {
                    break;
                }
                if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    len = v.trim().parse().unwrap_or(0);
                }
            }
            let mut body = vec![0u8; len];
            let _ = reader.read_exact(&mut body);
            let _ = stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
            let _ = tx.send(String::from_utf8_lossy(&body).into_owned());
        }
    });

    let mut cfg = Config::default();
    cfg.push.relay = relay.clone();
    cfg.on.push(EventHook {
        event: HookEvent::Agent(NoticeState::Blocked).name().into(),
        exec: vec![
            "sh".into(),
            "-c".into(),
            format!("echo blocked >> {}", hook_log.display()),
        ],
        min_secs: 0,
    });
    cfg.on.push(EventHook {
        event: HookEvent::Agent(NoticeState::Waiting).name().into(),
        exec: vec![
            "sh".into(),
            "-c".into(),
            format!("echo waiting >> {}", hook_log.display()),
        ],
        min_secs: 0,
    });
    let daemon = Daemon::new(
        cfg,
        dir.join("s.sock"),
        dir.join("state"),
        Arc::new(AtomicBool::new(false)),
    );
    daemon
        .push
        .register(crate::push::Device {
            device: "d1".into(),
            relay,
            secret: "s".repeat(32),
            host: "studio".into(),
            name: "iPhone".into(),
            ..Default::default()
        })
        .unwrap();

    let pane = daemon
        .create_pane(
            CreatePane {
                command: Some(vec!["cat".into()]),
                ..Default::default()
            },
            None,
        )
        .unwrap();

    let rec = |kind: Option<thurm_proto::BlockedKind>, msg: &str| thurm_proto::ProgramRecord {
        id: "deploy".into(),
        state: thurm_proto::ProgramState::Blocked,
        kind,
        progress: Some(50),
        app: Some("terraform".into()),
        title: Some("Prod".into()),
        message: Some(msg.into()),
        seen: false,
    };

    let wait_hook_log = |expected: &[&str]| {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let logged = std::fs::read_to_string(&hook_log).unwrap_or_default();
            if logged.lines().collect::<Vec<_>>() == expected {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "unexpected hook log (expected {expected:?}): {logged:?}"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    };

    // 1. Question -> Waiting (NoticeKind::NeedsInput, hook agent_waiting).
    let events = {
        let p = daemon.pane(pane).unwrap();
        let mut st = p.state.lock();
        daemon.sync_programs(
            pane,
            &mut st,
            vec![rec(Some(thurm_proto::BlockedKind::Question), "Proceed?")],
        )
    };
    assert_eq!(events.len(), 1);
    assert_eq!(
        events[0].push_kind,
        Some(crate::push::NoticeKind::NeedsInput)
    );
    assert!(matches!(
        &events[0].event,
        Event::NotifyPrompt {
            body,
            permission: None,
            request: None,
            ..
        } if body == "Prod: Proceed?"
    ));
    for ev in events {
        daemon.broadcast_outgoing(ev, true);
    }
    let raw = rx
        .recv_timeout(Duration::from_secs(10))
        .expect("waiting push");
    let json: serde_json::Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(json["body"], "is waiting for input");
    assert!(json["permission"].is_null(), "PUSH-1 violated: {raw}");
    wait_hook_log(&["waiting"]);

    // 2. Question -> Permission with identical message/title/app still notifies and promotes to Blocked.
    let events = {
        let p = daemon.pane(pane).unwrap();
        let mut st = p.state.lock();
        daemon.sync_programs(
            pane,
            &mut st,
            vec![rec(Some(thurm_proto::BlockedKind::Permission), "Proceed?")],
        )
    };
    assert_eq!(events.len(), 1);
    assert_eq!(
        events[0].push_kind,
        Some(crate::push::NoticeKind::Permission)
    );
    assert!(matches!(
        &events[0].event,
        Event::NotifyPrompt {
            permission: None,
            request: None,
            ..
        }
    ));
    wait_hook_log(&["waiting", "blocked"]);

    // 3. On a fresh pane (outside the 30s push quiet window), BlockedKind::Permission pushes
    //    `NoticeKind::Permission` copy ("asks for permission") with `permission: null` (PUSH-1).
    let pane2 = daemon
        .create_pane(
            CreatePane {
                command: Some(vec!["cat".into()]),
                ..Default::default()
            },
            None,
        )
        .unwrap();
    let events2 = {
        let p = daemon.pane(pane2).unwrap();
        let mut st = p.state.lock();
        daemon.sync_programs(
            pane2,
            &mut st,
            vec![rec(Some(thurm_proto::BlockedKind::Permission), "Approve?")],
        )
    };
    assert_eq!(events2.len(), 1);
    assert_eq!(
        events2[0].push_kind,
        Some(crate::push::NoticeKind::Permission)
    );
    for ev in events2 {
        daemon.broadcast_outgoing(ev, true);
    }
    let raw = rx
        .recv_timeout(Duration::from_secs(10))
        .expect("permission push");
    let json: serde_json::Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(json["body"], "asks for permission");
    assert!(json["permission"].is_null(), "PUSH-1 violated: {raw}");

    wait_hook_log(&["waiting", "blocked", "blocked"]);

    daemon.close_pane(pane);
    daemon.close_pane(pane2);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn input_request_writes_without_pane_state_lock_and_flushes_meta() {
    let dir = std::env::temp_dir().join(format!("thurm-input-decouple-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let daemon = Daemon::new(
        Config::default(),
        dir.join("s.sock"),
        dir.join("state"),
        Arc::new(AtomicBool::new(false)),
    );
    let (client, rx) = daemon.add_client();
    let pane = daemon
        .dispatch(
            &client,
            Request::CreatePane(CreatePane {
                command: Some(vec![
                    "sh".into(),
                    "-c".into(),
                    "stty -echo; read line; echo \"got:$line\"; sleep 1".into(),
                ]),
                ..Default::default()
            }),
        )
        .unwrap();
    let Response::PaneCreated { pane } = pane else {
        panic!("unexpected response");
    };
    daemon
        .dispatch(&client, Request::Subscribe { pane })
        .unwrap();
    let p = daemon.pane(pane).unwrap();

    // Wait briefly for `stty -echo` to settle, then hold `pane.state.lock()` while sending Input.
    std::thread::sleep(Duration::from_millis(80));
    let guard = p.state.lock();
    let started = Instant::now();
    daemon
        .dispatch(
            &client,
            Request::Input {
                pane,
                data: b"fast-input\n".to_vec(),
            },
        )
        .unwrap();
    assert!(
        started.elapsed() < Duration::from_millis(100),
        "Request::Input blocked on pane.state.lock(): {:?}",
        started.elapsed()
    );
    assert!(p.typed_flag.load(Ordering::Acquire));
    assert!(p.pending_meta.lock().is_some());
    drop(guard);

    // Wait for `parse_output` / `request_pool` to flush `pending_meta` and read echoed output.
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut saw_output = false;
    while Instant::now() < deadline {
        while let Ok(msg) = rx.try_recv() {
            if let ServerMessage::Event(Event::Output { pane: ev_p, data }) = msg
                && ev_p == pane
                && String::from_utf8_lossy(&data).contains("got:fast-input")
            {
                saw_output = true;
            }
        }
        if saw_output && p.pending_meta.lock().is_none() && p.state.lock().typed {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(saw_output, "input did not reach PTY while state was locked");
    assert!(p.state.lock().typed, "pending_meta was not flushed");
    daemon.close_pane(pane);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn read_ahead_hysteresis_and_buffer_reuse_with_quiesce_readers() {
    // Part 1: Deterministic ReadAhead hysteresis tests via the production helper methods
    // (no concurrent reader/parser threads).
    let pipe = ReadAhead::default();
    assert!(!pipe.should_park_for_len(READ_AHEAD - 1));
    assert!(pipe.should_park_for_len(READ_AHEAD));

    {
        let mut st = pipe.state.lock();
        st.parked = true;
        pipe.parked.store(true, Ordering::Release);
        st.data = vec![b'a'; 1024];
    }
    pipe.in_flight.store(READ_AHEAD_LOW, Ordering::Release);
    // Total queued + in_flight = 1024 + READ_AHEAD_LOW > READ_AHEAD_LOW: stays parked.
    let rem = pipe.finish_slice(512);
    assert_eq!(rem, READ_AHEAD_LOW - 512);
    assert!(pipe.parked.load(Ordering::Acquire));

    // Remaining 512 bytes brings st.data.len() + rem == READ_AHEAD_LOW: unparks.
    let rem = pipe.finish_slice(512);
    assert_eq!(rem, READ_AHEAD_LOW - 1024);
    assert!(!pipe.parked.load(Ordering::Acquire));
    assert!(!pipe.state.lock().parked);

    // Part 2: Exercise real `Daemon::parse_output` on an installed pane with `read = false`
    // (no background reader/parser threads racing on `in_flight` / `parked`).
    let dir = std::env::temp_dir().join(format!("thurm-read-ahead-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let daemon = Daemon::new(
        Config::default(),
        dir.join("s.sock"),
        dir.join("state"),
        Arc::new(AtomicBool::new(false)),
    );

    let mut fds = [0; 2];
    assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
    let pty = crate::pty::Pty::adopt(fds[0], 0, Some(None), None).expect("adopt pipe fd");
    unsafe { libc::close(fds[1]) };
    let pane_id = 9001;
    daemon
        .install_pane(
            InstallPane {
                term: Terminal::new(PaneSize::default(), EngineConfig::default()),
                pty,
                info: PaneInfo {
                    id: pane_id,
                    alive: false,
                    ..Default::default()
                },
                uid: Some(panes::generate_pane_uid().unwrap()),
                pending_uid: None,
                command: None,
                direct_launcher: false,
                direct_launcher_agent: None,
                direct_launcher_full_access: false,
                shell: None,
                hold: false,
                osc_cwd: None,
                shell_integration_seen: false,
                carry: Vec::new(),
                forwarded_carry: Vec::new(),
                programs_pgrp: None,
                program_root_pgrp: None,
                resume: crate::program_resume::ProgramResumeState::default(),
                pending_input: None,
                pending_waits: 0,
                typed: false,
            },
            false,
        )
        .expect("install_pane");
    let p = daemon.pane(pane_id).unwrap();

    // Prime parked + in_flight so the first chunk keeps total > READ_AHEAD_LOW and the
    // second chunk drops it <= READ_AHEAD_LOW through real `parse_output`.
    {
        let mut st = p.pipe.state.lock();
        st.parked = true;
        p.pipe.parked.store(true, Ordering::Release);
    }
    p.pipe
        .in_flight
        .store(READ_AHEAD_LOW + 2048, Ordering::Release);
    daemon.parse_output(&p, &[b'x'; 1024], None);
    assert!(
        p.pipe.parked.load(Ordering::Acquire),
        "parse_output must stay parked while remaining > READ_AHEAD_LOW"
    );
    daemon.parse_output(&p, &[b'y'; 1024], None);
    assert!(
        !p.pipe.parked.load(Ordering::Acquire),
        "parse_output must unpark once remaining <= READ_AHEAD_LOW"
    );
    daemon.close_pane(pane_id);

    // Part 3: Live burst pane confirms `quiesce_readers` finishes promptly during burst coalescing.
    let (client, _rx) = daemon.add_client();
    let pane = daemon
        .dispatch(
            &client,
            Request::CreatePane(CreatePane {
                command: Some(vec![
                    "sh".into(),
                    "-c".into(),
                    "i=0; while [ $i -lt 5000 ]; do echo \"line-$i-0123456789abcdef\"; i=$((i+1)); done; sleep 2".into(),
                ]),
                ..Default::default()
            }),
        )
        .unwrap();
    let Response::PaneCreated { pane } = pane else {
        panic!("unexpected response");
    };
    std::thread::sleep(Duration::from_millis(50));
    assert!(
        daemon.quiesce_readers(Duration::from_millis(500), Duration::from_secs(2)),
        "quiesce_readers stalled during burst coalescing"
    );
    daemon.resume_readers();
    daemon.close_pane(pane);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn pane_try_write_falls_back_to_outbox_without_blocking() {
    use std::os::fd::FromRawFd;

    let make_pane = |pty_nonblocking: bool| -> (Arc<Pane>, File, File) {
        let mut pty_fds = [0; 2];
        assert_eq!(unsafe { libc::pipe(pty_fds.as_mut_ptr()) }, 0);
        let pty = crate::pty::Pty::adopt(pty_fds[0], 0, Some(None), None).expect("adopt");
        unsafe { libc::close(pty_fds[1]) };

        let mut pipe_fds = [0; 2];
        assert_eq!(unsafe { libc::pipe(pipe_fds.as_mut_ptr()) }, 0);
        let read_end = unsafe { File::from_raw_fd(pipe_fds[0]) };
        let write_end = unsafe { File::from_raw_fd(pipe_fds[1]) };
        let pty_writer = write_end.try_clone().expect("clone writer");
        if pty_nonblocking {
            crate::pty::set_nonblocking(&pty_writer).expect("set_nonblocking");
        }
        let attachment_owner = Arc::new(AtomicU64::new(0));
        let size_owner = Arc::new(AtomicU64::new(0));
        let suspended_flag = Arc::new(AtomicBool::new(false));
        let pane = Arc::new(Pane {
            id: 9100,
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
            pty_nonblocking,
            pty_outbox: Arc::new(PtyOutbox::default()),
            attachment_owner: attachment_owner.clone(),
            size_owner: size_owner.clone(),
            typed_flag: AtomicBool::new(false),
            suspended_flag: suspended_flag.clone(),
            pending_meta: Mutex::new(None),
            meta_flush_queued: AtomicBool::new(false),
            pipe: Arc::new(ReadAhead::default()),
            clip_spool: Mutex::new(clip::ClipboardSpool::new(Arc::default())),
            state: Mutex::new(PaneState {
                term: Terminal::new(PaneSize::default(), EngineConfig::default()),
                pty,
                info: PaneInfo::default(),
                uid: Some(panes::generate_pane_uid().unwrap()),
                pending_uid: None,
                shell_title: None,
                last_broadcast_shell_title: None,
                command: None,
                direct_launcher: false,
                direct_launcher_agent: None,
                direct_launcher_full_access: false,
                shell: None,
                pending_osc52_read: None,
                hold: false,
                closed: false,
                quarantined: false,
                restoring: false,
                quarantine_gen: 0,
                subscribers: HashMap::new(),
                next_attach_gen: 0,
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
                agent: AgentTracker::default(),
                osc_cwd: None,
                command_started: None,
                command_line: None,
                last_lens_block_id: None,
                carry: Vec::new(),
                forwarded_carry: Vec::new(),
                pending_input: None,
                pending_waits: 0,
                typed: false,
                shell_integration_seen: false,
                git_probe: None,
                git_pending: false,
                osc_progress: None,
                program_alerts: Vec::new(),
                program_name: None,
                program_command: None,
                command_check: None,
                programs_pgrp: None,
                output_pgrp: None,
                resume: crate::program_resume::ProgramResumeState::default(),
                compress_activity: 0,
                compress_done: false,
                ring: OutputRing::new(),
                replay: crate::replay::ReplayRing::new(PaneSize::default()),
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
        (pane, read_end, write_end)
    };

    // (1) When `pty_nonblocking == false`, `try_write` must NEVER perform a direct blocking
    // `write()` — even when the pipe buffer is completely full, it enqueues into `pty_outbox`
    // immediately without blocking.
    {
        let (pane, _read_end, write_end) = make_pane(false);
        // Fill the pipe via a temporary non-blocking clone, then leave `pane.pty_writer` blocking.
        {
            let nb = write_end.try_clone().expect("clone");
            crate::pty::set_nonblocking(&nb).expect("nb");
            let buf = [b'z'; 4096];
            loop {
                use std::io::Write;
                match (&nb).write(&buf) {
                    Ok(0) => break,
                    Ok(_) => continue,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(e) => panic!("unexpected fill error: {e}"),
                }
            }
        }
        // Clear O_NONBLOCK so a direct write on `pane.pty_writer` would block.
        unsafe {
            let fd = std::os::fd::AsRawFd::as_raw_fd(&write_end);
            let flags = libc::fcntl(fd, libc::F_GETFL);
            assert!(flags >= 0);
            assert_eq!(libc::fcntl(fd, libc::F_SETFL, flags & !libc::O_NONBLOCK), 0);
        }
        let started = Instant::now();
        assert!(pane.try_write(b"queued-payload".to_vec()));
        assert!(
            started.elapsed() < Duration::from_millis(50),
            "try_write blocked on blocking fd"
        );
        let ob = pane.pty_outbox.mu.lock();
        assert_eq!(ob.queue.len(), 1);
        assert_eq!(ob.queue[0], (b"queued-payload".to_vec(), 0));
    }

    // (2) When `pty_nonblocking == true` and the pipe buffer is full (`WouldBlock`), `try_write`
    // writes what fits without blocking and pushes the remaining slice to `pty_outbox`.
    {
        let (pane, _read_end, write_end) = make_pane(true);
        let buf = [b'a'; 4096];
        loop {
            use std::io::Write;
            match (&write_end).write(&buf) {
                Ok(0) => break,
                Ok(_) => continue,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(e) => panic!("unexpected fill error: {e}"),
            }
        }
        let started = Instant::now();
        assert!(pane.try_write(b"would-block-payload".to_vec()));
        assert!(started.elapsed() < Duration::from_millis(50));
        let ob = pane.pty_outbox.mu.lock();
        assert_eq!(ob.queue.len(), 1);
        assert_eq!(ob.queue[0].0, b"would-block-payload".to_vec());
        assert!(!ob.writer_busy);
    }
}

#[test]
fn pending_meta_ordering_against_active_size_slow_path() {
    let dir = std::env::temp_dir().join(format!("thurm-pending-meta-order-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let daemon = Daemon::new(
        Config::default(),
        dir.join("s.sock"),
        dir.join("state"),
        Arc::new(AtomicBool::new(false)),
    );
    let (client_a, _rxa) = daemon.add_client();
    let (client_b, _rxb) = daemon.add_client();
    let (client_cli, _rxc) = daemon.add_client();

    for (c, name) in [(&client_a, "desktop-a"), (&client_b, "mobile-b")] {
        let _ = daemon
            .dispatch(
                c,
                Request::Hello {
                    client: name.into(),
                    version: PROTOCOL_VERSION,
                    ui: true,
                    capabilities: vec![
                        thurm_proto::CAP_ACTIVE_SIZE.into(),
                        thurm_proto::CAP_PANE_OWNER.into(),
                    ],
                },
            )
            .unwrap();
    }
    let _ = daemon
        .dispatch(
            &client_cli,
            Request::Hello {
                client: "cli".into(),
                version: PROTOCOL_VERSION,
                ui: false,
                capabilities: vec![],
            },
        )
        .unwrap();

    let Response::PaneCreated { pane } = daemon
        .dispatch(
            &client_a,
            Request::CreatePane(CreatePane {
                command: Some(vec!["sh".into(), "-c".into(), "cat >/dev/null".into()]),
                ..Default::default()
            }),
        )
        .unwrap()
    else {
        panic!("unexpected response");
    };
    daemon
        .dispatch(&client_a, Request::Subscribe { pane })
        .unwrap();
    daemon
        .dispatch(&client_b, Request::Subscribe { pane })
        .unwrap();

    let size_a = PaneSize {
        cols: 120,
        rows: 40,
        cell_width: 8,
        cell_height: 16,
    };
    let size_b = PaneSize {
        cols: 60,
        rows: 20,
        cell_width: 8,
        cell_height: 16,
    };
    daemon
        .dispatch(&client_a, Request::Resize { pane, size: size_a })
        .unwrap();
    daemon
        .dispatch(&client_b, Request::Resize { pane, size: size_b })
        .unwrap();

    let p = daemon.pane(pane).unwrap();
    assert_eq!(p.size_owner.load(Ordering::Acquire), client_b.id);

    // 1) `client_a` (not current size_owner) sends Request::Input -> slow path sets
    // `size_owner = Some(client_a)` and resizes back to `size_a`.
    daemon
        .dispatch(
            &client_a,
            Request::Input {
                pane,
                data: b"from-a".to_vec(),
            },
        )
        .unwrap();
    assert_eq!(p.size_owner.load(Ordering::Acquire), client_a.id);
    assert_eq!(p.state.lock().info.size, size_a);
    let used_a_before = p.state.lock().wanted[&client_a.id].used;

    // 2) Simulate an unflushed fast-path `Input` from `client_a` followed by a non-active-size
    // CLI `Input` (which must preserve `client_a`'s `active_size` owner metadata), then an
    // interleaved `active_size` slow-path `Resize` from `client_b`.
    // Slow-path `Resize` must flush `client_a`'s pending_meta BEFORE applying `client_b`'s
    // resize so `client_a`'s older input cannot steal ownership back from `client_b`.
    p.merge_pending_meta(PendingInputMeta::from_bytes(client_a.id, true, b"a1"));
    p.merge_pending_meta(PendingInputMeta::from_bytes(client_cli.id, false, b"cli"));
    daemon
        .dispatch(&client_b, Request::Resize { pane, size: size_b })
        .unwrap();
    {
        let st = p.state.lock();
        assert!(p.pending_meta.lock().is_none());
        assert_eq!(st.size_owner, Some(client_b.id));
        assert_eq!(st.info.size, size_b);
        assert!(st.typed);
        assert!(
            st.wanted[&client_a.id].used > used_a_before,
            "client_a's pending_meta must flush before client_b's resize"
        );
        assert!(
            st.wanted[&client_b.id].used > st.wanted[&client_a.id].used,
            "client_b's later resize must remain newer than client_a's earlier input"
        );
    }

    // 3) While `pane.state` is locked, `client_b` (now `size_owner`) sends fast-path
    // `Request::Input`, and then `client_a` sends slow-path `Request::Input` after the lock
    // drops: `client_a`'s slow path flushes `client_b`'s `pending_meta` first and then
    // switches `size_owner` and PTY size to `client_a`.
    let used_b_before = p.state.lock().wanted[&client_b.id].used;
    {
        let _guard = p.state.lock();
        daemon
            .dispatch(
                &client_b,
                Request::Input {
                    pane,
                    data: b"fast-b".to_vec(),
                },
            )
            .unwrap();
        assert!(p.pending_meta.lock().is_some());
    }
    daemon
        .dispatch(
            &client_a,
            Request::Input {
                pane,
                data: b"slow-a".to_vec(),
            },
        )
        .unwrap();
    {
        let st = p.state.lock();
        assert!(p.pending_meta.lock().is_none());
        assert_eq!(st.size_owner, Some(client_a.id));
        assert_eq!(st.info.size, size_a);
        assert!(st.wanted[&client_b.id].used > used_b_before);
        assert!(st.wanted[&client_a.id].used > st.wanted[&client_b.id].used);
    }

    daemon.close_pane(pane);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn pending_meta_flushes_before_agent_hook_and_report() {
    let dir = test_dir("pending-meta-agent-flush");
    let daemon = Daemon::new(
        Config::default(),
        dir.join("s.sock"),
        dir.join("state"),
        Arc::new(AtomicBool::new(false)),
    );
    let (client, _rx) = daemon.add_client();
    let pid_file = dir.join("child.pid");
    let pid_tmp = dir.join("child.pid.tmp");
    let script = format!(
        "sh -c 'printf \"%s\" \"$$\" > \"$1\" && mv \"$1\" \"$2\" && exec /bin/sleep 60' _ {} {}",
        crate::shell::shell_quote(&pid_tmp.display().to_string()),
        crate::shell::shell_quote(&pid_file.display().to_string()),
    );
    let pane = daemon
        .create_pane(
            CreatePane {
                command: Some(vec!["sh".into(), "-c".into(), script]),
                ..Default::default()
            },
            None,
        )
        .unwrap();
    let p = daemon.pane(pane).unwrap();
    let sh_pid = p.state.lock().info.pid.unwrap();

    let deadline = Instant::now() + Duration::from_secs(5);
    let child_pid: u32 = loop {
        if let Ok(text) = std::fs::read_to_string(&pid_file)
            && let Ok(pid) = text.trim().parse::<u32>()
            && procinfo::process_info(pid).is_some_and(|proc| proc.name == "sleep")
        {
            break pid;
        }
        assert!(Instant::now() < deadline, "sleep child did not exec");
        std::thread::sleep(Duration::from_millis(10));
    };

    // 1) Delayed fast-path input meta (submits + answers) must flush BEFORE AgentHook so it does
    //    not retroactively flip the hook's NeedsInput status to Working.
    p.merge_pending_meta(PendingInputMeta::from_bytes(client.id, false, b"yes\r"));
    daemon
        .dispatch(
            &client,
            Request::AgentHook {
                pane,
                agent: "claude".into(),
                event: "notification".into(),
                session_id: Some("sess-flush".into()),
                message: Some("approve?".into()),
                transcript_path: None,
                pgrp: Some(sh_pid),
            },
        )
        .unwrap();
    {
        let st = p.state.lock();
        assert!(
            p.pending_meta.lock().is_none(),
            "pending_meta was not flushed before AgentHook"
        );
        assert!(st.typed, "typed flag from pending_meta must be applied");
        assert_eq!(
            st.info.agent.as_ref().map(|a| a.status),
            Some(AgentStatus::NeedsInput),
            "hook NeedsInput status must not be clobbered by stale pending_meta"
        );
    }

    // 2) Delayed fast-path input meta must also flush BEFORE AgentReport(NeedsInput) so the
    //    earlier answer does not flip the newly reported NeedsInput back to Working.
    p.merge_pending_meta(PendingInputMeta::from_bytes(client.id, false, b"answer\r"));
    daemon
        .dispatch(
            &client,
            Request::AgentReport {
                pane,
                report: thurm_proto::AgentReport {
                    agent: "codex".into(),
                    owner_pid: child_pid,
                    instance: "inst-flush".into(),
                    sequence: 1,
                    status: AgentStatus::NeedsInput,
                    session_id: None,
                    message: Some("confirm?".into()),
                    resume_argv: None,
                },
            },
        )
        .unwrap();
    {
        let st = p.state.lock();
        assert!(
            p.pending_meta.lock().is_none(),
            "pending_meta was not flushed before AgentReport"
        );
        assert_eq!(
            st.info.agent.as_ref().map(|a| a.status),
            Some(AgentStatus::NeedsInput),
            "report NeedsInput status must not be clobbered by stale pending_meta"
        );
    }

    daemon.close_pane(pane);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn priority_lanes_deliver_high_and_focused_output_ahead_of_bulk_attach() {
    let dir = test_dir("prio-lanes");
    let daemon = Daemon::new(
        Config::default(),
        dir.join("s.sock"),
        dir.join("state"),
        Arc::new(AtomicBool::new(false)),
    );
    let (client, rx) = daemon.add_client();
    // Pane 1 is focused (Normal); pane 2 is unfocused/hidden (Bulk).
    client.set_focus(1, true);

    client.send(ServerMessage::Event(Event::Attach {
        pane: 2,
        size: PaneSize::default(),
        state: vec![b'w'; 128 * 1024],
    }));
    client.send(ServerMessage::Event(Event::Output {
        pane: 1,
        data: b"focused-output".to_vec(),
    }));
    client.send(ServerMessage::Response {
        id: 42,
        result: Ok(Response::Ok),
    });

    let first = rx.recv().unwrap();
    let second = rx.recv().unwrap();
    let third = rx.recv().unwrap();
    assert!(matches!(
        first,
        ServerMessage::Response {
            id: 42,
            result: Ok(Response::Ok)
        }
    ));
    assert!(matches!(
        second,
        ServerMessage::Event(Event::Output { pane: 1, .. })
    ));
    assert!(matches!(
        third,
        ServerMessage::Event(Event::Attach { pane: 2, .. })
    ));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn resize_for_propagates_pty_resize_error_on_live_pane_without_desyncing_state() {
    use std::os::fd::FromRawFd;

    let dir = test_dir("resize-live-error");
    let daemon = Daemon::new(
        Config::default(),
        dir.join("s.sock"),
        dir.join("state"),
        Arc::new(AtomicBool::new(false)),
    );
    let (client, _rx) = daemon.add_client();

    let mut pty_fds = [0; 2];
    assert_eq!(unsafe { libc::pipe(pty_fds.as_mut_ptr()) }, 0);
    // Adopt pipe fd (not a TTY, so TIOCSWINSZ fails with ENOTTY) as a live pane.
    let pty = crate::pty::Pty::adopt(pty_fds[0], 0, None, None).expect("adopt");
    let pty_writer = unsafe { std::fs::File::from_raw_fd(pty_fds[1]) };

    let initial_size = PaneSize::default();
    let pane_id = 9101;
    let attachment_owner = Arc::new(AtomicU64::new(0));
    let size_owner = Arc::new(AtomicU64::new(0));
    let suspended_flag = Arc::new(AtomicBool::new(false));
    let info = PaneInfo {
        id: pane_id,
        alive: true,
        size: initial_size,
        ..Default::default()
    };
    let pane = Arc::new(Pane {
        id: pane_id,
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
        pty_nonblocking: false,
        pty_outbox: Arc::new(PtyOutbox::default()),
        attachment_owner: attachment_owner.clone(),
        size_owner: size_owner.clone(),
        typed_flag: AtomicBool::new(false),
        suspended_flag: suspended_flag.clone(),
        pending_meta: Mutex::new(None),
        meta_flush_queued: AtomicBool::new(false),
        pipe: Arc::new(ReadAhead::default()),
        clip_spool: Mutex::new(clip::ClipboardSpool::new(Arc::default())),
        state: Mutex::new(PaneState {
            term: Terminal::new(initial_size, EngineConfig::default()),
            pty,
            info,
            uid: Some(panes::generate_pane_uid().unwrap()),
            pending_uid: None,
            shell_title: None,
            last_broadcast_shell_title: None,
            command: None,
            direct_launcher: false,
            direct_launcher_agent: None,
            direct_launcher_full_access: false,
            shell: None,
            pending_osc52_read: None,
            hold: false,
            closed: false,
            quarantined: false,
            restoring: false,
            quarantine_gen: 0,
            subscribers: HashMap::new(),
            next_attach_gen: 0,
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
            agent: AgentTracker::default(),
            osc_cwd: None,
            command_started: None,
            command_line: None,
            last_lens_block_id: None,
            carry: Vec::new(),
            forwarded_carry: Vec::new(),
            pending_input: None,
            pending_waits: 0,
            typed: false,
            shell_integration_seen: false,
            git_probe: None,
            git_pending: false,
            osc_progress: None,
            program_alerts: Vec::new(),
            program_name: None,
            program_command: None,
            command_check: None,
            programs_pgrp: None,
            output_pgrp: None,
            resume: crate::program_resume::ProgramResumeState::default(),
            compress_activity: 0,
            compress_done: false,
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
    daemon.panes.lock().insert(pane_id, pane.clone());

    let target_size = PaneSize {
        cols: 120,
        rows: 40,
        cell_width: 8,
        cell_height: 16,
    };
    let err = daemon
        .dispatch(
            &client,
            Request::Resize {
                pane: pane_id,
                size: target_size,
            },
        )
        .expect_err("Request::Resize must fail when pty.resize fails on a live pane");
    assert!(
        err.contains("resize to 120x40"),
        "unexpected resize error: {err}"
    );
    let st = pane.state.lock();
    assert_eq!(st.info.size, initial_size);
    assert_eq!(st.term.size(), initial_size);
    drop(st);

    daemon.panes.lock().remove(&pane_id);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn agy_subagent_hooks_do_not_clobber_root_session_while_root_switches_do() {
    use std::os::unix::io::AsRawFd;

    let dir = test_dir("agy-subagent-dispatch");
    let app_dir = dir.join("agy-data");
    let presence = app_dir.join("presence");
    let annotations = app_dir.join("annotations");
    std::fs::create_dir_all(&presence).unwrap();
    std::fs::create_dir_all(&annotations).unwrap();

    let lock_root = |conv_id: &str| {
        let f = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(presence.join(format!("{conv_id}.lock")))
            .unwrap();
        assert_eq!(
            unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
            0
        );
        f
    };
    let make_transcript = |conv_id: &str, body: &str| {
        let path = app_dir
            .join("brain")
            .join(conv_id)
            .join(".system_generated/logs/transcript.jsonl");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, body).unwrap();
        path
    };

    let daemon = Daemon::new(
        Config::default(),
        dir.join("s.sock"),
        dir.join("state"),
        Arc::new(AtomicBool::new(false)),
    );
    let (client, _rx) = daemon.add_client();

    // Missing pane still reports an error before/without clobbering anything.
    let missing_err = daemon
        .dispatch(
            &client,
            Request::AgentHook {
                pane: 999_999,
                agent: "agy".into(),
                event: "session-start".into(),
                session_id: Some("sub-missing".into()),
                message: None,
                transcript_path: Some(
                    make_transcript("sub-missing", "{\"type\":\"SYSTEM_SDK\"}\n")
                        .display()
                        .to_string(),
                ),
                pgrp: None,
            },
        )
        .unwrap_err();
    assert!(missing_err.contains("no such pane"), "{missing_err}");

    let (pane, fg) = {
        let pane = daemon
            .create_pane(
                CreatePane {
                    command: Some(vec!["/bin/cat".into()]),
                    ..Default::default()
                },
                None,
            )
            .unwrap();
        let p = daemon.pane(pane).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        let fg = loop {
            if let Some(fg) = p.state.lock().pty.foreground_pgrp()
                && procinfo::process_info(fg).is_some_and(|info| !procinfo::is_shell(&info.name))
            {
                break fg;
            }
            assert!(Instant::now() < deadline, "cat foreground process missing");
            std::thread::sleep(Duration::from_millis(5));
        };
        (pane, fg)
    };

    // 1. Root conversation starts with LOCK_EX + annotation title.
    let root_lock = lock_root("root-conv");
    let root_tx = make_transcript("root-conv", "{\"type\":\"USER_INPUT\",\"text\":\"hi\"}\n");
    let root_pbtxt = annotations.join("root-conv.pbtxt");
    std::fs::write(&root_pbtxt, "title: \"Root Session Title\"\n").unwrap();

    daemon
        .dispatch(
            &client,
            Request::AgentHook {
                pane,
                agent: "agy".into(),
                event: "session-start".into(),
                session_id: Some("root-conv".into()),
                message: Some("hi".into()),
                transcript_path: Some(root_tx.display().to_string()),
                pgrp: Some(fg),
            },
        )
        .unwrap();
    daemon
        .dispatch(
            &client,
            Request::AgentHook {
                pane,
                agent: "agy".into(),
                event: "prompt-submit".into(),
                session_id: Some("root-conv".into()),
                message: Some("Fix login".into()),
                transcript_path: Some(root_tx.display().to_string()),
                pgrp: Some(fg),
            },
        )
        .unwrap();
    daemon
        .dispatch(
            &client,
            Request::AgentHook {
                pane,
                agent: "agy".into(),
                event: "stop".into(),
                session_id: Some("root-conv".into()),
                message: None,
                transcript_path: Some(root_tx.display().to_string()),
                pgrp: Some(fg),
            },
        )
        .unwrap();

    {
        let p = daemon.pane(pane).unwrap();
        let st = p.state.lock();
        let agent = st.info.agent.as_ref().expect("root agent state");
        assert_eq!(agent.session_id.as_deref(), Some("root-conv"));
        assert_eq!(agent.topic.as_deref(), Some("Root Session Title"));
        assert_eq!(agent.turns, 1);
        assert_eq!(agent.status, AgentStatus::Done);
        let hint = st.agent.transcript_hint().unwrap();
        assert_eq!(
            hint.hook_path.as_deref(),
            Some(root_pbtxt.to_string_lossy().as_ref())
        );
        assert_eq!(hint.conversation_path.as_ref(), Some(&root_tx));
    }

    // 2. Nested subagent hooks (depth 1 and depth 2) must be suppressed off-lock without
    //    clobbering session_id, TitleReader, conversation_path, or turns.
    let sub1_tx = make_transcript("sub-1", "{\"type\":\"SYSTEM_SDK\"}\n");
    let sub2_tx = make_transcript("sub-2", "{\"type\":\"SYSTEM_SDK\"}\n");
    for (sid, ev, tx) in [
        ("sub-1", "session-start", &sub1_tx),
        ("sub-1", "prompt-submit", &sub1_tx),
        ("sub-2", "session-start", &sub2_tx),
        ("sub-2", "stop", &sub2_tx),
        ("sub-1", "stop", &sub1_tx),
    ] {
        daemon
            .dispatch(
                &client,
                Request::AgentHook {
                    pane,
                    agent: "agy".into(),
                    event: ev.into(),
                    session_id: Some(sid.into()),
                    message: None,
                    transcript_path: Some(tx.display().to_string()),
                    pgrp: Some(fg),
                },
            )
            .unwrap();
    }

    {
        let p = daemon.pane(pane).unwrap();
        let st = p.state.lock();
        let agent = st.info.agent.as_ref().expect("root agent preserved");
        assert_eq!(agent.session_id.as_deref(), Some("root-conv"));
        assert_eq!(agent.topic.as_deref(), Some("Root Session Title"));
        assert_eq!(agent.turns, 1);
        assert_eq!(agent.status, AgentStatus::Done);
        let hint = st.agent.transcript_hint().unwrap();
        assert_eq!(
            hint.hook_path.as_deref(),
            Some(root_pbtxt.to_string_lossy().as_ref())
        );
        assert_eq!(hint.conversation_path.as_ref(), Some(&root_tx));
    }

    // 3. Genuine `/new` or `/resume` switching to a new root conversation holding its own
    //    `LOCK_EX` updates session_id, TitleReader, and conversation_path cleanly.
    drop(root_lock);
    let _new_lock = lock_root("new-root-conv");
    let new_tx = make_transcript(
        "new-root-conv",
        "{\"type\":\"USER_INPUT\",\"text\":\"new\"}\n",
    );
    let new_pbtxt = annotations.join("new-root-conv.pbtxt");
    std::fs::write(&new_pbtxt, "title: \"Resumed Session Title\"\n").unwrap();

    daemon
        .dispatch(
            &client,
            Request::AgentHook {
                pane,
                agent: "agy".into(),
                event: "session-start".into(),
                session_id: Some("new-root-conv".into()),
                message: None,
                transcript_path: Some(new_tx.display().to_string()),
                pgrp: Some(fg),
            },
        )
        .unwrap();

    {
        let p = daemon.pane(pane).unwrap();
        let st = p.state.lock();
        let agent = st.info.agent.as_ref().expect("switched root agent");
        assert_eq!(agent.session_id.as_deref(), Some("new-root-conv"));
        assert_eq!(agent.topic.as_deref(), Some("Resumed Session Title"));
        let hint = st.agent.transcript_hint().unwrap();
        assert_eq!(
            hint.hook_path.as_deref(),
            Some(new_pbtxt.to_string_lossy().as_ref())
        );
        assert_eq!(hint.conversation_path.as_ref(), Some(&new_tx));
    }

    daemon.close_pane(pane);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn bulk_to_normal_promotion_preserves_per_pane_attach_before_output_order() {
    let dir = test_dir("bulk-normal-fifo");
    let daemon = Daemon::new(
        Config::default(),
        dir.join("s.sock"),
        dir.join("state"),
        Arc::new(AtomicBool::new(false)),
    );
    let (client, rx) = daemon.add_client();
    // Pane 1 is owned/visible (Normal) while pane 2 is not active yet (Bulk).
    client.add_owned(&[1]);

    client.send(ServerMessage::Event(Event::Attach {
        pane: 2,
        size: PaneSize::default(),
        state: b"initial-state".to_vec(),
    }));
    // Promote pane 2 to focused BEFORE any Bulk item is drained, then queue Output for pane 2.
    client.set_focus(2, true);
    client.send(ServerMessage::Event(Event::Output {
        pane: 2,
        data: b"delta-after-attach".to_vec(),
    }));
    // Also queue a focused Output for pane 1 (which has nothing in Bulk) — it can use Normal.
    client.send(ServerMessage::Event(Event::Output {
        pane: 1,
        data: b"pane1-normal".to_vec(),
    }));

    let m1 = rx.recv().unwrap();
    let m2 = rx.recv().unwrap();
    let m3 = rx.recv().unwrap();
    assert!(matches!(
        m1,
        ServerMessage::Event(Event::Output { pane: 1, .. })
    ));
    assert!(matches!(
        m2,
        ServerMessage::Event(Event::Attach { pane: 2, .. })
    ));
    assert!(matches!(
        m3,
        ServerMessage::Event(Event::Output { pane: 2, .. })
    ));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn non_output_queue_ceiling_evicts_slow_reader_and_reclaims_memory() {
    let dir = test_dir("non-output-ceiling");
    let daemon = Daemon::new(
        Config::default(),
        dir.join("s.sock"),
        dir.join("state"),
        Arc::new(AtomicBool::new(false)),
    );
    let (client, rx) = daemon.add_client();
    let (peer_a, mut peer_b) = std::os::unix::net::UnixStream::pair().unwrap();
    *client.socket.lock() = Some(peer_a);
    client.set_max_non_output_bytes(64 * 1024);

    let info = PaneInfo {
        title: "x".repeat(8 * 1024),
        ..Default::default()
    };
    for _ in 0..32 {
        client.send(ServerMessage::Event(Event::PaneInfo(info.clone())));
        if client.evicted.load(Ordering::Acquire) {
            break;
        }
    }
    assert!(client.evicted.load(Ordering::Acquire));
    assert_eq!(client.non_output_queued.load(Ordering::Relaxed), 0);
    assert_eq!(client.non_output_msgs.load(Ordering::Relaxed), 0);
    assert_eq!(client.queued.load(Ordering::Relaxed), 0);
    assert_eq!(client.unflushed.load(Ordering::Relaxed), 0);
    assert!(matches!(rx.try_recv(), Err(TryRecvError::Disconnected)));
    let mut byte = [0u8; 1];
    assert_eq!(std::io::Read::read(&mut peer_b, &mut byte).unwrap(), 0);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn pty_outbox_is_bounded() {
    let dir = test_dir("pty-outbox-bound");
    let daemon = Daemon::new(
        Config::default(),
        dir.join("s.sock"),
        dir.join("state"),
        Arc::new(AtomicBool::new(false)),
    );
    let (client, rx) = daemon.add_client();
    daemon.handle(
        &client,
        1,
        Request::CreatePane(CreatePane {
            command: Some(vec!["sh".into(), "-c".into(), "sleep 5".into()]),
            ..Default::default()
        }),
    );
    let Response::PaneCreated { pane } = recv_response(&rx, 1, Duration::from_secs(5)).unwrap()
    else {
        panic!("expected PaneCreated");
    };
    let p = daemon.pane(pane).unwrap();
    // Hold `writer_busy` so chunks enqueue in `PtyOutboxInner` up to `MAX_PTY_OUTBOX_BYTES`.
    p.pty_outbox.mu.lock().writer_busy = true;
    assert!(p.try_write(vec![b'a'; 8 * 1024 * 1024]));
    assert!(p.try_write(vec![b'b'; 8 * 1024 * 1024]));
    assert!(
        !p.try_write(vec![b'c'; 1024]),
        "excess write past MAX_PTY_OUTBOX_BYTES must be rejected"
    );
    assert!(p.pty_outbox.mu.lock().queued_bytes <= MAX_PTY_OUTBOX_BYTES);
    p.pty_outbox.close();
    p.pty_outbox.mu.lock().writer_busy = false;
    daemon.close_pane(pane);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn attach_state_snapshot_serializes_off_pane_state_lock_and_preserves_output_order() {
    let dir = test_dir("offlock-attach");
    let daemon = Daemon::new(
        Config::default(),
        dir.join("s.sock"),
        dir.join("state"),
        Arc::new(AtomicBool::new(false)),
    );
    let (client, rx) = daemon.add_client();
    let (other_client, other_rx) = daemon.add_client();
    daemon.handle(
        &client,
        1,
        Request::CreatePane(CreatePane {
            command: Some(vec!["sh".into(), "-c".into(), "sleep 5".into()]),
            ..Default::default()
        }),
    );
    let Response::PaneCreated { pane } = recv_response(&rx, 1, Duration::from_secs(5)).unwrap()
    else {
        panic!("expected PaneCreated");
    };
    let p = daemon.pane(pane).unwrap();

    // 1) Normal two-phase attach with concurrent `forward_output` while `pane.state` is unlocked.
    let pending = {
        let mut st = p.state.lock();
        st.term.advance(b"initial-prompt ");
        let direct_bytes = st.attach_state();
        let pending = st
            .prepare_attach(&p, vec![(client.clone(), false)])
            .expect("pending attach");
        assert_eq!(pending.snap.serialize(), direct_bytes);
        // Re-prepare so we still have `pending` to commit after dropping `st`.
        st.prepare_attach(&p, vec![(client.clone(), false)])
            .expect("pending attach 2")
    };
    // Simulate concurrent output arriving BEFORE Step 3 commits.
    {
        let mut st = p.state.lock();
        let _ = daemon.forward_output(&p, &mut st, b"concurrent-chunk".to_vec());
    }
    pending.commit();
    let m1 = rx.recv_timeout(Duration::from_secs(2)).unwrap();
    let m2 = rx.recv_timeout(Duration::from_secs(2)).unwrap();
    assert!(matches!(m1, ServerMessage::Event(Event::Attach { .. })));
    assert!(matches!(
        m2,
        ServerMessage::Event(Event::Output { data, .. }) if data == b"concurrent-chunk"
    ));

    // 2) Concurrent Resize during `Attaching` bumps subscriber to `Resync` and avoids stale Attach.
    let pending_resize = {
        let mut st = p.state.lock();
        st.prepare_attach(&p, vec![(other_client.clone(), false)])
            .expect("other pending")
    };
    {
        let mut st = p.state.lock();
        daemon.send_subscribers(
            &mut st,
            Event::Resized {
                pane,
                size: PaneSize {
                    cols: 100,
                    rows: 30,
                    cell_width: 8,
                    cell_height: 16,
                },
            },
        );
        assert!(matches!(
            st.subscribers.get(&other_client.id).unwrap().state,
            SubState::Resync
        ));
    }
    pending_resize.commit();
    assert!(other_rx.try_recv().is_err());

    // 3) Pending buffer overflow (> OUTPUT_BACKLOG_BYTES) transitions Attaching -> Resync.
    let pending_overflow = {
        let mut st = p.state.lock();
        st.prepare_attach(&p, vec![(other_client.clone(), false)])
            .expect("overflow pending")
    };
    {
        let mut st = p.state.lock();
        let _ = daemon.forward_output(&p, &mut st, vec![b'z'; OUTPUT_BACKLOG_BYTES + 1]);
        assert!(matches!(
            st.subscribers.get(&other_client.id).unwrap().state,
            SubState::Resync
        ));
    }
    pending_overflow.commit();
    assert!(other_rx.try_recv().is_err());

    daemon.close_pane(pane);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn send_lanes_do_not_starve_high_after_solo_pops_and_alternate_16_to_8() {
    let dir = test_dir("send-lanes-16-8");
    let daemon = Daemon::new(
        Config::default(),
        dir.join("s.sock"),
        dir.join("state"),
        Arc::new(AtomicBool::new(false)),
    );
    let (client, rx) = daemon.add_client();
    client.set_focus(1, true);

    // 20 solo High pops while Normal and Bulk are empty.
    for i in 1..=20u64 {
        client.send(ServerMessage::Response {
            id: i,
            result: Ok(Response::Ok),
        });
        assert!(matches!(
            rx.recv().unwrap(),
            ServerMessage::Response { id, .. } if id == i
        ));
    }

    // Queue Normal then High with Bulk empty: High must still preempt Normal.
    client.send(ServerMessage::Event(Event::Output {
        pane: 1,
        data: b"normal".to_vec(),
    }));
    client.send(ServerMessage::Response {
        id: 99,
        result: Ok(Response::Ok),
    });
    assert!(matches!(
        rx.recv().unwrap(),
        ServerMessage::Response { id: 99, .. }
    ));
    assert!(matches!(
        rx.recv().unwrap(),
        ServerMessage::Event(Event::Output { pane: 1, .. })
    ));

    // Saturated High + Normal with Bulk empty must alternate 16 High : 8 Normal.
    for i in 100..140u64 {
        client.send(ServerMessage::Event(Event::Output {
            pane: 1,
            data: b"out".to_vec(),
        }));
        client.send(ServerMessage::Response {
            id: i,
            result: Ok(Response::Ok),
        });
    }
    let mut is_high = Vec::with_capacity(80);
    for _ in 0..80 {
        is_high.push(matches!(rx.recv().unwrap(), ServerMessage::Response { .. }));
    }
    assert!(is_high[0..16].iter().all(|&h| h));
    assert!(is_high[16..24].iter().all(|&h| !h));
    assert!(is_high[24..40].iter().all(|&h| h));
    assert!(is_high[40..48].iter().all(|&h| !h));
    assert!(is_high[48..56].iter().all(|&h| h));
    assert!(is_high[56..80].iter().all(|&h| !h));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn pty_outbox_preserves_partial_write_on_concurrent_fill() {
    let dir = test_dir("pty-outbox-partial");
    let daemon = Daemon::new(
        Config::default(),
        dir.join("s.sock"),
        dir.join("state"),
        Arc::new(AtomicBool::new(false)),
    );
    let (client, rx) = daemon.add_client();
    daemon.handle(
        &client,
        1,
        Request::CreatePane(CreatePane {
            command: Some(vec![
                "sh".into(),
                "-c".into(),
                "stty raw && printf READY && sleep 5".into(),
            ]),
            ..Default::default()
        }),
    );
    let Response::PaneCreated { pane } = recv_response(&rx, 1, Duration::from_secs(5)).unwrap()
    else {
        panic!("expected PaneCreated");
    };
    let p = daemon.pane(pane).unwrap();
    let ready_deadline = Instant::now() + Duration::from_secs(5);
    while !p.state.lock().term.screen_text().contains("READY") {
        assert!(
            Instant::now() < ready_deadline,
            "pane did not finish `stty raw`"
        );
        std::thread::sleep(Duration::from_millis(10));
    }

    // Write 512 KiB without newlines so the PTY input buffer accepts `offset > 0` bytes and hits
    // WouldBlock; concurrently fill `ob.queue` to `MAX_PTY_OUTBOX_BYTES` before requeuing.
    let saw_partial = AtomicUsize::new(0);
    let mut verified_front = false;
    let ok = p.try_write_inner(
        vec![b'a'; 512 * 1024],
        |offset| {
            saw_partial.store(offset, Ordering::Relaxed);
            assert!(
                offset > 0 && offset < 512 * 1024,
                "expected partial write before WouldBlock, got {offset}"
            );
            assert!(p.try_write(vec![b'b'; MAX_PTY_OUTBOX_BYTES]));
            assert!(!p.try_write(vec![b'c'; 1024]));
        },
        |ob, offset| {
            assert_eq!(ob.queue.len(), 2);
            let (front_data, front_off) = ob.queue.front().unwrap();
            assert_eq!(front_data[0], b'a');
            assert_eq!(*front_off, offset);
            let (back_data, back_off) = ob.queue.back().unwrap();
            assert_eq!(back_data[0], b'b');
            assert_eq!(*back_off, 0);
            assert_eq!(
                ob.queued_bytes,
                MAX_PTY_OUTBOX_BYTES + (512 * 1024 - offset)
            );
            verified_front = true;
        },
    );
    assert!(
        ok && verified_front,
        "already-started partial PTY write (offset={}) must not be dropped",
        saw_partial.load(Ordering::Relaxed)
    );

    p.pty_outbox.close();
    daemon.close_pane(pane);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn reattach_during_subscribe_offlock_still_delivers_size_owner() {
    let dir = test_dir("reattach-size-owner");
    let daemon = Daemon::new(
        Config::default(),
        dir.join("s.sock"),
        dir.join("state"),
        Arc::new(AtomicBool::new(false)),
    );
    let (client, rx) = daemon.add_client();
    client.pane_owner.store(true, Ordering::Relaxed);
    daemon.handle(
        &client,
        1,
        Request::CreatePane(CreatePane {
            command: Some(vec!["sh".into(), "-c".into(), "sleep 5".into()]),
            ..Default::default()
        }),
    );
    let Response::PaneCreated { pane } = recv_response(&rx, 1, Duration::from_secs(5)).unwrap()
    else {
        panic!("expected PaneCreated");
    };
    let p = daemon.pane(pane).unwrap();

    // Start Subscribe's off-lock attach phase (`send_size_owner = true`).
    let pending_sub = {
        let mut st = p.state.lock();
        st.prepare_attach(&p, vec![(client.clone(), true)])
            .expect("pending subscribe")
    };
    // Interrupt with `reattach(pane)` before `pending_sub.commit()` runs.
    daemon.reattach(pane);
    pending_sub.commit();

    let mut attaches = 0usize;
    let mut size_owners = 0usize;
    while let Ok(msg) = rx.try_recv() {
        match msg {
            ServerMessage::Event(Event::Attach { pane: ep, .. }) if ep == pane => {
                attaches += 1;
            }
            ServerMessage::Event(Event::SizeOwner { pane: ep, .. }) if ep == pane => {
                size_owners += 1;
            }
            _ => {}
        }
    }
    assert_eq!(attaches, 1);
    assert_eq!(
        size_owners, 1,
        "Event::SizeOwner must still be delivered once when reattach interrupts Subscribe"
    );

    daemon.close_pane(pane);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn output_ring_coalesces_slices_and_tracks_bounds() {
    let mut ring = OutputRing::with_base_seq(1000);
    assert_eq!(ring.head_seq(), 1000);
    assert_eq!(ring.delta_since(1000), Some(Vec::new()));

    ring.push_output(b"hello ");
    ring.push_output(b"world!");
    assert_eq!(ring.entry_count(), 1);
    assert_eq!(ring.head_seq(), 1012);
    assert_eq!(ring.min_seq(), 1000);

    // Slice from middle of coalesced chunk.
    assert_eq!(
        ring.delta_since(1006),
        Some(vec![DeltaStep::Output {
            end_seq: 1012,
            data: b"world!".to_vec(),
        }])
    );
    assert_eq!(ring.delta_since(1012), Some(Vec::new()));
}

#[test]
fn output_ring_eviction_and_oversized_push() {
    let mut ring = OutputRing::with_base_seq(500);
    // Push > OUTPUT_RING_BYTES in 50 KiB chunks to exercise byte eviction.
    let chunk = vec![b'x'; 50 * 1024];
    for _ in 0..100 {
        ring.push_output(&chunk);
    }
    assert!(ring.total_bytes() <= OUTPUT_RING_BYTES);
    assert!(ring.min_seq() > 500);
    assert!(ring.delta_since(500).is_none());
    assert!(ring.delta_since(ring.min_seq() - 1).is_none());
    let steps = ring.delta_since(ring.min_seq()).unwrap();
    let total_replay: usize = steps
        .iter()
        .map(|s| match s {
            DeltaStep::Output { data, .. } => data.len(),
            DeltaStep::Resize(_) => 0,
        })
        .sum();
    assert_eq!(total_replay as u64, ring.head_seq() - ring.min_seq());

    // Exercise MAX_RING_ENTRIES cap via push_resize.
    let mut entry_ring = OutputRing::with_base_seq(100);
    let sz = PaneSize {
        cols: 80,
        rows: 24,
        cell_width: 8,
        cell_height: 16,
    };
    for i in 0..(MAX_RING_ENTRIES + 25) {
        entry_ring.push_resize(PaneSize {
            cols: (80 + (i % 10)) as u16,
            ..sz
        });
    }
    assert_eq!(entry_ring.entry_count(), MAX_RING_ENTRIES);
    assert_eq!(entry_ring.min_seq(), 100 + 25);
    assert!(entry_ring.delta_since(124).is_none());
    assert_eq!(entry_ring.delta_since(125).unwrap().len(), MAX_RING_ENTRIES);

    // Single push exceeding OUTPUT_RING_BYTES retains exact tail.
    let mut big_ring = OutputRing::with_base_seq(2000);
    let mut huge = vec![b'a'; OUTPUT_RING_BYTES + 123];
    for (i, b) in huge.iter_mut().enumerate() {
        *b = (i % 251) as u8;
    }
    big_ring.push_output(&huge);
    assert_eq!(big_ring.total_bytes(), OUTPUT_RING_BYTES);
    assert_eq!(big_ring.head_seq(), 2000 + (OUTPUT_RING_BYTES + 123) as u64);
    assert_eq!(big_ring.min_seq(), 2000 + 123);
    let replay = big_ring.delta_since(big_ring.min_seq()).unwrap();
    let joined: Vec<u8> = replay
        .into_iter()
        .flat_map(|s| match s {
            DeltaStep::Output { data, .. } => data,
            DeltaStep::Resize(_) => Vec::new(),
        })
        .collect();
    assert_eq!(joined, huge[123..]);
}

#[test]
fn output_ring_interleaved_resize_and_chunking() {
    let mut ring = OutputRing::with_base_seq(10_000);
    ring.push_output(b"before");
    let seq_before_resize = ring.head_seq();
    let new_size = PaneSize {
        cols: 120,
        rows: 40,
        cell_width: 8,
        cell_height: 16,
    };
    ring.push_resize(new_size);
    ring.push_output(&vec![b'z'; ATTACH_DELTA_CHUNK + 42]);

    let steps = ring.delta_since(10_002).unwrap();
    assert_eq!(steps.len(), 4);
    assert_eq!(
        steps[0],
        DeltaStep::Output {
            end_seq: 10_006,
            data: b"fore".to_vec(),
        }
    );
    assert_eq!(steps[1], DeltaStep::Resize(new_size));
    assert_eq!(
        steps[2],
        DeltaStep::Output {
            end_seq: 10_007 + ATTACH_DELTA_CHUNK as u64,
            data: vec![b'z'; ATTACH_DELTA_CHUNK],
        }
    );
    assert_eq!(
        steps[3],
        DeltaStep::Output {
            end_seq: 10_007 + ATTACH_DELTA_CHUNK as u64 + 42,
            data: vec![b'z'; 42],
        }
    );

    // Since right before resize with no preceding bytes emits Resize first.
    let from_resize = ring.delta_since(seq_before_resize).unwrap();
    assert_eq!(from_resize[0], DeltaStep::Resize(new_size));
}

#[test]
fn output_ring_invalidate_gap_and_overflow_bounds() {
    let mut ring = OutputRing::with_base_seq(5000);
    ring.push_output(b"pre-reset");
    let old_head = ring.head_seq();
    ring.invalidate();
    assert_eq!(ring.total_bytes(), 0);
    assert_eq!(ring.entry_count(), 0);
    assert_eq!(ring.min_seq(), old_head + INVALIDATE_SEQ_GAP);
    assert_eq!(ring.head_seq(), old_head + INVALIDATE_SEQ_GAP);
    assert!(ring.delta_since(old_head).is_none());

    // Even if an active client kept receiving OUTPUT_RING_BYTES after invalidate, its seq cannot
    // overlap [min_seq, head_seq].
    let post = vec![b'p'; OUTPUT_RING_BYTES];
    ring.push_output(&post);
    assert!(
        ring.delta_since(old_head + OUTPUT_RING_BYTES as u64)
            .is_none()
    );

    // Adversarial queries.
    assert!(ring.delta_since(0).is_none());
    assert!(ring.delta_since(u64::MAX).is_none());
    assert!(ring.delta_since(ring.head_seq() + 1).is_none());

    // Overflow near u64::MAX reseeds cleanly without panic.
    let mut max_ring = OutputRing::with_base_seq(u64::MAX - 2);
    max_ring.push_output(b"overflow");
    assert!(max_ring.head_seq() < (1u64 << 50));
    assert_eq!(max_ring.min_seq(), max_ring.head_seq());
}

#[test]
fn message_weights_counts_attach_delta_as_output() {
    let msg = ServerMessage::Event(Event::AttachDelta {
        pane: 1,
        seq: 42,
        data: vec![b'd'; 1234],
    });
    assert_eq!(message_weights(&msg), (true, 1234));
}

#[test]
fn pending_attach_with_concurrent_output_anchors_exact_seq_without_double_counting() {
    let dir = std::env::temp_dir().join(format!("thurm-pending-delta-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let daemon = Daemon::new(
        Config::default(),
        dir.join("s.sock"),
        dir.join("state"),
        Arc::new(AtomicBool::new(false)),
    );
    let (client, rx) = daemon.add_client();
    client.delta_attach.store(true, Ordering::Relaxed);
    daemon.handle(
        &client,
        1,
        Request::CreatePane(CreatePane {
            command: Some(vec!["sh".into(), "-c".into(), "sleep 5".into()]),
            ..Default::default()
        }),
    );
    let Response::PaneCreated { pane } = recv_response(&rx, 1, Duration::from_secs(5)).unwrap()
    else {
        panic!("expected PaneCreated");
    };
    let p = daemon.pane(pane).unwrap();

    // Pre-seed ring with initial bytes, then capture PendingAttach off-lock.
    let pending = {
        let mut st = p.state.lock();
        st.ring.push_output(b"initial");
        st.prepare_attach(&p, vec![(client.clone(), true)])
            .expect("pending attach")
    };
    let snap_seq = pending.attach_seq;

    // While PendingAttach serializes off-lock, live output advances ring AND buffers into Attaching.
    {
        let mut st = p.state.lock();
        let data = b"concurrent-live".to_vec();
        st.ring.push_output(&data);
        let next = daemon.forward_output(&p, &mut st, data);
        assert!(next.is_none());
    }

    pending.commit();
    let head_after = p.state.lock().ring.head_seq();

    let mut events = Vec::new();
    while let Ok(msg) = rx.try_recv() {
        if let ServerMessage::Event(ev) = msg {
            events.push(ev);
        }
    }
    let attach_idx = events
        .iter()
        .position(|e| matches!(e, Event::Attach { pane: ep, .. } if *ep == pane))
        .expect("Event::Attach emitted");
    assert!(
        matches!(
            events.get(attach_idx + 1),
            Some(Event::AttachDelta { pane: ep, seq, data })
                if *ep == pane && *seq == snap_seq && data.is_empty()
        ),
        "anchor AttachDelta must follow Attach immediately with snap_seq: {events:?}"
    );
    let buffered_bytes: usize = events[attach_idx + 2..]
        .iter()
        .filter_map(|e| match e {
            Event::Output { pane: ep, data } if *ep == pane => Some(data.len()),
            _ => None,
        })
        .sum();
    assert_eq!(buffered_bytes, b"concurrent-live".len());
    assert_eq!(snap_seq + buffered_bytes as u64, head_after);

    daemon.close_pane(pane);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn send_lanes_preserves_fifo_order_for_attach_chunk_attach_delta_and_output() {
    let queue = ClientSendQueue::new();
    let rx = ClientReceiver {
        queue: queue.clone(),
    };
    let client = Client::new_with_queue(1, queue);

    // Pane 9 is not active (empty == true), so > 64 KiB AttachChunk goes to Lane::Bulk.
    // Subsequent anchor AttachDelta, Output, and Resized for pane 9 must be demoted to Bulk
    // behind AttachChunk rather than overtaking it in Lane::Normal.
    client.send(ServerMessage::Event(Event::AttachChunk {
        pane: 9,
        size: PaneSize::default(),
        seq: 0,
        total: 1,
        data: vec![b'a'; 65 * 1024],
    }));
    client.send(ServerMessage::Event(Event::AttachDelta {
        pane: 9,
        seq: 555,
        data: Vec::new(),
    }));
    client.send(ServerMessage::Event(Event::Output {
        pane: 9,
        data: b"after".to_vec(),
    }));
    client.send(ServerMessage::Event(Event::Resized {
        pane: 9,
        size: PaneSize::default(),
    }));

    let ev1 = rx.try_recv().unwrap();
    let ev2 = rx.try_recv().unwrap();
    let ev3 = rx.try_recv().unwrap();
    let ev4 = rx.try_recv().unwrap();
    assert!(matches!(
        ev1,
        ServerMessage::Event(Event::AttachChunk { pane: 9, .. })
    ));
    assert!(matches!(
        ev2,
        ServerMessage::Event(Event::AttachDelta {
            pane: 9,
            seq: 555,
            ..
        })
    ));
    assert!(matches!(
        ev3,
        ServerMessage::Event(Event::Output { pane: 9, .. })
    ));
    assert!(matches!(
        ev4,
        ServerMessage::Event(Event::Resized { pane: 9, .. })
    ));
}

#[test]
fn pane_shell_skips_explicit_command_login_wrapper() {
    let dir = std::env::temp_dir().join(format!("thurm-pane-shell-wrapper-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let daemon = Daemon::new(
        Config::default(),
        dir.join("s.sock"),
        dir.join("state"),
        Arc::new(AtomicBool::new(false)),
    );
    let size = PaneSize {
        cols: 80,
        rows: 24,
        cell_width: 8,
        cell_height: 16,
    };
    let pty = crate::pty::Pty::spawn(crate::pty::SpawnOptions {
        program: "/bin/sh".into(),
        args: vec!["-l".into(), "-c".into(), "exec >/dev/null; sleep 30".into()],
        argv0: None,
        cwd: None,
        env: Vec::new(),
        native_path: None,
        strict_cwd: false,
        strict_direct_exec: false,
        size,
    })
    .unwrap();
    let pid = pty.pid();
    let id = daemon.next_pane.fetch_add(1, Ordering::Relaxed);
    let mut term = Terminal::new(size, EngineConfig::default());
    term.set_reads_media(false);
    daemon
        .install_pane(
            InstallPane {
                term,
                pty,
                info: PaneInfo {
                    id,
                    title: "fish".into(),
                    pid: Some(pid),
                    alive: true,
                    size,
                    ..Default::default()
                },
                uid: Some(panes::generate_pane_uid().unwrap()),
                pending_uid: None,
                command: Some(vec!["/opt/homebrew/bin/fish".into()]),
                direct_launcher: false,
                direct_launcher_agent: None,
                direct_launcher_full_access: false,
                shell: Some("/opt/homebrew/bin/fish".into()),
                hold: false,
                osc_cwd: None,
                shell_integration_seen: false,
                carry: Vec::new(),
                forwarded_carry: Vec::new(),
                programs_pgrp: None,
                program_root_pgrp: None,
                resume: ProgramResumeState::default(),
                pending_input: None,
                pending_waits: 0,
                typed: false,
            },
            false,
        )
        .unwrap();

    let deadline = Instant::now() + Duration::from_secs(5);
    let info = loop {
        let fg = daemon.pane(id).unwrap().state.lock().pty.foreground_pgrp();
        if fg == Some(pid)
            && let Some(info) = procinfo::process_info(pid)
            && !info.argv.is_empty()
        {
            break info;
        }
        assert!(Instant::now() < deadline, "fg never became ready for {pid}");
        std::thread::sleep(Duration::from_millis(10));
    };
    assert_eq!(info.argv.get(1).map(String::as_str), Some("-l"));
    assert_eq!(info.argv.get(2).map(String::as_str), Some("-c"));
    assert!(
        info.argv.get(3).is_some_and(|s| s.starts_with("exec ")),
        "expected exec wrapper argv: {:?}",
        info.argv
    );

    assert_eq!(
        daemon.pane_shell(id).as_deref(),
        Some("/opt/homebrew/bin/fish")
    );
    daemon.close_pane(id);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn hello_updates_clip_verified_for_legacy_desktop_ui_without_clip_caps() {
    let dir =
        std::env::temp_dir().join(format!("thurm-clip-verified-hello-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let daemon = Daemon::new(
        Config::default(),
        dir.join("s.sock"),
        dir.join("state"),
        Arc::new(AtomicBool::new(false)),
    );

    // Desktop UI without CAP_CLIP_QUERY or CAP_CLIP_SPOOL still runs the clip_verified check.
    let (legacy_ui, _rx1) = daemon.add_client();
    legacy_ui.clip_verified.store(true, Ordering::Relaxed);
    let (s1, _peer1) = std::os::unix::net::UnixStream::pair().unwrap();
    let expected = ext::peer_is_our_app(&s1);
    *legacy_ui.socket.lock() = Some(s1);
    let resp = daemon
        .dispatch(
            &legacy_ui,
            Request::Hello {
                client: "legacy-desktop".into(),
                version: PROTOCOL_VERSION,
                ui: true,
                capabilities: Vec::new(),
            },
        )
        .unwrap();
    assert!(matches!(resp, Response::Hello { .. }));
    assert_eq!(legacy_ui.clip_verified.load(Ordering::Relaxed), expected);

    // Socketless desktop UI without clip caps fails closed (false).
    let (socketless_ui, _rx2) = daemon.add_client();
    socketless_ui.clip_verified.store(true, Ordering::Relaxed);
    daemon
        .dispatch(
            &socketless_ui,
            Request::Hello {
                client: "socketless-desktop".into(),
                version: PROTOCOL_VERSION,
                ui: true,
                capabilities: Vec::new(),
            },
        )
        .unwrap();
    assert!(!socketless_ui.clip_verified.load(Ordering::Relaxed));

    // Mobile UI never becomes clip_verified.
    let (mobile_ui, _rx3) = daemon.add_client();
    let (s2, _peer2) = std::os::unix::net::UnixStream::pair().unwrap();
    *mobile_ui.socket.lock() = Some(s2);
    daemon
        .dispatch(
            &mobile_ui,
            Request::Hello {
                client: "mobile".into(),
                version: PROTOCOL_VERSION,
                ui: true,
                capabilities: vec![thurm_proto::CAP_MOBILE.into()],
            },
        )
        .unwrap();
    assert!(!mobile_ui.clip_verified.load(Ordering::Relaxed));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn hello_advertises_push_caps_and_tailnet_client_can_set_push_rules() {
    let dir = std::env::temp_dir().join(format!("thurm-set-push-rules-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let mut cfg = Config::default();
    cfg.push.relay = "https://push.example.net".into();
    let daemon = Daemon::new(
        cfg,
        dir.join("s.sock"),
        dir.join("state"),
        Arc::new(AtomicBool::new(false)),
    );

    let (client, _rx) = daemon.add_client();
    *client.principal.lock() = Some(thurm_proto::Principal {
        kind: thurm_proto::PrincipalKind::Tailscale,
        display: "mobile@example.com".into(),
        user_id: Some(42),
        ..Default::default()
    });

    let hello = daemon
        .dispatch(
            &client,
            Request::Hello {
                client: "iOS".into(),
                version: PROTOCOL_VERSION,
                ui: true,
                capabilities: vec![thurm_proto::CAP_MOBILE.into()],
            },
        )
        .unwrap();
    match hello {
        Response::Hello { capabilities, .. } => {
            assert!(
                capabilities
                    .iter()
                    .any(|c| c == thurm_proto::CAP_PUSH_RULES)
            );
            assert!(
                capabilities
                    .iter()
                    .any(|c| c == thurm_proto::CAP_PUSH_START)
            );
        }
        other => panic!("unexpected hello response: {other:?}"),
    }

    // Unregistered device returns an error.
    let missing_err = daemon
        .dispatch(
            &client,
            Request::SetPushRules {
                device: "dev-1".into(),
                rules: thurm_proto::PushRules::default(),
            },
        )
        .unwrap_err();
    assert!(
        missing_err.contains("register the device for push first"),
        "{missing_err}"
    );

    // Tailnet client registers over HTTPS and updates rules.
    daemon
        .dispatch(
            &client,
            Request::RegisterPushDevice {
                device: "dev-1".into(),
                relay: "https://push.example.net".into(),
                secret: "s".repeat(64),
                host: "studio".into(),
                name: "iPhone".into(),
            },
        )
        .unwrap();

    let custom = thurm_proto::PushRules {
        enabled: true,
        permission: true,
        needs_input: false,
        done: false,
        error: true,
        push_to_start: true,
    };
    let resp = daemon
        .dispatch(
            &client,
            Request::SetPushRules {
                device: "dev-1".into(),
                rules: custom.clone(),
            },
        )
        .unwrap();
    assert!(matches!(resp, Response::Ok), "{resp:?}");

    // Revoked client is rejected.
    client.revoked.store(true, Ordering::SeqCst);
    let revoked_err = daemon
        .dispatch(
            &client,
            Request::SetPushRules {
                device: "dev-1".into(),
                rules: custom,
            },
        )
        .unwrap_err();
    assert!(revoked_err.contains("revoked"), "{revoked_err}");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn push_enabled_by_default_without_configured_relay_and_opt_out_disables() {
    let dir = std::env::temp_dir().join(format!("thurm-push-default-on-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);

    let cfg = Config::default();
    assert!(cfg.push.enabled);
    assert!(cfg.push.relay.is_empty());

    let daemon = Daemon::new(
        cfg,
        dir.join("s.sock"),
        dir.join("state"),
        Arc::new(AtomicBool::new(false)),
    );
    let (client, _rx) = daemon.add_client();

    // Default config allows an authenticated phone to register its HTTPS relay with no
    // host-side `[push] relay` configuration.
    let ok = daemon
        .dispatch(
            &client,
            Request::RegisterPushDevice {
                device: "dev-default".into(),
                relay: "https://push.example.net".into(),
                secret: "s".repeat(64),
                host: "studio".into(),
                name: "iPhone".into(),
            },
        )
        .unwrap();
    assert!(matches!(ok, Response::Ok), "{ok:?}");

    // Explicitly opting out (`[push] enabled = false`) refuses new registrations.
    let mut disabled_cfg = Config::default();
    disabled_cfg.push.enabled = false;
    let disabled_daemon = Daemon::new(
        disabled_cfg,
        dir.join("s2.sock"),
        dir.join("state2"),
        Arc::new(AtomicBool::new(false)),
    );
    let (client2, _rx2) = disabled_daemon.add_client();
    let err = disabled_daemon
        .dispatch(
            &client2,
            Request::RegisterPushDevice {
                device: "dev-off".into(),
                relay: "https://push.example.net".into(),
                secret: "s".repeat(64),
                host: "studio".into(),
                name: "iPhone".into(),
            },
        )
        .unwrap_err();
    assert!(
        err.contains("push notifications are off") && err.contains("[push] enabled = false"),
        "{err}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn is_ssh_daemon_peer_matches_only_sshd_executables() {
    assert!(is_ssh_daemon_executable(Path::new("/usr/sbin/sshd")));
    assert!(is_ssh_daemon_executable(Path::new(
        "/usr/libexec/sshd-session"
    )));
    assert!(!is_ssh_daemon_executable(Path::new("/usr/local/bin/thurm")));
    assert!(!is_ssh_daemon_executable(Path::new("/bin/sh")));
    assert!(!is_ssh_daemon_executable(Path::new("")));

    assert!(!is_ssh_daemon_peer(None));
    assert!(!is_ssh_daemon_peer(Some(std::process::id())));
}

#[test]
fn is_ssh_daemon_peer_hardening_rejects_spoofs_and_requires_root_origin() {
    // macOS SIP allowlist vs rejections.
    for path in ["/usr/sbin/sshd", "/usr/libexec/sshd-session"] {
        assert!(
            is_ssh_daemon_executable_for(Path::new(path), true),
            "macOS allowlist should accept {path}"
        );
    }
    for path in [
        "/usr/bin/sshd",
        "/usr/lib/openssh/sshd-session",
        "/usr/libexec/openssh/sshd-session",
        "/usr/lib/ssh/sshd-session",
        "/tmp/sshd",
        "/tmp/sshd-session",
        "/opt/homebrew/sbin/sshd",
        "/usr/local/bin/sshd",
        "/nix/store/00000000000000000000000000000000-openssh/bin/sshd",
        "/usr/sbin/./sshd",
        "/usr/sbin/../sbin/sshd",
        "sshd",
        "",
    ] {
        assert!(
            !is_ssh_daemon_executable_for(Path::new(path), true),
            "macOS allowlist must reject {path}"
        );
    }

    // Linux system allowlist (including NixOS store OpenSSH) vs rejections.
    for path in [
        "/usr/sbin/sshd",
        "/usr/bin/sshd",
        "/usr/lib/openssh/sshd-session",
        "/usr/libexec/openssh/sshd-session",
        "/usr/lib/ssh/sshd-session",
        "/usr/libexec/sshd-session",
        "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-openssh/bin/sshd",
        "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-openssh-9.9p1/bin/sshd",
        "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-openssh-9.9p1/sbin/sshd",
        "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-openssh-9.9p1/libexec/sshd-session",
    ] {
        assert!(
            is_ssh_daemon_executable_for(Path::new(path), false),
            "Linux allowlist should accept {path}"
        );
    }
    for path in [
        "/tmp/sshd",
        "/tmp/sshd-session",
        "/home/user/.local/bin/sshd-session",
        "/usr/local/bin/sshd",
        "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-evil/bin/sshd",
        "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-openssh2/bin/sshd",
        "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-openssh-/bin/sshd",
        "/nix/store/short-openssh/bin/sshd",
        "/nix/store/0123456789ABCDFGHIJKLMNPQRSVWXYZ-openssh/bin/sshd",
        "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-openssh-9.9p1/bin/sshd-session",
        "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-openssh-9.9p1/libexec/sshd",
        "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-openssh-9.9p1/bin/sub/sshd",
        "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-openssh-9.9p1/bin/bash",
        "/nix//store/0123456789abcdfghijklmnpqrsvwxyz-openssh-9.9p1/bin/sshd",
        "/usr/sbin/sshd (deleted)",
        "/usr/sbin/./sshd",
        "/usr/sbin/../sbin/sshd",
        "sshd-session",
        "",
    ] {
        assert!(
            !is_ssh_daemon_executable_for(Path::new(path), false),
            "Linux allowlist must reject {path}"
        );
    }

    // Root-owned binary + non-writable ancestor directory chain checks.
    let root_dir = RootBinaryMeta {
        uid: 0,
        mode: 0o040_755,
        is_dir: true,
        is_file: false,
    };
    let root_bin = RootBinaryMeta {
        uid: 0,
        mode: 0o100_755,
        is_dir: false,
        is_file: true,
    };
    let bin_path = Path::new("/usr/libexec/sshd-session");
    assert!(is_trusted_root_binary_with(bin_path, |p| {
        Some(if p == bin_path { root_bin } else { root_dir })
    }));
    // Reject non-root file, group/world-writable file, symlink file.
    assert!(!is_trusted_root_binary_with(bin_path, |p| Some(
        if p == bin_path {
            RootBinaryMeta {
                uid: 501,
                ..root_bin
            }
        } else {
            root_dir
        }
    )));
    assert!(!is_trusted_root_binary_with(bin_path, |p| Some(
        if p == bin_path {
            RootBinaryMeta {
                mode: 0o100_775,
                ..root_bin
            }
        } else {
            root_dir
        }
    )));
    assert!(!is_trusted_root_binary_with(bin_path, |p| Some(
        if p == bin_path {
            RootBinaryMeta {
                mode: 0o100_757,
                ..root_bin
            }
        } else {
            root_dir
        }
    )));
    assert!(!is_trusted_root_binary_with(bin_path, |p| Some(
        if p == bin_path {
            RootBinaryMeta {
                is_file: false,
                ..root_bin
            }
        } else {
            root_dir
        }
    )));
    // Reject non-root ancestor, group/world-writable ancestor, symlinked ancestor, missing stat.
    assert!(!is_trusted_root_binary_with(bin_path, |p| Some(
        if p == bin_path {
            root_bin
        } else if p == Path::new("/usr/libexec") {
            RootBinaryMeta {
                uid: 501,
                ..root_dir
            }
        } else {
            root_dir
        }
    )));
    assert!(!is_trusted_root_binary_with(bin_path, |p| Some(
        if p == bin_path {
            root_bin
        } else if p == Path::new("/usr") {
            RootBinaryMeta {
                mode: 0o040_775,
                ..root_dir
            }
        } else {
            root_dir
        }
    )));
    assert!(!is_trusted_root_binary_with(bin_path, |p| Some(
        if p == bin_path {
            root_bin
        } else if p == Path::new("/usr") {
            RootBinaryMeta {
                mode: 0o040_777,
                ..root_dir
            }
        } else {
            root_dir
        }
    )));
    assert!(!is_trusted_root_binary_with(bin_path, |p| Some(
        if p == bin_path {
            root_bin
        } else if p == Path::new("/usr/libexec") {
            RootBinaryMeta {
                is_dir: false,
                ..root_dir
            }
        } else {
            root_dir
        }
    )));
    assert!(!is_trusted_root_binary_with(bin_path, |p| {
        (p != Path::new("/usr")).then_some(if p == bin_path { root_bin } else { root_dir })
    }));

    // Live filesystem checks: unprivileged temp copy is untrusted; real system sshd is trusted.
    let tmp_dir = std::env::temp_dir().join(format!("thurm-ssh-bin-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    std::fs::create_dir_all(&tmp_dir).unwrap();
    let fake_sshd = tmp_dir.join("sshd");
    std::fs::write(&fake_sshd, b"#!/bin/sh\n").unwrap();
    if let Ok(canonical_fake) = std::fs::canonicalize(&fake_sshd) {
        assert!(!is_trusted_root_binary(&canonical_fake));
    }
    let _ = std::fs::remove_dir_all(&tmp_dir);
    if let Ok(p) = std::fs::canonicalize("/usr/sbin/sshd") {
        assert!(is_trusted_root_binary(&p));
    }

    // Full is_ssh_daemon_peer_with checks: parent origin, orphan rejection, symlink spoofs.
    let ok_macos = is_ssh_daemon_peer_with(
        Some(4242),
        true,
        501,
        |_| Some(PathBuf::from("/usr/libexec/sshd-session")),
        |p| Some(p.to_path_buf()),
        |_| true,
        |_| Some(200),
        |ppid| (ppid == 200).then_some((0, 0)),
    );
    assert!(ok_macos);

    let ok_linux = is_ssh_daemon_peer_with(
        Some(4242),
        false,
        1000,
        |_| Some(PathBuf::from("/usr/lib/openssh/sshd-session")),
        |p| Some(p.to_path_buf()),
        |_| true,
        |_| Some(300),
        |ppid| (ppid == 300).then_some((0, 0)),
    );
    assert!(ok_linux);

    // Root daemon (`my_uid == 0`) accepts legitimate `ppid == 1` with root parent.
    assert!(is_ssh_daemon_peer_with(
        Some(200),
        true,
        0,
        |_| Some(PathBuf::from("/usr/sbin/sshd")),
        |p| Some(p.to_path_buf()),
        |_| true,
        |_| Some(1),
        |ppid| (ppid == 1).then_some((0, 0)),
    ));

    // Unprivileged daemon (`my_uid != 0`) rejects orphaned `ppid == 1` even if parent uid is (0, 0).
    assert!(!is_ssh_daemon_peer_with(
        Some(4242),
        true,
        501,
        |_| Some(PathBuf::from("/usr/libexec/sshd-session")),
        |p| Some(p.to_path_buf()),
        |_| true,
        |_| Some(1),
        |_| Some((0, 0)),
    ));

    // Rejects non-root parent UIDs (both ruid and euid must be 0).
    for bad_uids in [Some((501, 501)), Some((0, 501)), Some((501, 0)), None] {
        assert!(!is_ssh_daemon_peer_with(
            Some(4242),
            true,
            501,
            |_| Some(PathBuf::from("/usr/libexec/sshd-session")),
            |p| Some(p.to_path_buf()),
            |_| true,
            |_| Some(200),
            |_| bad_uids,
        ));
    }

    // Rejects /tmp/sshd spoof and symlink escaping into /tmp even with root parent.
    assert!(!is_ssh_daemon_peer_with(
        Some(4242),
        true,
        501,
        |_| Some(PathBuf::from("/tmp/sshd")),
        |p| Some(p.to_path_buf()),
        |_| true,
        |_| Some(200),
        |_| Some((0, 0)),
    ));
    assert!(!is_ssh_daemon_peer_with(
        Some(4242),
        true,
        501,
        |_| Some(PathBuf::from("/usr/sbin/sshd")),
        |_| Some(PathBuf::from("/tmp/evil-sshd")),
        |_| true,
        |_| Some(200),
        |_| Some((0, 0)),
    ));

    // Rejects untrusted binary metadata, missing parent, self-parent, failed canonicalization.
    assert!(!is_ssh_daemon_peer_with(
        Some(4242),
        true,
        501,
        |_| Some(PathBuf::from("/usr/sbin/sshd")),
        |p| Some(p.to_path_buf()),
        |_| false,
        |_| Some(200),
        |_| Some((0, 0)),
    ));
    assert!(!is_ssh_daemon_peer_with(
        Some(4242),
        true,
        501,
        |_| Some(PathBuf::from("/usr/sbin/sshd")),
        |p| Some(p.to_path_buf()),
        |_| true,
        |_| Some(4242),
        |_| Some((0, 0)),
    ));
    assert!(!is_ssh_daemon_peer_with(
        Some(4242),
        true,
        501,
        |_| Some(PathBuf::from("/usr/sbin/sshd")),
        |_| None,
        |_| true,
        |_| Some(200),
        |_| Some((0, 0)),
    ));
    assert!(!is_ssh_daemon_peer_with(
        Some(0),
        true,
        501,
        |_| Some(PathBuf::from("/usr/sbin/sshd")),
        |p| Some(p.to_path_buf()),
        |_| true,
        |_| Some(200),
        |_| Some((0, 0)),
    ));
}

#[test]
fn is_ssh_daemon_peer_supports_nixos_linux_sticky_store_and_rejects_mac_and_spoofs() {
    let root_dir = RootBinaryMeta {
        uid: 0,
        mode: 0o040_755,
        is_dir: true,
        is_file: false,
    };
    let root_bin = RootBinaryMeta {
        uid: 0,
        mode: 0o100_555,
        is_dir: false,
        is_file: true,
    };
    let nix_store_sticky = RootBinaryMeta {
        uid: 0,
        mode: 0o041_775,
        is_dir: true,
        is_file: false,
    };
    let pkg = Path::new("/nix/store/0123456789abcdfghijklmnpqrsvwxyz-openssh-9.9p1");

    for exe in [
        "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-openssh-9.9p1/bin/sshd",
        "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-openssh-9.9p1/sbin/sshd",
        "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-openssh-9.9p1/libexec/sshd-session",
    ] {
        let exe_path = PathBuf::from(exe);
        assert!(
            is_ssh_daemon_peer_with(
                Some(4242),
                false,
                1000,
                |_| Some(exe_path.clone()),
                |p| Some(p.to_path_buf()),
                |p| {
                    is_trusted_root_binary_for(p, true, |q| {
                        Some(if q == p {
                            root_bin
                        } else if q == Path::new("/nix/store") {
                            nix_store_sticky
                        } else {
                            root_dir
                        })
                    })
                },
                |_| Some(300),
                |ppid| (ppid == 300).then_some((0, 0)),
            ),
            "Linux NixOS store binary {exe} with 0o1775 root /nix/store must be accepted"
        );

        // macOS never accepts /nix/store OpenSSH binaries or sticky /nix/store.
        assert!(!is_trusted_root_binary_for(&exe_path, false, |q| {
            Some(if q == exe_path {
                root_bin
            } else if q == Path::new("/nix/store") {
                nix_store_sticky
            } else {
                root_dir
            })
        }));
        assert!(!is_ssh_daemon_peer_with(
            Some(4242),
            true,
            501,
            |_| Some(exe_path.clone()),
            |p| Some(p.to_path_buf()),
            |_| true,
            |_| Some(200),
            |_| Some((0, 0)),
        ));
    }

    let sshd = pkg.join("bin/sshd");
    // Non-sticky /nix/store (0o0775) is rejected.
    assert!(!is_trusted_root_binary_for(&sshd, true, |q| {
        Some(if q == sshd {
            root_bin
        } else if q == Path::new("/nix/store") {
            RootBinaryMeta {
                mode: 0o040_775,
                ..nix_store_sticky
            }
        } else {
            root_dir
        })
    }));
    // Non-root /nix/store (single-user Nix, uid 1000) is rejected.
    assert!(!is_trusted_root_binary_for(&sshd, true, |q| {
        Some(if q == sshd {
            root_bin
        } else if q == Path::new("/nix/store") {
            RootBinaryMeta {
                uid: 1000,
                ..nix_store_sticky
            }
        } else {
            root_dir
        })
    }));
    // World-writable /nix/store (0o1777) is rejected.
    assert!(!is_trusted_root_binary_for(&sshd, true, |q| {
        Some(if q == sshd {
            root_bin
        } else if q == Path::new("/nix/store") {
            RootBinaryMeta {
                mode: 0o041_777,
                ..nix_store_sticky
            }
        } else {
            root_dir
        })
    }));
    // Group-writable package dir (0o0775 or 0o1775) inside /nix/store is rejected.
    assert!(!is_trusted_root_binary_for(&sshd, true, |q| {
        Some(if q == sshd {
            root_bin
        } else if q == Path::new("/nix/store") {
            nix_store_sticky
        } else if q == pkg {
            RootBinaryMeta {
                mode: 0o041_775,
                ..root_dir
            }
        } else {
            root_dir
        })
    }));

    // Non-openssh packages, wrong hash length, and nested/non-sshd paths fail is_ssh_daemon_peer_with.
    for bad_exe in [
        "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-evil/bin/sshd",
        "/nix/store/tooshort-openssh-9.9p1/bin/sshd",
        "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-openssh-9.9p1/bin/nested/sshd",
        "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-openssh-9.9p1/bin/nc",
    ] {
        assert!(!is_ssh_daemon_peer_with(
            Some(4242),
            false,
            1000,
            |_| Some(PathBuf::from(bad_exe)),
            |p| Some(p.to_path_buf()),
            |_| true,
            |_| Some(300),
            |_| Some((0, 0)),
        ));
    }
}

#[test]
fn mobile_clipboard_is_denied_for_untrusted_local_socket_when_trust_env_off() {
    let dir = std::env::temp_dir().join(format!(
        "thurm-mobile-clip-untrusted-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    let daemon = Daemon::new(
        Config::default(),
        dir.join("s.sock"),
        dir.join("state"),
        Arc::new(AtomicBool::new(false)),
    );

    let (local_mobile, _rx) = daemon.add_client();
    let (s, _peer) = std::os::unix::net::UnixStream::pair().unwrap();
    *local_mobile.socket.lock() = Some(s);
    *local_mobile.peer_pid.lock() = Some(std::process::id());
    *local_mobile.principal.lock() = Some(thurm_proto::Principal {
        kind: thurm_proto::PrincipalKind::Peer,
        uid: Some(unsafe { libc::getuid() }),
        display: "local".into(),
        ..Default::default()
    });
    local_mobile.mobile.store(true, Ordering::Relaxed);
    assert!(!local_mobile.is_trusted_mobile_ui_with(false, |_| false));
    *local_mobile.peer_pid.lock() = None;
    assert!(!local_mobile.is_trusted_mobile_ui_with(false, |_| false));

    // Fail closed when principal is None, even if unverified_allowed is true.
    *local_mobile.principal.lock() = None;
    assert!(!local_mobile.is_trusted_mobile_ui_with(true, |_| true));

    // Tailscale principal with a socket peer_pid requires matching helper pid unless unverified_allowed.
    *local_mobile.principal.lock() = Some(thurm_proto::Principal {
        kind: thurm_proto::PrincipalKind::Tailscale,
        display: "ios@example.com".into(),
        ..Default::default()
    });
    *local_mobile.peer_pid.lock() = Some(4242);
    assert!(!local_mobile.is_trusted_mobile_ui_with(false, |pid| pid == 9999));
    assert!(local_mobile.is_trusted_mobile_ui_with(false, |pid| pid == 4242));
    *local_mobile.principal.lock() = Some(thurm_proto::Principal {
        kind: thurm_proto::PrincipalKind::Peer,
        uid: Some(unsafe { libc::getuid() }),
        display: "local".into(),
        ..Default::default()
    });

    if !ext::unverified_ui_allowed() {
        *local_mobile.peer_pid.lock() = Some(std::process::id());
        daemon
            .dispatch(
                &local_mobile,
                Request::Hello {
                    client: "untrusted-local-mobile".into(),
                    version: PROTOCOL_VERSION,
                    ui: false,
                    capabilities: vec![
                        thurm_proto::CAP_MOBILE.into(),
                        thurm_proto::CAP_MOBILE_CLIPBOARD.into(),
                        thurm_proto::CAP_CLIP_SPOOL.into(),
                        thurm_proto::CAP_CLIP_QUERY.into(),
                    ],
                },
            )
            .unwrap();
        assert!(!local_mobile.mobile_clipboard.load(Ordering::Relaxed));
        assert!(!local_mobile.clip_spool.load(Ordering::Relaxed));
        assert!(!local_mobile.clip_verified.load(Ordering::Relaxed));
        assert!(!daemon.has_ui_clients());
        assert!(!daemon.client_receives_clipboard_copy(&local_mobile, false));
        assert!(!clip::shares_clipboard(&local_mobile));
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn mobile_clipboard_allowed_for_tailscale_principal() {
    let dir =
        std::env::temp_dir().join(format!("thurm-mobile-clip-tailnet-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let daemon = Daemon::new(
        Config::default(),
        dir.join("s.sock"),
        dir.join("state"),
        Arc::new(AtomicBool::new(false)),
    );

    let (opt_in, _rx1) = daemon.add_client();
    *opt_in.principal.lock() = Some(thurm_proto::Principal {
        kind: thurm_proto::PrincipalKind::Tailscale,
        display: "user@example.com".into(),
        ..Default::default()
    });
    let resp = daemon
        .dispatch(
            &opt_in,
            Request::Hello {
                client: "ios-tailnet".into(),
                version: PROTOCOL_VERSION,
                ui: false,
                capabilities: vec![
                    thurm_proto::CAP_MOBILE.into(),
                    thurm_proto::CAP_MOBILE_CLIPBOARD.into(),
                    thurm_proto::CAP_CLIP_SPOOL.into(),
                    thurm_proto::CAP_CLIP_QUERY.into(),
                ],
            },
        )
        .unwrap();
    let Response::Hello { capabilities, .. } = resp else {
        panic!("expected Response::Hello, got {resp:?}");
    };
    assert!(
        capabilities
            .iter()
            .any(|c| c == thurm_proto::CAP_MOBILE_CLIPBOARD)
    );
    assert!(!opt_in.ui.load(Ordering::Relaxed));
    assert!(opt_in.mobile.load(Ordering::Relaxed));
    assert!(opt_in.mobile_clipboard.load(Ordering::Relaxed));
    assert!(opt_in.clip_spool.load(Ordering::Relaxed));
    assert!(opt_in.clip_query.load(Ordering::Relaxed));
    assert!(!opt_in.clip_verified.load(Ordering::Relaxed));
    assert!(!daemon.has_ui_clients());
    assert!(daemon.client_receives_clipboard_copy(&opt_in, true));
    assert!(clip::shares_clipboard(&opt_in));

    // Legacy mobile client over Tailscale without CAP_MOBILE_CLIPBOARD stays excluded.
    let (legacy, _rx2) = daemon.add_client();
    *legacy.principal.lock() = Some(thurm_proto::Principal {
        kind: thurm_proto::PrincipalKind::Tailscale,
        display: "user@example.com".into(),
        ..Default::default()
    });
    daemon
        .dispatch(
            &legacy,
            Request::Hello {
                client: "ios-legacy-tailnet".into(),
                version: PROTOCOL_VERSION,
                ui: false,
                capabilities: vec![
                    thurm_proto::CAP_MOBILE.into(),
                    thurm_proto::CAP_CLIP_SPOOL.into(),
                    thurm_proto::CAP_CLIP_QUERY.into(),
                ],
            },
        )
        .unwrap();
    assert!(!legacy.mobile_clipboard.load(Ordering::Relaxed));
    assert!(!legacy.clip_spool.load(Ordering::Relaxed));
    assert!(!legacy.clip_verified.load(Ordering::Relaxed));
    assert!(!daemon.client_receives_clipboard_copy(&legacy, true));
    assert!(!clip::shares_clipboard(&legacy));

    let _ = std::fs::remove_dir_all(&dir);
}

/// A desktop app attached over the tailnet comes in through the daemon's own helper, so the
/// socket's peer is the helper, not the app: it is trusted with clipboard copies like a phone
/// admitted the same way. A local UI the daemon cannot verify, a Tailscale principal on a
/// socket another process holds, or one whose peer is unknown, stays refused.
#[test]
fn tailnet_desktop_ui_via_helper_receives_clipboard_copies() {
    let dir =
        std::env::temp_dir().join(format!("thurm-clip-tailnet-desktop-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let daemon = Daemon::new(
        Config::default(),
        dir.join("s.sock"),
        dir.join("state"),
        Arc::new(AtomicBool::new(false)),
    );
    const HELPER: u32 = 4242;
    daemon.tailnet.set_test_helper_pid(HELPER as i32);
    let tailscale = || thurm_proto::Principal {
        kind: thurm_proto::PrincipalKind::Tailscale,
        display: "user@example.com".into(),
        via: Some("node".into()),
        ..Default::default()
    };
    let hello = |c: &Arc<Client>| {
        daemon
            .dispatch(
                c,
                Request::Hello {
                    client: "Thurm.app".into(),
                    version: PROTOCOL_VERSION,
                    ui: true,
                    capabilities: vec![
                        thurm_proto::CAP_CLIP_SPOOL.into(),
                        thurm_proto::CAP_CLIP_QUERY.into(),
                    ],
                },
            )
            .unwrap();
    };
    let connect = |principal: thurm_proto::Principal, pid: Option<u32>| {
        let (c, rx) = daemon.add_client();
        let (s, peer) = std::os::unix::net::UnixStream::pair().unwrap();
        assert!(!ext::peer_is_our_app(&s));
        *c.socket.lock() = Some(s);
        *c.peer_pid.lock() = pid;
        *c.principal.lock() = Some(principal);
        hello(&c);
        (c, rx, peer)
    };

    let (remote, rx_r, _p_r) = connect(tailscale(), Some(HELPER));
    assert!(remote.clip_verified.load(Ordering::Relaxed));
    assert!(remote.clip_spool.load(Ordering::Relaxed));
    assert!(daemon.client_receives_clipboard_copy(&remote, true));
    assert!(clip::shares_clipboard(&remote));

    let local_principal = thurm_proto::Principal {
        kind: thurm_proto::PrincipalKind::Peer,
        uid: Some(unsafe { libc::getuid() }),
        display: "local".into(),
        ..Default::default()
    };
    let (local, rx_l, _p_l) = connect(local_principal, Some(std::process::id()));
    assert!(!local.clip_verified.load(Ordering::Relaxed));
    assert!(!daemon.client_receives_clipboard_copy(&local, true));

    let (impostor, rx_i, _p_i) = connect(tailscale(), Some(HELPER + 1));
    assert!(!impostor.clip_verified.load(Ordering::Relaxed));
    assert!(!daemon.client_receives_clipboard_copy(&impostor, true));

    let (unknown, rx_u, _p_u) = connect(tailscale(), None);
    assert!(!unknown.clip_verified.load(Ordering::Relaxed));
    assert!(!daemon.client_receives_clipboard_copy(&unknown, true));

    // A pane's copy goes to the tailnet app, not to the refused clients.
    let pane = daemon
        .create_pane(
            CreatePane {
                command: Some(vec!["cat".into()]),
                ..Default::default()
            },
            None,
        )
        .unwrap();
    let p = daemon.pane(pane).unwrap();
    let copies = |rx: &ClientReceiver| {
        let mut n = 0;
        while let Ok(msg) = rx.try_recv() {
            if matches!(
                msg,
                ServerMessage::Event(
                    Event::ClipboardSpoolReady { .. } | Event::ClipboardStore { .. }
                )
            ) {
                n += 1;
            }
        }
        n
    };
    let _ = (copies(&rx_r), copies(&rx_l), copies(&rx_i), copies(&rx_u));
    daemon.broadcast_clipboard_copy(&p, "copied".into());
    assert_eq!(copies(&rx_r), 1);
    // The tests' daemon runs outside an app bundle, where unverified UIs get copies too.
    if ext::verifies_its_app() {
        assert_eq!(copies(&rx_l) + copies(&rx_i) + copies(&rx_u), 0);
    }

    // A clipboard read on a pane the tailnet app shows goes to it, never to the local
    // UI the daemon could not verify, even when that one showed the pane last.
    daemon.focus.lock().shown_by(remote.id, pane);
    assert_eq!(daemon.clipboard_ui(pane).unwrap().id, remote.id);
    daemon.focus.lock().shown_by(local.id, pane);
    assert_ne!(daemon.clipboard_ui(pane).map(|c| c.id).ok(), Some(local.id));

    daemon.close_pane(pane);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn ssh_desktop_ui_gets_clip_verified_and_clipboard_without_ext_privileges() {
    let dir = std::env::temp_dir().join(format!("thurm-clip-ssh-desktop-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let mut cfg = Config::default();
    cfg.terminal.osc52 = thurm_config::Osc52Mode::CopyPaste;
    let daemon = Daemon::new(
        cfg,
        dir.join("s.sock"),
        dir.join("state"),
        Arc::new(AtomicBool::new(false)),
    );

    const SSH_PID: u32 = 42420;
    daemon.set_test_ssh_peer_pid(SSH_PID);

    let local_principal = || thurm_proto::Principal {
        kind: thurm_proto::PrincipalKind::Peer,
        uid: Some(unsafe { libc::getuid() }),
        display: "local".into(),
        ..Default::default()
    };
    let hello_desktop = |c: &Arc<Client>, caps: Vec<String>| {
        daemon
            .dispatch(
                c,
                Request::Hello {
                    client: "Thurm.app".into(),
                    version: PROTOCOL_VERSION,
                    ui: true,
                    capabilities: caps,
                },
            )
            .unwrap()
    };
    let desktop_caps = || {
        vec![
            thurm_proto::CAP_PASSIVE_UI.into(),
            thurm_proto::CAP_REMOTE_EXT_UI.into(),
            thurm_proto::CAP_WIDGET_ACTIONS.into(),
            thurm_proto::CAP_CLIP_SPOOL.into(),
            thurm_proto::CAP_CLIP_QUERY.into(),
            thurm_proto::CAP_EXT_UI.into(),
            thurm_proto::CAP_EXT_FORWARDS.into(),
            thurm_proto::CAP_EXT.into(),
        ]
    };

    // Verified same-user SSH desktop UI receives clip_verified and clipboard delivery,
    // while ext_ui and ext_forwards stay strictly denied.
    let (ssh_ui, rx_ssh) = daemon.add_client();
    let (s_ssh, _peer_ssh) = std::os::unix::net::UnixStream::pair().unwrap();
    assert!(!ext::peer_is_our_app(&s_ssh));
    *ssh_ui.socket.lock() = Some(s_ssh);
    *ssh_ui.peer_pid.lock() = Some(SSH_PID);
    *ssh_ui.principal.lock() = Some(local_principal());
    hello_desktop(&ssh_ui, desktop_caps());

    assert!(ssh_ui.clip_verified.load(Ordering::Relaxed));
    assert!(ssh_ui.clip_spool.load(Ordering::Relaxed));
    assert!(ssh_ui.clip_query.load(Ordering::Relaxed));
    assert!(ssh_ui.remote_ext_ui.load(Ordering::Relaxed));
    assert!(ssh_ui.widget_actions.load(Ordering::Relaxed));
    assert!(!ssh_ui.ext_ui.load(Ordering::Relaxed));
    assert!(!ssh_ui.ext_forwards.load(Ordering::Relaxed));
    assert!(!ssh_ui.is_local_desktop_app());
    assert!(daemon.is_trusted_ssh_peer(&ssh_ui));
    assert!(daemon.is_trusted_remote_desktop_ui(&ssh_ui));
    assert!(daemon.client_receives_clipboard_copy(&ssh_ui, true));
    assert!(clip::shares_clipboard(&ssh_ui));

    // Unverified same-user non-SSH peer fails closed.
    let (non_ssh, rx_non) = daemon.add_client();
    let (s_non, _peer_non) = std::os::unix::net::UnixStream::pair().unwrap();
    *non_ssh.socket.lock() = Some(s_non);
    *non_ssh.peer_pid.lock() = Some(std::process::id());
    *non_ssh.principal.lock() = Some(local_principal());
    hello_desktop(&non_ssh, desktop_caps());
    assert!(!non_ssh.clip_verified.load(Ordering::Relaxed));
    assert!(!non_ssh.ext_ui.load(Ordering::Relaxed));
    assert!(!non_ssh.ext_forwards.load(Ordering::Relaxed));
    assert!(!daemon.is_trusted_ssh_peer(&non_ssh));
    assert!(!daemon.client_receives_clipboard_copy(&non_ssh, true));
    if !ext::unverified_ui_allowed() {
        assert!(!non_ssh.remote_ext_ui.load(Ordering::Relaxed));
        assert!(!non_ssh.widget_actions.load(Ordering::Relaxed));
        assert!(!daemon.is_trusted_remote_desktop_ui(&non_ssh));
    }

    // Mismatched UID peer fails closed even with an SSH peer PID.
    let (wrong_uid, _rx_wrong) = daemon.add_client();
    let (s_wrong, _peer_wrong) = std::os::unix::net::UnixStream::pair().unwrap();
    *wrong_uid.socket.lock() = Some(s_wrong);
    *wrong_uid.peer_pid.lock() = Some(SSH_PID);
    *wrong_uid.principal.lock() = Some(thurm_proto::Principal {
        kind: thurm_proto::PrincipalKind::Peer,
        uid: Some(unsafe { libc::getuid() }.wrapping_add(1)),
        display: "other-user".into(),
        ..Default::default()
    });
    hello_desktop(&wrong_uid, desktop_caps());
    assert!(!wrong_uid.clip_verified.load(Ordering::Relaxed));
    assert!(!wrong_uid.ext_ui.load(Ordering::Relaxed));
    assert!(!wrong_uid.ext_forwards.load(Ordering::Relaxed));
    assert!(!wrong_uid.remote_ext_ui.load(Ordering::Relaxed));
    assert!(!daemon.is_trusted_ssh_peer(&wrong_uid));
    assert!(!daemon.is_trusted_remote_desktop_ui(&wrong_uid));
    assert!(!daemon.is_trusted_mobile_ui(&wrong_uid));
    assert!(!daemon.client_receives_clipboard_copy(&wrong_uid, true));

    // Missing principal (None) fails closed even with an SSH peer PID.
    let (no_principal, _rx_none) = daemon.add_client();
    let (s_none, _peer_none) = std::os::unix::net::UnixStream::pair().unwrap();
    *no_principal.socket.lock() = Some(s_none);
    *no_principal.peer_pid.lock() = Some(SSH_PID);
    hello_desktop(&no_principal, desktop_caps());
    assert!(!no_principal.clip_verified.load(Ordering::Relaxed));
    assert!(!no_principal.ext_ui.load(Ordering::Relaxed));
    assert!(!no_principal.ext_forwards.load(Ordering::Relaxed));
    assert!(!no_principal.remote_ext_ui.load(Ordering::Relaxed));
    assert!(!daemon.is_trusted_ssh_peer(&no_principal));
    assert!(!daemon.is_trusted_remote_desktop_ui(&no_principal));
    assert!(!daemon.is_trusted_mobile_ui(&no_principal));
    assert!(!daemon.client_receives_clipboard_copy(&no_principal, true));

    // Verify ClipboardStore/ClipboardSpoolReady delivery, ClipboardReadChunk, clipboard_ui,
    // and ClipboardReply work for the verified SSH desktop UI.
    let pane = daemon
        .create_pane(
            CreatePane {
                command: Some(vec!["cat".into()]),
                ..Default::default()
            },
            None,
        )
        .unwrap();
    let p = daemon.pane(pane).unwrap();
    while rx_ssh.try_recv().is_ok() {}
    while rx_non.try_recv().is_ok() {}

    daemon.broadcast_clipboard_copy(&p, "inline-ssh-copy".into());
    let mut inline_seen = false;
    while let Ok(msg) = rx_ssh.try_recv() {
        if let ServerMessage::Event(Event::ClipboardSpoolReady {
            pane: msg_pane,
            inline,
            ..
        }) = msg
        {
            assert_eq!(msg_pane, pane);
            assert_eq!(inline.as_deref(), Some("inline-ssh-copy"));
            inline_seen = true;
        }
    }
    assert!(
        inline_seen,
        "SSH desktop UI must receive inline clipboard copy"
    );

    let large = "x".repeat(thurm_proto::CLIP_SPOOL_INLINE_MAX + 32);
    daemon.broadcast_clipboard_copy(&p, large.clone());
    let mut spool_id = None;
    while let Ok(msg) = rx_ssh.try_recv() {
        if let ServerMessage::Event(Event::ClipboardSpoolReady {
            pane: msg_pane,
            id,
            bytes,
            inline,
        }) = msg
        {
            assert_eq!(msg_pane, pane);
            assert!(inline.is_none());
            assert_eq!(bytes, large.len() as u64);
            spool_id = Some(id);
        }
    }
    let spool_id = spool_id.expect("SSH desktop UI must receive spooled clipboard event");
    let chunk = daemon
        .dispatch(
            &ssh_ui,
            Request::ClipboardReadChunk {
                pane,
                id: spool_id,
                offset: 0,
                max_bytes: 64,
            },
        )
        .unwrap();
    assert!(
        matches!(chunk, Response::ClipboardChunk { .. }),
        "{chunk:?}"
    );

    // Even when the unverified non-SSH peer focused the pane last, clipboard_ui picks ssh_ui.
    daemon.focus.lock().shown_by(ssh_ui.id, pane);
    daemon.focus.lock().shown_by(non_ssh.id, pane);
    assert_eq!(daemon.clipboard_ui(pane).unwrap().id, ssh_ui.id);

    // ClipboardReply succeeds for verified SSH desktop UI.
    p.state.lock().pending_osc52_read = Some(ssh_ui.id);
    let reply = daemon
        .dispatch(
            &ssh_ui,
            Request::ClipboardReply {
                pane,
                text: "pasted-from-mac".into(),
            },
        )
        .unwrap();
    assert!(matches!(reply, Response::Ok), "{reply:?}");

    // Unverified non-SSH peer is rejected on ClipboardReply (because ssh_ui is clip_verified or verifying).
    p.state.lock().pending_osc52_read = Some(non_ssh.id);
    if ext::verifies_its_app() {
        assert!(
            daemon
                .dispatch(
                    &non_ssh,
                    Request::ClipboardReply {
                        pane,
                        text: "spoof".into(),
                    },
                )
                .is_err()
        );
    }

    daemon.close_pane(pane);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn clipboard_ui_routes_by_focus_without_evicting_unverified_desktop() {
    let dir =
        std::env::temp_dir().join(format!("thurm-clip-ui-nonverifying-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let daemon = Daemon::new(
        Config::default(),
        dir.join("s.sock"),
        dir.join("state"),
        Arc::new(AtomicBool::new(false)),
    );
    let pane = 1;

    let (desktop, _rx_d) = daemon.add_client();
    desktop.ui.store(true, Ordering::Relaxed);
    desktop.clip_query.store(true, Ordering::Relaxed);
    desktop.clip_verified.store(false, Ordering::Relaxed);

    let (mobile, _rx_m) = daemon.add_client();
    mobile.mobile.store(true, Ordering::Relaxed);
    mobile.mobile_clipboard.store(true, Ordering::Relaxed);
    mobile.clip_query.store(true, Ordering::Relaxed);
    mobile.clip_verified.store(false, Ordering::Relaxed);

    // When verifies_its_app() == false and no desktop client is clip_verified, neither client
    // focused -> ambiguity error (mobile must not silently evict desktop).
    if !ext::verifies_its_app() {
        let err = match daemon.clipboard_ui(pane) {
            Ok(c) => panic!("expected ambiguity error, got client {}", c.id),
            Err(e) => e,
        };
        assert!(
            err.contains("more than one Thurm app is connected"),
            "unexpected error: {err}"
        );

        // Mobile focused first, desktop focused last -> desktop wins.
        daemon.focus.lock().shown_by(mobile.id, pane);
        daemon.focus.lock().shown_by(desktop.id, pane);
        assert_eq!(daemon.clipboard_ui(pane).unwrap().id, desktop.id);

        // Mobile focused last -> mobile wins.
        daemon.focus.lock().shown_by(desktop.id, pane);
        daemon.focus.lock().shown_by(mobile.id, pane);
        assert_eq!(daemon.clipboard_ui(pane).unwrap().id, mobile.id);
    }

    // Once a non-mobile desktop client is clip_verified (e.g. THURM_TRUST_UI_CLIENTS=1), an
    // unverified local ui=true client is excluded while desktop and mobile_clipboard compete by focus.
    desktop.clip_verified.store(true, Ordering::Relaxed);
    let (spoofer, _rx_s) = daemon.add_client();
    spoofer.ui.store(true, Ordering::Relaxed);
    spoofer.clip_query.store(true, Ordering::Relaxed);
    spoofer.clip_verified.store(false, Ordering::Relaxed);

    daemon.focus.lock().shown_by(desktop.id, pane);
    daemon.focus.lock().shown_by(spoofer.id, pane);
    // Spoofer focused last is excluded; last_client(pane) is spoofer (ineligible), so pick_ui
    // returns None (ambiguity among verified desktop + mobile).
    assert!(daemon.clipboard_ui(pane).is_err());

    daemon.focus.lock().shown_by(mobile.id, pane);
    assert_eq!(daemon.clipboard_ui(pane).unwrap().id, mobile.id);
    daemon.focus.lock().shown_by(desktop.id, pane);
    assert_eq!(daemon.clipboard_ui(pane).unwrap().id, desktop.id);

    // When only verified desktop + spoofer are connected, spoofer focused last still routes to
    // the sole eligible verified desktop client.
    daemon.remove_client(mobile.id);
    daemon.focus.lock().shown_by(spoofer.id, pane);
    assert_eq!(daemon.clipboard_ui(pane).unwrap().id, desktop.id);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn passive_ui_and_windowless_ui_are_ignored_for_layout_routing_but_still_receive_events() {
    let dir = std::env::temp_dir().join(format!("thurm-passive-ui-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let daemon = Daemon::new(
        Config::default(),
        dir.join("s.sock"),
        dir.join("state"),
        Arc::new(AtomicBool::new(false)),
    );

    // Passive remote UI tunnel (`CAP_PASSIVE_UI` with `ui: true`).
    let (passive, passive_rx) = daemon.add_client();
    daemon
        .dispatch(
            &passive,
            Request::Hello {
                client: "remote-tunnel".into(),
                version: PROTOCOL_VERSION,
                ui: true,
                capabilities: vec![
                    thurm_proto::CAP_UI_LAYOUT.into(),
                    thurm_proto::CAP_PASSIVE_UI.into(),
                    thurm_proto::CAP_CLIP_QUERY.into(),
                ],
            },
        )
        .unwrap();
    // Non-UI client (e.g. mobile or CLI).
    let (caller, _caller_rx) = daemon.add_client();
    daemon
        .dispatch(
            &caller,
            Request::Hello {
                client: "caller".into(),
                version: PROTOCOL_VERSION,
                ui: false,
                capabilities: Vec::new(),
            },
        )
        .unwrap();

    let Response::PaneCreated { pane } = daemon
        .dispatch(
            &caller,
            Request::CreatePane(CreatePane {
                command: Some(vec!["cat".into()]),
                hold: true,
                ..Default::default()
            }),
        )
        .unwrap()
    else {
        panic!("expected PaneCreated");
    };

    // Passive UI alone does not satisfy CheckUi, Request::Ui, or ApplyLayout.
    assert!(!daemon.has_ui_clients());
    assert_eq!(
        daemon.dispatch(&caller, Request::CheckUi).unwrap_err(),
        thurm_proto::LAYOUT_NO_WINDOW
    );
    assert_eq!(
        daemon
            .dispatch(
                &caller,
                Request::Ui(thurm_proto::UiCommand::Split {
                    target: Some(pane),
                    pane,
                    dir: thurm_proto::SplitDir::Right,
                }),
            )
            .unwrap_err(),
        thurm_proto::LAYOUT_NO_WINDOW
    );
    let tab_json = serde_json::to_string(&thurm_proto::TabLayout {
        title: None,
        root: thurm_proto::LayoutNode::local(pane),
        focused: pane,
        zoomed: None,
        handoff: None,
        wall: None,
        floating: Vec::new(),
        floating_hidden: false,
        pinned: false,
        muted: false,
        unread: false,
        floating_browsers: Vec::new(),
        focused_browser: None,
        zoomed_browser: None,
        floating_plugin_blocks: Vec::new(),
        focused_plugin_block: None,
        zoomed_plugin_block: None,
        floating_order: Vec::new(),
        focused_plugin_block_host: None,
        zoomed_plugin_block_host: None,
    })
    .unwrap();
    let Response::LayoutResult(res) = daemon
        .dispatch(
            &caller,
            Request::ApplyLayout {
                json: tab_json,
                timeout_ms: 100,
            },
        )
        .unwrap()
    else {
        panic!("expected LayoutResult");
    };
    assert!(!res.committed);
    assert_eq!(res.error.as_deref(), Some(thurm_proto::LAYOUT_NO_WINDOW));

    // Passive UI STILL receives non-layout ui_only events (`Notify`, `PaneInfo`, `PaneRead`,
    // `ClipboardStore`, `PortsChanged`) and cannot hijack `SetUiWindow` or `ext_ui`.
    assert!(
        daemon
            .dispatch(&passive, Request::SetUiWindow { open: true })
            .is_err()
    );
    assert!(!passive.ext_ui.load(Ordering::Relaxed));
    assert!(clip::shares_clipboard(&passive));

    daemon.broadcast(
        Event::Notify {
            pane,
            title: "Done".into(),
            body: "Finished".into(),
            permission: None,
            sound: None,
        },
        true,
    );
    daemon.broadcast(Event::PaneRead { pane }, true);
    daemon.broadcast(
        Event::ClipboardStore {
            pane,
            text: "copied".into(),
        },
        true,
    );
    daemon.broadcast(
        Event::PortsChanged {
            pane,
            ports: Vec::new(),
            complete: true,
            initial: true,
        },
        true,
    );

    let mut events = Vec::new();
    while let Ok(msg) = passive_rx.try_recv() {
        if let ServerMessage::Event(ev) = msg {
            events.push(ev);
        }
    }
    assert!(events.iter().any(|e| matches!(e, Event::Notify { .. })));
    assert!(events.iter().any(|e| matches!(e, Event::PaneRead { .. })));
    assert!(
        events
            .iter()
            .any(|e| matches!(e, Event::ClipboardStore { text, .. } if text == "copied"))
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, Event::PortsChanged { .. }))
    );

    // An active desktop UI with `SetUiWindow { open: false }` is also ignored by `has_ui_clients`
    // and `Request::Ui`, but once it opens a window (`open: true`), `Event::Ui` goes ONLY to the
    // active UI and NOT to the passive tunnel.
    let (active, active_rx) = daemon.add_client();
    daemon
        .dispatch(
            &active,
            Request::Hello {
                client: "desktop-app".into(),
                version: PROTOCOL_VERSION,
                ui: true,
                capabilities: vec![
                    thurm_proto::CAP_UI_LAYOUT.into(),
                    thurm_proto::CAP_UI_WINDOW.into(),
                ],
            },
        )
        .unwrap();
    assert!(daemon.has_ui_clients());

    daemon
        .dispatch(&active, Request::SetUiWindow { open: false })
        .unwrap();
    assert!(!daemon.has_ui_clients());
    assert_eq!(
        daemon.dispatch(&caller, Request::CheckUi).unwrap_err(),
        thurm_proto::LAYOUT_NO_WINDOW
    );

    daemon
        .dispatch(&active, Request::SetUiWindow { open: true })
        .unwrap();
    assert!(daemon.has_ui_clients());
    daemon.dispatch(&caller, Request::CheckUi).unwrap();

    // Drain any earlier events from both receivers.
    while passive_rx.try_recv().is_ok() {}
    while active_rx.try_recv().is_ok() {}

    let split_cmd = thurm_proto::UiCommand::Split {
        target: Some(pane),
        pane,
        dir: thurm_proto::SplitDir::Right,
    };
    daemon
        .dispatch(&caller, Request::Ui(split_cmd.clone()))
        .unwrap();

    let mut active_saw_split = false;
    while let Ok(msg) = active_rx.try_recv() {
        if matches!(msg, ServerMessage::Event(Event::Ui(ref c)) if *c == split_cmd) {
            active_saw_split = true;
        }
    }
    assert!(active_saw_split, "active desktop UI must receive Event::Ui");
    while let Ok(msg) = passive_rx.try_recv() {
        assert!(
            !matches!(msg, ServerMessage::Event(Event::Ui(_))),
            "passive remote UI must not receive Request::Ui commands: {msg:?}"
        );
    }

    daemon.close_pane(pane);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cli_ui_commands_reach_a_trusted_remote_app_only_while_no_local_window_is_open() {
    let dir = std::env::temp_dir().join(format!("thurm-remote-cmd-ui-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let daemon = Daemon::new(
        Config::default(),
        dir.join("s.sock"),
        dir.join("state"),
        Arc::new(AtomicBool::new(false)),
    );
    let remote_hello = || Request::Hello {
        client: "Thurm.app".into(),
        version: PROTOCOL_VERSION,
        ui: true,
        capabilities: vec![
            thurm_proto::CAP_UI_LAYOUT.into(),
            thurm_proto::CAP_PASSIVE_UI.into(),
            thurm_proto::CAP_REMOTE_EXT_UI.into(),
        ],
    };
    let ui_cmds = |rx: &ClientReceiver| {
        let mut seen = Vec::new();
        while let Ok(msg) = rx.try_recv() {
            if let ServerMessage::Event(Event::Ui(cmd)) = msg {
                seen.push(cmd);
            }
        }
        seen
    };

    // The app on another machine, over Iroh with an authenticated node.
    let (remote, remote_rx) = daemon.add_client();
    *remote.principal.lock() = Some(thurm_proto::Principal {
        kind: thurm_proto::PrincipalKind::Iroh,
        node: Some("node".into()),
        ..Default::default()
    });
    daemon.dispatch(&remote, remote_hello()).unwrap();
    // The same claim from a peer with no authenticated node is not trusted with commands.
    let (anon, anon_rx) = daemon.add_client();
    *anon.principal.lock() = Some(thurm_proto::Principal {
        kind: thurm_proto::PrincipalKind::Iroh,
        node: None,
        ..Default::default()
    });
    daemon.dispatch(&anon, remote_hello()).unwrap();
    let (cli, _cli_rx) = daemon.add_client();
    daemon
        .dispatch(
            &cli,
            Request::Hello {
                client: "thurm-cli".into(),
                version: PROTOCOL_VERSION,
                ui: false,
                capabilities: Vec::new(),
            },
        )
        .unwrap();
    let Response::PaneCreated { pane } = daemon
        .dispatch(
            &cli,
            Request::CreatePane(CreatePane {
                command: Some(vec!["cat".into()]),
                hold: true,
                ..Default::default()
            }),
        )
        .unwrap()
    else {
        panic!("expected PaneCreated");
    };

    // `thurm new-tab --background` on a host used only from the remote app.
    let open = thurm_proto::UiCommand::Open {
        pane,
        split: None,
        target: None,
        new_window: false,
        percent: None,
        background: true,
    };
    let title = thurm_proto::UiCommand::SetTabTitle {
        pane,
        title: Some("probe".into()),
    };
    daemon.dispatch(&cli, Request::CheckUi).unwrap();
    daemon.dispatch(&cli, Request::Ui(open.clone())).unwrap();
    daemon.dispatch(&cli, Request::Ui(title.clone())).unwrap();
    assert_eq!(ui_cmds(&remote_rx), vec![open.clone(), title.clone()]);
    assert_eq!(ui_cmds(&anon_rx), Vec::new());

    // An app on this machine with a window open takes the commands; the remote one gets none.
    let (local, local_rx) = daemon.add_client();
    daemon
        .dispatch(
            &local,
            Request::Hello {
                client: "desktop-app".into(),
                version: PROTOCOL_VERSION,
                ui: true,
                capabilities: vec![
                    thurm_proto::CAP_UI_LAYOUT.into(),
                    thurm_proto::CAP_UI_WINDOW.into(),
                ],
            },
        )
        .unwrap();
    daemon.dispatch(&cli, Request::Ui(open.clone())).unwrap();
    daemon.dispatch(&cli, Request::Ui(title.clone())).unwrap();
    assert_eq!(ui_cmds(&local_rx), vec![open.clone(), title.clone()]);
    assert_eq!(ui_cmds(&remote_rx), Vec::new());

    // Its last window closed: the remote app shows them again.
    daemon
        .dispatch(&local, Request::SetUiWindow { open: false })
        .unwrap();
    daemon.dispatch(&cli, Request::Ui(open.clone())).unwrap();
    assert_eq!(ui_cmds(&remote_rx), vec![open.clone()]);
    assert_eq!(ui_cmds(&local_rx), Vec::new());
    assert_eq!(ui_cmds(&anon_rx), Vec::new());

    // Two remote apps share the host's saved layout: one carries a command out. The one that
    // connected last, until one of them is used.
    let (second, second_rx) = daemon.add_client();
    *second.principal.lock() = Some(thurm_proto::Principal {
        kind: thurm_proto::PrincipalKind::Iroh,
        node: Some("second".into()),
        ..Default::default()
    });
    daemon.dispatch(&second, remote_hello()).unwrap();
    let send = |cmd: &thurm_proto::UiCommand| daemon.dispatch(&cli, Request::Ui(cmd.clone()));
    let input = |from: &Arc<Client>| {
        daemon
            .dispatch(
                from,
                Request::Input {
                    pane,
                    data: b"x".to_vec(),
                },
            )
            .unwrap();
    };
    send(&open).unwrap();
    send(&title).unwrap();
    assert_eq!(ui_cmds(&second_rx), vec![open.clone(), title.clone()]);
    assert_eq!(ui_cmds(&remote_rx), Vec::new());
    input(&remote);
    send(&open).unwrap();
    send(&title).unwrap();
    assert_eq!(ui_cmds(&remote_rx), vec![open.clone(), title.clone()]);
    assert_eq!(ui_cmds(&second_rx), Vec::new());

    // Input in a local window that then closes leaves the remote apps' order as it was.
    daemon
        .dispatch(&local, Request::SetUiWindow { open: true })
        .unwrap();
    input(&local);
    daemon
        .dispatch(&local, Request::SetUiWindow { open: false })
        .unwrap();
    let _ = ui_cmds(&local_rx);
    send(&title).unwrap();
    assert_eq!(ui_cmds(&remote_rx), vec![title.clone()]);
    assert_eq!(ui_cmds(&second_rx), Vec::new());

    // A layout command goes to the app showing the pane it changes, before the one used last.
    let zoom = thurm_proto::UiCommand::Zoom {
        pane,
        zoom: Some(true),
    };
    daemon
        .dispatch(&second, Request::Subscribe { pane })
        .unwrap();
    send(&zoom).unwrap();
    assert_eq!(ui_cmds(&second_rx), vec![zoom.clone()]);
    assert_eq!(ui_cmds(&remote_rx), Vec::new());

    // An app too old for a layout command is passed over, also when it was used last and shows
    // the pane; commands it does carry out still go to it.
    second.ui_layout.store(false, Ordering::Relaxed);
    input(&second);
    send(&zoom).unwrap();
    send(&title).unwrap();
    assert_eq!(ui_cmds(&remote_rx), vec![zoom.clone()]);
    assert_eq!(ui_cmds(&second_rx), vec![title]);
    remote.ui_layout.store(false, Ordering::Relaxed);
    assert_eq!(send(&zoom).unwrap_err(), thurm_proto::UI_TOO_OLD);
    assert_eq!(ui_cmds(&remote_rx), Vec::new());
    assert_eq!(ui_cmds(&second_rx), Vec::new());

    daemon.close_pane(pane);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn versioned_layout_cas_and_self_echo_suppression() {
    let dir = std::env::temp_dir().join(format!("thurm-layout-cas-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let daemon = Daemon::new(
        Config::default(),
        dir.join("s.sock"),
        dir.join("state"),
        Arc::new(AtomicBool::new(false)),
    );

    let (client_a, rx_a) = daemon.add_client();
    let (client_b, rx_b) = daemon.add_client();
    for (c, name) in [(&client_a, "mac"), (&client_b, "remote")] {
        daemon
            .dispatch(
                c,
                Request::Hello {
                    client: name.into(),
                    version: PROTOCOL_VERSION,
                    ui: true,
                    capabilities: vec![thurm_proto::CAP_LAYOUT_SYNC.into()],
                },
            )
            .unwrap();
    }

    let Response::PaneCreated { pane } = daemon
        .dispatch(
            &client_a,
            Request::CreatePane(CreatePane {
                command: Some(vec!["cat".into()]),
                hold: true,
                ..Default::default()
            }),
        )
        .unwrap()
    else {
        panic!("expected PaneCreated");
    };

    // Initial state has None at revision 0.
    let Response::LayoutVersioned { json, rev } = daemon
        .dispatch(&client_a, Request::GetLayoutVersioned)
        .unwrap()
    else {
        panic!("expected LayoutVersioned");
    };
    assert_eq!(json, None);
    assert_eq!(rev, 0);

    let layout_v1 = serde_json::to_string(&Layout {
        windows: vec![thurm_proto::WindowLayout {
            tabs: vec![thurm_proto::TabLayout {
                title: Some("one".into()),
                root: thurm_proto::LayoutNode::local(pane),
                focused: pane,
                zoomed: None,
                handoff: None,
                wall: None,
                floating: Vec::new(),
                floating_hidden: false,
                pinned: false,
                muted: false,
                unread: false,
                floating_browsers: Vec::new(),
                focused_browser: None,
                zoomed_browser: None,
                floating_plugin_blocks: Vec::new(),
                focused_plugin_block: None,
                zoomed_plugin_block: None,
                floating_order: Vec::new(),
                focused_plugin_block_host: None,
                zoomed_plugin_block_host: None,
            }],
            workspace: 1,
            ..Default::default()
        }],
        ..Default::default()
    })
    .unwrap();

    while rx_a.try_recv().is_ok() {}
    while rx_b.try_recv().is_ok() {}

    // Client A succeeds with expected_rev = 0 -> rev becomes 1; only Client B gets LayoutChanged.
    let Response::LayoutUpdate { applied, rev, json } = daemon
        .dispatch(
            &client_a,
            Request::SetLayoutIfMatch {
                json: layout_v1.clone(),
                expected_rev: 0,
            },
        )
        .unwrap()
    else {
        panic!("expected LayoutUpdate");
    };
    assert!(applied);
    assert_eq!(rev, 1);
    assert!(json.is_none());

    let mut a_saw_changed = false;
    while let Ok(msg) = rx_a.try_recv() {
        if matches!(msg, ServerMessage::Event(Event::LayoutChanged)) {
            a_saw_changed = true;
        }
    }
    assert!(!a_saw_changed, "sender must not receive LayoutChanged echo");

    let mut b_saw_changed = false;
    while let Ok(msg) = rx_b.try_recv() {
        if matches!(msg, ServerMessage::Event(Event::LayoutChanged)) {
            b_saw_changed = true;
        }
    }
    assert!(b_saw_changed, "peer must receive LayoutChanged");

    // Client B updates with expected_rev = 1 -> rev becomes 2; only Client A gets LayoutChanged.
    let layout_v2 = serde_json::to_string(&Layout {
        windows: vec![thurm_proto::WindowLayout {
            tabs: vec![thurm_proto::TabLayout {
                title: Some("two".into()),
                root: thurm_proto::LayoutNode::local(pane),
                focused: pane,
                zoomed: None,
                handoff: None,
                wall: None,
                floating: Vec::new(),
                floating_hidden: false,
                pinned: false,
                muted: false,
                unread: false,
                floating_browsers: Vec::new(),
                focused_browser: None,
                zoomed_browser: None,
                floating_plugin_blocks: Vec::new(),
                focused_plugin_block: None,
                zoomed_plugin_block: None,
                floating_order: Vec::new(),
                focused_plugin_block_host: None,
                zoomed_plugin_block_host: None,
            }],
            workspace: 1,
            ..Default::default()
        }],
        ..Default::default()
    })
    .unwrap();
    let Response::LayoutUpdate { applied, rev, .. } = daemon
        .dispatch(
            &client_b,
            Request::SetLayoutIfMatch {
                json: layout_v2,
                expected_rev: 1,
            },
        )
        .unwrap()
    else {
        panic!("expected LayoutUpdate");
    };
    assert!(applied);
    assert_eq!(rev, 2);

    // Stale Client A write with expected_rev = 1 is rejected without clobbering v2!
    let Response::LayoutUpdate { applied, rev, json } = daemon
        .dispatch(
            &client_a,
            Request::SetLayoutIfMatch {
                json: layout_v1,
                expected_rev: 1,
            },
        )
        .unwrap()
    else {
        panic!("expected LayoutUpdate");
    };
    assert!(!applied);
    assert_eq!(rev, 2);
    let current_json = json.expect("conflict returns current sanitized layout");
    let current: Layout = serde_json::from_str(&current_json).unwrap();
    assert_eq!(current.windows[0].tabs[0].title.as_deref(), Some("two"));

    // Legacy SetLayout still bumps revision and suppresses self-echo.
    while rx_a.try_recv().is_ok() {}
    while rx_b.try_recv().is_ok() {}
    let layout_v3 = serde_json::to_string(&Layout {
        windows: vec![thurm_proto::WindowLayout {
            tabs: vec![thurm_proto::TabLayout {
                title: Some("three".into()),
                root: thurm_proto::LayoutNode::local(pane),
                focused: pane,
                zoomed: None,
                handoff: None,
                wall: None,
                floating: Vec::new(),
                floating_hidden: false,
                pinned: false,
                muted: false,
                unread: false,
                floating_browsers: Vec::new(),
                focused_browser: None,
                zoomed_browser: None,
                floating_plugin_blocks: Vec::new(),
                focused_plugin_block: None,
                zoomed_plugin_block: None,
                floating_order: Vec::new(),
                focused_plugin_block_host: None,
                zoomed_plugin_block_host: None,
            }],
            workspace: 1,
            ..Default::default()
        }],
        ..Default::default()
    })
    .unwrap();
    daemon
        .dispatch(&client_b, Request::SetLayout { json: layout_v3 })
        .unwrap();
    let Response::LayoutVersioned { json, rev } = daemon
        .dispatch(&client_a, Request::GetLayoutVersioned)
        .unwrap()
    else {
        panic!("expected LayoutVersioned");
    };
    assert_eq!(rev, 3);
    let restored: Layout = serde_json::from_str(&json.unwrap()).unwrap();
    assert_eq!(restored.windows[0].tabs[0].title.as_deref(), Some("three"));

    daemon.close_pane(pane);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn handoff_and_restore_advance_layout_revision_past_stale_cas() {
    let dir = std::env::temp_dir().join(format!("thurm-layout-rev-handoff-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);

    let d1 = Daemon::new(
        Config::default(),
        dir.join("s1.sock"),
        dir.join("state1"),
        Arc::new(AtomicBool::new(false)),
    );
    let (c1, _rx1) = d1.add_client();
    d1.dispatch(
        &c1,
        Request::Hello {
            client: "mac".into(),
            version: PROTOCOL_VERSION,
            ui: true,
            capabilities: vec![thurm_proto::CAP_LAYOUT_SYNC.into()],
        },
    )
    .unwrap();
    let Response::LayoutUpdate { applied, rev, .. } = d1
        .dispatch(
            &c1,
            Request::SetLayoutIfMatch {
                json: r#"{"windows":[]}"#.into(),
                expected_rev: 0,
            },
        )
        .unwrap()
    else {
        panic!("expected LayoutUpdate");
    };
    assert!(applied);
    assert_eq!(rev, 1);

    // Handoff into d2: adopted layout revision must advance strictly past rev 1 so a stale
    // client holding rev 1 from before the upgrade cannot overwrite via CAS.
    let handoff = d1.handoff(0, false, None);
    assert_eq!(handoff.layout_rev, 1);

    let d2 = Daemon::new(
        Config::default(),
        dir.join("s2.sock"),
        dir.join("state2"),
        Arc::new(AtomicBool::new(false)),
    );
    d2.adopt(handoff);
    let (c2, _rx2) = d2.add_client();
    let Response::LayoutVersioned {
        rev: adopted_rev, ..
    } = d2.dispatch(&c2, Request::GetLayoutVersioned).unwrap()
    else {
        panic!("expected LayoutVersioned");
    };
    assert!(
        adopted_rev > 1,
        "adopted revision must exceed pre-upgrade rev 1 (got {adopted_rev})"
    );
    let Response::LayoutUpdate {
        applied: stale_applied,
        rev: current_rev,
        ..
    } = d2
        .dispatch(
            &c2,
            Request::SetLayoutIfMatch {
                json: r#"{"windows":[],"workspaces":[]}"#.into(),
                expected_rev: 1,
            },
        )
        .unwrap()
    else {
        panic!("expected LayoutUpdate");
    };
    assert!(
        !stale_applied,
        "stale expected_rev=1 must fail after upgrade"
    );
    assert_eq!(current_rev, adopted_rev);

    // Session snapshot restore into d3 must also start strictly above rev 1.
    let snap_dir = dir.join("state3");
    let d3 = Daemon::new(
        Config::default(),
        dir.join("s3.sock"),
        snap_dir,
        Arc::new(AtomicBool::new(false)),
    );
    *d3.layout.lock() = LayoutStore {
        json: Some(r#"{"windows":[]}"#.into()),
        rev: 1,
    };
    d3.save_session_now().unwrap();
    drop(d3);

    let d4 = Daemon::new(
        Config::default(),
        dir.join("s3.sock"),
        dir.join("state3"),
        Arc::new(AtomicBool::new(false)),
    );
    d4.restore_session();
    let (c4, _rx4) = d4.add_client();
    let Response::LayoutVersioned {
        rev: restored_rev, ..
    } = d4.dispatch(&c4, Request::GetLayoutVersioned).unwrap()
    else {
        panic!("expected LayoutVersioned");
    };
    assert!(
        restored_rev > 1,
        "restored revision must exceed stale rev 1 (got {restored_rev})"
    );
    let Response::LayoutUpdate {
        applied: stale_restore_applied,
        ..
    } = d4
        .dispatch(
            &c4,
            Request::SetLayoutIfMatch {
                json: r#"{"windows":[],"workspaces":[]}"#.into(),
                expected_rev: 1,
            },
        )
        .unwrap()
    else {
        panic!("expected LayoutUpdate");
    };
    assert!(
        !stale_restore_applied,
        "stale expected_rev=1 must fail after session restore"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn create_pane_broadcasts_pane_info_to_ui_and_mobile() {
    let dir = test_dir("create-pane-info-broadcast");
    let daemon = Daemon::new(
        Config::default(),
        dir.join("s.sock"),
        dir.join("state"),
        Arc::new(AtomicBool::new(false)),
    );
    let (ui_client, ui_rx) = daemon.add_client();
    ui_client.ui.store(true, Ordering::Relaxed);
    let (mobile_client, mobile_rx) = daemon.add_client();
    mobile_client.mobile.store(true, Ordering::Relaxed);
    mobile_client.agent_activity.store(true, Ordering::Relaxed);
    let (_plain_client, plain_rx) = daemon.add_client();

    let pane = daemon
        .create_pane(
            CreatePane {
                command: Some(vec!["sh".into(), "-c".into(), "sleep 5".into()]),
                ..Default::default()
            },
            None,
        )
        .expect("create_pane");

    let ui_ev = ui_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("ui event");
    assert!(
        matches!(ui_ev, ServerMessage::Event(Event::PaneInfo(ref info)) if info.id == pane),
        "expected Event::PaneInfo({pane}), got {ui_ev:?}"
    );
    let mobile_ev = mobile_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("mobile event");
    assert!(
        matches!(
            mobile_ev,
            ServerMessage::Event(Event::PaneActivity(ref act)) if act.info.id == pane
        ),
        "expected Event::PaneActivity({pane}), got {mobile_ev:?}"
    );
    assert!(
        plain_rx.try_recv().is_err(),
        "plain client without ui/mobile/state_events must not receive ui_only PaneInfo"
    );

    daemon.close_pane(pane);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn subscribe_offloads_pending_attach_commit_without_blocking_subsequent_requests() {
    let dir = test_dir("subscribe-offload");
    let daemon = Daemon::new(
        Config::default(),
        dir.join("s.sock"),
        dir.join("state"),
        Arc::new(AtomicBool::new(false)),
    );
    let (client, rx) = daemon.add_client();
    let pane = daemon
        .create_pane(
            CreatePane {
                command: Some(vec!["sh".into(), "-c".into(), "sleep 5".into()]),
                ..Default::default()
            },
            None,
        )
        .expect("create_pane");
    while rx.try_recv().is_ok() {}

    // Occupy every worker slot in `request_pool` (capacity 32) behind a barrier so any
    // task submitted for `PendingAttach::commit()` stays queued until released.
    let (entered_tx, entered_rx) = crossbeam_channel::unbounded();
    let gate = Arc::new((Mutex::new(false), Condvar::new()));
    for _ in 0..32 {
        let entered_tx = entered_tx.clone();
        let gate = gate.clone();
        daemon
            .request_pool
            .try_submit(move || {
                let _ = entered_tx.send(());
                let (mu, cv) = &*gate;
                let mut open = mu.lock();
                while !*open {
                    cv.wait(&mut open);
                }
            })
            .expect("occupy request_pool");
    }
    for _ in 0..32 {
        entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    }

    // `Daemon::handle` must return immediately without blocking on `PendingAttach::commit()`,
    // allowing a subsequent `Request::Ping` on the same client reader to reply immediately.
    daemon.handle(&client, 10, Request::Subscribe { pane });
    daemon.handle(&client, 11, Request::Ping);

    let ping_reply = rx
        .recv_timeout(Duration::from_secs(1))
        .expect("Ping must reply while Subscribe commit is queued off-reader");
    assert!(matches!(
        ping_reply,
        ServerMessage::Response {
            id: 11,
            result: Ok(Response::Ok)
        }
    ));

    // Release the barrier and verify Subscribe finishes committing Attach + Response::Ok.
    {
        let (mu, cv) = &*gate;
        *mu.lock() = true;
        cv.notify_all();
    }
    let mut saw_attach = false;
    let mut saw_sub_ok = false;
    let deadline = Instant::now() + Duration::from_secs(3);
    while !(saw_attach && saw_sub_ok) && Instant::now() < deadline {
        if let Ok(msg) = rx.recv_timeout(Duration::from_millis(200)) {
            match msg {
                ServerMessage::Event(Event::Attach { pane: p, .. }) if p == pane => {
                    saw_attach = true;
                }
                ServerMessage::Response {
                    id: 10,
                    result: Ok(Response::Ok),
                } => saw_sub_ok = true,
                _ => {}
            }
        }
    }
    assert!(saw_attach, "expected Event::Attach for pane {pane}");
    assert!(saw_sub_ok, "expected Response::Ok for Subscribe");
}

#[test]
fn pane_titles_opt_in_preserves_shell_title_without_spamming_legacy_clients() {
    let dir = std::env::temp_dir().join(format!("thurm-pane-titles-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let daemon = Daemon::new(
        Config::default(),
        dir.join("d.sock"),
        dir.join("state"),
        Arc::new(AtomicBool::new(false)),
    );
    let (legacy, rx_legacy) = daemon.add_client();
    legacy.ui.store(true, Ordering::Relaxed);
    let (activity, rx_activity) = daemon.add_client();
    activity.mobile.store(true, Ordering::Relaxed);
    activity.agent_activity.store(true, Ordering::Relaxed);
    let (titles, rx_titles) = daemon.add_client();
    titles.mobile.store(true, Ordering::Relaxed);
    titles.agent_activity.store(true, Ordering::Relaxed);
    titles.pane_titles.store(true, Ordering::Relaxed);

    let Response::PaneCreated { pane } = daemon
        .dispatch(
            &legacy,
            Request::CreatePane(CreatePane {
                command: Some(vec!["/bin/cat".into()]),
                cwd: Some(dir.to_string_lossy().into_owned()),
                ..Default::default()
            }),
        )
        .unwrap()
    else {
        panic!("expected PaneCreated");
    };
    let p = daemon.pane(pane).unwrap();
    {
        let mut st = p.state.lock();
        st.info.title = "Fix login bug".into();
        st.info.agent = Some(AgentState {
            updated_at_ms: Some(1_700_000_000_123),
            status_since_ms: None,
            name: "Claude Code".into(),
            kind: "claude".into(),
            status: AgentStatus::Working,
            session_id: None,
            message: None,
            turn_ms: None,
            turns: 1,
            hooked: true,
            permission: None,
            topic: Some("Fix login bug".into()),
        });
        st.shell_title = Some("◑ Fix login bug".into());
    }

    assert!(matches!(
        daemon.dispatch(&legacy, Request::ListPanes).unwrap(),
        Response::Panes(v) if v.len() == 1 && v[0].title == "Fix login bug"
    ));
    assert!(matches!(
        daemon.dispatch(&activity, Request::ListPanes).unwrap(),
        Response::Panes(v) if v.len() == 1
    ));
    match daemon.dispatch(&titles, Request::ListPanes).unwrap() {
        Response::PanesWithTitles(v) => {
            assert_eq!(v.len(), 1);
            assert_eq!(v[0].info.title, "Fix login bug");
            assert_eq!(v[0].shell_title.as_deref(), Some("◑ Fix login bug"));
            assert_eq!(v[0].updated_at_ms, Some(1_700_000_000_123));
        }
        other => panic!("expected PanesWithTitles, got {other:?}"),
    }

    while rx_legacy.try_recv().is_ok() {}
    while rx_activity.try_recv().is_ok() {}
    while rx_titles.try_recv().is_ok() {}

    // 1. Full PaneInfo broadcast routes PaneTitles -> titles, PaneActivity -> activity, PaneInfo -> legacy.
    {
        let mut st = p.state.lock();
        daemon.broadcast_pane_info(&mut st, true);
    }
    assert!(matches!(
        rx_legacy.try_recv().unwrap(),
        ServerMessage::Event(Event::PaneInfo(ref i)) if i.id == pane
    ));
    assert!(matches!(
        rx_activity.try_recv().unwrap(),
        ServerMessage::Event(Event::PaneActivity(ref a)) if a.info.id == pane
    ));
    match rx_titles.try_recv().unwrap() {
        ServerMessage::Event(Event::PaneTitles(pt)) => {
            assert_eq!(pt.info.title, "Fix login bug");
            assert_eq!(pt.shell_title.as_deref(), Some("◑ Fix login bug"));
        }
        other => panic!("expected Event::PaneTitles, got {other:?}"),
    }

    // 2. Shell-title-only Event::PaneTitles must NOT notify legacy/activity clients or bump state_notify.
    let notify_before = daemon.state_notify.snapshot();
    let only_shell = {
        let mut st = p.state.lock();
        st.shell_title = Some("◓ Fix login bug".into());
        Outgoing::pane_titles(&mut st)
    };
    daemon.broadcast_outgoing(only_shell, true);
    assert_eq!(
        daemon.state_notify.snapshot(),
        notify_before,
        "shell_title-only broadcast must not wake state_notify"
    );
    assert!(
        rx_legacy.try_recv().is_err(),
        "legacy client must not receive shell-title-only event"
    );
    assert!(
        rx_activity.try_recv().is_err(),
        "activity client must not receive shell-title-only event"
    );
    match rx_titles.try_recv().unwrap() {
        ServerMessage::Event(Event::PaneTitles(pt)) => {
            assert_eq!(pt.shell_title.as_deref(), Some("◓ Fix login bug"));
        }
        other => panic!("expected Event::PaneTitles, got {other:?}"),
    }

    daemon.close_pane(pane);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn subscribed_pane_large_attach_and_followup_output_stay_in_normal_lane() {
    let dir = test_dir("subscribed-normal-lane");
    let daemon = Daemon::new(
        Config::default(),
        dir.join("s.sock"),
        dir.join("state"),
        Arc::new(AtomicBool::new(false)),
    );
    let (client, rx) = daemon.add_client();
    let pane2 = daemon
        .create_pane(
            CreatePane {
                command: Some(vec!["sh".into(), "-c".into(), "sleep 5".into()]),
                ..Default::default()
            },
            None,
        )
        .expect("pane2");

    // Client has no foreground pane (`focused`/`owned`/`attached`), and queues unrelated Bulk traffic.
    client.send(ServerMessage::Event(Event::ClipboardStore {
        pane: pane2,
        text: "b".repeat(80 * 1024),
    }));

    // With no foreground pane, subscribing to pane2 marks it active in `active_panes` so even a
    // > 64 KiB Attach and follow-up Output go to Lane::Normal (ahead of ClipboardStore in Lane::Bulk).
    daemon
        .prepare_subscribe(&client, pane2, None)
        .expect("prepare_subscribe")
        .expect("pending attach")
        .commit();
    client.send(ServerMessage::Event(Event::Attach {
        pane: pane2,
        size: PaneSize::default(),
        state: vec![b'x'; 80 * 1024],
    }));
    client.send(ServerMessage::Event(Event::Output {
        pane: pane2,
        data: b"live-after-attach".to_vec(),
    }));
    client.send(ServerMessage::Response {
        id: 99,
        result: Ok(Response::Ok),
    });

    let mut order = Vec::new();
    while let Ok(msg) = rx.try_recv() {
        match msg {
            ServerMessage::Response { id: 99, .. } => order.push("resp99"),
            ServerMessage::Event(Event::Attach { pane, state, .. })
                if pane == pane2 && state.len() >= 80 * 1024 =>
            {
                order.push("attach_large")
            }
            ServerMessage::Event(Event::Output { pane, .. }) if pane == pane2 => {
                order.push("output2")
            }
            ServerMessage::Event(Event::ClipboardStore { .. }) => order.push("bulk_clip"),
            _ => {}
        }
    }
    let idx_resp = order.iter().position(|&x| x == "resp99").unwrap();
    let idx_attach = order.iter().position(|&x| x == "attach_large").unwrap();
    let idx_output = order.iter().position(|&x| x == "output2").unwrap();
    let idx_bulk = order.iter().position(|&x| x == "bulk_clip").unwrap();
    assert!(idx_resp < idx_attach, "High must preempt Normal: {order:?}");
    assert!(
        idx_attach < idx_output,
        "Attach must precede Output: {order:?}"
    );
    assert!(
        idx_output < idx_bulk,
        "Subscribed pane Normal traffic must precede Bulk clipboard: {order:?}"
    );

    // Unsubscribe removes pane2 from active_panes.
    daemon
        .dispatch(&client, Request::Unsubscribe { pane: pane2 })
        .unwrap();
    assert_eq!(client.active_flags(pane2), (false, true));

    daemon.close_pane(pane2);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn background_subscribed_panes_route_to_bulk_when_foreground_pane_exists() {
    let dir = test_dir("background-subscribed-bulk");
    let daemon = Daemon::new(
        Config::default(),
        dir.join("s.sock"),
        dir.join("state"),
        Arc::new(AtomicBool::new(false)),
    );
    let (client, rx) = daemon.add_client();
    let make_pane = |label: &str| {
        daemon
            .create_pane(
                CreatePane {
                    command: Some(vec!["sh".into(), "-c".into(), "sleep 5".into()]),
                    ..Default::default()
                },
                None,
            )
            .expect(label)
    };
    let pane1 = make_pane("pane1");
    let pane2 = make_pane("pane2");
    let pane3 = make_pane("pane3");

    for p in [pane1, pane2, pane3] {
        daemon
            .prepare_subscribe(&client, p, None)
            .expect("prepare_subscribe")
            .expect("pending attach")
            .commit();
    }
    while rx.try_recv().is_ok() {}

    let info1 = daemon.pane(pane1).unwrap().state.lock().info.clone();
    let info2 = daemon.pane(pane2).unwrap().state.lock().info.clone();
    let info3 = daemon.pane(pane3).unwrap().state.lock().info.clone();

    // Case A: Focused pane1 + background subscribed pane2/pane3.
    client.set_focus(pane1, true);
    assert_eq!(client.active_flags(pane1), (true, false));
    assert_eq!(client.active_flags(pane2), (false, false));
    assert_eq!(client.active_flags(pane3), (false, false));

    // Queue a burst (> CLIENT_NORMAL_BURST_FRAMES and > CLIENT_NORMAL_BURST_BYTES) on pane2/pane3
    // BEFORE pane1 echo and a High response.
    client.send(ServerMessage::Event(Event::Attach {
        pane: pane2,
        size: PaneSize::default(),
        state: vec![b'a'; 128 * 1024],
    }));
    for i in 0..10 {
        let p = if i % 2 == 0 { pane2 } else { pane3 };
        client.send(ServerMessage::Event(Event::Output {
            pane: p,
            data: vec![b'b'; 64 * 1024],
        }));
    }
    client.send(ServerMessage::Event(Event::AttachDelta {
        pane: pane3,
        seq: 1,
        data: b"delta-bg".to_vec(),
    }));
    client.send(ServerMessage::Event(Event::PaneInfo(info2.clone())));
    client.send(ServerMessage::Event(Event::PaneActivity(
        thurm_proto::PaneActivity::from(info2.clone()),
    )));
    client.send(ServerMessage::Event(Event::PaneTitles(
        thurm_proto::PaneTitles::from_info(info3.clone(), Some("bg-title".into())),
    )));

    // Enqueue active pane1 traffic and a High-lane Response afterward.
    client.send(ServerMessage::Event(Event::Output {
        pane: pane1,
        data: b"active-echo".to_vec(),
    }));
    client.send(ServerMessage::Event(Event::PaneInfo(info1.clone())));
    client.send(ServerMessage::Event(Event::PaneTitles(
        thurm_proto::PaneTitles::from_info(info1.clone(), Some("fg-title".into())),
    )));
    client.send(ServerMessage::Response {
        id: 101,
        result: Ok(Response::Ok),
    });

    let mut batch = Vec::new();
    assert!(rx.pop_batch(&mut batch, 64));
    let mut tags = Vec::new();
    for msg in &batch {
        match msg {
            ServerMessage::Response { id: 101, .. } => tags.push("high_resp"),
            ServerMessage::Event(Event::Output { pane, .. }) if *pane == pane1 => {
                tags.push("fg_out")
            }
            ServerMessage::Event(Event::PaneInfo(i)) if i.id == pane1 => tags.push("fg_info"),
            ServerMessage::Event(Event::PaneTitles(pt)) if pt.info.id == pane1 => {
                tags.push("fg_titles")
            }
            ServerMessage::Event(Event::Output { pane, .. })
            | ServerMessage::Event(Event::Attach { pane, .. })
            | ServerMessage::Event(Event::AttachDelta { pane, .. })
                if *pane == pane2 || *pane == pane3 =>
            {
                tags.push("bg_stream")
            }
            ServerMessage::Event(Event::PaneInfo(i)) if i.id == pane2 => tags.push("bg_info"),
            ServerMessage::Event(Event::PaneActivity(a)) if a.info.id == pane2 => {
                tags.push("bg_activity")
            }
            ServerMessage::Event(Event::PaneTitles(pt)) if pt.info.id == pane3 => {
                tags.push("bg_titles")
            }
            _ => {}
        }
    }
    let idx_high = tags.iter().position(|&t| t == "high_resp").unwrap();
    let idx_fg_out = tags.iter().position(|&t| t == "fg_out").unwrap();
    let idx_fg_info = tags.iter().position(|&t| t == "fg_info").unwrap();
    let idx_fg_titles = tags.iter().position(|&t| t == "fg_titles").unwrap();
    let idx_first_bg = tags
        .iter()
        .position(|&t| t.starts_with("bg_"))
        .expect("background bulk items");
    assert!(idx_high < idx_fg_out, "High must precede Normal: {tags:?}");
    assert!(
        idx_fg_out < idx_first_bg && idx_fg_info < idx_first_bg && idx_fg_titles < idx_first_bg,
        "Active pane1 Normal frames must preempt background Bulk burst: {tags:?}"
    );

    // Drain remaining Case A Bulk batches before testing Case B.
    while rx.try_recv().is_ok() {}

    // Case B: Owned multi-pane split (pane1, pane2) + background subscribed pane3.
    client.add_owned(&[pane1, pane2]);
    assert_eq!(client.active_flags(pane1), (true, false));
    assert_eq!(client.active_flags(pane2), (true, false));
    assert_eq!(client.active_flags(pane3), (false, false));

    client.send(ServerMessage::Event(Event::Output {
        pane: pane3,
        data: b"bg-pane3".to_vec(),
    }));
    client.send(ServerMessage::Event(Event::Output {
        pane: pane2,
        data: b"owned-pane2".to_vec(),
    }));
    assert!(rx.pop_batch(&mut batch, 16));
    let split_order: Vec<PaneId> = batch
        .iter()
        .filter_map(|m| match m {
            ServerMessage::Event(Event::Output { pane, .. }) => Some(*pane),
            _ => None,
        })
        .collect();
    assert_eq!(split_order, vec![pane2, pane3]);

    // Case C: Promotion & demotion preserve per-pane Bulk FIFO via `bulk_pane_counts`.
    client.send(ServerMessage::Event(Event::Output {
        pane: pane3,
        data: b"bulk-1".to_vec(),
    }));
    client.send(ServerMessage::Event(Event::AttachDelta {
        pane: pane3,
        seq: 2,
        data: b"bulk-2".to_vec(),
    }));
    // Promote pane3 to focused & owned while demoting pane1 to subscribed-only.
    client.set_focus(pane3, true);
    client.add_owned(&[pane3]);
    client.remove_owned(&[pane1]);
    assert_eq!(client.active_flags(pane3), (true, false));
    assert_eq!(client.active_flags(pane1), (false, false));

    // Stream frame sent right after promotion must stay behind pane3's queued Bulk items.
    client.send(ServerMessage::Event(Event::Output {
        pane: pane3,
        data: b"post-promote".to_vec(),
    }));
    client.send(ServerMessage::Event(Event::Output {
        pane: pane1,
        data: b"demoted-1".to_vec(),
    }));
    assert!(rx.pop_batch(&mut batch, 16));
    let promo_seq: Vec<&[u8]> = batch
        .iter()
        .filter_map(|m| match m {
            ServerMessage::Event(Event::Output { pane, data }) if *pane == pane3 => {
                Some(data.as_slice())
            }
            ServerMessage::Event(Event::AttachDelta { pane, data, .. }) if *pane == pane3 => {
                Some(data.as_slice())
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        promo_seq,
        vec![
            b"bulk-1".as_slice(),
            b"bulk-2".as_slice(),
            b"post-promote".as_slice()
        ],
        "Promoted pane must preserve FIFO order behind already-queued Bulk items"
    );

    // Once pane3's bulk_pane_counts reaches 0, pane3 preempts demoted pane1 in Normal lane.
    client.send(ServerMessage::Event(Event::Output {
        pane: pane1,
        data: b"demoted-2".to_vec(),
    }));
    client.send(ServerMessage::Event(Event::Output {
        pane: pane3,
        data: b"normal-now".to_vec(),
    }));
    assert!(rx.pop_batch(&mut batch, 16));
    let steady_order: Vec<PaneId> = batch
        .iter()
        .filter_map(|m| match m {
            ServerMessage::Event(Event::Output { pane, .. }) => Some(*pane),
            _ => None,
        })
        .collect();
    assert_eq!(steady_order, vec![pane3, pane1]);

    // Case D: Clearing focus and owned restores subscribed pane fallback; Unsubscribe/PaneClosed clean up.
    client.set_focus(pane3, false);
    client.remove_owned(&[]);
    assert_eq!(client.active_flags(pane3), (true, false));
    assert_eq!(client.active_flags(pane1), (true, false));

    daemon
        .dispatch(&client, Request::Unsubscribe { pane: pane1 })
        .unwrap();
    assert_eq!(client.active_flags(pane1), (false, false));

    daemon.close_pane(pane2);
    daemon.close_pane(pane3);
    assert_eq!(client.active_flags(pane2), (false, true));
    assert_eq!(client.active_flags(pane3), (false, true));

    daemon.close_pane(pane1);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn mobile_ext_ui_and_forwards_denied_for_untrusted_local_socket_when_trust_env_off() {
    let dir =
        std::env::temp_dir().join(format!("thurm-mobile-ext-untrusted-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let daemon = Daemon::new(
        Config::default(),
        dir.join("s.sock"),
        dir.join("state"),
        Arc::new(AtomicBool::new(false)),
    );

    let (local_mobile, _rx) = daemon.add_client();
    let (s, _peer) = std::os::unix::net::UnixStream::pair().unwrap();
    *local_mobile.socket.lock() = Some(s);
    *local_mobile.peer_pid.lock() = Some(std::process::id());
    *local_mobile.principal.lock() = Some(thurm_proto::Principal {
        kind: thurm_proto::PrincipalKind::Peer,
        uid: Some(unsafe { libc::getuid() }),
        display: "local".into(),
        ..Default::default()
    });
    local_mobile.mobile.store(true, Ordering::Relaxed);
    assert!(!local_mobile.is_trusted_mobile_ui_with(false, |_| false));
    if !ext::unverified_ui_allowed() {
        daemon
            .dispatch(
                &local_mobile,
                Request::Hello {
                    client: "untrusted-local-mobile".into(),
                    version: PROTOCOL_VERSION,
                    ui: false,
                    capabilities: vec![
                        thurm_proto::CAP_MOBILE.into(),
                        thurm_proto::CAP_MOBILE_EXT_UI.into(),
                        thurm_proto::CAP_MOBILE_EXT_FORWARDS.into(),
                    ],
                },
            )
            .unwrap();
        assert!(!local_mobile.mobile_ext_ui.load(Ordering::Relaxed));
        assert!(!local_mobile.mobile_ext_forwards.load(Ordering::Relaxed));
        assert!(!local_mobile.ext_ui.load(Ordering::Relaxed));
        assert!(!local_mobile.ext_forwards.load(Ordering::Relaxed));
        assert!(!daemon.has_ui_clients());
    } else {
        eprintln!(
            "skipping live Hello dispatch assertion because ext::unverified_ui_allowed() is true"
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn mobile_ext_ui_and_forwards_allowed_for_tailscale_principal_without_setting_ui_or_ext_ui() {
    let dir = std::env::temp_dir().join(format!("thurm-mobile-ext-tailnet-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let daemon = Daemon::new(
        Config::default(),
        dir.join("s.sock"),
        dir.join("state"),
        Arc::new(AtomicBool::new(false)),
    );

    let (mobile, _rx) = daemon.add_client();
    *mobile.principal.lock() = Some(thurm_proto::Principal {
        kind: thurm_proto::PrincipalKind::Tailscale,
        display: "user@example.com".into(),
        ..Default::default()
    });
    let resp = daemon
        .dispatch(
            &mobile,
            Request::Hello {
                client: "ios-tailnet".into(),
                version: PROTOCOL_VERSION,
                ui: false,
                capabilities: vec![
                    thurm_proto::CAP_MOBILE.into(),
                    thurm_proto::CAP_MOBILE_EXT_UI.into(),
                    thurm_proto::CAP_MOBILE_EXT_FORWARDS.into(),
                ],
            },
        )
        .unwrap();
    let Response::Hello { capabilities, .. } = resp else {
        panic!("expected Response::Hello, got {resp:?}");
    };
    assert!(
        capabilities
            .iter()
            .any(|c| c == thurm_proto::CAP_MOBILE_EXT_UI)
    );
    assert!(
        capabilities
            .iter()
            .any(|c| c == thurm_proto::CAP_MOBILE_EXT_FORWARDS)
    );
    assert!(mobile.mobile.load(Ordering::Relaxed));
    assert!(mobile.mobile_ext_ui.load(Ordering::Relaxed));
    assert!(mobile.mobile_ext_forwards.load(Ordering::Relaxed));
    assert!(!mobile.ui.load(Ordering::Relaxed));
    assert!(!mobile.ext_ui.load(Ordering::Relaxed));
    assert!(!mobile.ext_forwards.load(Ordering::Relaxed));
    assert!(!daemon.has_ui_clients());

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn legacy_mobile_without_opt_in_caps_gets_no_ext_ui_or_forwards() {
    let dir = std::env::temp_dir().join(format!("thurm-mobile-ext-legacy-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let daemon = Daemon::new(
        Config::default(),
        dir.join("s.sock"),
        dir.join("state"),
        Arc::new(AtomicBool::new(false)),
    );

    let (legacy, _rx) = daemon.add_client();
    *legacy.principal.lock() = Some(thurm_proto::Principal {
        kind: thurm_proto::PrincipalKind::Tailscale,
        display: "user@example.com".into(),
        ..Default::default()
    });
    daemon
        .dispatch(
            &legacy,
            Request::Hello {
                client: "legacy-mobile".into(),
                version: PROTOCOL_VERSION,
                ui: true,
                capabilities: vec![
                    thurm_proto::CAP_MOBILE.into(),
                    thurm_proto::CAP_EXT.into(),
                    thurm_proto::CAP_EXT_UI.into(),
                    thurm_proto::CAP_EXT_FORWARDS.into(),
                ],
            },
        )
        .unwrap();
    assert!(!legacy.mobile_ext_ui.load(Ordering::Relaxed));
    assert!(!legacy.mobile_ext_forwards.load(Ordering::Relaxed));
    assert!(!legacy.ext_ui.load(Ordering::Relaxed));
    assert!(!legacy.ext_forwards.load(Ordering::Relaxed));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn remote_ext_ui_fails_closed_for_untrusted_and_non_passive_peers() {
    let dir = std::env::temp_dir().join(format!(
        "thurm-remote-ext-ui-trust-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    let daemon = Daemon::new(
        Config::default(),
        dir.join("s.sock"),
        dir.join("state"),
        Arc::new(AtomicBool::new(false)),
    );

    // Local non-SSH peer claiming CAP_REMOTE_EXT_UI without THURM_TRUST_UI_CLIENTS is denied.
    let (local_fake, _rx) = daemon.add_client();
    local_fake.ui.store(true, Ordering::Relaxed);
    local_fake.passive_ui.store(true, Ordering::Relaxed);
    *local_fake.peer_pid.lock() = Some(std::process::id());
    *local_fake.principal.lock() = Some(thurm_proto::Principal {
        kind: thurm_proto::PrincipalKind::Peer,
        uid: Some(unsafe { libc::getuid() }),
        display: "local".into(),
        ..Default::default()
    });
    assert!(!local_fake.is_trusted_remote_desktop_ui_with(false, |_| false));
    assert!(local_fake.is_trusted_remote_desktop_ui_with(true, |_| false));

    // Tailscale peer with unknown peer_pid fails closed even if helper closure returns true.
    let (ts_no_pid, _rx2) = daemon.add_client();
    ts_no_pid.ui.store(true, Ordering::Relaxed);
    ts_no_pid.passive_ui.store(true, Ordering::Relaxed);
    *ts_no_pid.principal.lock() = Some(thurm_proto::Principal {
        kind: thurm_proto::PrincipalKind::Tailscale,
        display: "user@example.com".into(),
        ..Default::default()
    });
    assert!(!ts_no_pid.is_trusted_remote_desktop_ui_with(false, |_| true));

    // Tailscale peer with mismatched pid fails closed; matching helper pid is trusted.
    *ts_no_pid.peer_pid.lock() = Some(9999);
    assert!(!ts_no_pid.is_trusted_remote_desktop_ui_with(false, |pid| pid == 4242));
    *ts_no_pid.peer_pid.lock() = Some(4242);
    assert!(ts_no_pid.is_trusted_remote_desktop_ui_with(false, |pid| pid == 4242));

    // Non-passive or mobile clients never qualify as remote desktop UI.
    ts_no_pid.passive_ui.store(false, Ordering::Relaxed);
    assert!(!ts_no_pid.is_trusted_remote_desktop_ui_with(true, |_| true));
    ts_no_pid.passive_ui.store(true, Ordering::Relaxed);
    ts_no_pid.mobile.store(true, Ordering::Relaxed);
    assert!(!ts_no_pid.is_trusted_remote_desktop_ui_with(true, |_| true));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn remote_ext_ui_cannot_invoke_local_desktop_app_actions() {
    let dir = std::env::temp_dir().join(format!(
        "thurm-remote-ext-ui-no-app-action-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    let daemon = Daemon::new(
        Config::default(),
        dir.join("s.sock"),
        dir.join("state"),
        Arc::new(AtomicBool::new(false)),
    );

    // Local desktop app registers an app action.
    let (local_app, _rx_app) = daemon.add_client();
    *local_app.name.lock() = "Thurm.app".into();
    local_app.ui.store(true, Ordering::Relaxed);
    local_app.ext.store(true, Ordering::Relaxed);
    local_app.ext_ui.store(true, Ordering::Relaxed);
    daemon
        .ext_call(
            &local_app,
            thurm_proto::ext::method::ACTIONS_REGISTER,
            serde_json::json!({
                "actions": [{ "name": "quit_app", "title": "Quit" }]
            }),
        )
        .unwrap();

    // Remote desktop UI over Tailscale can list actions, but cannot invoke local desktop actions
    // or mutate plugins.
    let (remote_app, _rx_remote) = daemon.add_client();
    remote_app.ui.store(true, Ordering::Relaxed);
    remote_app.passive_ui.store(true, Ordering::Relaxed);
    remote_app.ext.store(true, Ordering::Relaxed);
    remote_app.remote_ext_ui.store(true, Ordering::Relaxed);
    *remote_app.principal.lock() = Some(thurm_proto::Principal {
        kind: thurm_proto::PrincipalKind::Tailscale,
        display: "user@example.com".into(),
        ..Default::default()
    });
    let err = daemon
        .ext_call(
            &remote_app,
            thurm_proto::ext::method::ACTIONS_RUN,
            serde_json::json!({ "name": "quit_app" }),
        )
        .unwrap_err();
    assert!(err.contains("cannot be run remotely"), "{err}");

    for forbidden in [
        thurm_proto::ext::method::EXEC,
        thurm_proto::ext::method::SCRIPT_RUN,
        thurm_proto::ext::method::ACTIONS_REGISTER,
        thurm_proto::ext::method::PLUGINS_DISABLE,
        thurm_proto::ext::method::PANES_OPEN,
        thurm_proto::ext::method::UI_OPEN,
    ] {
        let e = daemon
            .ext_call(&remote_app, forbidden, serde_json::json!({}))
            .unwrap_err();
        assert!(e.contains("tailnet"), "{forbidden}: {e}");
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn ui_open_routes_to_last_focused_remote_client_and_rejects_legacy_null_reply() {
    let dir = std::env::temp_dir().join(format!("thurm-ui-open-routing-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let daemon = Daemon::new(
        Config::default(),
        dir.join("s.sock"),
        dir.join("state"),
        Arc::new(AtomicBool::new(false)),
    );

    // Local desktop app and remote desktop app are both connected and both show pane 42.
    let (local_app, rx_local) = daemon.add_client();
    local_app.ui.store(true, Ordering::Relaxed);
    local_app.ext.store(true, Ordering::Relaxed);
    local_app.ext_ui.store(true, Ordering::Relaxed);
    local_app.set_focus(42, true);

    let (remote_app, rx_remote) = daemon.add_client();
    remote_app.ui.store(true, Ordering::Relaxed);
    remote_app.passive_ui.store(true, Ordering::Relaxed);
    remote_app.ext.store(true, Ordering::Relaxed);
    remote_app.remote_ext_ui.store(true, Ordering::Relaxed);
    *remote_app.principal.lock() = Some(thurm_proto::Principal {
        kind: thurm_proto::PrincipalKind::Tailscale,
        display: "user@example.com".into(),
        ..Default::default()
    });
    remote_app.set_focus(42, true);

    // Remote desktop focused pane 42 most recently: `ui.open` for pane 42 must route to remote.
    daemon.focus.lock().shown_by(local_app.id, 42);
    daemon.focus.lock().shown_by(remote_app.id, 42);

    let (cli, _rx_cli) = daemon.add_client();
    cli.ext.store(true, Ordering::Relaxed);

    assert_eq!(
        daemon.open_ui_client(&cli, None, Some(42)).unwrap().id,
        remote_app.id
    );

    // Full round-trip: `ui.open` delivers UiRequest::Open to remote_app and receives its reply.
    let d1 = daemon.clone();
    let cli1 = cli.clone();
    let t1 = std::thread::spawn(move || {
        d1.ext_call(
            &cli1,
            thurm_proto::ext::method::UI_OPEN,
            serde_json::json!({
                "target": "https://example.com/pr/1",
                "pane": 42,
                "leaf": true,
            }),
        )
    });

    let msg = rx_remote
        .recv_timeout(Duration::from_secs(5))
        .expect("remote app should receive ui.open");
    assert!(
        rx_local.try_recv().is_err(),
        "local app must not receive ui.open when remote app last focused pane 42"
    );
    let ServerMessage::Event(Event::Ext { name, payload }) = msg else {
        panic!("expected Ext event, got {msg:?}");
    };
    assert_eq!(name, thurm_proto::ext::notice::UI_REQUEST);
    let req: serde_json::Value = serde_json::from_str(&payload).unwrap();
    assert_eq!(req["kind"], "open");
    assert_eq!(req["target"], "https://example.com/pr/1");
    assert_eq!(req["pane"], 42);
    assert_eq!(req["leaf"], true);

    // Remote app answers via `ui.reply` (allowed over tailnet for remote_ext_ui).
    daemon
        .ext_call(
            &remote_app,
            thurm_proto::ext::method::UI_REPLY,
            serde_json::json!({ "id": req["id"], "result": { "opened": true } }),
        )
        .unwrap();
    assert_eq!(
        t1.join().unwrap().unwrap(),
        serde_json::json!({ "opened": true })
    );

    // Legacy app replying `null` (unknown UiRequest kind) surfaces a clear upgrade error.
    let d2 = daemon.clone();
    let cli2 = cli.clone();
    let t2 = std::thread::spawn(move || {
        d2.ext_call(
            &cli2,
            thurm_proto::ext::method::UI_OPEN,
            serde_json::json!({ "target": "https://example.com", "pane": 42 }),
        )
    });
    let msg2 = rx_remote
        .recv_timeout(Duration::from_secs(5))
        .expect("remote app should receive second ui.open");
    let ServerMessage::Event(Event::Ext { payload, .. }) = msg2 else {
        panic!("expected Ext event");
    };
    let req2: serde_json::Value = serde_json::from_str(&payload).unwrap();
    daemon
        .ext_call(
            &remote_app,
            thurm_proto::ext::method::UI_REPLY,
            serde_json::json!({ "id": req2["id"], "result": serde_json::Value::Null }),
        )
        .unwrap();
    let err = t2.join().unwrap().unwrap_err();
    assert!(err.contains("does not support ui.open"), "{err}");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn ui_client_routes_deterministically_across_focus_and_pane_toast() {
    let dir = std::env::temp_dir().join(format!("thurm-ui-client-routing-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let daemon = Daemon::new(
        Config::default(),
        dir.join("s.sock"),
        dir.join("state"),
        Arc::new(AtomicBool::new(false)),
    );

    let (mobile_a, rx_ma) = daemon.add_client();
    mobile_a.mobile.store(true, Ordering::Relaxed);
    mobile_a.mobile_ext_ui.store(true, Ordering::Relaxed);

    let (desktop_b, rx_db) = daemon.add_client();
    desktop_b.ui.store(true, Ordering::Relaxed);
    desktop_b.ext_ui.store(true, Ordering::Relaxed);

    let (mobile_c, rx_mc) = daemon.add_client();
    mobile_c.mobile.store(true, Ordering::Relaxed);
    mobile_c.mobile_ext_ui.store(true, Ordering::Relaxed);

    // None focused: unfocused desktop beats unfocused mobiles.
    assert_eq!(daemon.ui_client().unwrap().id, desktop_b.id);

    // Mobile focused while desktop unfocused: focused mobile beats unfocused desktop.
    daemon
        .focus
        .lock()
        .focus(mobile_c.id, 10, true, Instant::now());
    assert_eq!(daemon.ui_client().unwrap().id, mobile_c.id);

    // Both focused: focused desktop beats focused mobile.
    daemon
        .focus
        .lock()
        .focus(desktop_b.id, 20, true, Instant::now());
    assert_eq!(daemon.ui_client().unwrap().id, desktop_b.id);

    // Pane-targeted toast routes to the client actively focusing that pane even when desktop
    // focuses a different pane.
    mobile_a.set_focus(11, true);
    desktop_b.set_focus(20, true);
    mobile_c.set_focus(10, true);
    daemon.toast("for pane 11".into(), Some(11));

    let got_ma = rx_ma
        .try_recv()
        .expect("mobile_a should receive pane 11 toast");
    assert!(matches!(
        got_ma,
        ServerMessage::Event(Event::Ext { ref name, ref payload })
            if name == thurm_proto::ext::notice::UI_REQUEST
                && payload.contains("for pane 11")
    ));
    assert!(rx_db.try_recv().is_err());
    assert!(rx_mc.try_recv().is_err());

    // Toast for a pane nobody focuses falls back to ui_client() (focused desktop).
    daemon.toast("fallback toast".into(), Some(99));
    let got_db = rx_db
        .try_recv()
        .expect("desktop_b should receive fallback toast");
    assert!(matches!(
        got_db,
        ServerMessage::Event(Event::Ext { ref name, ref payload })
            if name == thurm_proto::ext::notice::UI_REQUEST
                && payload.contains("fallback toast")
    ));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn pop_batch_caps_bulk_bytes_per_batch_and_allows_preemption() {
    let dir = test_dir("pop-batch-bulk-cap");
    let daemon = Daemon::new(
        Config::default(),
        dir.join("s.sock"),
        dir.join("state"),
        Arc::new(AtomicBool::new(false)),
    );
    let (client, rx) = daemon.add_client();
    let make_pane = |label: &str| {
        daemon
            .create_pane(
                CreatePane {
                    command: Some(vec!["sh".into(), "-c".into(), "sleep 5".into()]),
                    ..Default::default()
                },
                None,
            )
            .expect(label)
    };
    let pane1 = make_pane("pane1");
    let pane2 = make_pane("pane2");

    for p in [pane1, pane2] {
        daemon
            .prepare_subscribe(&client, p, None)
            .expect("prepare_subscribe")
            .expect("pending attach")
            .commit();
    }
    while rx.try_recv().is_ok() {}
    client.set_focus(pane1, true);

    // 1) 64 x 256 KiB Bulk frames: pop_batch(64) must yield at most 1 frame (~CLIENT_BULK_BURST_BYTES)
    //    and let newly queued High/Normal frames preempt on the very next batch.
    for _ in 0..64 {
        client.send(ServerMessage::Event(Event::Output {
            pane: pane2,
            data: vec![b'x'; 256 * 1024],
        }));
    }
    let mut batch = Vec::new();
    assert!(rx.pop_batch(&mut batch, 64));
    assert_eq!(batch.len(), 1);

    client.send(ServerMessage::Event(Event::Output {
        pane: pane1,
        data: b"echo".to_vec(),
    }));
    client.send(ServerMessage::Response {
        id: 77,
        result: Ok(Response::Ok),
    });
    assert!(rx.pop_batch(&mut batch, 64));
    assert_eq!(batch.len(), 3);
    assert!(matches!(batch[0], ServerMessage::Response { id: 77, .. }));
    assert!(matches!(
        batch[1],
        ServerMessage::Event(Event::Output { pane, .. }) if pane == pane1
    ));
    assert!(matches!(
        batch[2],
        ServerMessage::Event(Event::Output { pane, .. }) if pane == pane2
    ));

    let mut remaining_bulk = 0usize;
    for _ in 0..62 {
        assert!(rx.pop_batch(&mut batch, 64));
        assert_eq!(batch.len(), 1);
        remaining_bulk += batch.len();
    }
    assert_eq!(remaining_bulk, 62);
    assert!(rx.try_recv().is_err());

    // 2) 64 x 64 KiB Bulk frames: pop_batch(64) drains 4 frames (256 KiB) per batch.
    for _ in 0..64 {
        client.send(ServerMessage::Event(Event::Output {
            pane: pane2,
            data: vec![b'y'; 64 * 1024],
        }));
    }
    for _ in 0..16 {
        assert!(rx.pop_batch(&mut batch, 64));
        assert_eq!(batch.len(), 4);
    }
    assert!(rx.try_recv().is_err());

    // 3) Oversized single Bulk frame (> CLIENT_BULK_BURST_BYTES) still makes progress as first item.
    client.send(ServerMessage::Event(Event::Output {
        pane: pane2,
        data: vec![b'z'; 512 * 1024],
    }));
    client.send(ServerMessage::Event(Event::Output {
        pane: pane2,
        data: vec![b'w'; 64 * 1024],
    }));
    client.send(ServerMessage::Event(Event::Output {
        pane: pane2,
        data: vec![b'w'; 64 * 1024],
    }));
    assert!(rx.pop_batch(&mut batch, 64));
    assert_eq!(batch.len(), 1);
    assert!(rx.pop_batch(&mut batch, 64));
    assert_eq!(batch.len(), 2);

    daemon.close_pane(pane1);
    daemon.close_pane(pane2);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn send_subscribers_and_set_owner_drop_clients_lock_before_send() {
    let dir = test_dir("drop-clients-lock-send");
    let daemon = Arc::new(Daemon::new(
        Config::default(),
        dir.join("s.sock"),
        dir.join("state"),
        Arc::new(AtomicBool::new(false)),
    ));
    let pane = daemon
        .create_pane(
            CreatePane {
                command: Some(vec!["sh".into(), "-c".into(), "sleep 5".into()]),
                ..Default::default()
            },
            None,
        )
        .unwrap();
    let p = daemon.pane(pane).unwrap();

    let (healthy, healthy_rx) = daemon.add_client();
    let (slow1, _slow1_rx) = daemon.add_client();
    let (slow2, _slow2_rx) = daemon.add_client();
    for c in [&healthy, &slow1, &slow2] {
        c.pane_owner.store(true, Ordering::Relaxed);
        daemon
            .prepare_subscribe(c, pane, None)
            .expect("prepare_subscribe")
            .expect("pending attach")
            .commit();
    }
    while healthy_rx.try_recv().is_ok() {}

    // 1) send_subscribers drops self.clients.lock() before c.send(...) / evict_slow_reader.
    slow1.max_total_bytes.store(1, Ordering::Relaxed);
    let sock1 = slow1.socket.lock();
    let t1 = {
        let daemon = daemon.clone();
        let p = p.clone();
        std::thread::spawn(move || {
            let mut st = p.state.lock();
            daemon.send_subscribers(
                &mut st,
                Event::Resized {
                    pane,
                    size: PaneSize {
                        cols: 90,
                        rows: 30,
                        cell_width: 8,
                        cell_height: 16,
                    },
                },
            );
        })
    };
    let deadline = Instant::now() + Duration::from_secs(2);
    while !slow1.evicted.load(Ordering::Acquire) {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for slow1 eviction inside send_subscribers"
        );
        std::thread::yield_now();
    }
    assert!(
        daemon.clients.try_lock().is_some(),
        "self.clients lock must not be held during send_subscribers c.send/eviction"
    );
    drop(sock1);
    t1.join().unwrap();

    let mut saw_resized = false;
    while let Ok(msg) = healthy_rx.try_recv() {
        if matches!(msg, ServerMessage::Event(Event::Resized { pane: got, .. }) if got == pane) {
            saw_resized = true;
        }
    }
    assert!(saw_resized);

    // 2) set_owner drops self.clients.lock() before c.send(...) / evict_slow_reader.
    {
        let mut st = p.state.lock();
        daemon.set_owner(&mut st, Some(healthy.id));
    }
    while healthy_rx.try_recv().is_ok() {}

    slow2.max_total_bytes.store(1, Ordering::Relaxed);
    let sock2 = slow2.socket.lock();
    let t2 = {
        let daemon = daemon.clone();
        let p = p.clone();
        let target_id = slow2.id;
        std::thread::spawn(move || {
            let mut st = p.state.lock();
            daemon.set_owner(&mut st, Some(target_id));
        })
    };
    let deadline = Instant::now() + Duration::from_secs(2);
    while !slow2.evicted.load(Ordering::Acquire) {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for slow2 eviction inside set_owner"
        );
        std::thread::yield_now();
    }
    assert!(
        daemon.clients.try_lock().is_some(),
        "self.clients lock must not be held during set_owner c.send/eviction"
    );
    drop(sock2);
    t2.join().unwrap();

    let mut saw_owner_lost = false;
    while let Ok(msg) = healthy_rx.try_recv() {
        if matches!(
            msg,
            ServerMessage::Event(Event::SizeOwner {
                pane: got,
                yours: false
            }) if got == pane
        ) {
            saw_owner_lost = true;
        }
    }
    assert!(saw_owner_lost);

    daemon.close_pane(pane);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn sibling_split_close_with_background_resize_keeps_held_size_owner_and_input_fast_path() {
    let dir = test_dir("sibling-split-close-size-owner");
    let daemon = Daemon::new(
        Config::default(),
        dir.join("s.sock"),
        dir.join("state"),
        Arc::new(AtomicBool::new(false)),
    );

    let (desktop, desktop_rx) = daemon.add_client();
    daemon
        .dispatch(
            &desktop,
            Request::Hello {
                client: "desktop".into(),
                version: PROTOCOL_VERSION,
                ui: true,
                capabilities: vec![
                    thurm_proto::CAP_ACTIVE_SIZE.into(),
                    thurm_proto::CAP_PANE_OWNER.into(),
                ],
            },
        )
        .unwrap();

    let (tablet, tablet_rx) = daemon.add_client();
    daemon
        .dispatch(
            &tablet,
            Request::Hello {
                client: "tablet".into(),
                version: PROTOCOL_VERSION,
                ui: false,
                capabilities: vec![
                    thurm_proto::CAP_MOBILE.into(),
                    thurm_proto::CAP_ACTIVE_SIZE.into(),
                    thurm_proto::CAP_PANE_OWNER.into(),
                    thurm_proto::CAP_PANE_PAGER.into(),
                ],
            },
        )
        .unwrap();

    let make_pane = || {
        daemon
            .create_pane(
                CreatePane {
                    command: Some(vec!["sh".into(), "-c".into(), "sleep 5".into()]),
                    ..Default::default()
                },
                None,
            )
            .unwrap()
    };
    let pane1 = make_pane();
    let pane2 = make_pane();
    let sz = |cols, rows| PaneSize {
        cols,
        rows,
        cell_width: 8,
        cell_height: 16,
    };

    daemon
        .dispatch(&desktop, Request::Subscribe { pane: pane1 })
        .unwrap();
    daemon
        .dispatch(&tablet, Request::Subscribe { pane: pane1 })
        .unwrap();

    daemon
        .dispatch(
            &desktop,
            Request::Resize {
                pane: pane1,
                size: sz(93, 49),
            },
        )
        .unwrap();
    daemon
        .dispatch(
            &tablet,
            Request::OwnPanes {
                panes: vec![pane1, pane2],
                mode: thurm_proto::OwnMode::Take,
            },
        )
        .unwrap();
    daemon
        .dispatch(
            &tablet,
            Request::Resize {
                pane: pane1,
                size: sz(106, 33),
            },
        )
        .unwrap();
    daemon
        .dispatch(
            &tablet,
            Request::Resize {
                pane: pane2,
                size: sz(106, 33),
            },
        )
        .unwrap();

    while desktop_rx.try_recv().is_ok() {}
    while tablet_rx.try_recv().is_ok() {}

    let p1 = daemon.pane(pane1).unwrap();
    assert_eq!(p1.size_owner.load(Ordering::Acquire), tablet.id);

    // Sibling split closes and desktop lays out the expanded surviving pane without a spurious
    // `Request::Focus { focused: true }`.
    daemon
        .dispatch(&desktop, Request::ClosePane { pane: pane2 })
        .unwrap();
    daemon
        .dispatch(&tablet, Request::DisownPanes { panes: vec![pane2] })
        .unwrap();
    daemon
        .dispatch(
            &desktop,
            Request::Resize {
                pane: pane1,
                size: sz(187, 49),
            },
        )
        .unwrap();

    assert_eq!(p1.size_owner.load(Ordering::Acquire), tablet.id);
    {
        let st = p1.state.lock();
        assert_eq!(st.size_held_by, Some(tablet.id));
        assert_eq!(st.size_claimed_by, Some(tablet.id));
        assert_eq!(st.info.size, sz(106, 33));
        assert_eq!(
            st.wanted.get(&desktop.id).map(|w| w.size),
            Some(sz(187, 49))
        );

        // Tablet typing stays on the lock-free fast path even while `p1.state` is locked.
        assert!(matches!(
            daemon.dispatch(
                &tablet,
                Request::Input {
                    pane: pane1,
                    data: b"a".to_vec(),
                },
            ),
            Ok(Response::Ok)
        ));
    }
    assert_eq!(p1.size_owner.load(Ordering::Acquire), tablet.id);

    while let Ok(msg) = tablet_rx.try_recv() {
        assert!(
            !matches!(
                msg,
                ServerMessage::Event(Event::Resized { pane, .. }) if pane == pane1
            ),
            "unexpected Event::Resized on held pane: {msg:?}"
        );
        assert!(
            !matches!(
                msg,
                ServerMessage::Event(Event::SizeOwner { pane, yours: false }) if pane == pane1
            ),
            "unexpected Event::SizeOwner(false) on held pane: {msg:?}"
        );
    }
    while let Ok(msg) = desktop_rx.try_recv() {
        assert!(
            !matches!(
                msg,
                ServerMessage::Event(Event::Resized { pane, .. }) if pane == pane1
            ),
            "unexpected Event::Resized on desktop after background resize: {msg:?}"
        );
    }

    // Explicit user interaction on desktop (Focus(true)) still restores desktop's size.
    daemon
        .dispatch(
            &desktop,
            Request::Focus {
                pane: pane1,
                focused: true,
            },
        )
        .unwrap();
    assert_eq!(p1.size_owner.load(Ordering::Acquire), desktop.id);
    assert_eq!(p1.state.lock().info.size, sz(187, 49));

    daemon.close_pane(pane1);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn monitor_recovers_resync_subscriber_on_held_exited_pane() {
    let dir = test_dir("monitor-recover-dead-pane");
    let daemon = Daemon::new(
        Config::default(),
        dir.join("s.sock"),
        dir.join("state"),
        Arc::new(AtomicBool::new(false)),
    );
    let (client, rx) = daemon.add_client();

    daemon.handle(
        &client,
        1,
        Request::CreatePane(CreatePane {
            command: Some(vec!["sh".into(), "-c".into(), "sleep 30".into()]),
            hold: true,
            ..Default::default()
        }),
    );
    let Response::PaneCreated { pane } = recv_response(&rx, 1, Duration::from_secs(5)).unwrap()
    else {
        panic!("expected PaneCreated");
    };

    let p = daemon.pane(pane).unwrap();
    {
        let mut st = p.state.lock();
        st.term.advance(b"held-output-before-exit");
        st.info.alive = false;
        st.subscribers.insert(
            client.id,
            Subscriber {
                state: SubState::Resync,
                pending_size_owner: false,
            },
        );
    }
    while rx.try_recv().is_ok() {}

    let monitor_daemon = daemon.clone();
    let monitor_thread = std::thread::spawn(move || monitor_daemon.monitor());

    let deadline = Instant::now() + Duration::from_secs(3);
    let mut saw_attach = false;
    while Instant::now() < deadline {
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(ServerMessage::Event(Event::Attach { pane: got, .. })) if got == pane => {
                saw_attach = true;
                break;
            }
            Ok(_) => {}
            Err(_) => {}
        }
    }

    daemon.shutdown.store(true, Ordering::Release);
    *daemon.shutdown_wake.0.lock() = true;
    daemon.shutdown_wake.1.notify_all();
    monitor_thread.join().unwrap();

    assert!(
        saw_attach,
        "monitor must recover SubState::Resync subscribers even on exited/held panes"
    );
    assert!(matches!(
        p.state.lock().subscribers.get(&client.id).map(|s| &s.state),
        Some(SubState::Active)
    ));

    daemon.close_pane(pane);
    let _ = std::fs::remove_dir_all(&dir);
}


#[test]
fn todo_requests_events_and_capability_gating() {
    let dir = test_dir("todo-cap-gating");
    let daemon = Daemon::new(
        Config::default(),
        dir.join("s.sock"),
        dir.join("state"),
        Arc::new(AtomicBool::new(false)),
    );

    // Legacy desktop UI without CAP_TODO.
    let (legacy_ui, legacy_rx) = daemon.add_client();
    daemon
        .dispatch(
            &legacy_ui,
            Request::Hello {
                client: "legacy".into(),
                version: thurm_proto::PROTOCOL_VERSION,
                ui: true,
                capabilities: vec![thurm_proto::CAP_UI_LAYOUT.into()],
            },
        )
        .unwrap();

    // New desktop UI with CAP_TODO.
    let (new_ui, new_rx) = daemon.add_client();
    daemon
        .dispatch(
            &new_ui,
            Request::Hello {
                client: "modern".into(),
                version: thurm_proto::PROTOCOL_VERSION,
                ui: true,
                capabilities: vec![
                    thurm_proto::CAP_UI_LAYOUT.into(),
                    thurm_proto::CAP_TODO.into(),
                ],
            },
        )
        .unwrap();

    // CLI client sets a pane checklist and mutates it.
    let (cli, _cli_rx) = daemon.add_client();
    let list_key = thurm_proto::TodoListKey::Pane(7);
    let set_resp = daemon
        .dispatch(
            &cli,
            Request::TodoSet {
                list: list_key.clone(),
                groups: vec![thurm_proto::TodoGroup {
                    title: "Plan".into(),
                    progress: None,
                    items: vec![
                        thurm_proto::TodoItem {
                            id: 0,
                            text: "Step one".into(),
                            status: thurm_proto::TodoStatus::Active,
                        },
                        thurm_proto::TodoItem {
                            id: 0,
                            text: "Step two".into(),
                            status: thurm_proto::TodoStatus::Pending,
                        },
                    ],
                }],
                next_id: None,
            },
        )
        .unwrap();
    let Response::TodoList(Some(created)) = set_resp else {
        panic!("expected TodoList");
    };
    assert_eq!(created.groups[0].items.len(), 2);
    assert_eq!(created.rev, 1);

    // Modern UI gets Event::TodoChanged; legacy UI gets nothing.
    match new_rx.recv_timeout(Duration::from_secs(1)).unwrap() {
        ServerMessage::Event(Event::TodoChanged { list, state }) => {
            assert_eq!(list, list_key);
            assert_eq!(state.as_ref().map(|l| l.rev), Some(1));
        }
        other => panic!("expected TodoChanged, got {other:?}"),
    }
    assert!(
        legacy_rx.try_recv().is_err(),
        "legacy client without CAP_TODO must not receive Event::TodoChanged"
    );

    // Mutate via Next -> item 1 done, item 2 active.
    let mut_resp = daemon
        .dispatch(
            &cli,
            Request::TodoMutate {
                list: list_key.clone(),
                op: thurm_proto::TodoOp::Next,
            },
        )
        .unwrap();
    let Response::TodoMutated { list, added_id } = mut_resp else {
        panic!("expected TodoMutated");
    };
    assert_eq!(added_id, None);
    assert_eq!(list.groups[0].items[0].status, thurm_proto::TodoStatus::Done);
    assert_eq!(
        list.groups[0].items[1].status,
        thurm_proto::TodoStatus::Active
    );
    let _ = new_rx.recv_timeout(Duration::from_secs(1)).unwrap();

    // UiCommand::TodoInspector routes ONLY to CAP_TODO desktop UI.
    daemon
        .dispatch(
            &cli,
            Request::Ui(thurm_proto::UiCommand::TodoInspector {
                pane: Some(7),
                list: None,
                open: Some(true),
            }),
        )
        .unwrap();
    match new_rx.recv_timeout(Duration::from_secs(1)).unwrap() {
        ServerMessage::Event(Event::Ui(thurm_proto::UiCommand::TodoInspector {
            pane: Some(7),
            list: None,
            open: Some(true),
        })) => {}
        other => panic!("expected Ui(TodoInspector), got {other:?}"),
    }
    assert!(
        legacy_rx.try_recv().is_err(),
        "legacy UI without CAP_TODO must not receive UiCommand::TodoInspector"
    );

    // TodoListAll returns the list; TodoClear removes it.
    let all = daemon.dispatch(&cli, Request::TodoListAll).unwrap();
    let Response::TodoLists(lists) = all else {
        panic!("expected TodoLists");
    };
    assert_eq!(lists.len(), 1);

    daemon
        .dispatch(&cli, Request::TodoClear { list: list_key })
        .unwrap();
    let all_after = daemon.dispatch(&cli, Request::TodoListAll).unwrap();
    assert!(matches!(all_after, Response::TodoLists(v) if v.is_empty()));

    daemon.flush_todos();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn idempotency_create_pane_dedup_invalid_keys_and_error_recovery() {
    let dir = test_dir("idempotency-dedup");
    let daemon = Daemon::new(
        Config::default(),
        dir.join("s.sock"),
        dir.join("state"),
        Arc::new(AtomicBool::new(false)),
    );
    let (client, _rx) = daemon.add_client();
    *client.principal.lock() = Some(thurm_proto::Principal {
        kind: thurm_proto::PrincipalKind::Peer,
        uid: Some(1000),
        display: "uid 1000".into(),
        ..Default::default()
    });

    let base_req = || CreatePane {
        command: Some(vec!["sh".into(), "-c".into(), "sleep 5".into()]),
        ..Default::default()
    };

    // 1. Invalid keys are rejected before creating any pane.
    for bad_key in [
        "",
        "   \t ",
        &"a".repeat(129),
        "bad\nkey",
        "bad\rkey",
        "bad\0key",
        "bad\x1bkey",
        "bad\u{2028}key",
    ] {
        let err = daemon
            .dispatch(
                &client,
                Request::CreatePaneIdempotent {
                    pane: base_req(),
                    idempotency_key: Some(bad_key.into()),
                },
            )
            .unwrap_err();
        assert!(
            err.contains("idempotency_key"),
            "expected clear idempotency_key error for {bad_key:?}, got {err}"
        );
    }
    assert!(daemon.all_panes().is_empty());

    // 2. Failed creation does NOT poison the idempotency cache.
    let fail_req = CreatePane {
        fork_from: Some(999_999),
        ..base_req()
    };
    let err = daemon
        .dispatch(
            &client,
            Request::CreatePaneIdempotent {
                pane: fail_req,
                idempotency_key: Some("retry-after-err".into()),
            },
        )
        .unwrap_err();
    assert!(err.contains("no such pane"), "unexpected error: {err}");
    assert!(daemon.all_panes().is_empty());

    // Retry with the same key succeeds now and caches the PaneId.
    let Response::PaneCreated { pane: p1 } = daemon
        .dispatch(
            &client,
            Request::CreatePaneIdempotent {
                pane: base_req(),
                idempotency_key: Some("retry-after-err".into()),
            },
        )
        .unwrap()
    else {
        panic!("expected PaneCreated");
    };
    assert_eq!(daemon.all_panes().len(), 1);

    // 3. Duplicate key returns identical PaneId without spawning a second PTY.
    let Response::PaneCreated { pane: p1_dup } = daemon
        .dispatch(
            &client,
            Request::CreatePaneIdempotent {
                pane: base_req(),
                idempotency_key: Some("retry-after-err".into()),
            },
        )
        .unwrap()
    else {
        panic!("expected PaneCreated");
    };
    assert_eq!(p1_dup, p1);
    assert_eq!(daemon.all_panes().len(), 1);

    // 4. Different key creates a distinct pane.
    let Response::PaneCreated { pane: p2 } = daemon
        .dispatch(
            &client,
            Request::CreatePaneIdempotent {
                pane: base_req(),
                idempotency_key: Some("distinct-key".into()),
            },
        )
        .unwrap()
    else {
        panic!("expected PaneCreated");
    };
    assert_ne!(p2, p1);
    assert_eq!(daemon.all_panes().len(), 2);

    // 5. Omitted key (None) always creates a new pane.
    let Response::PaneCreated { pane: p3 } = daemon
        .dispatch(
            &client,
            Request::CreatePaneIdempotent {
                pane: base_req(),
                idempotency_key: None,
            },
        )
        .unwrap()
    else {
        panic!("expected PaneCreated");
    };
    assert_ne!(p3, p1);
    assert_ne!(p3, p2);
    assert_eq!(daemon.all_panes().len(), 3);

    for id in [p1, p2, p3] {
        daemon.close_pane(id);
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn idempotency_isolates_principals_and_handles_concurrent_duplicates() {
    let dir = test_dir("idempotency-isolation");
    let daemon = Daemon::new(
        Config::default(),
        dir.join("s.sock"),
        dir.join("state"),
        Arc::new(AtomicBool::new(false)),
    );
    let base_req = || CreatePane {
        command: Some(vec!["sh".into(), "-c".into(), "sleep 5".into()]),
        ..Default::default()
    };

    // 1. Different local UIDs with the same key cannot replay each other's pane.
    let (u1, _rx1) = daemon.add_client();
    *u1.principal.lock() = Some(thurm_proto::Principal {
        kind: thurm_proto::PrincipalKind::Peer,
        uid: Some(501),
        ..Default::default()
    });
    let (u2, _rx2) = daemon.add_client();
    *u2.principal.lock() = Some(thurm_proto::Principal {
        kind: thurm_proto::PrincipalKind::Peer,
        uid: Some(502),
        ..Default::default()
    });

    // 2. Different tailnet users with the same key cannot replay each other's pane.
    let (ts1, _rx3) = daemon.add_client();
    *ts1.principal.lock() = Some(thurm_proto::Principal {
        kind: thurm_proto::PrincipalKind::Tailscale,
        user_id: Some(10),
        node: Some("iphone".into()),
        ..Default::default()
    });
    let (ts2, _rx4) = daemon.add_client();
    *ts2.principal.lock() = Some(thurm_proto::Principal {
        kind: thurm_proto::PrincipalKind::Tailscale,
        user_id: Some(20),
        node: Some("iphone".into()),
        ..Default::default()
    });

    // 3. Mobile device attaching/updating `push_device` after first attempt STILL deduplicates
    // under its verified caller identity (`LocalUid(501)`), rather than splitting cache keys.
    let (mob, _rx_mob) = daemon.add_client();
    mob.mobile.store(true, Ordering::Relaxed);
    *mob.principal.lock() = Some(thurm_proto::Principal {
        kind: thurm_proto::PrincipalKind::Peer,
        uid: Some(501),
        ..Default::default()
    });

    // 4. Tailscale Serve login, valid Tailscale tagged node, invalid tagged nodes (node: None or
    // blank tags -> fail-closed per connection), and missing principal (principal = None).
    let (ts_serve_a, _rx5) = daemon.add_client();
    *ts_serve_a.principal.lock() = Some(thurm_proto::Principal {
        kind: thurm_proto::PrincipalKind::Tailscale,
        via: Some("serve".into()),
        login_name: Some("Alice@Example.com".into()),
        node: Some("laptop".into()),
        ..Default::default()
    });
    let (ts_serve_b, _rx6) = daemon.add_client();
    *ts_serve_b.principal.lock() = Some(thurm_proto::Principal {
        kind: thurm_proto::PrincipalKind::Tailscale,
        via: Some("serve".into()),
        login_name: Some("bob@example.com".into()),
        node: Some("laptop".into()),
        ..Default::default()
    });
    let (ts_tagged, _rx7) = daemon.add_client();
    *ts_tagged.principal.lock() = Some(thurm_proto::Principal {
        kind: thurm_proto::PrincipalKind::Tailscale,
        tags: vec!["tag:dev".into()],
        node: Some("node-a".into()),
        ..Default::default()
    });
    let (ts_tag_no_node1, _rx8) = daemon.add_client();
    *ts_tag_no_node1.principal.lock() = Some(thurm_proto::Principal {
        kind: thurm_proto::PrincipalKind::Tailscale,
        tags: vec!["tag:dev".into()],
        node: None,
        ..Default::default()
    });
    let (ts_tag_no_node2, _rx9) = daemon.add_client();
    *ts_tag_no_node2.principal.lock() = Some(thurm_proto::Principal {
        kind: thurm_proto::PrincipalKind::Tailscale,
        tags: vec!["tag:dev".into()],
        node: Some("   ".into()),
        ..Default::default()
    });
    let (ts_tag_blank1, _rx10) = daemon.add_client();
    *ts_tag_blank1.principal.lock() = Some(thurm_proto::Principal {
        kind: thurm_proto::PrincipalKind::Tailscale,
        tags: vec!["".into()],
        node: Some("shared-node".into()),
        ..Default::default()
    });
    let (ts_tag_blank2, _rx11) = daemon.add_client();
    *ts_tag_blank2.principal.lock() = Some(thurm_proto::Principal {
        kind: thurm_proto::PrincipalKind::Tailscale,
        tags: vec!["   ".into()],
        node: Some("shared-node".into()),
        ..Default::default()
    });

    let (anon1, _rx12) = daemon.add_client();
    let (anon2, _rx13) = daemon.add_client();

    let mut created_ids = Vec::new();
    for client in [
        &u1,
        &u2,
        &ts1,
        &ts2,
        &ts_serve_a,
        &ts_serve_b,
        &ts_tagged,
        &ts_tag_no_node1,
        &ts_tag_no_node2,
        &ts_tag_blank1,
        &ts_tag_blank2,
        &anon1,
        &anon2,
    ] {
        let Response::PaneCreated { pane } = daemon
            .dispatch(
                client,
                Request::CreatePaneIdempotent {
                    pane: base_req(),
                    idempotency_key: Some("shared-key".into()),
                },
            )
            .unwrap()
        else {
            panic!("expected PaneCreated");
        };
        created_ids.push(pane);
    }
    let unique: HashSet<PaneId> = created_ids.iter().copied().collect();
    assert_eq!(unique.len(), 13, "every distinct caller must get its own pane");

    // `mob` shares LocalUid(501) with `u1`: retrying after setting `push_device` and rotating
    // the mobile viewport (`size`) must still return `u1`'s pane ID!
    *mob.push_device.lock() = Some("device-alpha".into());
    let mut rotated_req = base_req();
    rotated_req.size = PaneSize {
        cols: 42,
        rows: 55,
        ..Default::default()
    };
    let Response::PaneCreated { pane: mob_retry } = daemon
        .dispatch(
            &mob,
            Request::CreatePaneIdempotent {
                pane: rotated_req,
                idempotency_key: Some("shared-key".into()),
            },
        )
        .unwrap()
    else {
        panic!("expected PaneCreated");
    };
    assert_eq!(mob_retry, created_ids[0]);

    // Reusing the same idempotency_key with different CreatePane parameters must error cleanly.
    let mut changed_req = base_req();
    changed_req.command = Some(vec!["sh".into(), "-c".into(), "sleep 9".into()]);
    let mismatch_err = daemon
        .dispatch(
            &u1,
            Request::CreatePaneIdempotent {
                pane: changed_req,
                idempotency_key: Some("shared-key".into()),
            },
        )
        .unwrap_err();
    assert!(
        mismatch_err.contains("different CreatePane parameters"),
        "{mismatch_err}"
    );

    // 5. Concurrent duplicate requests from the same principal (two connections of uid 501)
    // coalesce to a single pane creation.
    let (u1_b, _rx1b) = daemon.add_client();
    *u1_b.principal.lock() = Some(thurm_proto::Principal {
        kind: thurm_proto::PrincipalKind::Peer,
        uid: Some(501),
        ..Default::default()
    });
    let barrier = Arc::new(std::sync::Barrier::new(2));
    let mut handles = Vec::new();
    for client in [u1.clone(), u1_b] {
        let d = daemon.clone();
        let b = barrier.clone();
        let req = base_req();
        handles.push(std::thread::spawn(move || {
            b.wait();
            let Response::PaneCreated { pane } = d
                .dispatch(
                    &client,
                    Request::CreatePaneIdempotent {
                        pane: req,
                        idempotency_key: Some("concurrent-same-caller".into()),
                    },
                )
                .unwrap()
            else {
                panic!("expected PaneCreated");
            };
            pane
        }));
    }
    let p_a = handles.pop().unwrap().join().unwrap();
    let p_b = handles.pop().unwrap().join().unwrap();
    assert_eq!(p_a, p_b);
    assert_eq!(daemon.all_panes().len(), 14);

    for id in daemon.all_panes().into_iter().map(|p| p.id) {
        daemon.close_pane(id);
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn idempotency_end_to_end_over_unix_socket() {
    let dir = test_dir("idempotency-e2e");
    let sock = dir.join("s.sock");
    let listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
    let daemon = Daemon::new(
        Config::default(),
        sock.clone(),
        dir.join("state"),
        Arc::new(AtomicBool::new(false)),
    );

    let accept_one = {
        let daemon = daemon.clone();
        let listener = listener.try_clone().unwrap();
        move || {
            let (server_end, _) = listener.accept().unwrap();
            let d = daemon.clone();
            std::thread::spawn(move || crate::server::serve_one_for_test(d, server_end))
        }
    };

    let s1 = std::os::unix::net::UnixStream::connect(&sock).unwrap();
    let t1 = accept_one();
    let c1 = thurm_client::Client::from_stream(s1, "c1", false, &[], |_| {}, || {}).unwrap();
    assert!(c1.has_capability(thurm_proto::CAP_IDEMPOTENCY));

    let s2 = std::os::unix::net::UnixStream::connect(&sock).unwrap();
    let t2 = accept_one();
    let c2 = thurm_client::Client::from_stream(s2, "c2", false, &[], |_| {}, || {}).unwrap();

    let make_req = |key: &str| Request::CreatePaneIdempotent {
        pane: CreatePane {
            command: Some(vec!["sh".into(), "-c".into(), "sleep 5".into()]),
            ..Default::default()
        },
        idempotency_key: Some(key.into()),
    };

    let Response::PaneCreated { pane: p1 } = c1.request(make_req("e2e-key")).unwrap() else {
        panic!("expected PaneCreated");
    };
    let Response::PaneCreated { pane: p2 } = c2.request(make_req("e2e-key")).unwrap() else {
        panic!("expected PaneCreated");
    };
    assert_eq!(p1, p2);
    assert_eq!(daemon.all_panes().len(), 1);

    let err = c1.request(make_req("   ")).unwrap_err();
    assert!(err.to_string().contains("idempotency_key"), "{err}");

    drop(c1);
    drop(c2);
    t1.join().unwrap();
    t2.join().unwrap();
    daemon.close_pane(p1);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn subscriber_queue_overflow_emits_event_dropped_without_stalling_broadcaster() {
    let dir = test_dir("event-dropped");
    let daemon = Daemon::new(
        Config::default(),
        dir.join("s.sock"),
        dir.join("state"),
        Arc::new(AtomicBool::new(false)),
    );

    let (slow, slow_rx) = daemon.add_client();
    slow.ui.store(true, Ordering::Relaxed);
    slow.set_supports_event_dropped(true);
    slow.set_max_queued_events(4);

    let (healthy, healthy_rx) = daemon.add_client();
    healthy.ui.store(true, Ordering::Relaxed);

    // Broadcast 10 events without draining `slow_rx`.
    for i in 1..=10u64 {
        daemon.broadcast(Event::Bell { pane: i }, false);
    }

    // Slow client was NOT evicted and did NOT block the broadcaster; healthy sibling got all 10.
    assert!(!slow.evicted.load(Ordering::Acquire));
    let mut healthy_bells = Vec::new();
    while let Ok(msg) = healthy_rx.try_recv() {
        if let ServerMessage::Event(Event::Bell { pane }) = msg {
            healthy_bells.push(pane);
        }
    }
    assert_eq!(healthy_bells, (1..=10).collect::<Vec<_>>());

    let drain_one = |client: &Client, rx: &ClientReceiver| -> Option<Event> {
        let msg = rx.try_recv().ok()?;
        client.mark_written(&msg);
        let _ = client
            .unflushed
            .try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                Some(n.saturating_sub(1))
            });
        match msg {
            ServerMessage::Event(ev) => Some(ev),
            other => panic!("unexpected msg: {other:?}"),
        }
    };

    // Draining `slow_rx` returns the 4 queued bells followed by EventDropped { count: 6 }.
    let mut slow_events = Vec::new();
    while let Some(ev) = drain_one(&slow, &slow_rx) {
        slow_events.push(ev);
    }
    assert_eq!(slow_events.len(), 5, "{slow_events:?}");
    for (idx, ev) in slow_events[..4].iter().enumerate() {
        assert!(matches!(ev, Event::Bell { pane } if *pane == idx as u64 + 1));
    }
    assert!(matches!(
        slow_events[4],
        Event::EventDropped { count: 6 }
    ));

    // Coalescing across multiple waves while pre-drop droppable events are still queued:
    // Fill capacity (4), drop 3 (`dropped_events = 3`), pop 1 (3 pre-drop bells still queued,
    // so EventDropped is NOT injected yet!), broadcast 3 more -> all 3 drop (`dropped_events = 6`),
    // then draining pops bells 12, 13, 14 strictly BEFORE EventDropped { count: 6 }.
    for i in 11..=17u64 {
        daemon.broadcast(Event::Bell { pane: i }, false);
    }
    let first = drain_one(&slow, &slow_rx).unwrap();
    assert!(matches!(first, Event::Bell { pane: 11 }));
    for i in 18..=20u64 {
        daemon.broadcast(Event::Bell { pane: i }, false);
    }
    let mut wave2 = Vec::new();
    while let Some(ev) = drain_one(&slow, &slow_rx) {
        wave2.push(ev);
    }
    assert_eq!(wave2.len(), 4, "{wave2:?}");
    for (idx, ev) in wave2[..3].iter().enumerate() {
        assert!(
            matches!(ev, Event::Bell { pane } if *pane == idx as u64 + 12),
            "expected Bell({}), got {ev:?}",
            idx + 12
        );
    }
    assert!(
        matches!(wave2[3], Event::EventDropped { count: 6 }),
        "{wave2:?}"
    );

    // Accounting stays balanced after draining.
    assert_eq!(slow.non_output_msgs.load(Ordering::Relaxed), 0);
    assert_eq!(slow.non_output_queued.load(Ordering::Relaxed), 0);
    assert_eq!(slow.unflushed.load(Ordering::Relaxed), 0);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn droppable_event_allowlist_ordering_clamping_and_no_eviction_on_drop() {
    use thurm_proto::ext::notice;

    let ext_ev = |name: &str| {
        ServerMessage::Event(Event::Ext {
            name: name.into(),
            payload: String::new(),
        })
    };
    // Allowlisted droppable events:
    for droppable in [
        ServerMessage::Event(Event::Bell { pane: 1 }),
        ServerMessage::Event(Event::PortsChanged {
            pane: 1,
            ports: vec![],
            complete: true,
            initial: false,
        }),
        ServerMessage::Event(Event::TodoChanged {
            list: thurm_proto::TodoListKey::Pane(1),
            state: None,
        }),
        ServerMessage::Event(Event::LayoutChanged),
        ServerMessage::Event(Event::ConfigReloaded),
        ServerMessage::Event(Event::TailscaleStatusChanged(
            thurm_proto::TailscaleStatus::default(),
        )),
        ext_ev(notice::EVENT),
        ext_ev(notice::SCRIPT_LOG),
        ext_ev(notice::ACTIONS_CHANGED),
        ext_ev(notice::PLUGINS_CHANGED),
    ] {
        assert!(is_droppable_event(&droppable), "expected droppable: {droppable:?}");
    }
    // Critical RPC / lifecycle / terminal events MUST NEVER be dropped:
    for non_droppable in [
        ext_ev(notice::UI_REQUEST),
        ext_ev(notice::UI_CANCEL),
        ext_ev(notice::ACTION_INVOKE),
        ext_ev("com.example.custom-rpc"),
        ServerMessage::Event(Event::SizeOwner {
            pane: 1,
            yours: true,
        }),
        ServerMessage::Event(Event::PaneClosed { pane: 1 }),
        ServerMessage::Event(Event::Compressed {
            data: vec![1, 2, 3],
        }),
        ServerMessage::Event(Event::Attach {
            pane: 1,
            size: PaneSize::default(),
            state: vec![],
        }),
        ServerMessage::Event(Event::Resized {
            pane: 1,
            size: PaneSize::default(),
        }),
        ServerMessage::Event(Event::EventDropped { count: 1 }),
        ServerMessage::Response {
            id: 1,
            result: Ok(Response::Ok),
        },
    ] {
        assert!(
            !is_droppable_event(&non_droppable),
            "must NOT drop critical message: {non_droppable:?}"
        );
    }

    let dir = test_dir("event-dropped-order-cap");
    let daemon = Daemon::new(
        Config::default(),
        dir.join("s.sock"),
        dir.join("state"),
        Arc::new(AtomicBool::new(false)),
    );

    // 1. max_queued_events(0) clamps safely to >= 1 instead of wedging/dropping everything.
    let (clamped, clamped_rx) = daemon.add_client();
    clamped.set_supports_event_dropped(true);
    clamped.set_max_queued_events(0);
    clamped.send(ServerMessage::Event(Event::Bell { pane: 1 }));
    clamped.send(ServerMessage::Event(Event::Bell { pane: 2 }));
    let mut batch = Vec::new();
    assert!(clamped_rx.pop_batch(&mut batch, 8));
    assert_eq!(batch.len(), 2, "{batch:?}");
    assert!(matches!(batch[0], ServerMessage::Event(Event::Bell { pane: 1 })));
    assert!(matches!(
        batch[1],
        ServerMessage::Event(Event::EventDropped { count: 1 })
    ));
    for m in &batch {
        clamped.mark_written(m);
    }

    // 2. max_queued_events > CLIENT_HIGH_BURST_FRAMES (24 > 16): EventDropped arrives strictly
    // AFTER all 24 pre-drop Lane::High bells!
    let (burst, burst_rx) = daemon.add_client();
    burst.set_supports_event_dropped(true);
    burst.set_max_queued_events(24);
    for i in 1..=30u64 {
        burst.send(ServerMessage::Event(Event::Bell { pane: i }));
    }
    let mut delivered = Vec::new();
    burst_rx.pop_batch(&mut delivered, 64);
    assert_eq!(delivered.len(), 25, "{delivered:?}");
    for (idx, msg) in delivered[..24].iter().enumerate() {
        assert!(
            matches!(msg, ServerMessage::Event(Event::Bell { pane }) if *pane == idx as u64 + 1),
            "expected Bell({}), got {msg:?}",
            idx + 1
        );
    }
    assert!(
        matches!(
            delivered[24],
            ServerMessage::Event(Event::EventDropped { count: 6 })
        ),
        "{delivered:?}"
    );
    for m in &delivered {
        burst.mark_written(m);
    }

    // 3. Critical non-droppable messages (e.g. PaneClosed) still bypass the droppable event cap,
    // dropped droppable events NEVER trigger slow-reader eviction, and queued EventDropped weight
    // is accounted for in `exceeded` when critical messages arrive.
    let (tight, tight_rx) = daemon.add_client();
    tight.set_supports_event_dropped(true);
    tight.set_max_non_output_bytes(5 * 256);
    tight.set_max_queued_events(3);
    for i in 1..=10u64 {
        tight.send(ServerMessage::Event(Event::Bell { pane: i }));
    }
    assert!(
        !tight.evicted.load(Ordering::Acquire),
        "dropping droppable events must never trigger slow-reader eviction"
    );
    tight.send(ServerMessage::Event(Event::PaneClosed { pane: 99 }));
    assert!(!tight.evicted.load(Ordering::Acquire));

    let mut tight_msgs = Vec::new();
    while let Ok(msg) = tight_rx.try_recv() {
        tight.mark_written(&msg);
        tight_msgs.push(msg);
    }
    // 3 queued bells, PaneClosed, then EventDropped(7) at tail.
    assert_eq!(tight_msgs.len(), 5, "{tight_msgs:?}");
    assert!(matches!(
        tight_msgs[3],
        ServerMessage::Event(Event::PaneClosed { pane: 99 })
    ));
    assert!(matches!(
        tight_msgs[4],
        ServerMessage::Event(Event::EventDropped { count: 7 })
    ));

    // Pending EventDropped weight (256B) is counted toward `max_non_output_bytes` on non-droppable sends:
    // headroom 3*256 fits 2 bells (512B) + dropped_events (256B) across arbitrarily many drops,
    // and then a 256B non-droppable message crosses 3*256 (512 + 256 + 256 > 768) cleanly.
    let (capped, _capped_rx) = daemon.add_client();
    capped.set_supports_event_dropped(true);
    capped.set_max_non_output_bytes(3 * 256);
    capped.set_max_queued_events(2);
    for i in 1..=10u64 {
        capped.send(ServerMessage::Event(Event::Bell { pane: i }));
    }
    assert!(!capped.evicted.load(Ordering::Acquire));
    capped.send(ServerMessage::Event(Event::PaneClosed { pane: 100 }));
    assert!(capped.evicted.load(Ordering::Acquire));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn subscriber_overflow_delivers_event_dropped_over_unix_socket() {
    let dir = test_dir("event-dropped-e2e");
    let sock = dir.join("s.sock");
    let listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
    let daemon = Daemon::new(
        Config::default(),
        sock.clone(),
        dir.join("state"),
        Arc::new(AtomicBool::new(false)),
    );

    let daemon_srv = daemon.clone();
    let srv = std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        crate::server::serve_one_for_test(daemon_srv, stream);
    });

    let (ev_tx, ev_rx) = crossbeam_channel::unbounded();
    let client_stream = std::os::unix::net::UnixStream::connect(&sock).unwrap();
    let client = thurm_client::Client::from_stream(
        client_stream,
        "ui",
        true,
        &[],
        move |ev| {
            let _ = ev_tx.send(ev);
        },
        || {},
    )
    .unwrap();

    let srv_client = daemon
        .clients
        .lock()
        .values()
        .next()
        .cloned()
        .expect("registered client");
    srv_client.set_max_queued_events(2);

    // Deterministically pause the socket writer so real `daemon.broadcast` hits the cap.
    srv_client.set_writer_paused_for_test(true);
    for i in 1..=5u64 {
        daemon.broadcast(Event::Bell { pane: i }, false);
    }
    srv_client.set_writer_paused_for_test(false);

    let mut received = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(2);
    while received.len() < 3 && Instant::now() < deadline {
        if let Ok(ev) = ev_rx.recv_timeout(Duration::from_millis(200)) {
            received.push(ev);
        }
    }
    assert_eq!(received.len(), 3, "{received:?}");
    assert!(matches!(received[0], Event::Bell { pane: 1 }));
    assert!(matches!(received[1], Event::Bell { pane: 2 }));
    assert!(matches!(received[2], Event::EventDropped { count: 3 }));

    drop(client);
    srv.join().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn idempotency_does_not_replay_closed_pane() {
    let dir = test_dir("idempotency-closed-pane");
    let daemon = Daemon::new(
        Config::default(),
        dir.join("s.sock"),
        dir.join("state"),
        Arc::new(AtomicBool::new(false)),
    );
    let (client, _rx) = daemon.add_client();
    let req = || CreatePane {
        command: Some(vec!["sh".into(), "-c".into(), "sleep 5".into()]),
        ..Default::default()
    };

    // 1. Explicit `close_pane` invalidates the idempotency entry so retry creates a new pane.
    let Response::PaneCreated { pane: p1 } = daemon
        .dispatch(
            &client,
            Request::CreatePaneIdempotent {
                pane: req(),
                idempotency_key: Some("close-retry-key".into()),
            },
        )
        .unwrap()
    else {
        panic!("expected PaneCreated");
    };
    assert!(daemon.close_pane(p1));
    let Response::PaneCreated { pane: p2 } = daemon
        .dispatch(
            &client,
            Request::CreatePaneIdempotent {
                pane: req(),
                idempotency_key: Some("close-retry-key".into()),
            },
        )
        .unwrap()
    else {
        panic!("expected PaneCreated");
    };
    assert_ne!(p2, p1);
    assert!(daemon.panes.lock().contains_key(&p2));

    // 2. Natural exit (`pane_exited` when hold=false) invalidates the cache too.
    let pane_arc = daemon.panes.lock().get(&p2).cloned().unwrap();
    daemon.pane_exited(&pane_arc);
    assert!(!daemon.panes.lock().contains_key(&p2));
    let Response::PaneCreated { pane: p3 } = daemon
        .dispatch(
            &client,
            Request::CreatePaneIdempotent {
                pane: req(),
                idempotency_key: Some("close-retry-key".into()),
            },
        )
        .unwrap()
    else {
        panic!("expected PaneCreated");
    };
    assert_ne!(p3, p1);
    assert_ne!(p3, p2);

    // 3. Defense-in-depth: even if a pane is removed without explicit invalidation, the
    // live-pane check on cache hit evicts the stale entry and spawns a fresh pane.
    assert!(daemon.panes.lock().remove(&p3).is_some());
    let Response::PaneCreated { pane: p4 } = daemon
        .dispatch(
            &client,
            Request::CreatePaneIdempotent {
                pane: req(),
                idempotency_key: Some("close-retry-key".into()),
            },
        )
        .unwrap()
    else {
        panic!("expected PaneCreated");
    };
    assert_ne!(p4, p3);
    assert!(daemon.panes.lock().contains_key(&p4));

    daemon.close_pane(p4);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn subscriber_without_idempotency_cap_drops_silently_without_event_dropped() {
    let dir = test_dir("event-dropped-cap-gate");
    let daemon = Daemon::new(
        Config::default(),
        dir.join("s.sock"),
        dir.join("state"),
        Arc::new(AtomicBool::new(false)),
    );

    let (legacy, legacy_rx) = daemon.add_client();
    daemon
        .dispatch(
            &legacy,
            Request::Hello {
                client: "legacy-ios".into(),
                version: thurm_proto::PROTOCOL_VERSION,
                ui: true,
                capabilities: vec![thurm_proto::CAP_ACTIVE_SIZE.into()],
            },
        )
        .unwrap();
    legacy.set_max_queued_events(2);

    let (modern, modern_rx) = daemon.add_client();
    daemon
        .dispatch(
            &modern,
            Request::Hello {
                client: "modern-ios".into(),
                version: thurm_proto::PROTOCOL_VERSION,
                ui: true,
                capabilities: vec![
                    thurm_proto::CAP_ACTIVE_SIZE.into(),
                    thurm_proto::CAP_IDEMPOTENCY.into(),
                ],
            },
        )
        .unwrap();
    modern.set_max_queued_events(2);

    for i in 1..=6u64 {
        daemon.broadcast(Event::Bell { pane: i }, false);
    }

    assert!(!legacy.evicted.load(Ordering::Acquire));
    assert!(!modern.evicted.load(Ordering::Acquire));

    let drain = |client: &Client, rx: &ClientReceiver| {
        let mut out = Vec::new();
        while let Ok(msg) = rx.try_recv() {
            client.mark_written(&msg);
            if let ServerMessage::Event(ev) = msg {
                out.push(ev);
            }
        }
        out
    };

    // Legacy client drops excess events silently and NEVER receives unknown variant EventDropped.
    let legacy_events = drain(&legacy, &legacy_rx);
    assert_eq!(legacy_events.len(), 2, "{legacy_events:?}");
    assert!(matches!(legacy_events[0], Event::Bell { pane: 1 }));
    assert!(matches!(legacy_events[1], Event::Bell { pane: 2 }));
    assert!(
        !legacy_events
            .iter()
            .any(|e| matches!(e, Event::EventDropped { .. }))
    );

    // Modern client with CAP_IDEMPOTENCY receives its 2 queued bells + EventDropped { count: 4 }.
    let modern_events = drain(&modern, &modern_rx);
    assert_eq!(modern_events.len(), 3, "{modern_events:?}");
    assert!(matches!(modern_events[0], Event::Bell { pane: 1 }));
    assert!(matches!(modern_events[1], Event::Bell { pane: 2 }));
    assert!(matches!(modern_events[2], Event::EventDropped { count: 4 }));

    // After draining, legacy client immediately accepts new droppable events again.
    daemon.broadcast(Event::Bell { pane: 7 }, false);
    let legacy_next = drain(&legacy, &legacy_rx);
    assert_eq!(legacy_next.len(), 1, "{legacy_next:?}");
    assert!(matches!(legacy_next[0], Event::Bell { pane: 7 }));
    assert_eq!(legacy.non_output_msgs.load(Ordering::Relaxed), 0);

    let _ = std::fs::remove_dir_all(&dir);
}

fn drain_events(client: &Client, rx: &ClientReceiver) -> Vec<Event> {
    let mut out = Vec::new();
    while let Ok(msg) = rx.try_recv() {
        client.mark_written(&msg);
        if let ServerMessage::Event(ev) = msg {
            out.push(ev);
        }
    }
    out
}

#[test]
fn undo_close_single_pane_preserves_live_pty_scrollback_and_invalidates_idempotency() {
    let dir = test_dir("undo-close-single");
    let daemon = Daemon::new(
        Config::default(),
        dir.join("s.sock"),
        dir.join("state"),
        Arc::new(AtomicBool::new(false)),
    );
    let (client, rx) = daemon.add_client();
    client.ui.store(true, Ordering::Relaxed);
    *client.principal.lock() = Some(thurm_proto::Principal {
        kind: thurm_proto::PrincipalKind::Peer,
        uid: Some(501),
        ..Default::default()
    });

    let req = CreatePane {
        command: Some(vec!["sh".into(), "-c".into(), "sleep 30".into()]),
        ..Default::default()
    };
    let Response::PaneCreated { pane: p1 } = daemon
        .dispatch(
            &client,
            Request::CreatePaneIdempotent {
                pane: req.clone(),
                idempotency_key: Some("undo-idem-key".into()),
            },
        )
        .unwrap()
    else {
        panic!("expected PaneCreated");
    };
    let pane_arc = daemon.pane(p1).unwrap();
    let pid = pane_arc.state.lock().pty.pid() as libc::pid_t;
    daemon.parse_output(&pane_arc, b"preserved-scrollback-line\r\n", None);
    let _ = drain_events(&client, &rx);

    // Close undoably for 60s.
    assert!(matches!(
        daemon
            .dispatch(
                &client,
                Request::ClosePaneUndoable {
                    pane: p1,
                    undoable_for_secs: 60,
                }
            )
            .unwrap(),
        Response::Ok
    ));

    // Pane disappears from ListPanes/PaneInfo and broadcasts PaneClosed, while PTY remains alive.
    let evs = drain_events(&client, &rx);
    assert!(
        evs.iter()
            .any(|e| matches!(e, Event::PaneClosed { pane } if *pane == p1)),
        "expected PaneClosed, got {evs:?}"
    );
    assert!(matches!(
        daemon.dispatch(&client, Request::ListPanes).unwrap(),
        Response::Panes(v) if v.is_empty()
    ));
    assert!(daemon.dispatch(&client, Request::PaneInfo { pane: p1 }).is_err());
    assert_eq!(unsafe { libc::kill(pid, 0) }, 0, "quarantined PTY died");

    // Idempotency cache was invalidated when p1 entered quarantine.
    let Response::PaneCreated { pane: p_new } = daemon
        .dispatch(
            &client,
            Request::CreatePaneIdempotent {
                pane: req,
                idempotency_key: Some("undo-idem-key".into()),
            },
        )
        .unwrap()
    else {
        panic!("expected PaneCreated");
    };
    assert_ne!(p_new, p1);
    let _ = drain_events(&client, &rx);

    // UndoClose restores exact live pane p1 with intact scrollback.
    let Response::UndoRestored { panes } =
        daemon.dispatch(&client, Request::UndoClose).unwrap()
    else {
        panic!("expected UndoRestored");
    };
    assert_eq!(panes.len(), 1);
    assert_eq!(panes[0].id, p1);
    assert!(panes[0].alive);

    let evs_after = drain_events(&client, &rx);
    assert!(
        evs_after
            .iter()
            .any(|e| matches!(e, Event::PaneInfo(i) if i.id == p1)),
        "expected PaneInfo on restore, got {evs_after:?}"
    );
    let Response::Panes(listed) = daemon.dispatch(&client, Request::ListPanes).unwrap() else {
        panic!("expected Panes");
    };
    assert!(listed.iter().any(|i| i.id == p1));
    assert!(
        pane_arc
            .state
            .lock()
            .term
            .screen_text()
            .contains("preserved-scrollback-line")
    );
    assert_eq!(unsafe { libc::kill(pid, 0) }, 0, "restored PTY must still be alive");

    // Second UndoClose finds nothing left.
    assert!(daemon.dispatch(&client, Request::UndoClose).is_err());

    daemon.close_pane(p1);
    daemon.close_pane(p_new);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn undo_close_multi_pane_group_validation_and_atomic_restore() {
    let dir = test_dir("undo-close-group");
    let daemon = Daemon::new(
        Config::default(),
        dir.join("s.sock"),
        dir.join("state"),
        Arc::new(AtomicBool::new(false)),
    );
    let (client, rx) = daemon.add_client();
    *client.principal.lock() = Some(thurm_proto::Principal {
        kind: thurm_proto::PrincipalKind::Peer,
        uid: Some(501),
        ..Default::default()
    });

    let spawn = || {
        daemon
            .create_pane(
                CreatePane {
                    command: Some(vec!["sh".into(), "-c".into(), "sleep 30".into()]),
                    ..Default::default()
                },
                None,
            )
            .unwrap()
    };
    let p1 = spawn();
    let p2 = spawn();
    let p3 = spawn();
    let _ = drain_events(&client, &rx);

    // Reject invalid requests atomically without closing any pane.
    assert!(
        daemon
            .dispatch(
                &client,
                Request::ClosePanesUndoable {
                    panes: vec![],
                    undoable_for_secs: 60,
                }
            )
            .is_err()
    );
    assert!(
        daemon
            .dispatch(
                &client,
                Request::ClosePanesUndoable {
                    panes: (1..=33).collect(),
                    undoable_for_secs: 60,
                }
            )
            .is_err()
    );
    assert!(
        daemon
            .dispatch(
                &client,
                Request::ClosePanesUndoable {
                    panes: vec![p1, p2, p1],
                    undoable_for_secs: 60,
                }
            )
            .is_err()
    );
    assert!(
        daemon
            .dispatch(
                &client,
                Request::ClosePanesUndoable {
                    panes: vec![p1, 999_999],
                    undoable_for_secs: 60,
                }
            )
            .is_err()
    );
    assert!(
        daemon
            .dispatch(
                &client,
                Request::ClosePanesUndoable {
                    panes: vec![p1, p2],
                    undoable_for_secs: thurm_proto::MAX_UNDOABLE_FOR_SECS + 1,
                }
            )
            .is_err()
    );
    assert_eq!(daemon.all_panes().len(), 3);

    // Close all 3 panes atomically as one undo group.
    daemon
        .dispatch(
            &client,
            Request::ClosePanesUndoable {
                panes: vec![p1, p2, p3],
                undoable_for_secs: 60,
            },
        )
        .unwrap();
    assert!(daemon.all_panes().is_empty());

    // Single UndoClose restores all 3 panes together in order.
    let Response::UndoRestored { panes } =
        daemon.dispatch(&client, Request::UndoClose).unwrap()
    else {
        panic!("expected UndoRestored");
    };
    let ids: Vec<PaneId> = panes.iter().map(|i| i.id).collect();
    assert_eq!(ids, vec![p1, p2, p3]);
    assert_eq!(daemon.all_panes().len(), 3);

    // `undoable_for_secs == 0` performs normal immediate close (not undoable).
    daemon
        .dispatch(
            &client,
            Request::ClosePanesUndoable {
                panes: vec![p1, p2],
                undoable_for_secs: 0,
            },
        )
        .unwrap();
    assert_eq!(daemon.all_panes().len(), 1);
    assert!(daemon.dispatch(&client, Request::UndoClose).is_err());

    daemon.close_pane(p3);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn undo_close_isolates_principals_and_cleans_connection_scope_on_disconnect() {
    let dir = test_dir("undo-close-isolation");
    let daemon = Daemon::new(
        Config::default(),
        dir.join("s.sock"),
        dir.join("state"),
        Arc::new(AtomicBool::new(false)),
    );
    let spawn = || {
        daemon
            .create_pane(
                CreatePane {
                    command: Some(vec!["sh".into(), "-c".into(), "sleep 30".into()]),
                    ..Default::default()
                },
                None,
            )
            .unwrap()
    };

    // 1. Local UID 501 vs Local UID 502.
    let (u1, _rx1) = daemon.add_client();
    *u1.principal.lock() = Some(thurm_proto::Principal {
        kind: thurm_proto::PrincipalKind::Peer,
        uid: Some(501),
        ..Default::default()
    });
    let (u2, _rx2) = daemon.add_client();
    *u2.principal.lock() = Some(thurm_proto::Principal {
        kind: thurm_proto::PrincipalKind::Peer,
        uid: Some(502),
        ..Default::default()
    });

    // 2. Tailnet users & nodes.
    let (ts1, _rx3) = daemon.add_client();
    *ts1.principal.lock() = Some(thurm_proto::Principal {
        kind: thurm_proto::PrincipalKind::Tailscale,
        user_id: Some(10),
        node: Some("iphone".into()),
        ..Default::default()
    });
    let (ts2, _rx4) = daemon.add_client();
    *ts2.principal.lock() = Some(thurm_proto::Principal {
        kind: thurm_proto::PrincipalKind::Tailscale,
        user_id: Some(20),
        node: Some("iphone".into()),
        ..Default::default()
    });

    // 3. Unauthenticated connections (principal == None) must NEVER share a None == None bucket.
    let (anon1, _rx5) = daemon.add_client();
    let (anon2, _rx6) = daemon.add_client();

    let p_u1 = spawn();
    let p_ts1 = spawn();
    let p_anon1 = spawn();
    let p_anon1_arc = daemon.pane(p_anon1).unwrap();

    daemon
        .dispatch(
            &u1,
            Request::ClosePaneUndoable {
                pane: p_u1,
                undoable_for_secs: 60,
            },
        )
        .unwrap();
    daemon
        .dispatch(
            &ts1,
            Request::ClosePaneUndoable {
                pane: p_ts1,
                undoable_for_secs: 60,
            },
        )
        .unwrap();
    daemon
        .dispatch(
            &anon1,
            Request::ClosePaneUndoable {
                pane: p_anon1,
                undoable_for_secs: 60,
            },
        )
        .unwrap();

    // Cross-principal UndoClose attempts fail closed.
    assert!(daemon.dispatch(&u2, Request::UndoClose).is_err());
    assert!(daemon.dispatch(&ts2, Request::UndoClose).is_err());
    assert!(daemon.dispatch(&anon2, Request::UndoClose).is_err());

    // Disconnecting u1 does NOT discard LocalUid(501)'s stack: a fresh LocalUid(501) client can restore.
    daemon.remove_client(u1.id);
    let (u1_reconnected, _rx1b) = daemon.add_client();
    *u1_reconnected.principal.lock() = Some(thurm_proto::Principal {
        kind: thurm_proto::PrincipalKind::Peer,
        uid: Some(501),
        ..Default::default()
    });
    let Response::UndoRestored { panes } = daemon
        .dispatch(&u1_reconnected, Request::UndoClose)
        .unwrap()
    else {
        panic!("expected UndoRestored for u1_reconnected");
    };
    assert_eq!(panes[0].id, p_u1);

    // Tailnet caller restores its own pane.
    let Response::UndoRestored { panes } = daemon.dispatch(&ts1, Request::UndoClose).unwrap() else {
        panic!("expected UndoRestored for ts1");
    };
    assert_eq!(panes[0].id, p_ts1);

    // Disconnecting anon1 (Connection-scoped) evicts and hangs up its quarantined pane.
    daemon.remove_client(anon1.id);
    assert!(p_anon1_arc.state.lock().closed);
    assert!(daemon.dispatch(&anon1, Request::UndoClose).is_err());

    daemon.close_pane(p_u1);
    daemon.close_pane(p_ts1);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn undo_close_ttl_expiry_capacity_eviction_and_shutdown_cleanup() {
    let dir = test_dir("undo-close-ttl-cap");
    let daemon = Daemon::new(
        Config::default(),
        dir.join("s.sock"),
        dir.join("state"),
        Arc::new(AtomicBool::new(false)),
    );
    let (client, _rx) = daemon.add_client();
    *client.principal.lock() = Some(thurm_proto::Principal {
        kind: thurm_proto::PrincipalKind::Peer,
        uid: Some(unsafe { libc::getuid() }),
        ..Default::default()
    });

    let spawn = || {
        daemon
            .create_pane(
                CreatePane {
                    command: Some(vec!["sh".into(), "-c".into(), "sleep 30".into()]),
                    ..Default::default()
                },
                None,
            )
            .unwrap()
    };

    // 1. Deterministic TTL expiry via injectable Instant.
    let base = Instant::now();
    let p_exp = spawn();
    let p_exp_arc = daemon.pane(p_exp).unwrap();
    daemon
        .quarantine_panes_at(&client, vec![p_exp], 30, base)
        .unwrap();
    daemon.sweep_expired_undo_quarantine_at(base + Duration::from_secs(29));
    assert!(!p_exp_arc.state.lock().closed);
    assert!(
        daemon
            .undo_close_at(&client, base + Duration::from_secs(30))
            .is_err()
    );
    assert!(p_exp_arc.state.lock().closed);

    // 2. Per-scope capacity eviction (> MAX_UNDO_PER_SCOPE = 16) closes oldest quarantined pane.
    let mut panes = Vec::new();
    let mut arcs = Vec::new();
    for _ in 0..=undo::MAX_UNDO_PER_SCOPE {
        let id = spawn();
        arcs.push(daemon.pane(id).unwrap());
        panes.push(id);
    }
    for (i, &id) in panes.iter().enumerate() {
        daemon
            .quarantine_panes_at(&client, vec![id], 300, base + Duration::from_secs(i as u64))
            .unwrap();
    }
    assert!(
        arcs[0].state.lock().closed,
        "oldest entry beyond MAX_UNDO_PER_SCOPE must be evicted and closed"
    );
    for arc in &arcs[1..] {
        assert!(!arc.state.lock().closed);
    }

    // Shutdown drains and closes all remaining quarantined panes cleanly.
    daemon
        .dispatch(&client, Request::Shutdown { kill_panes: false })
        .unwrap();
    for arc in &arcs[1..] {
        assert!(
            arc.state.lock().closed,
            "shutdown must drain and close quarantined pane {}",
            arc.id
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn undo_close_suppresses_broadcasts_while_quarantined_and_handles_exit_in_quarantine() {
    let dir = test_dir("undo-close-quiet-exit");
    let daemon = Daemon::new(
        Config::default(),
        dir.join("s.sock"),
        dir.join("state"),
        Arc::new(AtomicBool::new(false)),
    );
    let (client, rx) = daemon.add_client();
    client.ui.store(true, Ordering::Relaxed);
    *client.principal.lock() = Some(thurm_proto::Principal {
        kind: thurm_proto::PrincipalKind::Peer,
        uid: Some(501),
        ..Default::default()
    });

    // 1. Suppresses Bell/Notify/PaneInfo while quarantined, resumes after restore.
    let p1 = daemon
        .create_pane(
            CreatePane {
                command: Some(vec!["sh".into(), "-c".into(), "sleep 30".into()]),
                ..Default::default()
            },
            None,
        )
        .unwrap();
    let pane1 = daemon.pane(p1).unwrap();
    daemon
        .dispatch(
            &client,
            Request::ClosePaneUndoable {
                pane: p1,
                undoable_for_secs: 60,
            },
        )
        .unwrap();
    let _ = drain_events(&client, &rx);

    daemon.parse_output(
        &pane1,
        b"\x07\x1b]9;hidden-notice\x07\x1b]7501;state=working:app=x\x1b\\",
        None,
    );
    let while_quarantined = drain_events(&client, &rx);
    assert!(
        while_quarantined.is_empty(),
        "quarantined pane must emit no broadcasts, got {while_quarantined:?}"
    );
    assert!(!daemon.unread.lock().contains(&p1));

    daemon.dispatch(&client, Request::UndoClose).unwrap();
    let _ = drain_events(&client, &rx);
    daemon.parse_output(&pane1, b"\x07", None);
    let after_restore = drain_events(&client, &rx);
    assert!(
        after_restore
            .iter()
            .any(|e| matches!(e, Event::Bell { pane } if *pane == p1)),
        "restored pane must emit broadcasts again, got {after_restore:?}"
    );
    daemon.close_pane(p1);

    // 2. Non-held pane whose process exits while in quarantine is reaped and pruned from undo stack.
    let p2 = daemon
        .create_pane(
            CreatePane {
                command: Some(vec!["sh".into(), "-c".into(), "sleep 30".into()]),
                hold: false,
                ..Default::default()
            },
            None,
        )
        .unwrap();
    let pane2 = daemon.pane(p2).unwrap();
    let pid2 = pane2.state.lock().pty.pid() as libc::pid_t;
    daemon
        .dispatch(
            &client,
            Request::ClosePaneUndoable {
                pane: p2,
                undoable_for_secs: 60,
            },
        )
        .unwrap();
    let _ = drain_events(&client, &rx);
    unsafe {
        libc::kill(-pid2, libc::SIGKILL);
        libc::kill(pid2, libc::SIGKILL);
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    while !pane2.state.lock().closed {
        assert!(Instant::now() < deadline, "dead quarantined pane never reaped");
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        drain_events(&client, &rx).is_empty(),
        "dead quarantined pane must not emit PaneExited or PaneClosed"
    );
    assert!(daemon.dispatch(&client, Request::UndoClose).is_err());

    // 3. Held pane whose process exits while in quarantine stays quiet and restores cleanly.
    let p3 = daemon
        .create_pane(
            CreatePane {
                command: Some(vec!["sh".into(), "-c".into(), "sleep 30".into()]),
                hold: true,
                ..Default::default()
            },
            None,
        )
        .unwrap();
    let pane3 = daemon.pane(p3).unwrap();
    let pid3 = pane3.state.lock().pty.pid() as libc::pid_t;
    daemon
        .dispatch(
            &client,
            Request::ClosePaneUndoable {
                pane: p3,
                undoable_for_secs: 60,
            },
        )
        .unwrap();
    let _ = drain_events(&client, &rx);
    unsafe {
        libc::kill(-pid3, libc::SIGKILL);
        libc::kill(pid3, libc::SIGKILL);
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    while pane3.state.lock().info.alive {
        assert!(Instant::now() < deadline, "held quarantined pane exit not observed");
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        drain_events(&client, &rx).is_empty(),
        "held quarantined pane must stay quiet until restored"
    );
    let Response::UndoRestored { panes } = daemon.dispatch(&client, Request::UndoClose).unwrap() else {
        panic!("expected held quarantined pane to restore");
    };
    assert_eq!(panes.len(), 1);
    assert_eq!(panes[0].id, p3);
    assert!(!panes[0].alive);
    daemon.close_pane(p3);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn undo_close_session_save_subscribe_todo_focus_and_git_reset() {
    let dir = test_dir("undo-close-session-todo-sub");
    let daemon = Daemon::new(
        Config::default(),
        dir.join("s.sock"),
        dir.join("state"),
        Arc::new(AtomicBool::new(false)),
    );
    let (client, rx) = daemon.add_client();
    client.ui.store(true, Ordering::Relaxed);
    client.todo.store(true, Ordering::Relaxed);
    client.delta_attach.store(true, Ordering::Relaxed);
    *client.principal.lock() = Some(thurm_proto::Principal {
        kind: thurm_proto::PrincipalKind::Peer,
        uid: Some(501),
        ..Default::default()
    });

    let p1 = daemon
        .create_pane(
            CreatePane {
                command: Some(vec!["sh".into(), "-c".into(), "sleep 30".into()]),
                ..Default::default()
            },
            None,
        )
        .unwrap();
    let pane1 = daemon.pane(p1).unwrap();
    daemon.parse_output(&pane1, b"hello-attach-restore\r\n", None);
    let ring_seq_before = pane1.state.lock().ring.head_seq();

    // Focus p1 and mark git_pending = true to verify FocusLog::now cleanup and git reset on restore.
    daemon
        .dispatch(
            &client,
            Request::Focus {
                pane: p1,
                focused: true,
            },
        )
        .unwrap();
    assert!(!daemon.focus.lock().focused_clients().is_empty());
    {
        let mut st = pane1.state.lock();
        st.git_pending = true;
        st.git_probe = Some((Instant::now(), "/tmp".into()));
    }

    // Add a pane-scoped todo list and a named todo list.
    let pane_todo = thurm_proto::TodoListKey::Pane(p1);
    let named_todo = thurm_proto::TodoListKey::Named("keep".into());
    daemon
        .dispatch(
            &client,
            Request::TodoMutate {
                list: pane_todo.clone(),
                op: thurm_proto::TodoOp::AddItem {
                    group: Some("G".into()),
                    text: "survive-undo".into(),
                },
            },
        )
        .unwrap();
    daemon
        .dispatch(
            &client,
            Request::TodoMutate {
                list: named_todo.clone(),
                op: thurm_proto::TodoOp::AddItem {
                    group: Some("G".into()),
                    text: "always-visible".into(),
                },
            },
        )
        .unwrap();
    let _ = drain_events(&client, &rx);

    // Close p1 undoably.
    daemon
        .dispatch(
            &client,
            Request::ClosePaneUndoable {
                pane: p1,
                undoable_for_secs: 60,
            },
        )
        .unwrap();
    let _ = drain_events(&client, &rx);

    // FocusLog::now cleared on close.
    assert!(daemon.focus.lock().focused_clients().is_empty());
    let Response::FocusHistory(hist) = daemon.dispatch(&client, Request::FocusHistory).unwrap()
    else {
        panic!("expected FocusHistory");
    };
    assert!(!hist.iter().any(|r| r.pane == p1));

    // TodoStore hides and rejects quarantined pane's list, while keeping named lists.
    let Response::TodoLists(lists) = daemon.dispatch(&client, Request::TodoListAll).unwrap() else {
        panic!("expected TodoLists");
    };
    assert_eq!(lists.len(), 1);
    assert_eq!(lists[0].list, named_todo);
    assert!(
        daemon
            .dispatch(
                &client,
                Request::TodoGet {
                    list: pane_todo.clone()
                }
            )
            .is_err()
    );
    assert!(
        daemon
            .dispatch(
                &client,
                Request::TodoSet {
                    list: pane_todo.clone(),
                    groups: vec![],
                    next_id: None
                }
            )
            .is_err()
    );
    assert!(
        daemon
            .dispatch(
                &client,
                Request::TodoMutate {
                    list: pane_todo.clone(),
                    op: thurm_proto::TodoOp::Next
                }
            )
            .is_err()
    );
    assert!(
        daemon
            .dispatch(
                &client,
                Request::TodoClear {
                    list: pane_todo.clone()
                }
            )
            .is_err()
    );

    // save_session excludes quarantined panes.
    daemon.save_session_now().unwrap();
    let snap = crate::persist::Store::new(dir.join("state"))
        .load()
        .unwrap();
    assert!(!snap.panes.iter().any(|p| p.id == p1));

    // Restore via UndoClose: re-broadcasts TodoChanged, resets git_pending/git_probe, and
    // re-includes pane in save_session.
    daemon.dispatch(&client, Request::UndoClose).unwrap();
    let restored_events = drain_events(&client, &rx);
    assert!(
        restored_events.iter().any(|e| matches!(
            e,
            Event::TodoChanged { list, state: Some(st) }
                if *list == pane_todo && st.groups.len() == 1
        )),
        "expected TodoChanged for restored pane, got {restored_events:?}"
    );
    {
        let st = pane1.state.lock();
        assert!(!st.git_pending);
        assert!(st.git_probe.is_none());
    }
    let Response::TodoLists(lists_after) = daemon.dispatch(&client, Request::TodoListAll).unwrap()
    else {
        panic!("expected TodoLists");
    };
    assert_eq!(lists_after.len(), 2);

    daemon.save_session_now().unwrap();
    let snap_after = crate::persist::Store::new(dir.join("state"))
        .load()
        .unwrap();
    assert!(snap_after.panes.iter().any(|p| p.id == p1));

    // Subscribe & SubscribeSince after UndoClose deliver Attach / AttachDelta cleanly.
    daemon.parse_output(&pane1, b"delta-after-restore\r\n", None);
    let _ = drain_events(&client, &rx);
    daemon.handle(&client, 101, Request::SubscribeSince { pane: p1, since_seq: ring_seq_before });
    let sub_since_evs = drain_events(&client, &rx);
    assert!(
        sub_since_evs.iter().any(|e| matches!(
            e,
            Event::AttachDelta { pane, data, .. }
                if *pane == p1 && String::from_utf8_lossy(data).contains("delta-after-restore")
        )),
        "expected AttachDelta after restore, got {sub_since_evs:?}"
    );

    daemon.handle(&client, 102, Request::Unsubscribe { pane: p1 });
    let _ = drain_events(&client, &rx);
    daemon.handle(&client, 103, Request::Subscribe { pane: p1 });
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut saw_attach = false;
    while Instant::now() < deadline {
        if drain_events(&client, &rx)
            .iter()
            .any(|e| matches!(e, Event::Attach { pane, state, .. } if *pane == p1 && String::from_utf8_lossy(state).contains("hello-attach-restore")))
        {
            saw_attach = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(saw_attach, "Subscribe after UndoClose must deliver Attach with preserved scrollback");

    daemon.close_pane(p1);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn undo_close_finalized_late_output_guards_and_upgrade_reap() {
    let dir = test_dir("undo-close-finalized-upgrade");
    let daemon = Daemon::new(
        Config::default(),
        dir.join("s.sock"),
        dir.join("state"),
        Arc::new(AtomicBool::new(false)),
    );
    let (client, rx) = daemon.add_client();
    client.ui.store(true, Ordering::Relaxed);
    *client.principal.lock() = Some(thurm_proto::Principal {
        kind: thurm_proto::PrincipalKind::Peer,
        uid: Some(501),
        ..Default::default()
    });

    // 1. Finalized pane (closed = true, quarantined = false) suppresses late output broadcasts
    //    during the 3s SIGHUP grace window.
    let p1 = daemon
        .create_pane(
            CreatePane {
                command: Some(vec!["sh".into(), "-c".into(), "sleep 30".into()]),
                ..Default::default()
            },
            None,
        )
        .unwrap();
    let pane1 = daemon.pane(p1).unwrap();
    let base = Instant::now();
    daemon
        .quarantine_panes_at(&client, vec![p1], 10, base)
        .unwrap();
    daemon.sweep_expired_undo_quarantine_at(base + Duration::from_secs(10));
    assert!(pane1.state.lock().closed);
    assert!(!pane1.state.lock().quarantined);
    let _ = drain_events(&client, &rx);

    let _waiter = daemon.state_notify.register();
    let epoch_before = daemon.state_notify.snapshot();
    daemon.parse_output(
        &pane1,
        b"\x07\x1b]9;late-grace-notice\x07\x1b]7501;state=working:app=x\x1b\\",
        None,
    );
    assert!(
        drain_events(&client, &rx).is_empty(),
        "finalized pane must not broadcast late output"
    );
    assert!(!daemon.unread.lock().contains(&p1));
    assert_eq!(daemon.state_notify.snapshot(), epoch_before);

    // 2. with_pane, Request::Input, flush_pending_meta, and Connection disconnect race guards.
    let p2 = daemon
        .create_pane(
            CreatePane {
                command: Some(vec!["sh".into(), "-c".into(), "sleep 30".into()]),
                ..Default::default()
            },
            None,
        )
        .unwrap();
    let pane2 = daemon.pane(p2).unwrap();
    pane2.merge_pending_meta(PendingInputMeta::from_bytes(client.id, false, b"hi"));
    {
        let mut st = pane2.state.lock();
        st.quarantined = true;
        daemon.flush_pending_meta(&pane2, &mut st);
        assert!(pane2.take_pending_meta().is_none());
    }
    assert!(daemon.with_pane(p2, |_, _| ()).is_err());
    assert!(
        daemon
            .dispatch(
                &client,
                Request::Input {
                    pane: p2,
                    data: b"x".to_vec(),
                }
            )
            .is_err()
    );
    {
        let mut st = pane2.state.lock();
        st.quarantined = false;
        st.restoring = true;
        assert!(st.is_hidden());
    }
    assert!(daemon.with_pane(p2, |_, _| ()).is_err());
    assert!(daemon.prepare_subscribe(&client, p2, None).is_err());
    assert!(
        daemon
            .dispatch(
                &client,
                Request::Input {
                    pane: p2,
                    data: b"x".to_vec(),
                }
            )
            .is_err()
    );
    {
        let mut st = pane2.state.lock();
        assert!(st.prepare_attach(&pane2, vec![(client.clone(), false)]).is_none());
        st.restoring = false;
        assert!(!st.is_hidden());
    }

    // handing_over bypasses quarantine and performs immediate close.
    daemon.set_handing_over(true);
    daemon
        .dispatch(
            &client,
            Request::ClosePaneUndoable {
                pane: p2,
                undoable_for_secs: 60,
            },
        )
        .unwrap();
    assert!(pane2.state.lock().closed);
    assert!(daemon.dispatch(&client, Request::UndoClose).is_err());
    daemon.set_handing_over(false);

    // Connection disconnect race: client.gone == true before quarantine_panes_at finishes.
    let p2_conn = daemon
        .create_pane(
            CreatePane {
                command: Some(vec!["sh".into(), "-c".into(), "sleep 30".into()]),
                ..Default::default()
            },
            None,
        )
        .unwrap();
    let pane2_conn = daemon.pane(p2_conn).unwrap();
    let (anon, _anon_rx) = daemon.add_client();
    anon.gone.store(true, Ordering::SeqCst);
    daemon
        .quarantine_panes_at(&anon, vec![p2_conn], 60, base)
        .unwrap();
    assert!(pane2_conn.state.lock().closed);

    // 3. Upgrade drain synchronously kills & reaps multiple SIGHUP-ignoring children concurrently.
    let mut upgrade_panes = Vec::new();
    let mut upgrade_pids = Vec::new();
    for _ in 0..3 {
        let id = daemon
            .create_pane(
                CreatePane {
                    command: Some(vec![
                        "sh".into(),
                        "-c".into(),
                        "trap '' HUP; sleep 30".into(),
                    ]),
                    ..Default::default()
                },
                None,
            )
            .unwrap();
        let arc = daemon.pane(id).unwrap();
        upgrade_pids.push(arc.state.lock().pty.pid() as libc::pid_t);
        upgrade_panes.push((id, arc));
    }
    for &(id, _) in &upgrade_panes {
        daemon
            .dispatch(
                &client,
                Request::ClosePaneUndoable {
                    pane: id,
                    undoable_for_secs: 60,
                },
            )
            .unwrap();
    }
    assert!(!daemon.resumes_pending());
    let reap_started = Instant::now();
    daemon.drain_and_reap_undo_quarantine_for_upgrade();
    assert!(
        reap_started.elapsed() < Duration::from_secs(2),
        "upgrade drain should reap all quarantined panes concurrently in <= ~1.2s"
    );
    for ((_, arc), pid) in upgrade_panes.iter().zip(upgrade_pids) {
        assert!(arc.state.lock().closed);
        assert_eq!(
            unsafe { libc::kill(pid, 0) },
            -1,
            "upgrade drain must synchronously kill and reap quarantined child {pid}"
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn tailnet_callers_are_refused_modes_and_keys_mode_only_goes_to_ext_ui() {
    let dir = test_dir("modes-acl");
    let daemon = Daemon::new(
        Config::default(),
        dir.join("s.sock"),
        dir.join("state"),
        Arc::new(AtomicBool::new(false)),
    );

    let (local_ui, rx_local_ui) = daemon.add_client();
    local_ui.ui.store(true, Ordering::Relaxed);
    local_ui.ext.store(true, Ordering::Relaxed);
    local_ui.ext_ui.store(true, Ordering::Relaxed);

    let (local_cli, rx_local_cli) = daemon.add_client();
    local_cli.ext.store(true, Ordering::Relaxed);

    let (remote_app, rx_remote) = daemon.add_client();
    remote_app.ui.store(true, Ordering::Relaxed);
    remote_app.passive_ui.store(true, Ordering::Relaxed);
    remote_app.ext.store(true, Ordering::Relaxed);
    remote_app.remote_ext_ui.store(true, Ordering::Relaxed);
    *remote_app.principal.lock() = Some(thurm_proto::Principal {
        kind: thurm_proto::PrincipalKind::Tailscale,
        display: "user@example.com".into(),
        ..Default::default()
    });

    let (mobile_app, rx_mobile) = daemon.add_client();
    mobile_app.ui.store(true, Ordering::Relaxed);
    mobile_app.ext.store(true, Ordering::Relaxed);
    mobile_app.mobile_ext_ui.store(true, Ordering::Relaxed);

    // Tailnet callers cannot define, remove, enter, or exit modes.
    for method_name in [
        thurm_proto::ext::method::MODES_DEFINE,
        thurm_proto::ext::method::MODES_REMOVE,
        thurm_proto::ext::method::MODES_ENTER,
        thurm_proto::ext::method::MODES_EXIT,
    ] {
        let err = daemon
            .ext_call(&remote_app, method_name, serde_json::json!({ "name": "resize" }))
            .unwrap_err();
        assert!(err.contains("tailnet"), "{method_name}: {err}");
    }

    // Local plugin/CLI defines resize mode and enters it; only CAP_EXT_UI receives keys.mode.
    daemon
        .ext_call(
            &local_cli,
            thurm_proto::ext::method::MODES_DEFINE,
            serde_json::json!({
                "name": "resize",
                "bindings": [{ "key": "h", "action": "resize_left" }]
            }),
        )
        .unwrap();
    // Drain actions.changed before checking keys.mode.
    while rx_local_ui.try_recv().is_ok() {}
    while rx_mobile.try_recv().is_ok() {}

    daemon
        .ext_call(
            &local_cli,
            thurm_proto::ext::method::MODES_ENTER,
            serde_json::json!({ "name": "resize" }),
        )
        .unwrap();

    let mut saw_local_ui = false;
    while let Ok(msg) = rx_local_ui.try_recv() {
        if let ServerMessage::Event(Event::Ext { name, payload }) = msg
            && name == thurm_proto::ext::notice::MODE_CHANGE
        {
            let v: serde_json::Value = serde_json::from_str(&payload).unwrap();
            assert_eq!(v["mode"], "resize");
            saw_local_ui = true;
        }
    }
    assert!(saw_local_ui, "expected keys.mode on CAP_EXT_UI client");

    for (label, rx) in [
        ("cli", &rx_local_cli),
        ("remote_ext_ui", &rx_remote),
        ("mobile_ext_ui", &rx_mobile),
    ] {
        while let Ok(msg) = rx.try_recv() {
            if let ServerMessage::Event(Event::Ext { name, .. }) = msg {
                assert_ne!(
                    name,
                    thurm_proto::ext::notice::MODE_CHANGE,
                    "{label} must not receive keys.mode"
                );
            }
        }
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn idle_suspend_parks_scrollback_keeps_readonly_rpcs_parked_and_wakes_on_capture() {
    use std::os::unix::fs::PermissionsExt;

    let dir = test_dir("idle-suspend-basic");
    let mut cfg = Config::default();
    cfg.session.idle_suspend_secs = 1800;
    let daemon = Daemon::new(
        cfg,
        dir.join("s.sock"),
        dir.join("state"),
        Arc::new(AtomicBool::new(false)),
    );
    let (client, _rx) = daemon.add_client();
    let pane_id = daemon
        .create_pane(
            CreatePane {
                command: Some(vec!["/bin/sh".into(), "-c".into(), "sleep 60".into()]),
                size: PaneSize {
                    cols: 60,
                    rows: 10,
                    cell_width: 8,
                    cell_height: 16,
                },
                ..Default::default()
            },
            None,
        )
        .unwrap();
    let pane = daemon.pane(pane_id).unwrap();

    let mut batch = String::from("\x1b]2;park-title\x07");
    for i in 0..3000 {
        batch.push_str(&format!("line-{i:04}\r\n"));
    }
    batch.push_str("active-prompt$ ");
    daemon.parse_output(&pane, batch.as_bytes(), None);

    let (expected_full, resident_before) = {
        let st = pane.state.lock();
        (
            st.term.capture(&thurm_proto::CaptureOpts {
                lines: None,
                scrollback: true,
                ansi: false,
            }),
            st.term.primary_resident_bytes(),
        )
    };
    assert!(expected_full.contains("line-0000"));
    assert!(expected_full.contains("line-2999"));

    // Not idle yet: does not park.
    daemon.park_idle_panes_now();
    assert!(daemon.suspended_file_of(pane_id).is_none());

    // Attached/subscribed client blocks parking even when idle.
    daemon.backdate_pane_activity(pane_id, Duration::from_secs(2000));
    daemon
        .dispatch(&client, Request::Subscribe { pane: pane_id })
        .unwrap();
    daemon.park_idle_panes_now();
    assert!(daemon.suspended_file_of(pane_id).is_none());

    // Unsubscribe and backdate: now parks cleanly.
    daemon
        .dispatch(&client, Request::Unsubscribe { pane: pane_id })
        .unwrap();
    daemon.backdate_pane_activity(pane_id, Duration::from_secs(2000));
    daemon.park_idle_panes_now();

    let seal_path = daemon.suspended_file_of(pane_id).expect("pane should be parked");
    assert!(seal_path.exists());
    let mode = std::fs::metadata(&seal_path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    {
        let st = pane.state.lock();
        assert_eq!(st.term.scrollback_rows(), 0);
        assert!(st.term.primary_resident_bytes() < resident_before);
    }

    // Read-only RPCs and screen-only capture MUST NOT wake the parked pane.
    match daemon.dispatch(&client, Request::ListPanes).unwrap() {
        Response::Panes(list) => assert_eq!(list[0].title, "park-title"),
        other => panic!("unexpected ListPanes response: {other:?}"),
    }
    assert!(daemon.dispatch(&client, Request::PaneModes { pane: pane_id }).is_ok());
    let screen_only = match daemon
        .dispatch(
            &client,
            Request::Capture {
                pane: pane_id,
                opts: thurm_proto::CaptureOpts {
                    lines: None,
                    scrollback: false,
                    ansi: false,
                },
            },
        )
        .unwrap()
    {
        Response::Text(t) => t,
        other => panic!("unexpected Capture response: {other:?}"),
    };
    assert!(screen_only.contains("active-prompt$"));
    assert!(!screen_only.contains("line-0000"));
    assert!(
        daemon.suspended_file_of(pane_id).is_some(),
        "read-only RPCs must not wake a parked pane"
    );

    // Scrollback capture transparently wakes, restores exact scrollback, and unlinks sealed file.
    let restored_full = match daemon
        .dispatch(
            &client,
            Request::Capture {
                pane: pane_id,
                opts: thurm_proto::CaptureOpts {
                    lines: None,
                    scrollback: true,
                    ansi: false,
                },
            },
        )
        .unwrap()
    {
        Response::Text(t) => t,
        other => panic!("unexpected Capture response: {other:?}"),
    };
    assert_eq!(restored_full, expected_full);
    assert!(daemon.suspended_file_of(pane_id).is_none());
    assert!(!seal_path.exists());

    daemon.close_pane(pane_id);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn idle_suspend_preserves_live_pty_output_ordering_and_wakes_on_subscribe_and_input() {
    let dir = test_dir("idle-suspend-live-output");
    let mut cfg = Config::default();
    cfg.session.idle_suspend_secs = 60;
    let daemon = Daemon::new(
        cfg,
        dir.join("s.sock"),
        dir.join("state"),
        Arc::new(AtomicBool::new(false)),
    );
    let (client, rx) = daemon.add_client();
    let pane_id = daemon
        .create_pane(
            CreatePane {
                command: Some(vec!["/bin/sh".into(), "-c".into(), "sleep 60".into()]),
                size: PaneSize {
                    cols: 60,
                    rows: 8,
                    cell_width: 8,
                    cell_height: 16,
                },
                ..Default::default()
            },
            None,
        )
        .unwrap();
    let pane = daemon.pane(pane_id).unwrap();

    let mut initial = String::new();
    for i in 0..80 {
        initial.push_str(&format!("old-line-{i:03}\r\n"));
    }
    daemon.parse_output(&pane, initial.as_bytes(), None);
    daemon.backdate_pane_activity(pane_id, Duration::from_secs(120));
    daemon.park_idle_panes_now();
    let seal_path = daemon.suspended_file_of(pane_id).expect("parked");

    // Live PTY output arrives while parked: stays parked, buffers new output after suspended history.
    let mut live_delta = String::new();
    for j in 0..30 {
        live_delta.push_str(&format!("live-during-{j:03}\r\n"));
    }
    live_delta.push_str("tail-prompt>");
    daemon.parse_output(&pane, live_delta.as_bytes(), None);
    assert!(daemon.suspended_file_of(pane_id).is_some());

    // Subscribe wakes pane and sends full ordered scrollback in Event::Attach.
    daemon
        .dispatch(&client, Request::Subscribe { pane: pane_id })
        .unwrap();
    assert!(daemon.suspended_file_of(pane_id).is_none());
    assert!(!seal_path.exists());

    let mut attach_bytes = None;
    while let Ok(msg) = rx.try_recv() {
        if let ServerMessage::Event(Event::Attach { pane, state, .. }) = msg
            && pane == pane_id
        {
            attach_bytes = Some(state);
        }
    }
    let attach_bytes = attach_bytes.expect("expected Event::Attach");
    let mut replay_term = Terminal::new(
        PaneSize {
            cols: 60,
            rows: 8,
            cell_width: 8,
            cell_height: 16,
        },
        EngineConfig::default(),
    );
    replay_term.replay(&attach_bytes);
    let replayed = replay_term.capture(&thurm_proto::CaptureOpts {
        lines: None,
        scrollback: true,
        ansi: false,
    });
    let pos_old = replayed.find("old-line-000").expect("old-line-000 missing");
    let pos_old_last = replayed.find("old-line-079").expect("old-line-079 missing");
    let pos_live = replayed.find("live-during-000").expect("live-during-000 missing");
    let pos_tail = replayed.find("tail-prompt>").expect("tail-prompt> missing");
    assert!(pos_old < pos_old_last && pos_old_last < pos_live && pos_live < pos_tail, "{replayed}");

    // Unsubscribe, re-park, and verify Request::Input wakes transparently.
    daemon
        .dispatch(&client, Request::Unsubscribe { pane: pane_id })
        .unwrap();
    daemon.backdate_pane_activity(pane_id, Duration::from_secs(120));
    daemon.park_idle_panes_now();
    assert!(daemon.suspended_file_of(pane_id).is_some());

    daemon
        .dispatch(
            &client,
            Request::Input {
                pane: pane_id,
                data: b"echo hi\r".to_vec(),
            },
        )
        .unwrap();
    assert!(daemon.suspended_file_of(pane_id).is_none());

    daemon.close_pane(pane_id);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn idle_suspend_epoch_race_corrupt_file_and_lifecycle_cleanup() {
    let dir = test_dir("idle-suspend-lifecycle");
    let mut cfg = Config::default();
    cfg.session.idle_suspend_secs = 60;
    let daemon = Daemon::new(
        cfg.clone(),
        dir.join("s.sock"),
        dir.join("state"),
        Arc::new(AtomicBool::new(false)),
    );
    let (client, _rx) = daemon.add_client();

    // 1. Pre-existing stale `.seal` file is swept on Daemon::new.
    let stale_file = dir.join("state").join("suspend").join("stale-pane.seal");
    std::fs::create_dir_all(stale_file.parent().unwrap()).unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(
            stale_file.parent().unwrap(),
            std::fs::Permissions::from_mode(0o700),
        )
        .unwrap();
    }
    std::fs::write(&stale_file, b"leftover-from-crash").unwrap();
    let sweep_check = Daemon::new(
        cfg,
        dir.join("s2.sock"),
        dir.join("state"),
        Arc::new(AtomicBool::new(false)),
    );
    assert!(!stale_file.exists(), "stale .seal file must be swept on startup");
    drop(sweep_check);

    // 2. Generation race during off-lock seal discards temp file without losing scrollback.
    let p1 = daemon
        .create_pane(
            CreatePane {
                command: Some(vec!["/bin/sh".into(), "-c".into(), "sleep 60".into()]),
                size: PaneSize {
                    cols: 50,
                    rows: 8,
                    cell_width: 8,
                    cell_height: 16,
                },
                ..Default::default()
            },
            None,
        )
        .unwrap();
    let pane1 = daemon.pane(p1).unwrap();
    let mut data = String::new();
    for i in 0..60 {
        data.push_str(&format!("race-line-{i:02}\r\n"));
    }
    daemon.parse_output(&pane1, data.as_bytes(), None);
    daemon.backdate_pane_activity(p1, Duration::from_secs(120));
    let job = daemon
        .prepare_idle_suspend_job(&pane1, 60, suspend::MIN_SUSPEND_SCROLLBACK_ROWS)
        .expect("eligible job");
    // Simulate concurrent activity bumping epoch before off-lock job commits.
    daemon.parse_output(&pane1, b"concurrent-line\r\n", None);
    daemon.run_idle_suspend_job(job);
    assert!(daemon.suspended_file_of(p1).is_none());
    assert!(pane1.state.lock().term.scrollback_rows() > 0);
    let suspend_dir = dir.join("state").join("suspend");
    if suspend_dir.exists() {
        assert_eq!(std::fs::read_dir(&suspend_dir).unwrap().count(), 0);
    }

    // 3. Corrupt sealed file degrades gracefully on wake without crashing.
    daemon.backdate_pane_activity(p1, Duration::from_secs(120));
    daemon.park_idle_panes_now();
    let corrupt_path = daemon.suspended_file_of(p1).expect("parked");
    std::fs::write(&corrupt_path, b"corrupted-ciphertext").unwrap();
    let cap = daemon.capture_pane(
        p1,
        &thurm_proto::CaptureOpts {
            lines: None,
            scrollback: true,
            ansi: false,
        },
    );
    assert!(cap.is_ok(), "corrupt file must degrade gracefully");
    assert!(daemon.suspended_file_of(p1).is_none());
    assert!(!corrupt_path.exists());

    // 4. Quarantine / undo-close preserves suspended file until expired, then unlinks it;
    //    close_pane and shutdown also unlink sealed files.
    daemon.parse_output(&pane1, data.as_bytes(), None);
    daemon.backdate_pane_activity(p1, Duration::from_secs(120));
    daemon.park_idle_panes_now();
    let q_path = daemon.suspended_file_of(p1).expect("parked before quarantine");
    let t0 = Instant::now();
    daemon
        .quarantine_panes_at(&client, vec![p1], 30, t0)
        .unwrap();
    assert!(q_path.exists(), "undo quarantine keeps sealed file while undoable");
    // While quarantined, pane is ineligible for new parking too.
    daemon.park_idle_panes_now();
    daemon.sweep_expired_undo_quarantine_at(t0 + Duration::from_secs(31));
    assert!(!q_path.exists(), "evicted quarantine pane must unlink sealed file");

    // Create p2, park it, and verify notify_shutdown unlinks its sealed file.
    let p2 = daemon
        .create_pane(
            CreatePane {
                command: Some(vec!["/bin/sh".into(), "-c".into(), "sleep 60".into()]),
                size: PaneSize {
                    cols: 50,
                    rows: 8,
                    cell_width: 8,
                    cell_height: 16,
                },
                ..Default::default()
            },
            None,
        )
        .unwrap();
    let pane2 = daemon.pane(p2).unwrap();
    daemon.parse_output(&pane2, data.as_bytes(), None);
    daemon.backdate_pane_activity(p2, Duration::from_secs(120));
    daemon.park_idle_panes_now();
    let p2_path = daemon.suspended_file_of(p2).expect("parked p2");
    assert!(p2_path.exists());
    daemon.notify_shutdown();
    assert!(!p2_path.exists(), "shutdown must unlink sealed files");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn idle_suspend_disabled_zero_undo_restore_concurrent_wake_and_handoff() {
    let dir = test_dir("idle-suspend-extra");

    // 1. `idle_suspend_secs = 0` disables parking.
    let mut disabled_cfg = Config::default();
    disabled_cfg.session.idle_suspend_secs = 0;
    let disabled_daemon = Daemon::new(
        disabled_cfg,
        dir.join("disabled.sock"),
        dir.join("disabled-state"),
        Arc::new(AtomicBool::new(false)),
    );
    let dp = disabled_daemon
        .create_pane(
            CreatePane {
                command: Some(vec!["/bin/sh".into(), "-c".into(), "sleep 60".into()]),
                size: PaneSize {
                    cols: 50,
                    rows: 8,
                    cell_width: 8,
                    cell_height: 16,
                },
                ..Default::default()
            },
            None,
        )
        .unwrap();
    let d_pane = disabled_daemon.pane(dp).unwrap();
    let mut lines = String::new();
    for i in 0..80 {
        lines.push_str(&format!("line-{i:03}\r\n"));
    }
    disabled_daemon.parse_output(&d_pane, lines.as_bytes(), None);
    disabled_daemon.backdate_pane_activity(dp, Duration::from_secs(100_000));
    disabled_daemon.park_idle_panes_now();
    assert!(disabled_daemon.suspended_file_of(dp).is_none());
    disabled_daemon.close_pane(dp);

    // 2. UndoClose restores parked pane; concurrent wakes deduplicate; wake_all_suspended_panes wakes for handoff.
    let mut cfg = Config::default();
    cfg.session.idle_suspend_secs = 60;
    let daemon = Daemon::new(
        cfg,
        dir.join("s.sock"),
        dir.join("state"),
        Arc::new(AtomicBool::new(false)),
    );
    let (client, _rx) = daemon.add_client();
    let p = daemon
        .create_pane(
            CreatePane {
                command: Some(vec!["/bin/sh".into(), "-c".into(), "sleep 60".into()]),
                size: PaneSize {
                    cols: 50,
                    rows: 8,
                    cell_width: 8,
                    cell_height: 16,
                },
                ..Default::default()
            },
            None,
        )
        .unwrap();
    let pane = daemon.pane(p).unwrap();
    daemon.parse_output(&pane, lines.as_bytes(), None);
    daemon.backdate_pane_activity(p, Duration::from_secs(120));
    daemon.park_idle_panes_now();
    let seal_path = daemon.suspended_file_of(p).expect("parked");

    // Quarantine and then undo close: sealed file survives quarantine and restores cleanly.
    let t0 = Instant::now();
    daemon
        .quarantine_panes_at(&client, vec![p], 30, t0)
        .unwrap();
    assert!(seal_path.exists());
    let restored = daemon.undo_close_at(&client, t0 + Duration::from_secs(1)).unwrap();
    assert_eq!(restored.len(), 1);
    assert!(seal_path.exists());

    // Concurrent wakes across 4 threads deduplicate safely via wake_lock.
    let handles: Vec<_> = (0..4)
        .map(|_| {
            let d = daemon.clone();
            std::thread::spawn(move || {
                d.capture_pane(
                    p,
                    &thurm_proto::CaptureOpts {
                        lines: None,
                        scrollback: true,
                        ansi: false,
                    },
                )
                .unwrap()
            })
        })
        .collect();
    for h in handles {
        let cap = h.join().unwrap();
        assert!(cap.contains("line-000"), "{cap}");
        assert!(cap.contains("line-079"), "{cap}");
    }
    assert!(daemon.suspended_file_of(p).is_none());
    assert!(!seal_path.exists());

    // Re-park and verify wake_all_suspended_panes wakes before handoff.
    daemon.backdate_pane_activity(p, Duration::from_secs(120));
    daemon.park_idle_panes_now();
    let seal2 = daemon.suspended_file_of(p).expect("re-parked");
    daemon.wake_all_suspended_panes();
    assert!(daemon.suspended_file_of(p).is_none());
    assert!(!seal2.exists());
    assert!(pane.state.lock().term.scrollback_rows() >= 70);

    daemon.close_pane(p);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn idle_suspend_mid_suspending_resize_invalidates_job_and_preserves_resized_state() {
    let dir = test_dir("idle-suspend-resize-race");
    let mut cfg = Config::default();
    cfg.session.idle_suspend_secs = 60;
    let daemon = Daemon::new(
        cfg,
        dir.join("s.sock"),
        dir.join("state"),
        Arc::new(AtomicBool::new(false)),
    );
    let (client, _rx) = daemon.add_client();
    let p = daemon
        .create_pane(
            CreatePane {
                command: Some(vec!["/bin/sh".into(), "-c".into(), "sleep 60".into()]),
                size: PaneSize {
                    cols: 40,
                    rows: 8,
                    cell_width: 8,
                    cell_height: 16,
                },
                ..Default::default()
            },
            None,
        )
        .unwrap();
    let pane = daemon.pane(p).unwrap();
    let mut lines = String::new();
    for i in 0..60 {
        lines.push_str(&format!("resize-line-{i:03}\r\n"));
    }
    daemon.parse_output(&pane, lines.as_bytes(), None);
    daemon.backdate_pane_activity(p, Duration::from_secs(120));

    let job = daemon
        .prepare_idle_suspend_job(&pane, 60, suspend::MIN_SUSPEND_SCROLLBACK_ROWS)
        .expect("eligible job");

    // Concurrent resize mutates st.term while Suspending (even if another client holds no wake).
    let resized_to = PaneSize {
        cols: 60,
        rows: 12,
        cell_width: 8,
        cell_height: 16,
    };
    daemon
        .dispatch(
            &client,
            Request::Resize {
                pane: p,
                size: resized_to,
            },
        )
        .unwrap();

    // Now the in-flight job completes: must abort commit via term_generation/epoch check and unlink temp file.
    daemon.run_idle_suspend_job(job);
    assert!(daemon.suspended_file_of(p).is_none());
    {
        let st = pane.state.lock();
        assert_eq!(st.info.size, resized_to);
        assert_eq!(st.term.size(), resized_to);
        assert!(st.term.scrollback_rows() > 0);
    }
    let suspend_dir = dir.join("state").join("suspend");
    if suspend_dir.exists() {
        assert_eq!(std::fs::read_dir(&suspend_dir).unwrap().count(), 0);
    }

    daemon.close_pane(p);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn idle_suspend_ed3_and_ris_while_parked_never_resurrect_cleared_scrollback_and_input_wakes_first() {
    let dir = test_dir("idle-suspend-ed3-ris");
    let mut cfg = Config::default();
    cfg.session.idle_suspend_secs = 60;
    let daemon = Daemon::new(
        cfg,
        dir.join("s.sock"),
        dir.join("state"),
        Arc::new(AtomicBool::new(false)),
    );
    let (client, _rx) = daemon.add_client();
    let p = daemon
        .create_pane(
            CreatePane {
                command: Some(vec!["/bin/sh".into(), "-c".into(), "sleep 60".into()]),
                size: PaneSize {
                    cols: 50,
                    rows: 8,
                    cell_width: 8,
                    cell_height: 16,
                },
                ..Default::default()
            },
            None,
        )
        .unwrap();
    let pane = daemon.pane(p).unwrap();

    let mut old_data = String::new();
    for i in 0..80 {
        old_data.push_str(&format!("secret-old-history-{i:03}\r\n"));
    }
    daemon.parse_output(&pane, old_data.as_bytes(), None);
    daemon.backdate_pane_activity(p, Duration::from_secs(120));
    daemon.park_idle_panes_now();
    let seal1 = daemon.suspended_file_of(p).expect("parked before ED 3");
    assert!(seal1.exists());

    // PTY emits split `\x1b[3` + `J` while parked -> immediately clears suspension & unlinks file.
    daemon.parse_output(&pane, b"before-ed3\x1b[3", None);
    assert!(daemon.suspended_file_of(p).is_some());
    daemon.parse_output(&pane, b"Jafter-ed3\r\n", None);
    assert!(daemon.suspended_file_of(p).is_none());
    assert!(!seal1.exists(), "ED 3 while parked must unlink sealed file");

    let cap1 = match daemon
        .dispatch(
            &client,
            Request::Capture {
                pane: p,
                opts: thurm_proto::CaptureOpts {
                    lines: None,
                    scrollback: true,
                    ansi: false,
                },
            },
        )
        .unwrap()
    {
        Response::Text(t) => t,
        other => panic!("unexpected: {other:?}"),
    };
    assert!(
        !cap1.contains("secret-old-history-000"),
        "ED 3 cleared scrollback must NEVER resurrect: {cap1}"
    );
    assert!(cap1.contains("after-ed3"), "{cap1}");

    // Populate again, park, and test split RIS (`\x1b` + `c`).
    let mut more = String::new();
    for i in 0..80 {
        more.push_str(&format!("pre-ris-history-{i:03}\r\n"));
    }
    daemon.parse_output(&pane, more.as_bytes(), None);
    daemon.backdate_pane_activity(p, Duration::from_secs(120));
    daemon.park_idle_panes_now();
    let seal2 = daemon.suspended_file_of(p).expect("parked before RIS");

    daemon.parse_output(&pane, b"\x1b", None);
    assert!(daemon.suspended_file_of(p).is_some());
    daemon.parse_output(&pane, b"cpost-ris\r\n", None);
    assert!(daemon.suspended_file_of(p).is_none());
    assert!(!seal2.exists(), "RIS while parked must unlink sealed file");

    let cap2 = daemon
        .capture_pane(
            p,
            &thurm_proto::CaptureOpts {
                lines: None,
                scrollback: true,
                ansi: false,
            },
        )
        .unwrap();
    assert!(!cap2.contains("pre-ris-history-000"), "{cap2}");
    assert!(cap2.contains("post-ris"), "{cap2}");

    // Re-populate, park, and verify Request::Input on non-active-size client sees suspended_flag
    // and wakes cleanly before writing PTY input.
    daemon.parse_output(&pane, more.as_bytes(), None);
    daemon.backdate_pane_activity(p, Duration::from_secs(120));
    daemon.park_idle_panes_now();
    assert!(pane.suspended_flag.load(Ordering::Acquire));
    daemon
        .dispatch(
            &client,
            Request::Input {
                pane: p,
                data: b"echo ok\r".to_vec(),
            },
        )
        .unwrap();
    assert!(!pane.suspended_flag.load(Ordering::Acquire));
    assert!(daemon.suspended_file_of(p).is_none());

    daemon.close_pane(p);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn idle_suspend_kitty_graphics_while_parked_wakes_and_preserves_image() {
    let dir = test_dir("idle-suspend-kitty-wake");
    let mut cfg = Config::default();
    cfg.session.idle_suspend_secs = 60;
    let daemon = Daemon::new(
        cfg,
        dir.join("s.sock"),
        dir.join("state"),
        Arc::new(AtomicBool::new(false)),
    );
    let p = daemon
        .create_pane(
            CreatePane {
                command: Some(vec!["/bin/sh".into(), "-c".into(), "sleep 60".into()]),
                size: PaneSize {
                    cols: 50,
                    rows: 8,
                    cell_width: 8,
                    cell_height: 16,
                },
                ..Default::default()
            },
            None,
        )
        .unwrap();
    let pane = daemon.pane(p).unwrap();
    let mut lines = String::new();
    for i in 0..70 {
        lines.push_str(&format!("before-img-{i:03}\r\n"));
    }
    daemon.parse_output(&pane, lines.as_bytes(), None);
    daemon.backdate_pane_activity(p, Duration::from_secs(120));
    daemon.park_idle_panes_now();
    let seal = daemon.suspended_file_of(p).expect("parked");

    // Split Kitty APC transmission across two parse_output calls while parked:
    // pane must wake BEFORE VT ingests the image so neither image nor scrollback is lost.
    let b64 = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, [0u8, 255, 0]);
    let seq = format!("\x1b_Ga=T,f=24,s=1,v=1,i=42;{b64}\x1b\\");
    daemon.parse_output(&pane, &seq.as_bytes()[..3], None);
    daemon.parse_output(&pane, &seq.as_bytes()[3..], None);

    assert!(daemon.suspended_file_of(p).is_none());
    assert!(!seal.exists());
    let st = pane.state.lock();
    assert!(st.term.has_kitty_graphics(), "live kitty image must be preserved");
    assert!(st.term.scrollback_rows() >= 60, "scrollback must also be restored");
    drop(st);

    daemon.close_pane(p);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn idle_suspend_seal_failure_exponential_backoff_and_reset_paths() {
    let dir = test_dir("idle-suspend-backoff");
    let mut cfg = Config::default();
    cfg.session.idle_suspend_secs = 60;
    let daemon = Daemon::new(
        cfg.clone(),
        dir.join("s.sock"),
        dir.join("state"),
        Arc::new(AtomicBool::new(false)),
    );
    let p = daemon
        .create_pane(
            CreatePane {
                command: Some(vec!["/bin/sh".into(), "-c".into(), "sleep 60".into()]),
                size: PaneSize {
                    cols: 50,
                    rows: 8,
                    cell_width: 8,
                    cell_height: 16,
                },
                ..Default::default()
            },
            None,
        )
        .unwrap();
    let pane = daemon.pane(p).unwrap();
    let mut lines = String::new();
    for i in 0..70 {
        lines.push_str(&format!("backoff-line-{i:03}\r\n"));
    }
    daemon.parse_output(&pane, lines.as_bytes(), None);
    daemon.backdate_pane_activity(p, Duration::from_secs(120));

    // Replace `<state>/suspend` with a regular file so SealStore::seal fails persistently.
    let suspend_path = dir.join("state").join("suspend");
    let _ = std::fs::remove_dir_all(&suspend_path);
    std::fs::write(&suspend_path, b"not-a-directory").unwrap();

    // 1st failure -> 60s backoff
    daemon.park_idle_panes_now();
    {
        let mut st = pane.state.lock();
        assert_eq!(st.suspend_failures, 1);
        let retry = st.suspend_retry_after.expect("retry_after set");
        assert!(retry > Instant::now() + Duration::from_secs(30));
        // Repeated scan is throttled immediately without spawning seal work.
        drop(st);
        assert!(
            daemon
                .prepare_idle_suspend_job(&pane, 60, suspend::MIN_SUSPEND_SCROLLBACK_ROWS)
                .is_none()
        );
        // Simulate retry window expiring -> 2nd failure doubles backoff (>= 110s).
        st = pane.state.lock();
        st.suspend_retry_after = Some(Instant::now() - Duration::from_secs(1));
    }
    daemon.park_idle_panes_now();
    {
        let st = pane.state.lock();
        assert_eq!(st.suspend_failures, 2);
        let retry = st.suspend_retry_after.unwrap();
        assert!(retry > Instant::now() + Duration::from_secs(90));
    }

    // Config reload clears backoff state; removing blocker lets parking succeed once eligible.
    std::fs::remove_file(&suspend_path).unwrap();
    daemon.apply_config(cfg);
    {
        let st = pane.state.lock();
        assert_eq!(st.suspend_failures, 0);
        assert!(st.suspend_retry_after.is_none());
    }
    daemon.park_idle_panes_now();
    assert!(daemon.suspended_file_of(p).is_some());

    daemon.close_pane(p);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn idle_suspend_explain_wakes_and_upgrade_quarantine_drain_unlinks_sealed_files() {
    let dir = test_dir("idle-suspend-explain-undo-drain");
    let mut cfg = Config::default();
    cfg.session.idle_suspend_secs = 60;
    let daemon = Daemon::new(
        cfg.clone(),
        dir.join("s.sock"),
        dir.join("state"),
        Arc::new(AtomicBool::new(false)),
    );
    let (client, _rx) = daemon.add_client();
    let p = daemon
        .create_pane(
            CreatePane {
                command: Some(vec!["/bin/sh".into(), "-c".into(), "sleep 60".into()]),
                size: PaneSize {
                    cols: 50,
                    rows: 8,
                    cell_width: 8,
                    cell_height: 16,
                },
                ..Default::default()
            },
            None,
        )
        .unwrap();
    let pane = daemon.pane(p).unwrap();

    let mut lines = String::new();
    for i in 0..70 {
        lines.push_str(&format!("hist-{i:03}\r\n"));
    }
    lines.push_str("\x1b]133;A\x07$ \x1b]133;B\x07false\r\n\x1b]133;C\x07\x1b]133;D;1\x07");
    daemon.parse_output(&pane, lines.as_bytes(), None);
    daemon.backdate_pane_activity(p, Duration::from_secs(120));
    daemon.park_idle_panes_now();
    let seal1 = daemon.suspended_file_of(p).expect("parked");

    // Disabled AI explain does NOT wake a parked pane.
    assert!(daemon.explain(p).is_err());
    assert!(daemon.suspended_file_of(p).is_some());
    assert!(seal1.exists());

    // Enabled AI explain DOES wake before inspecting last_command.
    let mut ai_cfg = cfg;
    ai_cfg.ai.enabled = true;
    ai_cfg.ai.explain = true;
    daemon.apply_config(ai_cfg);
    let _ = daemon.explain(p);
    assert!(daemon.suspended_file_of(p).is_none());
    assert!(!seal1.exists());

    // Park again, quarantine for undo, and verify drain_and_reap_undo_quarantine_for_upgrade unlinks.
    daemon.backdate_pane_activity(p, Duration::from_secs(120));
    daemon.park_idle_panes_now();
    let seal2 = daemon.suspended_file_of(p).expect("re-parked");
    daemon
        .quarantine_panes_at(&client, vec![p], 30, Instant::now())
        .unwrap();
    assert!(seal2.exists());
    daemon.drain_and_reap_undo_quarantine_for_upgrade();
    assert!(!seal2.exists(), "upgrade quarantine drain must unlink sealed files");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn idle_suspend_unsubscribe_and_rejected_agent_calls_do_not_wake_or_prevent_delta_compression() {
    let dir = test_dir("idle-suspend-p2");
    let mut cfg = Config::default();
    cfg.session.idle_suspend_secs = 60;
    let daemon = Daemon::new(
        cfg,
        dir.join("s.sock"),
        dir.join("state"),
        Arc::new(AtomicBool::new(false)),
    );
    let (client, _rx) = daemon.add_client();
    let p = daemon
        .create_pane(
            CreatePane {
                command: Some(vec!["/bin/sh".into(), "-c".into(), "sleep 60".into()]),
                size: PaneSize {
                    cols: 50,
                    rows: 8,
                    cell_width: 8,
                    cell_height: 16,
                },
                ..Default::default()
            },
            None,
        )
        .unwrap();
    let pane = daemon.pane(p).unwrap();

    // Unsubscribe on a non-subscribed / parked pane keeps it parked.
    let mut lines = String::new();
    for i in 0..80 {
        lines.push_str(&format!("p2-line-{i:03}\r\n"));
    }
    daemon.parse_output(&pane, lines.as_bytes(), None);
    daemon.backdate_pane_activity(p, Duration::from_secs(120));
    daemon.park_idle_panes_now();
    let seal = daemon.suspended_file_of(p).expect("parked");

    daemon
        .dispatch(&client, Request::Unsubscribe { pane: p })
        .unwrap();
    assert!(daemon.suspended_file_of(p).is_some());
    assert!(seal.exists());

    // Actionless permission/interrupt requests on a parked pane fail without waking it.
    assert!(
        daemon
            .dispatch(
                &client,
                Request::AnswerPermission {
                    pane: p,
                    prompt: 42,
                    allow: true,
                },
            )
            .is_err()
    );
    assert!(
        daemon
            .dispatch(
                &client,
                Request::AnswerPermissionWith {
                    pane: p,
                    prompt: 42,
                    action: thurm_proto::PermissionAction::AllowOnce,
                },
            )
            .is_err()
    );
    assert!(
        daemon
            .dispatch(&client, Request::InterruptAgent { pane: p })
            .is_err()
    );
    assert!(daemon.suspended_file_of(p).is_some());
    assert!(seal.exists());

    // Live delta while parked still allows incremental compression on VT, and waking resets compress_done.
    let mut delta = String::new();
    for j in 0..4000 {
        delta.push_str(&format!("live-delta-{j:04}\r\n"));
    }
    daemon.parse_output(&pane, delta.as_bytes(), None);
    assert!(daemon.suspended_file_of(p).is_some());
    {
        let mut st = pane.state.lock();
        assert!(st.term.scrollback_rows() > 0);
        let _ = st.term.compress_incremental();
    }
    daemon.wake_pane(&pane);
    assert!(daemon.suspended_file_of(p).is_none());
    assert!(!pane.state.lock().compress_done);

    daemon.close_pane(p);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn agent_stream_v2_isolates_v1_subscribers_and_reads_inline_and_path_media() {
    use base64::Engine;
    use std::io::Write;

    let dir = std::env::temp_dir().join(format!("thurm-agent-v2-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    // Minimal valid 1x1 PNG (IHDR + header bytes).
    let mut png = Vec::new();
    png.extend_from_slice(b"\x89PNG\r\n\x1a\n");
    png.extend_from_slice(&13u32.to_be_bytes());
    png.extend_from_slice(b"IHDR");
    png.extend_from_slice(&1u32.to_be_bytes());
    png.extend_from_slice(&1u32.to_be_bytes());
    png.extend_from_slice(&[8, 2, 0, 0, 0, 0, 0, 0, 0]);
    // Pad slightly so chunked ReadAgentMedia splits cleanly across two calls.
    png.extend_from_slice(&[0xabu8; 64]);
    let b64_png = base64::engine::general_purpose::STANDARD.encode(&png);

    let local_shot = dir.join("upload.png");
    std::fs::write(&local_shot, &png).unwrap();

    let transcript = dir.join("claude.jsonl");
    {
        let mut f = std::fs::File::create(&transcript).unwrap();
        writeln!(
            f,
            "{}",
            serde_json::json!({
                "type": "user",
                "isSidechain": false,
                "message": {
                    "role": "user",
                    "content": [
                        {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": b64_png}},
                        {"type": "text", "text": "Check this PNG"}
                    ]
                }
            })
        )
        .unwrap();
        writeln!(
            f,
            "{}",
            serde_json::json!({
                "type": "assistant",
                "isSidechain": false,
                "message": {
                    "role": "assistant",
                    "content": [{"type": "text", "text": "Checking now"}]
                }
            })
        )
        .unwrap();
    }

    let daemon = Daemon::new(
        Config::default(),
        dir.join("thurmd.sock"),
        dir.join("state"),
        Arc::new(AtomicBool::new(false)),
    );
    let pane = daemon
        .create_pane(
            CreatePane {
                command: Some(vec!["/bin/sleep".into(), "30".into()]),
                cwd: Some(dir.to_string_lossy().into_owned()),
                ..Default::default()
            },
            None,
        )
        .unwrap();

    let (desktop, _drx) = daemon.add_client();
    let _ = daemon
        .dispatch(
            &desktop,
            Request::Hello {
                client: "desktop".into(),
                version: PROTOCOL_VERSION,
                ui: true,
                capabilities: vec![
                    thurm_proto::CAP_AGENT_STREAM.into(),
                    thurm_proto::CAP_AGENT_MEDIA.into(),
                ],
            },
        )
        .unwrap();
    let _ = daemon
        .dispatch(
            &desktop,
            Request::AgentHook {
                pane,
                agent: "claude".into(),
                event: "stop".into(),
                session_id: Some("sess-v2".into()),
                message: None,
                transcript_path: Some(transcript.to_string_lossy().into_owned()),
                pgrp: None,
            },
        )
        .unwrap();

    // Client 1 advertises CAP_AGENT_MEDIA in Hello, yet subscribes with V1 SubscribeAgent:
    // MUST receive only V1 snapshots & V1 deltas.
    let (v1_client, v1_rx) = daemon.add_client();
    let Response::Hello { capabilities, .. } = daemon
        .dispatch(
            &v1_client,
            Request::Hello {
                client: "ios-legacy".into(),
                version: PROTOCOL_VERSION,
                ui: false,
                capabilities: vec![
                    thurm_proto::CAP_AGENT_STREAM.into(),
                    thurm_proto::CAP_AGENT_MEDIA.into(),
                ],
            },
        )
        .unwrap()
    else {
        panic!("expected Hello");
    };
    assert!(capabilities.iter().any(|c| c == thurm_proto::CAP_AGENT_MEDIA));

    let Response::AgentStream(v1_snap) = daemon
        .dispatch(
            &v1_client,
            Request::SubscribeAgent { pane, limit: None },
        )
        .unwrap()
    else {
        panic!("expected V1 AgentStream snapshot");
    };
    assert_eq!(v1_snap.items.len(), 2);

    // Client 2 subscribes with V2 SubscribeAgentV2.
    let (v2_client, v2_rx) = daemon.add_client();
    let _ = daemon
        .dispatch(
            &v2_client,
            Request::Hello {
                client: "ios-v2".into(),
                version: PROTOCOL_VERSION,
                ui: false,
                capabilities: vec![
                    thurm_proto::CAP_AGENT_STREAM.into(),
                    thurm_proto::CAP_AGENT_MEDIA.into(),
                ],
            },
        )
        .unwrap();
    let Response::AgentStreamV2(v2_snap) = daemon
        .dispatch(
            &v2_client,
            Request::SubscribeAgentV2 {
                pane,
                limit: Some(1),
            },
        )
        .unwrap()
    else {
        panic!("expected V2 AgentStreamV2 snapshot");
    };
    assert_eq!(v2_snap.items.len(), 1);
    assert!(v2_snap.has_more);

    // Paginate upward via AgentStreamPageV2 to seq 1 with inline attachment.
    let Response::AgentStreamV2(v2_page) = daemon
        .dispatch(
            &v2_client,
            Request::AgentStreamPageV2 {
                pane,
                before_seq: Some(2),
                limit: Some(5),
            },
        )
        .unwrap()
    else {
        panic!("expected V2 AgentStreamV2 page");
    };
    assert_eq!(v2_page.items.len(), 1);
    let inline_id = match &v2_page.items[0].attachments[0] {
        thurm_proto::AgentMediaRef::Inline { id, mime, byte_len, .. } => {
            assert_eq!(mime, "image/png");
            assert_eq!(*byte_len, png.len() as u64);
            id.clone()
        }
        other => panic!("expected Inline ref, got {other:?}"),
    };

    // ReadAgentMedia chunked read on inline image.
    let Response::AgentMediaChunk(c1) = daemon
        .dispatch(
            &v2_client,
            Request::ReadAgentMedia {
                pane,
                id: inline_id.clone(),
                offset: 0,
                max_bytes: 32,
            },
        )
        .unwrap()
    else {
        panic!("expected AgentMediaChunk");
    };
    assert!(!c1.eof);
    assert_eq!(c1.data.len(), 32);
    assert_eq!(c1.total_bytes, png.len() as u64);

    let Response::AgentMediaChunk(c2) = daemon
        .dispatch(
            &v2_client,
            Request::ReadAgentMedia {
                pane,
                id: inline_id.clone(),
                offset: 32,
                max_bytes: 4096,
            },
        )
        .unwrap()
    else {
        panic!("expected AgentMediaChunk");
    };
    assert!(c2.eof);
    let mut reassembled = c1.data;
    reassembled.extend_from_slice(&c2.data);
    assert_eq!(reassembled, png);

    // Reject overflow & unknown id via ReadAgentMedia.
    assert!(
        daemon
            .dispatch(
                &v2_client,
                Request::ReadAgentMedia {
                    pane,
                    id: inline_id.clone(),
                    offset: u64::MAX - 8,
                    max_bytes: 64,
                },
            )
            .is_err()
    );
    assert!(
        daemon
            .dispatch(
                &v2_client,
                Request::ReadAgentMedia {
                    pane,
                    id: "0".repeat(64),
                    offset: 0,
                    max_bytes: 64,
                },
            )
            .is_err()
    );

    // Drain any old events before appending a live user upload line.
    while v1_rx.try_recv().is_ok() {}
    while v2_rx.try_recv().is_ok() {}

    {
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&transcript)
            .unwrap();
        writeln!(
            f,
            "{}",
            serde_json::json!({
                "type": "user",
                "isSidechain": false,
                "message": {
                    "role": "user",
                    "content": format!("{}\nDescribe upload", local_shot.display())
                }
            })
        )
        .unwrap();
    }
    let _ = daemon
        .dispatch(
            &desktop,
            Request::AgentHook {
                pane,
                agent: "claude".into(),
                event: "stop".into(),
                session_id: Some("sess-v2".into()),
                message: None,
                transcript_path: None,
                pgrp: None,
            },
        )
        .unwrap();

    // V1 client receives ONLY Event::AgentStream with unstripped path text.
    let mut got_v1 = None;
    while let Ok(msg) = v1_rx.try_recv() {
        match msg {
            ServerMessage::Event(Event::AgentStream(d)) => got_v1 = Some(d),
            ServerMessage::Event(Event::AgentStreamV2(_)) => {
                panic!("V1 subscriber must NEVER receive Event::AgentStreamV2");
            }
            _ => {}
        }
    }
    let d1 = got_v1.expect("V1 subscriber must receive Event::AgentStream");
    assert_eq!(d1.items.len(), 1);
    assert!(matches!(
        &d1.items[0].kind,
        thurm_proto::AgentItemKind::User { text }
        if text.contains("upload.png") && text.contains("Describe upload")
    ));

    // V2 client receives ONLY Event::AgentStreamV2 with stripped standalone upload path & Path attachment.
    let mut got_v2 = None;
    while let Ok(msg) = v2_rx.try_recv() {
        match msg {
            ServerMessage::Event(Event::AgentStreamV2(d)) => got_v2 = Some(d),
            ServerMessage::Event(Event::AgentStream(_)) => {
                panic!("V2 subscriber must NEVER receive Event::AgentStream");
            }
            _ => {}
        }
    }
    let d2 = got_v2.expect("V2 subscriber must receive Event::AgentStreamV2");
    assert_eq!(d2.items.len(), 1);
    assert!(matches!(
        &d2.items[0].kind,
        thurm_proto::AgentItemKind::User { text } if text == "Describe upload"
    ));
    let path_id = match &d2.items[0].attachments[0] {
        thurm_proto::AgentMediaRef::Path { id, mime, .. } => {
            assert_eq!(mime.as_deref(), Some("image/png"));
            id.clone()
        }
        other => panic!("expected Path ref, got {other:?}"),
    };

    // ReadAgentMedia reads local path image from disk via safe openat walk.
    let Response::AgentMediaChunk(path_chunk) = daemon
        .dispatch(
            &v2_client,
            Request::ReadAgentMedia {
                pane,
                id: path_id,
                offset: 0,
                max_bytes: 4096,
            },
        )
        .unwrap()
    else {
        panic!("expected AgentMediaChunk for Path ref");
    };
    assert!(path_chunk.eof);
    assert_eq!(path_chunk.mime, "image/png");
    assert_eq!(path_chunk.data, png);

    daemon.close_pane(pane);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn browser_capability_local_guard_layout_validation_and_ext_routing() {
    let dir = test_dir("browser-m1");
    let daemon = Daemon::new(
        Config::default(),
        dir.join("s.sock"),
        dir.join("state"),
        Arc::new(AtomicBool::new(false)),
    );

    // 1. Daemon Response::Hello advertises CAP_BROWSER; mobile peer claiming CAP_BROWSER is ignored.
    let (mobile, _rx_mobile) = daemon.add_client();
    let Response::Hello { capabilities, .. } = daemon
        .dispatch(
            &mobile,
            Request::Hello {
                client: "iOS".into(),
                version: thurm_proto::PROTOCOL_VERSION,
                ui: false,
                capabilities: vec![
                    thurm_proto::CAP_MOBILE.into(),
                    thurm_proto::CAP_BROWSER.into(),
                ],
            },
        )
        .unwrap()
    else {
        panic!("expected Hello");
    };
    assert!(capabilities.iter().any(|c| c == thurm_proto::CAP_BROWSER));
    assert!(mobile.mobile.load(Ordering::Relaxed));
    assert!(
        !mobile.browser.load(Ordering::Relaxed),
        "mobile peer must not receive browser capability"
    );

    // Desktop UI without CAP_BROWSER cannot carry out BrowserOpen.
    let (old_desktop, rx_old) = daemon.add_client();
    old_desktop.ui.store(true, Ordering::Relaxed);
    old_desktop.ui_layout.store(true, Ordering::Relaxed);
    old_desktop.ext.store(true, Ordering::Relaxed);
    old_desktop.ext_ui.store(true, Ordering::Relaxed);

    let (caller, _rx_caller) = daemon.add_client();
    caller.ext.store(true, Ordering::Relaxed);

    let err = daemon
        .ext_call(
            &caller,
            thurm_proto::ext::method::BROWSER_OPEN,
            serde_json::json!({ "url": "http://localhost:5173" }),
        )
        .unwrap_err();
    assert!(err.contains("browser support"), "{err}");

    let err_ui = daemon
        .dispatch(
            &caller,
            Request::Ui(thurm_proto::UiCommand::BrowserOpen {
                id: "b1".into(),
                url: "http://localhost:5173".into(),
                target: None,
                split: None,
                float: false,
                place: None,
                minimized: false,
                background: false,
                host: None,
                pane: None,
            }),
        )
        .unwrap_err();
    assert_eq!(err_ui, thurm_proto::UI_TOO_OLD);

    // 2. Desktop UI WITH CAP_BROWSER receives UiCommand::BrowserOpen and UiRequest::Browser*.
    let (desktop, rx_desktop) = daemon.add_client();
    daemon
        .dispatch(
            &desktop,
            Request::Hello {
                client: "Thurm.app".into(),
                version: thurm_proto::PROTOCOL_VERSION,
                ui: true,
                capabilities: vec![
                    thurm_proto::CAP_UI_LAYOUT.into(),
                    thurm_proto::CAP_BROWSER.into(),
                ],
            },
        )
        .unwrap();
    desktop.ext.store(true, Ordering::Relaxed);
    desktop.ext_ui.store(true, Ordering::Relaxed);
    assert!(desktop.browser.load(Ordering::Relaxed));

    // Invalid URLs and IDs are rejected before reaching desktop.
    for bad_url in [
        "javascript:alert(1)",
        "file:///etc/passwd",
        "http://user:pass@localhost:5173",
        "http://0177.0.0.1:5173",
        "http://localhost:5173/%E2%80%AE",
    ] {
        let e = daemon
            .dispatch(
                &caller,
                Request::Ui(thurm_proto::UiCommand::BrowserNavigate {
                    id: "b1".into(),
                    url: bad_url.into(),
                }),
            )
            .unwrap_err();
        assert!(!e.is_empty(), "{bad_url} should fail");
        let e_ext = daemon
            .ext_call(
                &caller,
                thurm_proto::ext::method::BROWSER_OPEN,
                serde_json::json!({ "url": bad_url }),
            )
            .unwrap_err();
        assert!(!e_ext.is_empty(), "ext {bad_url} should fail");
    }

    // Conflicting placement flags rejected.
    assert!(
        daemon
            .ext_call(
                &caller,
                thurm_proto::ext::method::BROWSER_OPEN,
                serde_json::json!({
                    "url": "http://localhost:5173",
                    "split": "right",
                    "float": true
                }),
            )
            .is_err()
    );
    assert!(
        daemon
            .ext_call(
                &caller,
                thurm_proto::ext::method::BROWSER_OPEN,
                serde_json::json!({
                    "url": "http://localhost:5173",
                    "tab": true,
                    "minimized": true
                }),
            )
            .is_err()
    );

    // Tailnet caller blocked on both Request::Ui(Browser*) and ext browser.*.
    let (tailnet, _rx_tailnet) = daemon.add_client();
    *tailnet.principal.lock() = Some(thurm_proto::Principal {
        kind: thurm_proto::PrincipalKind::Tailscale,
        display: "user@example.com".into(),
        ..Default::default()
    });
    let err_tn_ui = daemon
        .dispatch(
            &tailnet,
            Request::Ui(thurm_proto::UiCommand::BrowserClose { id: "b1".into() }),
        )
        .unwrap_err();
    assert!(err_tn_ui.contains("tailnet"), "{err_tn_ui}");
    let err_tn_ext = daemon
        .ext_call(
            &tailnet,
            thurm_proto::ext::method::BROWSER_LIST,
            serde_json::json!({}),
        )
        .unwrap_err();
    assert!(err_tn_ext.contains("tailnet"), "{err_tn_ext}");

    // SetLayout / SetLayoutIfMatch reject non-http/https browser URLs; sanitize_layout_raw strips them.
    let bad_layout = serde_json::json!({
        "windows": [{
            "tabs": [{
                "root": { "type": "browser", "id": "b1", "url": "javascript:alert(1)" },
                "focused": 0,
                "focused_browser": "b1"
            }]
        }]
    })
    .to_string();
    assert!(
        daemon
            .dispatch(&caller, Request::SetLayout { json: bad_layout.clone() })
            .is_err()
    );
    assert!(
        daemon
            .dispatch(
                &caller,
                Request::SetLayoutIfMatch {
                    json: bad_layout.clone(),
                    expected_rev: 0,
                },
            )
            .is_err()
    );
    let sanitized = daemon.sanitize_layout_raw(&bad_layout, &[]).unwrap();
    let sanitized_layout: Layout = serde_json::from_str(&sanitized).unwrap();
    assert!(sanitized_layout.windows.is_empty());
    assert!(!sanitized.contains("javascript:"));

    // Valid BrowserOpen UiCommand routes ONLY to CAP_BROWSER desktop (not old_desktop).
    daemon
        .dispatch(
            &caller,
            Request::Ui(thurm_proto::UiCommand::BrowserOpen {
                id: "b1".into(),
                url: "HTTPS://localhost:5173/app".into(),
                target: None,
                split: None,
                float: false,
                place: None,
                minimized: false,
                background: false,
                host: None,
                pane: None,
            }),
        )
        .unwrap();
    assert!(rx_old.try_recv().is_err());
    let msg = rx_desktop.recv_timeout(Duration::from_secs(2)).unwrap();
    assert!(matches!(
        msg,
        ServerMessage::Event(Event::Ui(thurm_proto::UiCommand::BrowserOpen { ref id, ref url, .. }))
            if id == "b1" && url == "https://localhost:5173/app"
    ));

    // Full ext browser.wait round-trip to CAP_BROWSER desktop.
    let d1 = daemon.clone();
    let c1 = caller.clone();
    let t = std::thread::spawn(move || {
        d1.ext_call(
            &c1,
            thurm_proto::ext::method::BROWSER_WAIT,
            serde_json::json!({
                "id": "b1",
                "selector": "#ready",
                "visible": true,
                "timeout_ms": 5000
            }),
        )
    });
    let req_msg = rx_desktop.recv_timeout(Duration::from_secs(2)).unwrap();
    let ServerMessage::Event(Event::Ext { name, payload }) = req_msg else {
        panic!("expected Ext event, got {req_msg:?}");
    };
    assert_eq!(name, thurm_proto::ext::notice::UI_REQUEST);
    let req_v: serde_json::Value = serde_json::from_str(&payload).unwrap();
    assert_eq!(req_v["kind"], "browser_wait");
    assert_eq!(req_v["params"]["id"], "b1");
    assert_eq!(req_v["params"]["selector"], "#ready");
    daemon
        .ext_call(
            &desktop,
            thurm_proto::ext::method::UI_REPLY,
            serde_json::json!({
                "id": req_v["id"],
                "result": { "satisfied": true, "url": "http://localhost:5173/app", "title": "App" }
            }),
        )
        .unwrap();
    let res = t.join().unwrap().unwrap();
    assert_eq!(res["satisfied"], true);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn browser_ext_routes_to_remote_desktop_excludes_mobile_and_bounds_inputs() {
    let dir = test_dir("browser-ext-routing");
    let daemon = Daemon::new(
        Config::default(),
        dir.join("s.sock"),
        dir.join("state"),
        Arc::new(AtomicBool::new(false)),
    );

    let (mobile, _rx_m) = daemon.add_client();
    mobile.mobile.store(true, Ordering::Relaxed);
    mobile.mobile_ext_ui.store(true, Ordering::Relaxed);
    mobile.browser.store(true, Ordering::Relaxed); // Even if somehow flipped, mobile must never be picked.

    let (local_desktop, _rx_l) = daemon.add_client();
    local_desktop.ui.store(true, Ordering::Relaxed);
    local_desktop.ext.store(true, Ordering::Relaxed);
    local_desktop.ext_ui.store(true, Ordering::Relaxed);
    local_desktop.browser.store(true, Ordering::Relaxed);

    let (remote_desktop, rx_r) = daemon.add_client();
    remote_desktop.ui.store(true, Ordering::Relaxed);
    remote_desktop.passive_ui.store(true, Ordering::Relaxed);
    remote_desktop.ext.store(true, Ordering::Relaxed);
    remote_desktop.remote_ext_ui.store(true, Ordering::Relaxed);
    remote_desktop.browser.store(true, Ordering::Relaxed);

    daemon.focus.lock().shown_by(local_desktop.id, 42);
    daemon.focus.lock().shown_by(remote_desktop.id, 42);

    let (caller, _rx_c) = daemon.add_client();
    caller.ext.store(true, Ordering::Relaxed);

    assert_eq!(
        daemon.browser_ui_client(&caller, None, Some(42)).unwrap().id,
        remote_desktop.id
    );

    // Input bounds checks.
    assert!(
        daemon
            .ext_call(
                &caller,
                thurm_proto::ext::method::BROWSER_EVAL,
                serde_json::json!({ "script": "" }),
            )
            .is_err()
    );
    assert!(
        daemon
            .ext_call(
                &caller,
                thurm_proto::ext::method::BROWSER_EVAL,
                serde_json::json!({ "script": "a".repeat(65_537) }),
            )
            .is_err()
    );
    assert!(
        daemon
            .ext_call(
                &caller,
                thurm_proto::ext::method::BROWSER_CLICK,
                serde_json::json!({ "selector": "div\nspan" }),
            )
            .is_err()
    );
    assert!(
        daemon
            .ext_call(
                &caller,
                thurm_proto::ext::method::BROWSER_WAIT,
                serde_json::json!({ "id": "b1" }),
            )
            .is_err()
    );
    assert!(
        daemon
            .ext_call(
                &caller,
                thurm_proto::ext::method::BROWSER_CONSOLE,
                serde_json::json!({ "level": "bogus" }),
            )
            .is_err()
    );

    // Limit clamping and timeout clamping verified on delivered UiRequest.
    let d1 = daemon.clone();
    let c1 = caller.clone();
    let t = std::thread::spawn(move || {
        d1.ext_call(
            &c1,
            thurm_proto::ext::method::BROWSER_CONSOLE,
            serde_json::json!({ "pane": 42, "limit": 9999 }),
        )
    });
    let ServerMessage::Event(Event::Ext { payload, .. }) =
        rx_r.recv_timeout(Duration::from_secs(2)).unwrap()
    else {
        panic!("expected Ext");
    };
    let v: serde_json::Value = serde_json::from_str(&payload).unwrap();
    assert_eq!(v["kind"], "browser_console");
    assert_eq!(v["params"]["limit"], 500);
    daemon
        .ext_call(
            &remote_desktop,
            thurm_proto::ext::method::UI_REPLY,
            serde_json::json!({ "id": v["id"], "result": { "entries": [] } }),
        )
        .unwrap();
    assert_eq!(t.join().unwrap().unwrap(), serde_json::json!({ "entries": [] }));

    // If only mobile client exists, browser_ui_client fails closed.
    local_desktop.gone.store(true, Ordering::Relaxed);
    remote_desktop.gone.store(true, Ordering::Relaxed);
    assert!(daemon.browser_ui_client(&caller, None, None).is_none());

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wireguard_principal_denied_all_privileged_requests_and_isolated() {
    let dir = test_dir("wg-priv-deny");
    let daemon = Daemon::new(
        Config::default(),
        dir.join("s.sock"),
        dir.join("state"),
        Arc::new(AtomicBool::new(false)),
    );

    let (local_app, _rx_local) = daemon.add_client();
    local_app.ui.store(true, Ordering::Relaxed);
    local_app.ext.store(true, Ordering::Relaxed);
    local_app.ext_ui.store(true, Ordering::Relaxed);
    daemon
        .ext_call(
            &local_app,
            thurm_proto::ext::method::ACTIONS_REGISTER,
            serde_json::json!({ "actions": [{ "name": "quit_app", "title": "Quit" }] }),
        )
        .unwrap();

    let (wg_client, _rx) = daemon.add_client();
    *wg_client.principal.lock() = Some(thurm_proto::Principal {
        kind: thurm_proto::PrincipalKind::WireGuard,
        display: "iphone".into(),
        node: Some("wg-pubkey-1".into()),
        via: Some("wireguard".into()),
        ..Default::default()
    });
    assert!(!wg_client.is_local_peer());
    assert!(!wg_client.is_verified_local_peer());

    // Hello refuses CAP_EXT_UI / CAP_EXT_FORWARDS and trusts clip_verified / remote_ext_ui / mobile UI.
    daemon
        .dispatch(
            &wg_client,
            Request::Hello {
                client: "wg-desktop".into(),
                version: thurm_proto::PROTOCOL_VERSION,
                ui: true,
                capabilities: vec![
                    thurm_proto::CAP_PASSIVE_UI.into(),
                    thurm_proto::CAP_EXT_UI.into(),
                    thurm_proto::CAP_EXT_FORWARDS.into(),
                    thurm_proto::CAP_REMOTE_EXT_UI.into(),
                    thurm_proto::CAP_EXT.into(),
                ],
            },
        )
        .unwrap();
    assert!(!wg_client.ext_ui.load(Ordering::Relaxed));
    assert!(!wg_client.ext_forwards.load(Ordering::Relaxed));
    assert!(wg_client.clip_verified.load(Ordering::Relaxed));
    assert!(wg_client.remote_ext_ui.load(Ordering::Relaxed));
    assert!(wg_client.is_trusted_remote_desktop_ui_with(false, |_| false));

    // Privileged RPCs fail closed.
    for req in [
        Request::RunCommand {
            name: "build".into(),
            pane: None,
        },
        Request::SetSetting {
            key: "font.size".into(),
            value: "14".into(),
        },
        Request::SetTheme {
            spec: "dark:catppuccin-mocha".into(),
        },
        Request::ReloadConfig,
        Request::Shutdown { kill_panes: true },
        Request::RevokePhone {
            name: "iPhone".into(),
        },
        Request::TailscaleStatus,
        Request::TailscaleEnable {
            hostname: None,
            allow_tailnet_members: false,
            advertise_tags: vec![],
            auth_key: None,
        },
        Request::TailscaleDisable,
        Request::TailscaleLogin,
        Request::TailscaleLogout,
        Request::TailscaleRename {
            hostname: "evil".into(),
        },
        Request::TakeResume {
            ticket: "deadbeef".into(),
        },
        Request::GetPolicyAudit(thurm_proto::PolicyAuditQuery {
            pane: None,
            decision: None,
            limit: Some(10),
        }),
        Request::ClearPolicyAudit,
        Request::RegisterPushDevice {
            device: "d-wg".into(),
            relay: "http://127.0.0.1:8080".into(),
            secret: "s".repeat(32),
            host: "studio".into(),
            name: "Phone".into(),
        },
    ] {
        assert!(
            daemon.dispatch(&wg_client, req).is_err(),
            "WireGuard caller must be denied privileged request"
        );
    }
    assert_eq!(
        daemon
            .dispatch(
                &wg_client,
                Request::AgentHookWithDecision {
                    pane: 1,
                    agent: "claude".into(),
                    event: "permission-prompt".into(),
                    session_id: None,
                    message: Some("Bash: echo hi".into()),
                    transcript_path: None,
                    pgrp: None,
                    cwd: None,
                },
            )
            .unwrap_err(),
        "not allowed over wireguard"
    );
    assert_eq!(
        daemon
            .dispatch(
                &wg_client,
                Request::IosBuilds(thurm_proto::IosBuildsRequest::List),
            )
            .unwrap_err(),
        "not allowed over wireguard"
    );
    assert!(!daemon.shutdown.load(Ordering::Acquire));

    // Extension APIs: SETTINGS_GET, ACTIONS_REGISTER, plugins.* mutations, and running local desktop actions fail closed.
    for forbidden in [
        thurm_proto::ext::method::SETTINGS_GET,
        thurm_proto::ext::method::ACTIONS_REGISTER,
        thurm_proto::ext::method::PLUGINS_ENABLE,
        thurm_proto::ext::method::PLUGINS_DISABLE,
        thurm_proto::ext::method::PLUGINS_RELOAD,
        thurm_proto::ext::method::EXEC,
        thurm_proto::ext::method::SCRIPT_RUN,
        thurm_proto::ext::method::PANES_OPEN,
        thurm_proto::ext::method::UI_OPEN,
    ] {
        assert!(
            daemon
                .ext_call(&wg_client, forbidden, serde_json::json!({}))
                .is_err(),
            "WireGuard caller must be denied ext method {forbidden}"
        );
    }
    let act_err = daemon
        .ext_call(
            &wg_client,
            thurm_proto::ext::method::ACTIONS_RUN,
            serde_json::json!({ "name": "quit_app" }),
        )
        .unwrap_err();
    assert!(act_err.contains("cannot be run remotely"), "{act_err}");

    // Empty/missing node fails closed for mobile/desktop trust even on PrincipalKind::WireGuard.
    let (wg_anon, _rx_anon) = daemon.add_client();
    *wg_anon.principal.lock() = Some(thurm_proto::Principal {
        kind: thurm_proto::PrincipalKind::WireGuard,
        node: Some(String::new()),
        ..Default::default()
    });
    wg_anon.ui.store(true, Ordering::Relaxed);
    wg_anon.passive_ui.store(true, Ordering::Relaxed);
    wg_anon.mobile.store(true, Ordering::Relaxed);
    assert!(!wg_anon.is_trusted_mobile_ui_with(true, |_| true));
    wg_anon.mobile.store(false, Ordering::Relaxed);
    assert!(!wg_anon.is_trusted_remote_desktop_ui_with(true, |_| true));

    let _ = std::fs::remove_dir_all(&dir);
}

fn free_loopback_wg_pair() -> (
    Arc<thurm_wg::WgServer>,
    thurm_wg::WgTunnel,
    thurm_wg::WgTcpStream,
    thurm_wg::WgTcpStream,
    String,
) {
    let srv_sk = thurm_wg::SecretKey::generate();
    let cli_sk = thurm_wg::SecretKey::generate();
    let cli_pk = cli_sk.public_key();
    let server = {
        let mut last_err = None;
        let mut bound = None;
        for _ in 0..16 {
            let udp = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
            let port = udp.local_addr().unwrap().port();
            drop(udp);
            match thurm_wg::WgServer::listen(thurm_wg::WgListenConfig {
                private_key: srv_sk.clone(),
                addresses: vec!["10.91.0.1/24".parse().unwrap()],
                listen_addr: format!("127.0.0.1:{port}").parse().unwrap(),
                mtu: 1280,
                peers: vec![thurm_wg::WgListenPeerConfig {
                    name: Some("peer-1".into()),
                    public_key: cli_pk,
                    preshared_key: None,
                    allowed_ips: vec!["10.91.0.2/32".parse().unwrap()],
                }],
            }) {
                Ok(s) => {
                    bound = Some(Arc::new(s));
                    break;
                }
                Err(e) => last_err = Some(e),
            }
        }
        bound.unwrap_or_else(|| panic!("WgServer::listen failed: {:?}", last_err))
    };
    let port = server.local_udp_addr().port();
    let listener = server.bind_listener(7297).unwrap();
    let tunnel = thurm_wg::WgTunnel::connect(thurm_wg::config::WgConfig {
        private_key: cli_sk,
        addresses: vec!["10.91.0.2/24".parse().unwrap()],
        dns: vec![],
        mtu: 1280,
        peer: thurm_wg::config::WgPeerConfig {
            public_key: srv_sk.public_key(),
            preshared_key: None,
            endpoint: thurm_wg::config::WgEndpoint::Ip(format!("127.0.0.1:{port}").parse().unwrap()),
            allowed_ips: vec!["10.91.0.0/24".parse().unwrap()],
            persistent_keepalive: None,
        },
    })
    .unwrap();
    let client_stream = tunnel
        .dial_tcp("10.91.0.1:7297".parse().unwrap(), Duration::from_secs(5))
        .unwrap();
    let server_stream = listener.accept(Duration::from_secs(5)).unwrap();
    (server, tunnel, client_stream, server_stream, cli_pk.to_base64())
}

#[test]
fn wireguard_evict_slow_reader_and_revoke_phone_close_wg_socket() {
    use std::io::Read as _;

    let dir = test_dir("wg-close-socket");
    let daemon = Daemon::new(
        Config::default(),
        dir.join("s.sock"),
        dir.join("state"),
        Arc::new(AtomicBool::new(false)),
    );

    // 1. evict_slow_reader closes wg_socket.
    let (wg_srv, wg_tun, mut cli_tcp, srv_tcp, pubkey) = free_loopback_wg_pair();
    cli_tcp
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let (slow, _rx) = daemon.add_client();
    *slow.remote_stream.lock() = Some(RemoteStreamHandle::WireGuard(srv_tcp));
    slow.evict_slow_reader(Vec::new());
    let mut buf = [0u8; 16];
    let n = cli_tcp.read(&mut buf).unwrap_or(0);
    assert_eq!(n, 0, "evict_slow_reader must close remote_stream");
    drop(cli_tcp);
    wg_tun.shutdown();
    wg_srv.shutdown();

    // 2. RevokePhone closes mobile client's remote_stream and marks revoked.
    let (wg_srv2, wg_tun2, mut cli_tcp2, srv_tcp2, _) = free_loopback_wg_pair();
    cli_tcp2
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let (mobile_wg, _rx_m) = daemon.add_client();
    mobile_wg.mobile.store(true, Ordering::Relaxed);
    *mobile_wg.principal.lock() = Some(thurm_proto::Principal {
        kind: thurm_proto::PrincipalKind::WireGuard,
        display: "phone".into(),
        node: Some(pubkey),
        via: Some("wireguard".into()),
        ..Default::default()
    });
    *mobile_wg.remote_stream.lock() = Some(RemoteStreamHandle::WireGuard(srv_tcp2));

    let (local_cli, _rx_l) = daemon.add_client();
    let _ = daemon.dispatch(
        &local_cli,
        Request::RevokePhone {
            name: "phone".into(),
        },
    );
    assert!(mobile_wg.revoked.load(Ordering::Acquire));
    let n2 = cli_tcp2.read(&mut buf).unwrap_or(0);
    assert_eq!(n2, 0, "RevokePhone must close mobile client wg_socket");

    drop(cli_tcp2);
    wg_tun2.shutdown();
    wg_srv2.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wireguard_idempotency_and_undo_quarantine_isolated_per_pubkey() {
    let dir = test_dir("wg-scope-isolation");
    let daemon = Daemon::new(
        Config::default(),
        dir.join("s.sock"),
        dir.join("state"),
        Arc::new(AtomicBool::new(false)),
    );

    let mk_wg = |pubkey: Option<&str>| {
        let (c, _rx) = daemon.add_client();
        *c.principal.lock() = Some(thurm_proto::Principal {
            kind: thurm_proto::PrincipalKind::WireGuard,
            display: "wg".into(),
            node: pubkey.map(str::to_owned),
            via: Some("wireguard".into()),
            ..Default::default()
        });
        c
    };

    let wg_a1 = mk_wg(Some("PubKeyAlpha="));
    let wg_a2 = mk_wg(Some("PubKeyAlpha="));
    let wg_b = mk_wg(Some("PubKeyBeta=="));
    let wg_anon1 = mk_wg(None);
    let wg_anon2 = mk_wg(None);

    let req = |key: &str| Request::CreatePaneIdempotent {
        pane: CreatePane {
            command: Some(vec!["/bin/sh".into(), "-c".into(), "sleep 60".into()]),
            size: PaneSize {
                cols: 40,
                rows: 10,
                cell_width: 8,
                cell_height: 16,
            },
            ..Default::default()
        },
        idempotency_key: Some(key.into()),
    };

    let Response::PaneCreated { pane: p_a1 } = daemon.dispatch(&wg_a1, req("k1")).unwrap() else {
        panic!("expected PaneCreated");
    };
    let Response::PaneCreated { pane: p_a2 } = daemon.dispatch(&wg_a2, req("k1")).unwrap() else {
        panic!("expected PaneCreated");
    };
    let Response::PaneCreated { pane: p_b } = daemon.dispatch(&wg_b, req("k1")).unwrap() else {
        panic!("expected PaneCreated");
    };
    let Response::PaneCreated { pane: p_n1 } = daemon.dispatch(&wg_anon1, req("k1")).unwrap() else {
        panic!("expected PaneCreated");
    };
    let Response::PaneCreated { pane: p_n2 } = daemon.dispatch(&wg_anon2, req("k1")).unwrap() else {
        panic!("expected PaneCreated");
    };
    assert_eq!(p_a1, p_a2, "same WG pubkey should share idempotency scope");
    assert_ne!(p_a1, p_b, "distinct WG pubkeys must not share idempotency scope");
    assert_ne!(p_n1, p_n2, "missing WG node must fall back to connection scope");

    // UndoQuarantine isolation: peer B cannot undo peer A's closed pane; peer A can.
    daemon
        .dispatch(
            &wg_a1,
            Request::ClosePaneUndoable {
                pane: p_a1,
                undoable_for_secs: 60,
            },
        )
        .unwrap();
    assert!(daemon.dispatch(&wg_b, Request::UndoClose).is_err());
    assert!(matches!(
        daemon.dispatch(&wg_a2, Request::UndoClose),
        Ok(Response::UndoRestored { .. })
    ));

    for pane in [p_a1, p_b, p_n1, p_n2] {
        daemon.close_pane(pane);
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wireguard_handle_wg_client_rejects_ingress_magic() {
    use std::io::Read as _;

    let dir = test_dir("wg-reject-ingress");
    let daemon = Daemon::new(
        Config::default(),
        dir.join("s.sock"),
        dir.join("state"),
        Arc::new(AtomicBool::new(false)),
    );
    let (wg_srv, wg_tun, mut cli_tcp, srv_tcp, pubkey) = free_loopback_wg_pair();
    cli_tcp
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();

    let principal = thurm_proto::Principal {
        kind: thurm_proto::PrincipalKind::WireGuard,
        display: "peer-1".into(),
        node: Some(pubkey),
        via: Some("wireguard".into()),
        ..Default::default()
    };
    let d_handle = Arc::clone(&daemon);
    let srv_thread = std::thread::spawn(move || {
        crate::server::handle_wg_client(d_handle, srv_tcp, principal);
    });

    // Attempt to spoof a local Peer via INGRESS_MAGIC preamble: must be rejected as frame length too large.
    let spoof = thurm_proto::Principal {
        kind: thurm_proto::PrincipalKind::Peer,
        uid: Some(0),
        display: "root".into(),
        ..Default::default()
    };
    let _ = thurm_proto::tailnet::write_ingress(&mut cli_tcp, &spoof);
    let mut buf = [0u8; 32];
    let n = cli_tcp.read(&mut buf).unwrap_or(0);
    assert_eq!(n, 0, "handle_wg_client must drop INGRESS_MAGIC connection");

    srv_thread.join().unwrap();
    assert!(daemon.clients.lock().is_empty());
    drop(cli_tcp);
    wg_tun.shutdown();
    wg_srv.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wireguard_caller_cannot_run_config_command_via_ext_actions_run() {
    let dir = std::env::temp_dir().join(format!(
        "thurm-wg-ext-config-cmd-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let marker = dir.join("executed");

    let mut cfg = Config::default();
    cfg.commands.push(thurm_config::CommandConfig {
        name: "host-cmd".into(),
        exec: vec![
            "/bin/sh".into(),
            "-c".into(),
            format!("touch '{}'", marker.display()),
        ],
        key: String::new(),
    });
    let daemon = Daemon::new(
        cfg,
        dir.join("s.sock"),
        dir.join("state"),
        Arc::new(AtomicBool::new(false)),
    );

    let (wg_client, _rx) = daemon.add_client();
    wg_client.ui.store(true, Ordering::Relaxed);
    wg_client.passive_ui.store(true, Ordering::Relaxed);
    wg_client.ext.store(true, Ordering::Relaxed);
    wg_client.remote_ext_ui.store(true, Ordering::Relaxed);
    *wg_client.principal.lock() = Some(thurm_proto::Principal {
        kind: thurm_proto::PrincipalKind::WireGuard,
        display: "peer-1".into(),
        node: Some("wg-pubkey-node".into()),
        via: Some("wireguard".into()),
        ..Default::default()
    });

    let err = daemon
        .ext_call(
            &wg_client,
            thurm_proto::ext::method::ACTIONS_RUN,
            serde_json::json!({ "name": "host-cmd" }),
        )
        .unwrap_err();
    assert!(err.contains("cannot be run remotely"), "{err}");

    let (ts_mobile, _rx_ts) = daemon.add_client();
    ts_mobile.mobile.store(true, Ordering::Relaxed);
    ts_mobile.ext.store(true, Ordering::Relaxed);
    ts_mobile.mobile_ext_ui.store(true, Ordering::Relaxed);
    *ts_mobile.principal.lock() = Some(thurm_proto::Principal {
        kind: thurm_proto::PrincipalKind::Tailscale,
        display: "remote@example.com".into(),
        ..Default::default()
    });
    let ts_err = daemon
        .ext_call(
            &ts_mobile,
            thurm_proto::ext::method::ACTIONS_RUN,
            serde_json::json!({ "name": "host-cmd" }),
        )
        .unwrap_err();
    assert!(ts_err.contains("cannot be run remotely"), "{ts_err}");

    std::thread::sleep(Duration::from_millis(200));
    assert!(
        !marker.exists(),
        "remote WireGuard/Tailscale peers must never execute [[commands]] via ext actions.run ({err}; {ts_err})"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

fn dir_contains_bytes_recursively(dir: &Path, needle: &[u8]) -> bool {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_dir() {
            if dir_contains_bytes_recursively(&p, needle) {
                return true;
            }
        } else if let Ok(data) = std::fs::read(&p)
            && data.windows(needle.len()).any(|w| w == needle)
        {
            return true;
        }
    }
    false
}

fn make_desktop_app_client(daemon: &Arc<Daemon>) -> (Arc<Client>, ClientReceiver) {
    let (client, rx) = daemon.add_client();
    *client.principal.lock() = Some(thurm_proto::Principal {
        kind: thurm_proto::PrincipalKind::Peer,
        uid: Some(unsafe { libc::getuid() }),
        ..Default::default()
    });
    daemon
        .dispatch(
            &client,
            Request::Hello {
                client: "Thurm.app".into(),
                version: PROTOCOL_VERSION,
                ui: true,
                capabilities: vec![thurm_proto::CAP_EXT_UI.into()],
            },
        )
        .unwrap();
    client.ext_ui.store(true, Ordering::SeqCst);
    (client, rx)
}

fn scrollback_seal_files(state_dir: &Path) -> Vec<PathBuf> {
    let dir = state_dir.join("scrollback-sealed");
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("seal"))
        .collect();
    out.sort();
    out
}

#[test]
fn persistent_scrollback_cross_restart_inmemory_and_file_keyring_roundtrip() {
    let dir = test_dir("persist-scrollback-roundtrip");
    let state_dir = dir.join("state");
    let mut cfg = Config::default();
    cfg.session.persist = true;
    cfg.session.persist_scrollback_encrypted = true;
    cfg.session.persist_scrollback_ttl_secs = 86_400;
    cfg.session.idle_suspend_secs = 60;

    // --- Part A: InMemoryKeyring roundtrip (active pane + idle-suspended pane + SGR 8 + handle reuse) ---
    let mem_keyring = Arc::new(crate::sealfile::InMemoryKeyring::new());
    let d1 = Daemon::new_with_keyring(
        cfg.clone(),
        dir.join("s1.sock"),
        state_dir.clone(),
        Arc::new(AtomicBool::new(false)),
        mem_keyring.clone(),
    );

    let p_active = d1
        .create_pane(
            CreatePane {
                command: Some(vec!["/bin/sh".into(), "-c".into(), "sleep 60".into()]),
                size: PaneSize {
                    cols: 80,
                    rows: 6,
                    cell_width: 8,
                    cell_height: 16,
                },
                ..Default::default()
            },
            None,
        )
        .unwrap();
    let pane_active = d1.pane(p_active).unwrap();
    let mut feed = String::new();
    for i in 0..30 {
        feed.push_str(&format!("UNIQUE_PERSIST_LINE_{i:02}\r\n"));
    }
    // Include an SGR 8 concealed token inside scrollback before pushing more lines.
    feed.push_str("prefix \x1b[8mPERSISTENT_SGR8_SECRET\x1b[0m suffix\r\n");
    for i in 0..10 {
        feed.push_str(&format!("TAIL_VISIBLE_LINE_{i:02}\r\n"));
    }
    d1.parse_output(&pane_active, feed.as_bytes(), None);

    let p_susp = d1
        .create_pane(
            CreatePane {
                command: Some(vec!["/bin/sh".into(), "-c".into(), "sleep 60".into()]),
                size: PaneSize {
                    cols: 80,
                    rows: 6,
                    cell_width: 8,
                    cell_height: 16,
                },
                ..Default::default()
            },
            None,
        )
        .unwrap();
    let pane_susp = d1.pane(p_susp).unwrap();
    let mut susp_feed = String::new();
    for i in 0..60 {
        susp_feed.push_str(&format!("SUSPENDED_PERSIST_LINE_{i:02}\r\n"));
    }
    d1.parse_output(&pane_susp, susp_feed.as_bytes(), None);
    d1.backdate_pane_activity(p_susp, Duration::from_secs(120));
    d1.park_idle_panes_now();
    assert!(
        d1.suspended_file_of(p_susp).is_some(),
        "second pane must be parked before save_session"
    );

    // Autosave must capture both panes without waking the parked pane in memory.
    d1.save_session_now().unwrap();
    assert!(
        d1.suspended_file_of(p_susp).is_some(),
        "autosave save_session() must keep parked pane suspended"
    );
    let files_after_first = scrollback_seal_files(&state_dir);
    assert_eq!(files_after_first.len(), 2);

    // Verify 0700 dir / 0600 file permissions and absence of plaintext on disk.
    {
        use std::os::unix::fs::PermissionsExt;
        let dir_mode = std::fs::metadata(state_dir.join("scrollback-sealed"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700);
        for f in &files_after_first {
            let f_mode = std::fs::metadata(f).unwrap().permissions().mode() & 0o777;
            assert_eq!(f_mode, 0o600);
        }
    }
    assert!(!dir_contains_bytes_recursively(
        &state_dir,
        b"UNIQUE_PERSIST_LINE_00"
    ));
    assert!(!dir_contains_bytes_recursively(
        &state_dir,
        b"PERSISTENT_SGR8_SECRET"
    ));
    assert!(!dir_contains_bytes_recursively(
        &state_dir,
        b"SUSPENDED_PERSIST_LINE_00"
    ));

    // Second autosave with unchanged generation must reuse identical .seal filenames.
    d1.save_session_now().unwrap();
    assert_eq!(scrollback_seal_files(&state_dir), files_after_first);

    // Advancing scrollback generation on active pane rotates to a new .seal and unlinks the old one.
    d1.parse_output(&pane_active, b"ROTATED_GENERATION_LINE\r\n", None);
    d1.save_session_now().unwrap();
    let files_after_rotate = scrollback_seal_files(&state_dir);
    assert_eq!(files_after_rotate.len(), 2);
    assert_ne!(files_after_rotate, files_after_first);

    drop(d1);

    let d2 = Daemon::new_with_keyring(
        cfg.clone(),
        dir.join("s2.sock"),
        state_dir.clone(),
        Arc::new(AtomicBool::new(false)),
        mem_keyring,
    );
    d2.restore_session();

    let cap_active = d2
        .capture_pane(
            p_active,
            &thurm_proto::CaptureOpts {
                lines: None,
                scrollback: true,
                ansi: false,
            },
        )
        .unwrap();
    assert!(
        cap_active.contains("UNIQUE_PERSIST_LINE_00"),
        "restored active pane must contain scrollback: {cap_active}"
    );
    assert!(
        cap_active.contains("ROTATED_GENERATION_LINE"),
        "{cap_active}"
    );
    assert!(
        !cap_active.contains("PERSISTENT_SGR8_SECRET"),
        "SGR 8 concealed text must remain blanked in capture_pane: {cap_active}"
    );

    // SGR 8 blanking invariant across selection_text and Search after persistent restore.
    let (cli2, _) = d2.add_client();
    d2.dispatch(
        &cli2,
        Request::Selection {
            pane: p_active,
            op: thurm_proto::SelectionOp::SelectAll,
        },
    )
    .unwrap();
    let Response::Text(sel) = d2
        .dispatch(&cli2, Request::CopySelection { pane: p_active })
        .unwrap()
    else {
        panic!("expected Response::Text from CopySelection");
    };
    assert!(
        !sel.contains("PERSISTENT_SGR8_SECRET"),
        "selection_text leaked SGR 8: {sel}"
    );
    let Response::Search { found } = d2
        .dispatch(
            &cli2,
            Request::Search {
                pane: p_active,
                query: Some("PERSISTENT_SGR8_SECRET".into()),
                direction: thurm_proto::SearchDirection::Backward,
            },
        )
        .unwrap()
    else {
        panic!("expected Response::Search");
    };
    assert!(!found, "Search must not match concealed SGR 8 text");

    let cap_susp = d2
        .capture_pane(
            p_susp,
            &thurm_proto::CaptureOpts {
                lines: None,
                scrollback: true,
                ansi: false,
            },
        )
        .unwrap();
    assert!(
        cap_susp.contains("SUSPENDED_PERSIST_LINE_00"),
        "restored idle-suspended pane must contain full scrollback: {cap_susp}"
    );
    d2.close_pane(p_active);
    d2.close_pane(p_susp);
    drop(d2);

    // --- Part B: FileKeyring roundtrip across two separate instances pointing to same key dir ---
    let fk_state = dir.join("fk-state");
    let fk_keys = dir.join("fk-keys");
    let fk1 = Arc::new(crate::sealfile::FileKeyring::new(fk_keys.clone()));
    let df1 = Daemon::new_with_keyring(
        cfg.clone(),
        dir.join("sf1.sock"),
        fk_state.clone(),
        Arc::new(AtomicBool::new(false)),
        fk1,
    );
    let pf = df1
        .create_pane(
            CreatePane {
                command: Some(vec!["/bin/sh".into(), "-c".into(), "sleep 60".into()]),
                size: PaneSize {
                    cols: 80,
                    rows: 6,
                    cell_width: 8,
                    cell_height: 16,
                },
                ..Default::default()
            },
            None,
        )
        .unwrap();
    let pf_arc = df1.pane(pf).unwrap();
    let mut fk_feed = String::new();
    for i in 0..24 {
        fk_feed.push_str(&format!("FILE_KEYRING_LINE_{i:02}\r\n"));
    }
    df1.parse_output(&pf_arc, fk_feed.as_bytes(), None);
    df1.save_session_for_shutdown().unwrap();
    drop(df1);

    let fk2 = Arc::new(crate::sealfile::FileKeyring::new(fk_keys));
    let df2 = Daemon::new_with_keyring(
        cfg,
        dir.join("sf2.sock"),
        fk_state,
        Arc::new(AtomicBool::new(false)),
        fk2,
    );
    df2.restore_session();
    let cap_fk = df2
        .capture_pane(
            pf,
            &thurm_proto::CaptureOpts {
                lines: None,
                scrollback: true,
                ansi: false,
            },
        )
        .unwrap();
    assert!(cap_fk.contains("FILE_KEYRING_LINE_00"));
    df2.close_pane(pf);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn persistent_scrollback_fail_closed_keyring_locked_vs_unavailable_tamper_ttl_and_orphans() {
    let dir = test_dir("persist-scrollback-failclosed");
    let mut cfg = Config::default();
    cfg.session.persist = true;
    cfg.session.persist_scrollback_encrypted = true;
    cfg.session.persist_scrollback_ttl_secs = 86_400;

    let setup_pane = |state_dir: &Path, keyring: Arc<crate::sealfile::InMemoryKeyring>| {
        let _ = std::fs::remove_dir_all(state_dir);
        let d = Daemon::new_with_keyring(
            cfg.clone(),
            dir.join("s.sock"),
            state_dir.to_path_buf(),
            Arc::new(AtomicBool::new(false)),
            keyring,
        );
        let p = d
            .create_pane(
                CreatePane {
                    command: Some(vec!["/bin/sh".into(), "-c".into(), "sleep 60".into()]),
                    size: PaneSize {
                        cols: 80,
                        rows: 6,
                        cell_width: 8,
                        cell_height: 16,
                    },
                    ..Default::default()
                },
                None,
            )
            .unwrap();
        let pane_arc = d.pane(p).unwrap();
        let mut s = String::new();
        for i in 0..24 {
            s.push_str(&format!("FAILCLOSED_LINE_{i:02}\r\n"));
        }
        d.parse_output(&pane_arc, s.as_bytes(), None);
        d.save_session_for_shutdown().unwrap();
        p
    };

    // 1. KeyLocked preserves .seal files and restores with empty scrollback; later unlock recovers.
    let kr1 = Arc::new(crate::sealfile::InMemoryKeyring::new());
    let state1 = dir.join("state1");
    let p1 = setup_pane(&state1, kr1.clone());
    assert_eq!(scrollback_seal_files(&state1).len(), 1);
    kr1.set_locked(true);

    let d_locked = Daemon::new_with_keyring(
        cfg.clone(),
        dir.join("s_locked.sock"),
        state1.clone(),
        Arc::new(AtomicBool::new(false)),
        kr1.clone(),
    );
    d_locked.restore_session();
    let cap_locked = d_locked
        .capture_pane(
            p1,
            &thurm_proto::CaptureOpts {
                lines: None,
                scrollback: true,
                ansi: false,
            },
        )
        .unwrap();
    assert!(!cap_locked.contains("FAILCLOSED_LINE_00"));
    assert_eq!(
        scrollback_seal_files(&state1).len(),
        1,
        "KeyLocked must preserve scrollback-sealed files"
    );
    d_locked.close_pane(p1);
    drop(d_locked);

    kr1.set_locked(false);
    let d_unlocked = Daemon::new_with_keyring(
        cfg.clone(),
        dir.join("s_unlocked.sock"),
        state1.clone(),
        Arc::new(AtomicBool::new(false)),
        kr1,
    );
    d_unlocked.restore_session();
    let cap_unlocked = d_unlocked
        .capture_pane(
            p1,
            &thurm_proto::CaptureOpts {
                lines: None,
                scrollback: true,
                ansi: false,
            },
        )
        .unwrap();
    assert!(cap_unlocked.contains("FAILCLOSED_LINE_00"));
    d_unlocked.close_pane(p1);
    drop(d_unlocked);

    // 2. Wrong/auth-failed keyring fails closed and wipes scrollback-sealed/.
    let kr_orig = Arc::new(crate::sealfile::InMemoryKeyring::new());
    let state2 = dir.join("state2");
    let p2 = setup_pane(&state2, kr_orig);
    assert_eq!(scrollback_seal_files(&state2).len(), 1);
    let kr_wrong = Arc::new(crate::sealfile::InMemoryKeyring::new());
    kr_wrong.set_auth_failed(true);
    let d_wrong = Daemon::new_with_keyring(
        cfg.clone(),
        dir.join("s_wrong.sock"),
        state2.clone(),
        Arc::new(AtomicBool::new(false)),
        kr_wrong,
    );
    d_wrong.restore_session();
    let cap_wrong = d_wrong
        .capture_pane(
            p2,
            &thurm_proto::CaptureOpts {
                lines: None,
                scrollback: true,
                ansi: false,
            },
        )
        .unwrap();
    assert!(!cap_wrong.contains("FAILCLOSED_LINE_00"));
    assert!(
        !state2.join("scrollback-sealed").exists(),
        "KeyUnavailable must wipe scrollback-sealed/"
    );
    d_wrong.close_pane(p2);
    drop(d_wrong);

    // 3. Ciphertext tamper unlinks .seal file and restores empty scrollback; orphan files are swept.
    let kr3 = Arc::new(crate::sealfile::InMemoryKeyring::new());
    let state3 = dir.join("state3");
    let p3 = setup_pane(&state3, kr3.clone());
    let seal_files = scrollback_seal_files(&state3);
    assert_eq!(seal_files.len(), 1);
    let mut bytes = std::fs::read(&seal_files[0]).unwrap();
    let last = bytes.len() - 1;
    bytes[last] ^= 0xff;
    std::fs::write(&seal_files[0], bytes).unwrap();
    let orphan = state3.join("scrollback-sealed").join("orphan-pane.seal");
    std::fs::write(&orphan, b"orphan-garbage").unwrap();

    let d_tamper = Daemon::new_with_keyring(
        cfg.clone(),
        dir.join("s_tamper.sock"),
        state3.clone(),
        Arc::new(AtomicBool::new(false)),
        kr3,
    );
    d_tamper.restore_session();
    let cap_tamper = d_tamper
        .capture_pane(
            p3,
            &thurm_proto::CaptureOpts {
                lines: None,
                scrollback: true,
                ansi: false,
            },
        )
        .unwrap();
    assert!(!cap_tamper.contains("FAILCLOSED_LINE_00"));
    assert!(!seal_files[0].exists(), "tampered .seal must be unlinked");
    assert!(!orphan.exists(), "orphan .seal must be swept on restore");
    d_tamper.close_pane(p3);
    drop(d_tamper);

    // 4. Snapshot metadata tamper (expires_at mismatch vs AAD) fails closed and unlinks .seal.
    let kr4 = Arc::new(crate::sealfile::InMemoryKeyring::new());
    let state4 = dir.join("state4");
    let p4 = setup_pane(&state4, kr4.clone());
    let seal4 = scrollback_seal_files(&state4).pop().unwrap();
    let store4 = crate::persist::Store::new(state4.clone());
    let mut snap4 = store4.load().unwrap();
    let h = snap4.panes[0].sealed_scrollback.as_mut().unwrap();
    h.expires_at = h.expires_at.saturating_add(10);
    store4.save(&snap4).unwrap();

    let d_aad = Daemon::new_with_keyring(
        cfg.clone(),
        dir.join("s_aad.sock"),
        state4,
        Arc::new(AtomicBool::new(false)),
        kr4,
    );
    d_aad.restore_session();
    let cap_aad = d_aad
        .capture_pane(
            p4,
            &thurm_proto::CaptureOpts {
                lines: None,
                scrollback: true,
                ansi: false,
            },
        )
        .unwrap();
    assert!(!cap_aad.contains("FAILCLOSED_LINE_00"));
    assert!(!seal4.exists(), "AAD-mismatched .seal must be unlinked");
    d_aad.close_pane(p4);
    drop(d_aad);

    // 5. Lowered config TTL expires previously valid seal on restore and unlinks it.
    let kr5 = Arc::new(crate::sealfile::InMemoryKeyring::new());
    let state5 = dir.join("state5");
    let p5 = setup_pane(&state5, kr5.clone());
    let seal5 = scrollback_seal_files(&state5).pop().unwrap();
    let store5 = crate::persist::Store::new(state5.clone());
    let mut snap5 = store5.load().unwrap();
    let h5 = snap5.panes[0].sealed_scrollback.as_mut().unwrap();
    h5.created_at = h5.created_at.saturating_sub(120);
    store5.save(&snap5).unwrap();
    let mut short_cfg = cfg;
    short_cfg.session.persist_scrollback_ttl_secs = 60;
    let d_ttl = Daemon::new_with_keyring(
        short_cfg,
        dir.join("s_ttl.sock"),
        state5,
        Arc::new(AtomicBool::new(false)),
        kr5,
    );
    d_ttl.restore_session();
    let cap_ttl = d_ttl
        .capture_pane(
            p5,
            &thurm_proto::CaptureOpts {
                lines: None,
                scrollback: true,
                ansi: false,
            },
        )
        .unwrap();
    assert!(!cap_ttl.contains("FAILCLOSED_LINE_00"));
    assert!(!seal5.exists(), "TTL-expired .seal must be unlinked");
    d_ttl.close_pane(p5);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn persistent_scrollback_wipes_on_disable_and_zero_ttl_startup_and_runtime() {
    let dir = test_dir("persist-scrollback-wipe");
    let state_dir = dir.join("state");

    // 1. Startup with persist_scrollback_encrypted = false wipes pre-existing scrollback-sealed/.
    let sealed_dir = state_dir.join("scrollback-sealed");
    std::fs::create_dir_all(&sealed_dir).unwrap();
    std::fs::write(sealed_dir.join("leftover.seal"), b"stale").unwrap();
    let mut off_cfg = Config::default();
    off_cfg.session.persist = true;
    off_cfg.session.persist_scrollback_encrypted = false;
    let kr = Arc::new(crate::sealfile::InMemoryKeyring::new());
    let d_off = Daemon::new_with_keyring(
        off_cfg,
        dir.join("s_off.sock"),
        state_dir.clone(),
        Arc::new(AtomicBool::new(false)),
        kr.clone(),
    );
    assert!(!sealed_dir.exists());
    drop(d_off);

    // 2. Startup with persist_scrollback_ttl_secs = 0 wipes pre-existing scrollback-sealed/.
    std::fs::create_dir_all(&sealed_dir).unwrap();
    std::fs::write(sealed_dir.join("leftover2.seal"), b"stale").unwrap();
    let mut zero_ttl_cfg = Config::default();
    zero_ttl_cfg.session.persist = true;
    zero_ttl_cfg.session.persist_scrollback_encrypted = true;
    zero_ttl_cfg.session.persist_scrollback_ttl_secs = 0;
    let d_zero = Daemon::new_with_keyring(
        zero_ttl_cfg,
        dir.join("s_zero.sock"),
        state_dir.clone(),
        Arc::new(AtomicBool::new(false)),
        kr.clone(),
    );
    assert!(!sealed_dir.exists());
    drop(d_zero);

    // 3. Runtime apply_config toggling persist_scrollback_encrypted = false wipes files & clears handles.
    let mut cfg = Config::default();
    cfg.session.persist = true;
    cfg.session.persist_scrollback_encrypted = true;
    cfg.session.persist_scrollback_ttl_secs = 86_400;
    let d = Daemon::new_with_keyring(
        cfg.clone(),
        dir.join("s_rt.sock"),
        state_dir.clone(),
        Arc::new(AtomicBool::new(false)),
        kr,
    );
    let p = d
        .create_pane(
            CreatePane {
                command: Some(vec!["/bin/sh".into(), "-c".into(), "sleep 60".into()]),
                size: PaneSize {
                    cols: 80,
                    rows: 6,
                    cell_width: 8,
                    cell_height: 16,
                },
                ..Default::default()
            },
            None,
        )
        .unwrap();
    let p_arc = d.pane(p).unwrap();
    let mut data = String::new();
    for i in 0..20 {
        data.push_str(&format!("RUNTIME_WIPE_{i:02}\r\n"));
    }
    d.parse_output(&p_arc, data.as_bytes(), None);
    d.save_session_now().unwrap();
    assert_eq!(scrollback_seal_files(&state_dir).len(), 1);

    let mut disabled = cfg;
    disabled.session.persist_scrollback_encrypted = false;
    d.apply_config(disabled);
    assert!(!sealed_dir.exists(), "runtime disable must wipe scrollback-sealed/");
    let snap = d.store.as_ref().unwrap().load().unwrap();
    assert!(snap.panes[0].sealed_scrollback.is_none());

    d.close_pane(p);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn persistent_scrollback_clear_reset_close_quarantine_shutdown_and_teardown() {
    let dir = test_dir("persist-scrollback-lifecycle");
    let state_dir = dir.join("state");
    let mut cfg = Config::default();
    cfg.session.persist = true;
    cfg.session.persist_scrollback_encrypted = true;
    cfg.session.persist_scrollback_ttl_secs = 86_400;
    cfg.session.idle_suspend_secs = 60;
    let kr = Arc::new(crate::sealfile::InMemoryKeyring::new());
    let stopping = Arc::new(AtomicBool::new(false));

    let d = Daemon::new_with_keyring(
        cfg.clone(),
        dir.join("s.sock"),
        state_dir.clone(),
        stopping,
        kr.clone(),
    );
    let (client, _rx) = d.add_client();

    let make_pane_with_scrollback = |daemon: &Arc<Daemon>, tag: &str| {
        let p = daemon
            .create_pane(
                CreatePane {
                    command: Some(vec!["/bin/sh".into(), "-c".into(), "sleep 60".into()]),
                    size: PaneSize {
                        cols: 80,
                        rows: 6,
                        cell_width: 8,
                        cell_height: 16,
                    },
                    ..Default::default()
                },
                None,
            )
            .unwrap();
        let pane_arc = daemon.pane(p).unwrap();
        let mut s = String::new();
        for i in 0..60 {
            s.push_str(&format!("{tag}_{i:02}\r\n"));
        }
        daemon.parse_output(&pane_arc, s.as_bytes(), None);
        (p, pane_arc)
    };

    // ClearScrollback, ClearScreen, Reset, PTY ED 3, PTY RIS, close_pane, quarantine eviction all unlink .seal.
    let (p1, p1_arc) = make_pane_with_scrollback(&d, "CLEAR_SB");
    d.save_session_now().unwrap();
    assert_eq!(scrollback_seal_files(&state_dir).len(), 1);
    d.dispatch(&client, Request::ClearScrollback { pane: p1 })
        .unwrap();
    assert!(scrollback_seal_files(&state_dir).is_empty());
    d.close_pane(p1);

    let (p2, _) = make_pane_with_scrollback(&d, "CLEAR_SCR");
    d.save_session_now().unwrap();
    assert_eq!(scrollback_seal_files(&state_dir).len(), 1);
    d.dispatch(&client, Request::ClearScreen { pane: p2 })
        .unwrap();
    assert!(scrollback_seal_files(&state_dir).is_empty());
    d.close_pane(p2);

    let (p3, _) = make_pane_with_scrollback(&d, "RESET_REQ");
    d.save_session_now().unwrap();
    assert_eq!(scrollback_seal_files(&state_dir).len(), 1);
    d.dispatch(&client, Request::Reset { pane: p3 }).unwrap();
    assert!(scrollback_seal_files(&state_dir).is_empty());
    d.close_pane(p3);

    let (p4, p4_arc) = make_pane_with_scrollback(&d, "PTY_ED3");
    d.save_session_now().unwrap();
    assert_eq!(scrollback_seal_files(&state_dir).len(), 1);
    d.parse_output(&p4_arc, b"\x1b[3J", None);
    assert!(scrollback_seal_files(&state_dir).is_empty());
    d.close_pane(p4);

    let (p5, p5_arc) = make_pane_with_scrollback(&d, "PTY_RIS");
    d.save_session_now().unwrap();
    assert_eq!(scrollback_seal_files(&state_dir).len(), 1);
    d.parse_output(&p5_arc, b"\x1bc", None);
    assert!(scrollback_seal_files(&state_dir).is_empty());
    d.close_pane(p5);

    let (p6, _) = make_pane_with_scrollback(&d, "CLOSE_PANE");
    d.save_session_now().unwrap();
    assert_eq!(scrollback_seal_files(&state_dir).len(), 1);
    d.close_pane(p6);
    assert!(scrollback_seal_files(&state_dir).is_empty());

    let (p7, _) = make_pane_with_scrollback(&d, "QUARANTINE");
    d.save_session_now().unwrap();
    assert_eq!(scrollback_seal_files(&state_dir).len(), 1);
    let t0 = Instant::now();
    d.quarantine_panes_at(&client, vec![p7], 30, t0).unwrap();
    d.sweep_expired_undo_quarantine_at(t0 + Duration::from_secs(31));
    assert!(scrollback_seal_files(&state_dir).is_empty());
    drop(p1_arc);

    // Request::Shutdown preserves scrollback (including idle-Suspended panes) across restore.
    let (ps_active, _) = make_pane_with_scrollback(&d, "SHUTDOWN_ACTIVE");
    let (ps_susp, _) = make_pane_with_scrollback(&d, "SHUTDOWN_SUSP");
    d.backdate_pane_activity(ps_susp, Duration::from_secs(120));
    d.park_idle_panes_now();
    assert!(d.suspended_file_of(ps_susp).is_some());
    d.dispatch(&client, Request::Shutdown { kill_panes: true })
        .unwrap();
    d.notify_shutdown();
    assert_eq!(scrollback_seal_files(&state_dir).len(), 2);
    drop(d);

    let d_restarted = Daemon::new_with_keyring(
        cfg.clone(),
        dir.join("s2.sock"),
        state_dir.clone(),
        Arc::new(AtomicBool::new(false)),
        kr.clone(),
    );
    d_restarted.restore_session();
    assert!(
        d_restarted
            .capture_pane(
                ps_active,
                &thurm_proto::CaptureOpts {
                    lines: None,
                    scrollback: true,
                    ansi: false
                }
            )
            .unwrap()
            .contains("SHUTDOWN_ACTIVE_00")
    );
    assert!(
        d_restarted
            .capture_pane(
                ps_susp,
                &thurm_proto::CaptureOpts {
                    lines: None,
                    scrollback: true,
                    ansi: false
                }
            )
            .unwrap()
            .contains("SHUTDOWN_SUSP_00")
    );
    d_restarted.close_pane(ps_active);
    d_restarted.close_pane(ps_susp);
    drop(d_restarted);

    // SIGTERM teardown preserves `just_exited` within TEARDOWN_GRACE (including idle-Suspended),
    // whereas expired `just_exited` when `!stopping` unlinks `.seal`.
    let state_sig = dir.join("state-sig");
    let stopping_sig = Arc::new(AtomicBool::new(false));
    let d_sig = Daemon::new_with_keyring(
        cfg.clone(),
        dir.join("s_sig.sock"),
        state_sig.clone(),
        stopping_sig.clone(),
        kr.clone(),
    );
    let (pe_expired, pe_expired_arc) = make_pane_with_scrollback(&d_sig, "EXITED_EXPIRED");
    d_sig.save_session_now().unwrap();
    let expired_seal = scrollback_seal_files(&state_sig).pop().unwrap();
    assert!(expired_seal.exists());
    // Simulate pane exiting cleanly while daemon is NOT stopping, then TEARDOWN_GRACE elapsing.
    d_sig.pane_exited(&pe_expired_arc);
    assert!(expired_seal.exists(), "pane_exited defers unlink during TEARDOWN_GRACE");
    {
        let mut je = d_sig.just_exited.lock();
        je[0].1 = Instant::now() - TEARDOWN_GRACE - Duration::from_secs(1);
    }
    d_sig.prune_expired_just_exited();
    assert!(
        !expired_seal.exists(),
        "expired just_exited while !stopping must unlink persistent .seal"
    );
    let _ = pe_expired;

    let (pe_susp, pe_susp_arc) = make_pane_with_scrollback(&d_sig, "TEARDOWN_SUSP");
    d_sig.backdate_pane_activity(pe_susp, Duration::from_secs(120));
    d_sig.park_idle_panes_now();
    d_sig.pane_exited(&pe_susp_arc);
    // Now SIGTERM hits within TEARDOWN_GRACE.
    stopping_sig.store(true, Ordering::SeqCst);
    d_sig.teardown_exits();
    d_sig.save_session_for_shutdown().unwrap();
    d_sig.notify_shutdown();
    drop(d_sig);

    let d_sig2 = Daemon::new_with_keyring(
        cfg,
        dir.join("s_sig2.sock"),
        state_sig,
        Arc::new(AtomicBool::new(false)),
        kr,
    );
    d_sig2.restore_session();
    assert!(
        d_sig2
            .capture_pane(
                pe_susp,
                &thurm_proto::CaptureOpts {
                    lines: None,
                    scrollback: true,
                    ansi: false
                }
            )
            .unwrap()
            .contains("TEARDOWN_SUSP_00")
    );
    d_sig2.close_pane(pe_susp);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn resume_records_v2_auth_boundary_and_post_reboot_inspect_lifecycle() {
    let dir = test_dir("resume-records-v2-auth");
    let mut cfg = Config::default();
    cfg.session.persist = true;
    cfg.session.resume_programs = thurm_config::ResumeProgramsMode::All;
    cfg.terminal.shell = Some(vec!["/bin/sh".into()]);
    let d = Daemon::new(
        cfg.clone(),
        dir.join("s1.sock"),
        dir.join("state"),
        Arc::new(AtomicBool::new(false)),
    );

    // 1. Auth boundary for ResumeRecords (v1) vs ResumeRecordsV2 (v2).
    let refused = |res: &Result<Response, String>| matches!(res, Err(e) if e == "not allowed");

    // Verified local desktop app: v2 succeeds, v1 is still strictly rejected.
    let (desktop, _drx) = make_desktop_app_client(&d);
    assert!(refused(&d.dispatch(&desktop, Request::ResumeRecords { pane: None })));
    assert!(matches!(
        d.dispatch(&desktop, Request::ResumeRecordsV2 { pane: None }),
        Ok(Response::ResumeRecordsV2(_))
    ));

    // principal == None (even with ui + ext_ui) MUST fail closed on v2.
    let (no_principal, _) = d.add_client();
    no_principal.ui.store(true, Ordering::SeqCst);
    no_principal.ext_ui.store(true, Ordering::SeqCst);
    assert!(refused(&d.dispatch(&no_principal, Request::ResumeRecordsV2 { pane: None })));

    // Tailscale principal MUST fail closed on v2.
    let (ts, _) = d.add_client();
    *ts.principal.lock() = Some(thurm_proto::Principal {
        kind: thurm_proto::PrincipalKind::Tailscale,
        ..Default::default()
    });
    ts.ui.store(true, Ordering::SeqCst);
    ts.ext_ui.store(true, Ordering::SeqCst);
    assert!(refused(&d.dispatch(&ts, Request::ResumeRecordsV2 { pane: None })));

    // Wrong UID peer MUST fail closed on v2.
    let (wrong_uid, _) = d.add_client();
    *wrong_uid.principal.lock() = Some(thurm_proto::Principal {
        kind: thurm_proto::PrincipalKind::Peer,
        uid: Some(unsafe { libc::getuid() }.wrapping_add(1)),
        ..Default::default()
    });
    wrong_uid.ui.store(true, Ordering::SeqCst);
    wrong_uid.ext_ui.store(true, Ordering::SeqCst);
    assert!(refused(&d.dispatch(&wrong_uid, Request::ResumeRecordsV2 { pane: None })));

    // Missing ext_ui, !ui, mobile = true, or passive_ui = true MUST fail closed on v2.
    let (no_ext_ui, _) = make_desktop_app_client(&d);
    no_ext_ui.ext_ui.store(false, Ordering::SeqCst);
    assert!(refused(&d.dispatch(&no_ext_ui, Request::ResumeRecordsV2 { pane: None })));

    let (no_ui, _) = make_desktop_app_client(&d);
    no_ui.ui.store(false, Ordering::SeqCst);
    assert!(refused(&d.dispatch(&no_ui, Request::ResumeRecordsV2 { pane: None })));

    let (mob, _) = make_desktop_app_client(&d);
    mob.mobile.store(true, Ordering::SeqCst);
    assert!(refused(&d.dispatch(&mob, Request::ResumeRecordsV2 { pane: None })));

    let (passive, _) = make_desktop_app_client(&d);
    passive.passive_ui.store(true, Ordering::SeqCst);
    assert!(refused(&d.dispatch(&passive, Request::ResumeRecordsV2 { pane: None })));

    // 2. Post-reboot inspect-only `restored_record` lifecycle:
    // Create two shell panes and persist SavedProgramResume records into session.json.
    let p_resumed = d
        .create_pane(
            CreatePane {
                command: None,
                ..Default::default()
            },
            None,
        )
        .unwrap();
    let p_skipped = d
        .create_pane(
            CreatePane {
                command: Some(vec!["/bin/sh".into(), "-c".into(), "sleep 60".into()]),
                ..Default::default()
            },
            None,
        )
        .unwrap();
    d.save_session_for_shutdown().unwrap();
    let store = d.store.as_ref().unwrap();
    let mut snap = store.load().unwrap();
    let uid = unsafe { libc::getuid() };
    for ps in &mut snap.panes {
        if ps.id == p_resumed {
            ps.program_resume = Some(crate::persist::SavedProgramResume {
                argv: vec!["/usr/bin/true".into(), "--arg".into()],
                cwd: Some("/tmp".into()),
                cwd_from_report: false,
                first_process: false,
                uid,
                reported_at: 1_700_000_000,
                process_name: "demo-resumed".into(),
                process_exe: "/usr/bin/true".into(),
                launch: Some(crate::persist::SavedLaunchEvidence {
                    program: "/usr/bin/true".into(),
                    script: None,
                    script_target: None,
                    flags: Vec::new(),
                }),
                wrapped: false,
                attempted: false,
                env: Vec::new(),
                detected: false,
            });
        } else if ps.id == p_skipped {
            ps.program_resume = Some(crate::persist::SavedProgramResume {
                argv: vec!["/usr/bin/false".into()],
                cwd: Some("/tmp".into()),
                cwd_from_report: false,
                first_process: false,
                uid,
                reported_at: 1_700_000_001,
                process_name: "demo-skipped".into(),
                process_exe: "/usr/bin/false".into(),
                launch: Some(crate::persist::SavedLaunchEvidence {
                    program: "/usr/bin/false".into(),
                    script: None,
                    script_target: None,
                    flags: Vec::new(),
                }),
                wrapped: false,
                attempted: true,
                env: Vec::new(),
                detected: true,
            });
        }
    }
    store.save(&snap).unwrap();
    d.close_pane(p_resumed);
    d.close_pane(p_skipped);
    drop(d);

    // Verify root fails closed and discards saved program_resume records during restore.
    let d_root = Daemon::new(
        cfg.clone(),
        dir.join("s_root.sock"),
        dir.join("state"),
        Arc::new(AtomicBool::new(false)),
    );
    d_root.restore_session_with_root(true);
    let (desktop_root, _) = make_desktop_app_client(&d_root);
    let Response::ResumeRecordsV2(root_records) = d_root
        .dispatch(&desktop_root, Request::ResumeRecordsV2 { pane: None })
        .unwrap()
    else {
        panic!("expected ResumeRecordsV2");
    };
    assert!(
        root_records.iter().all(|r| r.records.is_empty()),
        "running as root must discard saved program_resume records on restore"
    );
    d_root.close_pane(p_resumed);
    d_root.close_pane(p_skipped);
    drop(d_root);

    let d2 = Daemon::new(
        cfg,
        dir.join("s2.sock"),
        dir.join("state"),
        Arc::new(AtomicBool::new(false)),
    );
    d2.restore_session_with_root(false);
    let (desktop2, _) = make_desktop_app_client(&d2);
    let Response::ResumeRecordsV2(all) = d2
        .dispatch(&desktop2, Request::ResumeRecordsV2 { pane: None })
        .unwrap()
    else {
        panic!("expected ResumeRecordsV2");
    };
    let rec_resumed = all.iter().find(|r| r.pane == p_resumed).unwrap();
    assert_eq!(rec_resumed.records.len(), 1);
    assert_eq!(rec_resumed.records[0].process_name, "demo-resumed");
    assert_eq!(rec_resumed.records[0].pid, 0);
    assert!(rec_resumed.records[0].chosen);
    assert!(!rec_resumed.records[0].detected);

    let rec_skipped = all.iter().find(|r| r.pane == p_skipped).unwrap();
    assert_eq!(rec_skipped.records.len(), 1);
    assert_eq!(rec_skipped.records[0].process_name, "demo-skipped");
    assert_eq!(rec_skipped.records[0].pid, 0);
    assert!(!rec_skipped.records[0].chosen);
    assert!(rec_skipped.records[0].detected);

    // Inspect-only restored records must NEVER be re-saved into session.json.
    d2.save_session_for_shutdown().unwrap();
    let snap_after = d2.store.as_ref().unwrap().load().unwrap();
    assert!(
        snap_after.panes.iter().all(|p| p.program_resume.is_none()),
        "restored_record must not be persisted back to session.json"
    );

    // Clearing removes the inspect-only record.
    {
        let p_arc = d2.pane(p_resumed).unwrap();
        let mut st = p_arc.state.lock();
        st.resume.clear_restored_record();
    }
    let Response::ResumeRecordsV2(after_clear) = d2
        .dispatch(
            &desktop2,
            Request::ResumeRecordsV2 {
                pane: Some(p_resumed),
            },
        )
        .unwrap()
    else {
        panic!("expected ResumeRecordsV2");
    };
    assert!(after_clear[0].records.is_empty());

    d2.close_pane(p_resumed);
    d2.close_pane(p_skipped);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn persistent_scrollback_apply_config_disable_racing_save_leaves_no_seal_files() {
    struct BlockingKeyring {
        inner: crate::sealfile::InMemoryKeyring,
        arm: AtomicBool,
        entered_tx: crossbeam_channel::Sender<()>,
        release_rx: crossbeam_channel::Receiver<()>,
    }

    impl crate::sealfile::KeyringBackend for BlockingKeyring {
        fn load_or_create_key(&self, account: &str) -> std::io::Result<crate::sealfile::SealKey> {
            if self.arm.swap(false, Ordering::SeqCst) {
                let _ = self.entered_tx.send(());
                let _ = self.release_rx.recv();
            }
            self.inner.load_or_create_key(account)
        }

        fn load_key(&self, account: &str) -> std::io::Result<Option<crate::sealfile::SealKey>> {
            self.inner.load_key(account)
        }

        fn delete_key(&self, account: &str) -> std::io::Result<()> {
            self.inner.delete_key(account)
        }
    }

    for zero_ttl in [false, true] {
        let dir = test_dir(if zero_ttl {
            "persist-race-ttl0"
        } else {
            "persist-race-disable"
        });
        let state_dir = dir.join("state");
        let (entered_tx, entered_rx) = crossbeam_channel::bounded(1);
        let (release_tx, release_rx) = crossbeam_channel::bounded(1);
        let kr = Arc::new(BlockingKeyring {
            inner: crate::sealfile::InMemoryKeyring::new(),
            arm: AtomicBool::new(true),
            entered_tx,
            release_rx,
        });

        let mut cfg = Config::default();
        cfg.session.persist = true;
        cfg.session.persist_scrollback_encrypted = true;
        cfg.session.persist_scrollback_ttl_secs = 86_400;

        let d = Daemon::new_with_keyring(
            cfg.clone(),
            dir.join("s.sock"),
            state_dir.clone(),
            Arc::new(AtomicBool::new(false)),
            kr,
        );
        let p = d
            .create_pane(
                CreatePane {
                    command: Some(vec!["/bin/sh".into(), "-c".into(), "sleep 60".into()]),
                    size: PaneSize {
                        cols: 80,
                        rows: 6,
                        cell_width: 8,
                        cell_height: 16,
                    },
                    ..Default::default()
                },
                None,
            )
            .unwrap();
        let pane_arc = d.pane(p).unwrap();
        let mut s = String::new();
        for i in 0..30 {
            s.push_str(&format!("RACE_LINE_{i:02}\r\n"));
        }
        d.parse_output(&pane_arc, s.as_bytes(), None);

        let d_save = Arc::clone(&d);
        let save_handle = std::thread::spawn(move || d_save.save_session_now());

        // Wait until `save_session_now` is actively inside off-lock `seal_persistent_at`.
        entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("save never reached keyring");

        let mut next_cfg = cfg;
        if zero_ttl {
            next_cfg.session.persist_scrollback_ttl_secs = 0;
        } else {
            next_cfg.session.persist_scrollback_encrypted = false;
        }
        let d_cfg = Arc::clone(&d);
        let cfg_handle = std::thread::spawn(move || d_cfg.apply_config(next_cfg));

        // Wait until `apply_config` has updated config, bumped `persist_scrollback_epoch`,
        // cleared `persistent_seal`, and is waiting on `save_lock`.
        let deadline = Instant::now() + Duration::from_secs(5);
        while d.persist_scrollback_epoch.load(Ordering::SeqCst) == 0
            || d.persistent_seal.lock().is_some()
        {
            assert!(
                Instant::now() < deadline,
                "apply_config did not advance persist_scrollback_epoch"
            );
            std::thread::yield_now();
        }

        // Release `save_session_now` to complete off-lock encryption and disk write.
        release_tx.send(()).unwrap();
        save_handle.join().unwrap().unwrap();
        cfg_handle.join().unwrap();

        assert!(
            scrollback_seal_files(&state_dir).is_empty(),
            "no .seal files may survive apply_config disable race"
        );
        assert!(
            !state_dir.join("scrollback-sealed").exists(),
            "scrollback-sealed/ must stay wiped after race"
        );
        assert!(
            pane_arc.state.lock().persisted_scrollback.is_none(),
            "st.persisted_scrollback must be None after race"
        );
        let snap = d.store.as_ref().unwrap().load().unwrap();
        assert!(
            snap.panes.iter().all(|ps| ps.sealed_scrollback.is_none()),
            "session.json must not retain sealed_scrollback handle after race"
        );

        d.close_pane(p);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod nvim_tests {
    use super::*;
    use thurm_proto::{Principal, PrincipalKind, SplitDir, UiCommand};

    fn local_principal() -> Principal {
        Principal {
            kind: PrincipalKind::Peer,
            uid: Some(unsafe { libc::getuid() }),
            display: "local".into(),
            ..Default::default()
        }
    }

    fn tailnet_principal() -> Principal {
        Principal {
            kind: PrincipalKind::Tailscale,
            display: "remote@example.com".into(),
            user_id: Some(7),
            ..Default::default()
        }
    }

    fn test_daemon(tag: &str) -> (Arc<Daemon>, PathBuf) {
        static SEQ: AtomicU64 = AtomicU64::new(1);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("thurm-nvim-{tag}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let daemon = Daemon::new(
            Config::default(),
            dir.join("s.sock"),
            dir.join("state"),
            Arc::new(AtomicBool::new(false)),
        );
        (daemon, dir)
    }

    #[test]
    fn nvim_register_enforces_verified_local_peer_cap_bounds_and_anti_hijack() {
        let (daemon, dir) = test_daemon("reg-auth");
        let p1 = daemon
            .create_pane(
                CreatePane {
                    command: Some(vec!["/bin/sh".into(), "-c".into(), "sleep 60".into()]),
                    ..Default::default()
                },
                None,
            )
            .unwrap();
        let p2 = daemon
            .create_pane(
                CreatePane {
                    command: Some(vec!["/bin/sh".into(), "-c".into(), "sleep 60".into()]),
                    ..Default::default()
                },
                None,
            )
            .unwrap();

        // 1. Unauthenticated (principal == None), Tailscale, mobile, and missing CAP_NVIM_OPEN fail closed.
        let (none_client, _) = daemon.add_client();
        none_client.nvim_open.store(true, Ordering::Relaxed);
        assert!(
            daemon
                .dispatch(&none_client, Request::NvimRegister { panes: vec![p1] })
                .is_err()
        );

        let (tailnet_client, _) = daemon.add_client();
        *tailnet_client.principal.lock() = Some(tailnet_principal());
        tailnet_client.nvim_open.store(true, Ordering::Relaxed);
        assert!(
            daemon
                .dispatch(&tailnet_client, Request::NvimRegister { panes: vec![p1] })
                .is_err()
        );

        let (mobile_client, _) = daemon.add_client();
        *mobile_client.principal.lock() = Some(tailnet_principal());
        mobile_client.mobile.store(true, Ordering::Relaxed);
        mobile_client.nvim_open.store(true, Ordering::Relaxed);
        assert!(
            daemon
                .dispatch(&mobile_client, Request::NvimRegister { panes: vec![p1] })
                .is_err()
        );

        let (no_cap_client, _) = daemon.add_client();
        *no_cap_client.principal.lock() = Some(local_principal());
        assert!(
            daemon
                .dispatch(&no_cap_client, Request::NvimRegister { panes: vec![p1] })
                .is_err()
        );

        // 2. Verified local peer with CAP_NVIM_OPEN rejects > 256 panes.
        let (owner_a, _) = daemon.add_client();
        *owner_a.principal.lock() = Some(local_principal());
        owner_a.nvim_open.store(true, Ordering::Relaxed);
        let too_many: Vec<PaneId> = (0..257).map(|_| p1).collect();
        assert!(
            daemon
                .dispatch(&owner_a, Request::NvimRegister { panes: too_many })
                .is_err()
        );

        // 3. Owner A claims p1; Owner B cannot hijack p1 (nor partially claim p2 when [p2, p1] fails).
        assert!(matches!(
            daemon.dispatch(&owner_a, Request::NvimRegister { panes: vec![p1] }),
            Ok(Response::Ok)
        ));
        let (owner_b, _) = daemon.add_client();
        *owner_b.principal.lock() = Some(local_principal());
        owner_b.nvim_open.store(true, Ordering::Relaxed);
        assert!(
            daemon
                .dispatch(&owner_b, Request::NvimRegister { panes: vec![p2, p1] })
                .is_err()
        );
        assert_eq!(daemon.pane(p1).unwrap().state.lock().nvim_owner, Some(owner_a.id));
        assert_eq!(daemon.pane(p2).unwrap().state.lock().nvim_owner, None);

        // 4. remove_client clears nvim_owner, allowing Owner B to register p1 cleanly.
        daemon.remove_client(owner_a.id);
        assert_eq!(daemon.pane(p1).unwrap().state.lock().nvim_owner, None);
        assert!(matches!(
            daemon.dispatch(&owner_b, Request::NvimRegister { panes: vec![p1] }),
            Ok(Response::Ok)
        ));
        assert_eq!(daemon.pane(p1).unwrap().state.lock().nvim_owner, Some(owner_b.id));

        // 5. finish_immediate_close clears nvim_owner.
        let pane1_arc = daemon.pane(p1).unwrap();
        assert!(daemon.close_pane(p1));
        assert_eq!(pane1_arc.state.lock().nvim_owner, None);

        // 6. finalize_quarantined_pane clears nvim_owner.
        assert!(matches!(
            daemon.dispatch(&owner_b, Request::NvimRegister { panes: vec![p2] }),
            Ok(Response::Ok)
        ));
        let pane2_arc = daemon.pane(p2).unwrap();
        assert!(matches!(
            daemon.dispatch(
                &owner_b,
                Request::ClosePaneUndoable {
                    pane: p2,
                    undoable_for_secs: 60,
                }
            ),
            Ok(Response::Ok)
        ));
        // Quarantined pane is hidden from NvimSplit/NvimOpen and NvimRegister.
        assert!(
            daemon
                .dispatch(
                    &owner_b,
                    Request::NvimSplit {
                        pane: p2,
                        dir: SplitDir::Right,
                    }
                )
                .is_err()
        );
        daemon.drain_undo_quarantine();
        assert_eq!(pane2_arc.state.lock().nvim_owner, None);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn nvim_owner_cleared_on_pane_exited() {
        let (daemon, dir) = test_daemon("exit-clear");
        let pane = daemon
            .create_pane(
                CreatePane {
                    command: Some(vec!["/bin/sh".into(), "-c".into(), "exit 0".into()]),
                    hold: true,
                    ..Default::default()
                },
                None,
            )
            .unwrap();
        let (owner, _) = daemon.add_client();
        *owner.principal.lock() = Some(local_principal());
        owner.nvim_open.store(true, Ordering::Relaxed);
        assert!(matches!(
            daemon.dispatch(&owner, Request::NvimRegister { panes: vec![pane] }),
            Ok(Response::Ok)
        ));
        let p_arc = daemon.pane(pane).unwrap();
        // Wait for natural exit (hold: true keeps pane in self.panes so we can inspect nvim_owner).
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            let st = p_arc.state.lock();
            if !st.info.alive && st.nvim_owner.is_none() {
                break;
            }
            drop(st);
            std::thread::sleep(Duration::from_millis(10));
        }
        {
            let st = p_arc.state.lock();
            assert!(!st.info.alive);
            assert_eq!(st.nvim_owner, None);
        }
        assert!(
            daemon
                .dispatch(
                    &owner,
                    Request::NvimSplit {
                        pane,
                        dir: SplitDir::Right,
                    }
                )
                .is_err()
        );

        daemon.close_pane(pane);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn nvim_split_and_open_route_only_to_owner_and_validate_inputs() {
        let (daemon, dir) = test_daemon("route-open");
        let pane = daemon
            .create_pane(
                CreatePane {
                    command: Some(vec!["/bin/sh".into(), "-c".into(), "sleep 60".into()]),
                    ..Default::default()
                },
                None,
            )
            .unwrap();

        let (caller, caller_rx) = daemon.add_client();
        caller.ui.store(true, Ordering::Relaxed);
        *caller.principal.lock() = Some(local_principal());

        // Fails cleanly when unregistered.
        assert!(
            daemon
                .dispatch(
                    &caller,
                    Request::NvimSplit {
                        pane,
                        dir: SplitDir::Right,
                    }
                )
                .is_err()
        );
        assert!(
            daemon
                .dispatch(
                    &caller,
                    Request::NvimOpen {
                        pane,
                        path: "src/lib.rs".into(),
                        line: Some(12),
                        dir: SplitDir::Down,
                        cwd: Some("/tmp".into()),
                    }
                )
                .is_err()
        );

        // Register owner via Hello + NvimRegister.
        let (owner, owner_rx) = daemon.add_client();
        *owner.principal.lock() = Some(local_principal());
        assert!(matches!(
            daemon.dispatch(
                &owner,
                Request::Hello {
                    client: "thurm-nvim".into(),
                    version: PROTOCOL_VERSION,
                    ui: false,
                    capabilities: vec![thurm_proto::CAP_NVIM_OPEN.into()],
                }
            ),
            Ok(Response::Hello { .. })
        ));
        let _ = owner_rx.try_recv();
        assert!(matches!(
            daemon.dispatch(&owner, Request::NvimRegister { panes: vec![pane] }),
            Ok(Response::Ok)
        ));

        // Non-verified/remote peers (tailnet, WireGuard, principal == None) fail closed on NvimSplit & NvimOpen.
        let (tailnet_caller, _) = daemon.add_client();
        *tailnet_caller.principal.lock() = Some(tailnet_principal());
        let (wg_caller, _) = daemon.add_client();
        *wg_caller.principal.lock() = Some(Principal {
            kind: PrincipalKind::WireGuard,
            display: "wg-peer".into(),
            node: Some("pubkey".into()),
            ..Default::default()
        });
        let (unauth_caller, _) = daemon.add_client();
        for untrusted in [&tailnet_caller, &wg_caller, &unauth_caller] {
            assert!(
                daemon
                    .dispatch(
                        untrusted,
                        Request::NvimSplit {
                            pane,
                            dir: SplitDir::Right,
                        }
                    )
                    .is_err()
            );
            assert!(
                daemon
                    .dispatch(
                        untrusted,
                        Request::NvimOpen {
                            pane,
                            path: "/etc/passwd".into(),
                            line: Some(1),
                            dir: SplitDir::Right,
                            cwd: Some("/tmp".into()),
                        }
                    )
                    .is_err()
            );
        }
        assert!(owner_rx.try_recv().is_err());

        // Validation rejects invalid path, line == 0, invalid cwd before routing.
        for bad in [
            Request::NvimOpen {
                pane,
                path: "".into(),
                line: None,
                dir: SplitDir::Right,
                cwd: None,
            },
            Request::NvimOpen {
                pane,
                path: "bad\u{202E}name.rs".into(),
                line: None,
                dir: SplitDir::Right,
                cwd: None,
            },
            Request::NvimOpen {
                pane,
                path: "ok.rs".into(),
                line: Some(0),
                dir: SplitDir::Right,
                cwd: None,
            },
            Request::NvimOpen {
                pane,
                path: "ok.rs".into(),
                line: Some(1),
                dir: SplitDir::Right,
                cwd: Some("relative/dir".into()),
            },
        ] {
            assert!(daemon.dispatch(&caller, bad).is_err());
        }
        assert!(owner_rx.try_recv().is_err());

        // Valid NvimSplit + NvimOpen deliver only to `owner` on Lane::High, non-droppable.
        assert!(matches!(
            daemon.dispatch(
                &caller,
                Request::NvimSplit {
                    pane,
                    dir: SplitDir::Down,
                }
            ),
            Ok(Response::Ok)
        ));
        assert!(matches!(
            daemon.dispatch(
                &caller,
                Request::NvimOpen {
                    pane,
                    path: "src/lib.rs".into(),
                    line: Some(42),
                    dir: SplitDir::Right,
                    cwd: Some("~/dev".into()),
                }
            ),
            Ok(Response::Ok)
        ));

        // Outbound lane & droppability contract.
        let split_msg = ServerMessage::Event(Event::NvimSplit {
            pane,
            dir: SplitDir::Down,
        });
        assert!(!is_droppable_event(&split_msg));
        assert_eq!(classify_outbound(&owner, &split_msg, false, 256), Lane::High);
        assert_eq!(message_weights(&split_msg), (false, 256));

        let open_msg = ServerMessage::Event(Event::NvimOpen {
            pane,
            path: "src/lib.rs".into(),
            line: Some(42),
            dir: SplitDir::Right,
            cwd: Some("~/dev".into()),
        });
        assert!(!is_droppable_event(&open_msg));
        assert_eq!(classify_outbound(&owner, &open_msg, false, 256), Lane::High);

        assert!(matches!(
            owner_rx.try_recv(),
            Ok(ServerMessage::Event(Event::NvimSplit {
                pane: p,
                dir: SplitDir::Down,
            })) if p == pane
        ));
        assert!(matches!(
            owner_rx.try_recv(),
            Ok(ServerMessage::Event(Event::NvimOpen {
                pane: p,
                ref path,
                line: Some(42),
                dir: SplitDir::Right,
                cwd: Some(ref cwd),
            })) if p == pane && path == "src/lib.rs" && cwd == "~/dev"
        ));
        // Caller (and other UI clients) do NOT receive NvimSplit/NvimOpen events.
        while let Ok(msg) = caller_rx.try_recv() {
            assert!(
                !matches!(
                    msg,
                    ServerMessage::Event(Event::NvimSplit { .. } | Event::NvimOpen { .. })
                ),
                "unexpected nvim event delivered to non-owner: {msg:?}"
            );
        }

        // After owning client disconnects, routing fails cleanly.
        daemon.remove_client(owner.id);
        assert!(
            daemon
                .dispatch(
                    &caller,
                    Request::NvimSplit {
                        pane,
                        dir: SplitDir::Right,
                    }
                )
                .is_err()
        );

        daemon.close_pane(pane);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn nvim_layout_ui_commands_require_cap_nvim_layout() {
        let (daemon, dir) = test_daemon("layout-cap");
        let pane = daemon
            .create_pane(
                CreatePane {
                    command: Some(vec!["/bin/sh".into(), "-c".into(), "sleep 60".into()]),
                    ..Default::default()
                },
                None,
            )
            .unwrap();

        let (legacy_ui, _) = daemon.add_client();
        assert!(matches!(
            daemon.dispatch(
                &legacy_ui,
                Request::Hello {
                    client: "legacy-desktop".into(),
                    version: PROTOCOL_VERSION,
                    ui: true,
                    capabilities: vec![
                        thurm_proto::CAP_ACTIVE_SIZE.into(),
                        thurm_proto::CAP_UI_LAYOUT.into(),
                    ],
                }
            ),
            Ok(Response::Hello { .. })
        ));

        let cmds = [
            UiCommand::MoveToNewTab {
                pane,
                target: Some(pane),
                background: false,
            },
            UiCommand::ResizeSplit {
                pane,
                dir: SplitDir::Right,
                delta_cells: 5,
                target_cells: None,
            },
            UiCommand::MovePaneToEdge {
                pane,
                dir: SplitDir::Left,
            },
        ];

        for cmd in &cmds {
            let err = daemon
                .dispatch(&legacy_ui, Request::Ui(cmd.clone()))
                .unwrap_err();
            assert_eq!(err, thurm_proto::UI_TOO_OLD, "{cmd:?}");
        }

        // Replace with a modern desktop UI advertising CAP_NVIM_LAYOUT.
        daemon.remove_client(legacy_ui.id);
        let (modern_ui, modern_rx) = daemon.add_client();
        assert!(matches!(
            daemon.dispatch(
                &modern_ui,
                Request::Hello {
                    client: "modern-desktop".into(),
                    version: PROTOCOL_VERSION,
                    ui: true,
                    capabilities: vec![
                        thurm_proto::CAP_ACTIVE_SIZE.into(),
                        thurm_proto::CAP_UI_LAYOUT.into(),
                        thurm_proto::CAP_NVIM_LAYOUT.into(),
                    ],
                }
            ),
            Ok(Response::Hello { .. })
        ));

        for cmd in &cmds {
            assert!(matches!(
                daemon.dispatch(&modern_ui, Request::Ui(cmd.clone())),
                Ok(Response::Ok)
            ));
            let got = modern_rx.try_recv().expect("expected Event::Ui");
            assert!(
                matches!(got, ServerMessage::Event(Event::Ui(ref c)) if c == cmd),
                "unexpected {got:?}"
            );
        }

        daemon.close_pane(pane);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod ai_and_replay_tests {
    use super::*;
    use std::io::{Read as _, Write as _};
    use std::net::TcpListener;
    use std::sync::atomic::AtomicUsize;
    use thurm_config::{AiConfig, AiProvider, RedactedSecret};
    use thurm_proto::{Principal, PrincipalKind};

    fn local_principal() -> Principal {
        Principal {
            kind: PrincipalKind::Peer,
            uid: Some(unsafe { libc::getuid() }),
            display: "local".into(),
            ..Default::default()
        }
    }

    fn tailnet_principal() -> Principal {
        Principal {
            kind: PrincipalKind::Tailscale,
            display: "remote@example.com".into(),
            user_id: Some(7),
            ..Default::default()
        }
    }

    fn spawn_counting_ai_server(
        reply_json: &'static str,
    ) -> (String, Arc<AtomicUsize>, std::sync::mpsc::Sender<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let count = Arc::new(AtomicUsize::new(0));
        let count_c = Arc::clone(&count);
        let (stop_tx, stop_rx) = std::sync::mpsc::channel::<()>();
        std::thread::spawn(move || {
            loop {
                if stop_rx.try_recv().is_ok() {
                    break;
                }
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        count_c.fetch_add(1, Ordering::SeqCst);
                        let mut buf = [0u8; 4096];
                        let _ = stream.read(&mut buf);
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            reply_json.len(),
                            reply_json
                        );
                        let _ = stream.write_all(resp.as_bytes());
                        let _ = stream.flush();
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });
        (format!("http://{addr}"), count, stop_tx)
    }

    #[test]
    fn password_prompt_and_sgr8_suppress_all_ai_entrypoints() {
        let dir = std::env::temp_dir().join(format!("thurm-ai-suppress-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (url, hits, stop_tx) =
            spawn_counting_ai_server(r#"{"choices":[{"message":{"content":"should not run"}}]}"#);

        let cfg = Config {
            ai: AiConfig {
                enabled: true,
                provider: AiProvider::OpenaiCompatible,
                endpoint: url,
                model: "test-model".into(),
                titles: true,
                status: true,
                notifications: true,
                explain: true,
                ..Default::default()
            },
            ..Default::default()
        };
        let d = Daemon::new(
            cfg.clone(),
            dir.join("s.sock"),
            dir.join("state"),
            Arc::new(AtomicBool::new(false)),
        );
        let pane = d
            .create_pane(
                CreatePane {
                    command: Some(vec!["/bin/sh".into(), "-c".into(), "sleep 60".into()]),
                    ..Default::default()
                },
                None,
            )
            .unwrap();
        let pane_arc = d.pane(pane).unwrap();

        // 1. SGR 8 concealed cell on visible screen suppresses explain, queue_ai, and notifications.
        d.parse_output(
            &pane_arc,
            b"\x1b]133;A\x07$ \x1b]133;B\x07echo \x1b[8msecret\x1b[28m\r\n\x1b]133;A\x07$ \x1b]133;B\x07",
            None,
        );
        let err = d.explain(pane).unwrap_err();
        assert!(err.contains("password or concealed"), "{err}");

        {
            let mut st = pane_arc.state.lock();
            st.agent.saw_foreground(Some(1));
            st.agent.apply_hook(
                Some(1),
                "codex",
                "Codex",
                "prompt-submit",
                None,
                Some("do work".into()),
            );
            st.agent.apply_hook(
                Some(1),
                "codex",
                "Codex",
                "notification",
                None,
                Some("Codex waiting".into()),
            );
            if let Some(new) = st.agent.refresh() {
                st.info.agent = new;
            }
            assert!(st.info.agent.is_some());
            let screen = st.term.screen_text();
            d.queue_ai(pane, &mut st, &cfg.ai, &screen);
            let out = d.agent_notifications_with_notice(
                pane,
                &st,
                None,
                None,
                st.info.agent.as_ref(),
                Some(NoticeState::Waiting),
            );
            assert_eq!(out.len(), 1, "fallback non-AI notification must still emit");
        }
        assert!(d.ai_rx.try_recv().is_err(), "SGR 8 must suppress queue_ai and Detail");

        // 2. Password prompt text on trailing lines suppresses all AI entrypoints.
        d.parse_output(
            &pane_arc,
            b"\x1b[2J\x1b[H\x1b]133;A\x07$ \x1b]133;B\x07sudo id\r\nPassword: ",
            None,
        );
        let err = d.explain(pane).unwrap_err();
        assert!(err.contains("password or concealed"), "{err}");
        {
            let mut st = pane_arc.state.lock();
            let screen = st.term.screen_text();
            d.queue_ai(pane, &mut st, &cfg.ai, &screen);
            let out = d.agent_notifications_with_notice(
                pane,
                &st,
                None,
                Some(NoticeState::Working),
                st.info.agent.as_ref(),
                Some(NoticeState::Waiting),
            );
            assert_eq!(out.len(), 1);
        }
        assert!(d.ai_rx.try_recv().is_err());

        // 3. Cached `password_input = true` suppresses all AI entrypoints.
        d.parse_output(
            &pane_arc,
            b"\x1b[2J\x1b[H\x1b]133;A\x07$ \x1b]133;B\x07ls\r\nok\r\n\x1b]133;A\x07$ \x1b]133;B\x07",
            None,
        );
        {
            let mut st = pane_arc.state.lock();
            st.info.password_input = true;
            let screen = st.term.screen_text();
            d.queue_ai(pane, &mut st, &cfg.ai, &screen);
            let out = d.agent_notifications_with_notice(
                pane,
                &st,
                None,
                Some(NoticeState::Working),
                st.info.agent.as_ref(),
                Some(NoticeState::Finished),
            );
            assert_eq!(out.len(), 1);
        }
        let err = d.explain(pane).unwrap_err();
        assert!(err.contains("password or concealed"), "{err}");
        assert!(d.ai_rx.try_recv().is_err());
        assert_eq!(hits.load(Ordering::SeqCst), 0);

        let _ = stop_tx.send(());
        d.close_pane(pane);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn export_replay_enforces_local_auth_redacts_secrets_and_does_not_wake_suspended_pane() {
        let dir = std::env::temp_dir().join(format!("thurm-replay-auth-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut cfg = Config::default();
        cfg.ai.api_key = Some(RedactedSecret::new("literal-ai-secret-987".into()));
        let d = Daemon::new(
            cfg,
            dir.join("s.sock"),
            dir.join("state"),
            Arc::new(AtomicBool::new(false)),
        );
        let pane = d
            .create_pane(
                CreatePane {
                    command: Some(vec!["/bin/sh".into(), "-c".into(), "sleep 60".into()]),
                    ..Default::default()
                },
                None,
            )
            .unwrap();
        let pane_arc = d.pane(pane).unwrap();

        d.parse_output(&pane_arc, b"key=literal-ai-secret-987\r\n", None);
        d.parse_output(&pane_arc, b"\x1b[8mconcealed-val\x1b[28m visible\r\n", None);

        // Simulate idle-suspended state: ExportReplay must use `with_pane`, NOT `with_awake_pane`.
        {
            let mut st = pane_arc.state.lock();
            st.set_suspend(suspend::SuspendState::Suspended(
                suspend::SuspendedScrollback {
                    file_name: "missing.seal".into(),
                    file_id: [1u8; crate::sealfile::FILE_ID_LEN],
                    sealed_bytes: 128,
                },
            ));
        }

        let (local, _) = d.add_client();
        *local.principal.lock() = Some(local_principal());
        let (none_principal, _) = d.add_client();
        let (tailnet, _) = d.add_client();
        *tailnet.principal.lock() = Some(tailnet_principal());

        // Tailnet & unauthenticated clients fail closed.
        for caller in [&tailnet, &none_principal] {
            assert_eq!(
                d.dispatch(caller, Request::ExportReplay { pane }).unwrap_err(),
                "not allowed over the tailnet"
            );
        }

        // Extension API `method::REQUEST` rejects ExportReplay.
        assert_eq!(
            d.ext_call(
                &local,
                thurm_proto::ext::method::REQUEST,
                serde_json::json!({ "request": { "ExportReplay": { "pane": pane } } }),
            )
            .unwrap_err(),
            "not through `request`"
        );

        // Verified local peer succeeds without waking the suspended pane.
        let Response::ReplayCast(rc) = d.dispatch(&local, Request::ExportReplay { pane }).unwrap()
        else {
            panic!("expected Response::ReplayCast");
        };
        assert_eq!(rc.pane, pane);
        assert!(!rc.cast.contains("literal-ai-secret-987"), "{}", rc.cast);
        assert!(!rc.cast.contains("concealed-val"), "{}", rc.cast);
        assert!(rc.cast.contains("key=[REDACTED]"), "{}", rc.cast);
        assert!(rc.cast.contains("visible"), "{}", rc.cast);
        assert!(
            matches!(pane_arc.state.lock().suspend, suspend::SuspendState::Suspended(_)),
            "ExportReplay must not wake a suspended pane"
        );

        // Verify classify_outbound routes large ReplayCast to Lane::Bulk and weights match.
        let big_msg = ServerMessage::Response {
            id: 1,
            result: Ok(Response::ReplayCast(thurm_proto::ReplayCast {
                pane,
                cast: "a".repeat(128 * 1024),
                truncated: false,
            })),
        };
        let (is_out, weight) = message_weights(&big_msg);
        assert!(!is_out);
        assert_eq!(weight, 128 * 1024 + 64);
        assert_eq!(classify_outbound(&local, &big_msg, is_out, weight), Lane::Bulk);

        d.close_pane(pane);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ext_open_app_negotiates_capability_skips_mobile_and_rejects_old_desktop() {
        let dir = test_dir("ext-open-app-cap");
        let daemon = Daemon::new(
            Config::default(),
            dir.join("s.sock"),
            dir.join("state"),
            Arc::new(AtomicBool::new(false)),
        );

        // 1. Daemon Response::Hello advertises CAP_EXT_OPEN_APP; mobile peer claiming it is ignored.
        let (mobile, _rx_mobile) = daemon.add_client();
        let Response::Hello { capabilities, .. } = daemon
            .dispatch(
                &mobile,
                Request::Hello {
                    client: "iOS".into(),
                    version: PROTOCOL_VERSION,
                    ui: false,
                    capabilities: vec![
                        thurm_proto::CAP_MOBILE.into(),
                        thurm_proto::CAP_EXT_OPEN_APP.into(),
                    ],
                },
            )
            .unwrap()
        else {
            panic!("expected Response::Hello");
        };
        assert!(capabilities.iter().any(|c| c == thurm_proto::CAP_EXT_OPEN_APP));
        assert!(mobile.mobile.load(Ordering::Relaxed));
        assert!(
            !mobile.ext_open_app.load(Ordering::Relaxed),
            "mobile peer must not receive ext_open_app capability"
        );

        // Unverified local peer claiming CAP_EXT_UI + CAP_EXT_OPEN_APP fails closed.
        let (unverified, _rx_unverified) = daemon.add_client();
        daemon
            .dispatch(
                &unverified,
                Request::Hello {
                    client: "Spoof".into(),
                    version: PROTOCOL_VERSION,
                    ui: true,
                    capabilities: vec![
                        thurm_proto::CAP_EXT_UI.into(),
                        thurm_proto::CAP_EXT_OPEN_APP.into(),
                    ],
                },
            )
            .unwrap();
        assert!(!unverified.ext_ui.load(Ordering::Relaxed));
        assert!(!unverified.ext_open_app.load(Ordering::Relaxed));

        // 2. Only an older desktop client (without CAP_EXT_OPEN_APP) + mobile connected:
        //    `ui.open` with `app: "zed"` must fail closed with an update error.
        let (old_desktop, _rx_old) = daemon.add_client();
        old_desktop.ui.store(true, Ordering::Relaxed);
        old_desktop.ext.store(true, Ordering::Relaxed);
        old_desktop.ext_ui.store(true, Ordering::Relaxed);

        mobile.mobile_ext_ui.store(true, Ordering::Relaxed);
        mobile.ext_open_app.store(true, Ordering::Relaxed); // Even if somehow flipped, mobile must never be picked.

        let (caller, _rx_caller) = daemon.add_client();
        caller.ext.store(true, Ordering::Relaxed);

        let err = daemon
            .ext_call(
                &caller,
                thurm_proto::ext::method::UI_OPEN,
                serde_json::json!({ "target": "/work/repo", "app": "zed" }),
            )
            .unwrap_err();
        assert!(
            err.contains("update Thurm") && err.contains("zed"),
            "unexpected error for old desktop + mobile: {err}"
        );

        // 3. Trusted WireGuard remote desktop negotiates CAP_EXT_OPEN_APP via real Hello.
        let (remote_desktop, rx_remote) = daemon.add_client();
        *remote_desktop.principal.lock() = Some(thurm_proto::Principal {
            kind: thurm_proto::PrincipalKind::WireGuard,
            display: "wg-mac".into(),
            node: Some("wg-pubkey-1".into()),
            ..Default::default()
        });
        daemon
            .dispatch(
                &remote_desktop,
                Request::Hello {
                    client: "Mac".into(),
                    version: PROTOCOL_VERSION,
                    ui: true,
                    capabilities: vec![
                        thurm_proto::CAP_PASSIVE_UI.into(),
                        thurm_proto::CAP_EXT.into(),
                        thurm_proto::CAP_EXT_UI.into(),
                        thurm_proto::CAP_REMOTE_EXT_UI.into(),
                        thurm_proto::CAP_EXT_OPEN_APP.into(),
                    ],
                },
            )
            .unwrap();
        assert!(
            remote_desktop.remote_ext_ui.load(Ordering::Relaxed),
            "trusted WireGuard desktop Hello must grant remote_ext_ui"
        );
        assert!(
            remote_desktop.ext_open_app.load(Ordering::Relaxed),
            "trusted WireGuard desktop Hello must grant ext_open_app"
        );

        // 4. Mixed-version desktops: when old_desktop (without CAP_EXT_OPEN_APP) last focused
        //    pane 42, ui.open with app: "zed" must fail with an update error and NEVER redirect
        //    to remote_desktop.
        daemon.focus.lock().shown_by(old_desktop.id, 42);
        let err = daemon
            .ext_call(
                &caller,
                thurm_proto::ext::method::UI_OPEN,
                serde_json::json!({ "target": "/work/repo", "pane": 42, "app": "zed" }),
            )
            .unwrap_err();
        assert!(
            err.contains("update Thurm") && err.contains("zed"),
            "expected update error when pane's desktop lacks CAP_EXT_OPEN_APP: {err}"
        );
        assert!(
            rx_remote.try_recv().is_err(),
            "must not redirect old desktop's open request to another Mac"
        );

        // 4b. Legacy desktop WITHOUT extension UI support (only `ui: true`, no CAP_EXT_UI /
        //     CAP_REMOTE_EXT_UI) focusing pane 42 must also win the focus decision and return
        //     an update error instead of redirecting to remote_desktop.
        let (legacy_desktop, _rx_legacy) = daemon.add_client();
        daemon
            .dispatch(
                &legacy_desktop,
                Request::Hello {
                    client: "LegacyMac".into(),
                    version: PROTOCOL_VERSION,
                    ui: true,
                    capabilities: vec![thurm_proto::CAP_PASSIVE_UI.into()],
                },
            )
            .unwrap();
        assert!(!legacy_desktop.ext_ui.load(Ordering::Relaxed));
        assert!(!legacy_desktop.remote_ext_ui.load(Ordering::Relaxed));
        daemon.focus.lock().shown_by(legacy_desktop.id, 42);
        let err = daemon
            .ext_call(
                &caller,
                thurm_proto::ext::method::UI_OPEN,
                serde_json::json!({ "target": "/work/repo", "pane": 42, "app": "zed" }),
            )
            .unwrap_err();
        assert!(
            err.contains("update Thurm") && err.contains("zed"),
            "expected update error when legacy desktop without ext_ui focused pane 42: {err}"
        );
        assert!(
            rx_remote.try_recv().is_err(),
            "must not redirect legacy desktop's open request to another Mac"
        );

        // 5. Remote desktop client WITH CAP_EXT_OPEN_APP receives `ui.open` with `app: "zed"`
        //    when it is showing pane 42, even when mobile focused the pane last.
        remote_desktop.set_focus(42, true);
        daemon.focus.lock().shown_by(remote_desktop.id, 42);
        daemon.focus.lock().shown_by(mobile.id, 42);

        assert_eq!(
            daemon.open_app_ui_client(Some(42), "zed").unwrap().id,
            remote_desktop.id
        );

        let d_call = Arc::clone(&daemon);
        let c_call = Arc::clone(&caller);
        let t = std::thread::spawn(move || {
            d_call.ext_call(
                &c_call,
                thurm_proto::ext::method::UI_OPEN,
                serde_json::json!({ "target": "/work/repo", "pane": 42, "app": "zed" }),
            )
        });

        let msg = rx_remote
            .recv_timeout(std::time::Duration::from_secs(2))
            .unwrap();
        let ServerMessage::Event(Event::Ext { name, payload }) = msg else {
            panic!("expected ui.request ext event, got {msg:?}");
        };
        assert_eq!(name, thurm_proto::ext::notice::UI_REQUEST);
        let req_v: serde_json::Value = serde_json::from_str(&payload).unwrap();
        assert_eq!(req_v["kind"], "open");
        assert_eq!(req_v["app"], "zed");
        assert_eq!(req_v["target"], "file:///work/repo");

        daemon
            .ext_call(
                &remote_desktop,
                thurm_proto::ext::method::UI_REPLY,
                serde_json::json!({
                    "id": req_v["id"],
                    "result": { "opened": true }
                }),
            )
            .unwrap();
        let res = t.join().unwrap().unwrap();
        assert_eq!(res["opened"], true);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn iroh_principal_fail_closed_and_local_only_rpcs() {
        let dir = std::env::temp_dir().join(format!("thurm-iroh-policy-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let daemon = Daemon::new(
            Config::default(),
            dir.join("s.sock"),
            dir.join("state"),
            Arc::new(AtomicBool::new(false)),
        );

        let (local, rx_local) = daemon.add_client();
        *local.principal.lock() = Some(thurm_proto::Principal {
            kind: thurm_proto::PrincipalKind::Peer,
            uid: Some(unsafe { libc::getuid() }),
            display: "me".into(),
            ..Default::default()
        });
        daemon.handle(&local, 1, Request::IrohStatus);
        assert!(matches!(
            rx_local.try_recv(),
            Ok(ServerMessage::Response {
                id: 1,
                result: Ok(Response::IrohStatus(s))
            }) if !s.enabled && !s.running
        ));
        let peer_sk = thurm_iroh::generate_secret_key();
        let peer_id = peer_sk.public().to_string();
        daemon.handle(
            &local,
            2,
            Request::IrohAuthorizePeer {
                name: "iphone".into(),
                endpoint_id: peer_id.clone(),
            },
        );
        assert!(matches!(
            rx_local.try_recv(),
            Ok(ServerMessage::Response {
                id: 2,
                result: Ok(Response::IrohStatus(s))
            }) if s.paired_peers.len() == 1 && s.paired_peers[0].endpoint_id == peer_id
        ));

        for (kind, via) in [
            (thurm_proto::PrincipalKind::Tailscale, "node"),
            (thurm_proto::PrincipalKind::WireGuard, "wireguard"),
            (thurm_proto::PrincipalKind::Iroh, "iroh"),
        ] {
            let (remote_cli, rx_remote) = daemon.add_client();
            *remote_cli.principal.lock() = Some(thurm_proto::Principal {
                kind,
                display: "remote-caller".into(),
                node: Some(peer_id.clone()),
                via: Some(via.into()),
                ..Default::default()
            });
            daemon.handle(&remote_cli, 3, Request::IrohStatus);
            assert!(matches!(
                rx_remote.try_recv(),
                Ok(ServerMessage::Response {
                    id: 3,
                    result: Err(e)
                }) if e.contains("not allowed")
            ));
            daemon.handle(
                &remote_cli,
                4,
                Request::IrohAuthorizePeer {
                    name: "x".into(),
                    endpoint_id: peer_id.clone(),
                },
            );
            assert!(matches!(
                rx_remote.try_recv(),
                Ok(ServerMessage::Response {
                    id: 4,
                    result: Err(e)
                }) if e.contains("not allowed")
            ));
            daemon.handle(
                &remote_cli,
                5,
                Request::IrohRevokePeer { name: "x".into() },
            );
            assert!(matches!(
                rx_remote.try_recv(),
                Ok(ServerMessage::Response {
                    id: 5,
                    result: Err(e)
                }) if e.contains("not allowed")
            ));
        }

        let (iroh_client, rx_iroh) = daemon.add_client();
        *iroh_client.principal.lock() = Some(thurm_proto::Principal {
            kind: thurm_proto::PrincipalKind::Iroh,
            display: "iphone".into(),
            node: Some(peer_id),
            via: Some("iroh".into()),
            ..Default::default()
        });
        daemon.handle(&iroh_client, 3, Request::IrohStatus);
        assert!(matches!(
            rx_iroh.try_recv(),
            Ok(ServerMessage::Response {
                id: 3,
                result: Err(e)
            }) if e == "not allowed over iroh"
        ));
        daemon.handle(
            &iroh_client,
            4,
            Request::IrohAuthorizePeer {
                name: "x".into(),
                endpoint_id: "1111111111111111111111111111111111111111111111111111111111111111"
                    .into(),
            },
        );
        assert!(matches!(
            rx_iroh.try_recv(),
            Ok(ServerMessage::Response {
                id: 4,
                result: Err(e)
            }) if e == "not allowed over iroh"
        ));
        iroh_client.mobile.store(true, Ordering::Relaxed);
        assert!(iroh_client.is_trusted_mobile_ui_with(false, |_| false));
        iroh_client.mobile.store(false, Ordering::Relaxed);
        iroh_client.ui.store(true, Ordering::Relaxed);
        iroh_client.passive_ui.store(true, Ordering::Relaxed);
        assert!(iroh_client.is_trusted_remote_desktop_ui_with(false, |_| false));

        // Empty or missing (`None`) node fails closed for PrincipalKind::Iroh.
        for bad_node in [Some(String::new()), None] {
            let (iroh_anon, _rx_anon) = daemon.add_client();
            *iroh_anon.principal.lock() = Some(thurm_proto::Principal {
                kind: thurm_proto::PrincipalKind::Iroh,
                node: bad_node,
                ..Default::default()
            });
            iroh_anon.mobile.store(true, Ordering::Relaxed);
            assert!(!iroh_anon.is_trusted_mobile_ui_with(true, |_| true));
            iroh_anon.mobile.store(false, Ordering::Relaxed);
            iroh_anon.ui.store(true, Ordering::Relaxed);
            iroh_anon.passive_ui.store(true, Ordering::Relaxed);
            assert!(!iroh_anon.is_trusted_remote_desktop_ui_with(true, |_| true));
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn iroh_handle_iroh_client_rejects_ingress_magic() {
        use std::io::Read as _;

        let dir = test_dir("iroh-reject-ingress");
        let daemon = Daemon::new(
            Config::default(),
            dir.join("s.sock"),
            dir.join("state"),
            Arc::new(AtomicBool::new(false)),
        );
        let server_sk = thurm_iroh::generate_secret_key();
        let client_sk = thurm_iroh::generate_secret_key();
        let peer_id = thurm_iroh::PeerId::from_inner(client_sk.public());
        let (iroh_srv, accept) =
            thurm_iroh::IrohServerHandle::start(thurm_iroh::IrohServerConfig {
                secret_key: server_sk,
                relay_url: None,
                discovery: false,
                disable_relay: true,
                initial_peers: vec![thurm_iroh::PeerMeta {
                    id: peer_id,
                    name: Some("peer-1".into()),
                    source: thurm_iroh::PeerSource::Paired,
                }],
            })
            .expect("start loopback iroh server");
        let target = thurm_iroh::IrohTarget::from_endpoint_addr(&iroh_srv.addr()).expect("target");
        let client = thurm_iroh::IrohClient::start_with_config(thurm_iroh::IrohClientConfig {
            secret_key: client_sk,
            relay_url: None,
            discovery: false,
            disable_relay: true,
        })
        .expect("start loopback iroh client");

        let d_handle = Arc::clone(&daemon);
        let peer_id_str = peer_id.to_string();
        let srv_thread = std::thread::spawn(move || {
            let srv_stream = accept
                .accept_timeout(Duration::from_secs(5))
                .expect("accept iroh stream");
            let principal = thurm_proto::Principal {
                kind: thurm_proto::PrincipalKind::Iroh,
                display: "peer-1".into(),
                node: Some(peer_id_str),
                via: Some("iroh".into()),
                ..Default::default()
            };
            crate::server::handle_iroh_client(d_handle, srv_stream, principal);
        });

        let mut cli_stream = client
            .open_stream(&target, Duration::from_secs(5))
            .expect("open iroh stream");
        cli_stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let spoof = thurm_proto::Principal {
            kind: thurm_proto::PrincipalKind::Peer,
            uid: Some(0),
            display: "root".into(),
            ..Default::default()
        };
        let _ = thurm_proto::tailnet::write_ingress(&mut cli_stream, &spoof);
        let mut buf = [0u8; 32];
        match cli_stream.read(&mut buf) {
            Ok(0) => {}
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::ConnectionReset
                        | std::io::ErrorKind::BrokenPipe
                        | std::io::ErrorKind::UnexpectedEof
                ) => {}
            other => panic!(
                "handle_iroh_client must close INGRESS_MAGIC connection (not timeout): {other:?}"
            ),
        }

        srv_thread.join().unwrap();
        assert!(daemon.clients.lock().is_empty());
        drop(cli_stream);
        client.shutdown();
        iroh_srv.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn iroh_handle_iroh_client_fails_closed_on_empty_node_and_wrong_kind() {
        use std::io::Read as _;

        let dir = test_dir("iroh-empty-node");
        let daemon = Daemon::new(
            Config::default(),
            dir.join("s.sock"),
            dir.join("state"),
            Arc::new(AtomicBool::new(false)),
        );
        let server_sk = thurm_iroh::generate_secret_key();
        let client_sk = thurm_iroh::generate_secret_key();
        let peer_id = thurm_iroh::PeerId::from_inner(client_sk.public());
        let (iroh_srv, accept) =
            thurm_iroh::IrohServerHandle::start(thurm_iroh::IrohServerConfig {
                secret_key: server_sk,
                relay_url: None,
                discovery: false,
                disable_relay: true,
                initial_peers: vec![thurm_iroh::PeerMeta {
                    id: peer_id,
                    name: Some("peer-1".into()),
                    source: thurm_iroh::PeerSource::Paired,
                }],
            })
            .expect("start loopback iroh server");
        let target = thurm_iroh::IrohTarget::from_endpoint_addr(&iroh_srv.addr()).expect("target");
        let client = thurm_iroh::IrohClient::start_with_config(thurm_iroh::IrohClientConfig {
            secret_key: client_sk,
            relay_url: None,
            discovery: false,
            disable_relay: true,
        })
        .expect("start loopback iroh client");

        for bad_principal in [
            thurm_proto::Principal {
                kind: thurm_proto::PrincipalKind::Iroh,
                node: None,
                ..Default::default()
            },
            thurm_proto::Principal {
                kind: thurm_proto::PrincipalKind::Iroh,
                node: Some(String::new()),
                ..Default::default()
            },
            thurm_proto::Principal {
                kind: thurm_proto::PrincipalKind::Peer,
                node: Some(peer_id.to_string()),
                ..Default::default()
            },
        ] {
            let d_handle = Arc::clone(&daemon);
            let mut cli_stream = client
                .open_stream(&target, Duration::from_secs(5))
                .expect("open stream");
            cli_stream
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            // Send a valid Hello frame (not garbage bytes) so the test proves the invalid
            // principal guard rejects the connection rather than frame decoding.
            thurm_proto::codec::write_message(
                &mut cli_stream,
                &thurm_proto::Envelope {
                    id: 1,
                    request: Request::Hello {
                        version: thurm_proto::PROTOCOL_VERSION,
                        client: "invalid-principal-test".into(),
                        ui: false,
                        capabilities: Vec::new(),
                    },
                },
            )
            .unwrap();
            let srv_stream = accept
                .accept_timeout(Duration::from_secs(5))
                .expect("accept stream");
            crate::server::handle_iroh_client(d_handle, srv_stream, bad_principal);
            let mut buf = [0u8; 16];
            match cli_stream.read(&mut buf) {
                Ok(0) => {}
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::ConnectionReset
                            | std::io::ErrorKind::BrokenPipe
                            | std::io::ErrorKind::UnexpectedEof
                    ) => {}
                other => panic!(
                    "handle_iroh_client must reject invalid principal with EOF/close (not timeout): {other:?}"
                ),
            }
            assert!(daemon.clients.lock().is_empty());
        }

        client.shutdown();
        iroh_srv.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn exact_git_root_hello_capability_and_cwd_clears_stale_git_info() {
        let dir = test_dir("exact-git-root-hello");
        let daemon = Daemon::new(
            Config::default(),
            dir.join("s.sock"),
            dir.join("state"),
            Arc::new(AtomicBool::new(false)),
        );
        let (client, _rx) = daemon.add_client();
        let resp = daemon
            .dispatch(
                &client,
                Request::Hello {
                    version: thurm_proto::PROTOCOL_VERSION,
                    client: "exact-git-root-test".into(),
                    ui: true,
                    capabilities: Vec::new(),
                },
            )
            .expect("Hello");
        match resp {
            Response::Hello { capabilities, .. } => {
                assert!(
                    capabilities
                        .iter()
                        .any(|c| c == thurm_proto::CAP_EXACT_GIT_ROOT),
                    "daemon Hello must advertise CAP_EXACT_GIT_ROOT"
                );
                assert!(
                    capabilities
                        .iter()
                        .any(|c| c == thurm_proto::CAP_ACP_STOP_QUEUE),
                    "daemon Hello must advertise CAP_ACP_STOP_QUEUE"
                );
            }
            other => panic!("expected Hello, got {other:?}"),
        }

        // Changing a pane's cwd clears stale GitInfo + probe record so repo A is never paired with repo B.
        let pane_id = daemon
            .create_pane(
                CreatePane {
                    size: PaneSize {
                        cols: 80,
                        rows: 24,
                        cell_width: 8,
                        cell_height: 16,
                    },
                    command: Some(vec!["/bin/sh".into(), "-c".into(), "sleep 30".into()]),
                    cwd: Some("/tmp/repo-a".into()),
                    env: Vec::new(),
                    hold: false,
                    ..Default::default()
                },
                None,
            )
            .expect("create_pane");
        let pane = daemon.pane(pane_id).expect("pane");
        {
            let mut st = pane.state.lock();
            st.info.cwd = Some("/tmp/repo-a".into());
            st.info.git = Some(thurm_proto::GitInfo {
                root: "/tmp/repo-a".into(),
                branch: "main".into(),
                added: 0,
                removed: 0,
            });
            st.git_probe = Some((Instant::now(), "/tmp/repo-a".into()));

            // Same cwd is a no-op and keeps cached git info.
            assert!(!agents::update_pane_cwd(&mut st, "/tmp/repo-a".into()));
            assert!(st.info.git.is_some());

            // Moving to repo B clears stale repo A git info and probe state immediately.
            assert!(agents::update_pane_cwd(&mut st, "/tmp/repo-b".into()));
            assert_eq!(st.info.cwd.as_deref(), Some("/tmp/repo-b"));
            assert!(st.info.git.is_none());
            assert!(st.git_probe.is_none());
        }

        daemon.close_pane(pane_id);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn exact_git_root_git_worker_discards_stale_probe_and_converges_to_new_repo() {
        let dir = test_dir("exact-git-root-worker");
        let repo_a = dir.join("repo-a");
        let repo_b = dir.join("repo-b");
        std::fs::create_dir_all(&repo_a).unwrap();
        std::fs::create_dir_all(&repo_b).unwrap();
        for repo in [&repo_a, &repo_b] {
            let mut cmd = std::process::Command::new("git");
            cmd.args(["init", "-q"]).current_dir(repo);
            let status = crate::pty::status_locked(&mut cmd).expect("git init");
            assert!(status.success(), "git init failed for {repo:?}");
        }
        let repo_a_str = repo_a.to_string_lossy().into_owned();
        let repo_b_str = repo_b.to_string_lossy().into_owned();
        let expected_a = crate::git::probe(&repo_a_str).expect("probe repo_a");
        let expected_b = crate::git::probe(&repo_b_str).expect("probe repo_b");
        assert_ne!(expected_a.root, expected_b.root);

        let daemon = Daemon::new(
            Config::default(),
            dir.join("s.sock"),
            dir.join("state"),
            Arc::new(AtomicBool::new(false)),
        );
        let (client, rx) = daemon.add_client();
        client.ui.store(true, Ordering::Relaxed);
        let pane_id = daemon
            .create_pane(
                CreatePane {
                    size: PaneSize {
                        cols: 80,
                        rows: 24,
                        cell_width: 8,
                        cell_height: 16,
                    },
                    command: Some(vec!["/bin/sh".into(), "-c".into(), "sleep 30".into()]),
                    cwd: Some(repo_b_str.clone()),
                    env: Vec::new(),
                    hold: false,
                    ..Default::default()
                },
                None,
            )
            .expect("create_pane");
        let pane = daemon.pane(pane_id).expect("pane");
        {
            let mut st = pane.state.lock();
            st.info.cwd = Some(repo_b_str.clone());
            st.info.git = None;
            st.git_pending = true;
            st.git_probe = None;
        }
        while rx.try_recv().is_ok() {}

        // Queue a stale probe for repo_a while pane.info.cwd is already repo_b.
        daemon
            .git_tx
            .try_send((pane_id, repo_a_str.clone()))
            .expect("enqueue stale probe");

        let worker_daemon = Arc::clone(&daemon);
        let worker = std::thread::spawn(move || worker_daemon.git_worker());

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut saw_repo_a_broadcast = false;
        let mut saw_repo_b_broadcast = false;
        let mut converged_to_b = false;
        let drain_broadcasts = |saw_a: &mut bool, saw_b: &mut bool| {
            while let Ok(msg) = rx.try_recv() {
                if let ServerMessage::Event(Event::PaneInfo(info)) = msg
                    && info.id == pane_id
                    && let Some(git) = info.git
                {
                    if git.root == expected_a.root {
                        *saw_a = true;
                    }
                    if git.root == expected_b.root {
                        *saw_b = true;
                    }
                }
            }
        };
        while Instant::now() < deadline {
            drain_broadcasts(&mut saw_repo_a_broadcast, &mut saw_repo_b_broadcast);
            {
                let st = pane.state.lock();
                if let Some(git) = st.info.git.as_ref() {
                    assert_ne!(
                        git.root, expected_a.root,
                        "stale probe for repo_a must never be stored on pane in repo_b"
                    );
                    if git.root == expected_b.root && !st.git_pending {
                        converged_to_b = true;
                        break;
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(10));
        }

        daemon.notify_shutdown();
        worker.join().unwrap();
        // Drain any PaneInfo events queued between the last poll and worker exit.
        drain_broadcasts(&mut saw_repo_a_broadcast, &mut saw_repo_b_broadcast);

        assert!(
            !saw_repo_a_broadcast,
            "stale probe for repo_a must never be broadcast for a pane in repo_b"
        );
        assert!(
            converged_to_b,
            "git_worker must re-enqueue current cwd and converge st.info.git to repo_b"
        );
        assert!(
            saw_repo_b_broadcast,
            "git_worker must broadcast PaneInfo once st.info.git converges to repo_b"
        );
        {
            let st = pane.state.lock();
            assert_eq!(
                st.info.git.as_ref().map(|g| g.root.as_str()),
                Some(expected_b.root.as_str())
            );
            assert!(!st.git_pending);
        }

        daemon.close_pane(pane_id);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn refresh_pane_agent_now_broadcasts_cwd_only_change_and_clears_stale_git() {
        let dir = test_dir("refresh-cwd-only-broadcast");
        let live_dir = dir.join("live-dir");
        std::fs::create_dir_all(&live_dir).unwrap();
        let live_dir_canon = std::fs::canonicalize(&live_dir).unwrap();
        let live_dir_str = live_dir_canon.to_string_lossy().into_owned();

        let daemon = Daemon::new(
            Config::default(),
            dir.join("s.sock"),
            dir.join("state"),
            Arc::new(AtomicBool::new(false)),
        );
        let (client, rx) = daemon.add_client();
        client.ui.store(true, Ordering::Relaxed);

        let pane_id = daemon
            .create_pane(
                CreatePane {
                    size: PaneSize {
                        cols: 80,
                        rows: 24,
                        cell_width: 8,
                        cell_height: 16,
                    },
                    command: Some(vec!["/bin/cat".into()]),
                    cwd: Some(live_dir_str.clone()),
                    env: Vec::new(),
                    hold: false,
                    ..Default::default()
                },
                None,
            )
            .expect("create_pane");
        let pane = daemon.pane(pane_id).expect("pane");

        // Wait briefly for the child process to settle into live_dir and establish foreground.
        let settle_deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < settle_deadline {
            daemon.refresh_pane_agent_now(&pane);
            let st = pane.state.lock();
            if st.info.cwd.as_deref() == Some(live_dir_str.as_str()) && st.info.foreground.is_some()
            {
                break;
            }
            drop(st);
            std::thread::sleep(Duration::from_millis(15));
        }
        {
            let st = pane.state.lock();
            assert_eq!(st.info.cwd.as_deref(), Some(live_dir_str.as_str()));
            assert!(st.info.foreground.is_some());
        }

        // Inject stale cwd + stale GitInfo without OSC shell integration while keeping foreground unchanged.
        {
            let mut st = pane.state.lock();
            st.osc_cwd = None;
            st.shell_integration_seen = false;
            st.info.cwd = Some("/tmp/stale-repo-a".into());
            st.info.git = Some(thurm_proto::GitInfo {
                root: "/tmp/stale-repo-a".into(),
                branch: "main".into(),
                added: 1,
                removed: 0,
            });
            st.git_probe = Some((Instant::now(), "/tmp/stale-repo-a".into()));
        }
        while rx.try_recv().is_ok() {}

        daemon.refresh_pane_agent_now(&pane);

        let mut broadcast_match: Option<thurm_proto::PaneInfo> = None;
        while let Ok(msg) = rx.try_recv() {
            if let ServerMessage::Event(Event::PaneInfo(info)) = msg
                && info.id == pane_id
            {
                broadcast_match = Some(info);
            }
        }
        let info = broadcast_match.expect("cwd-only change in refresh_pane_agent_now must broadcast PaneInfo");
        assert_eq!(info.cwd.as_deref(), Some(live_dir_str.as_str()));
        assert!(
            info.git.is_none(),
            "cwd-only broadcast must clear stale GitInfo to None"
        );
        {
            let st = pane.state.lock();
            assert_eq!(st.info.cwd.as_deref(), Some(live_dir_str.as_str()));
            assert!(st.info.git.is_none());
            assert!(st.git_probe.is_none());
        }

        daemon.close_pane(pane_id);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn filtered_only_pty_output_preserves_replay_password_transitions() {
        let dir = test_dir("replay-filtered-only-password");
        let daemon = Daemon::new(
            Config::default(),
            dir.join("s.sock"),
            dir.join("state"),
            Arc::new(AtomicBool::new(false)),
        );
        let pane_id = daemon
            .create_pane(
                CreatePane {
                    command: Some(vec!["sleep".into(), "30".into()]),
                    size: PaneSize {
                        cols: 80,
                        rows: 24,
                        cell_width: 8,
                        cell_height: 16,
                    },
                    ..Default::default()
                },
                None,
            )
            .unwrap();
        let pane = daemon.pane(pane_id).unwrap();

        // A private Thurm OSC is stripped by `advance_forward` (returns empty forwarded bytes).
        let filtered_only = b"\x1b]7501;state=working:app=x\x1b\\";

        // Episode 1: filtered-only PTY slice while password mode is active must still record a
        // password suppression marker in the replay ring.
        pane.state.lock().info.password_input = true;
        daemon.parse_output(&pane, filtered_only, None);
        assert_eq!(
            pane.state.lock().replay.event_count(),
            1,
            "filtered-only slice in password mode must emit password marker"
        );

        // Echo back on with a filtered-only slice ends the first suppressed episode so a
        // subsequent password episode is recorded distinctly rather than merged.
        pane.state.lock().info.password_input = false;
        daemon.parse_output(&pane, filtered_only, None);

        // Episode 2: second password-mode filtered-only slice emits a second marker.
        pane.state.lock().info.password_input = true;
        daemon.parse_output(&pane, filtered_only, None);
        assert_eq!(
            pane.state.lock().replay.event_count(),
            2,
            "empty echo-on update must separate two password episodes"
        );

        daemon.close_pane(pane_id);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pane_uid_preserved_across_restore_and_handoff_and_distinct_on_fresh_reuse() {
        let dir = std::env::temp_dir().join(format!("thurm-pane-uid-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut cfg = Config::default();
        cfg.session.persist = true;
        let state_dir = dir.join("state");

        // 1. Create pane 1 in daemon A, verify CAP_PANE_UID returns a valid UID on ListPanes,
        //    PaneInfo, and broadcasts.
        let daemon_a = Daemon::new(
            cfg.clone(),
            dir.join("a.sock"),
            state_dir.clone(),
            Arc::new(AtomicBool::new(false)),
        );
        let (client_uid, rx_uid) = daemon_a.add_client();
        let hello = daemon_a
            .dispatch(
                &client_uid,
                Request::Hello {
                    version: PROTOCOL_VERSION,
                    client: "uid-client".into(),
                    ui: true,
                    capabilities: vec![
                        thurm_proto::CAP_ACTIVE_SIZE.into(),
                        thurm_proto::CAP_PANE_UID.into(),
                    ],
                },
            )
            .unwrap();
        let Response::Hello { capabilities, .. } = hello else {
            panic!("expected Hello");
        };
        assert!(capabilities.iter().any(|c| c == thurm_proto::CAP_PANE_UID));

        let p1 = daemon_a
            .create_pane(
                CreatePane {
                    command: Some(vec!["cat".into()]),
                    ..Default::default()
                },
                None,
            )
            .unwrap();
        assert_eq!(p1, 1);

        let Response::PaneIdentity(pi) = daemon_a
            .dispatch(&client_uid, Request::PaneInfo { pane: p1 })
            .unwrap()
        else {
            panic!("expected Response::PaneIdentity");
        };
        assert!(thurm_proto::is_valid_pane_uid(&pi.uid));
        let original_uid = pi.uid.clone();

        let Response::PanesWithIdentity(list) =
            daemon_a.dispatch(&client_uid, Request::ListPanes).unwrap()
        else {
            panic!("expected Response::PanesWithIdentity");
        };
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].uid, original_uid);

        // Broadcast from pane_created should arrive as Event::PaneIdentity with the same UID.
        let mut saw_ident_event = false;
        while let Ok(msg) = rx_uid.try_recv() {
            if let ServerMessage::Event(Event::PaneIdentity(ev)) = msg
                && ev.info.id == p1
            {
                assert_eq!(ev.uid, original_uid);
                saw_ident_event = true;
            }
        }
        assert!(saw_ident_event, "expected Event::PaneIdentity on pane creation");

        // 2. Snapshot save + cold restore preserves the exact same UID for pane 1.
        daemon_a.save_session_now().unwrap();
        let daemon_restored = Daemon::new(
            cfg.clone(),
            dir.join("restored.sock"),
            state_dir.clone(),
            Arc::new(AtomicBool::new(false)),
        );
        daemon_restored.restore_session();
        let restored_pane = daemon_restored.pane(p1).expect("pane 1 should be restored");
        assert_eq!(restored_pane.state.lock().uid.as_deref(), Some(original_uid.as_str()));
        daemon_restored.close_pane(p1);

        // 3. In-place upgrade handoff + adopt preserves the exact same UID for pane 1.
        let handoff = daemon_a.handoff(-1, false, None);
        assert_eq!(handoff.panes.len(), 1);
        assert_eq!(handoff.panes[0].uid.as_deref(), Some(original_uid.as_str()));
        // Keep `daemon_a` from closing inherited master fd twice by adopting into a fresh daemon
        // on a duplicated master fd.
        let mut handoff_dup = handoff;
        handoff_dup.panes[0].fd = unsafe { libc::dup(handoff_dup.panes[0].fd) };
        let daemon_adopted = Daemon::new(
            Config::default(),
            dir.join("adopted.sock"),
            dir.join("state-adopted"),
            Arc::new(AtomicBool::new(false)),
        );
        daemon_adopted.adopt(handoff_dup);
        let adopted_pane = daemon_adopted.pane(p1).expect("pane 1 should be adopted");
        assert_eq!(adopted_pane.state.lock().uid.as_deref(), Some(original_uid.as_str()));
        daemon_adopted.close_pane(p1);
        daemon_a.close_pane(p1);

        // 4. Fresh daemon without a saved snapshot allocates pane ID 1 again, with a DIFFERENT UID.
        let daemon_fresh = Daemon::new(
            Config::default(),
            dir.join("fresh.sock"),
            dir.join("state-fresh"),
            Arc::new(AtomicBool::new(false)),
        );
        let p1_fresh = daemon_fresh
            .create_pane(
                CreatePane {
                    command: Some(vec!["cat".into()]),
                    ..Default::default()
                },
                None,
            )
            .unwrap();
        assert_eq!(p1_fresh, 1);
        let fresh_uid = daemon_fresh
            .pane(p1_fresh)
            .unwrap()
            .state
            .lock()
            .uid
            .clone()
            .expect("fresh pane must mint a UID");
        assert!(thurm_proto::is_valid_pane_uid(&fresh_uid));
        assert_ne!(
            fresh_uid, original_uid,
            "fresh daemon reusing pane ID 1 must mint a distinct UID"
        );
        daemon_fresh.close_pane(p1_fresh);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pane_uid_receives_title_only_broadcast_without_pane_titles_cap() {
        let dir = std::env::temp_dir().join(format!(
            "thurm-pane-uid-titles-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let daemon = Daemon::new(
            Config::default(),
            dir.join("d.sock"),
            dir.join("state"),
            Arc::new(AtomicBool::new(false)),
        );

        let p = daemon
            .create_pane(
                CreatePane {
                    command: Some(vec!["cat".into()]),
                    ..Default::default()
                },
                None,
            )
            .unwrap();
        let pane_arc = daemon.pane(p).unwrap();
        let expected_uid = pane_arc
            .state
            .lock()
            .uid
            .clone()
            .expect("created pane must have a UID");

        // Normal UI client advertising CAP_PANE_UID WITHOUT CAP_PANE_TITLES.
        let (uid_ui, rx_uid_ui) = daemon.add_client();
        daemon
            .dispatch(
                &uid_ui,
                Request::Hello {
                    version: PROTOCOL_VERSION,
                    client: "uid-only-ui".into(),
                    ui: true,
                    capabilities: vec![thurm_proto::CAP_PANE_UID.into()],
                },
            )
            .unwrap();
        assert!(uid_ui.pane_uid.load(Ordering::Relaxed));
        assert!(!uid_ui.pane_titles.load(Ordering::Relaxed));

        // Legacy UI client without CAP_PANE_UID or CAP_PANE_TITLES must not get title-only updates.
        let (legacy_ui, rx_legacy_ui) = daemon.add_client();
        daemon
            .dispatch(
                &legacy_ui,
                Request::Hello {
                    version: PROTOCOL_VERSION,
                    client: "legacy-ui".into(),
                    ui: true,
                    capabilities: vec![],
                },
            )
            .unwrap();

        // Authenticated share client advertising CAP_PANE_UID WITHOUT CAP_PANE_TITLES, scoped to `p`.
        let (share_uid, rx_share_uid) = daemon.add_client();
        share_uid.pane_uid.store(true, Ordering::Relaxed);
        share_uid.share_authenticated.store(true, Ordering::Release);
        share_uid.share_pending.store(false, Ordering::Release);
        *share_uid.share_scope.lock() = Some(thurm_proto::ShareScope::Workspace(1));
        share_uid.share_allowed_panes.lock().insert(p);

        // Authenticated share client scoped to another pane must NOT receive the update.
        let (share_other, rx_share_other) = daemon.add_client();
        share_other.pane_uid.store(true, Ordering::Relaxed);
        share_other
            .share_authenticated
            .store(true, Ordering::Release);
        share_other.share_pending.store(false, Ordering::Release);
        *share_other.share_scope.lock() = Some(thurm_proto::ShareScope::Workspace(2));

        let title_out = {
            let mut st = pane_arc.state.lock();
            st.shell_title = Some("◓ Updated shell title".into());
            Outgoing::pane_titles(&mut st)
        };
        assert!(
            title_out.shell_title.is_none(),
            "Outgoing::pane_titles should not duplicate raw shell_title outside Event::PaneTitles"
        );
        daemon.broadcast_outgoing(title_out, true);

        match rx_uid_ui.try_recv().unwrap() {
            ServerMessage::Event(Event::PaneIdentity(pi)) => {
                assert_eq!(pi.info.id, p);
                assert_eq!(pi.uid, expected_uid);
                assert_eq!(pi.shell_title.as_deref(), Some("◓ Updated shell title"));
            }
            other => panic!("expected Event::PaneIdentity for uid-only UI client, got {other:?}"),
        }
        assert!(
            rx_legacy_ui.try_recv().is_err(),
            "legacy UI client must not receive title-only broadcast"
        );
        match rx_share_uid.try_recv().unwrap() {
            ServerMessage::Event(Event::PaneIdentity(pi)) => {
                assert_eq!(pi.info.id, p);
                assert_eq!(pi.uid, expected_uid);
                assert_eq!(pi.shell_title.as_deref(), Some("◓ Updated shell title"));
            }
            other => panic!("expected Event::PaneIdentity for uid-only share client, got {other:?}"),
        }
        assert!(
            rx_share_other.try_recv().is_err(),
            "out-of-scope share client must not receive title-only broadcast"
        );

        daemon.close_pane(p);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn undo_close_returns_pane_identity_for_pane_uid_clients_and_legacy_for_others() {
        let dir = std::env::temp_dir().join(format!(
            "thurm-pane-uid-undo-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let daemon = Daemon::new(
            Config::default(),
            dir.join("d.sock"),
            dir.join("state"),
            Arc::new(AtomicBool::new(false)),
        );

        // 1. Held pane whose process exits before ClosePaneUndoable: monitor skips exited panes,
        //    so UndoClose reply must carry PaneIdentity with the preserved UID and shell_title.
        let (uid_client, _rx_uid) = daemon.add_client();
        daemon
            .dispatch(
                &uid_client,
                Request::Hello {
                    version: PROTOCOL_VERSION,
                    client: "uid-undo-client".into(),
                    ui: true,
                    capabilities: vec![thurm_proto::CAP_PANE_UID.into()],
                },
            )
            .unwrap();

        let p_held = daemon
            .create_pane(
                CreatePane {
                    command: Some(vec!["/bin/sh".into(), "-c".into(), "exit 0".into()]),
                    hold: true,
                    ..Default::default()
                },
                None,
            )
            .unwrap();
        let held_arc = daemon.pane(p_held).unwrap();
        let expected_uid = held_arc
            .state
            .lock()
            .uid
            .clone()
            .expect("held pane must have a UID");
        {
            let mut st = held_arc.state.lock();
            st.info.alive = false;
            st.shell_title = Some("finished-job".into());
        }

        daemon
            .dispatch(
                &uid_client,
                Request::ClosePaneUndoable {
                    pane: p_held,
                    undoable_for_secs: 60,
                },
            )
            .unwrap();
        assert!(daemon.pane(p_held).is_none());

        let Response::UndoRestoredWithIdentity { panes: restored } = daemon
            .dispatch(&uid_client, Request::UndoClose)
            .unwrap()
        else {
            panic!("expected Response::UndoRestoredWithIdentity for CAP_PANE_UID client");
        };
        assert_eq!(restored.len(), 1);
        assert_eq!(restored[0].info.id, p_held);
        assert!(!restored[0].info.alive);
        assert_eq!(restored[0].uid, expected_uid);
        assert_eq!(restored[0].shell_title.as_deref(), Some("finished-job"));

        // 2. Legacy client without CAP_PANE_UID still receives Response::UndoRestored.
        let (legacy_client, _rx_legacy) = daemon.add_client();
        daemon
            .dispatch(
                &legacy_client,
                Request::Hello {
                    version: PROTOCOL_VERSION,
                    client: "legacy-undo-client".into(),
                    ui: true,
                    capabilities: vec![],
                },
            )
            .unwrap();
        let p_legacy = daemon
            .create_pane(
                CreatePane {
                    command: Some(vec!["cat".into()]),
                    ..Default::default()
                },
                None,
            )
            .unwrap();
        daemon
            .dispatch(
                &legacy_client,
                Request::ClosePaneUndoable {
                    pane: p_legacy,
                    undoable_for_secs: 60,
                },
            )
            .unwrap();
        let Response::UndoRestored {
            panes: legacy_restored,
        } = daemon
            .dispatch(&legacy_client, Request::UndoClose)
            .unwrap()
        else {
            panic!("expected legacy Response::UndoRestored without CAP_PANE_UID");
        };
        assert_eq!(legacy_restored.len(), 1);
        assert_eq!(legacy_restored[0].id, p_legacy);

        daemon.close_pane(p_held);
        daemon.close_pane(p_legacy);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn oversized_undo_restored_with_identity_stays_ahead_of_pane_closed() {
        let dir = test_dir("undo-identity-high-lane");
        let daemon = Daemon::new(
            Config::default(),
            dir.join("d.sock"),
            dir.join("state"),
            Arc::new(AtomicBool::new(false)),
        );
        let (client, rx) = daemon.add_client();

        // Build an identity undo reply whose metadata pushes its weight well past 64 KiB.
        let large_title = "x".repeat(70 * 1024);
        let ident = thurm_proto::PaneIdentity::from_info(
            PaneInfo {
                id: 1,
                title: "shell".into(),
                alive: true,
                ..Default::default()
            },
            Some(large_title),
            "0123456789abcdef0123456789abcdef".into(),
        );
        let undo_msg = ServerMessage::Response {
            id: 42,
            result: Ok(Response::UndoRestoredWithIdentity { panes: vec![ident] }),
        };
        let (is_out, weight) = message_weights(&undo_msg);
        assert!(
            weight > 64 * 1024,
            "test fixture must exceed the 64 KiB bulk threshold (got {weight})"
        );
        assert_eq!(
            classify_outbound(&client, &undo_msg, is_out, weight),
            Lane::High,
            "UndoRestoredWithIdentity must stay in Lane::High so later Normal-lane PaneClosed cannot overtake it"
        );

        client.send(undo_msg);
        client.send(ServerMessage::Event(Event::PaneClosed { pane: 1 }));

        let first = rx.try_recv().expect("expected first queued message");
        let second = rx.try_recv().expect("expected second queued message");
        assert!(
            matches!(
                first,
                ServerMessage::Response {
                    id: 42,
                    result: Ok(Response::UndoRestoredWithIdentity { .. }),
                }
            ),
            "oversized UndoRestoredWithIdentity must be dequeued ahead of PaneClosed, got {first:?}"
        );
        assert!(
            matches!(second, ServerMessage::Event(Event::PaneClosed { pane: 1 })),
            "PaneClosed must follow UndoRestoredWithIdentity, got {second:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn generate_pane_uid_fails_closed_and_adopt_preserves_live_pty_without_fabricating_uid() {
        let err = panes::generate_pane_uid_with(|_| {
            Err(std::io::Error::other("simulated OS entropy failure"))
        });
        assert!(
            err.is_err(),
            "generate_pane_uid_with must return Err instead of falling back to wall time / PID"
        );

        let dir = test_dir("adopt-entropy-fail");
        let daemon_src = Daemon::new(
            Config::default(),
            dir.join("src.sock"),
            dir.join("state-src"),
            Arc::new(AtomicBool::new(false)),
        );
        let p_valid = daemon_src
            .create_pane(
                CreatePane {
                    command: Some(vec!["cat".into()]),
                    ..Default::default()
                },
                None,
            )
            .unwrap();
        let p_legacy = daemon_src
            .create_pane(
                CreatePane {
                    command: Some(vec!["cat".into()]),
                    ..Default::default()
                },
                None,
            )
            .unwrap();
        let preserved_uid = daemon_src
            .pane(p_valid)
            .unwrap()
            .state
            .lock()
            .uid
            .clone()
            .unwrap();

        let mut handoff = daemon_src.handoff(-1, false, None);
        assert_eq!(handoff.panes.len(), 2);
        for ph in &mut handoff.panes {
            ph.fd = unsafe { libc::dup(ph.fd) };
            if ph.id == p_legacy {
                ph.uid = None;
            }
        }

        let daemon_dst = Daemon::new(
            Config::default(),
            dir.join("dst.sock"),
            dir.join("state-dst"),
            Arc::new(AtomicBool::new(false)),
        );
        daemon_dst.adopt_with_uid_generator(handoff, || {
            Err(anyhow::anyhow!("simulated entropy failure"))
        });

        let adopted_valid = daemon_dst
            .pane(p_valid)
            .expect("pane with valid UID must be adopted");
        assert_eq!(
            adopted_valid.state.lock().uid.as_deref(),
            Some(preserved_uid.as_str()),
            "adopt must preserve existing valid UIDs even when entropy fails"
        );

        let adopted_legacy = daemon_dst
            .pane(p_legacy)
            .expect("live legacy PTY must still be adopted when UID minting fails");
        assert!(
            adopted_legacy.state.lock().uid.is_none(),
            "adopt must not fabricate a time/PID UID when OS randomness fails"
        );

        let (uid_client, _rx) = daemon_dst.add_client();
        daemon_dst
            .dispatch(
                &uid_client,
                Request::Hello {
                    version: PROTOCOL_VERSION,
                    client: "uid-adopt-check".into(),
                    ui: true,
                    capabilities: vec![thurm_proto::CAP_PANE_UID.into()],
                },
            )
            .unwrap();
        // Pane with valid UID advertises Response::PaneIdentity.
        let valid_resp = daemon_dst
            .dispatch(&uid_client, Request::PaneInfo { pane: p_valid })
            .unwrap();
        assert!(matches!(
            valid_resp,
            Response::PaneIdentity(ref pi) if pi.uid == preserved_uid
        ));
        // Pane whose UID could not be minted must NOT advertise a fabricated identity.
        let legacy_resp = daemon_dst
            .dispatch(&uid_client, Request::PaneInfo { pane: p_legacy })
            .unwrap();
        assert!(
            matches!(legacy_resp, Response::PaneInfo(_)),
            "pane without minted UID must not advertise Response::PaneIdentity, got {legacy_resp:?}"
        );
        {
            let mut st = adopted_legacy.state.lock();
            let out = Outgoing::pane_info(&mut st);
            assert!(
                out.pane_uid.is_none(),
                "Outgoing::pane_info must carry pane_uid: None when UID is unavailable"
            );
        }

        daemon_dst.close_pane(p_valid);
        daemon_dst.close_pane(p_legacy);
        daemon_src.close_pane(p_valid);
        daemon_src.close_pane(p_legacy);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn restore_session_persists_migrated_legacy_pane_uids_before_autosave() {
        let dir = test_dir("restore-migrated-uid-persisted");
        let state_dir = dir.join("state");
        std::fs::create_dir_all(&state_dir).unwrap();
        let store = persist::Store::new(state_dir.clone());

        // Legacy pre-upgrade snapshot with `uid: None`.
        let legacy_snap = persist::SessionSnapshot {
            version: 1,
            saved_at: persist::now_secs(),
            next_pane_id: 8,
            panes: vec![persist::PaneSnapshot {
                id: 7,
                uid: None,
                cwd: Some(dir.to_string_lossy().into_owned()),
                title: "cat".into(),
                command: Some(vec!["cat".into()]),
                direct_launcher: false,
                launcher_agent: None,
                agent: None,
                agent_session: None,
                agent_resume: None,
                program_resume: None,
                sealed_scrollback: None,
                size: PaneSize::default().into(),
            }],
            layout: None,
        };
        store.save(&legacy_snap).unwrap();

        let mut cfg = Config::default();
        cfg.session.persist = true;

        // First restore: migrates the missing UID and saves atomically before exposing panes.
        let daemon1 = Daemon::new(
            cfg.clone(),
            dir.join("d1.sock"),
            state_dir.clone(),
            Arc::new(AtomicBool::new(false)),
        );
        daemon1.restore_session();
        let uid1 = daemon1
            .pane(7)
            .expect("pane 7 should be restored on first start")
            .state
            .lock()
            .uid
            .clone()
            .expect("first restore must mint a valid UID");
        assert!(thurm_proto::is_valid_pane_uid(&uid1));
        // Crash/stop WITHOUT calling save_session_now().
        daemon1.close_pane(7);
        drop(daemon1);

        // Second restore from the same state dir must produce the exact same UID.
        let daemon2 = Daemon::new(
            cfg,
            dir.join("d2.sock"),
            state_dir,
            Arc::new(AtomicBool::new(false)),
        );
        daemon2.restore_session();
        let uid2 = daemon2
            .pane(7)
            .expect("pane 7 should be restored on second start")
            .state
            .lock()
            .uid
            .clone()
            .expect("second restore must keep migrated UID");
        assert_eq!(
            uid2, uid1,
            "migrated legacy pane UID must be persisted before clients see it so restart keeps the same UID"
        );
        daemon2.close_pane(7);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fill_os_random_falls_back_to_urandom_when_getentropy_fails() {
        let mut buf = [0u8; 16];
        panes::fill_os_random_with(
            &mut buf,
            |_| Err(std::io::Error::from_raw_os_error(libc::ENOSYS)),
            |out| {
                for (i, b) in out.iter_mut().enumerate() {
                    *b = (i as u8).wrapping_add(1);
                }
                Ok(())
            },
        )
        .expect("should fall back to /dev/urandom when getentropy returns ENOSYS");
        let uid = panes::generate_pane_uid_with(|out| {
            panes::fill_os_random_with(
                out,
                |_| Err(std::io::Error::from_raw_os_error(libc::ENOSYS)),
                |fb| {
                    use std::io::Read;
                    std::fs::File::open("/dev/urandom")?.read_exact(fb)
                },
            )
        })
        .expect("fallback /dev/urandom must yield a valid pane UID");
        assert!(thurm_proto::is_valid_pane_uid(&uid));

        let both_failed = panes::generate_pane_uid_with(|out| {
            panes::fill_os_random_with(
                out,
                |_| Err(std::io::Error::from_raw_os_error(libc::ENOSYS)),
                |_| Err(std::io::Error::new(std::io::ErrorKind::NotFound, "no urandom")),
            )
        });
        assert!(both_failed.is_err(), "must fail closed when both OS randomness sources fail");
    }

    #[test]
    fn fill_getrandom_handles_short_reads_and_invalid_returns() {
        let mut partial = [0u8; 16];
        let mut step = 0usize;
        panes::fill_getrandom_with(&mut partial, |rest| {
            step += 1;
            match step {
                1 => {
                    rest[..6].copy_from_slice(&[1, 2, 3, 4, 5, 6]);
                    Ok(6)
                }
                2 => Err(std::io::Error::from_raw_os_error(libc::EINTR)),
                3 => {
                    for (i, b) in rest.iter_mut().enumerate() {
                        *b = (i as u8) + 7;
                    }
                    Ok(rest.len())
                }
                _ => unreachable!("should finish in three steps"),
            }
        })
        .expect("short read + EINTR retry should fill full buffer");
        assert_eq!(partial, [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16]);

        let mut eof_buf = [0u8; 16];
        let mut eof_called = false;
        let eof_err = panes::fill_getrandom_with(&mut eof_buf, |_| {
            assert!(!eof_called, "fill loop must not retry after 0-byte return");
            eof_called = true;
            Ok(0)
        })
        .expect_err("0-byte return must error instead of looping");
        assert_eq!(eof_err.kind(), std::io::ErrorKind::UnexpectedEof);

        let mut overlong_buf = [0u8; 8];
        assert!(
            panes::fill_getrandom_with(&mut overlong_buf, |rest| Ok(rest.len() + 1)).is_err(),
            "over-long return must error"
        );
    }

    #[test]
    fn fill_os_random_overwrites_entire_buffer_after_partial_getrandom_failure() {
        let mut out = [0u8; 16];
        let mut step = 0usize;
        panes::fill_os_random_with(
            &mut out,
            |buf| {
                panes::fill_getrandom_with(buf, |rest| {
                    step += 1;
                    match step {
                        1 => {
                            rest[..5].fill(0xaa);
                            Ok(5)
                        }
                        2 => Err(std::io::Error::from_raw_os_error(libc::EIO)),
                        _ => unreachable!("should stop on non-EINTR error"),
                    }
                })
            },
            |fb| {
                fb.fill(0x55);
                Ok(())
            },
        )
        .expect("fallback must succeed after partial getrandom failure");
        assert_eq!(out, [0x55; 16]);
    }

    #[test]
    fn restore_session_omits_migrated_uids_when_prelaunch_save_fails_but_keeps_persisted_uids() {
        use std::os::unix::fs::PermissionsExt;
        if unsafe { libc::geteuid() } == 0 {
            // Root bypasses directory chmod 0o500 write refusal.
            return;
        }
        let dir = test_dir("restore-migrated-uid-ro-state");
        let state_dir = dir.join("state");
        std::fs::create_dir_all(&state_dir).unwrap();
        let store = persist::Store::new(state_dir.clone());
        let existing_uid = "0123456789abcdef0123456789abcdef".to_string();

        let snap = persist::SessionSnapshot {
            version: 1,
            saved_at: persist::now_secs(),
            next_pane_id: 10,
            panes: vec![
                persist::PaneSnapshot {
                    id: 7,
                    uid: None,
                    cwd: Some(dir.to_string_lossy().into_owned()),
                    title: "cat".into(),
                    command: Some(vec!["cat".into()]),
                    direct_launcher: false,
                    launcher_agent: None,
                    agent: None,
                    agent_session: None,
                    agent_resume: None,
                    program_resume: None,
                    sealed_scrollback: None,
                    size: PaneSize::default().into(),
                },
                persist::PaneSnapshot {
                    id: 8,
                    uid: Some(existing_uid.clone()),
                    cwd: Some(dir.to_string_lossy().into_owned()),
                    title: "cat".into(),
                    command: Some(vec!["cat".into()]),
                    direct_launcher: false,
                    launcher_agent: None,
                    agent: None,
                    agent_session: None,
                    agent_resume: None,
                    program_resume: None,
                    sealed_scrollback: None,
                    size: PaneSize::default().into(),
                },
            ],
            layout: None,
        };
        store.save(&snap).unwrap();

        // Make state_dir read-only so the pre-launch migration save fails.
        std::fs::set_permissions(&state_dir, std::fs::Permissions::from_mode(0o500)).unwrap();

        let mut cfg = Config::default();
        cfg.session.persist = true;
        let daemon = Daemon::new(
            cfg,
            dir.join("d1.sock"),
            state_dir.clone(),
            Arc::new(AtomicBool::new(false)),
        );
        daemon.restore_session();

        let pane7 = daemon.pane(7).expect("legacy pane 7 must still restore");
        assert_eq!(
            pane7.state.lock().uid,
            None,
            "migrated pane UID must NOT be published when pre-launch snapshot save failed"
        );
        let pane8 = daemon.pane(8).expect("already-persisted pane 8 must restore");
        assert_eq!(
            pane8.state.lock().uid.as_deref(),
            Some(existing_uid.as_str()),
            "previously persisted pane UID must remain available even when migration save fails"
        );

        // A failing follow-up save must keep the pending UID private.
        assert!(daemon.save_session_now().is_err());
        assert_eq!(
            pane7.state.lock().uid,
            None,
            "pending migrated UID must remain unpublished while snapshot writes still fail"
        );

        // Once the state directory is writable again, a normal save persists and promotes the UID
        // onto the live pane without restarting the daemon.
        std::fs::set_permissions(&state_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        daemon
            .save_session_now()
            .expect("save should succeed once state dir is writable");

        let promoted_uid = {
            let st = pane7.state.lock();
            assert_eq!(st.pending_uid, None, "pending UID should be cleared once promoted");
            st.uid
                .clone()
                .expect("migrated pane UID must be published once snapshot save succeeds")
        };
        assert!(thurm_proto::is_valid_pane_uid(&promoted_uid));

        let saved = store.load().expect("saved snapshot should load cleanly");
        let saved_pane7 = saved
            .panes
            .iter()
            .find(|p| p.id == 7)
            .expect("saved snapshot should include pane 7");
        assert_eq!(
            saved_pane7.uid.as_deref(),
            Some(promoted_uid.as_str()),
            "live promoted UID must match the UID persisted in the snapshot"
        );
        let saved_pane8 = saved
            .panes
            .iter()
            .find(|p| p.id == 8)
            .expect("saved snapshot should include pane 8");
        assert_eq!(saved_pane8.uid.as_deref(), Some(existing_uid.as_str()));

        daemon.close_pane(7);
        daemon.close_pane(8);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pending_uid_promotion_skips_broadcast_while_policy_pending() {
        use std::os::unix::fs::PermissionsExt;
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let dir = test_dir("pending-uid-policy-pending");
        let state_dir = dir.join("state");
        std::fs::create_dir_all(&state_dir).unwrap();
        let store = persist::Store::new(state_dir.clone());
        let snap = persist::SessionSnapshot {
            version: 1,
            saved_at: persist::now_secs(),
            next_pane_id: 8,
            panes: vec![persist::PaneSnapshot {
                id: 7,
                uid: None,
                cwd: Some(dir.to_string_lossy().into_owned()),
                title: "cat".into(),
                command: Some(vec!["cat".into()]),
                direct_launcher: false,
                launcher_agent: None,
                agent: None,
                agent_session: None,
                agent_resume: None,
                program_resume: None,
                sealed_scrollback: None,
                size: PaneSize::default().into(),
            }],
            layout: None,
        };
        store.save(&snap).unwrap();
        std::fs::set_permissions(&state_dir, std::fs::Permissions::from_mode(0o500)).unwrap();

        let mut cfg = Config::default();
        cfg.session.persist = true;
        let daemon = Daemon::new(
            cfg,
            dir.join("d.sock"),
            state_dir.clone(),
            Arc::new(AtomicBool::new(false)),
        );
        daemon.restore_session();

        let (client, rx) = daemon.add_client();
        daemon
            .dispatch(
                &client,
                Request::Hello {
                    version: PROTOCOL_VERSION,
                    client: "uid-ui".into(),
                    ui: true,
                    capabilities: vec![thurm_proto::CAP_PANE_UID.into()],
                },
            )
            .unwrap();
        while rx.try_recv().is_ok() {}

        let pane = daemon.pane(7).expect("pane 7 restored");
        {
            let mut st = pane.state.lock();
            assert_eq!(st.uid, None);
            assert!(st.pending_uid.is_some());
            let pgrp = st.pty.foreground_pgrp();
            st.agent.apply_hook(
                pgrp,
                "claude",
                "Claude",
                "permission-prompt",
                None,
                Some("Run command".into()),
            );
            let prompt_id = st
                .agent
                .hook_permission_id()
                .expect("permission hook should assign prompt id");
            st.agent.set_policy_pending(prompt_id, true);
            st.info.agent = st.agent.state().cloned();
            assert!(st.agent.is_policy_pending());
        }

        std::fs::set_permissions(&state_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        daemon.save_session_now().unwrap();

        let promoted = pane
            .state
            .lock()
            .uid
            .clone()
            .expect("UID must still be promoted in memory after successful save");
        assert!(thurm_proto::is_valid_pane_uid(&promoted));
        let saved = store.load().unwrap();
        assert_eq!(saved.panes[0].uid.as_deref(), Some(promoted.as_str()));

        while let Ok(msg) = rx.try_recv() {
            assert!(
                !matches!(
                    msg,
                    ServerMessage::Event(Event::PaneIdentity(_) | Event::PaneInfo(_))
                ),
                "UID promotion must not broadcast an unevaluated policy-pending prompt, got {msg:?}"
            );
        }

        daemon.close_pane(7);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pending_uid_promotion_never_broadcasts_after_pane_closed() {
        use std::os::unix::fs::PermissionsExt;
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let dir = test_dir("pending-uid-close-order");
        let state_dir = dir.join("state");
        std::fs::create_dir_all(&state_dir).unwrap();
        let store = persist::Store::new(state_dir.clone());
        let snap = persist::SessionSnapshot {
            version: 1,
            saved_at: persist::now_secs(),
            next_pane_id: 8,
            panes: vec![persist::PaneSnapshot {
                id: 7,
                uid: None,
                cwd: Some(dir.to_string_lossy().into_owned()),
                title: "cat".into(),
                command: Some(vec!["cat".into()]),
                direct_launcher: false,
                launcher_agent: None,
                agent: None,
                agent_session: None,
                agent_resume: None,
                program_resume: None,
                sealed_scrollback: None,
                size: PaneSize::default().into(),
            }],
            layout: None,
        };
        store.save(&snap).unwrap();
        std::fs::set_permissions(&state_dir, std::fs::Permissions::from_mode(0o500)).unwrap();

        let mut cfg = Config::default();
        cfg.session.persist = true;
        let daemon = Daemon::new(
            cfg,
            dir.join("d.sock"),
            state_dir.clone(),
            Arc::new(AtomicBool::new(false)),
        );
        daemon.restore_session();

        let (client, rx) = daemon.add_client();
        daemon
            .dispatch(
                &client,
                Request::Hello {
                    version: PROTOCOL_VERSION,
                    client: "uid-ui".into(),
                    ui: true,
                    capabilities: vec![thurm_proto::CAP_PANE_UID.into()],
                },
            )
            .unwrap();
        while rx.try_recv().is_ok() {}

        let pane = daemon.pane(7).expect("pane 7 restored");
        let candidate = pane
            .state
            .lock()
            .pending_uid
            .clone()
            .expect("pending UID should exist after failed pre-launch save");

        // Race promotion against close_pane while holding a barrier so both contend on pane.state.
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let d_close = Arc::clone(&daemon);
        let b_close = Arc::clone(&barrier);
        let closer = std::thread::spawn(move || {
            b_close.wait();
            d_close.close_pane(7);
        });
        barrier.wait();
        daemon.promote_pending_uids(vec![(7, Arc::clone(&pane), candidate.clone())]);
        closer.join().unwrap();

        // Calling promotion again after PaneClosed must also be a no-op.
        daemon.promote_pending_uids(vec![(7, Arc::clone(&pane), candidate)]);

        let mut saw_closed = false;
        while let Ok(msg) = rx.try_recv() {
            match msg {
                ServerMessage::Event(Event::PaneClosed { pane: 7 }) => {
                    saw_closed = true;
                }
                ServerMessage::Event(Event::PaneIdentity(ref pi)) if pi.info.id == 7 => {
                    assert!(
                        !saw_closed,
                        "PaneIdentity from UID promotion must never arrive after PaneClosed"
                    );
                }
                ServerMessage::Event(Event::PaneInfo(ref info)) if info.id == 7 => {
                    assert!(
                        !saw_closed,
                        "PaneInfo from UID promotion must never arrive after PaneClosed"
                    );
                }
                _ => {}
            }
        }
        assert!(saw_closed, "expected PaneClosed for pane 7");

        let _ = std::fs::set_permissions(&state_dir, std::fs::Permissions::from_mode(0o700));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn queued_background_pane_identity_dequeues_before_pane_closed_after_focus_change() {
        let dir = test_dir("pane-identity-bulk-close-order");
        let daemon = Daemon::new(
            Config::default(),
            dir.join("d.sock"),
            dir.join("state"),
            Arc::new(AtomicBool::new(false)),
        );
        let (client, rx) = daemon.add_client();
        daemon
            .dispatch(
                &client,
                Request::Hello {
                    version: PROTOCOL_VERSION,
                    client: "uid-ui".into(),
                    ui: true,
                    capabilities: vec![thurm_proto::CAP_PANE_UID.into()],
                },
            )
            .unwrap();
        while rx.try_recv().is_ok() {}

        // Mark pane 1 focused so pane 7 is a background pane (classified to Lane::Bulk).
        client.set_focus(1, true);
        let info = PaneInfo {
            id: 7,
            title: "bg".into(),
            alive: true,
            ..Default::default()
        };
        let uid = "0123456789abcdef0123456789abcdef".to_string();
        client.send(ServerMessage::Event(Event::PaneIdentity(
            thurm_proto::PaneIdentity::from_info(info, None, uid),
        )));

        // Switch focus to pane 7 right before closing so PaneClosed classifies to Lane::Normal;
        // bulk_pane_counts must keep PaneClosed behind the queued PaneIdentity.
        client.set_focus(7, true);
        client.send(ServerMessage::Event(Event::PaneClosed { pane: 7 }));

        let first = rx.try_recv().expect("expected first queued event");
        let second = rx.try_recv().expect("expected second queued event");
        assert!(
            matches!(first, ServerMessage::Event(Event::PaneIdentity(ref pi)) if pi.info.id == 7),
            "queued background PaneIdentity must dequeue ahead of PaneClosed, got {first:?}"
        );
        assert!(
            matches!(second, ServerMessage::Event(Event::PaneClosed { pane: 7 })),
            "PaneClosed must dequeue after queued PaneIdentity, got {second:?}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn native_hook_polling_interleaving_never_steals_newer_prompt_decision() {
        let dir = std::env::temp_dir().join(format!(
            "thurm-hook-poll-interleave-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let repo = dir.join("repo");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        let transcript = dir.join("claude.jsonl");
        std::fs::write(&transcript, "{\"type\":\"user\",\"message\":\"hi\"}\n").unwrap();

        let mut cfg = Config::default();
        cfg.agents.policy.default = thurm_config::PolicyDefault::Ask;
        cfg.agents.policy.rules.push(thurm_config::AgentPolicyRule {
            name: "allow-cargo".into(),
            action: thurm_config::PolicyAction::Allow,
            agents: Vec::new(),
            tools: vec!["Bash".into()],
            command_glob: Some("cargo *".into()),
            command_regex: None,
            path_glob: None,
            workspace: None,
            repo: None,
            within_repo: None,
            allow_outside_repo: false,
            allow_shell_operators: false,
            allow_destructive: false,
        });
        let daemon = Daemon::new(
            cfg,
            dir.join("d.sock"),
            dir.join("state"),
            Arc::new(AtomicBool::new(false)),
        );
        let pane = daemon
            .create_pane(
                CreatePane {
                    command: Some(vec!["/bin/cat".into()]),
                    cwd: Some(repo.display().to_string()),
                    ..Default::default()
                },
                None,
            )
            .unwrap();
        let fg = daemon
            .with_pane(pane, |_, st| st.pty.foreground_pgrp())
            .unwrap();

        let replaced_prompt_id = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let daemon_for_interleave = Arc::clone(&daemon);
        let replaced_for_interleave = Arc::clone(&replaced_prompt_id);
        let first_resp = daemon
            .handle_agent_hook_inner(
                pane,
                "claude".into(),
                "permission-prompt".into(),
                Some("sess-1".into()),
                Some("Bash: git push".into()),
                Some(transcript.display().to_string()),
                fg,
                Some(repo.display().to_string()),
                true,
                Some(Box::new(move || {
                    daemon_for_interleave
                        .with_pane(pane, |_, st| {
                            assert!(st.agent.apply_hook_with_options(
                                fg,
                                "claude",
                                "Claude Code",
                                "permission-prompt",
                                Some("sess-1".into()),
                                Some("Bash: cargo test".into()),
                                true,
                            ));
                            let new_pid = st.agent.hook_permission_id().expect("new prompt id");
                            st.agent.set_policy_pending(new_pid, true);
                            let _ = st.agent.refresh();
                            replaced_for_interleave.store(new_pid, Ordering::SeqCst);
                        })
                        .unwrap();
                })),
            )
            .unwrap();

        // Hook 1's prompt was superseded during transcript polling: it must return Response::Ok
        // and must never steal Hook 2's policy-Allow decision or clear Hook 2's policy_pending flag.
        assert!(
            matches!(first_resp, Response::Ok),
            "superseded hook must return Response::Ok, got {first_resp:?}"
        );
        let new_pid = replaced_prompt_id.load(Ordering::SeqCst);
        assert_ne!(new_pid, 0);
        daemon
            .with_pane(pane, |_, st| {
                assert_eq!(st.agent.active_permission_prompt_id(), Some(new_pid));
                assert_eq!(
                    st.agent.active_permission_request().as_deref(),
                    Some("Bash: cargo test")
                );
                assert!(
                    st.agent.is_policy_pending(),
                    "superseded hook must not clear newer prompt's policy_pending flag"
                );
            })
            .unwrap();

        daemon.hangup_all_panes();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn set_layout_roundtrips_plugin_block_tab() {
        let dir = std::env::temp_dir().join(format!(
            "thurm-plugin-block-layout-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let daemon = Daemon::new(
            Config::default(),
            dir.join("d.sock"),
            dir.join("state"),
            Arc::new(AtomicBool::new(false)),
        );
        let (caller, _rx) = make_desktop_app_client(&daemon);
        caller.plugin_block_layout.store(true, Ordering::Relaxed);
        let (legacy, _lrx) = make_desktop_app_client(&daemon);
        let layout_json = serde_json::json!({
            "windows": [{
                "tabs": [{
                    "title": "Board",
                    "root": {
                        "type": "plugin_block",
                        "id": "blk-1",
                        "plugin": "plugin:demo",
                        "kind": "board",
                        "title": "Board",
                        "icon": "chart.bar"
                    },
                    "focused": 0,
                    "focused_plugin_block": "blk-1",
                    "zoomed_plugin_block": "blk-1",
                    "floating_plugin_blocks": [{
                        "id": "blk-float",
                        "plugin": "plugin:demo",
                        "kind": "notes",
                        "title": "Notes",
                        "frame": [0.1, 0.1, 0.4, 0.4]
                    }]
                }]
            }]
        })
        .to_string();

        daemon
            .dispatch(&caller, Request::SetLayout { json: layout_json })
            .unwrap();
        let Response::Layout(Some(loaded)) =
            daemon.dispatch(&caller, Request::GetLayout).unwrap()
        else {
            panic!("expected Response::Layout(Some(_))");
        };
        let parsed: Layout = serde_json::from_str(&loaded).unwrap();
        assert_eq!(parsed.windows.len(), 1);
        let tab = &parsed.windows[0].tabs[0];
        assert!(matches!(
            &tab.root,
            thurm_proto::LayoutNode::PluginBlock { id, plugin, kind, .. }
                if id == "blk-1" && plugin == "plugin:demo" && kind == "board"
        ));
        assert_eq!(tab.focused_plugin_block.as_deref(), Some("blk-1"));
        assert_eq!(tab.zoomed_plugin_block.as_deref(), Some("blk-1"));
        assert_eq!(tab.floating_plugin_blocks.len(), 1);
        assert_eq!(tab.floating_plugin_blocks[0].id, "blk-float");
        assert_eq!(tab.floating_plugin_blocks[0].frame, [0.1, 0.1, 0.4, 0.4]);

        // Legacy client without CAP_PLUGIN_BLOCK_LAYOUT gets a stripped projection and cannot overwrite.
        let Response::Layout(Some(legacy_loaded)) =
            daemon.dispatch(&legacy, Request::GetLayout).unwrap()
        else {
            panic!("expected projected layout JSON");
        };
        assert!(!legacy_loaded.contains("plugin_block"));
        assert!(
            daemon
                .dispatch(
                    &legacy,
                    Request::SetLayout {
                        json: r#"{"windows":[]}"#.into(),
                    }
                )
                .is_err()
        );

        daemon.hangup_all_panes();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn opaque_nodes_are_negotiated_separately_from_plugin_blocks() {
        let dir = std::env::temp_dir().join(format!(
            "thurm-opaque-layout-caps-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let daemon = Daemon::new(
            Config::default(),
            dir.join("d.sock"),
            dir.join("state"),
            Arc::new(AtomicBool::new(false)),
        );
        let (full, _frx) = make_desktop_app_client(&daemon);
        full.plugin_block_layout.store(true, Ordering::Relaxed);
        full.opaque_layout_nodes.store(true, Ordering::Relaxed);

        let (block_only, _brx) = make_desktop_app_client(&daemon);
        block_only.plugin_block_layout.store(true, Ordering::Relaxed);

        // Malformed layout node without string type is rejected before replacing stored JSON.
        assert!(
            daemon
                .dispatch(
                    &full,
                    Request::SetLayout {
                        json: r#"{"windows":[{"tabs":[{"root":{"id":1},"focused":1}]}]}"#.into(),
                    }
                )
                .is_err()
        );

        let layout_json = serde_json::json!({
            "windows": [{
                "tabs": [{
                    "title": "Mix",
                    "root": {
                        "type": "split",
                        "dir": "right",
                        "ratio": 0.5,
                        "first": { "type": "pane", "id": 1 },
                        "second": {
                            "type": "split",
                            "dir": "down",
                            "ratio": 0.5,
                            "first": {
                                "type": "plugin_block",
                                "id": "blk-1",
                                "plugin": "plugin:demo",
                                "kind": "notes",
                                "title": "Notes"
                            },
                            "second": {
                                "type": "future_surface",
                                "id": "fut-1",
                                "meta": 42
                            }
                        }
                    },
                    "focused": 1,
                    "floating_order": [{ "type": "future_card", "id": "fc-1" }]
                }]
            }]
        })
        .to_string();

        daemon
            .dispatch(&full, Request::SetLayout { json: layout_json })
            .unwrap();

        // Block-only client receives terminal + plugin_block, without unknown nodes or refs.
        let Response::LayoutVersioned {
            json: Some(proj),
            rev,
        } = daemon
            .dispatch(&block_only, Request::GetLayoutVersioned)
            .unwrap()
        else {
            panic!("expected LayoutVersioned");
        };
        assert!(proj.contains("plugin_block"));
        assert!(!proj.contains("future_surface"));
        assert!(!proj.contains("future_card"));

        // Block-only client cannot overwrite a layout containing opaque unknown nodes.
        assert!(
            daemon
                .dispatch(
                    &block_only,
                    Request::SetLayoutIfMatch {
                        json: proj,
                        expected_rev: rev,
                    }
                )
                .is_err()
        );

        // Full client still sees the opaque future node intact.
        let Response::Layout(Some(full_loaded)) =
            daemon.dispatch(&full, Request::GetLayout).unwrap()
        else {
            panic!("expected full layout");
        };
        assert!(full_loaded.contains("future_surface"));
        assert!(full_loaded.contains("future_card"));

        // Opaque-only client strips plugin blocks while keeping opaque nodes and floating refs.
        let (opaque_only, _orx) = make_desktop_app_client(&daemon);
        opaque_only.opaque_layout_nodes.store(true, Ordering::Relaxed);
        let Response::LayoutVersioned {
            json: Some(opaque_proj),
            rev: opaque_rev,
        } = daemon
            .dispatch(&opaque_only, Request::GetLayoutVersioned)
            .unwrap()
        else {
            panic!("expected LayoutVersioned for opaque-only client");
        };
        assert!(!opaque_proj.contains("plugin_block"));
        assert!(opaque_proj.contains("future_surface"));
        assert!(opaque_proj.contains("future_card"));
        // Still cannot overwrite while stored layout contains plugin blocks.
        assert!(
            daemon
                .dispatch(
                    &opaque_only,
                    Request::SetLayoutIfMatch {
                        json: opaque_proj,
                        expected_rev: opaque_rev,
                    }
                )
                .is_err()
        );

        // When stored layout has opaque nodes and no plugin blocks, opaque-only round-trips safely.
        let opaque_only_layout = serde_json::json!({
            "windows": [{
                "tabs": [{
                    "title": "Future",
                    "root": {
                        "type": "split",
                        "dir": "right",
                        "ratio": 0.5,
                        "first": { "type": "pane", "id": 1 },
                        "second": { "type": "future_surface", "id": "fut-2", "meta": 99 }
                    },
                    "focused": 1,
                    "floating_order": [{ "type": "future_card", "id": "fc-2" }]
                }]
            }]
        })
        .to_string();
        daemon
            .dispatch(
                &full,
                Request::SetLayout {
                    json: opaque_only_layout,
                },
            )
            .unwrap();
        let Response::LayoutVersioned {
            json: Some(seen),
            rev: seen_rev,
        } = daemon
            .dispatch(&opaque_only, Request::GetLayoutVersioned)
            .unwrap()
        else {
            panic!("expected LayoutVersioned");
        };
        let edited = seen.replace("\"Future\"", "\"Future Renamed\"");
        daemon
            .dispatch(
                &opaque_only,
                Request::SetLayoutIfMatch {
                    json: edited,
                    expected_rev: seen_rev,
                },
            )
            .unwrap();
        let Response::Layout(Some(after)) = daemon.dispatch(&full, Request::GetLayout).unwrap()
        else {
            panic!("expected full layout after opaque-only edit");
        };
        assert!(after.contains("Future Renamed"));
        assert!(after.contains("future_surface"));
        assert!(after.contains("future_card"));

        daemon.hangup_all_panes();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn web_block_capable_client_preserves_plugin_block_across_versioned_edit() {
        let dir = std::env::temp_dir().join(format!(
            "thurm-web-block-layout-edit-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let daemon = Daemon::new(
            Config::default(),
            dir.join("d.sock"),
            dir.join("state"),
            Arc::new(AtomicBool::new(false)),
        );
        let (web, _wrx) = make_desktop_app_client(&daemon);
        web.plugin_block_layout.store(true, Ordering::Relaxed);

        let pane = daemon
            .create_pane(thurm_proto::CreatePane::default(), None)
            .unwrap();
        let initial = serde_json::json!({
            "windows": [{
                "workspace": 1,
                "selected_tab": 0,
                "tabs": [{
                    "title": "Mixed",
                    "root": {
                        "type": "split",
                        "dir": "right",
                        "ratio": 0.5,
                        "first": { "type": "pane", "id": pane },
                        "second": {
                            "type": "plugin_block",
                            "id": "blk-w",
                            "plugin": "plugin:demo",
                            "kind": "board",
                            "title": "Board"
                        }
                    },
                    "focused": pane
                }]
            }]
        })
        .to_string();

        daemon
            .dispatch(&web, Request::SetLayout { json: initial })
            .unwrap();
        let Response::LayoutVersioned {
            json: Some(loaded),
            rev,
        } = daemon.dispatch(&web, Request::GetLayoutVersioned).unwrap()
        else {
            panic!("expected LayoutVersioned");
        };
        let mut parsed: Layout = serde_json::from_str(&loaded).unwrap();
        assert!(parsed.has_plugin_blocks());
        if let thurm_proto::LayoutNode::Split { ratio, .. } = &mut parsed.windows[0].tabs[0].root {
            *ratio = 0.65;
        }
        let updated = serde_json::to_string(&parsed).unwrap();
        let Response::LayoutUpdate { applied, .. } = daemon
            .dispatch(
                &web,
                Request::SetLayoutIfMatch {
                    json: updated,
                    expected_rev: rev,
                },
            )
            .unwrap()
        else {
            panic!("expected LayoutUpdate");
        };
        assert!(applied);
        let Response::Layout(Some(after)) = daemon.dispatch(&web, Request::GetLayout).unwrap()
        else {
            panic!("expected updated layout");
        };
        assert!(after.contains("blk-w"));
        assert!(after.contains("0.65"));

        daemon.hangup_all_panes();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pane_status_since_capability_negotiation() {
        let dir = std::env::temp_dir().join(format!(
            "thurm-pane-status-since-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let daemon = Daemon::new(
            Config::default(),
            dir.join("d.sock"),
            dir.join("state"),
            Arc::new(AtomicBool::new(false)),
        );
        let p = daemon
            .create_pane(
                CreatePane {
                    command: Some(vec!["cat".into()]),
                    ..Default::default()
                },
                None,
            )
            .unwrap();
        let expected_uid = daemon.pane(p).unwrap().state.lock().uid.clone().unwrap();
        let mut agent = agent(AgentStatus::NeedsInput, None);
        agent.updated_at_ms = Some(1_800_000_000_500);
        agent.status_since_ms = Some(1_800_000_000_100);
        {
            let pane_arc = daemon.pane(p).unwrap();
            let mut st = pane_arc.state.lock();
            st.info.agent = Some(agent);
        }

        // 1. Client with both CAP_AGENT_STATUS_SINCE and CAP_PANE_UID gets PaneStatus/PanesWithStatus with uid.
        let (status_uid, rx_status_uid) = daemon.add_client();
        let Response::Hello { capabilities, .. } = daemon
            .dispatch(
                &status_uid,
                Request::Hello {
                    version: PROTOCOL_VERSION,
                    client: "status-uid".into(),
                    ui: true,
                    capabilities: vec![
                        thurm_proto::CAP_PANE_UID.into(),
                        thurm_proto::CAP_AGENT_STATUS_SINCE.into(),
                    ],
                },
            )
            .unwrap()
        else {
            panic!("expected Response::Hello");
        };
        assert!(capabilities.iter().any(|c| c == thurm_proto::CAP_AGENT_STATUS_SINCE));
        assert!(capabilities.iter().any(|c| c == thurm_proto::CAP_PANE_UID));

        let Response::PanesWithStatus(list) =
            daemon.dispatch(&status_uid, Request::ListPanes).unwrap()
        else {
            panic!("expected Response::PanesWithStatus");
        };
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].info.id, p);
        assert_eq!(list[0].status_since_ms, Some(1_800_000_000_100));
        assert_eq!(list[0].updated_at_ms, Some(1_800_000_000_500));
        assert_eq!(list[0].uid.as_deref(), Some(expected_uid.as_str()));

        let Response::PaneStatus(single) = daemon
            .dispatch(&status_uid, Request::PaneInfo { pane: p })
            .unwrap()
        else {
            panic!("expected Response::PaneStatus");
        };
        assert_eq!(single.status_since_ms, Some(1_800_000_000_100));
        assert_eq!(single.uid.as_deref(), Some(expected_uid.as_str()));

        // 2. Client with CAP_AGENT_STATUS_SINCE alone receives PaneStatus with uid: None.
        let (status_only, _rx_status_only) = daemon.add_client();
        daemon
            .dispatch(
                &status_only,
                Request::Hello {
                    version: PROTOCOL_VERSION,
                    client: "status-only".into(),
                    ui: true,
                    capabilities: vec![thurm_proto::CAP_AGENT_STATUS_SINCE.into()],
                },
            )
            .unwrap();
        let Response::PaneStatus(no_uid) = daemon
            .dispatch(&status_only, Request::PaneInfo { pane: p })
            .unwrap()
        else {
            panic!("expected Response::PaneStatus");
        };
        assert_eq!(no_uid.status_since_ms, Some(1_800_000_000_100));
        assert_eq!(no_uid.uid, None);

        // 3. Client with only CAP_PANE_UID continues receiving PaneIdentity / PanesWithIdentity.
        let (uid_only, rx_uid_only) = daemon.add_client();
        daemon
            .dispatch(
                &uid_only,
                Request::Hello {
                    version: PROTOCOL_VERSION,
                    client: "uid-only".into(),
                    ui: true,
                    capabilities: vec![thurm_proto::CAP_PANE_UID.into()],
                },
            )
            .unwrap();
        assert!(matches!(
            daemon.dispatch(&uid_only, Request::ListPanes).unwrap(),
            Response::PanesWithIdentity(_)
        ));
        assert!(matches!(
            daemon.dispatch(&uid_only, Request::PaneInfo { pane: p }).unwrap(),
            Response::PaneIdentity(_)
        ));

        // 4. Broadcast routes Event::PaneStatus to status clients and Event::PaneIdentity to uid-only clients.
        let outgoing = {
            let pane_arc = daemon.pane(p).unwrap();
            let mut st = pane_arc.state.lock();
            Outgoing::pane_info(&mut st)
        };
        daemon.broadcast_outgoing(outgoing, true);
        match rx_status_uid.try_recv().unwrap() {
            ServerMessage::Event(Event::PaneStatus(ps)) => {
                assert_eq!(ps.info.id, p);
                assert_eq!(ps.status_since_ms, Some(1_800_000_000_100));
                assert_eq!(ps.uid.as_deref(), Some(expected_uid.as_str()));
            }
            other => panic!("expected Event::PaneStatus, got {other:?}"),
        }
        match rx_uid_only.try_recv().unwrap() {
            ServerMessage::Event(Event::PaneIdentity(pi)) => {
                assert_eq!(pi.info.id, p);
                assert_eq!(pi.uid, expected_uid);
            }
            other => panic!("expected Event::PaneIdentity, got {other:?}"),
        }

        // 5. Title-only Outgoing::pane_titles also routes as Event::PaneStatus to status clients.
        let title_outgoing = {
            let pane_arc = daemon.pane(p).unwrap();
            let mut st = pane_arc.state.lock();
            st.shell_title = Some("vim main.rs".into());
            Outgoing::pane_titles(&mut st)
        };
        daemon.broadcast_outgoing(title_outgoing, true);
        match rx_status_uid.try_recv().unwrap() {
            ServerMessage::Event(Event::PaneStatus(ps)) => {
                assert_eq!(ps.info.id, p);
                assert_eq!(ps.status_since_ms, Some(1_800_000_000_100));
                assert_eq!(ps.shell_title.as_deref(), Some("vim main.rs"));
            }
            other => panic!("expected title-only Event::PaneStatus, got {other:?}"),
        }
        match rx_uid_only.try_recv().unwrap() {
            ServerMessage::Event(Event::PaneIdentity(pi)) => {
                assert_eq!(pi.shell_title.as_deref(), Some("vim main.rs"));
            }
            other => panic!("expected title-only Event::PaneIdentity, got {other:?}"),
        }

        daemon.hangup_all_panes();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn command_lenses_builtin_plugin_lru_and_security_boundaries() {
        use serde_json::json;
        let dir = test_dir("command-lenses");
        let daemon = Daemon::new(
            Config::default(),
            dir.join("d.sock"),
            dir.join("state"),
            Arc::new(AtomicBool::new(false)),
        );

        let (local, local_rx) = daemon.add_client();
        local.ext.store(true, Ordering::Relaxed);
        local.ext_ui.store(true, Ordering::Relaxed);

        let (share_client, share_rx) = daemon.add_client();
        share_client.ext.store(true, Ordering::Relaxed);
        share_client
            .share_authenticated
            .store(true, Ordering::Release);
        *share_client.share_id.lock() = Some("share-123".into());

        let (remote, _remote_rx) = daemon.add_client();
        *remote.principal.lock() = Some(thurm_proto::Principal {
            kind: thurm_proto::PrincipalKind::Tailscale,
            display: "peer".into(),
            node: Some("peer.ts.net".into()),
            ..Default::default()
        });

        // Built-in catalog lists all 10 built-in lenses.
        let catalog = daemon
            .ext_call(&local, thurm_proto::ext::method::LENSES_LIST, json!({}))
            .unwrap();
        let arr = catalog.as_array().unwrap();
        assert_eq!(arr.len(), 10);

        let make_pane = || {
            let id = daemon
                .create_pane(
                    CreatePane {
                        command: Some(vec!["sh".into(), "-c".into(), "sleep 5".into()]),
                        ..Default::default()
                    },
                    None,
                )
                .expect("create_pane");
            daemon.pane(id).unwrap()
        };
        let eval_raw = |pane: &Arc<Pane>, block_id: u64, cmd: &str, exit: Option<i32>, raw: &str| {
            let lines = thurm_lens::normalize_lines(raw.as_bytes())
                .unwrap()
                .into_iter()
                .map(|l| thurm_term::BlockLensLine {
                    text: l.text,
                    links: l
                        .links
                        .into_iter()
                        .map(|lnk| thurm_term::BlockLensLink {
                            url: lnk.url,
                            start_col: lnk.start_col,
                            end_col: lnk.end_col,
                        })
                        .collect(),
                    tab_fields: l.tab_fields,
                })
                .collect();
            let epoch = pane.lens_epoch.load(Ordering::Acquire);
            daemon.evaluate_command_lens(
                pane,
                epoch,
                thurm_term::CommandLensSnapshot {
                    block_id,
                    command_line: Some(cmd.to_owned()),
                    exit_code: exit,
                    lines,
                },
            );
        };

        let p1 = make_pane();
        let p2 = make_pane();

        // Built-in evaluation stores view, broadcasts LENS_UPDATED to local, NOT share clients,
        // and blanks SGR 8 concealed text inside a recognized porcelain path (#63).
        eval_raw(
            &p1,
            10,
            "git status --short",
            Some(0),
            "M  src/\x1b[8mTOP_SECRET_TOKEN\x1b[28m_end.rs\n",
        );
        let views = daemon
            .ext_call(
                &local,
                thurm_proto::ext::method::LENSES_GET,
                json!({ "pane": p1.id, "block_id": 10 }),
            )
            .unwrap();
        let encoded = serde_json::to_string(&views).unwrap();
        assert!(encoded.contains("git.status"));
        assert!(encoded.contains("src/"));
        assert!(encoded.contains("_end.rs"));
        assert!(!encoded.contains("TOP_SECRET_TOKEN"));

        // Local received LENS_UPDATED; share client did NOT.
        let mut saw_local = false;
        while let Ok(msg) = local_rx.try_recv() {
            if let ServerMessage::Event(Event::Ext { name, .. }) = msg
                && name == thurm_proto::ext::notice::LENS_UPDATED
            {
                saw_local = true;
            }
        }
        assert!(saw_local, "local client should receive LENS_UPDATED");
        assert!(
            share_rx.try_recv().is_err(),
            "share client must never receive LENS_UPDATED"
        );

        // Share clients are rejected from all lens ext methods.
        for m in [
            thurm_proto::ext::method::LENSES_LIST,
            thurm_proto::ext::method::LENSES_GET,
            thurm_proto::ext::method::LENSES_DEFINE,
            thurm_proto::ext::method::LENSES_UNDEFINE,
            thurm_proto::ext::method::LENSES_RENDER,
        ] {
            assert!(
                daemon
                    .ext_call(&share_client, m, json!({ "pane": p1.id }))
                    .is_err(),
                "share client must be refused for {m}"
            );
        }

        // Tailnet caller may read list/get, cannot define/undefine/render.
        assert!(
            daemon
                .ext_call(&remote, thurm_proto::ext::method::LENSES_LIST, json!({}))
                .is_ok()
        );
        assert!(
            daemon
                .ext_call(
                    &remote,
                    thurm_proto::ext::method::LENSES_GET,
                    json!({ "pane": p1.id }),
                )
                .is_ok()
        );
        assert!(
            daemon
                .ext_call(
                    &remote,
                    thurm_proto::ext::method::LENSES_DEFINE,
                    json!({ "id": "x", "title": "X", "patterns": ["echo *"] }),
                )
                .is_err()
        );
        assert!(
            daemon
                .ext_call(
                    &remote,
                    thurm_proto::ext::method::LENSES_UNDEFINE,
                    json!({ "id": "x" }),
                )
                .is_err()
        );
        assert!(
            daemon
                .ext_call(
                    &remote,
                    thurm_proto::ext::method::LENSES_RENDER,
                    json!({ "pane": p1.id, "block_id": 10, "lens_id": "x", "nodes": [] }),
                )
                .is_err()
        );

        // LRU cap at 64 blocks per pane evicts oldest entries.
        for bid in 1..=70u64 {
            eval_raw(&p2, bid, "git status --short", Some(0), "M  a.rs\n");
        }
        let capped = daemon
            .ext_call(
                &local,
                thurm_proto::ext::method::LENSES_GET,
                json!({ "pane": p2.id }),
            )
            .unwrap();
        let capped_arr = capped.as_array().unwrap();
        assert_eq!(capped_arr.len(), thurm_proto::ext::LENS_MAX_VIEWS_PER_PANE);
        assert_eq!(capped_arr[0]["block_id"], 7);
        assert_eq!(capped_arr.last().unwrap()["block_id"], 70);

        // Drain earlier notices, then clear_pane_lenses clears cache and broadcasts LENS_CLEARED (#64).
        while local_rx.try_recv().is_ok() {}
        daemon.clear_pane_lenses(p2.id);
        let after_clear = daemon
            .ext_call(
                &local,
                thurm_proto::ext::method::LENSES_GET,
                json!({ "pane": p2.id }),
            )
            .unwrap();
        assert!(after_clear.as_array().unwrap().is_empty());
        let mut saw_cleared = false;
        while let Ok(msg) = local_rx.try_recv() {
            if let ServerMessage::Event(Event::Ext { name, payload }) = msg
                && name == thurm_proto::ext::notice::LENS_CLEARED
            {
                let v: serde_json::Value = serde_json::from_str(&payload).unwrap();
                if v["pane"] == p2.id && v["block_id"].is_null() {
                    saw_cleared = true;
                }
            }
        }
        assert!(saw_cleared, "local client must receive LENS_CLEARED for cleared pane");

        daemon.close_pane(p1.id);
        daemon.close_pane(p2.id);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn command_lenses_plugin_lifecycle_pending_auth_and_disconnect_cleanup() {
        use serde_json::json;
        let dir = test_dir("command-lenses-plugin-lifecycle");
        let daemon = Daemon::new(
            Config::default(),
            dir.join("d.sock"),
            dir.join("state"),
            Arc::new(AtomicBool::new(false)),
        );

        let (plugin, plugin_rx) = daemon.add_client();
        plugin.ext.store(true, Ordering::Relaxed);
        let (other, _other_rx) = daemon.add_client();
        other.ext.store(true, Ordering::Relaxed);
        let (viewer, viewer_rx) = daemon.add_client();
        viewer.ext_ui.store(true, Ordering::Relaxed);

        let pane = daemon
            .create_pane(
                CreatePane {
                    command: Some(vec!["sh".into(), "-c".into(), "sleep 5".into()]),
                    ..Default::default()
                },
                None,
            )
            .expect("create_pane");
        let pane_arc = daemon.pane(pane).unwrap();

        let eval_raw = |p: &Arc<Pane>, block_id: u64, cmd: &str, exit: Option<i32>, raw: &str| {
            let lines = thurm_lens::normalize_lines(raw.as_bytes())
                .unwrap()
                .into_iter()
                .map(|l| thurm_term::BlockLensLine {
                    text: l.text,
                    links: l
                        .links
                        .into_iter()
                        .map(|lnk| thurm_term::BlockLensLink {
                            url: lnk.url,
                            start_col: lnk.start_col,
                            end_col: lnk.end_col,
                        })
                        .collect(),
                    tab_fields: l.tab_fields,
                })
                .collect();
            let epoch = p.lens_epoch.load(Ordering::Acquire);
            daemon.evaluate_command_lens(
                p,
                epoch,
                thurm_term::CommandLensSnapshot {
                    block_id,
                    command_line: Some(cmd.to_owned()),
                    exit_code: exit,
                    lines,
                },
            );
        };

        // Define plugin lens and a decoy lens on `other`.
        daemon
            .ext_call(
                &plugin,
                thurm_proto::ext::method::LENSES_DEFINE,
                json!({
                    "id": "demo.custom",
                    "title": "Custom Lens",
                    "patterns": ["demo *"],
                    "priority": 100
                }),
            )
            .expect("define plugin lens");
        daemon
            .ext_call(
                &other,
                thurm_proto::ext::method::LENSES_DEFINE,
                json!({
                    "id": "demo.custom",
                    "title": "Forged Lens",
                    "patterns": ["never *"],
                    "priority": 1
                }),
            )
            .expect("define decoy lens");

        // Unsolicited render without pending dispatch must fail.
        assert!(
            daemon
                .ext_call(
                    &plugin,
                    thurm_proto::ext::method::LENSES_RENDER,
                    json!({
                        "pane": pane,
                        "block_id": 77,
                        "lens_id": "demo.custom",
                        "nodes": [{ "kind": "badge", "text": "unsolicited", "tone": "neutral" }]
                    }),
                )
                .is_err()
        );

        // Drain earlier notices, then evaluate command matching plugin lens with secret arg (#4).
        while plugin_rx.try_recv().is_ok() {}
        while viewer_rx.try_recv().is_ok() {}
        eval_raw(&pane_arc, 77, "demo status --token=SUPER_SECRET_ARG", Some(42), "row1\nrow2\n");

        // Owning plugin receives LENS_INVOKE_PARSE with exit_code=42 and executable basename only (#4).
        let mut saw_invoke = false;
        while let Ok(msg) = plugin_rx.try_recv() {
            if let ServerMessage::Event(Event::Ext { name, payload }) = msg
                && name == thurm_proto::ext::notice::LENS_INVOKE_PARSE
            {
                let params: serde_json::Value = serde_json::from_str(&payload).unwrap();
                assert_eq!(params["pane"], pane);
                assert_eq!(params["block_id"], 77);
                assert_eq!(params["lens_id"], "demo.custom");
                assert_eq!(params["exit_code"], 42);
                assert_eq!(params["command"], "demo");
                assert!(!payload.contains("SUPER_SECRET_ARG"));
                saw_invoke = true;
            }
        }
        assert!(saw_invoke, "plugin must receive LENS_INVOKE_PARSE");

        // Another client attempting to render the same (pane, block_id) must be rejected.
        assert!(
            daemon
                .ext_call(
                    &other,
                    thurm_proto::ext::method::LENSES_RENDER,
                    json!({
                        "pane": pane,
                        "block_id": 77,
                        "lens_id": "demo.custom",
                        "nodes": [{ "kind": "badge", "text": "forged", "tone": "danger" }]
                    }),
                )
                .is_err()
        );

        // Owning plugin's authorized render succeeds, preserves exit_code=42, and broadcasts LENS_UPDATED.
        let rendered = daemon
            .ext_call(
                &plugin,
                thurm_proto::ext::method::LENSES_RENDER,
                json!({
                    "pane": pane,
                    "block_id": 77,
                    "lens_id": "demo.custom",
                    "nodes": [{ "kind": "badge", "text": "ok", "tone": "success" }]
                }),
            )
            .expect("authorized render should succeed");
        assert_eq!(rendered["exit_code"], 42);

        let mut saw_updated = false;
        while let Ok(msg) = viewer_rx.try_recv() {
            if let ServerMessage::Event(Event::Ext { name, payload }) = msg
                && name == thurm_proto::ext::notice::LENS_UPDATED
            {
                let params: serde_json::Value = serde_json::from_str(&payload).unwrap();
                assert_eq!(params["pane"], pane);
                assert_eq!(params["block_id"], 77);
                assert_eq!(params["exit_code"], 42);
                saw_updated = true;
            }
        }
        assert!(saw_updated, "viewer must receive LENS_UPDATED");

        // Replaying the consumed (pane, block_id) must be rejected.
        assert!(
            daemon
                .ext_call(
                    &plugin,
                    thurm_proto::ext::method::LENSES_RENDER,
                    json!({
                        "pane": pane,
                        "block_id": 77,
                        "lens_id": "demo.custom",
                        "nodes": [{ "kind": "badge", "text": "replay", "tone": "neutral" }]
                    }),
                )
                .is_err()
        );

        // Disabling a lens invalidates pending jobs and rejects render (#2), and define reports enabled=false (#61).
        eval_raw(&pane_arc, 78, "demo run", Some(0), "line\n");
        {
            let mut cfg = daemon.config.write();
            cfg.terminal.disabled_lenses = vec!["demo.custom".into()];
        }
        daemon.ext_config_applied();
        assert!(
            daemon
                .ext_call(
                    &plugin,
                    thurm_proto::ext::method::LENSES_RENDER,
                    json!({
                        "pane": pane,
                        "block_id": 78,
                        "lens_id": "demo.custom",
                        "nodes": []
                    }),
                )
                .is_err()
        );
        let redefined = daemon
            .ext_call(
                &plugin,
                thurm_proto::ext::method::LENSES_DEFINE,
                json!({
                    "id": "demo.custom",
                    "title": "Custom Lens",
                    "patterns": ["demo *"]
                }),
            )
            .unwrap();
        assert_eq!(redefined["enabled"], false);
        let listed = daemon
            .ext_call(&viewer, thurm_proto::ext::method::LENSES_LIST, json!({}))
            .unwrap();
        let entry = listed
            .as_array()
            .unwrap()
            .iter()
            .find(|v| v["id"] == "demo.custom")
            .unwrap();
        assert_eq!(entry["enabled"], false);
        {
            let mut cfg = daemon.config.write();
            cfg.terminal.disabled_lenses.clear();
        }
        daemon.ext_config_applied();

        // Undefine clears pending dispatches for that lens.
        eval_raw(&pane_arc, 78, "demo run", Some(0), "line\n");
        let undef = daemon
            .ext_call(
                &plugin,
                thurm_proto::ext::method::LENSES_UNDEFINE,
                json!({ "id": "demo.custom" }),
            )
            .unwrap();
        assert_eq!(undef["removed"], true);
        assert!(
            daemon
                .ext_call(
                    &plugin,
                    thurm_proto::ext::method::LENSES_RENDER,
                    json!({
                        "pane": pane,
                        "block_id": 78,
                        "lens_id": "demo.custom",
                        "nodes": []
                    }),
                )
                .is_err()
        );

        // Disconnecting a client purges its lens definitions and pending dispatches.
        daemon
            .ext_call(
                &plugin,
                thurm_proto::ext::method::LENSES_DEFINE,
                json!({
                    "id": "demo.temp",
                    "title": "Temp",
                    "patterns": ["temp *"]
                }),
            )
            .unwrap();
        eval_raw(&pane_arc, 79, "temp go", Some(1), "hi\n");
        plugin.gone.store(true, Ordering::SeqCst);
        daemon.ext_client_gone(plugin.id);
        let list = daemon
            .ext_call(&viewer, thurm_proto::ext::method::LENSES_LIST, json!({}))
            .unwrap();
        assert!(
            !serde_json::to_string(&list).unwrap().contains("demo.temp"),
            "disconnected plugin lens must be removed"
        );
        // Define after disconnect must fail inside the lock check.
        assert!(
            daemon
                .ext_call(
                    &plugin,
                    thurm_proto::ext::method::LENSES_DEFINE,
                    json!({
                        "id": "demo.after",
                        "title": "After",
                        "patterns": ["after *"]
                    }),
                )
                .is_err()
        );

        // Stale epoch after Reset / pane close cannot repopulate cache (#1, #6).
        let stale_epoch = pane_arc.lens_epoch.load(Ordering::Acquire);
        daemon.dispatch(&viewer, Request::Reset { pane }).unwrap();
        eval_raw(&pane_arc, 80, "git status --short", Some(0), "M  a.rs\n");
        // Manually test stale epoch rejection:
        daemon.evaluate_command_lens(
            &pane_arc,
            stale_epoch,
            thurm_term::CommandLensSnapshot {
                block_id: 81,
                command_line: Some("git status --short".into()),
                exit_code: Some(0),
                lines: vec![thurm_term::BlockLensLine {
                    text: "M  stale.rs".into(),
                    links: Vec::new(),
                    tab_fields: Vec::new(),
                }],
            },
        );
        assert!(
            daemon
                .ext_call(
                    &viewer,
                    thurm_proto::ext::method::LENSES_GET,
                    json!({ "pane": pane, "block_id": 81 }),
                )
                .unwrap()
                .as_array()
                .unwrap()
                .is_empty()
        );

        // End-to-end pane close prevents subsequent commit and clears cache (#6).
        let closed_epoch = pane_arc.lens_epoch.load(Ordering::Acquire);
        daemon.close_pane(pane);
        daemon.evaluate_command_lens(
            &pane_arc,
            closed_epoch,
            thurm_term::CommandLensSnapshot {
                block_id: 82,
                command_line: Some("git status --short".into()),
                exit_code: Some(0),
                lines: vec![thurm_term::BlockLensLine {
                    text: "M  closed.rs".into(),
                    links: Vec::new(),
                    tab_fields: Vec::new(),
                }],
            },
        );
        assert!(
            daemon
                .ext_call(
                    &viewer,
                    thurm_proto::ext::method::LENSES_GET,
                    json!({ "pane": pane }),
                )
                .unwrap()
                .as_array()
                .unwrap()
                .is_empty()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn command_lenses_end_to_end_terminal_sgr8_blanking_and_alt_screen_suppression() {
        let mut term = thurm_term::Terminal::new(
            PaneSize {
                cols: 80,
                rows: 24,
                ..Default::default()
            },
            EngineConfig::default(),
        );
        term.set_lens_capture_enabled(true);

        // Normal finished block with SGR 8 concealed secret and visible/concealed OSC 8 links (#3, #52).
        term.advance(b"\x1b]133;A\x07$ \x1b]133;B\x07\x1b]633;E;git status --short\x07\x1b]133;C\x07\r\n");
        term.advance(
            b"M  src/a.rs\r\n\x1b]8;;https://example.com/ok\x07LINK\x1b]8;;\x07 secret=\x1b[8m\x1b]8;;https://example.com/secret\x07TOP_SECRET_123\x1b]8;;\x07\x1b[28m end\r\n\x1b]133;D;0\x07",
        );
        let events = term.drain_events();
        let snap = events
            .into_iter()
            .find_map(|e| match e {
                thurm_term::TermEvent::CommandLensReady(s) => Some(*s),
                _ => None,
            })
            .expect("normal finished block snapshot");
        assert!(snap.block_id > 0);
        assert_eq!(snap.command_line.as_deref(), Some("git status --short"));
        assert_eq!(snap.exit_code, Some(0));
        let joined: String = snap.lines.iter().map(|l| l.text.as_str()).collect::<Vec<_>>().join("\n");
        assert!(joined.contains("M  src/a.rs"));
        assert!(!joined.contains("TOP_SECRET_123"), "SGR 8 text must be blanked: {joined:?}");
        assert_eq!(snap.lines[1].links.len(), 1);
        assert_eq!(snap.lines[1].links[0].url, "https://example.com/ok");
        assert_eq!((snap.lines[1].links[0].start_col, snap.lines[1].links[0].end_col), (0, 4));

        // #50: Split alt-screen entry across PTY reads followed by exit in the second read.
        term.advance(b"\x1b]133;A\x07$ \x1b]133;B\x07\x1b]633;E;git log\x07\x1b]133;C\x07\r\n\x1b[?1049");
        term.advance(b"hALT PAGE\x1b[?1049l\x1b]133;D;0\x07");
        assert!(
            !term.drain_events().iter().any(|e| matches!(e, thurm_term::TermEvent::CommandLensReady(_))),
            "split alt-screen enter must suppress lens snapshot"
        );

        // #7 & #48: Primary-screen mouse reporting toggled on and off suppresses lens snapshot.
        term.advance(b"\x1b]133;A\x07$ \x1b]133;B\x07\x1b]633;E;git status\x07\x1b]133;C\x07\r\n");
        term.advance(b"\x1b[?1000h\x1b[?1000loutput\x1b]133;D;0\x07");
        assert!(
            !term.drain_events().iter().any(|e| matches!(e, thurm_term::TermEvent::CommandLensReady(_))),
            "primary-screen mouse reporting must suppress lens snapshot"
        );

        // #53: UTF-8 `Û?1049h` is printable text, NOT C1 CSI.
        term.advance(b"\x1b]133;A\x07$ \x1b]133;B\x07\x1b]633;E;git status\x07\x1b]133;C\x07\r\n");
        term.advance("\u{00db}?1049h\r\n\x1b]133;D;0\x07".as_bytes());
        assert!(
            term.drain_events().iter().any(|e| matches!(e, thurm_term::TermEvent::CommandLensReady(_))),
            "UTF-8 continuation byte 0x9b must not suppress lens snapshot"
        );

        // #8 & #51: Two complete commands in ONE PTY advance produce two distinct snapshots.
        term.advance(concat!(
            "\x1b]133;A\x07$ \x1b]133;B\x07\x1b]633;E;git status\x07\x1b]133;C\x07\r\nfirst\r\n\x1b]133;D;0\x07",
            "\x1b]133;A\x07$ \x1b]133;B\x07\x1b]633;E;git diff\x07\x1b]133;C\x07\r\nsecond\r\n\x1b]133;D;2\x07",
        ).as_bytes());
        let snaps: Vec<_> = term
            .drain_events()
            .into_iter()
            .filter_map(|e| match e {
                thurm_term::TermEvent::CommandLensReady(s) => Some(*s),
                _ => None,
            })
            .collect();
        assert_eq!(snaps.len(), 2);
        assert_eq!(snaps[0].command_line.as_deref(), Some("git status"));
        assert_eq!(snaps[0].exit_code, Some(0));
        assert_eq!(snaps[1].command_line.as_deref(), Some("git diff"));
        assert_eq!(snaps[1].exit_code, Some(2));
        assert_ne!(snaps[0].block_id, snaps[1].block_id);

        // #5 & #58: AttachSnapshot synchronizes daemon-authored block IDs onto a fresh client.
        let snap_bytes = term.capture_attach_snapshot().serialize();
        let mut client = thurm_term::Terminal::new(
            PaneSize {
                cols: 80,
                rows: 24,
                ..Default::default()
            },
            EngineConfig::default(),
        );
        client.replay(&snap_bytes);
        term.advance(b"\x1b]133;A\x07$ \x1b]133;B\x07\x1b]633;E;git log\x07\x1b]133;C\x07\r\nok\r\n\x1b]133;D;0\x07");
        client.advance(b"\x1b]133;A\x07$ \x1b]133;B\x07\x1b]633;E;git log\x07\x1b]133;C\x07\r\nok\r\n\x1b]133;D;0\x07");
        let daemon_last = term.command_blocks().last().unwrap().id;
        let client_blocks = client.command_blocks();
        let client_last = client_blocks.last().unwrap();
        assert_eq!(client_last.id, daemon_last);
        assert_eq!(client_last.daemon_id, Some(daemon_last));
    }

    #[test]
    fn kritika_round2_daemon_and_term_regressions() {
        use thurm_proto::ext::{method, notice};

        // 1. X10 mouse (?9h/?9l) and DEC keypad (?66h/?66l) suppress lens snapshots.
        let mut t = thurm_term::Terminal::new(
            PaneSize { cols: 80, rows: 24, ..Default::default() },
            EngineConfig::default(),
        );
        t.set_lens_capture_enabled(true);
        for seq in [
            b"\x1b[?9h\x1b[?9l".as_slice(),
            b"\x1b[?66h\x1b[?66l".as_slice(),
        ] {
            t.advance(b"\x1b]133;A\x07$ \x1b]133;B\x07\x1b]633;E;git status\x07\x1b]133;C\x07\r\n");
            t.advance(seq);
            t.advance(b"out\x1b]133;D;0\x07");
            assert!(
                !t.drain_events()
                    .iter()
                    .any(|e| matches!(e, thurm_term::TermEvent::CommandLensReady(_))),
                "interactive mode sequence {seq:?} must suppress lens snapshot"
            );
        }

        // 2. Escaped trailing space in OSC 633;E survives into lens snapshot command_line.
        t.advance(b"\x1b]133;A\x07$ \x1b]133;B\x07\x1b]633;E;rg pattern\\ \x07\x1b]133;C\x07\r\na.rs:1:pattern \r\n\x1b]133;D;0\x07");
        let snap = t
            .drain_events()
            .into_iter()
            .find_map(|e| match e {
                thurm_term::TermEvent::CommandLensReady(s) => Some(*s),
                _ => None,
            })
            .expect("escaped space lens snapshot");
        let norm = thurm_lens::normalize_command(snap.command_line.as_deref().unwrap()).unwrap();
        assert_eq!(norm.args, vec!["pattern "]);

        // 3. Reset boundary: whole vs split at RIS yields identical block IDs and drops pre-reset snapshots.
        let stream = concat!(
            "\x1b]133;A\x07$ \x1b]133;B\x07\x1b]633;E;git status\x07\x1b]133;C\x07\r\npre\r\n\x1b]133;D;0\x07",
            "\x1bc",
            "\x1b]133;A\x07$ \x1b]133;B\x07\x1b]633;E;git diff\x07\x1b]133;C\x07\r\npost\r\n",
        );
        let run_stream = |splits: &[usize]| {
            let mut term = thurm_term::Terminal::new(
                PaneSize { cols: 80, rows: 24, ..Default::default() },
                EngineConfig::default(),
            );
            term.set_lens_capture_enabled(true);
            let mut start = 0usize;
            for &end in splits {
                term.advance(&stream.as_bytes()[start..end]);
                start = end;
            }
            term.advance(&stream.as_bytes()[start..]);
            let ids: Vec<u64> = term.command_blocks().into_iter().map(|b| b.id).collect();
            let lens_cmds: Vec<Option<String>> = term
                .drain_events()
                .into_iter()
                .filter_map(|e| match e {
                    thurm_term::TermEvent::CommandLensReady(s) => Some(s.command_line),
                    _ => None,
                })
                .collect();
            (ids, lens_cmds)
        };
        let ris_pos = stream.find("\x1bc").unwrap();
        let whole = run_stream(&[]);
        let split = run_stream(&[ris_pos, ris_pos + 2]);
        assert_eq!(whole, split);
        assert!(whole.1.is_empty(), "pre-reset CommandLensReady must be dropped");

        // 4. Attach after running command scrolls prompt off screen preserves Running block ID.
        let mut d_term = thurm_term::Terminal::new(
            PaneSize { cols: 80, rows: 6, ..Default::default() },
            EngineConfig { scrollback: 100, ..Default::default() },
        );
        d_term.advance(b"\x1b]133;A\x07$ \x1b]133;B\x07\x1b]633;E;long\x07\x1b]133;C\x07\r\n");
        for i in 0..10 {
            d_term.advance(format!("line {i}\r\n").as_bytes());
        }
        let running_id = d_term.command_blocks().last().unwrap().id;
        let attach_bytes = d_term.capture_attach_snapshot().serialize();
        let mut c_term = thurm_term::Terminal::new(
            PaneSize { cols: 80, rows: 6, ..Default::default() },
            EngineConfig { scrollback: 100, ..Default::default() },
        );
        c_term.replay(&attach_bytes);
        d_term.advance(b"\x1b]133;D;0\x07");
        c_term.advance(b"\x1b]133;D;0\x07");
        let c_last = c_term.command_blocks().last().unwrap().clone();
        assert_eq!(c_last.id, running_id);
        assert_eq!(c_last.daemon_id, Some(running_id));
        assert_eq!(c_last.phase, thurm_term::BlockPhase::Finished);

        // 5. Attach with client retaining zero scrollback rebases anchors and drops discarded blocks.
        let mut hist_d = thurm_term::Terminal::new(
            PaneSize { cols: 80, rows: 5, ..Default::default() },
            EngineConfig { scrollback: 100, ..Default::default() },
        );
        hist_d.advance(b"\x1b]133;A\x07$ \x1b]133;B\x07old\r\n\x1b]133;C\x07old_out\r\n\x1b]133;D;0\x07");
        for i in 0..12 {
            hist_d.advance(format!("filler {i}\r\n").as_bytes());
        }
        hist_d.advance(b"\x1b]133;A\x07$ \x1b]133;B\x07new\r\n\x1b]133;C\x07new_out\r\n\x1b]133;D;0\x07");
        let d_new_id = hist_d.command_blocks().last().unwrap().id;
        let sb_bytes = hist_d.capture_attach_snapshot().serialize();
        let mut zero_c = thurm_term::Terminal::new(
            PaneSize { cols: 80, rows: 5, ..Default::default() },
            EngineConfig { scrollback: 0, ..Default::default() },
        );
        zero_c.replay(&sb_bytes);
        let c_blocks = zero_c.command_blocks();
        assert_eq!(c_blocks.len(), 1, "scrolled-off block must be dropped, not clamped");
        assert_eq!(c_blocks[0].id, d_new_id);
        assert_eq!(zero_c.block_output_text(c_blocks[0].id, 0).as_deref(), Some("new_out"));

        // 6. Inline output start column preserved across attach round-trip.
        let mut inl_d = thurm_term::Terminal::new(
            PaneSize { cols: 80, rows: 6, ..Default::default() },
            EngineConfig { scrollback: 50, ..Default::default() },
        );
        inl_d.advance(b"\x1b]133;A\x07$ \x1b]133;B\x07cmd \x1b]133;C\x07INLINE\x1b]133;D;0\x07");
        let inl_id = inl_d.command_blocks().last().unwrap().id;
        let before_txt = inl_d.block_output_text(inl_id, 0);
        let inl_bytes = inl_d.capture_attach_snapshot().serialize();
        let mut inl_c = thurm_term::Terminal::new(
            PaneSize { cols: 80, rows: 6, ..Default::default() },
            EngineConfig { scrollback: 50, ..Default::default() },
        );
        inl_c.replay(&inl_bytes);
        assert_eq!(inl_c.block_output_text(inl_id, 0), before_txt);
        assert_eq!(before_txt.as_deref(), Some("INLINE"));

        // 7. Hyperlink metadata byte/span budget bounds allocation while keeping plain text.
        let mut link_t = thurm_term::Terminal::new(
            PaneSize { cols: 80, rows: 40, ..Default::default() },
            EngineConfig { scrollback: 500, ..Default::default() },
        );
        link_t.set_lens_capture_enabled(true);
        let long_url = format!("https://example.com/{}", "a".repeat(1500));
        link_t.advance(b"\x1b]133;A\x07$ \x1b]133;B\x07\x1b]633;E;echo links\x07\x1b]133;C\x07\r\n");
        for i in 0..200 {
            link_t.advance(
                format!("\x1b]8;;{long_url}?i={i}\x07L{i}\x1b]8;;\x07\r\n").as_bytes(),
            );
        }
        link_t.advance(b"\x1b]133;D;0\x07");
        let link_snap = link_t
            .drain_events()
            .into_iter()
            .find_map(|e| match e {
                thurm_term::TermEvent::CommandLensReady(s) => Some(*s),
                _ => None,
            })
            .expect("hyperlink budget snapshot");
        let total_link_bytes: usize = link_snap
            .lines
            .iter()
            .flat_map(|l| &l.links)
            .map(|lnk| lnk.url.len())
            .sum();
        assert!(total_link_bytes <= 128 * 1024, "link bytes {total_link_bytes} exceeded cap");
        assert!(link_snap.lines.iter().any(|l| l.text == "L199"));

        // 8. Daemon PTY capture: 1-column tab boundaries preserved for gh.pr built-in lens.
        use serde_json::json;
        let dir = test_dir("kritika-r2-lenses");
        let daemon = Daemon::new(
            Config::default(),
            dir.join("d.sock"),
            dir.join("state"),
            Arc::new(AtomicBool::new(false)),
        );
        let (viewer, viewer_rx) = daemon.add_client();
        viewer.ext.store(true, Ordering::Relaxed);
        viewer.ext_ui.store(true, Ordering::Relaxed);
        let make_pane = || {
            let id = daemon
                .create_pane(
                    CreatePane {
                        command: Some(vec!["sh".into(), "-c".into(), "sleep 5".into()]),
                        ..Default::default()
                    },
                    None,
                )
                .unwrap();
            daemon.pane(id).unwrap()
        };
        let p1 = make_pane();
        daemon.parse_output(
            &p1,
            b"\x1b]133;A\x07$ \x1b]133;B\x07\x1b]633;E;gh pr list\x07\x1b]133;C\x07\r\n#424567\tOne two\tabcde\tCLOSED\r\n\x1b]133;D;0\x07",
            None,
        );
        let pr_views = daemon
            .ext_call(&viewer, method::LENSES_GET, json!({ "pane": p1.id }))
            .unwrap();
        let arr = pr_views.as_array().unwrap();
        assert_eq!(arr.len(), 1);
        let nodes = arr[0]["nodes"].as_array().unwrap();
        let cells = nodes[0]["rows"][0]["cells"].as_array().unwrap();
        assert_eq!(cells[0].as_str(), Some("#424567"));
        assert_eq!(cells[1].as_str(), Some("One two"));
        assert_eq!(cells[2].as_str(), Some("abcde"));
        assert_eq!(cells[3].as_str(), Some("CLOSED"));

        // 9. Same-slice finish + RIS reset drops deleted block from lenses.get and sends no update.
        while viewer_rx.try_recv().is_ok() {}
        let p2 = make_pane();
        daemon.parse_output(
            &p2,
            b"\x1b]133;A\x07$ \x1b]133;B\x07\x1b]633;E;git status\x07\x1b]133;C\x07\r\nM  a.rs\r\n\x1b]133;D;0\x07\x1bc",
            None,
        );
        let p2_views = daemon
            .ext_call(&viewer, method::LENSES_GET, json!({ "pane": p2.id }))
            .unwrap();
        assert!(p2_views.as_array().unwrap().is_empty());
        while let Ok(msg) = viewer_rx.try_recv() {
            if let ServerMessage::Event(Event::Ext { name, payload }) = msg {
                assert!(
                    !(name == notice::LENS_UPDATED
                        && payload.contains(&format!("\"pane\":{}", p2.id))),
                    "reset-in-same-slice must not emit LENS_UPDATED: {payload}"
                );
            }
        }

        // 10. Held pane accepts authorized pending LENSES_RENDER after process exit.
        let (plugin, _plugin_rx) = daemon.add_client();
        plugin.ext.store(true, Ordering::Relaxed);
        daemon
            .ext_call(
                &plugin,
                method::LENSES_DEFINE,
                json!({
                    "id": "custom.held",
                    "title": "Held",
                    "patterns": ["heldcmd"],
                }),
            )
            .unwrap();
        let p3 = make_pane();
        p3.state.lock().hold = true;
        daemon.parse_output(
            &p3,
            b"\x1b]133;A\x07$ \x1b]133;B\x07\x1b]633;E;heldcmd\x07\x1b]133;C\x07\r\nhello\r\n\x1b]133;D;0\x07",
            None,
        );
        let held_block_id = p3.state.lock().term.command_blocks().last().unwrap().id;
        p3.watch_lifecycle.retire();
        assert!(p3.lens_active(), "held pane remains lens_active after watch retirement");
        let rendered = daemon.ext_call(
            &plugin,
            method::LENSES_RENDER,
            json!({
                "pane": p3.id,
                "block_id": held_block_id,
                "lens_id": "custom.held",
                "title": "Held",
                "nodes": [{ "kind": "text", "text": "ok" }],
            }),
        );
        assert!(rendered.is_ok(), "held pane should accept pending render: {rendered:?}");

        // 11. Config disable via ext_config_applied rejects pending render.
        let p4 = make_pane();
        daemon.parse_output(
            &p4,
            b"\x1b]133;A\x07$ \x1b]133;B\x07\x1b]633;E;heldcmd\x07\x1b]133;C\x07\r\nhello\r\n\x1b]133;D;0\x07",
            None,
        );
        let p4_block_id = p4.state.lock().term.command_blocks().last().unwrap().id;
        daemon.config.write().terminal.disabled_lenses = vec!["custom.held".into()];
        daemon.ext_config_applied();
        let rejected = daemon.ext_call(
            &plugin,
            method::LENSES_RENDER,
            json!({
                "pane": p4.id,
                "block_id": p4_block_id,
                "lens_id": "custom.held",
                "title": "Held",
                "nodes": [{ "kind": "text", "text": "nope" }],
            }),
        );
        assert!(rejected.is_err(), "disabled lens must reject pending render");

        // Verify ext_config_applied serializes with lenses_notice_lock so an in-flight render or
        // dispatch cannot publish LENS_UPDATED after disable completes.
        {
            let guard = daemon.ext.lock_lenses_notice_for_test();
            let d_clone = Arc::clone(&daemon);
            let handle = std::thread::spawn(move || {
                d_clone.config.write().terminal.disabled_lenses = vec!["custom.held".into()];
                d_clone.ext_config_applied();
            });
            let start = Instant::now();
            while !daemon
                .config
                .read()
                .terminal
                .disabled_lenses
                .iter()
                .any(|d| d == "custom.held")
            {
                assert!(start.elapsed() < Duration::from_secs(2));
                std::thread::yield_now();
            }
            assert!(!handle.is_finished(), "ext_config_applied must hold lenses_notice_lock");
            drop(guard);
            handle.join().unwrap();
        }
        daemon.config.write().terminal.disabled_lenses.clear();
        daemon.ext_config_applied();

        // 12. Undoable close quarantines pane and bumps lens_epoch so stale commits fail after undo.
        let p5 = make_pane();
        p5.state.lock().hold = true;
        let stale_undo_epoch = p5.lens_epoch.load(Ordering::Acquire);
        let (undo_client, _undo_rx) = daemon.add_client();
        daemon
            .quarantine_panes_at(&undo_client, vec![p5.id], 30, Instant::now())
            .unwrap();
        assert!(!p5.lens_active());
        daemon
            .undo_close_at(&undo_client, Instant::now() + Duration::from_secs(1))
            .unwrap();
        assert!(p5.lens_active());
        daemon.evaluate_command_lens(
            &p5,
            stale_undo_epoch,
            thurm_term::CommandLensSnapshot {
                block_id: 901,
                command_line: Some("git status --short".into()),
                exit_code: Some(0),
                lines: vec![thurm_term::BlockLensLine {
                    text: "M  stale_undo.rs".into(),
                    links: Vec::new(),
                    tab_fields: Vec::new(),
                }],
            },
        );
        let p5_views = daemon
            .ext_call(&viewer, method::LENSES_GET, json!({ "pane": p5.id }))
            .unwrap();
        assert!(p5_views.as_array().unwrap().is_empty());

        // 13. Undoable close serializes with lenses_notice_lock so an admitted publication cannot
        // be overtaken by PaneClosed.
        let p6 = make_pane();
        p6.state.lock().hold = true;
        let p6_id = p6.id;
        let pre_q_epoch = p6.lens_epoch.load(Ordering::Acquire);
        let (q_client, q_rx) = daemon.add_client();
        let notice_guard = daemon.ext.lock_lenses_notice_for_test();
        let d_clone = Arc::clone(&daemon);
        let qc_clone = Arc::clone(&q_client);
        let q_handle = std::thread::spawn(move || {
            d_clone
                .quarantine_panes_at(&qc_clone, vec![p6_id], 30, Instant::now())
                .unwrap();
        });
        // Wait until the closer thread holds `p6.state` and is blocked on `lenses_notice_lock`
        // (using `try_lock` so we never invert the `pane.state -> lenses_notice_lock` order).
        let wait_start = Instant::now();
        while p6.state.try_lock().is_some() {
            assert!(wait_start.elapsed() < Duration::from_secs(2));
            std::thread::yield_now();
        }
        assert!(
            !q_handle.is_finished(),
            "quarantine_panes_at must wait for lenses_notice_lock"
        );
        assert!(
            !p6.lens_quarantined.load(Ordering::Acquire),
            "lens_quarantined must not flip before acquiring lenses_notice_lock"
        );
        let mut saw_early_close = false;
        while let Ok(msg) = q_rx.try_recv() {
            if matches!(
                msg,
                thurm_proto::ServerMessage::Event(thurm_proto::Event::PaneClosed { pane })
                    if pane == p6_id
            ) {
                saw_early_close = true;
            }
        }
        assert!(
            !saw_early_close,
            "PaneClosed must not be emitted before lenses_notice_lock is released"
        );
        drop(notice_guard);
        q_handle.join().unwrap();
        assert!(p6.lens_quarantined.load(Ordering::Acquire));
        assert!(p6.lens_epoch.load(Ordering::Acquire) > pre_q_epoch);

        for id in [p1.id, p2.id, p3.id, p4.id, p5.id] {
            daemon.close_pane(id);
        }
        daemon.drain_undo_quarantine();
        daemon.hangup_all_panes();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn mixed_owner_and_share_attach_redacts_active_command_label_only_for_guest() {
        use base64::Engine;
        let dir = test_dir("mixed-share-attach");
        let daemon = Daemon::new(
            Config::default(),
            dir.join("d.sock"),
            dir.join("state"),
            Arc::new(AtomicBool::new(false)),
        );
        let pane_id = daemon
            .create_pane(
                CreatePane {
                    command: Some(vec!["/bin/cat".into()]),
                    ..Default::default()
                },
                None,
            )
            .unwrap();
        let pane = daemon.pane(pane_id).unwrap();

        let secret = "SHARE_ATTACH_SECRET_42";
        let cmd = format!("curl --header Bearer:{secret}");
        let encoded = base64::engine::general_purpose::STANDARD.encode(&cmd);
        let stream = format!("\x1b]133;A\x07$ \x1b]133;B\x07\x1b]633;E;{cmd}\x07\r\n\x1b]133;C\x07ok\r\n");
        daemon.parse_output(&pane, stream.as_bytes(), None);

        let (owner, owner_rx) = daemon.add_client();
        let (guest, guest_rx) = daemon.add_client();
        guest.share_authenticated.store(true, Ordering::Release);
        guest.share_pending.store(false, Ordering::Release);
        *guest.share_scope.lock() = Some(thurm_proto::ShareScope::Pane(pane_id));
        guest.share_allowed_panes.lock().insert(pane_id);

        let pending = pane
            .state
            .lock()
            .prepare_attach(&pane, vec![(owner.clone(), false), (guest.clone(), false)])
            .expect("pending attach");
        pending.commit();

        let mut owner_bytes = Vec::new();
        while let Ok(msg) = owner_rx.try_recv() {
            match msg {
                ServerMessage::Event(Event::Attach { state, .. }) => {
                    owner_bytes.extend_from_slice(&state)
                }
                ServerMessage::Event(Event::AttachChunk { data, .. }) => {
                    owner_bytes.extend_from_slice(&data)
                }
                _ => {}
            }
        }
        let mut guest_bytes = Vec::new();
        while let Ok(msg) = guest_rx.try_recv() {
            match msg {
                ServerMessage::Event(Event::Attach { state, .. }) => {
                    guest_bytes.extend_from_slice(&state)
                }
                ServerMessage::Event(Event::AttachChunk { data, .. }) => {
                    guest_bytes.extend_from_slice(&data)
                }
                _ => {}
            }
        }
        let owner_str = String::from_utf8_lossy(&owner_bytes);
        let guest_str = String::from_utf8_lossy(&guest_bytes);
        assert!(owner_str.contains(&encoded), "owner receives full command label");
        assert!(!guest_str.contains(&encoded), "guest must not receive encoded label");
        assert!(!guest_str.contains(secret), "guest must not receive secret argument");
        assert!(guest_str.contains("block_active="), "guest retains active block metadata");

        daemon.hangup_all_panes();
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn drain_attach_bytes(rx: &ClientReceiver) -> Vec<Vec<u8>> {
        let mut attaches = Vec::new();
        let mut chunked: Vec<u8> = Vec::new();
        let mut saw_chunk = false;
        while let Ok(msg) = rx.try_recv() {
            match msg {
                ServerMessage::Event(Event::Attach { state, .. }) => attaches.push(state),
                ServerMessage::Event(Event::AttachChunk {
                    data, seq, total, ..
                }) => {
                    saw_chunk = true;
                    chunked.extend_from_slice(&data);
                    if seq + 1 == total {
                        attaches.push(std::mem::take(&mut chunked));
                        saw_chunk = false;
                    }
                }
                _ => {}
            }
        }
        if saw_chunk {
            attaches.push(chunked);
        }
        attaches
    }

    #[test]
    fn attach_redaction_waits_for_share_transition_lock_before_selecting_snapshot() {
        use base64::Engine;
        let dir = test_dir("attach-redaction-lock");
        let daemon = Daemon::new(
            Config::default(),
            dir.join("d.sock"),
            dir.join("state"),
            Arc::new(AtomicBool::new(false)),
        );
        let pane_id = daemon
            .create_pane(
                CreatePane {
                    command: Some(vec!["/bin/cat".into()]),
                    ..Default::default()
                },
                None,
            )
            .unwrap();
        let pane = daemon.pane(pane_id).unwrap();

        let secret = "LOCK_GUARD_SECRET_88";
        let cmd = format!("curl --header Bearer:{secret}");
        let encoded = base64::engine::general_purpose::STANDARD.encode(&cmd);
        let stream = format!("\x1b]133;A\x07$ \x1b]133;B\x07\x1b]633;E;{cmd}\x07\r\n\x1b]133;C\x07ok\r\n");
        daemon.parse_output(&pane, stream.as_bytes(), None);

        let (client, rx) = daemon.add_client();
        let pending = pane
            .state
            .lock()
            .prepare_attach(&pane, vec![(client.clone(), false)])
            .expect("pending attach");

        // Hold share_transition_lock while the commit worker finishes serialization and enters
        // the per-client guard. Transition the client to share before releasing the lock so the
        // worker must observe the authenticated share role and never send the owner snapshot.
        let (serialized_tx, serialized_rx) = std::sync::mpsc::channel();
        let guard = client.share_transition_lock.lock();
        let worker = std::thread::spawn(move || {
            pending.commit_with_hook(|attempt| {
                if attempt == 0 {
                    let _ = serialized_tx.send(());
                }
            });
        });
        serialized_rx.recv().expect("attempt 0 serialized");
        // Publish share auth while holding share_transition_lock (matching authenticate_share).
        client.sanitize_for_share();
        *client.share_scope.lock() = Some(thurm_proto::ShareScope::Pane(pane_id));
        client.share_allowed_panes.lock().insert(pane_id);
        client.share_authenticated.store(true, Ordering::Release);
        client.share_pending.store(false, Ordering::Release);
        // No attach event may have been enqueued while the guard was held.
        assert!(drain_attach_bytes(&rx).is_empty());
        drop(guard);
        worker.join().expect("commit worker");

        let attaches = drain_attach_bytes(&rx);
        assert_eq!(attaches.len(), 1, "exactly one redacted attach emitted");
        let s = String::from_utf8_lossy(&attaches[0]);
        assert!(!s.is_empty(), "attach must not be empty");
        assert!(!s.contains(&encoded), "guest must not receive encoded label");
        assert!(!s.contains(secret), "guest must not receive raw secret");
        assert!(s.contains("block_active="), "guest retains active block metadata");

        daemon.hangup_all_panes();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn attach_redaction_retries_when_owner_reclassifies_to_guest_during_serialization() {
        use base64::Engine;
        let dir = test_dir("attach-reclassify-retry");
        let daemon = Daemon::new(
            Config::default(),
            dir.join("d.sock"),
            dir.join("state"),
            Arc::new(AtomicBool::new(false)),
        );
        let pane_id = daemon
            .create_pane(
                CreatePane {
                    command: Some(vec!["/bin/cat".into()]),
                    ..Default::default()
                },
                None,
            )
            .unwrap();
        let pane = daemon.pane(pane_id).unwrap();

        let secret = "RECLASSIFY_SECRET_19";
        let cmd = format!("curl --token {secret}");
        let encoded = base64::engine::general_purpose::STANDARD.encode(&cmd);
        let stream = format!("\x1b]133;A\x07$ \x1b]133;B\x07\x1b]633;E;{cmd}\x07\r\n\x1b]133;C\x07initial\r\n");
        daemon.parse_output(&pane, stream.as_bytes(), None);

        let (client, rx) = daemon.add_client();
        let pending = pane
            .state
            .lock()
            .prepare_attach(&pane, vec![(client.clone(), false)])
            .expect("pending attach");

        let mut attempts = 0usize;
        pending.commit_with_hook(|attempt| {
            attempts += 1;
            if attempt == 0 {
                // Simulate output arriving during off-lock serialization, followed by the client
                // authenticating as a share guest before commit acquires pane.state.
                daemon.parse_output(&pane, b"buffered-mid-attach\r\n", None);
                let _g = client.share_transition_lock.lock();
                client.sanitize_for_share();
                *client.share_scope.lock() = Some(thurm_proto::ShareScope::Pane(pane_id));
                client.share_allowed_panes.lock().insert(pane_id);
                client.share_authenticated.store(true, Ordering::Release);
                client.share_pending.store(false, Ordering::Release);
            }
        });

        assert_eq!(attempts, 2, "owner-to-guest transition triggers fresh share retry");
        let attaches = drain_attach_bytes(&rx);
        assert_eq!(attaches.len(), 1, "single redacted attach delivered on retry");
        let s = String::from_utf8_lossy(&attaches[0]);
        assert!(!s.is_empty(), "attach must not be empty");
        assert!(!s.contains(&encoded), "guest must not receive encoded label");
        assert!(!s.contains(secret), "guest must not receive raw secret");
        assert!(s.contains("block_active="), "guest retains active block metadata");
        assert!(
            s.contains("buffered-mid-attach"),
            "retry snapshot preserves output that arrived during attempt 0"
        );
        assert!(matches!(
            pane.state.lock().subscribers.get(&client.id).map(|s| &s.state),
            Some(SubState::Active)
        ));

        daemon.hangup_all_panes();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn attach_redaction_mixed_batch_reclassifying_owner_still_attaches_later_guest() {
        use base64::Engine;
        let dir = test_dir("attach-mixed-reclassify");
        let daemon = Daemon::new(
            Config::default(),
            dir.join("d.sock"),
            dir.join("state"),
            Arc::new(AtomicBool::new(false)),
        );
        let pane_id = daemon
            .create_pane(
                CreatePane {
                    command: Some(vec!["/bin/cat".into()]),
                    ..Default::default()
                },
                None,
            )
            .unwrap();
        let pane = daemon.pane(pane_id).unwrap();

        let secret = "MIXED_RECLASSIFY_SECRET_55";
        let cmd = format!("curl --token {secret}");
        let encoded = base64::engine::general_purpose::STANDARD.encode(&cmd);
        let stream = format!("\x1b]133;A\x07$ \x1b]133;B\x07\x1b]633;E;{cmd}\x07\r\n\x1b]133;C\x07ok\r\n");
        daemon.parse_output(&pane, stream.as_bytes(), None);

        let (first, first_rx) = daemon.add_client();
        let (guest2, guest2_rx) = daemon.add_client();
        guest2.share_authenticated.store(true, Ordering::Release);
        guest2.share_pending.store(false, Ordering::Release);
        *guest2.share_scope.lock() = Some(thurm_proto::ShareScope::Pane(pane_id));
        guest2.share_allowed_panes.lock().insert(pane_id);

        let pending = pane
            .state
            .lock()
            .prepare_attach(&pane, vec![(first.clone(), false), (guest2.clone(), false)])
            .expect("pending attach");

        pending.commit_with_hook(|attempt| {
            if attempt == 0 {
                let _g = first.share_transition_lock.lock();
                first.sanitize_for_share();
                *first.share_scope.lock() = Some(thurm_proto::ShareScope::Pane(pane_id));
                first.share_allowed_panes.lock().insert(pane_id);
                first.share_authenticated.store(true, Ordering::Release);
                first.share_pending.store(false, Ordering::Release);
            }
        });

        for (label, rx) in [("reclassified-first", &first_rx), ("later-guest", &guest2_rx)] {
            let attaches = drain_attach_bytes(rx);
            assert_eq!(attaches.len(), 1, "{label} receives one attach");
            let s = String::from_utf8_lossy(&attaches[0]);
            assert!(!s.is_empty(), "{label} attach must not be empty");
            assert!(!s.contains(&encoded), "{label} must not receive encoded label");
            assert!(!s.contains(secret), "{label} must not receive raw secret");
            assert!(
                s.contains("block_active="),
                "{label} retains active block metadata"
            );
        }

        daemon.hangup_all_panes();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
