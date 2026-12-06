use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};

const PRIV_KEY: &str = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=";
const PUB_KEY: &str = "AQIDBAUGBwgJCgsMDQ4PEBESExQVFhcYGRobHB0eHyA=";
const PSK: &str = "CAkKCwwNDg8QERITFBUWFxgZGhscHR4fICEiIyQlJic=";

fn sample_conf() -> String {
    format!(
        "[Interface]\nPrivateKey = {PRIV_KEY}\nAddress = 10.66.66.2/24\nMTU = 1380\n\n\
         [Peer]\nPublicKey = {PUB_KEY}\nPresharedKey = {PSK}\n\
         Endpoint = 203.0.113.10:51820\nAllowedIPs = 10.66.66.0/24\nPersistentKeepalive = 20\n"
    )
}

fn thurm(home: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_thurm"))
        .env("THURM_CONFIG_DIR", home.join("config"))
        .env("THURM_SOCKET", home.join("nonexistent.sock"))
        .args(args)
        .output()
        .unwrap()
}

fn thurm_stdin(home: &Path, args: &[&str], stdin_bytes: &[u8]) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_thurm"))
        .env("THURM_CONFIG_DIR", home.join("config"))
        .env("THURM_SOCKET", home.join("nonexistent.sock"))
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(stdin_bytes).unwrap();
    child.wait_with_output().unwrap()
}

fn assert_no_secrets(out: &Output) {
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !stdout.contains(PRIV_KEY) && !stderr.contains(PRIV_KEY),
        "private_key leaked!\nstdout: {stdout}\nstderr: {stderr}"
    );
    assert!(
        !stdout.contains(PSK) && !stderr.contains(PSK),
        "preshared_key leaked!\nstdout: {stdout}\nstderr: {stderr}"
    );
}

#[test]
fn cli_wireguard_import_stdin_list_show_remote_edit_remove_and_completions() {
    let home = std::env::temp_dir().join(format!("thurm-cli-wg-e2e-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(home.join("config")).unwrap();
    std::fs::write(
        home.join("config/config.toml"),
        "[[remote]]\nname = \"devbox\"\nhost = \"me@10.66.66.10\"\n",
    )
    .unwrap();

    // 1. Dynamic shell completions expose `wireguard` / `wg` and its subcommands.
    let comp = Command::new(env!("CARGO_BIN_EXE_thurm"))
        .env("THURM_COMPLETE", "fish")
        .args(["--", "thurm", "wg", ""])
        .output()
        .unwrap();
    assert!(comp.status.success());
    let comp_out = String::from_utf8_lossy(&comp.stdout);
    for sub in ["list", "show", "import", "remove"] {
        assert!(
            comp_out.contains(sub),
            "missing completion {sub}: {comp_out}"
        );
    }

    // 2. Oversized stdin import is rejected cleanly and never leaks input.
    let oversized = vec![b'A'; 64 * 1024 + 128];
    let out = thurm_stdin(&home, &["wg", "import", "home", "-"], &oversized);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("exceeds maximum size"));

    // 3. Valid stdin import succeeds and never prints secrets.
    let out = thurm_stdin(
        &home,
        &["wg", "import", "home", "-", "--json"],
        sample_conf().as_bytes(),
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_no_secrets(&out);
    let imported: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(imported["name"], "home");
    assert_eq!(imported["private_key"], "[REDACTED]");
    assert_eq!(imported["preshared_key"], "[REDACTED]");
    assert_eq!(imported["has_private_key"], true);
    assert_eq!(imported["has_preshared_key"], true);

    // 4. `thurm remote edit devbox --wireguard home` binds profile and surfaces in `remote list`.
    let out = thurm(&home, &["remote", "edit", "devbox", "--wireguard", "home"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    let out = thurm(&home, &["remote", "list", "--json"]);
    assert!(out.status.success());
    let remotes: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(remotes[0]["name"], "devbox");
    assert_eq!(remotes[0]["wireguard"], "home");

    let out = thurm(&home, &["remote", "list"]);
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("wireguard (home)"));

    // 5. `thurm wireguard list` and `show` (text and JSON) redact all secrets.
    for args in [
        &["wireguard", "list"][..],
        &["wg", "list", "--json"],
        &["wg", "show", "home"],
        &["wg", "show", "home", "--json"],
    ] {
        let out = thurm(&home, args);
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_no_secrets(&out);
    }

    let list_json: serde_json::Value =
        serde_json::from_slice(&thurm(&home, &["wg", "list", "--json"]).stdout).unwrap();
    assert_eq!(list_json[0]["name"], "home");
    assert_eq!(list_json[0]["endpoint"], "203.0.113.10:51820");
    assert_eq!(list_json[0]["remotes"], serde_json::json!(["devbox"]));
    assert!(list_json[0].get("private_key").is_none());
    assert!(list_json[0].get("preshared_key").is_none());

    // 6. `thurm wg remove home` refuses while `devbox` references it; `--force` detaches & removes.
    let out = thurm(&home, &["wg", "remove", "home"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("devbox"));

    let out = thurm(&home, &["wg", "remove", "home", "--force", "--json"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let rem_json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(rem_json["removed"], true);
    assert_eq!(rem_json["detached_remotes"], serde_json::json!(["devbox"]));

    // 7. `remote list --json` now has wireguard: null.
    let remotes_after: serde_json::Value =
        serde_json::from_slice(&thurm(&home, &["remote", "list", "--json"]).stdout).unwrap();
    assert_eq!(remotes_after[0]["wireguard"], serde_json::Value::Null);

    let _ = std::fs::remove_dir_all(&home);
}
