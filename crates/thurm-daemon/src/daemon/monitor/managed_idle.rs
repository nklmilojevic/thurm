use super::*;

#[test]
fn managed_turn_survives_pane_close_and_last_disconnect() {
    let root = std::env::temp_dir()
        .canonicalize()
        .unwrap()
        .join(format!("managed-idle-{}", std::process::id()));
    std::fs::create_dir(&root).unwrap();
    let mut cfg = Config::default();
    cfg.session.daemon_idle_exit_secs = 1;
    cfg.agents.managed_roots.push(root.clone());
    let daemon = Daemon::new(
        cfg.clone(),
        root.join("socket"),
        root.join("state"),
        Arc::new(AtomicBool::new(false)),
    );
    let (client, _rx) = daemon.add_client();
    let pane = daemon
        .create_pane(
            CreatePane {
                command: Some(vec!["cat".into()]),
                ..Default::default()
            },
            None,
        )
        .unwrap();
    let issued = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let request = serde_json::json!({"op":"start","pane":pane,"provider":"fake","text":"ask",
        "issued_at_ms":issued,"operation_id":"12345678-1234-4234-8234-123456789abc"});
    daemon
        .managed_chat
        .request(&root, request, Some((pane, root.clone())), client.id, true)
        .unwrap();
    assert!(daemon.close_pane(pane));
    daemon.remove_client(client.id);
    *daemon.last_activity.lock() = Instant::now() - Duration::from_secs(2);
    assert!(!daemon.idle_exit_due());
    assert!(daemon.managed_chat_for_upgrade().is_none());
    let original = cfg.clone();
    cfg.agents.managed_roots.clear();
    daemon.apply_config(cfg);
    // A revocation interrupts the worker. Restoring the same root policy
    // must expose the terminal state even after the idle deadline.
    daemon.apply_config(original);
    let start = Instant::now();
    loop {
        let reply = daemon.managed_chat.request(
            &root, serde_json::json!({"op":"list"}), None, client.id, true,
        ).unwrap();
        let index: serde_json::Value = serde_json::from_str(&reply).unwrap();
        if index["threads"][0]["status"] == "interrupted" {
            break;
        }
        assert!(start.elapsed() < Duration::from_secs(2));
        std::thread::sleep(Duration::from_millis(10));
    }
    *daemon.last_activity.lock() = Instant::now() - Duration::from_secs(2);
    assert!(!daemon.idle_exit_due());
    assert!(daemon.managed_chat_for_upgrade().is_none());
    daemon.notify_shutdown();
    std::fs::remove_dir_all(root).unwrap();
}
