//! Comprehensive integration tests for Milestone 1 (`task`, `git_safety`, `handoff_bundle`).

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use thurm_config::project::{TaskBackend, read_project_config_bytes};
use thurm_remote::git_safety::{
    SafeFileLock, config_output_is_unsafe, ensure_repo_safe, read_private_file_nofollow,
    remove_dir_all_nofollow, run_cmd_bounded,
};
use thurm_remote::handoff::{self, Handoff, Host, LocalHost};
use thurm_remote::handoff_bundle::{HandoffBundleInput, HandoffMode, build_handoff_bundle};
use thurm_remote::task::{
    CleanupTaskOptions, CreateTaskOptions, MergeStrategy, MergeTaskOptions, TaskBackendKind,
    TaskRecord, TaskRegistry, TaskStatus, TaskStores, TrustedProjects, cleanup_task, create_task,
    diff_task, list_tasks, merge_task, set_project_trusted, set_task_pane, trust_project,
};

static JJ_ENV_LOCK: Mutex<()> = Mutex::new(());

struct TaskFixture {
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

impl TaskFixture {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "thurm-task-{name}-{}-{}",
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

impl Drop for TaskFixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[test]
fn git_worktree_lifecycle_diff_merge_conflict_abort_and_cleanup() {
    let f = TaskFixture::new("gw-lifecycle");

    let task = create_task(
        &CreateTaskOptions {
            path: f.repo.clone(),
            branch: Some("agent/feat-a".into()),
            backend: TaskBackend::GitWorktree,
            ..Default::default()
        },
        None,
        &f.stores,
    )
    .unwrap();
    assert_eq!(task.backend, TaskBackendKind::GitWorktree);
    assert_eq!(task.branch, "agent/feat-a");
    assert!(Path::new(&task.worktree).is_dir());

    // Modify + add untracked file in worktree, check diff.
    let wt = Path::new(&task.worktree);
    std::fs::write(wt.join("README.md"), "hello\nworld\n").unwrap();
    std::fs::write(wt.join("added.txt"), "new file\n").unwrap();
    std::fs::write(wt.join(".env.local"), "SECRET=leak\n").unwrap();

    let diff_res = diff_task(&task.id, None, &f.stores).unwrap();
    assert!(diff_res.dirty);
    assert_eq!(diff_res.ahead, 0);
    assert!(diff_res.diff.files.iter().any(|x| x.path == "README.md"));
    assert!(diff_res.diff.files.iter().any(|x| x.path == "added.txt"));
    assert!(
        !diff_res.diff.files.iter().any(|x| x.path == ".env.local"),
        "secret file leaked into diff"
    );

    // Cleanup refuses while uncommitted work exists.
    let err = cleanup_task(&task.id, &CleanupTaskOptions::default(), None, &f.stores).unwrap_err();
    assert!(err.contains("uncommitted"), "{err}");

    // Commit changes (removing untracked .env.local first), verify ahead count & merge.
    std::fs::remove_file(wt.join(".env.local")).unwrap();
    git(wt, &["add", "README.md", "added.txt"]);
    git(wt, &["commit", "-q", "-m", "feat a"]);

    let diff_res = diff_task(&task.id, None, &f.stores).unwrap();
    assert!(!diff_res.dirty);
    assert_eq!(diff_res.ahead, 1);
    assert_eq!(diff_res.commits.len(), 1);

    // Cleanup refuses while unmerged unless forced.
    let err = cleanup_task(&task.id, &CleanupTaskOptions::default(), None, &f.stores).unwrap_err();
    assert!(err.contains("unmerged"), "{err}");

    let merged = merge_task(
        &task.id,
        &MergeTaskOptions {
            strategy: MergeStrategy::Squash,
            target_branch: None,
            force: false,
        },
        None,
        &f.stores,
    )
    .unwrap();
    assert!(merged.merged);
    assert_eq!(
        f.stores.tasks.get(&task.id).unwrap().status,
        TaskStatus::Merged
    );
    assert_eq!(
        std::fs::read_to_string(f.repo.join("added.txt")).unwrap(),
        "new file\n"
    );

    // Non-forced cleanup after Squash removes worktree, deletes squashed branch, and cleans task record.
    let out = cleanup_task(
        &task.id,
        &CleanupTaskOptions {
            force: false,
            run_teardown: false,
            defer_on_offline: false,
        },
        None,
        &f.stores,
    )
    .unwrap();
    assert!(out.branch_deleted, "{}", out.message);
    assert!(!out.deferred);
    assert!(!Path::new(&task.worktree).exists(), "{}", out.message);
    assert!(f.stores.tasks.get(&task.id).is_none());

    // Merge conflict aborts cleanly without leaving repo in MERGE_HEAD state.
    let t2 = create_task(
        &CreateTaskOptions {
            path: f.repo.clone(),
            branch: Some("agent/conflict".into()),
            backend: TaskBackend::GitWorktree,
            ..Default::default()
        },
        None,
        &f.stores,
    )
    .unwrap();
    std::fs::write(Path::new(&t2.worktree).join("README.md"), "branch edit\n").unwrap();
    git(Path::new(&t2.worktree), &["commit", "-qam", "side conflict"]);

    std::fs::write(f.repo.join("README.md"), "main edit\n").unwrap();
    git(&f.repo, &["commit", "-qam", "main conflict"]);

    let err = merge_task(&t2.id, &MergeTaskOptions::default(), None, &f.stores).unwrap_err();
    assert!(err.contains("aborted cleanly"), "{err}");
    assert!(
        !f.repo.join(".git/MERGE_HEAD").exists(),
        "MERGE_HEAD left behind after conflict"
    );

    // Failed merge with explicit `target_branch` restores the main repo's original branch.
    git(&f.repo, &["checkout", "-q", "-b", "other-branch"]);
    let err_restore = merge_task(
        &t2.id,
        &MergeTaskOptions {
            strategy: MergeStrategy::Merge,
            target_branch: Some("main".into()),
            force: false,
        },
        None,
        &f.stores,
    )
    .unwrap_err();
    assert!(err_restore.contains("aborted cleanly"), "{err_restore}");
    assert_eq!(
        git(&f.repo, &["rev-parse", "--abbrev-ref", "HEAD"]),
        "other-branch",
        "failed merge left main repo on target_branch instead of original_branch"
    );
    assert!(!f.repo.join(".git/MERGE_HEAD").exists());
    git(&f.repo, &["checkout", "-q", "main"]);
}

#[test]
fn apfs_cow_excludes_secrets_with_skip_worktree_and_checks_unmerged_commits() {
    let f = TaskFixture::new("cow-secrets");
    // Tracked secret + tracked benign template + normal source file.
    std::fs::create_dir_all(f.repo.join("src")).unwrap();
    std::fs::write(f.repo.join("src/main.rs"), "fn main() {}\n").unwrap();
    std::fs::write(f.repo.join(".env"), "DB_PASS=tracked_secret\n").unwrap();
    std::fs::write(f.repo.join(".env.example"), "DB_PASS=example\n").unwrap();
    git(&f.repo, &["add", "-f", "src/main.rs", ".env", ".env.example"]);
    git(&f.repo, &["commit", "-q", "-m", "add files"]);

    // Untracked secret files in main repo should also never cross into CoW worktree.
    std::fs::write(f.repo.join("cert.P12"), "pkcs12").unwrap();

    let task = create_task(
        &CreateTaskOptions {
            path: f.repo.clone(),
            branch: Some("agent/cow-work".into()),
            backend: TaskBackend::Cow,
            ..Default::default()
        },
        None,
        &f.stores,
    )
    .unwrap();
    assert_eq!(task.backend, TaskBackendKind::ApfsCow);

    let wt = Path::new(&task.worktree);
    assert_eq!(
        std::fs::read_to_string(wt.join("src/main.rs")).unwrap(),
        "fn main() {}\n"
    );
    assert_eq!(
        std::fs::read_to_string(wt.join(".env.example")).unwrap(),
        "DB_PASS=example\n"
    );
    assert!(
        !wt.join(".env").exists(),
        "tracked secret .env must not be cloned to CoW worktree"
    );
    assert!(
        !wt.join("cert.P12").exists(),
        "untracked secret cert.P12 must not be cloned to CoW worktree"
    );
    assert_eq!(
        git(wt, &["status", "--porcelain"]),
        "",
        "skip-worktree must keep git status clean"
    );

    // Agent makes a commit in the CoW worktree.
    std::fs::write(wt.join("src/main.rs"), "fn main() { println!(\"hi\"); }\n").unwrap();
    git(wt, &["commit", "-qam", "cow feature"]);

    // Cleanup without merge must fail (ApfsCow unmerged-commit check).
    let err = cleanup_task(&task.id, &CleanupTaskOptions::default(), None, &f.stores).unwrap_err();
    assert!(err.contains("unmerged"), "{err}");

    // Now remove untracked cert.P12 from main repo before merging back into main,
    // and merge into main via MergeStrategy::Merge, verifying main's tracked `.env` is untouched.
    std::fs::remove_file(f.repo.join("cert.P12")).unwrap();
    let merged = merge_task(&task.id, &MergeTaskOptions::default(), None, &f.stores).unwrap();
    assert!(merged.merged);
    assert_eq!(
        std::fs::read_to_string(f.repo.join(".env")).unwrap(),
        "DB_PASS=tracked_secret\n"
    );
    assert!(
        std::fs::read_to_string(f.repo.join("src/main.rs"))
            .unwrap()
            .contains("println!")
    );

    // Now non-forced cleanup succeeds cleanly!
    cleanup_task(&task.id, &CleanupTaskOptions::default(), None, &f.stores).unwrap();
    assert!(!wt.exists());
}

#[test]
fn cache_symlinks_links_real_dirs_skips_missing_and_rejects_symlinks() {
    let f = TaskFixture::new("cache-symlinks");
    std::fs::write(f.repo.join(".gitignore"), "target/\npoison_cache\n").unwrap();
    git(&f.repo, &["add", ".gitignore"]);
    git(&f.repo, &["commit", "-q", "-m", "gitignore"]);
    std::fs::create_dir_all(f.repo.join("target/debug")).unwrap();
    std::fs::write(f.repo.join("target/debug/bin"), "ok").unwrap();

    // `.thurm.toml` without hooks doesn't require trust, and applies `cache_symlinks`.
    std::fs::write(
        f.repo.join(".thurm.toml"),
        "[task]\ncache_symlinks = [\"target\", \"missing_cache\"]\n",
    )
    .unwrap();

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
    let wt = Path::new(&task.worktree);
    let link_meta = std::fs::symlink_metadata(wt.join("target")).unwrap();
    assert!(link_meta.file_type().is_symlink());
    assert_eq!(
        std::fs::read_to_string(wt.join("target/debug/bin")).unwrap(),
        "ok"
    );
    assert!(!wt.join("missing_cache").exists());

    // Symlinked cache source inside repo must fail closed (`O_NOFOLLOW`).
    let outside = f.dir.join("outside-cache");
    std::fs::create_dir_all(&outside).unwrap();
    std::os::unix::fs::symlink(&outside, f.repo.join("poison_cache")).unwrap();
    std::fs::write(
        f.repo.join(".thurm.toml"),
        "[task]\ncache_symlinks = [\"poison_cache\"]\n",
    )
    .unwrap();
    let err = create_task(
        &CreateTaskOptions {
            path: f.repo.clone(),
            backend: TaskBackend::GitWorktree,
            ..Default::default()
        },
        None,
        &f.stores,
    )
    .unwrap_err();
    assert!(err.contains("symlink"), "{err}");
}

#[test]
fn thurm_toml_trust_gate_rollback_and_teardown_toctou_defense() {
    let f = TaskFixture::new("trust-toctou");
    let setup_marker = f.dir.join("setup.ran");
    let teardown_marker = f.dir.join("teardown.ran");
    let evil_marker = f.dir.join("evil.ran");

    std::fs::write(
        f.repo.join(".thurm.toml"),
        format!(
            "[task]\nsetup = [\"touch {}\"]\nteardown = [\"touch {}\"]\n",
            setup_marker.display(),
            teardown_marker.display()
        ),
    )
    .unwrap();

    // 1. Untrusted setup/teardown fails BEFORE creating any worktree.
    let info = trust_project(&f.repo, &f.stores).unwrap();
    assert!(info.has_config && !info.trusted);
    let err = create_task(
        &CreateTaskOptions {
            path: f.repo.clone(),
            backend: TaskBackend::GitWorktree,
            ..Default::default()
        },
        None,
        &f.stores,
    )
    .unwrap_err();
    assert!(err.contains("not trusted"), "{err}");
    assert!(!setup_marker.exists());
    assert!(list_tasks(&f.stores).is_empty());
    assert!(!f.stores.worktrees_dir.exists());

    // 2. `--no-setup` skips setup without recording trust.
    let t_nosetup = create_task(
        &CreateTaskOptions {
            path: f.repo.clone(),
            backend: TaskBackend::GitWorktree,
            no_setup: true,
            ..Default::default()
        },
        None,
        &f.stores,
    )
    .unwrap();
    assert!(!setup_marker.exists());
    assert!(!trust_project(&f.repo, &f.stores).unwrap().trusted);
    // Cleanup with `run_teardown: true, force: false` refuses untrusted teardown!
    let err = cleanup_task(
        &t_nosetup.id,
        &CleanupTaskOptions {
            force: false,
            run_teardown: true,
            defer_on_offline: false,
        },
        None,
        &f.stores,
    )
    .unwrap_err();
    assert!(err.contains("untrusted"), "{err}");
    assert!(!teardown_marker.exists());
    cleanup_task(
        &t_nosetup.id,
        &CleanupTaskOptions {
            force: true,
            run_teardown: false,
            defer_on_offline: false,
        },
        None,
        &f.stores,
    )
    .unwrap();

    // 3. Explicit `--trust` persists SHA-256 in 0o600 `trusted-projects.json` and runs setup.
    let t_trusted = create_task(
        &CreateTaskOptions {
            path: f.repo.clone(),
            backend: TaskBackend::GitWorktree,
            trust: true,
            ..Default::default()
        },
        None,
        &f.stores,
    )
    .unwrap();
    assert!(setup_marker.exists());
    assert!(trust_project(&f.repo, &f.stores).unwrap().trusted);
    let trust_mode = std::fs::metadata(&f.stores.trusted.path)
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(trust_mode, 0o600);

    // 4. Writing a malicious `.thurm.toml` inside `<worktree>` is ignored (cleanup reads
    // `<repo_root>` only and runs the trusted `<repo_root>` teardown, never `evil.ran`).
    std::fs::write(
        Path::new(&t_trusted.worktree).join(".thurm.toml"),
        format!("[task]\nteardown = [\"touch {}\"]\n", evil_marker.display()),
    )
    .unwrap();
    cleanup_task(
        &t_trusted.id,
        &CleanupTaskOptions {
            force: true,
            run_teardown: true,
            defer_on_offline: false,
        },
        None,
        &f.stores,
    )
    .unwrap();
    assert!(teardown_marker.exists(), "trusted repo_root teardown did not run");
    assert!(!evil_marker.exists(), "worktree .thurm.toml teardown executed!");

    // 5. Modifying `<repo_root>/.thurm.toml` after create invalidates SHA-256 -> TOCTOU rejected!
    let t_toctou = create_task(
        &CreateTaskOptions {
            path: f.repo.clone(),
            backend: TaskBackend::GitWorktree,
            ..Default::default()
        },
        None,
        &f.stores,
    )
    .unwrap();
    std::fs::write(
        f.repo.join(".thurm.toml"),
        format!("[task]\nteardown = [\"touch {}\"]\n", evil_marker.display()),
    )
    .unwrap();
    let err = cleanup_task(
        &t_toctou.id,
        &CleanupTaskOptions {
            force: false,
            run_teardown: true,
            defer_on_offline: false,
        },
        None,
        &f.stores,
    )
    .unwrap_err();
    assert!(err.contains("untrusted"), "{err}");
    assert!(!evil_marker.exists(), "modified teardown executed!");

    // 6. `force: true` skips untrusted teardown with warning and cleans up worktree.
    let out = cleanup_task(
        &t_toctou.id,
        &CleanupTaskOptions {
            force: true,
            run_teardown: true,
            defer_on_offline: false,
        },
        None,
        &f.stores,
    )
    .unwrap();
    assert!(!evil_marker.exists());
    assert!(out.message.contains("skipped untrusted"), "{}", out.message);

    // 7. Failing setup rolls back the newly created worktree.
    std::fs::write(f.repo.join(".thurm.toml"), "[task]\nsetup = [\"exit 42\"]\n").unwrap();
    let info2 = trust_project(&f.repo, &f.stores).unwrap();
    set_project_trusted(&f.repo, info2.sha256.as_deref().unwrap(), &f.stores).unwrap();
    let err = create_task(
        &CreateTaskOptions {
            path: f.repo.clone(),
            branch: Some("agent/rollback".into()),
            backend: TaskBackend::GitWorktree,
            ..Default::default()
        },
        None,
        &f.stores,
    )
    .unwrap_err();
    assert!(err.contains("setup command failed"), "{err}");
    assert!(list_tasks(&f.stores).is_empty());

    // 8. Symlinked or world-readable `trusted-projects.json` fails closed.
    std::fs::set_permissions(&f.stores.trusted.path, std::fs::Permissions::from_mode(0o644))
        .unwrap();
    assert!(!trust_project(&f.repo, &f.stores).unwrap().trusted);
    std::fs::remove_file(&f.stores.trusted.path).unwrap();
    let fake_trust = f.dir.join("fake-trust.json");
    std::fs::write(&fake_trust, "{}").unwrap();
    std::os::unix::fs::symlink(&fake_trust, &f.stores.trusted.path).unwrap();
    assert!(!trust_project(&f.repo, &f.stores).unwrap().trusted);

    // 9. Symlinked `.thurm.toml` fails closed.
    std::fs::remove_file(f.repo.join(".thurm.toml")).unwrap();
    let external_cfg = f.dir.join("external.toml");
    std::fs::write(&external_cfg, "[task]\nbackend = \"cow\"\n").unwrap();
    std::os::unix::fs::symlink(&external_cfg, f.repo.join(".thurm.toml")).unwrap();
    assert!(read_project_config_bytes(&f.repo).unwrap_err().contains("symlink"));
}

#[test]
fn cleanup_remove_dir_all_nofollow_never_follows_symlink_traps() {
    let f = TaskFixture::new("symlink-trap");
    let victim_dir = f.dir.join("victim");
    std::fs::create_dir_all(&victim_dir).unwrap();
    std::fs::write(victim_dir.join("precious.txt"), "do-not-delete").unwrap();

    let trap_dir = f.dir.join("worktree-trap");
    std::fs::create_dir_all(trap_dir.join("nested")).unwrap();
    std::os::unix::fs::symlink(&victim_dir, trap_dir.join("nested/escape")).unwrap();

    remove_dir_all_nofollow(&trap_dir).unwrap();
    assert!(!trap_dir.exists());
    assert_eq!(
        std::fs::read_to_string(victim_dir.join("precious.txt")).unwrap(),
        "do-not-delete"
    );
}

#[test]
fn task_rejects_unsafe_git_configs_across_all_operations() {
    let f = TaskFixture::new("unsafe-git-task");
    let marker = f.dir.join("pwn");
    let hook = format!("touch {}", marker.display());
    let inc_cfg = f.dir.join("evil.cfg");
    std::fs::write(&inc_cfg, format!("[filter \"evil\"]\n\tclean = {hook}\n")).unwrap();
    git(&f.repo, &["config", "include.path", inc_cfg.to_str().unwrap()]);
    assert!(
        create_task(
            &CreateTaskOptions {
                path: f.repo.clone(),
                backend: TaskBackend::GitWorktree,
                ..Default::default()
            },
            None,
            &f.stores,
        )
        .is_err()
    );
    assert!(!marker.exists());
}

#[test]
fn remote_handoff_task_unifies_registries_stdin_hooks_and_offline_defer() {
    let f = TaskFixture::new("remote-unify");
    let marker = f.dir.join("remote-hook.txt");
    // Command with single quotes, backslashes, and newlines: runs safely via `/bin/sh -s` stdin!
    let hook_cmd = format!(
        "printf '%s|%s|%s\\n' \"$THURM_TASK_ID\" 'it'\\''s \\ok' \"$THURM_WORKTREE\" > {}",
        marker.display()
    );
    std::fs::write(
        f.repo.join(".thurm.toml"),
        format!("[task]\nsetup = [{hook_cmd:?}]\n"),
    )
    .unwrap();

    struct SpyHost {
        inner: LocalHost,
        seen_scripts: Arc<Mutex<Vec<(String, bool)>>>,
        offline_mode: Arc<std::sync::atomic::AtomicBool>,
    }
    impl Host for SpyHost {
        fn name(&self) -> &str {
            self.inner.name()
        }
        fn run(&self, script: &str, args: &[&str]) -> Result<String, String> {
            if self.offline_mode.load(std::sync::atomic::Ordering::Relaxed) {
                return Err("ssh: connect to host box port 22: Connection refused".into());
            }
            self.inner.run(script, args)
        }
        fn run_with_input(
            &self,
            script: &str,
            args: &[&str],
            input: Option<&[u8]>,
        ) -> Result<String, String> {
            self.seen_scripts
                .lock()
                .unwrap()
                .push((script.to_owned(), input.is_some()));
            if self.offline_mode.load(std::sync::atomic::Ordering::Relaxed) {
                return Err("ssh: connect to host box port 22: Connection refused".into());
            }
            self.inner.run_with_input(script, args, input)
        }
        fn git_url(&self, path: &str) -> String {
            self.inner.git_url(path)
        }
        fn git_env(&self) -> Result<Vec<(String, String)>, String> {
            self.inner.git_env()
        }
    }

    let spy = SpyHost {
        inner: LocalHost {
            name: f.host.name.clone(),
            home: f.host.home.clone(),
        },
        seen_scripts: Arc::new(Mutex::new(Vec::new())),
        offline_mode: Arc::new(std::sync::atomic::AtomicBool::new(false)),
    };

    let task = create_task(
        &CreateTaskOptions {
            path: f.repo.clone(),
            host: Some("box".into()),
            trust: true,
            ..Default::default()
        },
        Some(&spy),
        &f.stores,
    )
    .unwrap();
    assert_eq!(task.backend, TaskBackendKind::RemoteHandoff);
    assert!(task.handoff_id.is_some());

    // Verify stdin `/bin/sh -s` was invoked for setup and received quotes + backslash safely.
    assert!(
        spy.seen_scripts
            .lock()
            .unwrap()
            .iter()
            .any(|(s, has_in)| s == "/bin/sh -s" && *has_in)
    );
    let recorded = std::fs::read_to_string(&marker).unwrap();
    assert!(recorded.contains(&task.id), "{recorded}");
    assert!(recorded.contains("it's \\ok"), "{recorded}");

    // Pane update propagates to both tasks.json and handoffs.json.
    let updated = set_task_pane(&task.id, Some(42), &f.stores).unwrap();
    assert_eq!(updated.pane, Some(42));
    assert_eq!(
        f.stores
            .handoffs
            .get(task.handoff_id.as_deref().unwrap())
            .unwrap()
            .pane,
        Some(42)
    );

    // Offline cleanup with `defer_on_offline: true` marks `pending_cleanup = true` in both stores.
    spy.offline_mode
        .store(true, std::sync::atomic::Ordering::Relaxed);
    let defer_out = cleanup_task(
        &task.id,
        &CleanupTaskOptions {
            force: false,
            run_teardown: false,
            defer_on_offline: true,
        },
        Some(&spy),
        &f.stores,
    )
    .unwrap();
    assert!(defer_out.deferred);
    assert!(defer_out.message.contains("Deferred"), "{}", defer_out.message);
    assert!(f.stores.tasks.get(&task.id).unwrap().pending_cleanup);
    assert!(
        f.stores
            .handoffs
            .get(task.handoff_id.as_deref().unwrap())
            .unwrap()
            .pending_cleanup
    );

    // Reconcile sync: removing from handoffs.json removes from tasks.json on list_tasks.
    f.stores
        .handoffs
        .remove(task.handoff_id.as_deref().unwrap())
        .unwrap();
    assert!(list_tasks(&f.stores).is_empty());
}

#[test]
fn remote_handoff_teardown_defers_on_offline_and_fails_on_script_error() {
    let f = TaskFixture::new("remote-teardown-defer");
    let td_marker = f.dir.join("teardown-ran.txt");
    std::fs::write(
        f.repo.join(".thurm.toml"),
        format!(
            "[task]\nteardown = [\"echo ok > {}\"]\n",
            td_marker.display()
        ),
    )
    .unwrap();

    struct ToggleHost {
        inner: LocalHost,
        offline_mode: Arc<std::sync::atomic::AtomicBool>,
    }
    impl Host for ToggleHost {
        fn name(&self) -> &str {
            self.inner.name()
        }
        fn run(&self, script: &str, args: &[&str]) -> Result<String, String> {
            if self.offline_mode.load(std::sync::atomic::Ordering::Relaxed) {
                return Err("ssh: connect to host box port 22: Connection refused".into());
            }
            self.inner.run(script, args)
        }
        fn run_with_input(
            &self,
            script: &str,
            args: &[&str],
            input: Option<&[u8]>,
        ) -> Result<String, String> {
            if self.offline_mode.load(std::sync::atomic::Ordering::Relaxed) {
                return Err("ssh: connect to host box port 22: Connection refused".into());
            }
            self.inner.run_with_input(script, args, input)
        }
        fn git_url(&self, path: &str) -> String {
            self.inner.git_url(path)
        }
        fn git_env(&self) -> Result<Vec<(String, String)>, String> {
            self.inner.git_env()
        }
    }

    let host = ToggleHost {
        inner: LocalHost {
            name: f.host.name.clone(),
            home: f.host.home.clone(),
        },
        offline_mode: Arc::new(std::sync::atomic::AtomicBool::new(false)),
    };

    let task = create_task(
        &CreateTaskOptions {
            path: f.repo.clone(),
            host: Some("box".into()),
            trust: true,
            ..Default::default()
        },
        Some(&host),
        &f.stores,
    )
    .unwrap();
    let hid = task.handoff_id.as_deref().unwrap().to_owned();

    // Host goes offline before cleanup with trusted teardown + defer_on_offline: true.
    host.offline_mode
        .store(true, std::sync::atomic::Ordering::Relaxed);
    let defer_out = cleanup_task(
        &task.id,
        &CleanupTaskOptions {
            force: false,
            run_teardown: true,
            defer_on_offline: true,
        },
        Some(&host),
        &f.stores,
    )
    .unwrap();
    assert!(!defer_out.branch_deleted);
    assert!(defer_out.deferred);
    assert!(defer_out.message.contains("Deferred"), "{}", defer_out.message);
    assert!(!td_marker.exists());
    assert!(f.stores.tasks.get(&task.id).unwrap().pending_cleanup);
    assert!(f.stores.handoffs.get(&hid).unwrap().pending_cleanup);

    // Online failing teardown command (even if command text contains "offline") must NOT defer.
    host.offline_mode
        .store(false, std::sync::atomic::Ordering::Relaxed);
    std::fs::write(
        f.repo.join(".thurm.toml"),
        "[task]\nteardown = [\"offline_flag=1; echo boom >&2; exit 1\"]\n",
    )
    .unwrap();
    let info = trust_project(&f.repo, &f.stores).unwrap();
    set_project_trusted(&f.repo, info.sha256.as_deref().unwrap(), &f.stores).unwrap();
    let err = cleanup_task(
        &task.id,
        &CleanupTaskOptions {
            force: false,
            run_teardown: true,
            defer_on_offline: true,
        },
        Some(&host),
        &f.stores,
    )
    .unwrap_err();
    assert!(err.contains("teardown command failed"), "{err}");
}

#[test]
fn jj_workspace_lifecycle_with_mock_jj() {
    let _guard = JJ_ENV_LOCK.lock().unwrap();
    let f = TaskFixture::new("jj-mock");
    // Pure non-git `.jj` repository (remove `.git`).
    std::fs::remove_dir_all(f.repo.join(".git")).unwrap();
    std::fs::create_dir_all(f.repo.join(".jj")).unwrap();

    let log_file = f.dir.join("jj-invocations.log");
    let mock_jj = f.dir.join("jj");
    let script = format!(
        r#"#!/bin/sh
echo "$*" >> "{log}"
repo=""
if [ "$1" = "--repository" ]; then
    repo="$2"
    shift 2
fi
case "$1" in
  workspace)
    case "$2" in
      add)
        shift 2
        slug=""
        wt=""
        while [ $# -gt 0 ]; do
          case "$1" in
            --name) slug="$2"; shift 2 ;;
            --revision) shift 2 ;;
            *) wt="$1"; shift ;;
          esac
        done
        mkdir -p "$wt/.jj"
        echo "working" > "$wt/file.txt"
        exit 0
        ;;
      list)
        echo "default: abcdef12"
        exit 0
        ;;
      forget)
        exit 0
        ;;
    esac
    ;;
  log)
    if echo "$*" | grep -q "conflict"; then
      echo "false"
    elif echo "$*" | grep -q "~empty()"; then
      echo "2222222222222222"
    elif echo "$*" | grep -q "empty"; then
      echo "true"
    elif echo "$*" | grep -q "commit_id ++"; then
      echo "1111111111111111"
    else
      echo "2222222222222222"
    fi
    exit 0
    ;;
  status)
    echo "The working copy has no changes."
    exit 0
    ;;
  diff)
    printf 'diff --git a/file.txt b/file.txt\nnew file mode 100644\n--- /dev/null\n+++ b/file.txt\n@@ -0,0 +1 @@\n+working\n'
    printf 'diff --git a/.env b/.env\nnew file mode 100644\n--- /dev/null\n+++ b/.env\n@@ -0,0 +1 @@\n+SECRET=1\n'
    exit 0
    ;;
  rebase|squash|bookmark|op)
    exit 0
    ;;
