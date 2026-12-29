use std::process::Command;

use super::*;

fn find_iroh_helper_pids(daemon_pid: u32) -> Vec<i32> {
    let out = Command::new("ps")
        .args(["-axo", "pid=,ppid=,args="])
        .output()
        .expect("run ps");
    assert!(out.status.success(), "ps failed");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let mut pids = Vec::new();
    for line in stdout.lines() {
        let trimmed = line.trim();
        let mut parts = trimmed.split_whitespace();
        let Some(pid_s) = parts.next() else { continue };
        let Some(ppid_s) = parts.next() else { continue };
        let Ok(pid) = pid_s.parse::<i32>() else {
            continue;
        };
        let Ok(ppid) = ppid_s.parse::<u32>() else {
            continue;
        };
        if ppid == daemon_pid && trimmed.contains("--iroh-helper") {
            pids.push(pid);
        }
    }
    pids
}

fn wait_for_helper_pid(daemon_pid: u32, exclude: Option<i32>, timeout: Duration) -> i32 {
    let deadline = Instant::now() + timeout;
    loop {
        let pids = find_iroh_helper_pids(daemon_pid);
        if let Some(&pid) = pids.iter().find(|&&p| Some(p) != exclude) {
            return pid;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for iroh helper child of daemon {daemon_pid} (found: {pids:?})"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn iroh_status(client: &Client) -> IrohStatus {
    match client.request(Request::IrohStatus).unwrap() {
        Response::IrohStatus(s) => s,
        other => panic!("unexpected response: {other:?}"),
    }
}

fn wait_iroh_running(client: &Client, timeout: Duration) -> IrohStatus {
    let deadline = Instant::now() + timeout;
    loop {
        let st = iroh_status(client);
        if st.running && st.endpoint_id.is_some() {
            return st;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for iroh helper to run: {st:?}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn isolated_iroh_helper_survives_sigusr2_upgrade_and_recovers_from_sigkill() {
    let env = Env::new("iroh-helper-isolation");
    std::fs::write(
        env.dir.join("config/config.toml"),
        r#"
[terminal]
shell = ["/bin/sh"]

[session]
snapshot_interval_secs = 1

[iroh.listen]
enabled = true
discovery = false
"#,
    )
    .unwrap();

    let daemon = env.start();
    let daemon_pid = daemon.child.id();
    let (client, _rx) = env.connect();

    // Start a real PTY pane and set a shell variable so post-upgrade and post-SIGKILL checks prove
    // the exact original shell survived (using split printf arguments that cannot match typed echo).
    let pane = create(&client, &env.dir);
    wait_match(&client, pane, r"\$");
    client
        .request(Request::Input {
            pane,
            data: b"MARKER=live42; printf '%s_%s\\n' INIT \"$MARKER\"\r".to_vec(),
        })
        .unwrap();
    wait_match(&client, pane, "INIT_live42");

    let initial_status = wait_iroh_running(&client, Duration::from_secs(10));
    let endpoint_id = initial_status.endpoint_id.clone().expect("endpoint_id");
    let helper_pid = wait_for_helper_pid(daemon_pid, None, Duration::from_secs(5));
    assert_ne!(helper_pid, daemon_pid as i32);

    // Authorize a peer over daemon RPC and verify the isolated helper reflects it.
    let peer_id = thurm_iroh::PeerId::from(thurm_iroh::generate_secret_key().public()).to_string();
    let auth_resp = client
        .request(Request::IrohAuthorizePeer {
            name: "test-phone".into(),
            endpoint_id: peer_id.clone(),
        })
        .unwrap();
    assert!(matches!(auth_resp, Response::IrohStatus(_)));
    let st_after_auth = iroh_status(&client);
    assert!(
        st_after_auth
            .paired_peers
            .iter()
            .any(|p| p.endpoint_id == peer_id),
        "authorized peer missing: {st_after_auth:?}"
    );

    // SIGUSR2 in-place upgrade: the SAME helper PID and the live PTY must both survive!
    let client = workflows_upgrade::upgrade(&env, &daemon, &client);
    let upgraded_status = wait_iroh_running(&client, Duration::from_secs(10));
    assert_eq!(
        upgraded_status.endpoint_id.as_deref(),
        Some(endpoint_id.as_str()),
        "endpoint_id must stay identical across SIGUSR2 upgrade"
    );
    let helper_pids_after_upgrade = find_iroh_helper_pids(daemon_pid);
    assert_eq!(
        helper_pids_after_upgrade,
        vec![helper_pid],
        "current helper binary must be adopted in-place across SIGUSR2 without respawn"
    );

    // Verify the original shell survived the upgrade (assembled output cannot match typed input).
    client
        .request(Request::Input {
            pane,
            data: b"printf '%s_%s\\n' AFTER_UPG \"$MARKER\"\r".to_vec(),
        })
        .unwrap();
    wait_match(&client, pane, "AFTER_UPG_live42");

    // SIGKILL the isolated helper: PTY must survive untouched and supervisor must respawn a new PID.
    assert_eq!(unsafe { libc::kill(helper_pid, libc::SIGKILL) }, 0);
    let respawned_pid = wait_for_helper_pid(daemon_pid, Some(helper_pid), Duration::from_secs(10));
    assert_ne!(respawned_pid, helper_pid);
    let recovered_status = wait_iroh_running(&client, Duration::from_secs(10));
    assert_eq!(
        recovered_status.endpoint_id.as_deref(),
        Some(endpoint_id.as_str()),
        "respawned helper must recover the same endpoint_id"
    );

    // Prove the original PTY shell is still alive and responsive after helper SIGKILL.
    client
        .request(Request::Input {
            pane,
            data: b"printf '%s_%s\\n' AFTER_KILL \"$MARKER\"\r".to_vec(),
        })
        .unwrap();
    wait_match(&client, pane, "AFTER_KILL_live42");

    // Revoke the paired peer and verify cleanup succeeds cleanly against the respawned helper.
    let revoke_resp = client
        .request(Request::RevokePhone {
            name: "test-phone".into(),
        })
        .unwrap();
    assert!(matches!(revoke_resp, Response::Ok), "{revoke_resp:?}");
    let st_after_revoke = iroh_status(&client);
    assert!(
        !st_after_revoke
            .paired_peers
            .iter()
            .any(|p| p.endpoint_id == peer_id),
        "revoked peer still present: {st_after_revoke:?}"
    );
}
