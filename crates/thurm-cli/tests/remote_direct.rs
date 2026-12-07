//! CLI integration tests for `mode = "direct"` remote hosts (`thurm remote add/list/status/edit`
//! and daemon-only command guardrails) using a real loopback `sshd` KEX endpoint.

use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use base64::Engine as _;
use serde_json::Value;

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

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn spawn_loopback_sshd(dir: &Path, host_key_path: &Path) -> Option<Sshd> {
    let Some(sshd) = find_sshd() else {
        assert!(
            std::env::var_os("THURM_REQUIRE_SSHD").is_none(),
            "no sshd found, and THURM_REQUIRE_SSHD is set"
        );
        eprintln!("note: no sshd found; skipping remote_direct sshd KEX test");
        return None;
    };

    let port = free_port();
    let auth_keys = dir.join("authorized_keys");
    std::fs::write(&auth_keys, "").unwrap();
    let cfg_path = dir.join("sshd_config");
    std::fs::write(
        &cfg_path,
        format!(
            "Port {port}\n\
             ListenAddress 127.0.0.1\n\
             HostKey {}\n\
             AuthorizedKeysFile {}\n\
             PasswordAuthentication no\n\
             KbdInteractiveAuthentication no\n\
             PubkeyAuthentication yes\n\
             StrictModes no\n\
             PidFile {}/sshd.pid\n",
            host_key_path.display(),
            auth_keys.display(),
            dir.display(),
        ),
    )
    .unwrap();

    let child = Command::new(&sshd)
        .arg("-D")
        .arg("-f")
        .arg(&cfg_path)
        .arg("-E")
        .arg(dir.join("sshd.log"))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("start loopback sshd");

    let deadline = Instant::now() + Duration::from_secs(10);
    while TcpStream::connect(("127.0.0.1", port)).is_err() {
        assert!(Instant::now() < deadline, "loopback sshd did not listen on {port}");
        std::thread::sleep(Duration::from_millis(25));
    }

    Some(Sshd { child, port })
}

