use super::*;

const MAX_ITEMS: usize = 8;

#[derive(Serialize, Deserialize)]
pub(super) struct Item {
    id: String,
    text: String,
}

#[derive(Serialize, Deserialize)]
pub(super) struct PendingLaunch {
    item: Item,
    pub(super) remote: bool,
}

impl PendingLaunch {
    pub(super) fn text(&self) -> &str {
        &self.item.text
    }
}

#[derive(Default, Serialize, Deserialize)]
pub(super) struct Queue {
    pub(super) items: VecDeque<Item>,
    pub(super) revision: u64,
    pub(super) paused: bool,
    // Remote authorization must remain valid for the whole armed batch.
    remote: bool,
    pub(super) pending: Option<PendingLaunch>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) uncertain: Option<PendingLaunch>,
}

pub(super) struct Admission {
    pub(super) policy: Arc<super::super::Policy>,
    pub(super) marker: PathBuf,
}

impl Journal {
    pub(super) fn launch_paused(&self) -> bool {
        std::env::var_os("THURM_MANAGED_PAUSED").is_some_and(|v| v == "1")
            || self.admission.as_ref().is_some_and(|a|
                !matches!(a.marker.symlink_metadata(), Err(e) if e.kind() == std::io::ErrorKind::NotFound))
    }

    pub(super) fn allowed(&self, remote: bool) -> bool {
        self.admission.as_ref().is_some_and(|a| {
            !a.policy.blocked.load(Ordering::Acquire)
                && (!remote || a.policy.remote.load(Ordering::Acquire))
        })
    }
}

impl Chat {
    fn check_turn(&self, req: &Value) -> Result<(), String> {
        if field(req, "expected_turn_id")? != self.turn {
            return Err("stale turn".into());
        }
        Ok(())
    }

    pub(super) fn organize(&mut self, req: &Value) -> Result<(), String> {
        let flag = |name: &str, current| {
            req.get(name).map_or(Ok(current), |v| {
                v.as_bool().ok_or_else(|| format!("invalid {name}"))
            })
        };
        if !["pin", "archived", "unread"]
            .iter()
            .any(|k| req.get(k).is_some())
        {
            return Err("missing organization fields".into());
        }
        (self.pin, self.archived, self.unread) = (
            flag("pin", self.pin)?,
            flag("archived", self.archived)?,
            flag("unread", self.unread)?,
        );
        Ok(())
    }
}

impl Queue {
    pub(super) fn pause(&mut self) -> bool {
        if self.items.is_empty() || self.paused {
            return false;
        }
        self.paused = true;
        self.revision += 1;
        true
    }

    pub(super) fn restore_pending(&mut self) {
        if let Some(pending) = self.pending.take() {
            self.items.push_front(pending.item);
            self.remote |= pending.remote;
            self.revision += 1;
            self.pause();
        }
    }

    fn position(&self, req: &Value) -> Result<usize, String> {
        let key = field(req, "id")?;
        self.items
            .iter()
            .position(|i| i.id == key)
            .ok_or_else(|| "unknown queue item".into())
    }

    fn text(&self, req: &Value, replace: Option<usize>) -> Result<String, String> {
        let text = prompt(req)?;
        let bytes: usize = self
            .items
            .iter()
            .enumerate()
            .filter(|(n, _)| Some(*n) != replace)
            .map(|(_, i)| size(&json!(i.text)))
            .sum();
        if bytes + size(&req["text"]) > HISTORY {
            return Err("queued instructions too large".into());
        }
        Ok(text.to_owned())
    }
}

