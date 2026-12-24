//! `thurm pair` as the user runs it, against this build's `thurmd` serving over Iroh, with a
//! pairing relay nobody answers at.

use std::fs::File;
use std::io::{Read as _, Seek as _};
use std::os::fd::{AsRawFd as _, FromRawFd as _};
use std::os::unix::fs::DirBuilderExt as _;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const RELAY: &str = "https://127.0.0.1:1/";
const WAIT: Duration = Duration::from_secs(20);

/// This build's `thurm` and `thurmd`, built on demand when only the CLI was.
fn binaries() -> PathBuf {
    let thurm = PathBuf::from(env!("CARGO_BIN_EXE_thurm"));
    let dir = thurm.parent().unwrap().to_path_buf();
    if !dir.join("thurmd").is_file() {
        let mut c = Command::new(env!("CARGO"));
        c.args(["build", "-p", "thurm-daemon"]);
        if dir.ends_with("release") {
            c.arg("--release");
        }
        let up = dir.parent().unwrap();
        if up.join("CACHEDIR.TAG").is_file() {
            c.arg("--target-dir").arg(up);
        } else if let Some(root) = up.parent().filter(|r| r.join("CACHEDIR.TAG").is_file()) {
            c.arg("--target-dir").arg(root);
            c.arg("--target").arg(up.file_name().unwrap());
        }
        assert!(c.status().unwrap().success(), "building thurmd");
    }
    dir
}

struct Host {
    dir: PathBuf,
    daemon: Child,
}

