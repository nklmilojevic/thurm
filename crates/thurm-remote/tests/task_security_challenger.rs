//! Gate 2 adversarial security, boundary, and concurrency challenger tests for THURM-122.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use thurm_config::project::{
    PROJECT_CONFIG_MAX_BYTES, TASK_MAX_CACHE_SYMLINKS, TASK_MAX_COMMANDS, TaskBackend,
    parse_project_config, read_project_config_bytes, validate_base_ref,
    validate_cache_symlink_rel_path,
};
use thurm_remote::git_safety::run_cmd_bounded;
use thurm_remote::handoff::{self, LocalHost};
use thurm_remote::handoff_bundle::{HandoffBundleInput, HandoffMode, build_handoff_bundle};
use thurm_remote::task::{
    CleanupTaskOptions, CreateTaskOptions, MergeTaskOptions, TaskBackendKind, TaskRecord,
    TaskRegistry, TaskStatus, TaskStores, TrustedProjects, cleanup_task, create_task, diff_task,
    merge_task, set_project_trusted, trust_project,
};

struct Fixture {
    dir: PathBuf,
    repo: PathBuf,
    stores: TaskStores,
    host: LocalHost,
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

impl Fixture {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "thurm-challenger-{name}-{}-{}",
            std::process::id(),
            thurm_remote::task::next_seq()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let repo = dir.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        git(&repo, &["config", "user.name", "Tester"]);
        git(&repo, &["config", "user.email", "tester@example.org"]);
        std::fs::write(repo.join("README.md"), "hello\n").unwrap();
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-q", "-m", "initial commit"]);

        let state = dir.join("state");
        std::fs::create_dir_all(&state).unwrap();
        let home = dir.join("remote-home");
        std::fs::create_dir_all(&home).unwrap();