impl Actor {
    pub(super) fn update_queue(
        &mut self,
        r: &Request,
        key: &str,
        effect: &mut Effect,
    ) -> Result<(), String> {
        let req = &r.req;
        if ["options", "images", "attachments"]
            .iter()
            .any(|k| req.get(k).is_some())
        {
            return Err("queue accepts plain text only".into());
        }
        let chat = self.journal.chats.get_mut(key).unwrap();
        if req["queue_revision"].as_u64() != Some(chat.queue.revision) {
            return Err("queue changed, refresh before retrying".into());
        }
        if chat.queue.pending.is_some() {
            return Err("queued turn starting, refresh before retrying".into());
        }
        let live = self.live.get(key);
        match field(req, "action")? {
            "add" => {
                if live.is_some() || req.get("expected_turn_id").is_some() {
                    chat.check_turn(req)?;
                }
                let q = &mut chat.queue;
                if q.items.len() >= MAX_ITEMS {
                    return Err("queue full".into());
                }
                let item = Item {
                    id: id()?,
                    text: q.text(req, None)?,
                };
                if q.items.is_empty() {
                    q.paused = live.is_none_or(|l| l.cancelled);
                }
                q.items.push_back(item);
                q.remote |= !r.local;
            }
            "edit" => {
                let q = &mut chat.queue;
                let pos = q.position(req)?;
                q.items[pos].text = q.text(req, Some(pos))?;
                q.remote |= !r.local;
            }
            "remove" => {
                let q = &mut chat.queue;
                q.items.remove(q.position(req)?);
                if q.items.is_empty() {
                    q.paused = false;
                    q.remote = false;
                }
            }
            "pause" => {
                chat.queue.pause();
                return Ok(());
            }
            "resume" => {
                chat.check_turn(req)?;
                if chat.queue.items.is_empty() || !chat.queue.paused {
                    return Err("no paused queue".into());
                }
                if let Some(live) = live {
                    if live.cancelled {
                        return Err("turn stopping".into());
                    }
                    chat.queue.paused = false;
                    chat.queue.remote |= !r.local;
                } else {
                    let job = self.queued_job(key, !r.local)?;
                    *effect = Effect::Run(Box::new(job));
                    return Ok(());
                }
            }
            _ => return Err("invalid queue action".into()),
        }
        chat.queue.revision += 1;
        Ok(())
    }

    fn queued_job(&mut self, key: &str, remote: bool) -> Result<Job, String> {
        let q = &self.journal.chats[key].queue;
        let remote = remote || q.remote;
        if !self.journal.allowed(remote) {
            return Err("managed chat policy changed".into());
        }
        if self.journal.launch_paused() {
            return Err("New turns are paused by the host".into());
        }
        if self.live.len() >= MAX_RUNS {
            return Err("too many active chats".into());
        }
        let req = Request {
            req: json!({"thread_id":key,"text":q.items[0].text}),
            pane: None,
            client: 0,
            local: !remote,
            reply: bounded(1).0,
        };
        let job = self.begin(&req, "queue")?;
        let q = &mut self.journal.chats.get_mut(key).unwrap().queue;
        q.pending = Some(PendingLaunch {
            item: q.items.pop_front().unwrap(),
            remote,
        });
        q.remote = remote && !q.items.is_empty();
        q.paused = false;
        q.revision += 1;
        Ok(job)
    }

    // Only the normal Done path advances. Shutdown and journal recovery pause.
    pub(super) fn advance_queue(&mut self, key: &str) -> Option<Job> {
        let chat = self.journal.chats.get(key)?;
        if chat.status != "completed" || chat.queue.paused || chat.queue.items.is_empty() {
            return None;
        }
        match self.queued_job(key, false) {
            Ok(job) => Some(job),
            Err(error) => {
                let chat = self.journal.chats.get_mut(key).unwrap();
                chat.queue.pause();
                chat.event("notice", &format!("Queue paused: {error}"), Value::Null);
                None
            }
        }
    }
}

#[cfg(test)]
mod checks {
    use super::*;
    use crate::managed::Policy;
    use crate::managed::engine::tests::Project;

    fn mutation(mut req: Value) -> Value {
        let nonce = id().unwrap();
        req["operation_id"] = json!(format!(
            "{}-{}-{}-{}-{}",
            &nonce[..8],
            &nonce[8..12],
            &nonce[12..16],
            &nonce[16..20],
            &nonce[20..]
        ));
        req["issued_at_ms"] = json!(now());
        req
    }

    fn send(engine: &Engine, req: Value) -> Value {
        engine.request(mutation(req), None, 2, true).unwrap()
    }

    fn wait(engine: &Engine, key: &Value, status: &str) -> Value {
        let start = Instant::now();
        loop {
            let page = engine
                .request(json!({"op":"page","thread_id":key}), None, 2, true)
                .unwrap();
            if page["thread"]["status"] == status {
                return page;
            }
            assert!(start.elapsed() < Duration::from_secs(3), "{page}");
            thread::sleep(Duration::from_millis(5));
        }
    }

