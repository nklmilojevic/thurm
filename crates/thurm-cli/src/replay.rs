//! `thurm replay`: export bounded, secret-redacted session replays in asciicast v2 (`.cast`) format.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{SystemTime, UNIX_EPOCH};

use clap::Subcommand;
use thurm_client::Client;
use thurm_proto::{CAP_REPLAY, PaneId, Request, Response};

type R = Result<ExitCode, Box<dyn std::error::Error>>;

#[derive(Subcommand, Debug)]
pub enum ReplayCmd {
    /// Export a pane's bounded, secret-redacted session replay in asciicast v2 (.cast) format.
    Export {
        /// Pane to export (defaults to `$THURM_PANE_ID`, or required with `--remote`).
        #[arg(short, long)]
        pane: Option<PaneId>,
        /// Output `.cast` file path, or `-` for stdout (default: `pane-<id>-<unix>.cast` in cwd).
        #[arg(short, long, value_name = "PATH")]
        output: Option<PathBuf>,
    },
}

pub fn run(c: &Client, action: ReplayCmd, json: bool) -> R {
    if !c.has_capability(CAP_REPLAY) {
        return Err(
            "the daemon is older than thurm-cli and does not support session replay export".into(),
        );
    }

    match action {
        ReplayCmd::Export { pane, output } => {
            let pane = crate::current_pane(pane)?;
            let rc = match c.request(Request::ExportReplay { pane })? {
                Response::ReplayCast(rc) => rc,
                other => return Err(format!("unexpected response {other:?}").into()),
            };

            if output.as_deref() == Some(Path::new("-")) {
                if json {
                    println!(
                        "{}",
                        serde_json::json!({
                            "pane": rc.pane,
                            "path": "-",
                            "bytes": rc.cast.len(),
                            "truncated": rc.truncated,
                            "cast": rc.cast,
                        })
                    );
                } else {
                    let mut out = std::io::stdout().lock();
                    out.write_all(rc.cast.as_bytes())?;
                    out.flush()?;
                }
                return Ok(ExitCode::SUCCESS);
            }

            let dest = output.unwrap_or_else(|| default_output_path(rc.pane));
            write_replay_file(&dest, rc.cast.as_bytes())?;

            if json {
                println!(
                    "{}",
                    serde_json::json!({
                        "pane": rc.pane,
                        "path": dest.display().to_string(),
                        "bytes": rc.cast.len(),
                        "truncated": rc.truncated,
                    })
                );
            } else {
                println!("{}", dest.display());
                if rc.truncated {
                    eprintln!("thurm: replay was truncated to fit the bounded buffer");
                }
            }
            Ok(ExitCode::SUCCESS)
        }
    }
}

fn default_output_path(pane: PaneId) -> PathBuf {
    let unix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    PathBuf::from(format!("pane-{pane}-{unix}.cast"))
}

/// Atomically writes `bytes` to `path` with `0o600` permissions, refusing symlinks and
/// non-regular destination files.
pub(crate) fn write_replay_file(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if path.as_os_str().is_empty() {
        return Err("invalid output file path: path is empty".into());
    }
    let file_name = path
        .file_name()
        .filter(|n| !n.is_empty())
        .ok_or_else(|| format!("invalid output file path: {}", path.display()))?;

    if let Ok(meta) = std::fs::symlink_metadata(path)
        && !meta.file_type().is_file()
    {
        return Err(format!(
            "{}: refusing to overwrite symlink or non-regular file",
            path.display()
        ));
    }

    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));

    #[cfg(unix)]
    {
        write_replay_file_unix(path, parent, file_name, bytes)
    }

    #[cfg(not(unix))]
    {
        write_replay_file_fallback(path, parent, file_name, bytes)
    }
}