esac
exit 0
"#,
        log = log_file.display()
    );
    std::fs::write(&mock_jj, script).unwrap();
    std::fs::set_permissions(&mock_jj, std::fs::Permissions::from_mode(0o755)).unwrap();

    unsafe { std::env::set_var("THURM_JJ", &mock_jj) };
    let res = (|| {
        let task = create_task(
            &CreateTaskOptions {
                path: f.repo.clone(),
                base: Some("main@origin".into()),
                backend: TaskBackend::JjWorkspace,
                ..Default::default()
            },
            None,
            &f.stores,
        )?;
        assert_eq!(task.backend, TaskBackendKind::JjWorkspace);
        assert!(task.repo_id.contains("-jj-"), "{}", task.repo_id);

        let diff = diff_task(&task.id, None, &f.stores)?;
        assert!(diff.diff.files.iter().any(|x| x.path == "file.txt"));
        assert!(
            !diff.diff.files.iter().any(|x| x.path == ".env"),
            "secret leaked in jj diff"
        );

        let merged = merge_task(&task.id, &MergeTaskOptions::default(), None, &f.stores)?;
        assert!(merged.merged);
        assert_eq!(merged.target_branch, "@");
        assert!(merged.message.contains("into @."), "{}", merged.message);

        let cl_out = cleanup_task(
            &task.id,
            &CleanupTaskOptions {
                force: false,
                run_teardown: false,
                defer_on_offline: false,
            },
            None,
            &f.stores,
        )?;
        assert!(!cl_out.deferred);
        let log_txt = std::fs::read_to_string(&log_file).unwrap();
        assert!(log_txt.contains("--revision main@origin"), "{log_txt}");
        assert!(log_txt.contains("workspace forget"), "{log_txt}");
        assert!(
            !log_txt.contains("bookmark set"),
            "default jj merge must not set bookmark: {log_txt}"
        );

        // Explicit target_branch runs `jj bookmark set` and reports that bookmark name.
        let t_bm = create_task(
            &CreateTaskOptions {
                path: f.repo.clone(),
                backend: TaskBackend::JjWorkspace,
                ..Default::default()
            },
            None,
            &f.stores,
        )?;
        let merged_bm = merge_task(
            &t_bm.id,
            &MergeTaskOptions {
                strategy: MergeStrategy::Squash,
                target_branch: Some("feat-bm".into()),
                force: false,
            },
            None,
            &f.stores,
        )?;
        assert_eq!(merged_bm.target_branch, "feat-bm");
        let log_txt_bm = std::fs::read_to_string(&log_file).unwrap();
        assert!(
            log_txt_bm.contains("bookmark set feat-bm -r @"),
            "{log_txt_bm}"
        );
        cleanup_task(&t_bm.id, &CleanupTaskOptions::default(), None, &f.stores)?;
        Ok::<(), String>(())
    })();
    unsafe { std::env::remove_var("THURM_JJ") };
    res.unwrap();
}

