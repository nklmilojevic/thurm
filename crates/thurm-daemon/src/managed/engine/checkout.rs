use super::*;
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

    pub(super) fn create(&self, roots: &[PathBuf]) -> Result<(), String> {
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
        let result = verify(&self.dest, roots).and_then(|()| {
            git(
                &self.source,
                &[
                    "worktree", "add", "--detach", "--quiet", "--", &self.dest, &self.head,
                ],
            )
            .map(|_| ())
        });
        if result.is_err() {
            // Never recurse into a checkout which may now hold user files.
            let _ = std::fs::remove_dir(dest);
        }
        result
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

fn repository(cwd: &str, roots: &[PathBuf]) -> Result<(), String> {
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
        _ => Err("unsafe Git worktree metadata directory".into()),
    }
}

pub(super) fn inspect(
    cwd: &str,
    isolated: bool,
    roots: &[PathBuf],
) -> Result<(String, String, Vec<String>), String> {
    if let Err(err) = repository(cwd, roots) {
        if isolated {
            return Err(err);
        }
        return Ok((
            String::new(),
            String::new(),
            vec!["Shared writable directory. Git state unavailable.".into()],
        ));
    }
    safe_config(cwd)?;
    let head = head(cwd)?;
    let status = git(
        cwd,
        &[
            "status",
            "--porcelain=v1",
            "-z",
            "--no-renames",
            "--ignore-submodules=all",
            "--untracked-files=normal",
        ],
    )?;
    let mut notes = vec![if isolated {
        format!("Detached at {head}. Local changes and untracked files are excluded.")
    } else {
        "Shared writable checkout includes local changes and untracked files.".into()
    }];
    let mut paths = status.split(|b| *b == 0).filter(|p| !p.is_empty());
    for path in paths.by_ref().take(24) {
        notes.push(
            String::from_utf8_lossy(path)
                .chars()
                .filter(|c| !c.is_control())
                .take(160)
                .collect(),
        );
    }
    if paths.next().is_some() {
        notes.push("Additional paths omitted.".into());
    }
    Ok((
        head,
        format!("{:?}", Sha256::digest(status).as_slice()),
        notes,
    ))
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
    .stdout(Stdio::piped())
    .stderr(Stdio::null())
    .process_group(0);
    let mut child = crate::pty::spawn_locked(&mut cmd).map_err(|_| "cannot launch Git")?;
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
            if start.elapsed() > Duration::from_secs(5) {
                return Err("Git operation timed out");
            }
            match pipe.read(&mut buf) {
                Ok(0) => {
                    if let Ok(Some(status)) = child.try_wait() {
                        return Ok((status.code().ok_or("Git terminated")?, bytes));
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
    if result.is_err() {
        let _ = child.kill();
        let _ = child.wait();
    }
    result.map_err(String::from)
}
