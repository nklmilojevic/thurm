use super::*;
use std::fs::File;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::os::unix::{fs::DirBuilderExt, process::CommandExt};
use std::path::Path;
use std::process::{Command, Stdio};

pub(super) fn trusted(path: &Path, roots: &[PathBuf]) -> Result<String, String> {
    if !path.is_absolute() || !path.is_dir() {
        return Err("invalid project directory".into());
    }
    let path = path
        .canonicalize()
        .map_err(|_| "cannot resolve project directory")?;
    let name = path
        .to_str()
        .filter(|s| s.len() <= 4096 && !s.chars().any(char::is_control))
        .ok_or("invalid directory name")?;
    if !roots
        .iter()
        .any(|root| root.is_absolute() && path.starts_with(root))
    {
        return Err("outside trusted project roots".into());
    }
    Ok(name.into())
}

pub(super) fn verify(cwd: &str, roots: &[PathBuf]) -> Result<(), String> {
    if trusted(Path::new(cwd), roots)? != cwd {
        return Err("project path changed".into());
    }
    Ok(())
}

#[derive(Serialize, Deserialize, Clone)]
pub(super) struct Plan {
    source: String,
    head: String,
    pub(super) dest: String,
}

impl Plan {
    pub(super) fn new(source: &str, roots: &[PathBuf], head: String) -> Result<Self, String> {
        let root = roots
            .iter()
            .filter(|r| Path::new(source).starts_with(r))
            .max_by_key(|r| r.components().count())
            .ok_or("no trusted root")?;
        let dest = root.join(format!(".thurm-task-{}", id()?));
        Ok(Self {
            source: source.into(),
            head,
            dest: dest.to_str().ok_or("invalid root")?.into(),
        })
    }

    pub(super) fn create(self, roots: &[PathBuf]) -> Result<Prepared, String> {
        verify(&self.source, roots)?;
        let dest = Path::new(&self.dest);
        let parent = dest
            .parent()
            .and_then(Path::to_str)
            .ok_or("invalid worktree destination")?;
        if !roots.contains(&PathBuf::from(parent))
            || !dest
                .file_name()
                .is_some_and(|n| n.to_string_lossy().starts_with(".thurm-task-"))
        {
            return Err("worktree root changed".into());
        }
        verify(parent, roots)?;
        repository(&self.source, roots)?;
        safe_config(&self.source)?;
        if head(&self.source)? != self.head {
            return Err("checkout changed since preview".into());
        }
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(dest)
            .map_err(|_| "cannot reserve worktree directory")?;
        let prepared = Prepared {
            directory: open_directory(dest)?,
            plan: self,
        };
        let plan = &prepared.plan;
        prepared.check_identity(roots)?;
        if let Err(err) = git(
            &plan.source,
            &[
                "worktree", "add", "--detach", "--quiet", "--", &plan.dest, &plan.head,
            ],
        ) {
            // An unsuccessful add may have left a partial checkout. Only
            // release our original reservation if it is still empty.
            if prepared.check_identity(roots).is_ok() {
                let _ = std::fs::remove_dir(&plan.dest);
            }
            return Err(err);
        }
        prepared.check_identity(roots)?;
        Ok(prepared)
    }
}

fn open_directory(path: &Path) -> Result<File, String> {
    File::options()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)
        .map_err(|_| "cannot open worktree directory".into())
}

// Keep the original inode pinned across the readiness handshake. Never clean
// up by path alone, or after handing the directory to a provider.
pub(super) struct Prepared {
    plan: Plan,
    directory: File,
}

impl Prepared {
    fn check_identity(&self, roots: &[PathBuf]) -> Result<(), String> {
        let dest = &self.plan.dest;
        verify(dest, roots)?;
        let original = self.directory.metadata().map_err(|_| "lost worktree")?;
        let current = std::fs::symlink_metadata(dest).map_err(|_| "lost worktree")?;
        if (original.dev(), original.ino()) != (current.dev(), current.ino()) {
            return Err("worktree replaced".into());
        }
        Ok(())
    }