#[test]
fn jj_workspace_non_forced_cleanup_refuses_unmerged_and_succeeds_after_merge_and_ff_only() {
    let _guard = JJ_ENV_LOCK.lock().unwrap();
    let f = TaskFixture::new("jj-nonforce-cleanup");
    std::fs::remove_dir_all(f.repo.join(".git")).unwrap();
    std::fs::create_dir_all(f.repo.join(".jj")).unwrap();

    let dirty_flag = f.dir.join("jj-dirty");
    let mock_jj = f.dir.join("jj");
    let script = format!(
        r#"#!/bin/sh
if [ "$1" = "--repository" ]; then
    shift 2
fi
case "$1" in
  workspace)
    case "$2" in
      add)
        shift 2
        wt=""
        while [ $# -gt 0 ]; do
          case "$1" in
            --name|--revision) shift 2 ;;
            *) wt="$1"; shift ;;
          esac
        done
        mkdir -p "$wt/.jj"
        echo "working" > "$wt/file.txt"
        exit 0
        ;;
      list)
        echo "default: abcdef12"
        exit 0
        ;;
      forget)
        exit 0
        ;;
    esac
    ;;
  log)
    if echo "$*" | grep -q "conflict"; then
      echo "false"
    elif echo "$*" | grep -q "~empty()"; then
      echo "2222222222222222"
    elif echo "$*" | grep -q "empty"; then
      echo "true"
    else
      echo "1111111111111111"
    fi
    exit 0
    ;;
  status)
    if [ -f "{dirty_flag}" ]; then
      echo "Working copy changes:"
      echo "M file.txt"
    else
      echo "The working copy has no changes."
    fi
    exit 0
    ;;
  rebase|squash|bookmark|op)
    exit 0
    ;;