    fn start(engine: &Engine, dir: &Project, text: &str) -> Value {
        let req = mutation(json!({"op":"start","pane":1,"provider":"fake","text":text}));
        engine
            .request(req, Some((1, dir.0.clone())), 1, true)
            .unwrap()["thread"]["id"]
            .clone()
    }

    fn add(page: &Value, rev: u64, text: &str) -> Value {
        json!({"op":"queue","thread_id":page["thread"]["id"],"queue_revision":rev,
            "action":"add","expected_turn_id":page["thread"]["turn_id"],"text":text})
    }

    fn approve(engine: &Engine, page: &Value) {
        send(
            engine,
            json!({"op":"respond","thread_id":page["thread"]["id"],"turn_id":page["thread"]["turn_id"],
            "decision_id":page["pending"]["data"]["decision_id"],"answer":"yes"}),
        );
    }

    #[test]
    fn missing_admission_denies_local_and_remote_queue_launch() {
        let journal = Journal::default();
        assert!(!journal.allowed(false));
        assert!(!journal.allowed(true));
    }

    #[test]
    fn missing_native_id_or_capability_keeps_followup_paused_on_completion_and_resume() {
        let dir = Project::new();
        let e = Engine::new_with_roots(Storage::memory(), vec![dir.0.clone()]);
        for (provider, text) in [("fake", "ephemeral"), ("codex", "ask")] {
            let req = mutation(json!({"op":"start","pane":1,"provider":provider,"text":text}));
            let key =
                e.request(req, Some((1, dir.0.clone())), 1, true).unwrap()["thread"]["id"].clone();
            let page = wait(&e, &key, "waiting");
            assert_eq!(page["thread"]["resumable"], provider == "codex");
            send(&e, add(&page, 0, "apply that plan"));
            approve(&e, &page);
            let done = wait(&e, &key, "completed");
            assert_eq!(done["queue_paused"], true);
            assert_eq!(done["queue"][0]["text"], "apply that plan");
            assert_eq!(done["thread"]["turn_id"], page["thread"]["turn_id"]);
            let resume = mutation(json!({"op":"queue","action":"resume","thread_id":key,
            "queue_revision":done["queue_revision"],"expected_turn_id":page["thread"]["turn_id"]}));
            assert!(
                e.request(resume, None, 1, true)
                    .unwrap_err()
                    .contains("No resumable session")
            );
            assert_eq!(wait(&e, &key, "completed"), done);
        }
    }

    #[test]
    fn second_device_edits_and_removes_with_receipts() {
        let dir = Project::new();
        let e = Engine::new(Storage::memory());
        let key = start(&e, &dir, "ask");
        let first = wait(&e, &key, "waiting");
        let req = mutation(add(&first, 0, "A"));
        let reply = e.request(req.clone(), None, 1, true).unwrap();
        assert_eq!(reply["thread"]["queue_count"], 1);
        e.request(mutation(add(&first, 1, "B")), None, 1, true)
            .unwrap();
        e.disconnect(1);
        let snapshot = wait(&e, &key, "waiting");
        let items = &snapshot["queue"];
        assert_eq!(items[1]["text"], "B");
        send(
            &e,
            json!({"op":"queue","action":"edit","thread_id":key,"queue_revision":2,"id":items[1]["id"],"text":"resume"}),
        );
        let mut remove = json!({"op":"queue","action":"remove","thread_id":key,"queue_revision":2,"id":items[0]["id"]});
        assert!(e.request(mutation(remove.clone()), None, 2, true).is_err());
        remove["queue_revision"] = json!(3);
        send(&e, remove);
        approve(&e, &first);
        let page = wait(&e, &key, "completed");
        assert_eq!(page["queue"], json!([]));
        assert_eq!(
            page["events"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|v| v["kind"] == "user")
                .map(|v| &v["text"])
                .collect::<Vec<_>>(),
            vec!["ask", "resume"]
        );
        assert_eq!(e.request(req, None, 3, true).unwrap(), reply);
        assert_eq!(wait(&e, &key, "completed"), page);
    }

