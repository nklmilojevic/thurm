use super::*;
use crate::managed::{ManagedChat, Policy};
use thurm_config::AgentsConfig;

fn fixture() -> (Actor, Receiver<Message>, String, mpsc::Receiver<Value>) {
    let (tx, rx) = bounded(4);
    let mut actor = Actor {
        roots: vec![PathBuf::from("/")],
        journal: Journal::default(),
        storage: Storage::memory(),
        live: HashMap::new(),
        views: HashMap::new(),
        tx,
    };
    let request = Request {
        req: json!({"op":"start","provider":"fake","pane":1,"text":"ask"}),
        pane: Some((1, std::env::temp_dir())),
        local: true,
        client: 1,
        reply: bounded(1).0,
    };
    let id = actor.begin(&request, "start").unwrap().id;
    let (control, commands) = mpsc::channel();
    actor.live.insert(
        id.clone(),
        Live {
            worker: None,
            control,
            started: Instant::now(),
            sent: 0,
            cancelled: false,
            pending: None,
        },
    );
    (actor, rx, id, commands)
}

#[test]
fn shutdown_drains_queued_reply_before_recovery() {
    let (mut actor, rx, id, _commands) = fixture();
    let dir = tests::Project::new();
    let ring = crate::sealfile::InMemoryKeyring::new();
    actor.storage = Storage::with_keyring(&dir.0, &ring).unwrap();
    actor.storage.load().unwrap();
    actor
        .tx
        .send(Message::Output(
            id.clone(),
            json!({"kind":"assistant","text":"last reply"}),
        ))
        .unwrap();
    actor.tx.send(Message::Done(id.clone(), Ok(()))).unwrap();
    let (lifecycle, control) = bounded(1);
    lifecycle.send(Message::Shutdown).unwrap();
    actor.serve(&rx, control, &AtomicBool::new(false), &Policy::default());
    drop(actor);
    let storage = Storage::with_keyring(&dir.0, &ring).unwrap();
    let mut journal = Journal::open(storage.load().unwrap(), &[]).unwrap();
    assert!(!journal.recover());
    let chat = &journal.chats[&id];
    assert_eq!(chat.status, "completed");
    assert!(
        chat.events
            .iter()
            .any(|event| event["text"] == "last reply")
    );
}

#[test]
fn shutdown_waits_for_reap_and_drains_blocked_sender() {
    let (mut actor, rx, id, commands) = fixture();
    let mut cmd = std::process::Command::new("/bin/sleep");
    cmd.arg("60");
    let mut child = crate::pty::spawn_locked(&mut cmd).unwrap();
    let (reaped, done) = bounded(1);
    let tx = actor.tx.clone();
    let key = id.clone();
    let worker = thread::Builder::new()
        .spawn(move || {
            assert!(commands.recv().is_err());
            for _ in 0..10 {
                tx.send(Message::Output(
                    key.clone(),
                    json!({"kind":"delta","text":"late"}),
                ))
                .unwrap();
            }
            assert!(child.try_wait().unwrap().is_none());
            child.kill().unwrap();
            child.wait().unwrap();
            reaped.send(()).unwrap();
            tx.send(Message::Done(key, Err("stopped".into()))).unwrap();
        })
        .unwrap();
    actor.live.get_mut(&id).unwrap().worker = Some(worker);
    let (lifecycle, control) = bounded(1);
    let tx = actor.tx.clone();
    let handle = thread::Builder::new()
        .spawn(move || actor.run(rx, control, &AtomicBool::new(true), &Policy::default()))
        .unwrap();
    let engine = Engine {
        tx,
        lifecycle,
        owners: Default::default(),
        active: Arc::default(),
        actor: parking_lot::Mutex::new(Some(handle)),
    };
    engine.shutdown();
    assert_eq!(done.try_recv(), Ok(()));
}

#[test]
fn revoked_setup_cannot_pass_readiness_even_after_restore() {
    check_revoked_setup(false);
    check_revoked_setup(true);
}

fn check_revoked_setup(full_access: bool) {
    let (mut actor, rx, id, commands) = fixture();
    let config = AgentsConfig {
        managed_roots: actor.roots.clone(),
        managed_codex_full_access: full_access,
        ..Default::default()
    };
    let chat = ManagedChat::new(&config);
    if full_access {
        let session = &mut actor.journal.chats.get_mut(&id).unwrap().session;
        session.provider = "codex".into();
        session.codex_full_access = true;
        actor.journal.admission = Some(queue::Admission {
            policy: chat.policy.clone(),
            marker: PathBuf::new(),
        });
        chat.apply_config(&AgentsConfig {
            managed_roots: actor.roots.clone(),
            ..Default::default()
        });
    } else {
        chat.apply_config(&AgentsConfig::default());
    }
    chat.apply_config(&config);
    let (ack, result) = bounded(1);
    actor.tx.send(Message::Ready(id.clone(), ack)).unwrap();
    actor
        .tx
        .send(Message::Done(id.clone(), Err("cancelled".into())))
        .unwrap();
    let (lifecycle, control) = bounded(1);
    let policy = chat.policy.clone();
    let handle = thread::Builder::new()
        .spawn(move || {
            actor.serve(&rx, control, &AtomicBool::new(true), &policy);
            actor.journal.chats[&id].status.clone()
        })
        .unwrap();
    assert!(!result.recv_timeout(Duration::from_secs(2)).unwrap());
    assert_eq!(
        commands.recv_timeout(Duration::from_secs(2)),
        Err(mpsc::RecvTimeoutError::Disconnected)
    );
    lifecycle.send(Message::Shutdown).unwrap();
    assert_eq!(handle.join().unwrap(), "interrupted");
}