esac
exit 0
"#,
        dirty_flag = dirty_flag.display()
    );
    std::fs::write(&mock_jj, script).unwrap();
    std::fs::set_permissions(&mock_jj, std::fs::Permissions::from_mode(0o755)).unwrap();

    unsafe { std::env::set_var("THURM_JJ", &mock_jj) };
    let res = (|| {
        // 1. Unmerged workspace refuses non-forced cleanup on both dirty status and non-empty commit.
        let t_merge = create_task(
            &CreateTaskOptions {
                path: f.repo.clone(),
                backend: TaskBackend::JjWorkspace,
                ..Default::default()
            },
            None,
            &f.stores,
        )?;
        std::fs::write(&dirty_flag, "1").unwrap();
        let err_dirty = cleanup_task(
            &t_merge.id,
            &CleanupTaskOptions::default(),
            None,
            &f.stores,
        )
        .unwrap_err();
        assert!(err_dirty.contains("uncommitted"), "{err_dirty}");

        std::fs::remove_file(&dirty_flag).unwrap();
        let err_unmerged = cleanup_task(
            &t_merge.id,
            &CleanupTaskOptions::default(),
            None,
            &f.stores,
        )
        .unwrap_err();
        assert!(err_unmerged.contains("unmerged"), "{err_unmerged}");

        // 2. After MergeStrategy::Merge (which leaves `<slug>@` non-empty and status dirty in real jj),
        // non-forced cleanup succeeds.
        std::fs::write(&dirty_flag, "1").unwrap();
        let merged = merge_task(
            &t_merge.id,
            &MergeTaskOptions {
                strategy: MergeStrategy::Merge,
                target_branch: None,
                force: false,
            },
            None,
            &f.stores,
        )?;
        assert!(merged.merged);
        assert_eq!(merged.target_branch, "@");
        cleanup_task(
            &t_merge.id,
            &CleanupTaskOptions::default(),
            None,
            &f.stores,
        )?;
        assert!(f.stores.tasks.get(&t_merge.id).is_none());

        // 3. After MergeStrategy::FfOnly, non-forced cleanup also succeeds.
        let t_ff = create_task(
            &CreateTaskOptions {
                path: f.repo.clone(),
                backend: TaskBackend::JjWorkspace,
                ..Default::default()
            },
            None,
            &f.stores,
        )?;
        let merged_ff = merge_task(
            &t_ff.id,
            &MergeTaskOptions {
                strategy: MergeStrategy::FfOnly,
                target_branch: None,
                force: false,
            },
            None,
            &f.stores,
        )?;
        assert!(merged_ff.merged);
        assert_eq!(merged_ff.target_branch, "@");
        cleanup_task(
            &t_ff.id,
            &CleanupTaskOptions::default(),
            None,
            &f.stores,
        )?;
        assert!(f.stores.tasks.get(&t_ff.id).is_none());
        Ok::<(), String>(())
    })();
    unsafe { std::env::remove_var("THURM_JJ") };
    res.unwrap();
}

