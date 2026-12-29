//! Remote workspaces over a real ssh: `sshd` on localhost with a throwaway key and config,
//! a remote "home" in a temporary directory, and this build's `thurm`/`thurmd` installed
//! there the way the app installs them.
//!
//! Skipped (with a note) when no `sshd` is found.

use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use thurm_client::{Client, ConnectOptions};
use thurm_config::RemoteConfig;
use thurm_proto::{CaptureOpts, CreatePane, Envelope, Request, Response, ServerMessage, codec};
use thurm_remote::Ssh;
use thurm_remote::doctor::{self, State};
use thurm_remote::install::{self, Method};
use thurm_remote::pairing;
use thurm_remote::tunnel::{Phase, Status, Supervisor};

struct Sshd {
    child: Child,
    port: u16,
}

impl Drop for Sshd {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn find_sshd() -> Option<PathBuf> {
    let from_path = std::env::var_os("PATH").and_then(|p| {
        std::env::split_paths(&p)
            .map(|d| d.join("sshd"))
            .find(|p| p.is_file())
    });
    from_path
        .or_else(|| Some(PathBuf::from("/usr/sbin/sshd")).filter(|p| p.is_file()))
        .and_then(|p| std::fs::canonicalize(p).ok())
}

fn keygen(path: &Path) {
    let ok = Command::new("ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", "", "-f"])
        .arg(path)
        .status()
        .expect("ssh-keygen")
        .success();
    assert!(ok);
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

struct World {
    base: PathBuf,
    _sshd: Sshd,
    ssh: Ssh,
    bad_ssh: Ssh,
    remote_socket: String,
    bins: PathBuf,
}

impl Drop for World {
    fn drop(&mut self) {
        // Stop the daemon the tunnel started "remotely".
        let _ = self.ssh.run(
            "PATH=\"$THURM_HOME/.local/share/thurm/bin:$PATH\"; thurm daemon stop",
            &[],
            None,
            Duration::from_secs(20),
        );
        let _ = std::fs::remove_dir_all(&self.base);
    }
}

fn setup() -> Option<World> {
    let Some(sshd) = find_sshd() else {
        // CI installs sshd and sets this: there, a missing sshd is a failure, not a skip.
        assert!(
            std::env::var_os("THURM_REQUIRE_SSHD").is_none(),
            "no sshd found, and THURM_REQUIRE_SSHD is set"
        );
        eprintln!("note: no sshd found; skipping the loopback ssh tests");
        return None;
    };
    // Short: Unix socket paths are limited to ~104 bytes.
    let base = std::env::temp_dir().join(format!("thl{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    for d in [
        "keys", "rhome", "rrun", "rconfig", "rstate", "local", "lconfig",
    ] {
        std::fs::create_dir_all(base.join(d)).unwrap();
    }
    std::fs::set_permissions(base.join("rrun"), std::fs::Permissions::from_mode(0o700)).unwrap();
    let keys = base.join("keys");
    keygen(&keys.join("host"));
    keygen(&keys.join("user"));
    keygen(&keys.join("stranger"));
    std::fs::copy(keys.join("user.pub"), keys.join("authorized_keys")).unwrap();
    std::fs::write(
        base.join("rconfig/config.toml"),
        "[terminal]\nshell = [\"/bin/sh\"]\n[session]\npersist = false\n",
    )
    .unwrap();
    let port = free_port();
    let env = format!(
        "THURM_HOME={h} XDG_RUNTIME_DIR={r} THURM_CONFIG_DIR={c} THURM_STATE_DIR={s} SHELL=/bin/sh THURM_BASE_PATH=/usr/bin:/bin:/usr/sbin:/sbin",
        h = base.join("rhome").display(),
        r = base.join("rrun").display(),
        c = base.join("rconfig").display(),
        s = base.join("rstate").display(),
    );
    let config = format!(
        "Port {port}\nListenAddress 127.0.0.1\nHostKey {k}/host\nAuthorizedKeysFile {k}/authorized_keys\n\
         PasswordAuthentication no\nKbdInteractiveAuthentication no\nPubkeyAuthentication yes\n\
         StrictModes no\nPidFile {b}/sshd.pid\nAllowStreamLocalForwarding yes\nStreamLocalBindUnlink yes\n\
         SetEnv {env}\n",
        k = keys.display(),
        b = base.display(),
    );
    std::fs::write(base.join("sshd_config"), config).unwrap();
    let child = Command::new(&sshd)
        .arg("-D")
        .arg("-f")
        .arg(base.join("sshd_config"))
        .arg("-E")
        .arg(base.join("sshd.log"))
        .stdin(Stdio::null())
        .spawn()
        .expect("start sshd");
    let host_pub = std::fs::read_to_string(keys.join("host.pub")).unwrap();
    let mut pub_parts = host_pub.split_whitespace();
    std::fs::write(
        keys.join("known_hosts"),
        format!(
            "[127.0.0.1]:{port} {} {}\n",
            pub_parts.next().unwrap(),
            pub_parts.next().unwrap()
        ),
    )
    .unwrap();
    std::fs::write(base.join("ssh_config"), "").unwrap();
    let ssh_with = |key: &str| Ssh {
        target: "127.0.0.1".into(),
        config: base.join("ssh_config"),
        program: "ssh".into(),
        extra: vec![
            "-p".into(),
            port.to_string(),
            "-i".into(),
            keys.join(key).display().to_string(),
            "-o".into(),
            "IdentitiesOnly=yes".into(),
            "-o".into(),
            "IdentityAgent=none".into(),
            "-o".into(),
            format!("UserKnownHostsFile={}", keys.join("known_hosts").display()),
            "-o".into(),
            "StrictHostKeyChecking=yes".into(),
        ],
        ssh_agent: thurm_remote::SshAgentConfig::default(),
    };
    let ssh = ssh_with("user");
    // Wait for sshd.
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match ssh.run("true", &[], None, Duration::from_secs(5)) {
            Ok(_) => break,
            Err(e) if Instant::now() > deadline => panic!("sshd did not come up: {e}"),
            Err(_) => std::thread::sleep(Duration::from_millis(100)),
        }
    }
    // The tests share one process: the app side's directories.
    unsafe {
        std::env::set_var("THURM_REMOTE_DIR", base.join("local"));
    }
    let uid = unsafe { libc_getuid() };
    let remote_socket = base
        .join(format!("rrun/thurm-{uid}/thurmd.sock"))
        .display()
        .to_string();
    let bins = binaries();
    Some(World {
        _sshd: Sshd { child, port },
        bad_ssh: ssh_with("stranger"),
        ssh,
        base,
        remote_socket,
        bins,
    })
}

unsafe extern "C" {
    #[link_name = "getuid"]
    fn libc_getuid() -> u32;
}

/// This build's `thurm` and `thurmd` (built on demand when only the CLI was).
fn binaries() -> PathBuf {
    let thurm = PathBuf::from(env!("CARGO_BIN_EXE_thurm"));
    let dir = thurm.parent().unwrap().to_path_buf();
    if !dir.join("thurmd").is_file() {
        let profile_release = dir.ends_with("release");
        let mut c = Command::new(env!("CARGO"));
        c.args(["build", "-p", "thurm-daemon"]);
        if profile_release {
            c.arg("--release");
        }
        // `<target dir>/<profile>`, or `<target dir>/<triple>/<profile>` under --target: build
        // into the same place (cargo marks the target dir's root with CACHEDIR.TAG).
        let up = dir.parent().unwrap();
        if up.join("CACHEDIR.TAG").is_file() {
            c.arg("--target-dir").arg(up);
        } else if let Some(root) = up.parent().filter(|r| r.join("CACHEDIR.TAG").is_file()) {
            c.arg("--target-dir").arg(root);
            c.arg("--target").arg(up.file_name().unwrap());
        }
        assert!(c.status().unwrap().success(), "building thurmd");
    }
    assert!(
        dir.join("thurmd").is_file(),
        "no thurmd next to {}",
        thurm.display()
    );
    dir
}

fn remote(name: &str, socket: Option<String>) -> RemoteConfig {
    RemoteConfig {
        name: name.into(),
        host: "127.0.0.1".into(),
        socket,
        ..Default::default()
    }
}

struct Watch {
    seen: Arc<Mutex<Vec<Status>>>,
}

impl Watch {
    fn new() -> (Watch, impl Fn(&Status) + Send + Sync + 'static) {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let sink = seen.clone();
        (Watch { seen }, move |s: &Status| {
            sink.lock().push(s.clone())
        })
    }