fn service() -> (ManagedChat, PathBuf) {
    let root = std::env::temp_dir().canonicalize().unwrap();
    let config = AgentsConfig {
        managed_roots: vec![root.clone()],
        ..Default::default()
    };
    (ManagedChat::new(&config), root)
}

#[test]
fn retry_initialization_but_never_after_shutdown() {
    let (chat, root) = service();
    assert!(chat.engine(|| Err("keyring locked".into())).is_err());
    assert!(chat.engine.get().is_none());
    let list = || chat.request(&root, json!({"op":"list"}), None, 1, true);
    let guard = chat.for_upgrade().unwrap();
    assert!(list().is_err());
    drop(guard);
    list().unwrap();
    assert!(chat.for_upgrade().is_some());
    chat.shutdown();
    assert!(list().is_err());
    let (fresh, _) = service();
    fresh.shutdown();
    assert!(
        fresh
            .engine(|| panic!("initialized after shutdown"))
            .is_err()
    );
}

#[test]
fn detached_turn_keeps_daemon_active_until_revoked_and_history_defers_upgrade() {
    let (chat, root) = service();
    let req = json!({"op":"start","pane":42,"provider":"fake","text":"ask",
        "issued_at_ms":now(),"operation_id":"12345678-1234-4234-8234-123456789abc"});
    let reply = chat
        .request(&root, req, Some((42, root.clone())), 1, true)
        .unwrap();
    let id = serde_json::from_str::<Value>(&reply).unwrap()["thread"]["id"].clone();
    let engine = chat.engine.get().unwrap();
    let wait = |status: &str| {
        let start = Instant::now();
        loop {
            let page = engine
                .request(json!({"op":"page","thread_id":id}), None, 2, true)
                .unwrap();
            if page["thread"]["status"] == status {
                break;
            }
            assert!(start.elapsed() < Duration::from_secs(2), "{page}");
            thread::sleep(Duration::from_millis(5));
        }
    };
    wait("waiting");
    chat.disconnect(1);
    assert!(chat.active());
    assert!(chat.for_upgrade().is_none());
    chat.apply_config(&AgentsConfig::default());
    chat.apply_config(&AgentsConfig {
        managed_roots: vec![root],
        ..Default::default()
    });
    wait("interrupted");
    assert!(chat.for_upgrade().is_none());
    assert!(chat.active());
}

#[test]
fn reordered_and_duplicated_roots_keep_live_admission() {
    let mut config = AgentsConfig {
        managed_roots: vec!["/b".into(), "/a".into(), "/b".into()],
        ..Default::default()
    };
    let chat = ManagedChat::new(&config);
    config.managed_roots = vec!["/a".into(), "/b".into()];
    chat.apply_config(&config);
    assert!(chat.enabled(&config, true));
    assert!(!chat.policy.blocked.load(Ordering::Acquire));
    assert!(chat.policy.retained.lock().is_none());
    config.managed_roots.pop();
    chat.apply_config(&config);
    assert!(!chat.enabled(&config, true));
    assert!(chat.policy.blocked.load(Ordering::Acquire));
}

#[test]
fn queued_remote_request_rechecks_current_policy() {
    let (mut actor, rx, _, _commands) = fixture();
    let mut config = AgentsConfig {
        managed_roots: actor.roots.clone(),
        managed_remote: true,
        ..Default::default()
    };
    let chat = ManagedChat::new(&config);
    assert!(chat.policy.remote.load(Ordering::Acquire));
    let queue = |local| {
        let (reply, result) = bounded(1);
        actor
            .tx
            .send(Message::Request(
                Request {
                    req: json!({"op":"list"}),
                    pane: None,
                    client: 1,
                    local,
                    reply,
                },
                Weak::new(),
            ))
            .unwrap();
        result
    };
    let remote = queue(false);
    let local = queue(true);
    config.managed_remote = false;
    chat.apply_config(&config);
    let (lifecycle, control) = bounded(1);
    let policy = chat.policy.clone();
    let worker = thread::Builder::new()
        .spawn(move || actor.serve(&rx, control, &AtomicBool::new(false), &policy))
        .unwrap();
    assert_eq!(
        remote
            .recv_timeout(Duration::from_secs(2))
            .unwrap()
            .unwrap_err(),
        "managed chat policy changed"
    );
    local.recv_timeout(Duration::from_secs(2)).unwrap().unwrap();
    drop(lifecycle);
    worker.join().unwrap();
    let disabled = ManagedChat::new(&config);
    config.managed_remote = true;
    disabled.apply_config(&config);
    assert!(!disabled.policy.remote.load(Ordering::Acquire));
}

#[test]
fn idle_receipts_expire_for_upgrade_and_idle_exit_without_a_mutation() {
    let (mut actor, rx, _, _commands) = fixture();
    actor.journal.chats.clear();
    actor.live.clear();
    let issued = now() - WINDOW + 1000;
    actor.journal.receipts.insert(
        "old".into(),
        Receipt {
            digest: [0; 32],
            issued,
            scope: String::new(),
            reply: Ok(json!({})),
            preview: None,
        },
    );
    let (lifecycle, control) = bounded(1);
    let active = Arc::new(AtomicBool::new(false));
    let busy = active.clone();
    let tx = actor.tx.clone();
    let handle = thread::Builder::new()
        .spawn(move || actor.run(rx, control, &busy, &Policy::default()))
        .unwrap();
    let engine = Engine {
        tx,
        lifecycle,
        owners: Default::default(),
        active,
        actor: parking_lot::Mutex::new(Some(handle)),
    };
    assert!(!engine.can_upgrade());
    assert!(engine.active());
    let start = Instant::now();
    while engine.active() {
        assert!(start.elapsed() < Duration::from_secs(3));
        thread::sleep(Duration::from_millis(10));
    }
    assert!(engine.can_upgrade());
}