    #[test]
    fn stop_restart_and_provider_error_keep_unsent_items_paused() {
        let dir = Project::new();
        let ring = crate::sealfile::InMemoryKeyring::new();
        let open = || Engine::new(Storage::with_keyring(&dir.0, &ring).unwrap());
        let e = open();
        let key = start(&e, &dir, "ask");
        let page = wait(&e, &key, "waiting");
        send(&e, add(&page, 0, "partial reply"));
        send(&e, add(&page, 1, "later"));
        send(
            &e,
            json!({"op":"interrupt","thread_id":key,"turn_id":page["thread"]["turn_id"]}),
        );
        let stopped = wait(&e, &key, "interrupted");
        assert_eq!(stopped["queue_paused"], true);
        e.shutdown();
        let e = open();
        assert_eq!(wait(&e, &key, "interrupted"), stopped);
        let mut resume = json!({"op":"queue","action":"resume","thread_id":key,"queue_revision":stopped["queue_revision"],"expected_turn_id":"old"});
        assert!(e.request(mutation(resume.clone()), None, 1, true).is_err());
        resume["expected_turn_id"] = page["thread"]["turn_id"].clone();
        send(&e, resume);
        let failed = wait(&e, &key, "failed");
        assert_eq!(failed["queue_paused"], true);
        assert_eq!(failed["queue"][0]["text"], "later");
        assert_eq!(failed["thread"]["queue_count"], 1);
    }

    #[test]
    fn revocation_and_host_pause_block_automatic_and_manual_launch() {
        for remote in [true, false] {
            let dir = Project::new();
            let marker = dir.0.join("managed-chat.paused");
            let policy = Arc::new(Policy {
                remote: AtomicBool::new(true),
                ..Default::default()
            });
            let e = Engine::open_at(
                Storage::memory(),
                vec![dir.0.clone()],
                policy.clone(),
                marker.clone(),
            )
            .unwrap();
            let key = start(&e, &dir, "ask");
            let page = wait(&e, &key, "waiting");
            e.request(mutation(add(&page, 0, "later")), None, 1, !remote)
                .unwrap();
            if remote {
                policy.remote.store(false, Ordering::Release);
            } else {
                std::fs::create_dir(marker).unwrap();
            }
            approve(&e, &page);
            let done = wait(&e, &key, "completed");
            assert_eq!(done["queue_paused"], true);
            assert_eq!(done["queue"][0]["text"], "later");
            let resume = mutation(
                json!({"op":"queue","action":"resume","thread_id":key,"queue_revision":done["queue_revision"],"expected_turn_id":page["thread"]["turn_id"]}),
            );
            assert!(e.request(resume, None, 2, true).is_err());
        }
    }

    fn transfer(e: &Engine, page: &Value, mode: &str) -> Value {
        let p = send(
            e,
            json!({"op":"preview","mode":mode,"provider":"fake","thread_id":page["thread"]["id"],
            "seq":page["thread"]["seq"],"isolation":"shared","text":"new instruction"}),
        );
        send(e, json!({"op":"commit","preview_id":p["preview_id"]}))["thread"].clone()
    }

    #[test]
    fn result_keeps_child_unread_until_explicit_organization() {
        let dir = Project::new();
        let e = Engine::new(Storage::memory());
        let key = start(&e, &dir, "parent");
        let page = wait(&e, &key, "completed");
        let child = transfer(&e, &page, "delegate");
        wait(&e, &child["id"], "completed");
        let result = e
            .request(
                json!({"op":"result","task_id":child["task_id"]}),
                None,
                3,
                true,
            )
            .unwrap();
        assert_eq!(result["text"], "done");
        let task = || {
            e.request(json!({"op":"tasks","thread_id":key}), None, 1, true)
                .unwrap()["tasks"][0]
                .clone()
        };
        assert_eq!(task()["unread"], true);
        let invalid =
            mutation(json!({"op":"organize","thread_id":child["id"],"pin":true,"archived":1}));
        assert!(e.request(invalid, None, 2, true).is_err());
        assert_eq!(task()["pin"], false);
        let req = mutation(
            json!({"op":"organize","thread_id":child["id"],"pin":true,"archived":true,"unread":false}),
        );
        let reply = e.request(req.clone(), None, 2, true).unwrap();
        assert_eq!(task(), reply["thread"]);
        assert_eq!(task()["unread"], false);
        assert_eq!(task()["pin"], true);
        assert_eq!(task()["archived"], true);
        send(
            &e,
            json!({"op":"organize","thread_id":child["id"],"archived":false}),
        );
        assert_eq!(e.request(req, None, 4, true).unwrap(), reply);
        assert_eq!(task()["archived"], false);
        assert_eq!(task()["parent_id"], key);
    }

