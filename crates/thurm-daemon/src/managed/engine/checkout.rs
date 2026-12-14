use super::*;
use std::fs::File;
use std::os::fd::{AsRawFd, FromRawFd};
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
            return Err(prepared.failed_add(roots, err));
        }
        prepared
            .check_identity(roots)
            .map_err(|err| prepared.retained(err))?;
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

    fn retained(&self, reason: String) -> String {
        let message = format!("{reason}. Retained worktree at {}", self.plan.dest);
        // During shutdown the journal actor may already be gone.
        log::warn!("{message}");
        message
    }

    fn failed_add(&self, roots: &[PathBuf], reason: String) -> String {
        let dest = &self.plan.dest;
        // Only release the original empty reservation. Git may have left
        // either partial files or a registration after a timeout.
        if self.check_identity(roots).is_ok() {
            let _ = std::fs::remove_dir(dest);
        }
        let absent = std::fs::symlink_metadata(dest)
            .is_err_and(|err| err.kind() == std::io::ErrorKind::NotFound);
        if absent
            && git(
                &self.plan.source,
                &["worktree", "list", "--porcelain", "-z"],
            )
            .is_ok_and(|list| {
                !list
                    .split(|b| *b == 0)
                    .any(|line| line.strip_prefix(b"worktree ") == Some(dest.as_bytes()))
            })
        {
            return reason;
        }
        self.retained(reason)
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
        verify_index(dest)?;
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
            return self.retained(format!("{reason} ({err})"));
        }
        reason
    }
}

pub(super) fn safe_config(cwd: &str) -> Result<(), String> {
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

pub(super) fn head(cwd: &str) -> Result<String, String> {
    let bytes = git(cwd, &["rev-parse", "--verify", "HEAD^{commit}"])?;
    let hash = std::str::from_utf8(&bytes)
        .map_err(|_| "invalid Git revision")?
        .trim();
    if !matches!(hash.len(), 40 | 64) || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("invalid Git revision".into());
    }
    Ok(hash.into())
}

pub(super) fn repository(cwd: &str, roots: &[PathBuf]) -> Result<String, String> {
    repository_paths(cwd, roots).map(|(top, _)| top)
}