fn pid_is_alive(pid: i32) -> bool {
    #[cfg(target_os = "linux")]
    {
        if unsafe { libc::kill(pid, 0) } != 0 {
            return false;
        }
        if let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat"))
            && let Some((_, rest)) = stat.rsplit_once(") ")
            && matches!(rest.as_bytes().first(), Some(b'Z' | b'X'))
        {
            return false;
        }
        true
    }
    #[cfg(not(target_os = "linux"))]
    {
        unsafe { libc::kill(pid, 0) == 0 }
    }
}

#[test]
fn run_cmd_bounded_kills_process_group_on_timeout_and_output_cap() {
    let dir = std::env::temp_dir().join(format!("thurm-pgkill-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let pid_file = dir.join("child.pid");

    // 1. Timeout kills both shell and background grandchild in its process group.
    let mut cmd = Command::new("/bin/sh");
    cmd.arg("-c").arg(format!(
        "sleep 30 & echo $! > {}; wait",
        pid_file.display()
    ));
    let out = run_cmd_bounded(cmd, Duration::from_millis(200), 1024, 1024).unwrap();
    assert!(out.timed_out);
    if let Ok(pid_str) = std::fs::read_to_string(&pid_file)
        && let Ok(pid) = pid_str.trim().parse::<i32>()
    {
        // Poll briefly for kernel/init reaping and treat Linux zombie ('Z'/'X') states as dead.
        let deadline = Instant::now() + Duration::from_millis(500);
        while pid_is_alive(pid) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            !pid_is_alive(pid),
            "grandchild pid {pid} survived process-group kill!"
        );
    }

    // 2. Output cap terminates runaway stdout promptly.
    let mut cap_cmd = Command::new("/bin/sh");
    cap_cmd.arg("-c").arg("yes hello");
    let cap_out = run_cmd_bounded(cap_cmd, Duration::from_secs(5), 256, 256).unwrap();
    assert!(cap_out.stdout_capped);
    assert_eq!(cap_out.stdout.len(), 256);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn handoff_bundle_compaction_and_secret_redaction() {
    let mut input = HandoffBundleInput {
        mode: HandoffMode::Continue,
        source_agent: Some("claude".into()),
        target_agent: "codex".into(),
        instruction: Some("Continue\x00work".into()),
        ..Default::default()
    };
    input.diff = Some(thurm_proto::GitDiff {
        root: "/repo".into(),
        branch: "main".into(),
        files: vec![thurm_proto::GitDiffFile {
            path: ".env".into(),
            old_path: None,
            status: thurm_proto::GitFileStatus::Modified,
            added: 1,
            removed: 0,
            patch: "+API=secret".into(),
            binary: false,
            truncated: false,
        }],
        truncated: false,
    });
    let out = build_handoff_bundle(&input);
    assert_eq!(out.omitted_secret_files, 1);
    assert!(!out.prompt.contains("API=secret"));
    assert!(!out.prompt.contains('\0'));
}

#[test]
fn reconcile_handoffs_concurrent_with_registration_never_prunes_live_tasks() {
    let f = TaskFixture::new("reconcile-toctou");
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stores = f.stores.clone();

    std::thread::scope(|s| {
        for r_idx in 0..4 {
            let st = &stores;
            let stop_flag = &stop;
            s.spawn(move || {
                while !stop_flag.load(std::sync::atomic::Ordering::Relaxed) {
                    let res = st.tasks.reconcile_handoffs(&st.handoffs);
                    assert!(res.is_ok(), "reconcile #{r_idx} failed: {res:?}");
                }
            });
        }

        let mut writers = Vec::new();
        for w in 0..4 {
            let st = &stores;
            writers.push(s.spawn(move || {
                for j in 0..30 {
                    let slug = format!("w{w}-t{j}");
                    let id = format!("box/r/{slug}");
                    let h = Handoff {
                        id: id.clone(),
                        host: "box".into(),
                        repo: "/tmp/r".into(),
                        repo_id: "r".into(),
                        slug: slug.clone(),
                        branch: format!("agent/{slug}"),
                        mirror: "/tmp/m.git".into(),
                        worktree: format!("/tmp/wt/{slug}"),
                        base: "deadbeef".into(),
                        wip: false,
                        git_remote: "thurm-box".into(),
                        created: 1,
                        fetched_at: None,
                        fetched: None,
                        fetch_error: None,
                        pane: None,
                        pending_cleanup: false,
                    };
                    st.handoffs.put(&h).unwrap();
                    let rec = TaskRecord {
                        id: id.clone(),
                        host: "box".into(),
                        repo: "/tmp/r".into(),
                        repo_id: "r".into(),
                        slug: slug.clone(),
                        branch: format!("agent/{slug}"),
                        worktree: format!("/tmp/wt/{slug}"),
                        base: "deadbeef".into(),
                        wip: false,
                        backend: TaskBackendKind::RemoteHandoff,
                        preset: None,
                        prompt: None,
                        pane: None,
                        compare_group: None,
                        handoff_id: Some(id),
                        created: 1,
                        status: TaskStatus::Active,
                        pending_cleanup: false,
                    };
                    st.tasks.put(&rec).unwrap();
                }
            }));
        }
        for w in writers {
            w.join().unwrap();
        }
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
    });

    let tasks = list_tasks(&stores);
    assert_eq!(
        tasks.len(),
        120,
        "reconcile_handoffs pruned live RemoteHandoff task(s) during concurrent registration"
    );

    // Removing one handoff from handoffs.json still prunes its task on reconcile.
    stores.handoffs.remove("box/r/w0-t0").unwrap();
    let after = list_tasks(&stores);
    assert_eq!(after.len(), 119);
    assert!(after.iter().all(|t| t.id != "box/r/w0-t0"));
}

#[test]
fn git_safety_blocks_all_dangerous_local_config_keys_and_fifo_files() {
    for (key, val) in [
        ("core.sshCommand", "evil-ssh"),
        ("core.gitProxy", "evil-proxy"),
        ("core.askPass", "evil-askpass"),
        ("core.alternateRefsCommand", "evil-alt"),
        ("merge.default", "evil"),
        ("merge.evil.driver", "evil-merge"),
        ("diff.external", "evil-diff"),
        ("diff.evil.command", "evil-diff-cmd"),
        ("diff.evil.textconv", "evil-textconv"),
        ("commit.gpgSign", "true"),
        ("tag.gpgSign", "true"),
        ("gpg.program", "evil-gpg"),
        ("gpg.ssh.program", "evil-ssh-gpg"),
        ("remote.origin.uploadpack", "evil-up"),
        ("remote.origin.receivepack", "evil-rp"),
        ("remote.origin.proxy", "evil-rp-proxy"),
        ("uploadpack.packObjectsHook", "evil-pack"),
        ("credential.helper", "!evil"),
        ("credential.https://example.com.helper", "!evil"),
        ("protocol.ext.allow", "always"),
    ] {
        let f = TaskFixture::new("unsafe-key");
        git(&f.repo, &["config", key, val]);
        assert!(
            ensure_repo_safe(&f.repo).is_err(),
            "expected ensure_repo_safe to reject {key}={val}"
        );
    }

    // Global scope remains permitted.
    assert!(!config_output_is_unsafe(
        Some(0),
        "global\0commit.gpgsign\ntrue\0"
    ));
    // Local/worktree/command scopes fail closed.
    assert!(config_output_is_unsafe(
        Some(0),
        "local\0gpg.ssh.program\nevil\0"
    ));

    // FIFOs never block in read_private_file_nofollow or SafeFileLock::acquire.
    let f = TaskFixture::new("fifo-safety");
    let fifo = f.dir.join("trap.fifo");
    let c_fifo = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) }, 0);
    assert!(read_private_file_nofollow(&fifo, 1024, false).is_err());
    assert!(SafeFileLock::acquire(&fifo).is_err());
}

