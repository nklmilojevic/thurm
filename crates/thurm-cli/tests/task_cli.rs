use std::collections::HashMap;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use thurm_proto::{
    AgentItem, AgentItemKind, AgentPromptOutcome, AgentState, AgentStatus, AgentStreamSnapshot,
    CAPABILITIES, CAP_ACTIVE_SIZE, CAP_GIT_DIFF, Envelope, GitCommitInfo, GitDiff, GitDiffFile,
    GitDiffScope, GitFileStatus, LAYOUT_NO_WINDOW, PaneInfo, Request, Response, ServerMessage,
    SplitDir, TodoGroup, TodoItem, TodoList, TodoListKey, TodoStatus, UiCommand, codec,
};

struct TempFixture {
    dir: PathBuf,
    repo: PathBuf,
    state_dir: PathBuf,
    config_dir: PathBuf,
    socket: PathBuf,
}

impl TempFixture {
    fn new(name: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "thurm-task-cli-{name}-{}-{id}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let repo = dir.join("repo");
        let state_dir = dir.join("state");
        let config_dir = dir.join("config");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(&state_dir).unwrap();
        std::fs::create_dir_all(&config_dir).unwrap();
        let socket = dir.join("daemon.sock");

        git(&repo, &["init", "-q", "-b", "main"]);
        git(&repo, &["config", "user.name", "Tester"]);
        git(&repo, &["config", "user.email", "tester@example.org"]);
        std::fs::write(repo.join("README.md"), "hello\n").unwrap();
        git(&repo, &["add", "README.md"]);
        git(&repo, &["commit", "-q", "-m", "initial commit"]);

        Self {
            dir,
            repo,
            state_dir,
            config_dir,
            socket,
        }
    }

    fn thurm(&self) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_thurm"));
        cmd.env("THURM_SOCKET", &self.socket)
            .env("THURM_STATE_DIR", &self.state_dir)
            .env("THURM_CONFIG_DIR", &self.config_dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env_remove("THURM_PANE_ID");
        cmd
    }
}

impl Drop for TempFixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "Tester")
        .env("GIT_AUTHOR_EMAIL", "tester@example.org")
        .env("GIT_COMMITTER_NAME", "Tester")
        .env("GIT_COMMITTER_EMAIL", "tester@example.org")
        .output()
        .expect("git");
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

fn spawn_single_conn_daemon(
    socket: &Path,
    caps: Vec<String>,
    handler: impl Fn(&Request, &mut Vec<Request>) -> Result<Response, String> + Send + 'static,
) -> std::thread::JoinHandle<Vec<Request>> {
    let listener = UnixListener::bind(socket).unwrap();
    std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let mut log = Vec::new();
        while let Ok(Some(env)) = codec::read_message::<_, Envelope>(&mut stream) {
            let result = match &env.request {
                Request::Hello { .. } => Ok(Response::Hello {
                    version: thurm_proto::PROTOCOL_VERSION,
                    daemon_pid: std::process::id(),
                    restored: false,
                    build: thurm_proto::BUILD.into(),
                    capabilities: caps.clone(),
                }),
                req => {
                    let res = handler(req, &mut log);
                    log.push(req.clone());
                    res
                }
            };
            if codec::write_message(&mut stream, &ServerMessage::Response { id: env.id, result })
                .is_err()
            {
                break;
            }
        }
        log
    })
}

fn all_caps() -> Vec<String> {
    CAPABILITIES.iter().map(|c| (*c).to_owned()).collect()
}