    fn remove_unused(&self, roots: &[PathBuf]) -> Result<(), String> {
        let Plan {
            source,
            dest,
            head: expected,
        } = &self.plan;
        self.check_identity(roots)?;
        verify(source, roots)?;
        repository(source, roots)?;
        safe_config(source)?;
        if !std::fs::symlink_metadata(Path::new(dest).join(".git")).is_ok_and(|m| m.is_file())
            || repository(dest, roots)? != *dest
        {
            return Err("worktree moved".into());
        }
        safe_config(dest)?;
        // Git's ordinary removal allows ignored files. Reject them too, along
        // with a new commit, an attached branch or local submodule changes.
        if head(dest)? != *expected
            || command(dest, &["symbolic-ref", "-q", "HEAD"])?.0 != 1
            || !git(
                dest,
                &[
                    "status",
                    "--porcelain=v1",
                    "-z",
                    "--ignored",
                    "--untracked-files=all",
                    "--ignore-submodules=none",
                ],
            )?
            .is_empty()
        {
            return Err("worktree changed".into());
        }
        self.check_identity(roots)?;
        git(source, &["worktree", "remove", "--", dest])?;
        Ok(())
    }

    pub(super) fn cancel(self, roots: &[PathBuf], reason: String) -> String {
        if let Err(err) = self.remove_unused(roots) {
            let message = format!("{reason}. Retained worktree at {} ({err})", self.plan.dest);
            // During shutdown the journal actor may already be gone.
            log::warn!("{message}");
            return message;
        }
        reason
    }
}

fn safe_config(cwd: &str) -> Result<(), String> {
    let result = command(
        cwd,
        &[
            "config",
            "--includes",
            "--show-scope",
            "-z",
            "--get-regexp",
            r"^(filter\..*\.(clean|smudge|process)|include\..*|includeif\..*|extensions\.worktreeconfig|core\.(attributesfile|hookspath)|remote\..*\.promisor|extensions\.partialclone)$",
        ],
    )?;
    if result.0 != 1 || !result.1.is_empty() {
        return Err("unsafe project Git configuration".into());
    }
    Ok(())
}

fn head(cwd: &str) -> Result<String, String> {
    let bytes = git(cwd, &["rev-parse", "--verify", "HEAD^{commit}"])?;
    let hash = std::str::from_utf8(&bytes)
        .map_err(|_| "invalid Git revision")?
        .trim();
    if !matches!(hash.len(), 40 | 64) || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("invalid Git revision".into());
    }
    Ok(hash.into())
}

fn repository(cwd: &str, roots: &[PathBuf]) -> Result<String, String> {
    let bytes = git(
        cwd,
        &[
            "rev-parse",
            "--path-format=absolute",
            "--show-toplevel",
            "--git-common-dir",
            "--absolute-git-dir",
        ],
    )?;
    let text = std::str::from_utf8(&bytes).map_err(|_| "invalid repository path")?;
    if text.lines().count() != 3 {
        return Err("cannot verify repository paths".into());
    }
    for path in text.lines() {
        verify(path, roots)?;
    }
    // Git writes administrative files here even for a detached checkout.
    let admin = Path::new(text.lines().nth(1).unwrap()).join("worktrees");
    match std::fs::symlink_metadata(admin) {
        Ok(meta) if meta.is_dir() => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        _ => Err("unsafe Git worktree metadata directory"),
    }?;
    Ok(text.lines().next().unwrap().to_owned())
}

// Porcelain v2 includes the staged blob IDs, even when a subsequent
// unstaged edit hides that change in the working file.
fn status_path(record: &[u8]) -> Option<&[u8]> {
    let fields = match record.first()? {
        b'1' => 9,
        b'u' => 11,
        b'?' => 2,
        _ => return None,
    };
    record.splitn(fields, |b| *b == b' ').nth(fields - 1)
}

