use super::*;
pub(super) mod drivers {
    use super::*;
    pub fn providers() -> Vec<Value> {
        vec![
            json!({"id":"fake","available":true,"models":[],"capabilities":["approval","questions","interrupt_turn","steer","handoff","resume_session"]}),
        ]
    }
    pub fn run(
        input: Value,
        controls: mpsc::Receiver<Value>,
        mut emit: impl FnMut(Value) + Send,
    ) -> Result<(), String> {
        emit(json!({"kind":"native_id","text":"private-native-id"}));
        if input["text"] == "resume" && input["native_id"] != "private-native-id" {
            return Err("missing resume".into());
        }
        if input["text"].as_str().unwrap().ends_with("fail handoff") {
            return Err("launch failed".into());
        }
        if input["text"] == "ask" {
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

struct Project(PathBuf);
impl Project {
    fn new() -> Self {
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
        mutation(json!({"op":"cancel","task_id":a["task_id"]})),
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
    dir.git(&["commit", "-q", "--allow-empty", "-m", "base"]);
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
    let mut actor = Actor {
        journal: Journal::default(),
        roots: vec![dir.0.clone()],
        storage: Storage::memory(),
        live: HashMap::new(),
        views: HashMap::new(),
        tx: bounded(1).0,
    };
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
    let e = Engine::new(Storage::memory());
    let req = mutation(json!({"op":"start","provider":"fake","pane":1,"text":"view"}));
    let reply = e
        .request(req.clone(), Some((1, dir.0.clone())), 1, true)
        .unwrap();
    let id = &reply["thread"]["id"];
    wait(&e, id, "completed");
    let page = |n, client| {
        e.request(
            json!({"op":"page","thread_id":id,
        "subscription_id":format!("00000000-0000-4000-8000-{n:012x}")}),
            None,
            client,
            true,
        )
    };
    for n in 0..MAX_VIEWS {
        page(n, 1).unwrap();
    }
    assert!(page(MAX_VIEWS, 2).is_err());
    for _ in 0..2 {
        e.request(
            json!({"op":"unsubscribe","subscription_id":"00000000-0000-4000-8000-000000000000"}),
            None,
            1,
            true,
        )
        .unwrap();
    }
    page(0, 2).unwrap();
    assert!(page(1, 2).is_err());
    e.disconnect(1);
    page(1, 2).unwrap();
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
    assert!(
        start(
            "test",
            json!({"images":["data:image/png;base64,aW52YWxpZA=="]})
        )
        .is_err()
    );
    assert!(start("test", json!({"plan":true})).is_err());
    assert!(start(&"a".repeat(MAX_PROMPT + 1), json!({})).is_err());
    let id = start(&"a".repeat(MAX_PROMPT), json!({})).unwrap()["thread"]["id"].clone();
    wait(&e, &id, "completed");
    let mut ids = Vec::new();
    for _ in 0..MAX_RUNS {
        let id = dir.start(&e, "ask");
        wait(&e, &id, "waiting");
        ids.push(id);
    }
    assert!(start("too many", json!({})).is_err());
    e.request(
        mutation(json!({"op":"interrupt","thread_id":ids[0]})),
        None,
        1,
        true,
    )
    .unwrap();
    wait(&e, &ids[0], "interrupted");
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
    let roots = vec![PathBuf::from("/project")];
    let journal = Journal::open(None, &roots).unwrap();
    let bytes = serde_json::to_vec(&journal).unwrap();
    assert!(Journal::open(Some(bytes.clone()), &roots).is_ok());
    assert!(Journal::open(Some(bytes), &[PathBuf::from("/other")]).is_err());
}