fn repository_paths(cwd: &str, roots: &[PathBuf]) -> Result<(String, PathBuf), String> {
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
    match std::fs::symlink_metadata(&admin) {
        Ok(meta) if meta.is_dir() => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        _ => Err("unsafe Git worktree metadata directory"),
    }?;
    Ok((text.lines().next().unwrap().to_owned(), admin))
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

fn open_child(dir: &File, name: &std::ffi::CStr, directory: bool) -> Option<File> {
    let flags = libc::O_RDONLY
        | libc::O_NOFOLLOW
        | libc::O_CLOEXEC
        | libc::O_NONBLOCK
        | if directory { libc::O_DIRECTORY } else { 0 };
    let fd = unsafe { libc::openat(dir.as_raw_fd(), name.as_ptr(), flags) };
    (fd >= 0).then(|| unsafe { File::from_raw_fd(fd) })
}

const MAX_TASK_WORKTREES: usize = 1024;

impl Journal {
    // Older journals only recorded destinations in current and fallback sessions.
    pub(super) fn restore_worktrees(&mut self) -> Result<(), String> {
        for chat in self.chats.values() {
            for session in std::iter::once(&chat.session).chain(&chat.fallback) {
                if session.isolation == "worktree" {
                    self.task_worktrees.insert(PathBuf::from(&session.cwd));
                }
            }
        }
        if self.task_worktrees.len() > MAX_TASK_WORKTREES {
            return Err("too many registered task worktrees".into());
        }
        Ok(())
    }

    pub(super) fn reserve_worktree(&mut self) -> Result<(), String> {
        if self.task_worktrees.len() >= MAX_TASK_WORKTREES {
            // A launch can still be waiting to create its reserved directory.
            self.task_worktrees.retain(|path| {
                !matches!(std::fs::symlink_metadata(path), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
            });
            self.restore_worktrees()?;
            if self.task_worktrees.len() >= MAX_TASK_WORKTREES {
                return Err("Remove unused task worktrees before creating another.".into());
            }
        }
        Ok(())
    }
}

// Git collapses a nested worktree to one untracked directory. Only accept
// journaled destinations with reciprocal links into this repository's admin
// directory. Never run Git in a candidate supplied by status.
fn retained_tree(root: &File, admin: &Path, dest: &Path) -> Option<File> {
    use std::os::unix::ffi::OsStrExt;

    fn child(dir: &File, name: &std::ffi::OsStr, directory: bool) -> Option<File> {
        let name = std::ffi::CString::new(name.as_bytes()).ok()?;
        open_child(dir, &name, directory)
    }

    fn pointer(dir: &File, name: &str) -> Option<String> {
        let file = child(dir, name.as_ref(), false)?;
        if !file.metadata().ok()?.is_file() {
            return None;
        }
        let mut value = String::new();
        file.take(8193).read_to_string(&mut value).ok()?;
        (value.len() <= 8192).then_some(value)
    }

    let tree = child(root, dest.file_name()?, true)?;
    let link = pointer(&tree, ".git")?;
    let entry = Path::new(link.strip_prefix("gitdir: ")?.strip_suffix('\n')?);
    let name = entry.file_name()?;
    if admin.join(name) != entry {
        return None;
    }
    let registration = child(&open_directory(admin).ok()?, name, true)?;
    (pointer(&registration, "gitdir")? == format!("{}/.git\n", dest.to_str()?)).then_some(tree)
}

fn fingerprint(top: &str, status: &[u8], admin: &Path, journal: &Journal) -> Option<String> {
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
        if record.starts_with(b"? ")
            && let Some(path) = path.strip_suffix(b"/")
        {
            let name = std::str::from_utf8(path).ok()?;
            let dest = Path::new(top).join(name);
            if !name.starts_with(".thurm-task-")
                || name.contains('/')
                || !journal.task_worktrees.contains(&dest)
            {
                return None;
            }
            let meta = retained_tree(&root, admin, &dest)?.metadata().ok()?;
            hash.update(meta.dev().to_le_bytes());
            hash.update(meta.ino().to_le_bytes());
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
            let Some(next) = open_child(&dir, &name, !last) else {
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
            };
            dir = next;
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

// Both status and non-forced worktree removal trust index flags. Lowercase
// tags mean assume-unchanged, S means skip-worktree. Gitlinks point at a
// separate checkout whose contents the parent status cannot authenticate.
fn verify_index(top: &str) -> Result<(), String> {
    let index = git(top, &["ls-files", "-v", "--stage", "-z"])?;
    for entry in index.split(|b| *b == 0).filter(|e| !e.is_empty()) {
        if !entry.starts_with(b"H ") || entry.starts_with(b"H 160000 ") {
            return Err(
                "Cannot verify hidden index entries or submodules. Use a detached worktree.".into(),
            );
        }
    }
    Ok(())
}

pub(super) fn inspect(
    cwd: &str,
    isolated: bool,
    roots: &[PathBuf],
    journal: &Journal,
) -> Result<(String, String, Vec<String>), String> {
    let (top, admin) = match repository_paths(cwd, roots) {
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
        verify_index(&top)?;
        if status
            .split(|b| *b == 0)
            .any(|p| p.starts_with(b"? ") && p.ends_with(b"/"))
        {
            notes.push(
                "Changes inside retained task worktrees do not invalidate this preview.".into(),
            );
        }
        fingerprint(&top, &status, &admin, journal)
            .ok_or("Cannot verify all shared checkout files. Use a detached worktree.")?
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

pub(super) fn git(cwd: &str, args: &[&str]) -> Result<Vec<u8>, String> {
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
        .env("GIT_NO_REPLACE_OBJECTS", "1")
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
        "worktree.useRelativePaths=false",
        "-c",
        "submodule.recurse=false",
        "-c",
        "gc.auto=0",
    ])
    .args(args)
    .stdin(Stdio::null())
    .stderr(Stdio::null());
    let limit = if args.first() == Some(&"ls-files") {
        8 * 1024 * 1024
    } else if args.first() == Some(&"diff") {
        512 * 1024
    } else {
        64 * 1024
    };
    run_command(&mut cmd, Duration::from_secs(5), limit)
}

fn run_command(
    cmd: &mut Command,
    timeout: Duration,
    limit: usize,
) -> Result<(i32, Vec<u8>), String> {
    cmd.stdout(Stdio::piped()).process_group(0);
    let mut child = crate::pty::spawn_locked(cmd).map_err(|_| "cannot launch Git")?;
    let start = Instant::now();
    let mut bytes = Vec::new();
    let mut pipe = child.stdout.take().unwrap();
    let result = (|| {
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
                    if bytes.len() + n > limit {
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
            let (head, _, _) =
                inspect(self.cwd(), true, self.roots(), &Journal::default()).unwrap();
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
        for (change, flag) in [
            (None, None),
            (Some("tracked"), None),
            (Some("ignored"), None),
            (Some("tracked"), Some("--assume-unchanged")),
            (Some("tracked"), Some("--skip-worktree")),
        ] {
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
            if let Some(flag) = flag {
                git(dest.to_str().unwrap(), &["update-index", flag, "tracked"]).unwrap();
            }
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

    fn fixture(repo: &Repo) -> (Actor, Request, String) {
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
        request.req = json!({"op":"preview","thread_id":job.id,"pane":1,"mode":"delegate","text":"task","isolation":"shared","seq":actor.journal.chat(&job.id).unwrap().seq,"provider":"fake"});
        (actor, request, job.id)
    }

    fn preview_commit(actor: &mut Actor, mut request: Request) -> Request {
        let chat = actor
            .journal
            .chat(request.req["thread_id"].as_str().unwrap())
            .unwrap();
        let scope = chat.id.clone();
        let (preview, reply) = actor.preview(&request, chat).unwrap();
        request.req = json!({"preview_id":reply["preview_id"]});
        actor.journal.receipts.insert(
            id().unwrap(),
            Receipt {
                digest: [0; 32],
                issued: now(),
                scope,
                reply: Ok(reply),
                preview: Some(preview),
            },
        );
        request
    }

    #[test]
    fn raw_paths_pair_with_newline_patches_across_type_changes() {
        let repo = Repo::new();
        fs::remove_file(repo.0.join("tracked")).unwrap();
        std::os::unix::fs::symlink("target", repo.0.join("tracked")).unwrap();
        fs::write(repo.0.join("z file"), "last\n").unwrap();
        repo.git(&["add", "z file"]);
        let snapshot = json!(changes::snapshot(repo.cwd(), repo.roots()).unwrap());
        assert_eq!(snapshot["truncated"], false);
        let files = snapshot["files"].as_array().unwrap();
        assert_eq!(files.len(), 2);
        assert_eq!(files[0]["path"], "tracked");
        let patch = files[0]["patch"].as_str().unwrap();
        assert_eq!(patch.matches("diff --git ").count(), 2);
        assert!(!patch.contains('\0'));
        assert!(patch.contains("\n-committed\n") && patch.contains("\n+target\n"));
        assert_eq!(files[1]["path"], "z file");
        let last = files[1]["patch"].as_str().unwrap();
        assert!(last.contains("\n+last\n") && !last.contains("target"));
    }

    #[test]
    fn secret_patches_are_neither_listed_nor_selectable() {
        let repo = Repo::new();
        let secrets = [".env", "id_rsa", "KEY.PEM"];
        for path in secrets {
            fs::write(repo.0.join(path), "sensitive").unwrap();
            repo.git(&["add", path]);
        }
        fs::write(repo.0.join(".env.example"), "template").unwrap();
        repo.git(&["add", ".env.example"]);
        let snapshot = json!(changes::snapshot(repo.cwd(), repo.roots()).unwrap());
        assert_eq!(snapshot["truncated"], true);
        assert_eq!(snapshot["files"].as_array().unwrap().len(), 1);
        assert_eq!(snapshot["files"][0]["path"], ".env.example");
        assert!(!snapshot.to_string().contains("sensitive"));
        for path in secrets {
            let req = json!({"change_paths":[path],"change_revision":snapshot["revision"]});
            assert!(changes::selected(&req, repo.cwd(), repo.roots()).is_err());
        }
    }

    #[test]
    fn full_registry_reclaims_missing_destinations_only() {
        let repo = Repo::new();
        let mut journal = Journal::default();
        for i in 0..MAX_TASK_WORKTREES {
            journal
                .task_worktrees
                .insert(repo.0.join(format!(".thurm-task-{i}")));
        }
        let retained = repo.0.join(".thurm-task-0");
        fs::create_dir(&retained).unwrap();
        journal.reserve_worktree().unwrap();
        assert_eq!(journal.task_worktrees, BTreeSet::from([retained]));
    }

    #[test]
    fn shared_handoff_recognizes_only_retained_task_worktrees() {
        let repo = Repo::new();
        let (mut actor, mut request, key) = fixture(&repo);
        request.req["isolation"] = json!("worktree");
        let commit = preview_commit(&mut actor, request);
        let job = actor.begin(&commit, "commit").unwrap();
        let tree = job.checkout.unwrap().create(repo.roots()).unwrap();
        actor
            .journal
            .chats
            .get_mut(&job.id)
            .unwrap()
            .finish("completed");
        let mut legacy = serde_json::to_value(&actor.journal).unwrap();
        legacy.as_object_mut().unwrap().remove("task_worktrees");
        let restored = Journal::open(Some(serde_json::to_vec(&legacy).unwrap()), &[]).unwrap();
        assert!(restored.task_worktrees.contains(Path::new(&tree.plan.dest)));

        let mut shared = commit;
        shared.req = json!({"op":"preview","thread_id":key,"mode":"review","text":"review","isolation":"shared","seq":actor.journal.chat(&key).unwrap().seq,"provider":"fake"});
        let parent_preview = shared.req.clone();
        let shared_commit = preview_commit(&mut actor, shared);
        assert!(actor.commit(&shared_commit).is_ok());
        fs::write(repo.0.join("tracked"), "changed").unwrap();
        assert!(actor.commit(&shared_commit).is_err());
        fs::write(repo.0.join("tracked"), "committed").unwrap();
        let mut request = shared_commit;
        request.req = json!({"op":"preview","thread_id":job.id,"mode":"continue","text":"continue","isolation":"shared","seq":actor.journal.chat(&job.id).unwrap().seq,"provider":"fake"});
        let mut request = preview_commit(&mut actor, request);
        let continued = actor.begin(&request, "commit").unwrap();
        assert_eq!(continued.id, job.id);
        let child = actor.journal.chats.get_mut(&job.id).unwrap();
        child.finish("completed");
        assert_eq!(child.session.isolation, "shared");
        request.req = parent_preview.clone();
        actor
            .preview(&request, actor.journal.chat(&key).unwrap())
            .unwrap();

        request.req = json!({"op":"delete","thread_id":job.id,"operation_id":"e06356e8-e4e9-4b50-8c86-d8eb389b7ef1","issued_at_ms":now()});
        actor.request(&request).unwrap().unwrap();
        assert!(!actor.journal.chats.contains_key(&job.id));
        actor.journal =
            Journal::open(Some(serde_json::to_vec(&actor.journal).unwrap()), &[]).unwrap();
        request.req = parent_preview;
        let chat = actor.journal.chat(&key).unwrap();
        actor.preview(&request, chat).unwrap();
        let unrelated = repo.plan().create(repo.roots()).unwrap();
        assert!(actor.preview(&request, chat).is_err());
        unrelated.remove_unused(repo.roots()).unwrap();
        assert!(actor.preview(&request, chat).is_ok());
        let admin = git(&tree.plan.dest, &["rev-parse", "--absolute-git-dir"]).unwrap();
        let backlink = Path::new(std::str::from_utf8(&admin).unwrap().trim_end()).join("gitdir");
        let original = fs::read(&backlink).unwrap();
        fs::write(&backlink, "elsewhere/.git\n").unwrap();
        assert!(actor.preview(&request, chat).is_err());
        fs::write(&backlink, original).unwrap();
        let other = Repo::new();
        fs::rename(&tree.plan.dest, other.0.join("saved")).unwrap();
        repo.git(&["init", "-q", &tree.plan.dest]);
        assert!(actor.preview(&request, chat).is_err());
    }

    #[test]
    fn review_delivers_only_selected_messages_and_patches() {
        let repo = Repo::new();
        fs::write(repo.0.join("tracked"), "chosen edit").unwrap();
        fs::write(repo.0.join("other file"), "other edit").unwrap();
        repo.git(&["add", "other file"]);
        fs::write(repo.0.join("untracked"), "private").unwrap();
        let (mut actor, mut request, key) = fixture(&repo);
        let chat = actor.journal.chats.get_mut(&key).unwrap();
        chat.event("user", "excluded message", Value::Null);
        chat.event("delta", "include", json!({"item_id":"one"}));
        let seq = chat.seq;
        chat.event("delta", " this", json!({"item_id":"one"}));
        chat.event("delta", "excluded item", json!({"item_id":"two"}));
        request.req["seq"] = json!(chat.seq);
        request.req["op"] = json!("changes");
        let changes = actor.request(&request).unwrap().unwrap();
        assert_eq!(changes["truncated"], false);
        let files = changes["files"].as_array().unwrap();
        assert_eq!(files.len(), 2);
        assert_eq!(files[0]["path"], "other file");
        assert_eq!(files[1]["path"], "tracked");
        request.req["op"] = json!("preview");
        request.req["mode"] = json!("review");
        request.req["selected_seqs"] = json!([seq]);
        request.req["change_revision"] = changes["revision"].clone();
        request.req["change_paths"] = json!(["tracked"]);
        let commit = preview_commit(&mut actor, request);
        let reply = actor
            .journal
            .receipts
            .values()
            .next()
            .unwrap()
            .reply
            .as_ref()
            .unwrap();
        let text = reply["content"].as_str().unwrap().to_owned();
        assert!(text.contains("include this") && text.contains("+chosen edit"));
        for absent in ["other edit", "other file", "private", "excluded", "start"] {
            assert!(!text.contains(absent), "{text}");
        }
        assert_eq!(actor.begin(&commit, "commit").unwrap().input["text"], text);
    }

    #[test]
    fn detached_review_rejects_stale_or_unknown_selection() {
        let repo = Repo::new();
        let (mut actor, mut request, key) = fixture(&repo);
        let path = repo.0.join("tracked");
        fs::write(&path, "first").unwrap();
        let changes = changes::snapshot(repo.cwd(), repo.roots()).unwrap();
        request.req["isolation"] = json!("worktree");
        request.req["selected_seqs"] = json!([]);
        request.req["change_revision"] = json!(changes.revision);
        request.req["change_paths"] = json!(["tracked"]);
        let preview = |r: &Request| actor.preview(r, actor.journal.chat(&key).unwrap());
        assert!(preview(&request).is_err());
        request.req["mode"] = json!("review");
        assert!(
            !preview(&request).unwrap().1["content"]
                .as_str()
                .unwrap()
                .contains("start")
        );
        request.req["selected_seqs"] = json!([999]);
        assert!(preview(&request).is_err());
        request.req["selected_seqs"] = json!([]);
        request.req["change_paths"] = json!(["missing"]);
        assert!(preview(&request).is_err());
        request.req["change_paths"] = json!(["tracked"]);
        fs::write(&path, "other").unwrap();
        assert!(preview(&request).is_err());
        fs::write(&path, "first").unwrap();
        let commit = preview_commit(&mut actor, request);
        assert!(actor.commit(&commit).is_ok());
        fs::write(&path, "other").unwrap();
        assert!(actor.commit(&commit).is_err());
    }

    #[test]
    fn fork_selection_respects_cursor_and_empty_lists() {
        let repo = Repo::new();
        let (mut actor, mut request, key) = fixture(&repo);
        let chat = actor.journal.chats.get_mut(&key).unwrap();
        chat.event("user", "earlier", Value::Null);
        let cursor = chat.seq;
        chat.event("assistant", "later", Value::Null);
        request.req["mode"] = json!("fork");
        request.req["seq"] = json!(cursor);
        let preview = |r: &Request| {
            actor
                .preview(r, actor.journal.chat(&key).unwrap())
                .map(|(_, reply)| reply["content"].as_str().unwrap().to_owned())
        };
        request.req["change_paths"] = json!([]);
        assert!(!preview(&request).unwrap().contains("earlier"));
        request.req["selected_seqs"] = json!([cursor + 1]);
        assert!(preview(&request).is_err());
        request.req["selected_seqs"] = json!([cursor]);
        let text = preview(&request).unwrap();
        assert!(text.contains("earlier") && !text.contains("later"));
    }

    #[test]
    fn changes_bound_output_and_refuse_filter_drivers() {
        let repo = Repo::new();
        let snapshot = || changes::snapshot(repo.cwd(), repo.roots());
        let path = repo.0.join("tracked");
        fs::write(&path, "a".repeat(600 * 1024)).unwrap();
        assert_eq!(json!(snapshot().unwrap())["truncated"], true);
        repo.git(&["config", "filter.custom.clean", "false"]);
        assert!(snapshot().is_err());
    }

    #[test]
    fn shared_commit_rejects_second_edit_to_dirty_file() {
        let repo = Repo::new();
        let (mut actor, request, _) = fixture(&repo);
        let path = repo.0.join("tracked");
        fs::write(&path, "first").unwrap();
        let request = preview_commit(&mut actor, request);
        assert!(actor.commit(&request).is_ok());
        fs::write(path, "other").unwrap();
        assert!(matches!(actor.commit(&request), Err(e) if e.contains("checkout changed")));
    }

    #[test]
    fn shared_state_tracks_index_and_nested_untracked_content() {
        let repo = Repo::new();
        let state = || {
            inspect(repo.cwd(), false, repo.roots(), &Journal::default())
                .unwrap()
                .1
        };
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
        File::create(&untracked)
            .unwrap()
            .set_len(9 * 1024 * 1024)
            .unwrap();
        for bytes in [b"first", b"other"] {
            use std::io::Write;
            File::options()
                .write(true)
                .open(&untracked)
                .unwrap()
                .write_all(bytes)
                .unwrap();
            assert!(inspect(repo.cwd(), false, repo.roots(), &Journal::default()).is_err());
            assert!(inspect(repo.cwd(), true, repo.roots(), &Journal::default()).is_ok());
        }
    }

    #[test]
    fn handoff_uses_original_blobs_and_excludes_local_files() {
        let repo = Repo::new();
        repo.git(&["replace", "HEAD:tracked", "HEAD:.gitignore"]);
        fs::write(repo.0.join("tracked"), "dirty").unwrap();
        fs::write(repo.0.join("private"), "local").unwrap();
        let (mut actor, mut request, _) = fixture(&repo);
        request.req["isolation"] = json!("worktree");
        let commit = preview_commit(&mut actor, request);
        let job = actor.begin(&commit, "commit").unwrap();
        let tree = job.checkout.unwrap().create(repo.roots()).unwrap();
        let dest = Path::new(job.input["cwd"].as_str().unwrap());
        assert_eq!(fs::read(dest.join("tracked")).unwrap(), b"committed");
        assert!(!dest.join("private").exists());
        assert_eq!(fs::read(repo.0.join("tracked")).unwrap(), b"dirty");
        assert_eq!(fs::read(repo.0.join("private")).unwrap(), b"local");
        assert_eq!(tree.plan.dest, job.input["cwd"]);
    }

    #[test]
    fn shared_preview_rejects_populated_submodule() {
        let repo = Repo::new();
        let sub = Repo::new();
        fs::rename(&sub.0, repo.0.join("module")).unwrap();
        repo.git(&["add", "module"]);
        repo.git(&[
            "-c",
            "user.email=test@example.com",
            "-c",
            "user.name=Test",
            "commit",
            "-qm",
            "module",
        ]);
        let (actor, request, key) = fixture(&repo);
        let preview = || actor.preview(&request, actor.journal.chat(&key).unwrap());
        assert!(matches!(preview(), Err(e) if e.contains("submodules")));
        repo.git(&[
            "-C",
            "module",
            "-c",
            "user.email=test@example.com",
            "-c",
            "user.name=Test",
            "commit",
            "--allow-empty",
            "-qm",
            "next",
        ]);
        assert!(matches!(preview(), Err(e) if e.contains("submodules")));
        assert!(repo.plan().create(repo.roots()).is_ok());
    }

    #[test]
    fn scoped_task_does_not_consume_preview_capacity() {
        let repo = Repo::new();
        let (mut actor, mut request, key) = fixture(&repo);
        let chat = actor.journal.chat(&key).unwrap();
        let (preview, reply) = actor.preview(&request, chat).unwrap();
        for _ in 0..32 {
            actor.journal.receipts.insert(
                id().unwrap(),
                Receipt {
                    digest: [0; 32],
                    issued: now(),
                    scope: key.clone(),
                    reply: Ok(reply.clone()),
                    preview: Some(preview.clone()),
                },
            );
        }
        assert!(
            actor
                .preview(&request, actor.journal.chat(&key).unwrap())
                .is_err()
        );
        request.req["op"] = json!("delegate");
        assert!(
            actor
                .begin(&request, "delegate")
                .unwrap()
                .checkout
                .is_some()
        );
    }

    #[test]
    fn continue_at_leaf_reuses_thread_but_new_child_is_refused() {
        let repo = Repo::new();
        let (mut actor, mut request, mut key) = fixture(&repo);
        for _ in 0..4 {
            let commit = preview_commit(&mut actor, request);
            key = actor.begin(&commit, "commit").unwrap().id;
            request = commit;
            request.req = json!({"op":"preview","thread_id":key,"mode":"fork","text":"next","isolation":"shared","seq":actor.journal.chat(&key).unwrap().seq,"provider":"fake"});
        }
        assert!(
            actor
                .preview(&request, actor.journal.chat(&key).unwrap())
                .is_err()
        );
        request.req["mode"] = json!("continue");
        let commit = preview_commit(&mut actor, request);
        assert_eq!(actor.begin(&commit, "commit").unwrap().id, key);
    }

    #[test]
    fn adjacent_streamed_items_keep_message_boundaries() {
        let repo = Repo::new();
        let (mut actor, mut request, key) = fixture(&repo);
        let chat = actor.journal.chats.get_mut(&key).unwrap();
        for (item, text) in [("a", "first"), ("a", "!"), ("b", "second")] {
            chat.event("delta", text, json!({"item_id":item}));
        }
        for data in [Value::Null, json!({"item_id":""})] {
            chat.event("assistant", "standalone", data.clone());
            chat.event("delta", "separate", data.clone());
            chat.event("delta", "another", data);
        }
        request.req["mode"] = json!("review");
        request.req["seq"] = json!(chat.seq);
        let (_, reply) = actor
            .preview(&request, actor.journal.chat(&key).unwrap())
            .unwrap();
        let lines: Vec<Value> = reply["content"]
            .as_str()
            .unwrap()
            .lines()
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect();
        assert_eq!(lines[1]["text"], "first!");
        assert_eq!(lines[2]["text"], "second");
        assert_eq!(lines.len(), 9);
        for [first, second, third] in lines[3..].as_chunks::<3>().0 {
            assert_eq!(first["text"], "standalone");
            assert_eq!(second["text"], "separate");
            assert_eq!(third["text"], "another");
        }
    }

    #[test]
    fn fingerprint_never_follows_file_or_parent_links() {
        use std::os::unix::fs::symlink;
        let repo = Repo::new();
        let other = Repo::new();
        let fingerprint = |top, status| fingerprint(top, status, &repo.0, &Journal::default());
        symlink(&other.0, repo.0.join("parent")).unwrap();
        assert!(fingerprint(repo.cwd(), b"? parent/tracked\0").is_none());
        let file = other.0.join("tracked");
        symlink(&file, repo.0.join("link")).unwrap();
        let before = fingerprint(repo.cwd(), b"? link\0").unwrap();
        fs::write(file, "outside").unwrap();
        assert_eq!(fingerprint(repo.cwd(), b"? link\0").unwrap(), before);
    }

    #[test]
    fn failed_add_reports_existing_registration_after_empty_reservation_removed() {
        let repo = Repo::new();
        let plan = repo.plan();
        let tree = plan.clone().create(repo.roots()).unwrap();
        repo.git(&["worktree", "lock", &plan.dest]);
        fs::rename(&plan.dest, repo.0.join("moved")).unwrap();
        let error = plan.create(repo.roots()).err().unwrap();
        assert!(
            error.contains("Git operation failed") && error.contains(&tree.plan.dest),
            "{error}"
        );
        assert!(!Path::new(&tree.plan.dest).exists());
    }

    #[test]
    fn shared_commit_rejects_excess_status_records() {
        let repo = Repo::new();
        let (mut actor, request, _) = fixture(&repo);
        for index in 0..512 {
            fs::write(repo.0.join(index.to_string()), "test").unwrap();
        }
        let commit = preview_commit(&mut actor, request);
        assert!(actor.commit(&commit).is_ok());
        fs::write(repo.0.join("extra"), "test").unwrap();
        assert!(matches!(actor.commit(&commit), Err(e) if e.contains("detached worktree")));
    }

    #[test]
    fn failed_add_reports_partial_files_and_leftover_registration() {
        let repo = Repo::new();
        let tree = repo.plan().create(repo.roots()).unwrap();
        let dest = Path::new(&tree.plan.dest);
        let reason = "Git operation timed out";
        let error = tree.failed_add(repo.roots(), reason.into());
        assert!(error.contains(reason) && error.contains(&tree.plan.dest));
        assert_eq!(fs::read(dest.join("tracked")).unwrap(), b"committed");
        fs::rename(dest, repo.0.join("moved")).unwrap();
        let error = tree.failed_add(repo.roots(), reason.into());
        assert!(error.contains(reason) && error.contains(&tree.plan.dest));
        repo.git(&["worktree", "prune", "--expire", "now"]);
        assert_eq!(tree.failed_add(repo.roots(), reason.into()), reason);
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
            run_command(&mut cmd, Duration::from_millis(400), 64 * 1024).unwrap_err(),
            "Git operation timed out"
        );
        assert!(repo.0.join("ready").exists());
        thread::sleep(Duration::from_secs(1));
        assert!(!repo.0.join("escaped").exists());
    }
}