fn fingerprint(top: &str, status: &[u8]) -> Option<String> {
    use std::os::fd::{AsRawFd, FromRawFd};
    let root = open_directory(Path::new(top)).ok()?;
    let mut hash = Sha256::new();
    hash.update(status);
    let mut remaining = 8 * 1024 * 1024;
    let mut buf = [0; 16384];
    for (index, record) in status
        .split(|b| *b == 0)
        .filter(|p| !p.is_empty())
        .enumerate()
    {
        if index >= 512 {
            return None;
        }
        let path = status_path(record)?;
        if record.starts_with(b"1 ") && (record[3] == b'D' || record.starts_with(b"1 D.")) {
            continue;
        }
        // Walk from the verified repository root. Never follow links, even
        // if a parent directory is replaced between status and open.
        let mut dir = root.try_clone().ok()?;
        let mut components = path.split(|b| *b == b'/').peekable();
        while let Some(part) = components.next() {
            if matches!(part, b"" | b"." | b"..") {
                return None;
            }
            let name = std::ffi::CString::new(part).ok()?;
            let last = components.peek().is_none();
            let flags = libc::O_RDONLY
                | libc::O_NOFOLLOW
                | libc::O_CLOEXEC
                | libc::O_NONBLOCK
                | if last { 0 } else { libc::O_DIRECTORY };
            let fd = unsafe { libc::openat(dir.as_raw_fd(), name.as_ptr(), flags) };
            if fd < 0 {
                if !last {
                    return None;
                }
                let len = unsafe {
                    libc::readlinkat(
                        dir.as_raw_fd(),
                        name.as_ptr(),
                        buf.as_mut_ptr().cast(),
                        buf.len(),
                    )
                };
                let target = buf.get(..usize::try_from(len).ok()?)?;
                if target.len() == buf.len() {
                    return None;
                }
                hash.update(b"link");
                hash.update(Sha256::digest(target));
                break;
            }
            dir = unsafe { File::from_raw_fd(fd) };
            if last {
                let meta = dir.metadata().ok()?;
                if !meta.is_file() || meta.len() > remaining {
                    return None;
                }
                let mut content = Sha256::new();
                let mut reader = dir.take(remaining + 1);
                loop {
                    let n = reader.read(&mut buf).ok()?;
                    if n == 0 {
                        break;
                    }
                    remaining = remaining.checked_sub(n as u64)?;
                    content.update(&buf[..n]);
                }
                hash.update(meta.mode().to_le_bytes());
                hash.update(content.finalize());
                break;
            }
        }
    }
    Some(format!("{:?}", hash.finalize().as_slice()))
}

pub(super) fn inspect(
    cwd: &str,
    isolated: bool,
    roots: &[PathBuf],
) -> Result<(String, String, Vec<String>), String> {
    let top = match repository(cwd, roots) {
        Ok(top) => top,
        Err(err) => {
            if isolated {
                return Err(err);
            }
            return Ok((
                String::new(),
                String::new(),
                vec!["Shared writable directory. Git state unavailable.".into()],
            ));
        }
    };
    safe_config(cwd)?;
    let head = head(cwd)?;
    let status = git(
        cwd,
        &[
            "status",
            "--porcelain=v2",
            "-z",
            "--no-renames",
            "--ignore-submodules=all",
            if isolated {
                "--untracked-files=normal"
            } else {
                "--untracked-files=all"
            },
        ],
    )?;
    let mut notes = vec![if isolated {
        format!("Detached at {head}. Local changes and untracked files are excluded.")
    } else {
        "Shared writable checkout includes local changes and untracked files.".into()
    }];
    let state = if isolated {
        format!("{:?}", Sha256::digest(&status).as_slice())
    } else {
        fingerprint(&top, &status).unwrap_or_else(|| {
            notes.push("Live checkout. File contents could not be fully verified. Only Git status will be checked.".into());
            format!("live-{:?}", Sha256::digest(&status).as_slice())
        })
    };
    let mut paths = status.split(|b| *b == 0).filter(|p| !p.is_empty());
    for path in paths.by_ref().take(24) {
        let status = match path.first() {
            Some(b'?') => "??",
            _ => path
                .get(2..4)
                .and_then(|xy| std::str::from_utf8(xy).ok())
                .unwrap_or("  "),
        };
        let name: String = String::from_utf8_lossy(status_path(path).unwrap_or(path))
            .chars()
            .filter(|c| !c.is_control())
            .take(157)
            .collect();
        notes.push(format!("{status} {name}"));
    }
    if paths.next().is_some() {
        notes.push("Additional paths omitted.".into());
    }
    Ok((head, state, notes))
}