    #[test]
    fn plain_text_bounds_and_handoff_require_review() {
        let dir = Project::new();
        let e = Engine::new(Storage::memory());
        let key = start(&e, &dir, "original");
        let page = wait(&e, &key, "completed");
        let mut options = add(&page, 0, "bad");
        options["options"] = json!({"images":[]});
        for req in [
            options,
            add(&page, 0, &"x".repeat(MAX_PROMPT + 1)),
            add(&page, 0, " "),
        ] {
            assert!(e.request(mutation(req), None, 1, true).is_err());
        }
        for rev in 0..MAX_ITEMS as u64 {
            send(&e, add(&page, rev, "old session only"));
        }
        assert!(
            e.request(
                mutation(add(&page, MAX_ITEMS as u64, "too many")),
                None,
                1,
                true
            )
            .is_err()
        );
        transfer(&e, &page, "continue");
        let new = wait(&e, &key, "completed");
        assert_eq!(new["queue_paused"], true);
        assert_eq!(new["thread"]["queue_count"], MAX_ITEMS);
        assert_ne!(new["thread"]["turn_id"], page["thread"]["turn_id"]);
        let stale = mutation(
            json!({"op":"queue","action":"resume","thread_id":key,"queue_revision":new["queue_revision"],"expected_turn_id":page["thread"]["turn_id"]}),
        );
        assert!(e.request(stale, None, 1, true).is_err());
    }

    #[test]
    fn explicit_pause_and_active_cap_preserve_queue() {
        let dir = Project::new();
        let e = Engine::new(Storage::memory());
        let key = start(&e, &dir, "ask");
        let first = wait(&e, &key, "waiting");
        let mut missing = add(&first, 0, "x");
        missing.as_object_mut().unwrap().remove("expected_turn_id");
        assert!(e.request(mutation(missing), None, 1, true).is_err());
        send(&e, add(&first, 0, "later"));
        send(
            &e,
            json!({"op":"queue","action":"pause","thread_id":key,"queue_revision":1}),
        );
        approve(&e, &first);
        let paused = wait(&e, &key, "completed");
        assert_eq!(paused["queue_paused"], true);
        for _ in 0..MAX_RUNS {
            start(&e, &dir, "ask");
        }
        let resume = mutation(
            json!({"op":"queue","action":"resume","thread_id":key,"queue_revision":paused["queue_revision"],"expected_turn_id":first["thread"]["turn_id"]}),
        );
        assert!(
            e.request(resume, None, 1, true)
                .unwrap_err()
                .contains("too many active")
        );
        assert_eq!(wait(&e, &key, "completed"), paused);
    }

    fn starting_queue() -> (Project, Actor, Request, String, Job) {
        let dir = Project::new();
        let mut actor = Actor {
            journal: Journal {
                admission: Some(Admission {
                    policy: Arc::new(Policy::default()),
                    marker: dir.0.join("paused"),
                }),
                ..Journal::default()
            },
            storage: Storage::memory(),
            roots: vec![dir.0.clone()],
            live: HashMap::new(),
            views: HashMap::new(),
            tx: bounded(1).0,
        };
        let start = Request {
            req: json!({"pane":1,"text":"initial","provider":"fake"}),
            pane: Some((1, dir.0.clone())),
            local: true,
            client: 1,
            reply: bounded(1).0,
        };
        let key = actor.begin(&start, "start").unwrap().id;
        let chat = actor.journal.chats.get_mut(&key).unwrap();
        chat.session.native_id = Some("private-native-id".into());
        chat.finish("completed");
        for text in ["unsent-private-prompt", "next"] {
            chat.queue.items.push_back(Item {
                id: id().unwrap(),
                text: text.to_owned(),
            });
        }
        let job = actor.advance_queue(&key).unwrap();
        (dir, actor, start, key, job)
    }

