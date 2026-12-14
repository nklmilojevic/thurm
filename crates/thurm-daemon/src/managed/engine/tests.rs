use super::*;
thread_local! {
    pub(super) static FAIL_SPAWN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}
pub(super) mod drivers {
    use super::*;
    pub(super) static DELIVERIES: std::sync::atomic::AtomicUsize =
        std::sync::atomic::AtomicUsize::new(0);

    pub fn providers_with_full_access() -> Vec<Value> {
        providers()
    }

    pub fn providers() -> Vec<Value> {
        vec![
            json!({"id":"fake","available":true,"models":[],"capabilities":["approval","questions","interrupt_turn","steer","handoff","resume_session","images","scoped_delegate"]}),
            json!({"id":"codex","available":true,"models":[],"capabilities":["questions","approval","resume_session"]}),
            json!({"id":"acp","available":true,"models":[],"capabilities":["resume_session"]}),
            json!({"id":"claude","available":true,"models":[],"capabilities":["effort"]}),
        ]
    }
    pub fn run_in_roots(
        input: Value,
        controls: mpsc::Receiver<Value>,
        mut emit: impl FnMut(Value) + Send,
        _roots: &[PathBuf],
    ) -> Result<(), String> {
        if input["text"] != "ephemeral" {
            emit(json!({"kind":"native_id","text":"private-native-id"}));
        }
        if input["text"] == "resume" && input["native_id"] != "private-native-id" {
            return Err("missing resume".into());
        }
        if input["text"].as_str().unwrap().ends_with("fail handoff") {
            return Err("launch failed".into());
        }
        match input["text"].as_str().unwrap() {
            "restart fixture" => {
                assert_eq!(input["persistent"], true);
                DELIVERIES.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
            "long reply" => {
                emit(json!({"kind":"delta","text":"x".repeat(HISTORY + 1)}));
            }
            "partial reply" => {
                emit(json!({"kind":"delta","text":"partial"}));
                return Err("provider failed".into());
            }
            "stream" => {
                for (kind, text) in [
                    ("delta", "one"),
                    ("delta", "!"),
                    ("tool", "excluded"),
                    ("delta", "two"),
                ] {
                    emit(json!({"kind":kind,"text":text,"data":{"item_id":"a"}}));
                }
            }
            _ => {}
        }
        if matches!(
            input["text"].as_str(),
            Some("ask" | "restart fixture" | "ephemeral")
        ) {
            emit(
                json!({"kind":"approval","text":"approve?","data":{"decision_id":"d","choices":["yes","no"]}}),
            );
            let msg = controls
                .recv_timeout(Duration::from_secs(5))
                .map_err(|_| "no response")?;
            if msg["op"] != "respond" || msg["decision_id"] != "d" {
                return Err("stopped".into());
            }
        }
        emit(json!({"kind":"assistant","text":"done"}));
        Ok(())
    }
}

fn mutation(mut req: Value) -> Value {
    let key = id().unwrap();
    req["issued_at_ms"] = json!(now());
    req["operation_id"] = json!(format!(
        "{}-{}-{}-{}-{}",
        &key[..8],
        &key[8..12],
        &key[12..16],
        &key[16..20],
        &key[20..]
    ));
    req
}

pub(super) struct Project(pub(super) PathBuf);
impl Project {
    pub(super) fn new() -> Self {
        use std::os::unix::fs::DirBuilderExt;
        let root = std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(format!("chat-{}", id().unwrap()));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&root)
            .unwrap();
        Self(root)
    }
    fn start(&self, engine: &Engine, text: &str) -> Value {
        let req = mutation(json!({"op":"start","pane":1,"provider":"fake","text":text}));
        engine
            .request(req, Some((1, self.0.clone())), 1, true)
            .unwrap()["thread"]["id"]
            .clone()
    }
    fn git(&self, args: &[&str]) {
        let mut command = std::process::Command::new(thurm_config::resolved_git());
        command
            .current_dir(&self.0)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .args([
                "-c",
                "user.email=test@example.com",
                "-c",
                "user.name=Test",
                "-c",
                "core.hooksPath=/dev/null",
            ])
            .args(args);
        assert!(
            crate::pty::spawn_locked(&mut command)
                .unwrap()
                .wait()
                .unwrap()
                .success()
        );
    }
}
impl Drop for Project {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn wait(engine: &Engine, id: &Value, status: &str) -> Value {
    let start = Instant::now();
    loop {
        let page = engine
            .request(json!({"op":"page","thread_id":id}), None, 1, true)
            .unwrap();
        if page["thread"]["status"] == status {
            return page;
        }
        assert!(start.elapsed() < Duration::from_secs(3), "{page}");
        thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn retries_and_simultaneous_answers() {
    let dir = Project::new();
    let e = Engine::new(Storage::memory());
    let req = mutation(json!({"op":"start","pane":1,"provider":"fake","text":"ask"}));
    let result = e
        .request(req.clone(), Some((1, dir.0.clone())), 1, true)
        .unwrap();
    assert_eq!(e.request(req.clone(), None, 2, true).unwrap(), result);
    assert!(e.request(req.clone(), None, 1, false).is_err());
    let mut changed = req;
    changed["text"] = json!("changed");
    assert!(e.request(changed, None, 1, true).is_err());
    let id = &result["thread"]["id"];
    let page = wait(&e, id, "waiting");
    assert!(!page.to_string().contains("private-native-id"));
    let turn = &page["events"][2]["turn_id"];
    let answer = |client, choice: &str| {
        e.request(
            mutation(json!({"op":"respond","thread_id":id,"turn_id":turn,
        "decision_id":page["events"][2]["data"]["decision_id"],"answer":choice})),
            None,
            client,
            true,
        )
    };
    assert!(answer(1, "invalid").is_err());
    thread::scope(|scope| {
        let first = scope.spawn(|| answer(1, "yes"));
        let second = scope.spawn(|| answer(2, "no"));
        assert_ne!(
            first.join().unwrap().is_ok(),
            second.join().unwrap().is_ok()
        );
    });
    wait(&e, id, "completed");
    e.request(
        mutation(json!({"op":"submit","thread_id":id,"text":"resume"})),
        None,
        1,
        true,
    )
    .unwrap();
    let page = wait(&e, id, "completed");
    assert_eq!(
        page["events"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|v| v["kind"] == "user")
            .count(),
        2
    );
}

#[test]
fn clock_rollback_and_pruned_duplicate() {
    let mut journal = Journal::default();
    let req = mutation(json!({"op":"delete"}));
    let time = now();
    let Attempt::New {
        key,
        issued,
        digest,
    } = journal.replay(&req, true, time).unwrap()
    else {
        panic!()
    };
    journal.receipts.insert(
        key,
        Receipt {
            digest,
            issued,
            scope: "thread".into(),
            reply: Ok(json!({})),
            preview: None,
        },
    );
    let mut next = mutation(json!({"op":"submit"}));
    next["issued_at_ms"] = json!(time + WINDOW);
    journal.replay(&next, true, time + WINDOW).unwrap();
    assert!(journal.receipts.is_empty());
    let mut journal: Journal =
        serde_json::from_slice(&serde_json::to_vec(&journal).unwrap()).unwrap();
    assert!(journal.replay(&req, true, time + WINDOW).is_err());
    assert!(journal.replay(&req, true, time).is_err());
    let mut fresh = mutation(json!({"op":"submit"}));
    fresh["issued_at_ms"] = json!(time + WINDOW - 2000);
    assert!(journal.replay(&fresh, true, time + WINDOW - 2000).is_err());
    assert!(matches!(
        journal.replay(&fresh, true, time + WINDOW),
        Ok(Attempt::New { .. })
    ));
}

fn preview(e: &Engine, id: &Value, mode: &str, text: &str, isolation: &str, local: bool) -> Reply {
    let page = e.request(json!({"op":"page","thread_id":id}), None, 1, local)?;
    e.request(
        mutation(
            json!({"op":"preview","thread_id":id,"provider":"fake","mode":mode,
        "text":text,"isolation":isolation,"seq":page["thread"]["seq"]}),
        ),
        None,
        1,
        local,
    )
}

fn commit(e: &Engine, preview: &Value) -> Reply {
    e.request(
        mutation(json!({"op":"commit","preview_id":preview["preview_id"]})),
        None,
        1,
        true,
    )
}

#[test]
fn sibling_cancellation_and_stale_preview() {
    let dir = Project::new();
    let e = Engine::new(Storage::memory());
    let parent = dir.start(&e, "sensitive context");
    wait(&e, &parent, "completed");
    let start = || {
        let p = preview(&e, &parent, "delegate", "ask", "shared", true).unwrap();
        assert_eq!(p["content"], "ask");
        let other = mutation(json!({"op":"commit","preview_id":p["preview_id"],"_caller":"other"}));
        assert!(e.request(other, None, 2, true).is_err());
        let child = commit(&e, &p).unwrap()["thread"].clone();
        assert!(commit(&e, &p).is_err());
        wait(&e, &child["id"], "waiting");
        child
    };
    let a = start();
    let b = start();
    assert_eq!(
        e.request(json!({"op":"tasks","thread_id":parent}), None, 1, true)
            .unwrap()["tasks"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    e.disconnect(1);
    e.request(
        mutation(json!({"op":"cancel","task_id":a["task_id"],"turn_id":a["turn_id"]})),
        None,
        2,
        true,
    )
    .unwrap();
    wait(&e, &a["id"], "interrupted");
    wait(&e, &b["id"], "waiting");
    let result = e
        .request(json!({"op":"result","task_id":a["task_id"]}), None, 2, true)
        .unwrap();
    assert_eq!(result["status"], "interrupted");
}

#[test]
fn worktree_requires_local_trusted_project_and_safe_config() {
    let dir = Project::new();
    dir.git(&["init", "-q"]);
    std::fs::write(dir.0.join("tracked"), "base").unwrap();
    dir.git(&["add", "tracked"]);
    dir.git(&["commit", "-q", "-m", "base"]);
    std::fs::write(dir.0.join("tracked"), "edited").unwrap();
    std::fs::write(dir.0.join("untracked"), "private").unwrap();
    let e = Engine::new_with_roots(Storage::memory(), vec![dir.0.clone()]);
    let id = dir.start(&e, "hello");
    wait(&e, &id, "completed");
    assert!(preview(&e, &id, "delegate", "task", "worktree", false).is_err());
    let admin = dir.0.join(".git/worktrees");
    let outside = Project::new();
    std::os::unix::fs::symlink(&outside.0, &admin).unwrap();
    assert!(preview(&e, &id, "delegate", "task", "worktree", true).is_err());
    std::fs::remove_file(admin).unwrap();
    let p = preview(&e, &id, "delegate", "task", "worktree", true).unwrap();
    assert!(!std::path::Path::new(p["cwd"].as_str().unwrap()).exists());
    let child = commit(&e, &p).unwrap();
    wait(&e, &child["thread"]["id"], "completed");
    let path = PathBuf::from(p["cwd"].as_str().unwrap());
    assert!(path.starts_with(&dir.0) && path.join(".git").is_file());
    assert_eq!(std::fs::read(path.join("tracked")).unwrap(), b"base");
    assert!(!path.join("untracked").try_exists().unwrap());
    assert_eq!(std::fs::read(dir.0.join("tracked")).unwrap(), b"edited");
    assert_eq!(std::fs::read(dir.0.join("untracked")).unwrap(), b"private");
    dir.git(&["config", "filter.bad.clean", "false"]);
    assert!(preview(&e, &id, "delegate", "task", "worktree", true).is_err());
}

#[test]
fn changed_project_rejected_before_resume() {
    let root = Project::new();
    let dir = Project::new();
    let inside = root.0.join("inside");
    std::fs::create_dir(&inside).unwrap();
    let e = Engine::new_with_roots(Storage::memory(), vec![root.0.clone()]);
    let start = |cwd| {
        e.request(
            mutation(json!({"op":"start","provider":"fake","pane":1,"text":"one"})),
            Some((1, cwd)),
            1,
            true,
        )
    };
    assert!(start(dir.0.clone()).is_err());
    let chat = start(inside.clone()).unwrap();
    let id = &chat["thread"]["id"];
    wait(&e, id, "completed");
    std::fs::remove_dir(&inside).unwrap();
    std::os::unix::fs::symlink(&dir.0, &inside).unwrap();
    assert!(
        e.request(
            mutation(json!({"op":"submit","thread_id":id,"text":"resume"})),
            None,
            1,
            true
        )
        .is_err()
    );
}

#[test]
fn recovery_never_resends_and_paging_resets() {
    let dir = Project::new();
    let req = mutation(json!({"op":"start","provider":"fake","pane":1,"text":"ask"}));
    let request = Request {
        req: req.clone(),
        pane: Some((1, dir.0.clone())),
        local: true,
        client: 1,
        reply: bounded(1).0,
    };
    let mut actor = test_actor(&dir);
    let first = actor.request(&request).unwrap().unwrap();
    let key = first["thread"]["id"].as_str().unwrap();
    let chat = actor.journal.chats.get_mut(key).unwrap();
    chat.status("waiting");
    let snapshot = serde_json::to_vec(&actor.journal).unwrap();
    drop(actor);
    let mut restored: Journal = serde_json::from_slice(&snapshot).unwrap();
    restored.recover();
    let Attempt::Replay(Ok(replay)) = restored.replay(&req, true, now()).unwrap() else {
        panic!()
    };
    assert_eq!(first, replay);
    let chat = restored.chats.get_mut(key).unwrap();
    assert_eq!(chat.status, "interrupted");
    let seq = chat.seq;
    restored.recover();
    let chat = restored.chats.get_mut(key).unwrap();
    assert_eq!(seq, chat.seq);
    for _ in 0..128 {
        chat.event("delta", &"ü".repeat(800), Value::Null);
    }
    assert!(chat.bytes <= HISTORY);
    let first = chat.page(&json!({"after":1,"limit":1})).unwrap();
    assert_eq!(first["reset"], true);
    assert_eq!(first["more"], true);
    let seq = first["events"][0]["seq"].as_u64().unwrap();
    let next = chat.page(&json!({"after":seq,"limit":1})).unwrap();
    assert_eq!(next["reset"], false);
    assert_eq!(next["events"][0]["seq"], seq + 1);
    assert!(chat.page(&json!({"limit":101})).is_err());
}

#[test]
fn views_release_independently_and_delete_tombstones_retries() {
    let dir = Project::new();
    let mut e = Engine::new(Storage::memory());
    let req = mutation(json!({"op":"start","provider":"fake","pane":1,"text":"view"}));
    let reply = e
        .request(req.clone(), Some((1, dir.0.clone())), 1, true)
        .unwrap();
    let id = &reply["thread"]["id"];
    wait(&e, id, "completed");
    let page = |e: &Engine, n, client| {
        e.request(
            json!({"op":"page","thread_id":id,
        "subscription_id":format!("00000000-0000-4000-8000-{n:012x}")}),
            None,
            client,
            true,
        )
    };
    for n in 0..MAX_VIEWS {
        page(&e, n, 1).unwrap();
    }
    assert!(page(&e, MAX_VIEWS, 2).is_err());
    for _ in 0..2 {
        e.request(
            json!({"op":"unsubscribe","subscription_id":"00000000-0000-4000-8000-000000000000"}),
            None,
            1,
            true,
        )
        .unwrap();
    }
    page(&e, 0, 2).unwrap();
    assert!(page(&e, 1, 2).is_err());
    // Keep the actor running while its lifecycle sender has no spare capacity.
    let (full, _control) = bounded(1);
    full.send(Message::Shutdown).unwrap();
    let lifecycle = std::mem::replace(&mut e.lifecycle, full);
    for client in 3..300 {
        e.disconnect(client);
    }
    e.disconnect(1);
    e.lifecycle = lifecycle;
    page(&e, 1, 2).unwrap();
    e.request(
        mutation(json!({"op":"delete","thread_id":id})),
        None,
        1,
        true,
    )
    .unwrap();
    assert!(e.request(req, Some((1, dir.0.clone())), 1, true).is_err());
    assert_eq!(
        e.request(json!({"op":"list"}), None, 1, true).unwrap()["threads"],
        json!([])
    );
}

#[test]
fn fork_excludes_later_history_and_failed_continue_restores_source() {
    let dir = Project::new();
    let e = Engine::new(Storage::memory());
    let id = dir.start(&e, "early");
    let page = wait(&e, &id, "completed");
    let original = page["events"][0]["session_id"].clone();
    e.request(
        mutation(json!({"op":"submit","thread_id":id,"text":"later"})),
        None,
        1,
        true,
    )
    .unwrap();
    wait(&e, &id, "completed");
    let fork = e
        .request(
            mutation(
                json!({"op":"preview","mode":"fork","thread_id":id,"provider":"fake",
        "seq":1,"isolation":"shared","text":"go"}),
            ),
            None,
            1,
            true,
        )
        .unwrap();
    assert!(fork["content"].as_str().unwrap().contains("early"));
    assert!(!fork["content"].as_str().unwrap().contains("later"));
    let p = preview(&e, &id, "continue", "fail handoff", "shared", true).unwrap();
    assert_eq!(commit(&e, &p).unwrap()["thread"]["id"], id);
    wait(&e, &id, "failed");
    assert!(commit(&e, &fork).is_err());
    e.request(
        mutation(json!({"op":"submit","thread_id":id,"text":"resume"})),
        None,
        1,
        true,
    )
    .unwrap();
    let page = wait(&e, &id, "completed");
    assert_eq!(
        page["events"].as_array().unwrap().last().unwrap()["session_id"],
        original
    );
}

#[test]
fn bounded_runs_and_media_validation() {
    let dir = Project::new();
    let e = Engine::new(Storage::memory());
    let start = |text: &str, options: Value| {
        e.request(
            mutation(
                json!({"op":"start","provider":"fake","pane":1,"text":text,"options":options}),
            ),
            Some((1, dir.0.clone())),
            1,
            true,
        )
    };
    let png = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";
    let image = start("test", json!({"images":[png]})).unwrap();
    wait(&e, &image["thread"]["id"], "completed");
    assert_eq!(
        start(
            "test",
            json!({"images":["data:image/png;base64,aW52YWxpZA=="]})
        )
        .unwrap_err(),
        "invalid image format"
    );
    assert!(start("test", json!({"plan":true})).is_err());
    assert!(start(&"a".repeat(MAX_PROMPT + 1), json!({})).is_err());
    let id = start(&"a".repeat(MAX_PROMPT), json!({})).unwrap()["thread"]["id"].clone();
    wait(&e, &id, "completed");
    let mut ids = Vec::new();
    for _ in 0..MAX_RUNS {
        let id = dir.start(&e, "ask");
        ids.push(wait(&e, &id, "waiting")["thread"].clone());
    }
    assert!(start("too many", json!({})).is_err());
    e.request(
        mutation(json!({"op":"interrupt","thread_id":ids[0]["id"],"turn_id":ids[0]["turn_id"]})),
        None,
        1,
        true,
    )
    .unwrap();
    wait(&e, &ids[0]["id"], "interrupted");
    wait(&e, &dir.start(&e, "new"), "completed");
    e.shutdown();
    assert!(e.request(json!({"op":"list"}), None, 1, true).is_err());
}

#[test]
fn review_filters_sensitive_messages_and_keeps_instruction() {
    let dir = Project::new();
    let e = Engine::new(Storage::memory());
    let id = dir.start(&e, "Authorization: Bearer abc");
    wait(&e, &id, "completed");
    let instruction = "🪶".repeat(MAX_PROMPT / 4);
    let p = preview(&e, &id, "review", &instruction, "shared", true).unwrap();
    let content = p["content"].as_str().unwrap();
    assert!(content.ends_with(&instruction));
    assert!(!content.contains("abc"));
    assert!(content.len() <= 48 * 1024);
    let child = commit(&e, &p).unwrap();
    assert_eq!(child["thread"]["parent_id"], id);
    let page = wait(&e, &child["thread"]["id"], "completed");
    assert_eq!(page["events"][0]["text"], content);
}

#[test]
fn journal_is_bound_to_the_original_trusted_roots() {
    let roots = [PathBuf::from("/project"), PathBuf::from("/other")];
    let mut saved = json!(Journal::open(None, &roots).unwrap());
    saved["trusted_roots"] = json!(["/project", "/other", "/project"]);
    let bytes = serde_json::to_vec(&saved).unwrap();
    assert!(Journal::open(Some(bytes.clone()), &roots).is_ok());
    assert!(Journal::open(Some(bytes.clone()), &[roots[1].clone(), roots[0].clone()]).is_ok());
    assert!(Journal::open(Some(bytes.clone()), &roots[..1]).is_err());
    assert!(
        Journal::open(
            Some(bytes),
            &[roots[0].clone(), roots[1].clone(), "/extra".into()]
        )
        .is_err()
    );
}

#[test]
fn restart_replays_start_after_pane_closed_without_redelivery() {
    use std::sync::atomic::Ordering;
    let dir = Project::new();
    let ring = crate::sealfile::InMemoryKeyring::new();
    let open = || Storage::with_keyring(&dir.0, &ring);
    let req = mutation(json!({"op":"start","provider":"fake","pane":1,"text":"restart fixture"}));
    let engine = Engine::new(open().unwrap());
    let first = engine
        .request(req.clone(), Some((1, dir.0.clone())), 1, true)
        .unwrap();
    let id = &first["thread"]["id"];
    wait(&engine, id, "waiting");
    assert_eq!(drivers::DELIVERIES.load(Ordering::SeqCst), 1);
    assert_eq!(engine.request(req.clone(), None, 2, true).unwrap(), first);

    // Restore the in-flight snapshot instead of the graceful shutdown record.
    let path = dir.0.join("managed-chat/state.seal");
    let snapshot = std::fs::read(&path).unwrap();
    drop(engine);
    let start = Instant::now();
    let storage = loop {
        match open() {
            Ok(storage) => break storage,
            Err(err)
                if err.kind() == std::io::ErrorKind::WouldBlock
                    && start.elapsed() < Duration::from_secs(2) =>
            {
                thread::yield_now()
            }
            Err(err) => panic!("{err}"),
        }
    };
    std::fs::write(path, snapshot).unwrap();
    let restored = Engine::new(storage);
    let page = wait(&restored, id, "interrupted");
    assert_eq!(restored.request(req, None, 2, true).unwrap(), first);
    assert_eq!(wait(&restored, id, "interrupted"), page);
    assert_eq!(
        restored
            .request(json!({"op":"list"}), None, 2, true)
            .unwrap()["threads"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(drivers::DELIVERIES.load(Ordering::SeqCst), 1);
}

#[test]
fn task_results_preserve_partial_output_and_report_eviction() {
    let dir = Project::new();
    let e = Engine::new(Storage::memory());
    let parent = dir.start(&e, "parent");
    wait(&e, &parent, "completed");
    let delegate = |text, status| {
        let p = preview(&e, &parent, "delegate", text, "shared", true).unwrap();
        let task = commit(&e, &p).unwrap()["thread"].clone();
        wait(&e, &task["id"], status);
        task
    };
    let result = |task: &Value| {
        e.request(
            json!({"op":"result","task_id":task["task_id"]}),
            None,
            1,
            true,
        )
        .unwrap()
    };
    let long = delegate("long reply", "completed");
    let output = result(&long);
    assert_eq!(output["truncated"], true);
    let suffix = output["text"].as_str().unwrap();
    assert!(suffix.starts_with('x') && suffix.ends_with("done") && suffix.len() < HISTORY);
    e.request(
        mutation(json!({"op":"submit","thread_id":long["id"],"text":"resume"})),
        None,
        1,
        true,
    )
    .unwrap();
    wait(&e, &long["id"], "completed");
    assert_eq!(result(&long), output);
    let resumed = e
        .request(json!({"op":"page","thread_id":long["id"]}), None, 1, true)
        .unwrap();
    assert_ne!(resumed["thread"]["turn_id"], long["turn_id"]);
    let p = preview(&e, &long["id"], "continue", "again", "shared", true).unwrap();
    commit(&e, &p).unwrap();
    wait(&e, &long["id"], "completed");
    assert_eq!(result(&long), output);
    let tasks = e
        .request(json!({"op":"tasks","thread_id":parent}), None, 1, true)
        .unwrap();
    assert_eq!(tasks["tasks"][0]["turn_id"], long["turn_id"]);
    let failed = result(&delegate("partial reply", "failed"));
    assert_eq!(failed["text"], "partial");
    assert_eq!(failed["error"], "provider failed");
    assert_eq!(failed["truncated"], false);
}

#[test]
fn invalid_effort_never_creates_a_thread() {
    let dir = Project::new();
    let e = Engine::new(Storage::memory());
    let req = mutation(
        json!({"op":"start","pane":1,"provider":"claude","text":"hello","options":{"effort":"minimal"}}),
    );
    assert_eq!(
        e.request(req, Some((1, dir.0.clone())), 1, true)
            .unwrap_err(),
        "unsupported effort"
    );
    assert_eq!(
        e.request(json!({"op":"list"}), None, 1, true).unwrap()["threads"],
        json!([])
    );
}

#[test]
fn handoff_keeps_stream_boundaries_and_budgets_escaped_lines() {
    let dir = Project::new();
    let e = Engine::new(Storage::memory());
    let id = dir.start(&e, "stream");
    wait(&e, &id, "completed");
    let p = preview(&e, &id, "review", "review", "shared", true).unwrap();
    let content = p["content"].as_str().unwrap();
    assert!(!content.contains("excluded"));
    let messages: Vec<Value> = content
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect();
    assert_eq!(messages[1], json!({"role":"assistant","text":"one!"}));
    assert_eq!(messages[2], json!({"role":"assistant","text":"two"}));
    let id = dir.start(&e, &("history".to_owned() + &"\n".repeat(8000)));
    wait(&e, &id, "completed");
    let instruction = "\n".repeat(28000) + "go";
    let p = preview(&e, &id, "review", &instruction, "shared", true).unwrap();
    let content = p["content"].as_str().unwrap();
    assert!(content.ends_with(&instruction));
    assert!(content.contains("done"));
    assert!(size(&p["content"]) <= HISTORY / 2);
    assert!(p["omissions"].to_string().contains("exceeded"));
}

fn local_request(req: Value) -> Request {
    Request {
        req: mutation(req),
        pane: None,
        client: 1,
        local: true,
        reply: bounded(1).0,
    }
}

fn test_actor(dir: &Project) -> Actor {
    Actor {
        journal: Journal::default(),
        roots: vec![dir.0.clone()],
        storage: Storage::memory(),
        live: HashMap::new(),
        views: HashMap::new(),
        tx: bounded(1).0,
    }
}

fn live_task(actor: &mut Actor) -> (Value, mpsc::Receiver<Value>) {
    let mut start = local_request(json!({"op":"start","provider":"fake","pane":1,"text":"task"}));
    start.pane = Some((1, actor.roots[0].clone()));
    let job = actor.begin(&start, "start").unwrap();
    assert_eq!(job.input["persistent"], false);
    let chat = actor.journal.chats.get_mut(&job.id).unwrap();
    chat.task_id = Some(id().unwrap());
    let summary = chat.summary();
    let key = job.id.clone();
    actor.launch(job);
    // Capture controls directly. The disconnected actor queue prevents a provider launch.
    let (control, rx) = mpsc::channel();
    actor.live.get_mut(&key).unwrap().control = control;
    (summary, rx)
}

#[test]
fn only_first_valid_stops_use_emergency_receipts() {
    let dir = Project::new();
    let mut actor = test_actor(&dir);
    let tasks: Vec<_> = (0..MAX_RUNS).map(|_| live_task(&mut actor)).collect();
    for n in 0..MAX_RECEIPTS {
        actor.journal.receipts.insert(
            n.to_string(),
            Receipt {
                digest: [0; 32],
                issued: now(),
                scope: String::new(),
                reply: Ok(json!({})),
                preview: None,
            },
        );
    }
    for _ in 0..MAX_RUNS {
        let bad =
            local_request(json!({"op":"interrupt","thread_id":"missing","turn_id":"unknown"}));
        assert!(actor.request(&bad).unwrap().is_err());
    }
    for (task, rx) in tasks {
        let stop = json!({"op":"cancel","task_id":task["task_id"],"turn_id":task["turn_id"]});
        let req = local_request(stop.clone());
        actor.request(&req).unwrap().unwrap();
        actor.request(&req).unwrap().unwrap();
        assert!(actor.request(&local_request(stop)).unwrap().is_err());
        assert_eq!(rx.try_recv().unwrap()["op"], "interrupt");
        assert!(rx.try_recv().is_err());
    }
}

#[test]
fn stale_controls_leave_the_next_turn_untouched() {
    let dir = Project::new();
    let mut actor = test_actor(&dir);
    let (first, rx) = live_task(&mut actor);
    let id = first["id"].as_str().unwrap();
    actor.output(id, json!({"kind":"native_id","text":"session"}));
    let live = actor.live.remove(id).unwrap();
    actor
        .journal
        .chats
        .get_mut(id)
        .unwrap()
        .event("assistant", "prior", Value::Null);
    actor.journal.chats.get_mut(id).unwrap().finish("completed");
    actor
        .begin(
            &local_request(json!({"op":"submit","thread_id":id,"text":"next"})),
            "submit",
        )
        .unwrap();
    actor.live.insert(id.into(), live);
    actor.output(id, json!({"kind":"assistant","text":"done"}));
    let resumed = actor.journal.chats[id].turn_result();
    assert_eq!(resumed["text"], "done");
    assert_eq!(resumed["truncated"], false);
    let next = actor.journal.chats[id].summary();
    assert_ne!(next["turn_id"], first["turn_id"]);
    for op in ["steer", "interrupt", "cancel"] {
        let mut req = json!({"op":op,"thread_id":id,"task_id":first["task_id"],"text":"late"});
        assert!(actor.request(&local_request(req.clone())).unwrap().is_err());
        req["turn_id"] = first["turn_id"].clone();
        assert_eq!(
            actor.request(&local_request(req)).unwrap().unwrap_err(),
            "stale turn"
        );
    }
    assert_eq!(actor.journal.chats[id].summary(), next);
    let cancel =
        local_request(json!({"op":"cancel","task_id":first["task_id"],"turn_id":next["turn_id"]}));
    assert!(actor.request(&cancel).unwrap().is_err());
    assert!(!actor.live[id].cancelled);
    assert!(rx.try_recv().is_err());
    actor
        .request(&local_request(
            json!({"op":"steer","thread_id":id,"turn_id":next["turn_id"],"text":"current"}),
        ))
        .unwrap()
        .unwrap();
    assert_eq!(rx.try_recv().unwrap()["text"], "current");
}

#[test]
fn last_decision_has_an_answer_slot_and_the_next_is_rejected() {
    let dir = Project::new();
    let mut actor = test_actor(&dir);
    let (task, rx) = live_task(&mut actor);
    let id = task["id"].as_str().unwrap();
    actor.live.get_mut(id).unwrap().sent = MAX_CONTROLS - 1;
    let decision =
        json!({"kind":"approval","text":"allow?","data":{"decision_id":"d","choices":["yes"]}});
    actor.output(id, decision.clone());
    let public = actor.journal.chats[id].events[2]["data"]["decision_id"].clone();
    let steer = local_request(
        json!({"op":"steer","thread_id":id,"turn_id":task["turn_id"],"text":"later"}),
    );
    assert!(actor.request(&steer).unwrap().is_err());
    let answer = local_request(
        json!({"op":"respond","thread_id":id,"turn_id":task["turn_id"],"decision_id":public,"answer":"yes"}),
    );
    actor.request(&answer).unwrap().unwrap();
    assert_eq!(rx.try_recv().unwrap()["op"], "respond");
    actor.output(id, decision);
    assert_eq!(rx.try_recv().unwrap()["op"], "interrupt");
    actor.done(id, Ok(()));
    let chat = &actor.journal.chats[id];
    assert_eq!(chat.status, "interrupted");
    assert_eq!(
        chat.events
            .iter()
            .filter(|e| e["kind"] == "approval")
            .count(),
        1
    );
    assert!(
        chat.events
            .iter()
            .any(|e| e["kind"] == "error" && e["text"].as_str().unwrap().contains("control limit"))
    );
}

#[test]
fn manual_submit_requires_the_expected_turn_even_after_failure_or_interruption() {
    let dir = Project::new();
    let e = Engine::new(Storage::memory());
    for (text, status) in [
        ("ask", "interrupted"),
        ("partial reply", "failed"),
        ("first", "completed"),
    ] {
        let id = dir.start(&e, text);
        if status == "interrupted" {
            let page = wait(&e, &id, "waiting");
            e.request(
                mutation(
                    json!({"op":"interrupt","thread_id":id,"turn_id":page["thread"]["turn_id"]}),
                ),
                None,
                1,
                true,
            )
            .unwrap();
        }
        let page = wait(&e, &id, status);
        let turn = &page["thread"]["turn_id"];
        let submit = |expected: &Value, queued: bool| {
            let mut req =
                json!({"op":"submit","thread_id":id,"expected_turn_id":expected,"text":"resume"});
            if queued {
                req["after_turn_id"] = turn.clone();
            }
            e.request(mutation(req), None, 2, true)
        };
        assert!(submit(&Value::Null, false).is_err());
        assert_eq!(submit(&json!("stale"), false).unwrap_err(), "stale turn");
        assert!(submit(&json!("stale"), true).is_err());
        if status != "completed" {
            assert!(submit(turn, true).is_err());
        }
        assert_eq!(wait(&e, &id, status), page);
        let next = submit(turn, false).unwrap();
        assert_ne!(next["thread"]["turn_id"], *turn);
        wait(&e, &id, "completed");
        assert_eq!(submit(turn, false).unwrap_err(), "stale turn");
    }
}

#[test]
fn queued_submit_requires_the_latest_completed_turn() {
    let dir = Project::new();
    let e = Engine::new(Storage::memory());
    let start = mutation(json!({"op":"start","provider":"fake","pane":1,"text":"first"}));
    let first = e.request(start, Some((1, dir.0.clone())), 1, true).unwrap()["thread"].clone();
    assert_eq!(first["resumable"], false);
    let id = &first["id"];
    let page = wait(&e, id, "completed");
    assert_eq!(page["thread"]["turn_id"], first["turn_id"]);
    assert_eq!(page["thread"]["resumable"], true);
    let submit = |after: &Value, text: &str| {
        e.request(
            mutation(json!({"op":"submit","thread_id":id,"after_turn_id":after,"text":text})),
            None,
            1,
            true,
        )
    };
    assert!(submit(&Value::Null, "invalid").is_err());
    let second = submit(&first["turn_id"], "resume").unwrap()["thread"].clone();
    assert_ne!(second["turn_id"], first["turn_id"]);
    wait(&e, id, "completed");
    assert!(submit(&first["turn_id"], "late").is_err());
    let third = submit(&second["turn_id"], "partial reply").unwrap()["thread"].clone();
    let failed = wait(&e, id, "failed");
    assert!(submit(&third["turn_id"], "after failure").is_err());
    assert_eq!(wait(&e, id, "failed"), failed);
    e.request(
        mutation(json!({"op":"submit","thread_id":id,"text":"resume"})),
        None,
        1,
        true,
    )
    .unwrap();
    wait(&e, id, "completed");
}

#[test]
fn scoped_delegation_retries_recover_the_same_detached_child() {
    let dir = Project::new();
    dir.git(&["init", "-q"]);
    dir.git(&["commit", "-q", "--allow-empty", "-m", "base"]);
    let e = Engine::new_with_roots(Storage::memory(), vec![dir.0.clone()]);
    let parent = dir.start(&e, "private context");
    wait(&e, &parent, "completed");
    let page = e
        .request(json!({"op":"page","thread_id":parent}), None, 1, true)
        .unwrap();
    let req = json!({"op":"delegate","thread_id":parent,"provider":"fake","pane":1,
        "text":"only this task","seq":page["thread"]["seq"]});
    assert!(e.request(mutation(req.clone()), None, 1, false).is_err());
    let mut wrong = req.clone();
    wrong["pane"] = json!(2);
    let mut wrong = mutation(wrong);
    let rejected = e.request(wrong.clone(), None, 1, true).unwrap_err();
    assert_eq!(
        rejected,
        "Delegation rejected: scoped delegation requires the local parent pane"
    );
    wrong["receipt_only"] = json!(true);
    assert_eq!(e.request(wrong, None, 2, true).unwrap_err(), rejected);
    let grant = mutation(req);
    let child = e.request(grant.clone(), None, 1, true).unwrap();
    assert_eq!(child["thread"]["isolation"], "worktree");
    assert_eq!(child, e.request(grant, None, 2, true).unwrap());
    let key = &child["thread"]["id"];
    wait(&e, key, "completed");
    let page = e
        .request(json!({"op":"page","thread_id":key}), None, 2, true)
        .unwrap();
    assert_eq!(page["events"][0]["text"], "only this task");
    let tasks = e
        .request(json!({"op":"tasks","thread_id":parent}), None, 2, true)
        .unwrap();
    assert_eq!(tasks["tasks"].as_array().unwrap().len(), 1);
}

#[test]
fn retry_only_recovers_an_existing_receipt_and_never_relaunches() {
    let dir = Project::new();
    let original = Engine::new(Storage::memory());
    let mut req = mutation(json!({"op":"start","pane":1,"provider":"fake","text":"once"}));
    let pane = Some((1, dir.0.clone()));
    let reply = original
        .request(req.clone(), pane.clone(), 1, true)
        .unwrap();
    req["receipt_only"] = json!(true);
    assert_eq!(original.request(req.clone(), None, 2, true).unwrap(), reply);
    original.shutdown();
    let fresh = Engine::new(Storage::memory());
    assert!(
        fresh
            .request(req, pane, 3, true)
            .unwrap_err()
            .contains("No receipt")
    );
    let threads = fresh.request(json!({"op":"list"}), None, 3, true).unwrap();
    assert_eq!(threads["threads"], json!([]));
}

#[test]
fn live_pause_preserves_history_receipts_and_stop() {
    let dir = Project::new();
    let config = thurm_config::AgentsConfig {
        managed_roots: vec![dir.0.clone()],
        ..Default::default()
    };
    let manager = super::super::ManagedChat::new(&config);
    let call = |req| manager.request(&dir.0, req, Some((1, dir.0.clone())), 1, true);
    let mut start = mutation(json!({"op":"start","pane":1,"provider":"fake","text":"ask"}));
    let original = call(start.clone()).unwrap();
    let thread = &serde_json::from_str::<Value>(&original).unwrap()["thread"];
    let id = &thread["id"];
    wait(manager.engine.get().unwrap(), id, "waiting");
    let marker = dir.0.join("managed-chat.paused");
    std::fs::create_dir(&marker).unwrap();
    for op in ["start", "submit", "commit", "delegate"] {
        let error = call(mutation(json!({"op":op}))).unwrap_err();
        assert!(error.contains("paused"));
        assert_eq!(error.starts_with("Delegation rejected: "), op == "delegate");
    }
    start["receipt_only"] = json!(true);
    assert_eq!(call(start).unwrap(), original);
    assert!(
        call(json!({"op":"page","thread_id":id}))
            .unwrap()
            .contains("ask")
    );
    call(mutation(
        json!({"op":"interrupt","thread_id":id,"turn_id":thread["turn_id"]}),
    ))
    .unwrap();
    std::fs::remove_dir(marker).unwrap();
    call(mutation(
        json!({"op":"start","pane":1,"provider":"fake","text":"again"}),
    ))
    .unwrap();
    manager.shutdown();
}

#[test]
fn pending_survives_eviction_and_clears_on_answer_and_completion() {
    let dir = Project::new();
    let mut actor = test_actor(&dir);
    let (task, rx) = live_task(&mut actor);
    let id = task["id"].as_str().unwrap();
    let approval = json!({"kind":"approval","text":"Allowed?","data":{"decision_id":"private","choices":["yes","no"],"free_text":true}});
    actor.output(id, approval.clone());
    for _ in 0..16 {
        actor.output(id, json!({"kind":"tool","text":"a".repeat(10000)}));
    }
    let page = json!({"thread_id":id,"after":1});
    let result = actor.read(&page, 2, "page", Weak::new()).unwrap();
    assert_eq!(result["reset"], true);
    assert!(
        result["events"]
            .as_array()
            .unwrap()
            .iter()
            .all(|e| e["kind"] == "tool")
    );
    let pending = &result["pending"];
    assert_eq!(pending["text"], "Allowed?");
    assert_eq!(pending["data"]["choices"], json!(["yes", "no"]));
    assert_ne!(pending["data"]["decision_id"], "private");
    let respond = |answer: &str| {
        local_request(
            json!({"op":"respond","thread_id":id,"turn_id":pending["turn_id"],"decision_id":pending["data"]["decision_id"],"answer":answer}),
        )
    };
    assert!(actor.request(&respond("maybe")).unwrap().is_err());
    actor.request(&respond("yes")).unwrap().unwrap();
    assert_eq!(rx.try_recv().unwrap()["decision_id"], "private");
    assert!(actor.read(&page, 3, "page", Weak::new()).unwrap()["pending"].is_null());
    actor.output(id, approval);
    actor.done(id, Ok(()));
    assert!(actor.read(&page, 3, "page", Weak::new()).unwrap()["pending"].is_null());
}

#[test]
fn codex_custom_answers_and_offered_choices_share_limits() {
    for choice in [
        " ".into(),
        "a\0b".into(),
        "x".repeat(4097),
        "x".repeat(4096),
    ] {
        let dir = Project::new();
        let mut actor = test_actor(&dir);
        let (task, rx) = live_task(&mut actor);
        let id = task["id"].as_str().unwrap();
        actor.journal.chats.get_mut(id).unwrap().session.provider = "codex".into();
        let event = json!({"kind":"question","text":"Which?","data":{"decision_id":"d","choices":[choice],"free_text":true}});
        assert!(size(&event) < MAX_EVENT);
        actor.output(id, event);
        if choice.len() != 4096 {
            assert!(actor.live[id].pending.is_none());
            assert_eq!(rx.try_recv().unwrap()["op"], "interrupt");
            continue;
        }
        let page = actor
            .read(&json!({"thread_id":id}), 2, "page", Weak::new())
            .unwrap();
        let data = &page["pending"]["data"];
        assert_eq!(data["free_text"], true);
        let respond = |text: &str| {
            local_request(
                json!({"op":"respond","thread_id":id,"turn_id":task["turn_id"],"decision_id":data["decision_id"],"answer":text}),
            )
        };
        assert!(actor.request(&respond(&"x".repeat(4097))).unwrap().is_err());
        actor.request(&respond("custom")).unwrap().unwrap();
        assert_eq!(rx.try_recv().unwrap()["answer"], "custom");
    }
}

#[test]
fn closed_controls_fail_durably_without_overriding_done() {
    for op in ["steer", "respond", "interrupt"] {
        let dir = Project::new();
        let ring = crate::sealfile::InMemoryKeyring::new();
        let mut actor = test_actor(&dir);
        let (task, rx) = live_task(&mut actor);
        drop(rx);
        actor.storage = Storage::with_keyring(&dir.0, &ring).unwrap();
        actor.storage.load().unwrap();
        let id = task["id"].as_str().unwrap();
        let mut req =
            local_request(json!({"op":op,"thread_id":id,"turn_id":task["turn_id"],"text":"late"}));
        if op == "respond" {
            actor.output(id,json!({"kind":"approval","text":"Allow?","data":{"decision_id":"d","choices":["yes"]}}));
            req.req["decision_id"] =
                actor.live[id].pending.as_ref().unwrap().event["data"]["decision_id"].clone();
            req.req["answer"] = json!("yes");
        }
        let failure = actor.request(&req).unwrap().unwrap_err();
        assert_eq!(failure, "Turn ended before delivery.");
        assert_eq!(actor.request(&req).unwrap().unwrap_err(), failure);
        let mut saved = Journal::open(actor.storage.load().unwrap(), &[]).unwrap();
        assert!(
            matches!(saved.replay(&req.req,true,now()),Ok(Attempt::Replay(Err(e))) if e==failure)
        );
        if op == "respond" {
            for journal in [&actor.journal, &saved] {
                assert!(
                    !journal.chats[id]
                        .events
                        .iter()
                        .any(|e| e["text"] == "Response accepted")
                );
                assert_eq!(journal.chats[id].status, "waiting");
            }
            assert!(actor.live[id].pending.is_some());
        }
        actor.done(id, Ok(()));
        assert_eq!(
            actor.journal.chats[id].status,
            if op == "respond" {
                "failed"
            } else {
                "completed"
            }
        );
    }
}

#[test]
fn worker_spawn_failure_reopens_as_failed() {
    let dir = Project::new();
    let ring = crate::sealfile::InMemoryKeyring::new();
    let mut actor = test_actor(&dir);
    actor.storage = Storage::with_keyring(&dir.0, &ring).unwrap();
    actor.storage.load().unwrap();
    let mut req = local_request(json!({"op":"start","provider":"fake","pane":1,"text":"hello"}));
    req.pane = Some((1, dir.0.clone()));
    FAIL_SPAWN.set(true);
    let reply = actor.request(&req);
    FAIL_SPAWN.set(false);
    let reply = reply.unwrap().unwrap();
    assert_eq!(reply["thread"]["status"], "failed");
    drop(actor);
    let storage = Storage::with_keyring(&dir.0, &ring).unwrap();
    let mut saved = Journal::open(storage.load().unwrap(), &[]).unwrap();
    assert!(!saved.recover());
    let chat = &saved.chats[reply["thread"]["id"].as_str().unwrap()];
    assert_eq!(chat.status, "failed");
    assert!(
        chat.events
            .iter()
            .any(|e| e["kind"] == "error" && e["text"] == "cannot start worker")
    );
}

#[test]
fn acp_accepts_opaque_model_and_native_session_ids() {
    let model = "provider:model (thinking)";
    let acp = |m: &str| Session::new(&json!({"provider":"acp","model":m}), "/".into());
    assert_eq!(acp(model).unwrap().model, model);
    assert!(acp("bad\n").is_err());
    assert!(acp(&"x".repeat(257)).is_err());
    assert!(Session::new(&json!({"provider":"fake","model":model}), "/".into()).is_err());
    let dir = Project::new();
    let mut actor = test_actor(&dir);
    let (task, _rx) = live_task(&mut actor);
    let id = task["id"].as_str().unwrap();
    let ring = crate::sealfile::InMemoryKeyring::new();
    actor.storage = Storage::with_keyring(&dir.0, &ring).unwrap();
    actor.journal.chats.get_mut(id).unwrap().session = Session::new(
        &json!({"provider":"acp","model":model}),
        dir.0.to_str().unwrap().into(),
    )
    .unwrap();
    actor.output(id, json!({"kind":"native_id","text":"opaque:session A"}));
    actor.done(id, Ok(()));
    let job = actor
        .begin(
            &local_request(json!({"op":"submit","thread_id":id,"text":"next"})),
            "submit",
        )
        .unwrap();
    assert_eq!(job.input["native_id"], "opaque:session A");
    assert_eq!(job.input["model"], model);
}

#[test]
fn adjacent_streamed_items_keep_their_ids_through_chunking() {
    let dir = Project::new();
    let mut actor = test_actor(&dir);
    let (task, _rx) = live_task(&mut actor);
    let id = task["id"].as_str().unwrap();
    for item in ["a", "b"] {
        actor.output(
            id,
            json!({"kind":"delta","text":item.repeat(MAX_EVENT+1),"data":{"item_id":item}}),
        );
    }
    let events = &actor.journal.chats[id].events;
    for item in ["a", "b"] {
        let body: String = events
            .iter()
            .filter(|event| event["data"]["item_id"] == item)
            .map(|event| event["text"].as_str().unwrap())
            .collect();
        assert_eq!(body, item.repeat(MAX_EVENT + 1));
    }
}

#[test]
fn detached_history_and_then_receipts_keep_memory_engine_active() {
    let dir = Project::new();
    let e = Engine::new(Storage::memory());
    let id = dir.start(&e, "hello");
    e.disconnect(1);
    wait(&e, &id, "completed");
    e.disconnect(2);
    assert!(!e.can_upgrade());
    assert!(e.active());
    e.request(
        mutation(json!({"op":"delete","thread_id":id})),
        None,
        3,
        true,
    )
    .unwrap();
    assert!(!e.can_upgrade());
    assert!(e.active());
}

#[test]
fn codex_access_requires_host_and_explicit_new_session() {
    let dir = Project::new();
    let mut actor = test_actor(&dir);
    let mut start = local_request(
        json!({"op":"start","provider":"codex","pane":1,"text":"work","codex_full_access":true}),
    );
    start.pane = Some((1, dir.0.clone()));
    assert!(actor.begin(&start, "start").is_err());
    assert!(actor.journal.chats.is_empty());

    let policy = Arc::new(crate::managed::Policy::default());
    actor.journal.admission = Some(queue::Admission {
        policy: policy.clone(),
        marker: dir.0.join("pause"),
    });
    let list = local_request(json!({"op":"list"}));
    let features = |actor: &mut Actor| actor.request(&list).unwrap().unwrap()["features"].clone();
    assert!(
        !features(&mut actor)
            .as_array()
            .unwrap()
            .contains(&json!("codex_full_access"))
    );
    policy.codex_full_access.store(true, Ordering::Release);
    assert!(
        features(&mut actor)
            .as_array()
            .unwrap()
            .contains(&json!("codex_full_access"))
    );
    let mut regular =
        local_request(json!({"op":"start","provider":"codex","pane":1,"text":"safe"}));
    regular.pane = start.pane.clone();
    let restricted = actor.begin(&regular, "start").unwrap();
    assert_ne!(restricted.input["codex_full_access"], true);
    let mut old = serde_json::to_value(&actor.journal.chats[&restricted.id].session).unwrap();
    old.as_object_mut().unwrap().remove("codex_full_access");
    assert!(
        !serde_json::from_value::<Session>(old)
            .unwrap()
            .codex_full_access
    );
    regular.req["codex_full_access"] = json!("yes");
    assert!(actor.begin(&regular, "start").is_err());
    regular.req["provider"] = json!("fake");
    regular.req["codex_full_access"] = json!(true);
    assert!(actor.begin(&regular, "start").is_err());

    let job = actor.begin(&start, "start").unwrap();
    assert_eq!(job.input["codex_full_access"], true);
    let stored = serde_json::to_vec(&actor.journal.chats[&job.id].session).unwrap();
    assert!(
        serde_json::from_slice::<Session>(&stored)
            .unwrap()
            .codex_full_access
    );
    assert_eq!(
        actor.journal.chats[&job.id].summary()["codex_full_access"],
        true
    );
    let submit = local_request(
        json!({"op":"submit","thread_id":restricted.id,"codex_full_access":true,"text":"upgrade"}),
    );
    assert!(
        actor
            .request(&submit)
            .unwrap()
            .unwrap_err()
            .contains("permissions")
    );
    policy.codex_full_access.store(false, Ordering::Release);
    let next = local_request(json!({"op":"submit","thread_id":job.id,"text":"next"}));
    for op in ["submit", "queue"] {
        assert!(actor.begin(&next, op).err().unwrap().contains("disabled"));
    }
}

#[test]
fn full_access_preserves_standard_codex_availability_and_approval_controls() {
    for available in [true, false] {
        let mut list = vec![json!({"id":"codex","available":true,"capabilities":["commands"]})];
        include_standard_codex(
            &mut list,
            vec![json!({
                "id":"codex","available":available,"capabilities":["approval"]
            })],
        );
        assert_eq!(list[0]["available"], available);
        assert_eq!(list[0]["full_access_available"], true);
        assert!(capability(&list[0], "approval").is_ok());
        assert!(capability(&list[0], "commands").is_ok());
    }
}