fn git(cwd: &str, args: &[&str]) -> Result<Vec<u8>, String> {
    let (code, bytes) = command(cwd, args)?;
    if code != 0 {
        return Err("Git operation failed".into());
    }
    Ok(bytes)
}

fn command(cwd: &str, args: &[&str]) -> Result<(i32, Vec<u8>), String> {
    let binary = thurm_config::resolved_git();
    if !binary.is_absolute() {
        return Err("Git unavailable".into());
    }
    let mut cmd = Command::new(binary);
    cmd.env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_ALLOW_PROTOCOL", "")
        .env("GIT_TERMINAL_PROMPT", "0")
        .arg("-C")
        .arg(cwd);
    if args.first() != Some(&"config") {
        cmd.args(["-c", "core.hooksPath=/dev/null"]);
    }
    cmd.args([
        "-c",
        "core.fsmonitor=false",
        "-c",
        "core.quotepath=false",
        "-c",
        "core.untrackedCache=false",
        "-c",
        "submodule.recurse=false",
        "-c",
        "gc.auto=0",
    ])
    .args(args)
    .stdin(Stdio::null())
    .stderr(Stdio::null());
    run_command(&mut cmd, Duration::from_secs(5))
}

fn run_command(cmd: &mut Command, timeout: Duration) -> Result<(i32, Vec<u8>), String> {
    cmd.stdout(Stdio::piped()).process_group(0);
    let mut child = crate::pty::spawn_locked(cmd).map_err(|_| "cannot launch Git")?;
    let start = Instant::now();
    let mut bytes = Vec::new();
    let mut pipe = child.stdout.take().unwrap();
    let result = (|| {
        use std::os::fd::AsRawFd;
        if unsafe { libc::fcntl(pipe.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) } < 0 {
            return Err("Git pipe error");
        }
        let mut buf = [0; 8192];
        loop {
            if start.elapsed() > timeout {
                return Err("Git operation timed out");
            }
            match pipe.read(&mut buf) {
                Ok(0) => {
                    if let Ok(Some(status)) = child.try_wait() {
                        return Ok(status);
                    }
                }
                Ok(n) => {
                    if bytes.len() + n > 64 * 1024 {
                        return Err("Git output too large");
                    }
                    bytes.extend_from_slice(&buf[..n]);
                    continue;
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(_) => return Err("Git read failed"),
            }
            thread::sleep(Duration::from_millis(5));
        }
    })();
    match result {
        // try_wait reaped the leader. Never signal its ID again, even if
        // the exit was due to a signal.
        Ok(status) => Ok((status.code().ok_or("Git terminated")?, bytes)),
        Err(err) => {
            // The unreaped leader still owns this process group ID.
            unsafe {
                libc::kill(-(child.id() as libc::pid_t), libc::SIGKILL);
            }
            let _ = child.wait();
            Err(err.into())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    struct Repo(PathBuf);

    impl Repo {
        fn new() -> Self {
            let path = std::env::temp_dir()
                .canonicalize()
                .unwrap()
                .join(id().unwrap());
            fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
            let repo = Self(path);
            repo.git(&["init", "-q"]);
            fs::write(repo.0.join("tracked"), "committed").unwrap();
            fs::write(repo.0.join(".gitignore"), "ignored\n").unwrap();
            repo.git(&["add", "tracked", ".gitignore"]);
            repo.git(&[
                "-c",
                "user.email=test@example.com",
                "-c",
                "user.name=Test",
                "commit",
                "-qm",
                "base",
            ]);
            repo
        }

        fn git(&self, args: &[&str]) -> Vec<u8> {
            git(self.cwd(), args).unwrap()
        }

        fn cwd(&self) -> &str {
            self.0.to_str().unwrap()
        }

        fn roots(&self) -> &[PathBuf] {
            std::slice::from_ref(&self.0)
        }

        fn plan(&self) -> Plan {
            let (head, _, _) = inspect(self.cwd(), true, self.roots()).unwrap();
            Plan::new(self.cwd(), self.roots(), head).unwrap()
        }
    }

    impl Drop for Repo {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn detached_checkout_only_contains_committed_files() {
        let repo = Repo::new();
        fs::write(repo.0.join("tracked"), "dirty").unwrap();
        fs::write(repo.0.join("untracked"), "private").unwrap();
        let tree = repo.plan().create(repo.roots()).unwrap();
        let dest = Path::new(&tree.plan.dest);
        assert_eq!(fs::read(dest.join("tracked")).unwrap(), b"committed");
        assert!(!dest.join("untracked").exists());
        assert_eq!(fs::read(repo.0.join("tracked")).unwrap(), b"dirty");
        assert_eq!(fs::read(repo.0.join("untracked")).unwrap(), b"private");
    }

    #[test]
    fn cancelled_launch_removes_only_unused_clean_worktree() {
        let repo = Repo::new();
        let list = || repo.git(&["worktree", "list", "--porcelain"]);
        let original = list();
        let (tx, rx) = bounded(8);
        let mut actor = Actor {
            roots: repo.roots().to_vec(),
            journal: Journal::default(),
            storage: Storage::memory(),
            live: HashMap::new(),
            views: HashMap::new(),
            tx,
        };
        for change in [None, Some("tracked"), Some("ignored")] {
            let plan = repo.plan();
            let dest = PathBuf::from(&plan.dest);
            actor.launch(Job {
                id: id().unwrap(),
                input: json!({"cwd":dest}),
                checkout: Some(plan),
            });
            let Message::Ready(_, ack) = rx.recv_timeout(Duration::from_secs(10)).unwrap() else {
                panic!("checkout failed before readiness");
            };
            assert!(dest.join(".git").is_file());
            if let Some(file) = change {
                fs::write(dest.join(file), "keep me").unwrap();
            }
            ack.send(false).unwrap();
            let Message::Done(_, Err(reason)) = rx.recv_timeout(Duration::from_secs(10)).unwrap()
            else {
                panic!("provider must not run");
            };
            if let Some(file) = change {
                assert!(reason.contains(dest.to_str().unwrap()));
                assert_eq!(fs::read(dest.join(file)).unwrap(), b"keep me");
            } else {
                assert!(!dest.exists(), "{reason}");
                assert_eq!(list(), original);
            }
        }
    }

    #[test]
    fn shared_commit_rejects_second_edit_to_dirty_file() {
        let repo = Repo::new();
        let mut actor = Actor {
            roots: repo.roots().to_vec(),
            journal: Journal::default(),
            storage: Storage::memory(),
            live: HashMap::new(),
            views: HashMap::new(),
            tx: bounded(1).0,
        };
        let mut request = Request {
            req: json!({"pane":1,"provider":"fake","text":"start"}),
            pane: Some((1, repo.0.clone())),
            client: 1,
            local: true,
            reply: bounded(1).0,
        };
        let job = actor.begin(&request, "start").unwrap();
        let chat = actor.journal.chat(&job.id).unwrap();
        request.req = json!({"mode":"delegate","text":"task","isolation":"shared","seq":chat.seq,"provider":"fake"});
        let path = repo.0.join("tracked");
        fs::write(&path, "first").unwrap();
        let (preview, reply) = actor.preview(&request, chat).unwrap();
        request.req = json!({"preview_id":reply["preview_id"]});
        actor.journal.receipts.insert(
            id().unwrap(),
            Receipt {
                digest: [0; 32],
                issued: now(),
                scope: job.id,
                reply: Ok(reply),
                preview: Some(preview),
            },
        );
        assert!(actor.commit(&request).is_ok());
        fs::write(path, "other").unwrap();
        assert!(matches!(actor.commit(&request), Err(e) if e.contains("checkout changed")));
    }

    #[test]
    fn shared_state_tracks_index_and_nested_untracked_content() {
        let repo = Repo::new();
        let state = || inspect(repo.cwd(), false, repo.roots()).unwrap().1;
        let path = repo.0.join("tracked");
        let stage = |bytes| {
            fs::write(&path, bytes).unwrap();
            repo.git(&["add", "tracked"]);
            fs::write(&path, "same working file").unwrap();
            state()
        };
        assert_ne!(stage("one"), stage("two"));
        fs::create_dir(repo.0.join("new")).unwrap();
        let untracked = repo.0.join("new/file with spaces");
        fs::write(&untracked, "one").unwrap();
        let before = state();
        fs::write(&untracked, "two").unwrap();
        assert_ne!(before, state());
        File::create(untracked)
            .unwrap()
            .set_len(9 * 1024 * 1024)
            .unwrap();
        let (_, state, notes) = inspect(repo.cwd(), false, repo.roots()).unwrap();
        assert!(state.starts_with("live-"));
        assert!(notes.iter().any(|n| n.contains("Live checkout")));
    }

    #[test]
    fn fingerprint_never_follows_file_or_parent_links() {
        use std::os::unix::fs::symlink;
        let repo = Repo::new();
        let other = Repo::new();
        symlink(&other.0, repo.0.join("parent")).unwrap();
        assert!(fingerprint(repo.cwd(), b"? parent/tracked\0").is_none());
        let file = other.0.join("tracked");
        symlink(&file, repo.0.join("link")).unwrap();
        let before = fingerprint(repo.cwd(), b"? link\0").unwrap();
        fs::write(file, "outside").unwrap();
        assert_eq!(fingerprint(repo.cwd(), b"? link\0").unwrap(), before);
    }

    #[test]
    fn replaced_worktree_directory_is_preserved() {
        let repo = Repo::new();
        let prepared = repo.plan().create(repo.roots()).unwrap();
        let path = PathBuf::from(&prepared.plan.dest);
        fs::rename(&path, repo.0.join("moved")).unwrap();
        fs::create_dir(&path).unwrap();
        fs::write(path.join("user"), "preserved").unwrap();
        assert!(
            prepared
                .remove_unused(repo.roots())
                .unwrap_err()
                .contains("replaced")
        );
        assert_eq!(fs::read(path.join("user")).unwrap(), b"preserved");
    }

    #[test]
    fn timeout_stops_checkout_descendant() {
        let repo = Repo::new();
        let mut cmd = Command::new("/bin/sh");
        cmd.current_dir(&repo.0)
            .args(["-c", "(touch ready; sleep 1; touch escaped) & wait"]);
        assert_eq!(
            run_command(&mut cmd, Duration::from_millis(400)).unwrap_err(),
            "Git operation timed out"
        );
        assert!(repo.0.join("ready").exists());
        thread::sleep(Duration::from_secs(1));
        assert!(!repo.0.join("escaped").exists());
    }
}
