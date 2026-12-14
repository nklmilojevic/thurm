use super::*;
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::process::{Child, Stdio};
use std::sync::mpsc::TryRecvError;
use std::time::{Duration, Instant};

const FRAME: usize = 4 * 1024 * 1024;
const TOTAL: usize = 64 * 1024 * 1024;
pub(super) enum Message {
    Provider(Value),
    Control(Value),
}

pub(super) struct Process {
    child: Child,
    controls: Receiver<Value>,
    deadline: Instant,
    buffer: Vec<u8>,
    offset: usize,
    total: usize,
}

// This owner never calls try_wait. The unreaped leader pins the group ID
// through the final signal, including when a grandchild held a pipe open.
impl Drop for Process {
    fn drop(&mut self) {
        unsafe {
            libc::killpg(self.child.id() as i32, libc::SIGKILL);
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn nonblocking(pipe: &impl AsRawFd) -> Result<(), String> {
    let fd = pipe.as_raw_fd();
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        if flags < 0 || libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) < 0 {
            return Err("cannot configure provider pipe".into());
        }
    }
    Ok(())
}

impl Process {
    pub(super) fn start(command: &mut Command, controls: Receiver<Value>) -> Result<Self, String> {
        command
            .process_group(0)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let child = crate::pty::spawn_locked(command).map_err(|_| "cannot start provider")?;
        let process = Self {
            child,
            controls,
            deadline: Instant::now() + Duration::from_secs(60),
            buffer: vec![],
            offset: 0,
            total: 0,
        };
        nonblocking(process.child.stdin.as_ref().unwrap())?;
        nonblocking(process.child.stdout.as_ref().unwrap())?;
        Ok(process)
    }

    pub(super) fn limit_discovery(&mut self) {
        self.deadline = Instant::now() + Duration::from_secs(3);
    }

    pub(super) fn ready(&mut self) {
        self.deadline = Instant::now() + Duration::from_secs(3600);
    }

    pub(super) fn cancelling(&mut self) {
        self.deadline = Instant::now() + Duration::from_millis(500);
    }

    pub(super) fn send(&mut self, value: Value) -> Result<(), String> {
        let mut bytes = serde_json::to_vec(&value).map_err(|_| "invalid provider input")?;
        if bytes.len() > FRAME {
            return Err("provider input too large".into());
        }
        bytes.push(b'\n');
        let deadline = self.deadline.min(Instant::now() + Duration::from_secs(3));
        let mut rest = &bytes[..];
        while !rest.is_empty() {
            if Instant::now() >= deadline {
                return Err("provider write timeout".into());
            }
            match self.child.stdin.as_mut().unwrap().write(rest) {
                Ok(0) => return Err("provider closed input".into()),
                Ok(n) => rest = &rest[n..],
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(5))
                }
                Err(_) => return Err("provider write failed".into()),
            }
        }
        Ok(())
    }

    pub(super) fn next(&mut self) -> Result<Message, String> {
        let mut chunk = [0; 16384];
        let mut scanned = 0;
        loop {
            if Instant::now() >= self.deadline {
                return Err("provider timed out".into());
            }
            match self.controls.try_recv() {
                Ok(c) => return Ok(Message::Control(c)),
                Err(TryRecvError::Disconnected) => return Err("provider disconnected".into()),
                Err(TryRecvError::Empty) => {}
            }
            if let Some(n) = self.buffer[self.offset + scanned..]
                .iter()
                .position(|b| *b == b'\n')
            {
                let n = n + scanned;
                scanned = 0;
                let line = &self.buffer[self.offset..self.offset + n];
                self.offset += n + 1;
                if n > FRAME {
                    return Err("provider frame too large".into());
                }
                if line.iter().all(u8::is_ascii_whitespace) {
                    continue;
                }
                let event: Value =
                    serde_json::from_slice(line).map_err(|_| "invalid provider JSON")?;
                if !event.is_object() {
                    return Err("invalid provider event".into());
                }
                return Ok(Message::Provider(event));
            }
            if self.offset != 0 {
                self.buffer.drain(..self.offset);
                self.offset = 0;
            }
            scanned = self.buffer.len();
            if self.buffer.len() > FRAME {
                return Err("provider frame too large".into());
            }
            match self.child.stdout.as_mut().unwrap().read(&mut chunk) {
                Ok(0) => return Err("provider exited before completing the turn".into()),
                Ok(n) => {
                    self.total += n;
                    if self.total > TOTAL {
                        return Err("provider output limit exceeded".into());
                    }
                    self.buffer.extend_from_slice(&chunk[..n]);
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(15))
                }
                Err(_) => return Err("provider read failed".into()),
            }
        }
    }

    pub(super) fn interrupt(&mut self, request: Value) -> Result<(), String> {
        let _ = self.send(request);
        std::thread::sleep(Duration::from_millis(150));
        Err("interrupted".into())
    }
}