#[cfg(unix)]
fn write_replay_file_unix(
    path: &Path,
    parent: &Path,
    file_name: &std::ffi::OsStr,
    bytes: &[u8],
) -> Result<(), String> {
    use std::ffi::CString;
    use std::fs::File;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;

    let c_parent = CString::new(parent.as_os_str().as_bytes())
        .map_err(|_| format!("{}: path contains interior NUL byte", parent.display()))?;
    let c_dst = CString::new(file_name.as_bytes())
        .map_err(|_| format!("{}: path contains interior NUL byte", path.display()))?;

    let dir_raw = unsafe {
        libc::open(
            c_parent.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    if dir_raw < 0 {
        let err = std::io::Error::last_os_error();
        return Err(format!("{}: {err}", parent.display()));
    }
    // SAFETY: `dir_raw` is a newly opened directory descriptor owned exclusively here.
    let dir_fd = unsafe { OwnedFd::from_raw_fd(dir_raw) };

    let mut dst_st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe {
        libc::fstatat(
            dir_fd.as_raw_fd(),
            c_dst.as_ptr(),
            &mut dst_st,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    } == 0
    {
        if (dst_st.st_mode & libc::S_IFMT) != libc::S_IFREG {
            return Err(format!(
                "{}: refusing to overwrite symlink or non-regular file",
                path.display()
            ));
        }
    } else {
        let err = std::io::Error::last_os_error();
        if err.kind() != std::io::ErrorKind::NotFound {
            return Err(format!("{}: {err}", path.display()));
        }
    }

    let name = file_name.to_string_lossy();
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let pid = std::process::id();
    let (mut tmp_file, c_tmp) = {
        let mut opened = None;
        for _ in 0..64 {
            let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let tmp_name = format!(".{name}.replay.tmp.{pid}-{seq}");
            let c_tmp = CString::new(tmp_name.as_bytes())
                .map_err(|_| format!("{}: invalid temp filename", path.display()))?;
            let fd = unsafe {
                libc::openat(
                    dir_fd.as_raw_fd(),
                    c_tmp.as_ptr(),
                    libc::O_WRONLY
                        | libc::O_CREAT
                        | libc::O_EXCL
                        | libc::O_NOFOLLOW
                        | libc::O_CLOEXEC,
                    0o600 as libc::c_uint,
                )
            };
            if fd >= 0 {
                // SAFETY: `fd` is a newly created regular file descriptor owned exclusively here.
                opened = Some((unsafe { File::from_raw_fd(fd) }, c_tmp));
                break;
            }
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::AlreadyExists {
                continue;
            }
            return Err(format!("{}: {err}", path.display()));
        }
        opened.ok_or_else(|| format!("{}: could not allocate unique temp file", path.display()))?
    };

    let write_res = (|| -> std::io::Result<()> {
        if unsafe { libc::fchmod(tmp_file.as_raw_fd(), 0o600 as libc::mode_t) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        tmp_file.write_all(bytes)?;
        tmp_file.sync_all()?;
        drop(tmp_file);
        // Re-check destination right before rename to close any symlink race window.
        let mut pre_st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe {
            libc::fstatat(
                dir_fd.as_raw_fd(),
                c_dst.as_ptr(),
                &mut pre_st,
                libc::AT_SYMLINK_NOFOLLOW,
            )
        } == 0
            && (pre_st.st_mode & libc::S_IFMT) != libc::S_IFREG
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "refusing to overwrite symlink or non-regular file",
            ));
        }
        if unsafe {
            libc::renameat(
                dir_fd.as_raw_fd(),
                c_tmp.as_ptr(),
                dir_fd.as_raw_fd(),
                c_dst.as_ptr(),
            )
        } != 0
        {
            return Err(std::io::Error::last_os_error());
        }
        let _ = unsafe { libc::fsync(dir_fd.as_raw_fd()) };
        Ok(())
    })();

    if let Err(err) = write_res {
        unsafe { libc::unlinkat(dir_fd.as_raw_fd(), c_tmp.as_ptr(), 0) };
        return Err(format!("{}: {err}", path.display()));
    }
    Ok(())
}

#[cfg(not(unix))]
fn write_replay_file_fallback(
    path: &Path,
    parent: &Path,
    file_name: &std::ffi::OsStr,
    bytes: &[u8],
) -> Result<(), String> {
    if !parent.is_dir() {
        return Err(format!(
            "parent directory {} does not exist",
            parent.display()
        ));
    }
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let name = file_name.to_string_lossy();
    let pid = std::process::id();
    let (mut file, tmp) = {
        let mut opened = None;
        for _ in 0..64 {
            let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let candidate = parent.join(format!(".{name}.replay.tmp.{pid}-{seq}"));
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&candidate)
            {
                Ok(f) => {
                    opened = Some((f, candidate));
                    break;
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(format!("{}: {e}", candidate.display())),
            }
        }
        opened.ok_or_else(|| format!("{}: could not allocate unique temp file", path.display()))?
    };

    let write_res = (|| -> std::io::Result<()> {
        file.write_all(bytes)?;
        file.sync_all()?;
        Ok(())
    })();
    drop(file);
    if let Err(e) = write_res {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("{}: {e}", tmp.display()));
    }
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("{}: {e}", path.display()));
    }
    Ok(())
}