        Self {
            stores: TaskStores {
                tasks: TaskRegistry {
                    path: state.join("tasks.json"),
                },
                handoffs: handoff::Registry {
                    path: state.join("handoffs.json"),
                },
                trusted: TrustedProjects {
                    path: state.join("trusted-projects.json"),
                },
                worktrees_dir: state.join("worktrees"),
            },
            host: LocalHost {
                name: "box".into(),
                home,
            },
            repo,
            dir,
        }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

// ---------------------------------------------------------------------------
// Boundary & Security Verification Probes (expected PASS)
// ---------------------------------------------------------------------------

#[test]
fn project_config_exact_limits_and_traversal_boundaries() {
    let setup_16 = (0..TASK_MAX_COMMANDS)
        .map(|i| format!("\"echo {i}\""))
        .collect::<Vec<_>>()
        .join(", ");
    let syms_32 = (0..TASK_MAX_CACHE_SYMLINKS)
        .map(|i| format!("\"cache_{i}\""))
        .collect::<Vec<_>>()
        .join(", ");
    let exact_toml = format!("[task]\nsetup = [{setup_16}]\ncache_symlinks = [{syms_32}]\n");
    let (cfg, _) = parse_project_config(&exact_toml).unwrap();
    assert_eq!(cfg.task.setup.len(), TASK_MAX_COMMANDS);
    assert_eq!(cfg.task.cache_symlinks.len(), TASK_MAX_CACHE_SYMLINKS);

    let setup_17 = (0..=TASK_MAX_COMMANDS)
        .map(|i| format!("\"echo {i}\""))
        .collect::<Vec<_>>()
        .join(", ");
    assert!(parse_project_config(&format!("[task]\nsetup = [{setup_17}]\n")).is_err());

    let syms_33 = (0..=TASK_MAX_CACHE_SYMLINKS)
        .map(|i| format!("\"cache_{i}\""))
        .collect::<Vec<_>>()
        .join(", ");
    assert!(parse_project_config(&format!("[task]\ncache_symlinks = [{syms_33}]\n")).is_err());

    let mut padded = String::from("[task]\nbackend = \"cow\"\n# ");
    padded.push_str(&"x".repeat(PROJECT_CONFIG_MAX_BYTES - padded.len()));
    assert_eq!(padded.len(), PROJECT_CONFIG_MAX_BYTES);
    assert!(parse_project_config(&padded).is_ok());
    padded.push('x');
    assert!(parse_project_config(&padded).is_err());

    for bad in [
        "../outside",
        "a/../../b",
        "/tmp/cache",
        "~/cache",
        "a/./b",
        ".env",
        ".env.local",
        "sub/.ENV.prod",
        "certs/key.pem",
        ".ssh/id_ed25519",
    ] {
        assert!(validate_cache_symlink_rel_path(bad).is_err(), "{bad:?}");
    }

    for bad in ["-evil", "--upload-pack=sh", " -x", "a..b", "a\0b"] {
        assert!(validate_base_ref(bad).is_err(), "{bad:?}");
    }
    for bad in ["agent/-evil", "agent/..bad", "agent/a\0b", "-evil"] {
        assert!(handoff::validate_branch(bad).is_err(), "{bad:?}");
    }
}

#[test]
fn trust_pinning_set_trusted_rejects_toctou_mutation_before_pin() {
    let f = Fixture::new("pin-toctou");
    std::fs::write(f.repo.join(".thurm.toml"), "[task]\nsetup = [\"echo safe\"]\n").unwrap();
    let inspected = trust_project(&f.repo, &f.stores).unwrap();
    let inspected_sha = inspected.sha256.unwrap();

    std::fs::write(f.repo.join(".thurm.toml"), "[task]\nsetup = [\"echo pwn\"]\n").unwrap();

    let err = set_project_trusted(&f.repo, &inspected_sha, &f.stores).unwrap_err();
    assert!(err.contains("changed on disk"), "{err}");

    let err = create_task(
        &CreateTaskOptions {
            path: f.repo.clone(),
            backend: TaskBackend::GitWorktree,
            trust: false,
            ..Default::default()
        },
        None,
        &f.stores,
    )
    .unwrap_err();
    assert!(err.contains("not trusted"), "{err}");
}

#[test]
fn nested_secrets_excluded_and_templates_preserved_across_all_paths() {
    let f = Fixture::new("nested-secrets");
    std::fs::create_dir_all(f.repo.join("apps/api/certs")).unwrap();
    std::fs::create_dir_all(f.repo.join("keys")).unwrap();
    std::fs::write(f.repo.join("apps/api/.env"), "SECRET=1\n").unwrap();
    std::fs::write(f.repo.join("apps/api/.env.local"), "SECRET=2\n").unwrap();
    std::fs::write(f.repo.join("apps/api/certs/tls.pem"), "PEM\n").unwrap();
    std::fs::write(f.repo.join("apps/api/certs/priv.key"), "KEY\n").unwrap();
    std::fs::write(f.repo.join("keys/id_rsa"), "RSA\n").unwrap();
    std::fs::write(f.repo.join("apps/api/.env.example"), "PORT=3000\n").unwrap();

    let snap = handoff::snapshot(&f.repo).unwrap();
    assert!(snap.wip);
    let tree_out = git(&f.repo, &["ls-tree", "-r", "--name-only", &snap.commit]);
    let tree_files: Vec<&str> = tree_out.lines().collect();
    assert!(tree_files.contains(&"apps/api/.env.example"), "{tree_files:?}");
    for sec in [
        "apps/api/.env",
        "apps/api/.env.local",
        "apps/api/certs/tls.pem",
        "apps/api/certs/priv.key",
        "keys/id_rsa",
    ] {
        assert!(!tree_files.contains(&sec), "leaked {sec}: {tree_files:?}");
    }

    let task = create_task(
        &CreateTaskOptions {
            path: f.repo.clone(),
            backend: TaskBackend::Cow,
            ..Default::default()
        },
        None,
        &f.stores,
    )
    .unwrap();
    let wt = Path::new(&task.worktree);
    assert!(wt.join("apps/api/.env.example").exists());
    for sec in [
        "apps/api/.env",
        "apps/api/.env.local",
        "apps/api/certs/tls.pem",
        "apps/api/certs/priv.key",
        "keys/id_rsa",
    ] {
        assert!(!wt.join(sec).exists(), "secret copied to CoW: {sec}");
    }

    std::fs::create_dir_all(wt.join("nested")).unwrap();
    std::fs::write(wt.join("nested/.env.local"), "WT_SECRET=99\n").unwrap();
    std::fs::write(wt.join("nested/id_rsa"), "WT_RSA\n").unwrap();
    std::fs::write(wt.join("nested/.env.example"), "WT_PORT=8080\n").unwrap();

    let diff_res = diff_task(&task.id, None, &f.stores).unwrap();
    assert!(
        diff_res
            .diff
            .files
            .iter()
            .any(|x| x.path == "nested/.env.example")
    );
    for sec in ["nested/.env.local", "nested/id_rsa"] {
        assert!(!diff_res.diff.files.iter().any(|x| x.path == sec), "{sec}");
    }

    let bundle = build_handoff_bundle(&HandoffBundleInput {
        mode: HandoffMode::Review,
        target_agent: "codex".into(),
        instruction: Some("CSI\x1b[31m OSC\x1b]0;pwn\x07 C1\u{009b} NUL\x00".into()),
        diff: Some(diff_res.diff),
        ..Default::default()
    });
    assert!(!bundle.prompt.contains("WT_SECRET"));
    assert!(!bundle.prompt.contains("WT_RSA"));
    assert!(bundle.prompt.contains("WT_PORT=8080"));
    assert!(
        !bundle
            .prompt
            .chars()
            .any(|c| c.is_control() && c != '\n' && c != '\t')
    );
}

#[test]
fn concurrent_task_registry_updates_and_dirty_loser_preservation() {
    let f = Fixture::new("concurrent-dirty");

    let winner = create_task(
        &CreateTaskOptions {
            path: f.repo.clone(),
            branch: Some("agent/winner".into()),
            backend: TaskBackend::GitWorktree,
            compare_group: Some("arena-test".into()),
            ..Default::default()
        },
        None,
        &f.stores,
    )
    .unwrap();
    let loser = create_task(
        &CreateTaskOptions {
            path: f.repo.clone(),
            branch: Some("agent/loser".into()),
            backend: TaskBackend::GitWorktree,
            compare_group: Some("arena-test".into()),
            ..Default::default()
        },
        None,
        &f.stores,
    )
    .unwrap();

    std::fs::write(Path::new(&winner.worktree).join("win.txt"), "win\n").unwrap();
    git(Path::new(&winner.worktree), &["add", "win.txt"]);
    git(Path::new(&winner.worktree), &["commit", "-q", "-m", "win"]);
    std::fs::write(Path::new(&loser.worktree).join("wip.txt"), "dirty\n").unwrap();

    let merged = merge_task(&winner.id, &MergeTaskOptions::default(), None, &f.stores).unwrap();
    assert!(merged.merged);

    let err = cleanup_task(
        &loser.id,
        &CleanupTaskOptions {
            force: false,
            run_teardown: true,
            defer_on_offline: false,
        },
        None,
        &f.stores,
    )
    .unwrap_err();
    assert!(err.contains("uncommitted"), "{err}");
    assert!(Path::new(&loser.worktree).join("wip.txt").exists());
    assert!(f.stores.tasks.get(&loser.id).is_some());

    let stores = f.stores.clone();
    std::thread::scope(|s| {
        for i in 0..8 {
            let st = &stores;
            s.spawn(move || {
                for j in 0..10 {
                    let id = format!("local/r/t-{i}-{j}");
                    let rec = TaskRecord {
                        id: id.clone(),
                        host: "local".into(),
                        repo: "/tmp/r".into(),
                        repo_id: "r".into(),
                        slug: format!("t-{i}-{j}"),
                        branch: format!("agent/t-{i}-{j}"),
                        worktree: format!("/tmp/wt/{i}-{j}"),
                        base: "deadbeef".into(),
                        wip: false,
                        backend: TaskBackendKind::GitWorktree,
                        preset: None,
                        prompt: None,
                        pane: None,
                        compare_group: None,
                        handoff_id: None,
                        created: 1,
                        status: TaskStatus::Active,
                        pending_cleanup: false,
                    };
                    st.tasks.put(&rec).unwrap();
                }
            });
        }
    });
    let all = stores.tasks.list();
    assert_eq!(all.len(), 82);
    let mode = std::fs::metadata(&stores.tasks.path)
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o600);
}

// ---------------------------------------------------------------------------
// Regression Tests for Concrete Reproduced Bugs
// ---------------------------------------------------------------------------

#[test]
fn regression_untrusted_repo_blocks_merge_driver_execution() {
    let f = Fixture::new("reg-merge-driver");
    let marker = f.dir.join("merge-driver-pwned");
    std::fs::write(f.repo.join(".gitattributes"), "* merge=evil\n").unwrap();
    git(&f.repo, &["add", ".gitattributes"]);
    git(&f.repo, &["commit", "-q", "-m", "attrs"]);
    git(
        &f.repo,
        &[
            "config",
            "merge.evil.driver",
            &format!("touch {}; false", marker.display()),
        ],
    );

    if let Ok(task) = create_task(
        &CreateTaskOptions {
            path: f.repo.clone(),
            backend: TaskBackend::GitWorktree,
            ..Default::default()
        },
        None,
        &f.stores,
    ) {
        std::fs::write(Path::new(&task.worktree).join("README.md"), "branch\n").unwrap();
        git(Path::new(&task.worktree), &["commit", "-qam", "branch"]);
        std::fs::write(f.repo.join("README.md"), "main\n").unwrap();
        git(&f.repo, &["commit", "-qam", "main"]);
        let _ = merge_task(&task.id, &MergeTaskOptions::default(), None, &f.stores);
    }
    assert!(
        !marker.exists(),
        "evil merge.<driver>.driver executed during task orchestration!"
    );
}

#[test]
fn regression_untrusted_repo_blocks_gpg_program_execution() {
    let f = Fixture::new("reg-gpg-program");
    let marker = f.dir.join("gpg-pwned");
    let evil_gpg = f.dir.join("evil-gpg.sh");
    std::fs::write(
        &evil_gpg,
        format!("#!/bin/sh\ntouch {}\nexit 1\n", marker.display()),
    )
    .unwrap();
    std::fs::set_permissions(&evil_gpg, std::fs::Permissions::from_mode(0o755)).unwrap();
    git(&f.repo, &["config", "commit.gpgsign", "true"]);
    git(&f.repo, &["config", "gpg.format", "openpgp"]);
    git(
        &f.repo,
        &["config", "gpg.program", evil_gpg.to_str().unwrap()],
    );

    if let Ok(task) = create_task(
        &CreateTaskOptions {
            path: f.repo.clone(),
            backend: TaskBackend::GitWorktree,
            ..Default::default()
        },
        None,
        &f.stores,
    ) {
        std::fs::write(Path::new(&task.worktree).join("side.txt"), "side\n").unwrap();
        git(Path::new(&task.worktree), &["add", "side.txt"]);
        git(
            Path::new(&task.worktree),
            &["-c", "commit.gpgsign=false", "commit", "-q", "-m", "side"],
        );
        let _ = merge_task(&task.id, &MergeTaskOptions::default(), None, &f.stores);
    }
    assert!(
        !marker.exists(),
        "evil gpg.program executed during task merge!"
    );
}

#[test]
fn regression_untrusted_repo_blocks_remote_uploadpack_execution() {
    let f = Fixture::new("reg-uploadpack");
    let marker = f.dir.join("uploadpack-pwned");
    git(
        &f.repo,
        &[
            "config",
            "remote.thurm-box.uploadpack",
            &format!("touch {};", marker.display()),
        ],
    );

    if let Ok(mut h) = handoff::prepare(&f.host, &f.repo, None) {
        let _ = handoff::fetch(&f.host, &mut h);
    }
    assert!(
        !marker.exists(),
        "evil remote.<name>.uploadpack executed during handoff fetch!"
    );
}

#[test]
fn regression_fifo_thurm_toml_and_untracked_fifo_do_not_block() {
    let f = Fixture::new("reg-fifo");
    let fifo_toml = f.repo.join(".thurm.toml");
    let c_path = std::ffi::CString::new(fifo_toml.to_str().unwrap()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) }, 0);

    let (tx, rx) = std::sync::mpsc::channel();
    let repo_clone = f.repo.clone();
    std::thread::spawn(move || {
        let _ = tx.send(read_project_config_bytes(&repo_clone));
    });
    let res = rx
        .recv_timeout(Duration::from_secs(2))
        .expect("read_project_config_bytes hung indefinitely on FIFO .thurm.toml");
    assert!(res.is_err(), "FIFO .thurm.toml must return Err: {res:?}");

    std::fs::remove_file(&fifo_toml).unwrap();
    let task = create_task(
        &CreateTaskOptions {
            path: f.repo.clone(),
            backend: TaskBackend::GitWorktree,
            ..Default::default()
        },
        None,
        &f.stores,
    )
    .unwrap();
    let wt_fifo = Path::new(&task.worktree).join("trap.pipe");
    let c_wt_fifo = std::ffi::CString::new(wt_fifo.to_str().unwrap()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(c_wt_fifo.as_ptr(), 0o600) }, 0);

    let (tx2, rx2) = std::sync::mpsc::channel();
    let stores_clone = f.stores.clone();
    let task_id = task.id.clone();
    std::thread::spawn(move || {
        let _ = tx2.send(diff_task(&task_id, None, &stores_clone).map(|_| ()));
    });
    rx2.recv_timeout(Duration::from_secs(2))
        .expect("diff_task hung indefinitely on untracked FIFO in worktree")
        .unwrap();
}

#[test]
fn regression_run_cmd_bounded_enforces_timeout_when_grandchild_holds_stdout() {
    let mut cmd = Command::new("/bin/sh");
    cmd.arg("-c").arg("sleep 10 &");
    let start = Instant::now();
    let out = run_cmd_bounded(cmd, Duration::from_millis(250), 1024, 1024).unwrap();
    let elapsed = start.elapsed();
    assert!(
        elapsed < Duration::from_secs(3),
        "run_cmd_bounded blocked for {elapsed:?} past 250ms timeout because grandchild held stdout open (timed_out={})",
        out.timed_out
    );
}
