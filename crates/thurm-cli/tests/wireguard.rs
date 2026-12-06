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

#[test]
fn cli_wireguard_link_traversal_and_writable_base_force_remove() {
    use std::os::unix::fs::PermissionsExt;

    let home = std::env::temp_dir().join(format!("thurm-cli-wg-link-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(home.join("config")).unwrap();
    std::fs::create_dir_all(home.join("work")).unwrap();

    // Writable config.toml defines [wireguard.home] + [[remote]] box referencing home.
    std::fs::write(
        home.join("config/config.toml"),
        format!(
            "[wireguard.home]\n\
             endpoint = \"203.0.113.10:51820\"\n\
             server_public_key = \"{PUB_KEY}\"\n\
             private_key = \"{PRIV_KEY}\"\n\
             address = \"10.66.66.2/24\"\n\n\
             [[remote]]\n\
             name = \"box\"\n\
             host = \"me@10.66.66.10\"\n\
             wireguard = \"home\"\n"
        ),
    )
    .unwrap();

    // 1. --link rejects 0o644 permissions, accepts 0o600, and absolutizes relative paths without
    // dereferencing a final symlink (so Nix / Home Manager symlinks stay intact).
    let target_conf = home.join("work/real.conf");
    std::fs::write(&target_conf, sample_conf()).unwrap();
    std::fs::set_permissions(&target_conf, std::fs::Permissions::from_mode(0o644)).unwrap();

    let out = thurm(
        &home,
        &["wg", "import", "linked", target_conf.to_str().unwrap(), "--link"],
    );
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("permissions are too open"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    std::fs::set_permissions(&target_conf, std::fs::Permissions::from_mode(0o600)).unwrap();
    let link_conf = home.join("work/link.conf");
    std::os::unix::fs::symlink(&target_conf, &link_conf).unwrap();

    let out = Command::new(env!("CARGO_BIN_EXE_thurm"))
        .current_dir(home.join("work"))
        .env("THURM_CONFIG_DIR", home.join("config"))
        .env("THURM_SOCKET", home.join("nonexistent.sock"))
        .args(["wg", "import", "linked", "./link.conf", "--link"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_no_secrets(&out);

    let show_text = thurm(&home, &["wg", "show", "linked"]);
    assert!(show_text.status.success());
    assert_no_secrets(&show_text);
    let show_str = String::from_utf8_lossy(&show_text.stdout);
    assert!(show_str.contains("(from config_file)"), "{show_str}");

    let show_json_out = thurm(&home, &["wg", "show", "linked", "--json"]);
    assert!(show_json_out.status.success());
    assert_no_secrets(&show_json_out);
    let show_json: serde_json::Value = serde_json::from_slice(&show_json_out.stdout).unwrap();
    let saved_cf = show_json["config_file"].as_str().unwrap();
    assert!(Path::new(saved_cf).is_absolute(), "{saved_cf}");
    assert!(
        saved_cf.ends_with("/work/link.conf"),
        "expected preserved symlink path, got {saved_cf}"
    );

    // 2. Rejects `..` in .conf path (both inline and --link) and invalid/traversal profile names.
    for args in [
        &["wg", "import", "bad", "../work/real.conf"][..],
        &["wg", "import", "bad", "../work/real.conf", "--link"],
        &["wg", "import", "../evil", target_conf.to_str().unwrap()],
        &["wg", "import", "a/b", target_conf.to_str().unwrap()],
        &["wg", "show", "../evil"],
        &["wg", "show", "a/b"],
        &["wg", "remove", "../evil"],
        &["wg", "remove", "a/b"],
    ] {
        let out = thurm(&home, args);
        assert!(
            !out.status.success(),
            "expected failure for {args:?}, got stdout: {}",
            String::from_utf8_lossy(&out.stdout)
        );
    }

    // 3. With `linked` in settings.toml, `thurm wg remove home --force` detaches `box` in
    // writable config.toml and removes [wireguard.home] cleanly.
    let out = thurm(&home, &["wg", "remove", "home", "--force", "--json"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let rem: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(rem["removed"], true);
    assert_eq!(rem["detached_remotes"], serde_json::json!(["box"]));

    let remotes_after: serde_json::Value =
        serde_json::from_slice(&thurm(&home, &["remote", "list", "--json"]).stdout).unwrap();
    assert_eq!(remotes_after[0]["wireguard"], serde_json::Value::Null);

    let list_after: serde_json::Value =
        serde_json::from_slice(&thurm(&home, &["wg", "list", "--json"]).stdout).unwrap();
    assert_eq!(list_after.as_array().unwrap().len(), 1);
    assert_eq!(list_after[0]["name"], "linked");

    let _ = std::fs::remove_dir_all(&home);
}