fn temp_dir(name: &str) -> PathBuf {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = PathBuf::from(format!(
        "/tmp/thurm-cli-direct-{name}-{}-{n}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::canonicalize(dir).unwrap()
}

fn sha256_fingerprint_from_pub_line(pub_line: &str) -> String {
    use std::io::Write as _;
    let mut child = Command::new("ssh-keygen")
        .args(["-lf", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(pub_line.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success());
    let text = String::from_utf8_lossy(&out.stdout);
    text.split_whitespace()
        .find(|tok| tok.starts_with("SHA256:"))
        .expect("SHA256 fingerprint")
        .to_owned()
}

fn run_thurm(env_root: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_thurm"))
        .env("HOME", env_root.join("home"))
        .env("THURM_CONFIG_DIR", env_root.join("config"))
        .env("THURM_STATE_DIR", env_root.join("state"))
        .env("THURM_SOCKET", env_root.join("nonexistent.sock"))
        .env_remove("SSH_AUTH_SOCK")
        .args(args)
        .output()
        .unwrap()
}

#[test]
fn cli_remote_direct_add_trust_list_status_edit_and_daemon_exclusions() {
    let dir = temp_dir("e2e");
    let home = dir.join("home");
    let ssh_dir = home.join(".ssh");
    let cfg_dir = dir.join("config");
    let state_dir = dir.join("state");
    for d in [&ssh_dir, &cfg_dir, &state_dir] {
        std::fs::create_dir_all(d).unwrap();
    }
    std::fs::set_permissions(&ssh_dir, std::fs::Permissions::from_mode(0o700)).unwrap();

    // Generate an Ed25519 host keypair and start a real loopback sshd KEX listener.
    let host_key_path = dir.join("host_ed25519");
    let ok = Command::new("ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", "", "-f"])
        .arg(&host_key_path)
        .status()
        .unwrap()
        .success();
    assert!(ok);
    let pub_line = std::fs::read_to_string(host_key_path.with_extension("pub"))
        .unwrap()
        .trim()
        .to_owned();
    let expected_fp = sha256_fingerprint_from_pub_line(&pub_line);

    let Some(sshd) = spawn_loopback_sshd(&dir, &host_key_path) else {
        let _ = std::fs::remove_dir_all(&dir);
        return;
    };
    let endpoint = format!("me@127.0.0.1:{}", sshd.port);

    let known_hosts = ssh_dir.join("known_hosts");
    std::fs::write(&known_hosts, "").unwrap();
    std::fs::write(
        ssh_dir.join("config"),
        format!(
            "Host *\n\
             \tUserKnownHostsFile {}\n\
             \tGlobalKnownHostsFile none\n\
             \n\
             Host proxied\n\
             \tHostName 127.0.0.1\n\
             \tPort {}\n\
             \tUser alice\n\
             \tProxyJump bastion\n",
            known_hosts.display(),
            sshd.port,
        ),
    )
    .unwrap();

    // Pre-seed a WireGuard profile in config.toml.
    let wg_priv = base64::engine::general_purpose::STANDARD.encode([1u8; 32]);
    let wg_pub = base64::engine::general_purpose::STANDARD.encode([2u8; 32]);
    std::fs::write(
        cfg_dir.join("config.toml"),
        format!(
            "[wireguard.wg0]\n\
             endpoint = \"203.0.113.10:51820\"\n\
             server_public_key = \"{wg_pub}\"\n\
             private_key = \"{wg_priv}\"\n\
             address = \"10.66.66.2/24\"\n"
        ),
    )
    .unwrap();

    // 1. Non-TTY & --yes without --host-key fail closed when known_hosts is empty.
    let out_no_tty = run_thurm(&dir, &["remote", "add", "lab", &endpoint, "--mode", "direct"]);
    assert!(!out_no_tty.status.success());
    let err_no_tty = String::from_utf8_lossy(&out_no_tty.stderr);
    assert!(err_no_tty.contains("--host-key"), "{err_no_tty}");

    let out_yes = run_thurm(
        &dir,
        &["remote", "add", "lab", &endpoint, "--mode", "direct", "--yes"],
    );
    assert!(!out_yes.status.success());
    let err_yes = String::from_utf8_lossy(&out_yes.stderr);
    assert!(
        err_yes.contains("--yes") && err_yes.contains("--host-key"),
        "{err_yes}"
    );

    // 2. Reject invalid flag/mode/config combinations.
    let out_bad_mode = run_thurm(
        &dir,
        &[
            "remote",
            "add",
            "bad1",
            &endpoint,
            "--mode",
            "thurmd",
            "--transport",
            "ssh",
        ],
    );
    assert!(!out_bad_mode.status.success());

    let out_ws = run_thurm(
        &dir,
        &["remote", "add", "bad2", "ws://box.ts.net:7443", "--mode", "direct"],
    );
    assert!(!out_ws.status.success());

    let out_ssh_mosh_server = run_thurm(
        &dir,
        &[
            "remote",
            "add",
            "bad3",
            "me@10.66.66.1",
            "--mode",
            "direct",
            "--transport",
            "ssh",
            "--mosh-server",
            "/usr/bin/mosh-server",
            "--host-key",
            &expected_fp,
        ],
    );
    assert!(!out_ssh_mosh_server.status.success());

    let out_proxy = run_thurm(
        &dir,
        &[
            "remote",
            "add",
            "bad4",
            "proxied",
            "--mode",
            "direct",
            "--host-key",
            &expected_fp,
        ],
    );
    assert!(!out_proxy.status.success());
    let err_proxy = String::from_utf8_lossy(&out_proxy.stderr);
    assert!(err_proxy.to_lowercase().contains("proxyjump"), "{err_proxy}");

    let wrong_fp = "SHA256:47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU";
    let out_mismatch = run_thurm(
        &dir,
        &[
            "remote",
            "add",
            "bad5",
            &endpoint,
            "--mode",
            "direct",
            "--host-key",
            wrong_fp,
        ],
    );
    assert!(!out_mismatch.status.success());
    let err_mismatch = String::from_utf8_lossy(&out_mismatch.stderr);
    assert!(err_mismatch.contains("mismatch"), "{err_mismatch}");

    // 3. Valid --mode direct --host-key probes live sshd KEX, matches expected_fp,
    //    and persists [[remote]] with mode="direct", forward_links=false.
    let out_add = run_thurm(
        &dir,
        &[
            "remote",
            "add",
            "lab",
            &endpoint,
            "--mode",
            "direct",
            "--transport",
            "mosh",
            "--mosh-ports",
            "60000:60100",
            "--host-key",
            &expected_fp,
        ],
    );
    assert!(
        out_add.status.success(),
        "{}",
        String::from_utf8_lossy(&out_add.stderr)
    );
    let cfg_text = std::fs::read_to_string(cfg_dir.join("config.toml")).unwrap();
    let cfg = thurm_config::Config::parse(&cfg_text).unwrap();
    let lab = cfg.remote("lab").expect("lab saved in config");
    assert_eq!(lab.mode, thurm_config::RemoteMode::Direct);
    assert!(!lab.forward_links);
    assert!(!lab.effective_forward_links());
    assert_eq!(lab.host_keys, vec![expected_fp.clone()]);
    assert_eq!(lab.mosh_ports.as_deref(), Some("60000:60100"));

    // 4. `remote list` and `remote list --json`.
    let out_list = run_thurm(&dir, &["remote", "list"]);
    assert!(out_list.status.success());
    let list_text = String::from_utf8_lossy(&out_list.stdout);
    assert!(list_text.contains("direct (mosh)"), "{list_text}");

    let out_list_json = run_thurm(&dir, &["remote", "list", "--json"]);
    assert!(out_list_json.status.success());
    let list_v: Value = serde_json::from_slice(&out_list_json.stdout).unwrap();
    assert_eq!(list_v[0]["name"], "lab");
    assert_eq!(list_v[0]["mode"], "direct");
    assert_eq!(list_v[0]["direct_transport"], "mosh");
    assert_eq!(list_v[0]["transport"], "direct");

    // 5. `remote status`, `remote status --probe`, and `--json`.
    let out_status = run_thurm(&dir, &["remote", "status", "lab"]);
    assert!(
        out_status.status.success(),
        "{}",
        String::from_utf8_lossy(&out_status.stderr)
    );
    let status_text = String::from_utf8_lossy(&out_status.stdout);
    assert!(status_text.contains("direct"), "{status_text}");
    assert!(!status_text.contains("daemon socket missing"), "{status_text}");

    let out_probe = run_thurm(&dir, &["remote", "status", "lab", "--probe", "--json"]);
    assert!(
        out_probe.status.success(),
        "{}",
        String::from_utf8_lossy(&out_probe.stderr)
    );
    let probe_v: Value = serde_json::from_slice(&out_probe.stdout).unwrap();
    assert_eq!(probe_v["mode"], "direct");
    assert_eq!(probe_v["probe"]["ok"], true);
    assert_eq!(probe_v["probe"]["trusted"], true);
    assert_eq!(probe_v["probe"]["presented"][0]["fingerprint"], expected_fp);

    // 6. `remote edit` updates direct fields and allows mosh_only + wireguard.
    let out_edit_ok = run_thurm(
        &dir,
        &[
            "remote",
            "edit",
            "lab",
            "--transport",
            "mosh_only",
            "--user",
            "bob",
        ],
    );
    assert!(
        out_edit_ok.status.success(),
        "{}",
        String::from_utf8_lossy(&out_edit_ok.stderr)
    );
    let out_edit_wg = run_thurm(&dir, &["remote", "edit", "lab", "--wireguard", "wg0"]);
    assert!(
        out_edit_wg.status.success(),
        "{}",
        String::from_utf8_lossy(&out_edit_wg.stderr)
    );
    let edited_cfg = thurm_config::Config::parse(
        &std::fs::read_to_string(cfg_dir.join("config.toml")).unwrap(),
    )
    .unwrap();
    let edited_lab = edited_cfg.remote("lab").expect("lab in config");
    assert_eq!(
        edited_lab.transport,
        Some(thurm_config::DirectTransport::MoshOnly)
    );
    assert_eq!(edited_lab.wireguard.as_deref(), Some("wg0"));

    // 7. Daemon-only commands reject direct hosts cleanly.
    for args in [
        &["--remote", "lab", "list"][..],
        &["remote", "forwards", "lab"],
        &["remote", "forward", "lab", "8080"],
        &["remote", "ports", "lab"],
        &["remote", "install", "lab"],
        &["remote", "doctor", "lab"],
    ] {
        let out = run_thurm(&dir, args);
        assert!(!out.status.success(), "{args:?} unexpectedly succeeded");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("direct") || stderr.contains("thurmd"),
            "{args:?} stderr: {stderr}"
        );
    }

    drop(sshd);
    let _ = std::fs::remove_dir_all(&dir);
}