impl Host {
    fn start() -> Self {
        let dir = std::env::temp_dir().join(format!("thurm-cli-pair-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for sub in ["config", "state", "home", "remote"] {
            // The daemon refuses a config directory others can write, as some umasks make it.
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(dir.join(sub))
                .unwrap();
        }
        std::fs::write(
            dir.join("config/config.toml"),
            format!(
                "[terminal]\nshell = [\"/bin/sh\"]\n[iroh.listen]\nenabled = true\ndiscovery = false\nrelay_url = \"{RELAY}\"\n"
            ),
        )
        .unwrap();
        let mut c = Command::new(binaries().join("thurmd"));
        c.args(["--foreground", "--socket"]).arg(dir.join("d.sock"));
        let daemon = env(&mut c, &dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let host = Self { dir, daemon };
        let deadline = Instant::now() + WAIT;
        while UnixStream::connect(host.dir.join("d.sock")).is_err()
            || !host
                .output(&["iroh", "status", "--json"])
                .contains("\"running\": true")
        {
            assert!(Instant::now() < deadline, "thurmd does not serve over Iroh");
            std::thread::sleep(Duration::from_millis(50));
        }
        host
    }

    fn thurm(&self, args: &[&str]) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_thurm"));
        env(&mut c, &self.dir).args(args);
        c
    }

    fn output(&self, args: &[&str]) -> String {
        let out = self.thurm(args).stdin(Stdio::null()).output().unwrap();
        String::from_utf8(out.stdout).unwrap()
    }

    /// Runs `thurm pair` in a pseudo-terminal, interrupting it once it shows `interrupt`.
    /// Returns what it printed and its exit code.
    fn in_terminal(&self, interrupt: Option<&str>) -> (String, Option<i32>) {
        let (mut master, mut slave) = (-1, -1);
        let mut size = libc::winsize {
            ws_col: 200,
            ws_row: 100,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        let opened = unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &raw mut size,
            )
        };
        assert_eq!(opened, 0, "{}", std::io::Error::last_os_error());
        let (master, slave) = unsafe { (File::from_raw_fd(master), File::from_raw_fd(slave)) };
        let flags = unsafe { libc::fcntl(master.as_raw_fd(), libc::F_GETFL) };
        unsafe { libc::fcntl(master.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) };
        let mut child = self
            .thurm(&["pair"])
            .env("TERM", "xterm-256color")
            .stdin(slave.try_clone().unwrap())
            .stdout(slave.try_clone().unwrap())
            .stderr(slave.try_clone().unwrap())
            .spawn()
            .unwrap();
        let (mut out, mut interrupted) = (Vec::new(), false);
        let deadline = Instant::now() + WAIT;
        loop {
            let ended = child.try_wait().unwrap();
            let mut buf = [0u8; 4096];
            while let Ok(n @ 1..) = (&master).read(&mut buf) {
                out.extend_from_slice(&buf[..n]);
            }
            let text = String::from_utf8_lossy(&out).into_owned();
            if let Some(status) = ended {
                return (text, status.code());
            }
            if !interrupted && interrupt.is_some_and(|i| text.contains(i)) {
                interrupted = true;
                unsafe { libc::kill(child.id() as i32, libc::SIGINT) };
            }
            if Instant::now() > deadline {
                let _ = child.kill();
                panic!("thurm pair did not end: {text}");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        let _ = self.daemon.kill();
        let _ = self.daemon.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn env<'a>(c: &'a mut Command, dir: &std::path::Path) -> &'a mut Command {
    c.env("HOME", dir.join("home"))
        .env("THURM_HOME", dir.join("home"))
        .env("THURM_SOCKET", dir.join("d.sock"))
        .env("THURM_CONFIG_DIR", dir.join("config"))
        .env("THURM_STATE_DIR", dir.join("state"))
        .env("THURM_REMOTE_DIR", dir.join("remote"))
        .env("THURM_DAEMON", binaries().join("thurmd"))
        .env_remove("NO_COLOR")
}

fn decode(link: &str) -> serde_json::Value {
    let payload = thurm_remote::pairing::PairingPayload::from_link(link).unwrap();
    serde_json::to_value(payload).unwrap()
}

#[test]
fn the_code_without_a_live_pairing() {
    let host = Host::start();

    let json: serde_json::Value =
        serde_json::from_str(&host.output(&["pair", "--name", "box", "--json"])).unwrap();
    assert_eq!(json["payload"]["v"], 1);
    assert_eq!(json["payload"]["name"], "box");
    assert_eq!(json["payload"]["iroh"]["relay_url"], RELAY);
    assert!(json["payload"].get("pair").is_none());
    assert_eq!(decode(json["link"].as_str().unwrap()), json["payload"]);

    let link = host.output(&["pair", "--name", "box", "--link"]);
    assert_eq!(decode(link.trim_end()), json["payload"]);

    // Not a terminal: the same code as a picture, and how to add the phone by hand.
    let piped = host.output(&["pair", "--name", "box"]);
    assert!(piped.contains(link.trim_end()), "{piped}");
    assert!(piped.starts_with("\x1b[30;107m"), "{piped}");
    assert!(piped.contains("thurm iroh authorize NAME ID"), "{piped}");
    assert!(!piped.contains("\x1b[?1049h"), "{piped}");

    let mut plain = tempfile(&host);
    let status = host
        .thurm(&["pair"])
        .env("NO_COLOR", "1")
        .stdin(Stdio::null())
        .stdout(plain.try_clone().unwrap())
        .status()
        .unwrap();
    assert!(status.success());
    let mut text = String::new();
    plain.rewind().unwrap();
    plain.read_to_string(&mut text).unwrap();
    assert!(!text.contains('\x1b'), "{text}");

    // Nobody answers at the relay: the same, after the terminal is as it was.
    let (text, code) = host.in_terminal(None);
    assert_eq!(code, Some(0), "{text}");
    let (_, after) = text.split_once("\x1b[?1049l").expect("the screen is left");
    assert!(after.contains("needs a step by hand"), "{after}");
    let link = after
        .lines()
        .find(|l| l.starts_with("thurm://"))
        .expect("a link");
    assert!(decode(link).get("pair").is_none());

    let (text, code) = host.in_terminal(Some("Preparing a code"));
    assert_eq!(code, Some(130), "{text}");
    let (_, after) = text.split_once("\x1b[?1049l").expect("the screen is left");
    assert_eq!(after.trim(), "Pairing cancelled. Nothing was changed.");

    let refused = host
        .thurm(&["pair", "--address", "me@box"])
        .output()
        .unwrap();
    assert!(!refused.status.success());
    assert!(!host.dir.join("home/.ssh").exists(), "nothing is written");
}

fn tempfile(host: &Host) -> File {
    File::options()
        .read(true)
        .write(true)
        .create_new(true)
        .open(host.dir.join("out"))
        .unwrap()
}
