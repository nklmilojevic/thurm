use std::io::Read;
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

pub(super) fn run_command(
    cmd: &mut Command,
    timeout: Duration,
    limit: usize,
    label: &str,
) -> Result<(i32, Vec<u8>), String> {
    cmd.stdout(Stdio::piped()).process_group(0);
    let mut child = crate::pty::spawn_locked(cmd).map_err(|_| format!("cannot launch {label}"))?;
    let start = Instant::now();
    let mut bytes = Vec::new();
    let mut pipe = child.stdout.take().unwrap();
    let result = (|| {
        if unsafe { libc::fcntl(pipe.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) } < 0 {
            return Err("pipe error");
        }
        let mut buf = [0; 8192];
        loop {
            if start.elapsed() > timeout {
                return Err("operation timed out");
            }
            match pipe.read(&mut buf) {
                Ok(0) => {
                    if let Ok(Some(status)) = child.try_wait() {
                        return Ok(status);
                    }
                }
                Ok(n) => {
                    if bytes.len() + n > limit {
                        return Err("output too large");
                    }
                    bytes.extend_from_slice(&buf[..n]);
                    continue;
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(_) => return Err("read failed"),
            }
            thread::sleep(Duration::from_millis(5));
        }
    })();
    match result {
        // try_wait reaped the leader. Never signal its ID again, even if
        // the exit was due to a signal.
        Ok(status) => Ok((
            status.code().ok_or_else(|| format!("{label} terminated"))?,
            bytes,
        )),
        Err(err) => {
            // The unreaped leader still owns this process group ID.
            unsafe {
                libc::kill(-(child.id() as libc::pid_t), libc::SIGKILL);
            }
            let _ = child.wait();
            Err(format!("{label} {err}"))
        }
    }
}