#[test]
fn run_cmd_bounded_kills_grandchild_ignoring_sigterm_within_budget() {
    let mut cmd = Command::new("/bin/sh");
    cmd.arg("-c").arg("trap '' TERM; sleep 10 &");
    let start = std::time::Instant::now();
    let out = run_cmd_bounded(cmd, Duration::from_millis(200), 1024, 1024).unwrap();
    let elapsed = start.elapsed();
    assert!(out.timed_out);
    assert!(
        elapsed < Duration::from_secs(1),
        "expected SIGKILL fallback well under 1s, took {elapsed:?}"
    );
}

#[test]
fn resolve_worktree_preserves_trailing_space_with_unspaced_sibling_repo() {
    let f = TaskFixture::new("trailing-space-sibling");
    // Fixture already created unspaced sibling `f.dir/repo` containing README.md ("hello\n").
    // Now create sibling `f.dir/repo ` (trailing space) with its own distinct commit & subdirectory.
    let spaced_repo = f.dir.join("repo ");
    let spaced_subdir = spaced_repo.join("nested");
    std::fs::create_dir_all(&spaced_subdir).unwrap();
    git(&spaced_repo, &["init", "-q", "-b", "main"]);
    git(&spaced_repo, &["config", "user.name", "Tester"]);
    git(&spaced_repo, &["config", "user.email", "tester@example.org"]);
    std::fs::write(spaced_repo.join("SPACED_ONLY.txt"), "from spaced repo\n").unwrap();
    git(&spaced_repo, &["add", "."]);
    git(&spaced_repo, &["commit", "-q", "-m", "spaced commit"]);

    let canon_spaced = std::fs::canonicalize(&spaced_repo).unwrap();
    let canon_unspaced = std::fs::canonicalize(&f.repo).unwrap();
    assert_ne!(canon_spaced, canon_unspaced);

    // handoff::toplevel preserves the trailing space too.
    assert_eq!(
        handoff::toplevel(&spaced_subdir).unwrap(),
        canon_spaced,
        "handoff::toplevel must resolve the trailing-space repository, not its unspaced sibling"
    );

    let record = create_task(
        &CreateTaskOptions {
            path: spaced_subdir.clone(),
            host: None,
            branch: Some("agent/spaced".into()),
            base: None,
            backend: TaskBackend::GitWorktree,
            preset: Some("claude".into()),
            prompt: None,
            compare_group: None,
            trust: false,
            no_setup: true,
        },
        None,
        &f.stores,
    )
    .expect("create_task for trailing-space repo");

    assert_eq!(
        PathBuf::from(&record.repo),
        canon_spaced,
        "create_task must resolve repo to the trailing-space repository"
    );
    assert!(
        Path::new(&record.worktree).join("SPACED_ONLY.txt").is_file(),
        "prepared worktree must check out the trailing-space repo, not the unspaced sibling"
    );
    assert!(
        !Path::new(&record.worktree).join("README.md").exists(),
        "prepared worktree must not check out files from the unspaced sibling repo"
    );

    let _ = cleanup_task(
        &record.id,
        &CleanupTaskOptions {
            force: true,
            run_teardown: false,
            defer_on_offline: false,
        },
        None,
        &f.stores,
    );
}