    fn wait(&self, sup: &Supervisor, phase: Phase, secs: u64) -> Status {
        let deadline = Instant::now() + Duration::from_secs(secs);
        loop {
            let s = sup.status();
            if s.phase == phase {
                return s;
            }
            assert!(
                Instant::now() < deadline,
                "waited for {phase:?}; now {:?}: {:?}\nhistory: {:?}",
                s.phase,
                s.message,
                self.seen.lock().iter().map(|s| s.phase).collect::<Vec<_>>()
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

fn connect(socket: &str) -> Arc<Client> {
    Client::connect(
        ConnectOptions {
            socket: socket.into(),
            spawn_daemon: None,
            client_name: "loopback",
            ui: false,
        },
        |_| {},
        || {},
    )
    .expect("connect through the tunnel")
}

fn wait_screen(c: &Client, pane: u64, needle: &str) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Ok(Response::Text(t)) = c.request(Request::Capture {
            pane,
            opts: CaptureOpts::default(),
        }) && t.contains(needle)
        {
            return;
        }
        assert!(Instant::now() < deadline, "{needle:?} never showed up");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// A daemon of another protocol: refuses every Hello.
fn fake_old_daemon(path: &Path) -> std::thread::JoinHandle<()> {
    let _ = std::fs::remove_file(path);
    let l = UnixListener::bind(path).unwrap();
    std::thread::spawn(move || {
        for s in l.incoming().flatten().take(50) {
            let mut r = std::io::BufReader::new(s.try_clone().unwrap());
            let mut w = s;
            if let Ok(Some(env)) = codec::read_message::<_, Envelope>(&mut r) {
                let _ = codec::write_message(
                    &mut w,
                    &ServerMessage::Response {
                        id: env.id,
                        result: Err::<Response, _>(format!(
                            "protocol mismatch: daemon 12, client {}",
                            thurm_proto::PROTOCOL_VERSION
                        )),
                    },
                );
            }
        }
    })
}

fn cli(w: &World, args: &[&str]) -> std::process::Output {
    std::fs::write(
        w.base.join("lconfig/config.toml"),
        "[[remote]]\nname = \"loop\"\nhost = \"127.0.0.1\"\n",
    )
    .unwrap();
    Command::new(env!("CARGO_BIN_EXE_thurm"))
        .args(args)
        .env("THURM_REMOTE_DIR", w.base.join("local"))
        .env("THURM_CONFIG_DIR", w.base.join("lconfig"))
        .env("THURM_SOCKET", w.base.join("local/nothing.sock"))
        .env_remove("THURM_PANE_ID")
        .output()
        .unwrap()
}

#[test]
fn remote_workspace_over_loopback_ssh() {
    let Some(w) = setup() else { return };

    // 1. Nothing installed: reported, never installed in the background.
    let (watch, listener) = Watch::new();
    let sup = Supervisor::start(remote("loop", None), Some(w.ssh.clone()), true, listener);
    let s = watch.wait(&sup, Phase::NotInstalled, 30);
    assert!(s.message.unwrap().contains("not installed"));
    assert!(!w.base.join("rhome/.local/share/thurm/bin/thurm").exists());

    // 2. Install this build the way the app does (copying on a Mac, the release archive
    //    elsewhere), then connect. Beside thurm and thurmd, a Tailscale helper that the install
    //    must carry over too.
    let staged = w.base.join("staged");
    std::fs::create_dir_all(&staged).unwrap();
    for bin in ["thurm", "thurmd"] {
        std::os::unix::fs::symlink(w.bins.join(bin), staged.join(bin)).unwrap();
    }
    let helper = b"#!/bin/sh\nexit 0\n";
    std::fs::write(staged.join("thurm-tailnet"), helper).unwrap();
    std::fs::set_permissions(
        staged.join("thurm-tailnet"),
        std::fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    let plan = install::plan(&w.ssh, None, Some(&staged)).unwrap();
    assert!(!plan.installed);
    let method = if plan.methods.contains(&Method::Copy) {
        Method::Copy
    } else {
        let target = plan.host.artifact_target().expect("supported platform");
        let dir = w.base.join("artifacts");
        std::fs::create_dir_all(&dir).unwrap();
        let archive = dir.join(install::artifact_name(thurm_proto::BUILD, target));
        let ok = Command::new("tar")
            .arg("-czf")
            .arg(&archive)
            .arg("-C")
            .arg(&staged)
            .args(["-h", "thurm", "thurmd", "thurm-tailnet"])
            .status()
            .unwrap()
            .success();
        assert!(ok);
        unsafe { std::env::set_var("THURM_ARTIFACT_DIR", &dir) };
        Method::Download
    };
    let info = install::install(&w.ssh, &plan.host, method, Some(&staged)).unwrap();
    assert_eq!(info.build, thurm_proto::BUILD);
    assert_eq!(
        std::fs::read(w.base.join("rhome/.local/share/thurm/bin/thurm-tailnet")).unwrap(),
        helper,
        "the helper lands beside thurmd"
    );
    assert_eq!(info.socket, w.remote_socket);
    sup.kick(false);
    let s = watch.wait(&sup, Phase::Connected, 30);
    assert!(!s.upgrade_available);
    assert_eq!(s.remote_build.as_deref(), Some(thurm_proto::BUILD));
    let local = s.socket.clone();

    // 2b. The doctor: what is left, and the fixes Thurm runs over ssh.
    let bins = Some(w.bins.as_path());
    let r = doctor::run(&w.ssh, "loop", None, bins, false).unwrap();
    let state = |r: &doctor::Report, id: &str| r.check(id).map(|c| c.state);
    assert_eq!(state(&r, "thurm"), Some(State::Ok), "{:#?}", r.checks);
    assert_eq!(state(&r, "daemon"), Some(State::Ok));
    // OpenSSH forwards the daemon's socket: the forward is tried for real.
    assert_eq!(
        state(&r, "tunnel"),
        Some(State::Ok),
        "{:#?}",
        r.check("tunnel")
    );
    // No ~/.local/bin on the "host": `thurm` is not on PATH in plain ssh sessions.
    assert_eq!(state(&r, "path"), Some(State::Warn));
    assert_eq!(state(&r, "agent.claude"), Some(State::Warn));
    assert!(r.check("hooks.claude").is_none());
    doctor::fix(&w.ssh, None, bins, "path", false).unwrap();
    assert!(w.base.join("rhome/.local/bin/thurm").is_symlink());
    // An agent shows up (installed after Thurm): its hooks are missing, then fixed.
    let claude = w.base.join("rhome/.local/bin/claude");
    std::fs::write(&claude, "#!/bin/sh\nexit 0\n").unwrap();
    std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o755)).unwrap();
    let r = doctor::run(&w.ssh, "loop", None, bins, false).unwrap();
    assert_eq!(state(&r, "path"), Some(State::Ok));
    assert_eq!(state(&r, "agent.claude"), Some(State::Ok));
    assert_eq!(state(&r, "hooks.claude"), Some(State::Fail));
    let login = if r.plan.host.os == "Darwin" {
        State::Skip
    } else {
        State::Warn
    };
    assert_eq!(state(&r, "login.claude"), Some(login));
    let out = doctor::fix(&w.ssh, None, bins, "hooks.claude", false).unwrap();
    assert!(out.contains("hooks installed"), "{out}");
    let settings = std::fs::read_to_string(w.base.join("rhome/.claude/settings.json")).unwrap();
    assert!(settings.contains("agent-hook claude"));
    let r = doctor::run(&w.ssh, "loop", None, bins, false).unwrap();
    assert_eq!(state(&r, "hooks.claude"), Some(State::Ok));
    let argv = w.ssh.interactive_argv("exec claude").unwrap();
    assert!(argv.contains(&"-t".to_owned()) && argv.last().unwrap().starts_with("sh -c "));

    // 3. Panes through the tunnel.
    let c = connect(&local);
    let pane = match c
        .request(Request::CreatePane(CreatePane::default()))
        .unwrap()
    {
        Response::PaneCreated { pane } => pane,
        other => panic!("{other:?}"),
    };
    c.request(Request::Input {
        pane,
        data: b"echo remote-$((6*7))\r".to_vec(),
    })
    .unwrap();
    wait_screen(&c, pane, "remote-42");

    // 3b. A byte stream through the tunnel, on a connection of its own: the "host" dials a
    //     port on its loopback (this machine's, here).
    let echo = TcpListener::bind("127.0.0.1:0").unwrap();
    let echo_port = echo.local_addr().unwrap().port();
    let echo = std::thread::spawn(move || {
        let (mut conn, _) = echo.accept().unwrap();
        let mut rd = conn.try_clone().unwrap();
        std::io::copy(&mut rd, &mut conn).unwrap();
        conn.shutdown(std::net::Shutdown::Write).unwrap();
    });
    let ticket = c.dial_begin(echo_port).unwrap();
    let (mut down, mut up) = thurm_client::stream::open(Path::new(&local), &ticket.ticket).unwrap();
    let sent: Vec<u8> = (0..2 * 1024 * 1024 + 5).map(|i| (i % 253) as u8).collect();
    let mine = sent.clone();
    let writer = std::thread::spawn(move || {
        std::io::Write::write_all(&mut up, &mine).unwrap();
        up.finish().unwrap();
    });
    let mut got = Vec::new();
    std::io::Read::read_to_end(&mut down, &mut got).unwrap();
    writer.join().unwrap();
    assert!(got == sent, "{} bytes back of {}", got.len(), sent.len());
    down.wait_closed().unwrap();
    echo.join().unwrap();

    // 3c. Files up to the host, typed into the pane once both landed, and one back.
    use thurm_remote::transfer::{self, Cancel, Downloaded, Host, Upload};
    let host = Host {
        client: &c,
        socket: Path::new(&local),
    };
    let up_dir = w.base.join("upload");
    std::fs::create_dir_all(&up_dir).unwrap();
    let big: Vec<u8> = (0..700_000).map(|i| (i % 249) as u8).collect();
    std::fs::write(up_dir.join("one.bin"), &big).unwrap();
    let files = [
        Upload::Path(up_dir.join("one.bin")),
        Upload::Data {
            name: "two.png".into(),
            data: b"png".to_vec(),
        },
    ];
    let mut seen = Vec::new();
    transfer::upload(host, pane, &files, &Cancel::default(), |p| seen.push(p)).unwrap();
    assert_eq!(
        seen.last().map(|p| (p.done, p.total)),
        Some((700_003, 700_003))
    );
    // The paths are long: they wrap.
    let deadline = Instant::now() + Duration::from_secs(10);
    let screen = loop {
        let screen = match c.request(Request::Capture {
            pane,
            opts: CaptureOpts::default(),
        }) {
            Ok(Response::Text(t)) => t.replace('\n', ""),
            other => panic!("{other:?}"),
        };
        if screen.contains("two.png") {
            break screen;
        }
        assert!(
            Instant::now() < deadline,
            "the paths never showed up: {screen}"
        );
        std::thread::sleep(Duration::from_millis(50));
    };
    // In the batch's order.
    let one = screen.find("one.bin").expect(&screen);
    let two = screen.find("two.png").expect(&screen);
    assert!(one < two, "{screen}");
    c.request(Request::Input {
        pane,
        data: b"\x15".to_vec(),
    })
    .unwrap();
    // A folder is refused before anything goes.
    let e = transfer::upload(
        host,
        pane,
        &[Upload::Path(up_dir.clone())],
        &Cancel::default(),
        |_| {},
    )
    .unwrap_err();
    assert!(matches!(e, transfer::TransferError::Folder(_)), "{e}");

    let remote_file = w.base.join("rhome/remote.txt");
    std::fs::write(&remote_file, &big).unwrap();
    std::fs::File::options()
        .write(true)
        .open(&remote_file)
        .unwrap()
        .set_modified(std::time::SystemTime::now() - Duration::from_secs(60))
        .unwrap();
    // Changed (its change time) a moment ago, a file has no version yet.
    std::thread::sleep(Duration::from_millis(1100));
    let dest = up_dir.join("back.txt");
    let remote_path = remote_file.display().to_string();
    let got = transfer::download(
        host,
        pane,
        &remote_path,
        &dest,
        None,
        None,
        &Cancel::default(),
        |_| {},
    )
    .unwrap();
    let Downloaded::Saved(info) = got else {
        panic!("{got:?}")
    };
    assert!(std::fs::read(&dest).unwrap() == big);
    let again = transfer::download(
        host,
        pane,
        &remote_path,
        &dest,
        info.version.as_deref(),
        None,
        &Cancel::default(),
        |_| {},
    )
    .unwrap();
    assert!(matches!(again, Downloaded::NotModified(_)), "{again:?}");
    let e = transfer::download(
        host,
        pane,
        &remote_path,
        &up_dir.join("never"),
        None,
        Some(1000),
        &Cancel::default(),
        |_| {},
    )
    .unwrap_err();
    assert!(matches!(e, transfer::TransferError::TooLarge { .. }), "{e}");
    assert!(!up_dir.join("never").exists());

    // 4. `thurm --remote` routes through the app's tunnel.
    let out = cli(&w, &["--remote", "loop", "list"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains(&pane.to_string()));
    let out = cli(
        &w,
        &["--remote", "loop", "capture", "--pane", &pane.to_string()],
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("remote-42"));
    let out = cli(&w, &["--remote", "loop", "capture"]);
    assert!(
        !out.status.success(),
        "no implicit local pane with --remote"
    );

    // 4a. `thurm cp` copies a file to the host and back through the same tunnel.
    let cp_dir = w.base.join("cp");
    std::fs::create_dir_all(cp_dir.join("there")).unwrap();
    std::fs::create_dir_all(cp_dir.join("back")).unwrap();
    let note = cp_dir.join("note.txt");
    std::fs::write(&note, "copied-42\n").unwrap();
    let there = format!("loop:{}", cp_dir.join("there").display());
    let out = cli(&w, &["cp", note.to_str().unwrap(), &there, "--json"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let copied: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(copied[0]["bytes"], 10, "{copied}");
    // Where the file landed in the folder, not the folder that was named.
    let landed = |name: &str| {
        let at = std::fs::canonicalize(cp_dir.join("there"))
            .unwrap()
            .join(name);
        format!("loop:{}", at.display())
    };
    let to = |v: &serde_json::Value| {
        let (host, path) = v["to"].as_str().unwrap().split_once(':').unwrap();
        let path = std::fs::canonicalize(path).unwrap();
        format!("{host}:{}", path.display())
    };
    assert_eq!(to(&copied[0]), landed("note.txt"), "{copied}");
    // Several files into the folder: each with its own place.
    let (one, two) = (cp_dir.join("one.txt"), cp_dir.join("two.txt"));
    std::fs::write(&one, "1").unwrap();
    std::fs::write(&two, "22").unwrap();
    let out = cli(
        &w,
        &[
            "cp",
            one.to_str().unwrap(),
            two.to_str().unwrap(),
            &there,
            "--json",
        ],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let copied: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        (to(&copied[0]), to(&copied[1])),
        (landed("one.txt"), landed("two.txt")),
        "{copied}"
    );
    assert_eq!(copied[1]["bytes"], 2, "{copied}");
    assert_eq!(
        std::fs::read_to_string(cp_dir.join("there/note.txt")).unwrap(),
        "copied-42\n"
    );
    // A file that is there is kept unless it is to be replaced.
    let out = cli(&w, &["cp", note.to_str().unwrap(), &there]);
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("loop: ") && err.contains("is there already"),
        "{err}"
    );
    let out = cli(&w, &["cp", "--force", note.to_str().unwrap(), &there]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let from = format!("{there}/note.txt");
    let out = cli(&w, &["cp", &from, cp_dir.join("back").to_str().unwrap()]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(cp_dir.join("back/note.txt")).unwrap(),
        "copied-42\n"
    );
    let out = cli(&w, &["cp", "nobody:a", cp_dir.to_str().unwrap()]);
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        !out.status.success() && err.contains("no remote named \"nobody\""),
        "{err}"
    );
    // The forwards are the app's: with none open, and no daemon of this machine, it says so.
    let out = cli(&w, &["remote", "forwards"]);
    assert!(!out.status.success());

    // 4b. `thurm remote ports` lists what a program in the remote pane listens on, with its
    //     pane.
    let pane_port = free_port();
    c.request(Request::Input {
        pane,
        data: format!(
            "python3 -c 'import socket,time; s=socket.socket(); s.bind((\"127.0.0.1\",{pane_port})); s.listen(); print(\"listening-\"+str(s.getsockname()[1]), flush=True); time.sleep(600)'\r"
        )
        .into_bytes(),
    })
    .unwrap();
    wait_screen(&c, pane, &format!("listening-{pane_port}"));
    let out = cli(&w, &["remote", "ports", "loop", "--json"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let listed: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let ours = listed
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["pane"] == pane)
        .unwrap_or_else(|| panic!("pane {pane} not listed: {listed}"));
    assert_eq!(ours["complete"], true, "{listed}");
    assert!(
        ours["ports"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["port"] == pane_port && e["address"] == "127.0.0.1"),
        "port {pane_port} not listed for pane {pane}: {listed}"
    );
    // The table, too.
    let out = cli(&w, &["remote", "ports", "loop"]);
    let table = String::from_utf8_lossy(&out.stdout);
    assert!(
        table.lines().any(|l| l
            .split_whitespace()
            .take(2)
            .eq([pane.to_string(), pane_port.to_string()])),
        "{table}"
    );
    c.request(Request::Input {
        pane,
        data: b"\x03".to_vec(),
    })
    .unwrap();

    // 4c. `thurm remote forward` opens a port here: an HTTP GET through it reaches the
    //     "host"'s server. Its port number is taken here (host and Mac are one machine), so the
    //     forward listens on another.
    let http = TcpListener::bind("127.0.0.1:0").unwrap();
    let http_port = http.local_addr().unwrap().port();
    let server = std::thread::spawn(move || {
        let (mut conn, _) = http.accept().unwrap();
        let mut req = Vec::new();
        let mut byte = [0u8; 1];
        while !req.ends_with(b"\r\n\r\n") {
            assert_eq!(std::io::Read::read(&mut conn, &mut byte).unwrap(), 1);
            req.push(byte[0]);
        }
        assert!(req.starts_with(b"GET /hello?x=1 HTTP/1.1\r\n"));
        std::io::Write::write_all(
            &mut conn,
            b"HTTP/1.1 200 OK\r\nContent-Length: 11\r\nConnection: close\r\n\r\nremote-page",
        )
        .unwrap();
    });
    let mut forward = Command::new(env!("CARGO_BIN_EXE_thurm"))
        .args([
            "remote",
            "forward",
            "loop",
            &format!("http://localhost:{http_port}/hello?x=1"),
            "--no-open",
        ])
        .env("THURM_REMOTE_DIR", w.base.join("local"))
        .env("THURM_CONFIG_DIR", w.base.join("lconfig"))
        .env("THURM_STATE_DIR", w.base.join("lstate"))
        .env("THURM_SOCKET", w.base.join("local/nothing.sock"))
        .env_remove("THURM_PANE_ID")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut line = String::new();
    std::io::BufRead::read_line(
        &mut std::io::BufReader::new(forward.stdout.take().unwrap()),
        &mut line,
    )
    .unwrap();
    let url = line.trim();
    assert!(
        url.starts_with("http://localhost:") && url.ends_with("/hello?x=1"),
        "{url:?}"
    );
    let fwd_port: u16 = url["http://localhost:".len()..]
        .split('/')
        .next()
        .unwrap()
        .parse()
        .unwrap();
    assert_ne!(fwd_port, http_port);
    let mut conn = std::net::TcpStream::connect(("127.0.0.1", fwd_port)).unwrap();
    std::io::Write::write_all(
        &mut conn,
        b"GET /hello?x=1 HTTP/1.1\r\nHost: localhost\r\n\r\n",
    )
    .unwrap();
    let mut answer = String::new();
    std::io::Read::read_to_string(&mut conn, &mut answer).unwrap();
    assert!(answer.ends_with("remote-page"), "{answer:?}");
    server.join().unwrap();
    // The local port is remembered for next time.
    let remembered = std::fs::read_to_string(w.base.join("lstate/forwards.json")).unwrap();
    assert!(
        remembered.contains(&format!("\"loop:{http_port}\": {fwd_port}")),
        "{remembered}"
    );
    unsafe {
        kill(forward.id() as i32, 15);
    }
    assert!(forward.wait().unwrap().success());
    assert!(std::net::TcpStream::connect(("127.0.0.1", fwd_port)).is_err());

    // 5. The tunnel dies: reconnect; the remote pane is still there.
    let pid = s.tunnel_pid.expect("tunnel pid");
    let before = watch.seen.lock().len();
    unsafe {
        kill(pid as i32, 9);
    }
    let deadline = Instant::now() + Duration::from_secs(30);
    let s = loop {
        let saw_reconnecting = watch.seen.lock()[before..]
            .iter()
            .any(|s| s.phase == Phase::Reconnecting);
        let s = sup.status();
        if saw_reconnecting && s.phase == Phase::Connected && s.tunnel_pid != Some(pid) {
            break s;
        }
        assert!(
            Instant::now() < deadline,
            "waited for Reconnecting -> Connected with new pid; now {:?}: {:?}\nhistory: {:?}",
            s.phase,
            s.message,
            watch.seen.lock().iter().map(|s| s.phase).collect::<Vec<_>>()
        );
        std::thread::sleep(Duration::from_millis(50));
    };
    assert_ne!(s.tunnel_pid, Some(pid));
    let c = connect(&local);
    wait_screen(&c, pane, "remote-42");

    // 6. In-place daemon upgrade over ssh keeps the pane.
    let plan = install::plan(&w.ssh, None, Some(&w.bins)).unwrap();
    assert!(plan.installed);
    let d = plan.daemon.expect("daemon state");
    assert!(d.running && d.hot_upgrade);
    let out = install::upgrade_daemon(&w.ssh, None, Some(&d), false).unwrap();
    assert!(out.contains("panes kept"), "{out}");
    let c = connect(&local);
    wait_screen(&c, pane, "remote-42");
    drop(c);
    // The app's connection dropped with the old daemon; its restart check finds the same
    // tunnel healthy and says "connected" again, which is what makes the app reconnect.
    let tunnel = sup.status().tunnel_pid;
    let before = watch.seen.lock().len();
    sup.kick(true);
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let again = watch.seen.lock()[before..]
            .iter()
            .any(|s| s.phase == Phase::Connected && s.tunnel_pid == tunnel);
        if again {
            break;
        }
        assert!(Instant::now() < deadline, "no status after a restart check");
        std::thread::sleep(Duration::from_millis(50));
    }

    // 6b. The entry now names another socket: the connected tunnel is replaced, not kept
    //     because the old one still answers.
    let moved = w.base.join("rrun/moved.sock");
    let _moved = fake_old_daemon(&moved);
    let before = watch.seen.lock().len();
    sup.update(remote("loop", Some(moved.display().to_string())))
        .unwrap();
    let s = watch.wait(&sup, Phase::UpgradeNeeded, 30);
    assert!(
        !watch.seen.lock()[before..].iter().any(|s| {
            s.message.as_deref() == Some("the host's settings changed") && s.retry_at.is_some()
        }),
        "a settings change must not use the previous destination's retry delay"
    );
    assert!(
        s.message.as_deref().unwrap_or("").contains("protocol 12"),
        "{s:?}"
    );

    // 7. The app goes away: the CLI says the host is not connected, and fails.
    drop(sup);
    let out = cli(&w, &["--remote", "loop", "agents"]);
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("loop is not connected in Thurm (state: stopped)"),
        "{err}"
    );

    // 8. A daemon speaking another protocol: "upgrade needed", with its version.
    let old = w.base.join("rrun/old.sock");
    let _fake = fake_old_daemon(&old);
    let (watch, listener) = Watch::new();
    let sup = Supervisor::start(
        remote("old", Some(old.display().to_string())),
        Some(w.ssh.clone()),
        false,
        listener,
    );
    let s = watch.wait(&sup, Phase::UpgradeNeeded, 30);
    assert!(
        s.message.as_deref().unwrap_or("").contains("protocol 12"),
        "{s:?}"
    );
    drop(sup);

    // 9. Authentication that needs a person (BatchMode): needs attention, with ssh's words.
    let (watch, listener) = Watch::new();
    let sup = Supervisor::start(
        remote("stranger", None),
        Some(w.bad_ssh.clone()),
        false,
        listener,
    );
    let s = watch.wait(&sup, Phase::NeedsAttention, 30);
    let m = s.message.unwrap_or_default();
    assert!(m.contains("Permission denied"), "{m}");
    drop(sup);
    assert_ne!(w._sshd.port, 0);

    // 10. Pairing the iOS app with the host: its entry in the code (host key from this side's
    //     known hosts), and the phone's key in its authorized_keys.
    let entry = pairing::host_entry(&remote("loop", None), &w.ssh);
    assert!(entry.error.is_none(), "{entry:?}");
    assert_eq!(
        (entry.host.as_str(), entry.port),
        ("127.0.0.1", w._sshd.port)
    );
    let out = Command::new("ssh-keygen")
        .arg("-lf")
        .arg(w.base.join("keys/host.pub"))
        .output()
        .unwrap();
    let fingerprint = String::from_utf8_lossy(&out.stdout)
        .split(' ')
        .nth(1)
        .unwrap()
        .to_owned();
    assert_eq!(entry.host_keys, [fingerprint]);

    let keys = w.base.join("rhome/.ssh/authorized_keys");
    let other = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAINx8GUwWGlzynTf2livkowYPZiyb97ww3S3Lhj7csFN+ me@laptop\n";
    std::fs::create_dir_all(keys.parent().unwrap()).unwrap();
    std::fs::write(&keys, other).unwrap();
    let key = pairing::DeviceKey::parse(DEVICE_KEY).unwrap();
    pairing::authorize(&w.ssh, &key).unwrap();
    pairing::authorize(&w.ssh, &key).unwrap();
    let text = std::fs::read_to_string(&keys).unwrap();
    assert_eq!(
        text,
        format!(
            "{other}restrict,port-forwarding {} thurm-ios:iPhone\n",
            key.key
        ),
        "added once, with Thurm's options"
    );
    let mode = std::fs::metadata(&keys).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    assert_eq!(pairing::devices(&w.ssh).unwrap(), ["iPhone"]);
    pairing::revoke(&w.ssh, "iPhone").unwrap();
    assert_eq!(std::fs::read_to_string(&keys).unwrap(), other);
    assert!(pairing::devices(&w.ssh).unwrap().is_empty());
    // Managed elsewhere (read-only): a clear error, the file untouched.
    std::fs::set_permissions(&keys, std::fs::Permissions::from_mode(0o400)).unwrap();
    if unsafe { geteuid() } != 0 {
        let err = pairing::authorize(&w.ssh, &key).unwrap_err();
        assert!(
            matches!(err, pairing::PairingError::NotWritable { .. }),
            "{err}"
        );
        assert_eq!(err.to_string(), "authorized_keys is not writable");
        assert_eq!(std::fs::read_to_string(&keys).unwrap(), other);
    }
}

const DEVICE_KEY: &str = "ecdsa-sha2-nistp256 AAAAE2VjZHNhLXNoYTItbmlzdHAyNTYAAAAIbmlzdHAyNTYAAABBBCX3gCbaYfg5u9YLs2Wl/JueENke93ZHXviQRq40gOlkHjaEa1MveakIBTyg0/VVXe/fFWxV3pteMd9Pe1sUf8g= thurm-ios:iPhone";

unsafe extern "C" {
    fn kill(pid: i32, sig: i32) -> i32;
    fn geteuid() -> u32;
}