#[test]
fn task_new_list_diff_merge_cleanup_e2e_with_prompt_retry_and_secret_filter() {
    let f = TempFixture::new("e2e");
    let srv = spawn_single_conn_daemon(&f.socket, all_caps(), |req, log| match req {
        Request::CreatePane(_) => Ok(Response::PaneCreated { pane: 101 }),
        Request::Ui(UiCommand::Open { .. }) => Err(LAYOUT_NO_WINDOW.into()),
        Request::AgentPrompt { .. } => {
            let attempts = log
                .iter()
                .filter(|r| matches!(r, Request::AgentPrompt { .. }))
                .count();
            match attempts {
                0 => Err("the foreground process is a shell, not an agent".into()),
                1 => Err("no agent is running in this pane".into()),
                _ => Ok(Response::AgentPrompt(AgentPromptOutcome::Submitted)),
            }
        }
        other => panic!("unexpected daemon request: {other:?}"),
    });

    let out = f
        .thurm()
        .args([
            "--json",
            "task",
            "new",
            "--preset",
            "codex",
            "--branch",
            "agent/e2e",
            "--backend",
            "git-worktree",
            "--path",
            f.repo.to_str().unwrap(),
            "--prompt",
            "Implement feature",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let created_json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(created_json["pane"], 101);
    assert_eq!(created_json["prompt_outcome"], "Submitted");
    let task_id = created_json["task"]["id"].as_str().unwrap().to_owned();
    let wt_path = PathBuf::from(created_json["task"]["worktree"].as_str().unwrap());
    assert!(wt_path.is_dir());

    let reqs = srv.join().unwrap();
    assert!(reqs.iter().any(|r| matches!(
        r,
        Request::CreatePane(cp)
            if cp.cwd.as_deref() == Some(wt_path.to_str().unwrap())
                && cp.agent_preset.as_deref() == Some("codex")
    )));
    assert_eq!(
        reqs.iter()
            .filter(|r| matches!(r, Request::AgentPrompt { .. }))
            .count(),
        3,
        "must retry transient startup errors"
    );

    // `thurm task ls` (alias) and `--json` list without daemon running.
    let list_out = f.thurm().args(["--json", "task", "ls"]).output().unwrap();
    assert!(list_out.status.success());
    let tasks: serde_json::Value = serde_json::from_slice(&list_out.stdout).unwrap();
    assert_eq!(tasks.as_array().unwrap().len(), 1);
    assert_eq!(tasks[0]["pane"], 101);

    // Modify file + drop secret `.env.local` in worktree -> diff excludes secret!
    std::fs::write(wt_path.join("README.md"), "hello\nfeature\n").unwrap();
    std::fs::write(wt_path.join(".env.local"), "SECRET=supersecret\n").unwrap();

    let diff_out = f
        .thurm()
        .args(["--json", "task", "diff", &task_id])
        .output()
        .unwrap();
    assert!(diff_out.status.success());
    let diff_json: serde_json::Value = serde_json::from_slice(&diff_out.stdout).unwrap();
    assert_eq!(diff_json["dirty"], true);
    let files = diff_json["diff"]["files"].as_array().unwrap();
    assert!(files.iter().any(|x| x["path"] == "README.md"));
    assert!(
        !files.iter().any(|x| x["path"] == ".env.local"),
        "secret leaked in task diff: {diff_json}"
    );

    let stat_out = f
        .thurm()
        .args(["task", "diff", &task_id, "--stat"])
        .output()
        .unwrap();
    assert!(stat_out.status.success());
    let stat_text = String::from_utf8_lossy(&stat_out.stdout);
    assert!(stat_text.contains("README.md"), "{stat_text}");
    assert!(!stat_text.contains("@@ "), "{stat_text}");

    // Clean secret, commit, then merge with `--strategy squash --cleanup`.
    std::fs::remove_file(wt_path.join(".env.local")).unwrap();
    git(&wt_path, &["commit", "-qam", "feature commit"]);

    let merge_out = f
        .thurm()
        .args([
            "--json",
            "task",
            "merge",
            &task_id,
            "--strategy",
            "squash",
            "--cleanup",
        ])
        .output()
        .unwrap();
    assert!(
        merge_out.status.success(),
        "merge failed: {}",
        String::from_utf8_lossy(&merge_out.stderr)
    );
    let merge_json: serde_json::Value = serde_json::from_slice(&merge_out.stdout).unwrap();
    assert_eq!(merge_json["merge"]["merged"], true);
    assert!(merge_json["cleanup"].is_object());
    assert!(!wt_path.exists());
    assert_eq!(
        std::fs::read_to_string(f.repo.join("README.md")).unwrap(),
        "hello\nfeature\n"
    );

    let list_after = f.thurm().args(["--json", "task", "list"]).output().unwrap();
    let tasks_after: serde_json::Value = serde_json::from_slice(&list_after.stdout).unwrap();
    assert!(tasks_after.as_array().unwrap().is_empty());
}

#[test]
fn task_new_enforces_trust_gate_and_fails_fast_on_fatal_prompt_errors() {
    let f = TempFixture::new("trust-and-fatal");
    std::fs::write(
        f.repo.join(".thurm.toml"),
        "[task]\nsetup = [\"touch .setup-marker\"]\nteardown = [\"touch .teardown-marker\"]\n",
    )
    .unwrap();

    // 1. Untrusted `.thurm.toml` fails BEFORE connecting or creating any worktree (no daemon listening).
    let out = f
        .thurm()
        .args([
            "task",
            "new",
            "--backend",
            "git-worktree",
            "--path",
            f.repo.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("not trusted"), "{stderr}");
    assert!(!f.state_dir.join("worktrees").exists());

    // 2. `--no-setup` succeeds without recording trust; cleanup `--no-teardown` works.
    let srv_nosetup = spawn_single_conn_daemon(&f.socket, all_caps(), |req, _| match req {
        Request::CreatePane(_) => Ok(Response::PaneCreated { pane: 11 }),
        Request::Ui(_) => Err(LAYOUT_NO_WINDOW.into()),
        _ => Ok(Response::Ok),
    });
    let out = f
        .thurm()
        .args([
            "--json",
            "task",
            "new",
            "--backend",
            "git-worktree",
            "--no-setup",
            "--path",
            f.repo.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let rec: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let tid = rec["task"]["id"].as_str().unwrap().to_owned();
    let wt = PathBuf::from(rec["task"]["worktree"].as_str().unwrap());
    assert!(!wt.join(".setup-marker").exists());
    let _ = srv_nosetup.join().unwrap();

    // Cleanup without --no-teardown or --force fails closed (untrusted teardown).
    let td_fail = f.thurm().args(["task", "cleanup", &tid]).output().unwrap();
    assert!(!td_fail.status.success());
    assert!(String::from_utf8_lossy(&td_fail.stderr).contains("untrusted"));
    // Cleanup with --no-teardown succeeds.
    let td_ok = f
        .thurm()
        .args(["task", "cleanup", &tid, "--no-teardown"])
        .output()
        .unwrap();
    assert!(td_ok.status.success());

    // 3. `--trust` runs setup, and fatal prompt errors fail fast (only 1 AgentPrompt attempt!).
    for (idx, fatal_msg) in [
        "the agent needs input; answer its request first",
        "an agent prompt is already pending",
    ]
    .into_iter()
    .enumerate()
    {
        let _ = std::fs::remove_file(&f.socket);
        let msg = fatal_msg.to_owned();
        let srv_fatal = spawn_single_conn_daemon(&f.socket, all_caps(), move |req, _| match req {
            Request::CreatePane(_) => Ok(Response::PaneCreated {
                pane: 20 + idx as u64,
            }),
            Request::Ui(_) => Err(LAYOUT_NO_WINDOW.into()),
            Request::AgentPrompt { .. } => Err(msg.clone()),
            _ => Ok(Response::Ok),
        });

        let out = f
            .thurm()
            .args([
                "task",
                "new",
                "--preset",
                "claude",
                "--backend",
                "git-worktree",
                "--trust",
                "--path",
                f.repo.to_str().unwrap(),
                "--prompt",
                "Do work",
            ])
            .output()
            .unwrap();
        assert!(!out.status.success(), "fatal error must exit non-zero");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains(fatal_msg), "{stderr}");

        let reqs = srv_fatal.join().unwrap();
        assert_eq!(
            reqs.iter()
                .filter(|r| matches!(r, Request::AgentPrompt { .. }))
                .count(),
            1,
            "fatal prompt error must fail fast without retrying: {fatal_msg}"
        );
    }
}

#[test]
fn task_compare_creates_parallel_worktrees_with_open_split_equalize_and_no_agent_wall() {
    let f = TempFixture::new("compare");

    // 1. Reject fewer than 2 presets before creating any worktree.
    let bad = f
        .thurm()
        .args([
            "task",
            "compare",
            "--presets",
            "claude",
            "--path",
            f.repo.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(!bad.status.success());
    assert!(String::from_utf8_lossy(&bad.stderr).contains("2 or 3 presets"));

    // 2. Compare 3 presets in parallel worktrees.
    let next_pane = Arc::new(AtomicU64::new(300));
    let prompt_attempts: Arc<Mutex<HashMap<u64, usize>>> = Arc::new(Mutex::new(HashMap::new()));
    let next_pane_srv = Arc::clone(&next_pane);
    let attempts_srv = Arc::clone(&prompt_attempts);

    let srv = spawn_single_conn_daemon(&f.socket, all_caps(), move |req, _| match req {
        Request::CreatePane(_) => {
            let p = next_pane_srv.fetch_add(1, Ordering::Relaxed);
            Ok(Response::PaneCreated { pane: p })
        }
        Request::Ui(UiCommand::AgentWall { .. }) => {
            panic!("compare must NOT call AgentWall")
        }
        Request::Ui(_) => Err(LAYOUT_NO_WINDOW.into()),
        Request::AgentPrompt { pane, .. } => {
            let mut map = attempts_srv.lock().unwrap();
            let count = map.entry(*pane).or_insert(0);
            *count += 1;
            if *count == 1 {
                Err("pane is not ready for an agent prompt".into())
            } else {
                Ok(Response::AgentPrompt(AgentPromptOutcome::Submitted))
            }
        }
        other => panic!("unexpected request: {other:?}"),
    });

    let out = f
        .thurm()
        .args([
            "--json",
            "task",
            "compare",
            "--presets",
            "claude,codex,pi",
            "--backend",
            "cow",
            "--path",
            f.repo.to_str().unwrap(),
            "--prompt",
            "Solve task",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let group = json["compare_group"].as_str().unwrap();
    assert!(group.starts_with("arena-"), "{group}");
    let candidates = json["candidates"].as_array().unwrap();
    assert_eq!(candidates.len(), 3);
    assert_eq!(candidates[0]["pane"], 300);
    assert_eq!(candidates[1]["pane"], 301);
    assert_eq!(candidates[2]["pane"], 302);
    for c in candidates {
        assert_eq!(c["task"]["compare_group"], group);
        assert_eq!(c["task"]["backend"], "apfs-cow");
        assert_eq!(c["prompt_outcome"], "Submitted");
        assert!(Path::new(c["task"]["worktree"].as_str().unwrap()).is_dir());
    }

    let reqs = srv.join().unwrap();
    let ui_cmds: Vec<_> = reqs
        .iter()
        .filter_map(|r| match r {
            Request::Ui(cmd) => Some(cmd.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        ui_cmds,
        vec![
            UiCommand::Open {
                pane: 300,
                split: None,
                target: None,
                new_window: false,
                percent: None,
                background: false,
            },
            UiCommand::Split {
                target: Some(300),
                pane: 301,
                dir: SplitDir::Right,
            },
            UiCommand::Split {
                target: Some(301),
                pane: 302,
                dir: SplitDir::Right,
            },
            UiCommand::Equalize { pane: 300 },
        ]
    );
    assert!(!ui_cmds
        .iter()
        .any(|c| matches!(c, UiCommand::AgentWall { .. })));

    // Clean up all 3 tasks cleanly.
    for c in candidates {
        let id = c["task"]["id"].as_str().unwrap();
        let cl = f
            .thurm()
            .args(["task", "cleanup", id, "--force"])
            .output()
            .unwrap();
        assert!(cl.status.success(), "{}", String::from_utf8_lossy(&cl.stderr));
    }
}

#[test]
fn legacy_history_uses_one_page_and_fails_closed_without_a_terminal() {
    use std::os::unix::process::CommandExt;
    let f = TempFixture::new("legacy-history");
    let mut caps = all_caps();
    caps.retain(|cap| cap != thurm_proto::CAP_AGENT_HISTORY);
    let server = spawn_single_conn_daemon(&f.socket, caps, |req, _| match req {
        Request::PaneInfo { .. } => Ok(Response::PaneInfo(PaneInfo::default())),
        Request::AgentStreamPage { pane: 5, before_seq: None, .. } => {
            Ok(Response::AgentStream(AgentStreamSnapshot {
                pane: 5,
                supported: true,
                session_id: Some("legacy".into()),
                items: vec![AgentItem {
                    seq: 2,
                    timestamp_ms: None,
                    kind: AgentItemKind::User { text: "private credential".into() },
                }],
                has_more: true,
                total_items: 2,
                ..Default::default()
            }))
        }
        other => panic!("unexpected request: {other:?}"),
    });
    let mut cmd = f.thurm();
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let out = cmd
        .args(["task", "handoff", "--to", "codex", "--from-pane", "5", "--review-history"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("controlling terminal"));
    for captured in [&out.stdout, &out.stderr] {
        assert!(!String::from_utf8_lossy(captured).contains("private credential"));
    }
    assert_eq!(server.join().unwrap().len(), 2);
}

#[test]
fn task_handoff_respects_capabilities_falls_back_gracefully_and_omits_secrets() {
    // 1. Full capabilities: AgentHistory + TodoGet + GitDiffScoped + GitCommits + new worktree.
    let f = TempFixture::new("handoff-full");
    let repo_str = f.repo.display().to_string();
    let repo_str_diff = repo_str.clone();
    let srv_full = spawn_single_conn_daemon(&f.socket, all_caps(), move |req, _| match req {
        Request::PaneInfo { pane: 5 } => Ok(Response::PaneInfo(PaneInfo {
            id: 5,
            title: "auth-fix".into(),
            cwd: Some(repo_str.clone()),
            alive: true,
            agent: Some(AgentState {
                updated_at_ms: None,
                status_since_ms: None,
                name: "Claude Code".into(),
                kind: "claude".into(),
                status: AgentStatus::Idle,
                session_id: None,
                message: None,
                turn_ms: None,
                turns: 0,
                hooked: true,
                topic: None,
                permission: None,
            }),
            ..Default::default()
        })),
        Request::AgentHistory {
            pane: 5,
            before_seq: None,
            ..
        } => Ok(Response::AgentHistory {
            generation: 7,
            snapshot: AgentStreamSnapshot {
                pane: 5,
                supported: true,
                agent_kind: Some("claude".into()),
                session_id: Some("same".into()),
                items: (3..=42)
                    .map(|seq| AgentItem {
                        seq,
                        timestamp_ms: None,
                        kind: AgentItemKind::Assistant {
                            text: format!("update {seq}"),
                        },
                    })
                    .collect(),
                has_more: true,
                total_items: 42,
            },
        }),
        Request::AgentHistory {
            pane: 5,
            before_seq: Some(4),
            ..
        } => Ok(Response::AgentHistory {
            generation: 7,
            snapshot: AgentStreamSnapshot {
                pane: 5,
                supported: true,
                agent_kind: Some("claude".into()),
                session_id: Some("same".into()),
                items: vec![
                    AgentItem {
                        seq: 1,
                        timestamp_ms: None,
                        kind: AgentItemKind::User {
                            text: "Implement auth".into(),
                        },
                    },
                    AgentItem {
                        seq: 2,
                        timestamp_ms: None,
                        kind: AgentItemKind::Thinking {
                            text: "PRIVATE_THINKING_SHOULD_NOT_APPEAR".into(),
                        },
                    },
                    AgentItem {
                        seq: 3,
                        timestamp_ms: None,
                        kind: AgentItemKind::Assistant {
                            text: "update 3".into(),
                        },
                    },
                ],
                has_more: false,
                total_items: 42,
            },
        }),
        Request::TodoGet {
            list: TodoListKey::Pane(5),
        } => Ok(Response::TodoList(Some(TodoList {
            list: TodoListKey::Pane(5),
            groups: vec![TodoGroup {
                title: "Auth".into(),
                progress: None,
                items: vec![TodoItem {
                    id: 1,
                    text: "Write unit tests".into(),
                    status: TodoStatus::Active,
                }],
            }],
            next_id: 2,
            rev: 1,
            updated_at_ms: 0,
        }))),
        Request::GitDiffScoped {
            pane: 5,
            scope: GitDiffScope::Staged,
        } => Ok(Response::GitDiff(GitDiff {
            root: repo_str_diff.clone(),
            branch: "feat/auth".into(),
            files: vec![
                GitDiffFile {
                    path: ".env.local".into(),
                    old_path: None,
                    status: GitFileStatus::Untracked,
                    added: 1,
                    removed: 0,
                    patch: "+API_SECRET=leaked".into(),
                    binary: false,
                    truncated: false,
                },
                GitDiffFile {
                    path: "src/lib.rs".into(),
                    old_path: None,
                    status: GitFileStatus::Modified,
                    added: 2,
                    removed: 1,
                    patch: "@@ -1 +1,2 @@\n-old\n+new\n+more".into(),
                    binary: false,
                    truncated: false,
                },
            ],
            truncated: false,
        })),
        Request::GitCommits { pane: 5, .. } => Ok(Response::GitCommits(vec![GitCommitInfo {
            oid: "1234567890abcdef".into(),
            short_oid: "1234567".into(),
            summary: "wip auth".into(),
            author: "Dev".into(),
            timestamp: 1,
        }])),
        Request::CreatePane(_) => Ok(Response::PaneCreated { pane: 55 }),
        Request::Ui(_) => Err(LAYOUT_NO_WINDOW.into()),
        Request::AgentPrompt { .. } => Ok(Response::AgentPrompt(AgentPromptOutcome::Submitted)),
        other => panic!("unexpected request: {other:?}"),
    });

    use std::io::{Read, Write};
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::process::CommandExt;
    let mut master = -1;
    let mut slave = -1;
    unsafe {
        assert_eq!(
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut()
            ),
            0
        );
    }
    let mut terminal = unsafe { std::fs::File::from_raw_fd(master) };
    let slave_file = unsafe { std::fs::File::from_raw_fd(slave) };
    let mut cmd = f.thurm();
    unsafe {
        cmd.pre_exec(move || {
            if libc::setsid() < 0 || libc::ioctl(slave, libc::TIOCSCTTY as _, 0) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            libc::close(master);
            libc::close(slave);
            Ok(())
        });
    }
    let handoff = cmd
        .args([
            "--json",
            "task",
            "handoff",
            "--to",
            "codex",
            "--from-pane",
            "5",
            "--mode",
            "review",
            "--review-history",
            "--instruction",
            "Focus on edge cases",
            "--new-worktree",
            "--backend",
            "git-worktree",
            "--scope",
            "staged",
            "--split",
            "right",
        ])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    // Drain the echoed answer as well. macOS waits for pending terminal
    // output when the session leader exits.
    let mut preview = Vec::new();
    let mut sent = false;
    loop {
        let mut poll = libc::pollfd {
            fd: terminal.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        assert!(unsafe { libc::poll(&mut poll, 1, 5000) } > 0);
        let mut buf = [0; 4096];
        let n = terminal.read(&mut buf).unwrap();
        assert!(n > 0 && preview.len() < 65536);
        preview.extend_from_slice(&buf[..n]);
        if sent && preview.ends_with(b"\n") {
            break;
        }
        if !sent && preview.ends_with(b"press Enter to cancel: ") {
            assert!(String::from_utf8_lossy(&preview).contains("Implement auth"));
            terminal.write_all(b"send\n").unwrap();
            sent = true;
        }
    }
    drop(slave_file);
    let out = handoff.wait_with_output().unwrap();
    for captured in [&out.stdout, &out.stderr] {
        assert!(!String::from_utf8_lossy(captured).contains("Implement auth"));
    }
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let res: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(res["from_pane"], 5);
    assert_eq!(res["pane"], 55);
    assert_eq!(res["bundle"]["omitted_secret_files"], 1);
    assert_eq!(res["task"]["pane"], 55);

    let reqs = srv_full.join().unwrap();
    let prompt_text = reqs
        .iter()
        .find_map(|r| match r {
            Request::AgentPrompt { pane: 55, text, .. } => Some(text.as_str()),
            _ => None,
        })
        .expect("AgentPrompt missing");
    assert!(prompt_text.contains("Please review the following changes"));
    assert!(prompt_text.contains("Focus on edge cases"));
    assert!(prompt_text.contains("Implement auth"));
    assert!(prompt_text.contains("update 42"));
    assert!(!prompt_text.contains("Original request unavailable"));
    assert!(prompt_text.contains("Write unit tests"));
    assert!(prompt_text.contains("wip auth"));
    assert!(prompt_text.contains("src/lib.rs"));
    assert!(!prompt_text.contains("API_SECRET=leaked"));
    assert!(!prompt_text.contains(".env.local"));
    assert!(!prompt_text.contains("PRIVATE_THINKING_SHOULD_NOT_APPEAR"));
    assert!(reqs.iter().any(|r| matches!(
        r,
        Request::Ui(UiCommand::Split {
            target: Some(5),
            pane: 55,
            dir: SplitDir::Right,
        })
    )));

    // 2. Legacy capabilities: only `CAP_GIT_DIFF` (falls back to `Request::GitDiff`, skips AgentStream/Todo/GitCommits).
    let f_legacy = TempFixture::new("handoff-legacy");
    let legacy_repo = f_legacy.repo.display().to_string();
    let legacy_repo_diff = legacy_repo.clone();
    let srv_legacy = spawn_single_conn_daemon(
        &f_legacy.socket,
        vec![CAP_ACTIVE_SIZE.to_owned(), CAP_GIT_DIFF.to_owned()],
        move |req, _| match req {
            Request::PaneInfo { pane: 9 } => Ok(Response::PaneInfo(PaneInfo {
                id: 9,
                title: "work".into(),
                cwd: Some(legacy_repo.clone()),
                alive: true,
                ..Default::default()
            })),
            Request::GitDiff { pane: 9 } => Ok(Response::GitDiff(GitDiff {
                root: legacy_repo_diff.clone(),
                branch: "main".into(),
                files: vec![GitDiffFile {
                    path: "README.md".into(),
                    old_path: None,
                    status: GitFileStatus::Modified,
                    added: 1,
                    removed: 0,
                    patch: "@@ -1 +1,2 @@\n hello\n+legacy".into(),
                    binary: false,
                    truncated: false,
                }],
                truncated: false,
            })),
            Request::CreatePane(_) => Ok(Response::PaneCreated { pane: 99 }),
            Request::Ui(_) => Err(LAYOUT_NO_WINDOW.into()),
            Request::AgentPrompt { .. } => Ok(Response::AgentPrompt(AgentPromptOutcome::Submitted)),
            other => panic!("legacy daemon must not receive unsupported request: {other:?}"),
        },
    );

    let out_legacy = f_legacy
        .thurm()
        .args([
            "--json",
            "task",
            "handoff",
            "--to",
            "claude",
            "--from-pane",
            "9",
        ])
        .output()
        .unwrap();
    assert!(
        out_legacy.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out_legacy.stderr)
    );
    let reqs_legacy = srv_legacy.join().unwrap();
    assert!(reqs_legacy
        .iter()
        .any(|r| matches!(r, Request::GitDiff { pane: 9 })));
    assert!(reqs_legacy.iter().any(|r| matches!(
        r,
        Request::AgentPrompt { pane: 99, text, .. }
            if text.contains("Please continue this task") && text.contains("README.md")
    )));
}

#[test]
fn task_new_supports_stdin_prompt_wait_exit_code_and_rejects_bad_base_before_connect() {
    use std::io::Write;
    use std::process::Stdio;

    let f = TempFixture::new("stdin-wait");

    // Bad --base fails fast before connecting to any daemon.
    let bad_base = f
        .thurm()
        .args(["task", "new", "--base=--evil", "--path", f.repo.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(!bad_base.status.success());
    let stderr = String::from_utf8_lossy(&bad_base.stderr);
    assert!(stderr.contains("'-'"), "{stderr}");

    // `--prompt - --wait` reads prompt from stdin and maps NeedsInput to exit code 3.
    let srv = spawn_single_conn_daemon(&f.socket, all_caps(), |req, _| match req {
        Request::CreatePane(_) => Ok(Response::PaneCreated { pane: 77 }),
        Request::Ui(_) => Err(LAYOUT_NO_WINDOW.into()),
        Request::AgentPrompt {
            pane: 77,
            text,
            wait: true,
            ..
        } => {
            assert_eq!(text, "Line 1\nLine 2");
            Ok(Response::AgentPrompt(AgentPromptOutcome::NeedsInput))
        }
        other => panic!("unexpected request: {other:?}"),
    });

    let mut child = f
        .thurm()
        .args([
            "--json",
            "task",
            "new",
            "--preset",
            "claude",
            "--backend",
            "git-worktree",
            "--path",
            f.repo.to_str().unwrap(),
            "--prompt",
            "-",
            "--wait",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"Line 1\nLine 2")
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert_eq!(
        out.status.code(),
        Some(3),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let parsed: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(parsed["prompt_outcome"], "NeedsInput");
    let _ = srv.join().unwrap();
}

#[test]
fn managed_chat_gates_legacy_daemons_and_preserves_retry_identity() {
    let legacy = TempFixture::new("chat-legacy");
    let server = spawn_single_conn_daemon(&legacy.socket, vec![CAP_ACTIVE_SIZE.to_owned()], |req, _| {
        panic!("sent unsupported request {req:?}")
    });
    let out = legacy.thurm().args(["chat", "list"]).output().unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("managed-chat-v2"), "{out:?}");
    assert!(server.join().unwrap().is_empty());

    let f = TempFixture::new("chat-start");
    let server = spawn_single_conn_daemon(&f.socket, all_caps(), |req, _| {
        let Request::ManagedChat { payload } = req else { panic!("{req:?}") };
        let body: serde_json::Value = serde_json::from_str(payload).unwrap();
        assert_eq!(body, serde_json::json!({
            "op":"start","pane":5,"provider":"codex","text":"Review 🦀",
            "options":{"plan":true,"effort":"high"},
            "operation_id":"01234567-1234-4123-8123-0123456789ab","issued_at_ms":123,"receipt_only":true
        }));
        Ok(Response::ManagedChat { payload: r#"{"thread":{"id":"new"}}"#.into() })
    });
    let out = f.thurm().args([
        "chat", "start", "--json", "--pane", "5", "--provider", "codex",
        "--plan", "--effort", "high", "Review 🦀",
        "--retry", "01234567-1234-4123-8123-0123456789ab@123",
    ]).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(out.stdout, b"{\"thread\":{\"id\":\"new\"}}\n");
    assert_eq!(server.join().unwrap().len(), 1);
}

#[test]
fn managed_follow_resets_the_cursor_and_unsubscribes_on_interrupt() {
    use serde_json::{Value, json};
    use std::process::Stdio;
    let f = TempFixture::new("chat-follow");
    let (ready, rx) = std::sync::mpsc::channel();
    let server = spawn_single_conn_daemon(&f.socket, all_caps(), move |req, log| {
        let Request::ManagedChat { payload } = req else { panic!("{req:?}") };
        let body: Value = serde_json::from_str(payload).unwrap();
        assert!(body.get("operation_id").is_none());
        let id = body["subscription_id"].as_str().unwrap();
        assert_eq!(id.len(), 36);
        if let Some(Request::ManagedChat { payload }) = log.first() {
            let first: Value = serde_json::from_str(payload).unwrap();
            assert_eq!(id, first["subscription_id"]);
        }
        let reply = if body["op"] == "unsubscribe" {
            json!({})
        } else {
            assert_eq!(body["op"], "page");
            match log.len() {
                0 => {
                    assert_eq!(body["after"], 99);
                    json!({"thread":{"id":"t"},"reset":true,"events":[{"seq":3}],"more":true})
                }
                1 => {
                    assert_eq!(body["after"], 3);
                    ready.send(()).unwrap();
                    json!({"thread":{"id":"t"},"reset":false,"events":[{"seq":4}],"more":false})
                }
                _ => return Err("expected unsubscribe".into()),
            }
        };
        Ok(Response::ManagedChat { payload: reply.to_string() })
    });
    let child = f.thurm().args(["chat", "page", "t", "--after", "99", "--follow", "--json"])
        .stdout(Stdio::piped()).spawn().unwrap();
    rx.recv_timeout(Duration::from_secs(10)).unwrap();
    // The child is ours and has not been reaped.
    assert_eq!(unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGINT) }, 0);
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success());
    assert_eq!(String::from_utf8(out.stdout).unwrap().lines().count(), 2);
    let requests = server.join().unwrap();
    assert_eq!(requests.len(), 3);
    let Request::ManagedChat { payload } = &requests[2] else {
        unreachable!()
    };
    assert_eq!(
        serde_json::from_str::<Value>(payload).unwrap()["op"],
        "unsubscribe"
    );
}

#[test]
fn managed_follow_exits_even_when_page_and_unsubscribe_stall() {
    let f = TempFixture::new("stall");
    let (ready, rx) = std::sync::mpsc::channel();
    let (release, wait) = std::sync::mpsc::channel::<()>();
    let wait = Mutex::new(wait);
    let server = spawn_single_conn_daemon(&f.socket, all_caps(), move |req, _| {
        assert!(matches!(req, Request::ManagedChat { .. }));
        ready.send(()).unwrap();
        let _ = wait.lock().unwrap().recv_timeout(Duration::from_secs(5));
        Err("stalled".into())
    });
    let mut child = f
        .thurm()
        .args(["chat", "page", "t", "--follow"])
        .spawn()
        .unwrap();
    rx.recv_timeout(Duration::from_secs(10)).unwrap();
    assert_eq!(
        unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGINT) },
        0
    );
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while child.try_wait().unwrap().is_none() && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    let status = child.try_wait().unwrap();
    drop(release);
    if status.is_none() {
        let _ = child.kill();
        let _ = child.wait();
    }
    server.join().unwrap();
    assert!(status.is_some_and(|s| s.success()));
}