#[test]
fn handoff_snapshot_preserves_trailing_space_in_separate_git_dir() {
    let f = TaskFixture::new("separate-gitdir-space");
    let work_tree = f.dir.join("worktree-repo");
    let separate_git_dir = f.dir.join("custom-gitdir ");
    std::fs::create_dir_all(&work_tree).unwrap();

    let out = Command::new("git")
        .arg("init")
        .arg("-q")
        .arg("-b")
        .arg("main")
        .arg("--separate-git-dir")
        .arg(&separate_git_dir)
        .arg(&work_tree)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .expect("git init --separate-git-dir");
    assert!(
        out.status.success(),
        "git init --separate-git-dir failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    git(&work_tree, &["config", "user.name", "Tester"]);
    git(&work_tree, &["config", "user.email", "tester@example.org"]);
    std::fs::write(work_tree.join("base.txt"), "v1\n").unwrap();
    git(&work_tree, &["add", "."]);
    git(&work_tree, &["commit", "-q", "-m", "init"]);

    // Add a dirty modification + untracked file so snapshot creates a temp index inside `git_dir`.
    std::fs::write(work_tree.join("base.txt"), "v2\n").unwrap();
    std::fs::write(work_tree.join("new.txt"), "untracked\n").unwrap();

    // Ensure the unspaced sibling path does not exist, so trimming `--absolute-git-dir` would fail.
    let unspaced = f.dir.join("custom-gitdir");
    assert!(!unspaced.exists());

    let snap = handoff::snapshot(&work_tree)
        .expect("handoff::snapshot must preserve trailing space in --separate-git-dir");
    assert!(snap.wip, "expected WIP snapshot for dirty working tree");
    let files = git(
        &work_tree,
        &["ls-tree", "-r", "--name-only", &snap.commit],
    );
    assert!(files.contains("base.txt"));
    assert!(files.contains("new.txt"));
    assert!(!unspaced.exists(), "must not touch unspaced sibling path");
}

#[test]
fn resolve_worktree_preserves_trailing_newline_with_undelimited_sibling_repo() {
    let f = TaskFixture::new("trailing-newline-sibling");
    // Fixture already created sibling `f.dir/repo` containing README.md ("hello\n").
    // Now create sibling `f.dir/repo\n` whose directory name literally ends in a line feed.
    let lf_repo = f.dir.join("repo\n");
    let lf_subdir = lf_repo.join("nested");
    std::fs::create_dir_all(&lf_subdir).unwrap();
    git(&lf_repo, &["init", "-q", "-b", "main"]);
    git(&lf_repo, &["config", "user.name", "Tester"]);
    git(&lf_repo, &["config", "user.email", "tester@example.org"]);
    std::fs::write(lf_repo.join("NEWLINE_ONLY.txt"), "from lf repo\n").unwrap();
    git(&lf_repo, &["add", "."]);
    git(&lf_repo, &["commit", "-q", "-m", "lf commit"]);

    let canon_lf = std::fs::canonicalize(&lf_repo).unwrap();
    let canon_plain = std::fs::canonicalize(&f.repo).unwrap();
    assert_ne!(canon_lf, canon_plain);

    assert_eq!(
        handoff::toplevel(&lf_subdir).unwrap(),
        canon_lf,
        "handoff::toplevel must strip only Git's single trailing newline"
    );

    let record = create_task(
        &CreateTaskOptions {
            path: lf_subdir.clone(),
            host: None,
            branch: Some("agent/lf-repo".into()),
            base: None,
            backend: TaskBackend::GitWorktree,
            preset: Some("claude".into()),
            prompt: None,
            compare_group: None,
            trust: false,
            no_setup: true,
        },
        None,
        &f.stores,
    )
    .expect("create_task for trailing-newline repo");

    assert_eq!(
        PathBuf::from(&record.repo),
        canon_lf,
        "create_task must resolve repo to the trailing-newline directory, not its sibling"
    );
    assert!(
        Path::new(&record.worktree).join("NEWLINE_ONLY.txt").is_file(),
        "prepared worktree must check out the trailing-newline repo"
    );
    assert!(
        !Path::new(&record.worktree).join("README.md").exists(),
        "prepared worktree must not check out files from the sibling repo"
    );

    let _ = cleanup_task(
        &record.id,
        &CleanupTaskOptions {
            force: true,
            run_teardown: false,
            defer_on_offline: false,
        },
        None,
        &f.stores,
    );
}