    #[test]
    fn readiness_checkpoint_recovers_text_only_as_a_notice() {
        let (dir, mut actor, start, key, _job) = starting_queue();
        let ring = crate::sealfile::InMemoryKeyring::new();
        actor.storage = Storage::with_keyring(&dir.0, &ring).unwrap();
        actor.checkpoint_launch(&key).unwrap().unwrap();
        actor.journal = Journal::open(actor.storage.load().unwrap(), &[]).unwrap();
        assert!(actor.journal.recover());
        assert!(!actor.journal.recover());
        let chat = &actor.journal.chats[&key];
        let page = chat.page(&json!({})).unwrap();
        assert_eq!(page["thread"]["status"], "interrupted");
        assert_eq!(page["queue_paused"], true);
        assert_eq!(page["queue"].as_array().unwrap().len(), 1);
        assert_eq!(page["queue"][0]["text"], "next");
        let matches: Vec<_> = page["events"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|event| {
                event["text"]
                    .as_str()
                    .unwrap()
                    .contains("unsent-private-prompt")
            })
            .map(|event| event["kind"].as_str().unwrap())
            .collect();
        assert_eq!(matches, ["notice"]);
        let preview = Request {
            req: json!({"op":"preview","mode":"continue","provider":"fake","thread_id":key,
                "seq":chat.seq,"isolation":"shared","text":"continue"}),
            ..start
        };
        let (_, reply) = actor.preview(&preview, chat).unwrap();
        let content = reply["content"].as_str().unwrap();
        assert!(content.contains("initial"));
        assert!(!content.contains("unsent-private-prompt"));
        assert!(actor.advance_queue(&key).is_none());
    }

    #[test]
    fn denied_readiness_restores_the_paused_front_before_done() {
        let (dir, mut actor, _, key, _job) = starting_queue();
        let ring = crate::sealfile::InMemoryKeyring::new();
        actor.storage = Storage::with_keyring(&dir.0, &ring).unwrap();
        let (tx, rx) = bounded(1);
        let (_control, control_rx) = bounded(1);
        let (ack, reply) = bounded(1);
        tx.send(Message::Ready(key.clone(), ack)).unwrap();
        drop(tx);
        // No live worker remains to authorize.
        actor.serve(&rx, control_rx, &AtomicBool::new(false), &Policy::default());
        assert!(!reply.recv().unwrap());
        let journal = Journal::open(actor.storage.load().unwrap(), &[]).unwrap();
        let page = journal.chats[&key].page(&json!({})).unwrap();
        assert_eq!(page["queue_paused"], true);
        assert_eq!(page["queue"][0]["text"], "unsent-private-prompt");
        assert_eq!(page["queue"][1]["text"], "next");
        assert!(!page["events"].to_string().contains("unsent-private-prompt"));
    }

    #[test]
    fn recovery_before_ready_and_worker_spawn_failure_restore_the_front() {
        let (_dir, mut actor, start, key, job) = starting_queue();
        let mut recovered =
            Journal::open(Some(serde_json::to_vec(&actor.journal).unwrap()), &[]).unwrap();
        assert!(recovered.recover());
        assert!(!recovered.recover());
        tests::FAIL_SPAWN.set(true);
        let launched = actor.launch(job);
        tests::FAIL_SPAWN.set(false);
        assert!(!launched);
        actor.done(&key, Err("cannot start worker".into()));
        for journal in [&recovered, &actor.journal] {
            let page = journal.chats[&key].page(&json!({})).unwrap();
            assert_eq!(page["queue_paused"], true);
            assert_eq!(page["queue"][0]["text"], "unsent-private-prompt");
            assert_eq!(page["queue"][1]["text"], "next");
        }

        let chat = &actor.journal.chats[&key];
        let remove = Request {
            req: mutation(json!({"op":"queue","action":"remove","thread_id":key,
                "queue_revision":chat.queue.revision,"id":chat.queue.items[0].id})),
            ..start
        };
        actor.request(&remove).unwrap().unwrap();
        let chat = &actor.journal.chats[&key];
        let preview = Request {
            req: json!({"op":"preview","mode":"continue","provider":"fake","thread_id":key,
                "seq":chat.seq,"isolation":"shared","text":"continue"}),
            ..remove
        };
        let (_, reply) = actor.preview(&preview, chat).unwrap();
        let content = reply["content"].as_str().unwrap();
        assert!(content.contains("initial"));
        assert!(!content.contains("unsent-private-prompt"));
    }
}
