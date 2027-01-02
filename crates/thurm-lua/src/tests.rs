use std::sync::Mutex;

use super::*;

/// A daemon stand-in: answers `exec` after a pause, records the rest.
#[derive(Default)]
struct FakeHost {
    calls: Mutex<Vec<(String, Value)>>,
    /// Forward opens to the hosts `flaky` and `flaky2` so far: the first of each fails.
    flaky: std::sync::atomic::AtomicUsize,
    flaky2: std::sync::atomic::AtomicUsize,
    flaky3: std::sync::atomic::AtomicUsize,
    events: Mutex<Option<Sender<(String, Value)>>>,
}

impl Host for FakeHost {
    fn call(&self, _instance: u64, method: &str, params: Value) -> Result<Value, String> {
        self.calls
            .lock()
            .unwrap()
            .push((method.to_owned(), params.clone()));
        if let Some(tx) = &*self.events.lock().unwrap() {
            let _ = tx.send((method.to_owned(), params.clone()));
        }
        match method {
            // A link no program on this Mac opens.
            "exec" if params["argv"] == json!(["open", "http://localhost:4999/"]) => Ok(json!({
                "ok": false, "code": 1, "stdout": "", "stderr": "no application can open it\n",
            })),
            "exec" => {
                std::thread::sleep(Duration::from_millis(200));
                Ok(
                    json!({ "ok": true, "stdout": format!("ran {}", params["argv"][0].as_str().unwrap_or_default()) }),
                )
            }
            "fail" => Err("it failed".into()),
            "actions.register" if params.to_string().contains("refuse") => Err("refused".into()),
            "events.subscribe" if params.to_string().contains("bad.") => {
                Err("unknown event".into())
            }
            "request" if params["request"] == "Nulls" => {
                Ok(json!({ "gone": null, "list": [1, null, { "gone": null, "deep": [null, 2] }] }))
            }
            "request" if params["request"].get("GitDiffScoped").is_some() => Ok(json!({
                "GitDiff": {
                    "root": "/tmp/repo",
                    "branch": "main",
                    "truncated": false,
                    "files": [{
                        "path": "src/lib.rs",
                        "old_path": null,
                        "status": "modified",
                        "added": 2,
                        "removed": 1,
                        "patch": "@@ -1 +1,2 @@\n-a\n+a\n+b\n",
                        "binary": false,
                        "truncated": false,
                    }]
                }
            })),
            "request" if params["request"].get("GitCommits").is_some() => Ok(json!({
                "GitCommits": [{
                    "oid": "0123456789abcdef0123456789abcdef01234567",
                    "short_oid": "0123456",
                    "summary": "feat: diff",
                    "author": "Test",
                    "timestamp": 1_700_000_000u64,
                }]
            })),
            "request" => Ok(json!({ "Panes": [{ "id": 7 }] })),
            "ports.list" if params["pane"] == 3 => Ok(json!([{
                "pane": 3,
                "ports": [{ "port": 5173, "address": "127.0.0.1", "pid": 9, "command": "vite" }],
                "complete": false,
            }])),
            "ports.list" if params["pane"].is_u64() => Ok(json!([])),
            "ports.list" => Ok(json!([
                {
                    "pane": 3,
                    "ports": [{ "port": 4000, "address": "127.0.0.1", "pid": 9, "command": "node_modules/.bin/vite" }],
                    "complete": true,
                },
                // Read in part: a server it left out still runs.
                { "pane": 6, "ports": [], "complete": false },
            ])),
            // A host whose first forward fails, as when its tunnel is down a moment.
            "forwards.open"
                if params["host"] == "flaky"
                    && self.flaky.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 =>
            {
                Err("devbox is not connected".into())
            }
            "forwards.open"
                if params["host"] == "flaky3"
                    && self
                        .flaky3
                        .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                        == 0 =>
            {
                Err("devbox is not connected".into())
            }
            // Another whose first forward fails.
            "forwards.open"
                if params["host"] == "flaky2"
                    && self
                        .flaky2
                        .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                        == 0 =>
            {
                Err("devbox is not connected".into())
            }
            "forwards.open" => Ok(json!({
                "id": 4, "host": params["host"], "remote_port": params["port"],
                "local_port": 5174, "url": "http://localhost:5174/", "new": params["browse"],
            })),
            "forwards.close" => Ok(json!({ "id": params["id"] })),
            "forwards.list" => Ok(json!([{ "id": 4, "host": "devbox" }])),
            "ui.pick" if params["title"] == "pick_item" => Ok(json!({ "index": 1, "id": 2 })),
            "ui.pick" if params["title"] == "pick_text" => {
                Ok(json!({ "text": "https://example.com" }))
            }
            "ui.pick" if params["title"] == "pick_cancel" => Ok(Value::Null),
            // Answered on the runtime's own thread: it is held up meanwhile.
            "ui.toast" if params["text"] == "stall" => {
                std::thread::sleep(Duration::from_millis(1500));
                Ok(Value::Null)
            }
            _ => Ok(Value::Null),
        }
    }

    fn report(&self, _instance: u64, error: &str) {
        if let Some(tx) = &*self.events.lock().unwrap() {
            let _ = tx.send(("report".into(), Value::String(error.into())));
        }
    }
}

struct Fixture {
    host: Arc<FakeHost>,
    rt: Runtime,
    rx: Receiver<(String, Value)>,
}

fn fixture() -> Fixture {
    let host = Arc::new(FakeHost::default());
    let (tx, rx) = unbounded();
    *host.events.lock().unwrap() = Some(tx);
    let rt = Runtime::start(host.clone()).unwrap();
    Fixture { host, rt, rx }
}

fn spec(instance: u64, source: &str, script: bool) -> Spec {
    Spec {
        instance,
        name: "test".into(),
        source: source.into(),
        file: "/plugins/test/init.lua".into(),
        dir: None,
        modules: [(
            "lib/util.lua".to_owned(),
            "return { twice = function(x) return 2 * x end }".to_owned(),
        )]
        .into_iter()
        .collect(),
        settings: json!({ "greeting": "hi" }),
        args: vec!["a1".into()],
        pane: Some(3),
        log: None,
        script,
    }
}

fn run(f: &Fixture, source: &str) -> Result<Value, String> {
    f.rt.load(spec(99, source, true))
        .recv_timeout(Duration::from_secs(20))
        .expect("script did not end")
}

/// The next call of `method` the host saw, skipping others.
fn next(f: &Fixture, method: &str) -> Value {
    loop {
        let (m, p) =
            f.rx.recv_timeout(Duration::from_secs(20))
                .unwrap_or_else(|_| panic!("no {method}"));
        if m == method {
            return p;
        }
    }
}

#[test]
fn a_script_sees_its_args_settings_and_returns_a_value() {
    let f = fixture();
    let r = run(
        &f,
        r#"
        thurm.log("hello", 1)
        return { args = thurm.args, greeting = thurm.settings.greeting, pane = thurm.pane,
                 panes = thurm.panes()[1].id, json = thurm.json.decode('{"a":[1,2]}').a[2] }
        "#,
    )
    .unwrap();
    assert_eq!(
        r,
        json!({ "args": ["a1"], "greeting": "hi", "pane": 3, "panes": 7, "json": 2 })
    );
    let log = next(&f, "log");
    assert_eq!(log, json!({ "level": "info", "message": "hello 1" }));
}

#[test]
fn errors_say_where_and_calls_raise() {
    let f = fixture();
    let e = run(&f, "\n\nlocal x = nil\nreturn x.y").unwrap_err();
    assert!(e.contains("init.lua:4:"), "{e}");
    let e = run(&f, "thurm.call('fail')").unwrap_err();
    assert!(e.contains("it failed") && e.contains("init.lua:1:"), "{e}");
    let e = run(&f, "io.popen('ls')").unwrap_err();
    assert!(e.contains("thurm.exec"), "{e}");
    let e = run(&f, "return (").unwrap_err();
    assert!(e.contains("init.lua"), "{e}");
}

#[test]
fn thurm_fail_says_only_what_it_was_given() {
    let f = fixture();
    let e = run(&f, "\n\nthurm.fail('no such file: x.png')").unwrap_err();
    assert_eq!(e, "no such file: x.png");
    // Caught and raised again, it is still the message alone.
    let e = run(&f, "local ok, e = pcall(thurm.fail, 'nope')\nerror(e)").unwrap_err();
    assert_eq!(e, "nope");
    let e = run(&f, "thurm.fail(42)").unwrap_err();
    assert_eq!(e, "42");

    // From an action, after it waited on something.
    let done = f.rt.load(spec(
        1,
        r#"
        local function check(path)
            thurm.exec({ "slowprog" })
            thurm.fail("no such file: " .. path)
        end
        thurm.action{ name = "test.missing", run = function(ctx, args) check(args.path) end }
        "#,
        false,
    ));
    assert_eq!(
        done.recv_timeout(Duration::from_secs(20)).unwrap(),
        Ok(Value::Null)
    );
    f.rt.notice(
        1,
        notice::ACTION_INVOKE,
        json!({ "id": 20, "name": "test.missing", "args": { "path": "x.png" }, "ctx": {} }),
    );
    assert_eq!(
        next(&f, "actions.result"),
        json!({ "id": 20, "error": "no such file: x.png" })
    );
}

#[test]
fn a_runaway_loop_is_stopped() {
    let f = fixture();
    let at = Instant::now();
    let e = run(&f, "while true do end").unwrap_err();
    assert!(e.contains("endless loop"), "{e}");
    assert!(at.elapsed() < Duration::from_secs(15));
}

#[test]
fn actions_run_in_coroutines_that_wait_without_blocking_others() {
    let f = fixture();
    let done = f.rt.load(spec(
        1,
        r#"
        thurm.action{ name = "test.slow", title = "Slow", run = function(ctx, args)
            local r = thurm.exec({ "slowprog" })
            return { out = r.stdout, pane = ctx.pane, n = args.n }
        end }
        thurm.action{ name = "test.fast", run = function() return "fast" end }
        thurm.action{ name = "test.broken", run = function() error("broke") end }
        thurm.action{ name = "test.nested", run = function() return thurm.run("x.y") end }
        "#,
        false,
    ));
    assert_eq!(
        done.recv_timeout(Duration::from_secs(20)).unwrap(),
        Ok(Value::Null)
    );
    let reg = next(&f, "actions.register");
    assert_eq!(reg["actions"][0]["name"], "test.slow");
    assert_eq!(reg["actions"][0]["title"], "Slow");

    f.rt.notice(
        1,
        notice::ACTION_INVOKE,
        json!({ "id": 10, "name": "test.slow", "args": { "n": 5 }, "ctx": { "pane": 4, "depth": 1 } }),
    );
    f.rt.notice(
        1,
        notice::ACTION_INVOKE,
        json!({ "id": 11, "name": "test.fast", "args": null, "ctx": {} }),
    );
    // The fast one answers while the slow one waits on its program.
    assert_eq!(
        next(&f, "actions.result"),
        json!({ "id": 11, "result": "fast" })
    );
    assert_eq!(
        next(&f, "actions.result"),
        json!({ "id": 10, "result": { "out": "ran slowprog", "pane": 4, "n": 5 } })
    );
    f.rt.notice(
        1,
        notice::ACTION_INVOKE,
        json!({ "id": 12, "name": "test.broken", "ctx": {} }),
    );
    let broken = next(&f, "actions.result");
    assert!(
        broken["error"].as_str().unwrap().contains("init.lua:7:"),
        "{broken}"
    );
    // An action run from an action says which invocation it comes from, and how deep it is.
    f.rt.notice(
        1,
        notice::ACTION_INVOKE,
        json!({ "id": 13, "name": "test.nested", "ctx": { "depth": 2 } }),
    );
    let run = next(&f, "actions.run");
    assert_eq!((&run["invocation"], &run["depth"]), (&json!(13), &json!(2)));
}

#[test]
fn handlers_timers_and_sleep() {
    let f = fixture();
    let done = f.rt.load(spec(
        2,
        r#"
        thurm.on("bell", function(ev) thurm.log("bell in", ev.id) end)
        thurm.on("demo.ev", function(ev) error("bad handler") end)
        local n = 0
        local t
        t = thurm.every(0.05, function()
            n = n + 1
            if n == 3 then
                t.cancel()
                thurm.log("ticked", n)
                -- Cancelled, it ticks no more.
                thurm.after(0.2, function() thurm.log("after", n) end)
            end
        end)
        local cancelled = thurm.after(0.05, function() thurm.log("never") end)
        cancelled.cancel()
        local at = os.clock()
        thurm.sleep(0.1)
        thurm.log("slept")
        "#,
        false,
    ));
    let sub = next(&f, "events.subscribe");
    assert_eq!(sub, json!({ "names": ["bell"] }));
    assert_eq!(
        done.recv_timeout(Duration::from_secs(20)).unwrap(),
        Ok(Value::Null)
    );
    f.rt.notice(2, notice::EVENT, json!({ "event": "bell", "id": 5 }));
    f.rt.notice(2, notice::EVENT, json!({ "event": "demo.ev" }));
    let mut logs = Vec::new();
    let mut report = None;
    let deadline = Instant::now() + Duration::from_secs(20);
    while logs.len() < 4 || report.is_none() {
        assert!(Instant::now() < deadline, "{logs:?} {report:?}");
        let Ok((m, p)) = f.rx.recv_timeout(Duration::from_secs(1)) else {
            continue;
        };
        match m.as_str() {
            "log" => logs.push(p["message"].as_str().unwrap().to_owned()),
            "report" => report = Some(p.as_str().unwrap().to_owned()),
            _ => {}
        }
    }
    logs.sort();
    assert_eq!(logs, ["after 3", "bell in 5", "slept", "ticked 3"]);
    assert!(report.unwrap().contains("bad handler"));
}

#[test]
fn waiting_inside_an_own_coroutine_is_refused() {
    let f = fixture();
    let r = run(
        &f,
        r#"
        local co = coroutine.create(function() thurm.sleep(0.01) end)
        local ok, err = coroutine.resume(co)
        return err
        "#,
    )
    .unwrap();
    assert!(r.as_str().unwrap().contains("coroutine of your own"), "{r}");
}

#[test]
fn unloading_drops_a_waiting_plugin() {
    let f = fixture();
    let done = f.rt.load(spec(5, "thurm.sleep(30)", false));
    std::thread::sleep(Duration::from_millis(100));
    f.rt.unload(5);
    let r = done.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(r.unwrap_err().contains("stopped"));
    drop(f.host);
}

#[test]
fn modules_brought_along_are_required() {
    let f = fixture();
    assert_eq!(
        run(&f, "return require('lib.util').twice(21)").unwrap(),
        json!(42)
    );
    let e = run(&f, "require('nope')").unwrap_err();
    assert!(e.contains("nope"), "{e}");
}

/// A plugin that sleeps 0 or sets a timer for now, over and over, still lets the others run,
/// and can be stopped.
#[test]
fn timers_due_at_once_do_not_keep_others_out() {
    let f = fixture();
    let spinner =
        f.rt.load(spec(20, "while true do thurm.sleep(0) end", false));
    let rearm = f.rt.load(spec(
        21,
        "local function again() thurm.after(0, again) end again()",
        false,
    ));
    let done = f.rt.load(spec(
        22,
        "thurm.action{ name = 'test.ping', run = function() return 'pong' end }",
        false,
    ));
    assert_eq!(
        done.recv_timeout(Duration::from_secs(20)).unwrap(),
        Ok(Value::Null)
    );
    f.rt.notice(
        22,
        notice::ACTION_INVOKE,
        json!({ "id": 1, "name": "test.ping", "ctx": {} }),
    );
    assert_eq!(
        next(&f, "actions.result"),
        json!({ "id": 1, "result": "pong" })
    );
    f.rt.unload(20);
    let r = spinner.recv_timeout(Duration::from_secs(20)).unwrap();
    assert!(r.unwrap_err().contains("stopped"));
    f.rt.unload(21);
    drop(rearm);
}

#[test]
fn a_refused_subscription_is_tried_again() {
    let f = fixture();
    // The fake host refuses `events.subscribe` for "bad.*" events.
    run(
        &f,
        r#"
        local ok = pcall(thurm.on, "bad.event", function() end)
        assert(not ok)
        pcall(thurm.on, "bad.event", function() end)
        "#,
    )
    .unwrap();
    let subscribes = f
        .host
        .calls
        .lock()
        .unwrap()
        .iter()
        .filter(|(m, _)| m == "events.subscribe")
        .count();
    assert_eq!(subscribes, 2);
}

#[test]
fn cancelled_timers_leave_the_heap() {
    let f = fixture();
    run(
        &f,
        r#"
        for _ = 1, 2000 do thurm.after(3600, function() end).cancel() end
        thurm.sleep(0)
        "#,
    )
    .unwrap();
    // Asked from the runtime's own thread: how many entries its heap keeps.
    let (tx, rx) = bounded(1);
    f.rt.tx.send(Job::Inspect(tx)).unwrap();
    let (heap, live) = rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(live, 0);
    assert!(heap <= 64, "{heap} timers left in the heap");
}

/// Each waiting call takes a thread: a plugin may have only so many at once.
#[test]
fn waiting_calls_are_bounded() {
    let f = fixture();
    let r = run(
        &f,
        r#"
        local refused
        for i = 1, 100 do
            thurm.after(0, function()
                local ok, err = pcall(thurm.exec, { "slowprog" })
                if not ok then refused = refused or err end
            end)
        end
        thurm.sleep(1)
        return refused
        "#,
    )
    .unwrap();
    assert!(
        r.as_str().unwrap_or_default().contains("waiting already"),
        "{r}"
    );
}

#[test]
fn check_says_whether_code_compiles() {
    assert!(super::check("return 1", "/x/init.lua").is_ok());
    let e = super::check("return (", "/x/init.lua").unwrap_err();
    assert!(e.contains("init.lua"), "{e}");
}

#[test]
fn a_script_has_less_memory_than_a_plugin() {
    let f = fixture();
    let e = run(&f, "local t = {} for i = 1, 1e8 do t[i] = i end").unwrap_err();
    assert!(e.to_lowercase().contains("memory"), "{e}");
}

#[test]
fn json_nulls_round_trip() {
    let f = fixture();
    let r = run(
        &f,
        r#"
        local t = thurm.json.decode('[1,null,3]')
        return { n = #t, null = t[2] == thurm.json.null, back = thurm.json.encode(t) }
        "#,
    )
    .unwrap();
    assert_eq!(r, json!({ "n": 3, "null": true, "back": "[1,null,3]" }));
}

/// In the API's results a null field is missing, while nulls in arrays, at any depth, keep
/// their places.
#[test]
fn api_results_keep_array_nulls_in_place() {
    let f = fixture();
    let r = run(
        &f,
        r#"
        local r = thurm.request("Nulls")
        local inner = r.list[3]
        return { gone = r.gone == nil, n = #r.list, null = r.list[2] == thurm.json.null,
                 inner_gone = inner.gone == nil, deep_n = #inner.deep,
                 deep_null = inner.deep[1] == thurm.json.null, deep = inner.deep[2],
                 back = thurm.json.encode(r.list) }
        "#,
    )
    .unwrap();
    assert_eq!(
        r,
        json!({ "gone": true, "n": 3, "null": true, "inner_gone": true, "deep_n": 2,
                "deep_null": true, "deep": 2, "back": "[1,null,{\"deep\":[null,2]}]" })
    );
}

/// A plugin may have only so many timers set at once; cancelled and fired ones free their
/// places.
#[test]
fn timers_are_bounded() {
    let f = fixture();
    let r = run(
        &f,
        &format!(
            r#"
            local set = {{}}
            for i = 1, {MAX_TIMERS} do set[i] = thurm.after(3600, function() end) end
            local ok, err = pcall(thurm.after, 3600, function() end)
            set[1].cancel()
            local again = pcall(thurm.after, 3600, function() end)
            for _, t in ipairs(set) do t.cancel() end
            return {{ refused = not ok and err:find("too many timers") ~= nil, again = again }}
            "#
        ),
    )
    .unwrap();
    assert_eq!(r, json!({ "refused": true, "again": true }));
}

/// A name the daemon refuses leaves the action that was there with its handler.
#[test]
fn a_refused_action_keeps_the_handler_it_had() {
    let f = fixture();
    let done = f.rt.load(spec(
        30,
        r#"
        thurm.action{ name = "test.keep", run = function() return "old" end }
        local ok = pcall(thurm.call, "fail")
        -- The fake host refuses this registration.
        pcall(thurm.action, { name = "test.keep", title = "refuse", run = function() return "new" end })
        "#,
        false,
    ));
    assert_eq!(
        done.recv_timeout(Duration::from_secs(20)).unwrap(),
        Ok(Value::Null)
    );
    f.rt.notice(
        30,
        notice::ACTION_INVOKE,
        json!({ "id": 7, "name": "test.keep", "ctx": {} }),
    );
    assert_eq!(
        next(&f, "actions.result"),
        json!({ "id": 7, "result": "old" })
    );
}

/// While the runtime is busy, notices past the limit wait in the sender rather than pile up.
#[test]
fn notices_back_up_in_the_sender() {
    let f = fixture();
    let busy = f.rt.load(spec(5, "thurm.ui.toast('stall')", true));
    std::thread::sleep(Duration::from_millis(100));
    std::thread::scope(|s| {
        let sender = s.spawn(|| {
            for _ in 0..MAX_NOTICES + 10 {
                f.rt.notice(77, notice::EVENT, json!({}));
            }
        });
        std::thread::sleep(Duration::from_millis(300));
        assert!(!sender.is_finished());
        assert_eq!(f.rt.notices.load(Ordering::Acquire), MAX_NOTICES);
        sender.join().unwrap();
    });
    busy.recv_timeout(Duration::from_secs(20)).unwrap().unwrap();
}

/// A FIFO (or device) is not opened: that could hold up every plugin. Regular files are.
#[test]
fn only_regular_files_are_opened() {
    let dir = std::env::temp_dir().join(format!("thurm-lua-fifo-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let fifo = dir.join("pipe.lua");
    assert!(
        std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap()
            .success()
    );
    std::fs::write(dir.join("plain.lua"), "return 42").unwrap();
    std::fs::write(dir.join("run.lua"), "#!/usr/bin/env lua\nreturn 'ran'").unwrap();
    let f = fixture();
    let mut s = spec(
        8,
        &format!(
            r#"
            local dir = {dir:?}
            local f, why = io.open(dir .. "/pipe.lua")
            local lf, lwhy = loadfile(dir .. "/pipe.lua")
            local req_ok, req_err = pcall(require, "pipe")
            local plain = io.open(dir .. "/plain.lua"):read("a")
            local new = assert(io.open(dir .. "/new.txt", "w")) new:write("x") new:close()
            local more = assert(io.open(dir .. "/new.txt", "a")) more:write("y") more:close()
            local written = io.open(dir .. "/new.txt"):read("a")
            local count = 0
            for _ in io.lines(dir .. "/plain.lua") do count = count + 1 end
            local missing, mwhy = io.open(dir .. "/nope.txt")
            return {{ f = f == nil, why = why, lf = lf == nil, lwhy = lwhy,
                      req = not req_ok and tostring(req_err):find("not a regular file") ~= nil,
                      plain = plain, mod = require("plain"),
                      stdin = not pcall(io.read), lines = not pcall(io.lines),
                      written = written, count = count, missing = missing == nil,
                      mwhy = mwhy:find("No such file") ~= nil, shebang = dofile(dir .. "/run.lua") }}
            "#,
            dir = dir.display().to_string()
        ),
        true,
    );
    s.dir = Some(dir.clone());
    let r =
        f.rt.load(s)
            .recv_timeout(Duration::from_secs(20))
            .expect("script did not end")
            .unwrap();
    let not_regular = format!("{}: not a regular file", fifo.display());
    assert_eq!(
        r,
        json!({ "f": true, "why": not_regular, "lf": true, "lwhy": not_regular, "req": true,
                "plain": "return 42", "mod": 42, "stdin": true, "lines": true,
                "written": "xy", "count": 1, "missing": true, "mwhy": true, "shebang": "ran" })
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn ports_and_forwards() {
    let f = fixture();
    let r = run(
        &f,
        r#"
        local ports, complete = thurm.ports(3)
        local none, none_complete = thurm.ports(8)
        local fw = thurm.forward.open("devbox", 5173, { browse = true })
        local plain = thurm.forward.open("devbox", 8080)
        return {
            port = ports[1].port, command = ports[1].command, complete = complete,
            none = #none, none_complete = none_complete, all = thurm.ports()[1].pane,
            url = fw.url, new = fw.new, plain_new = plain.new,
            closed = thurm.forward.close(fw.id).id, listed = thurm.forward.list()[1].host,
        }
        "#,
    )
    .unwrap();
    assert_eq!(
        r,
        json!({
            "port": 5173, "command": "vite", "complete": false, "none": 0, "none_complete": false,
            "all": 3, "url": "http://localhost:5174/", "new": true, "plain_new": false,
            "closed": 4, "listed": "devbox",
        })
    );
    assert_eq!(
        next(&f, "forwards.open"),
        json!({ "host": "devbox", "port": 5173, "browse": true })
    );
    let e = run(&f, "thurm.forward.open('devbox', '5173')").unwrap_err();
    assert!(e.contains("usage: thurm.forward.open"), "{e}");
    let e = run(&f, "thurm.forward.open('devbox', 5173, true)").unwrap_err();
    assert!(e.contains("usage: thurm.forward.open"), "{e}");
    // A pane that is not one is refused, not taken for every pane.
    for bad in ["-1", "'3'", "1.5"] {
        let e = run(&f, &format!("return thurm.ports({bad})")).unwrap_err();
        assert!(e.contains("usage: thurm.ports"), "{bad}: {e}");
    }
}

/// The example dev-server plugin opens servers that start, never ones that were running: this
/// Mac's when it loads, nor a remote host's listed as `initial` when the app connects to it,
/// however late that is.
#[test]
fn the_dev_server_example_opens_only_new_servers() {
    let f = fixture();
    let mut s = spec(
        5,
        include_str!("../../../examples/plugins/dev-server/init.lua"),
        false,
    );
    s.settings = json!({ "retry_seconds": 0.2 });
    let done = f.rt.load(s);
    assert_eq!(
        done.recv_timeout(Duration::from_secs(20)).unwrap(),
        Ok(Value::Null)
    );
    let vite = |port: u16| json!({ "port": port, "address": "127.0.0.1", "pid": 9, "command": "node_modules/.bin/vite" });
    let event = |payload: Value| f.rt.notice(5, notice::EVENT, payload);
    let ports = |host: Option<&str>, id: u64, list: &[u16], complete: bool, initial: bool| {
        let mut ev = json!({ "event": "ports_changed", "id": id, "complete": complete,
                             "ports": list.iter().map(|&p| vite(p)).collect::<Vec<_>>() });
        if let Some(h) = host {
            ev["host"] = h.into();
        }
        if initial {
            ev["initial"] = true.into();
        }
        event(ev);
    };
    // The lists the subscription brings: the server this Mac had at load, and one that
    // started between that read and the subscription, which is news.
    ports(None, 3, &[4000], true, true);
    ports(None, 5, &[4002], true, true);
    // A host the app connects to after the plugin has long been running.
    std::thread::sleep(Duration::from_millis(3500));
    ports(Some("devbox"), 1, &[5173], true, true);
    // Then servers start: one more on the host, one more here, one on a host connected before.
    ports(Some("devbox"), 1, &[5173, 5174], true, false);
    ports(None, 3, &[4000, 4001], true, false);
    ports(Some("other"), 2, &[3000], true, false);
    // Not a dev server.
    event(json!({ "event": "ports_changed", "id": 4, "complete": true,
                  "ports": [{ "port": 22, "address": "0.0.0.0", "pid": 1, "command": "sshd" }] }));
    // A read that missed some processes leaves out 4000, which still runs: it does not open
    // again when a complete list has it.
    ports(None, 3, &[4001], false, false);
    ports(None, 3, &[4000, 4001], true, false);
    // The pane read in part at load stays incomplete (a process this user cannot read): a
    // server that shows up meanwhile listens for sure, and opens.
    ports(None, 6, &[4300], false, false);
    // The pane read in part at load: its first complete list says what ran, opening nothing.
    ports(None, 6, &[4100], true, false);
    // The app lost devbox: its lists go; what it lists as the app connects again runs already.
    event(
        json!({ "event": "ports_changed", "host": "devbox", "id": 1, "ports": [],
                  "complete": false, "gone": true }),
    );
    ports(Some("devbox"), 1, &[5173, 5174], true, true);
    // A host the app connects to whose first read missed a server: its first complete list
    // has it, and it ran already.
    ports(Some("nas"), 7, &[], false, true);
    ports(Some("nas"), 7, &[8080], true, false);
    // A server listening on every address, as macOS says it: a dev server too.
    event(json!({ "event": "ports_changed", "id": 8, "complete": true,
                  "ports": [{ "port": 4200, "address": "*", "pid": 9, "command": "node_modules/.bin/vite" }] }));
    // A forward that fails once (the host's tunnel down a moment) is tried again while listed.
    ports(Some("flaky"), 9, &[7000], true, false);
    // A forward that fails, then its server stops and starts again before the try again: the
    // restart opens it, and the earlier try does not open it a second time.
    let wait_flag = |flag: &std::sync::atomic::AtomicUsize| {
        let deadline = Instant::now() + Duration::from_secs(5);
        while flag.load(std::sync::atomic::Ordering::SeqCst) == 0 {
            assert!(Instant::now() < deadline, "timed out waiting for flaky forward attempt");
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    ports(Some("flaky2"), 10, &[7100], true, false);
    wait_flag(&f.host.flaky2);
    ports(Some("flaky2"), 10, &[], true, false);
    ports(Some("flaky2"), 10, &[7100], true, false);
    // A forward that fails, then the app loses the host and connects again, the server running
    // already: the earlier try does not open it.
    ports(Some("flaky3"), 11, &[7200], true, false);
    wait_flag(&f.host.flaky3);
    event(
        json!({ "event": "ports_changed", "host": "flaky3", "id": 11, "ports": [],
                  "complete": false, "gone": true }),
    );
    ports(Some("flaky3"), 11, &[7200], true, true);
    // 4000 really stops (a complete list) and starts again: news.
    ports(None, 3, &[4001], true, false);
    ports(None, 3, &[4000, 4001], true, false);
    event(json!({ "event": "bell", "id": 0 }));
    let opened = |f: &Fixture| -> Vec<Value> {
        f.host
            .calls
            .lock()
            .unwrap()
            .iter()
            .filter_map(|(m, p)| match m.as_str() {
                "forwards.open" => Some(json!([p["host"], p["port"], p["browse"]])),
                "exec" => Some(p["argv"].clone()),
                _ => None,
            })
            .collect()
    };
    // Each event's handler runs on its own and waits on its calls: opens of different servers
    // may reach the host in either order. What counts is which open, and how many times.
    let sorted = |mut v: Vec<Value>| {
        v.sort_by_key(|x| x.to_string());
        v
    };
    let want = vec![
        json!(["open", "http://localhost:4002/"]),
        json!(["devbox", 5174, true]),
        json!(["open", "http://localhost:4001/"]),
        json!(["other", 3000, true]),
        json!(["open", "http://localhost:4300/"]),
        json!(["open", "http://localhost:4200/"]),
        json!(["flaky", 7000, true]),
        json!(["flaky2", 7100, true]),
        json!(["flaky2", 7100, true]),
        json!(["flaky3", 7200, true]),
        json!(["open", "http://localhost:4000/"]),
        json!(["flaky", 7000, true]),
    ];
    let deadline = Instant::now() + Duration::from_secs(20);
    while opened(&f).len() < want.len() {
        assert!(Instant::now() < deadline, "{:?}", opened(&f));
        std::thread::sleep(Duration::from_millis(50));
    }
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(sorted(opened(&f)), sorted(want));
}

/// A server the dev-server example cannot open in the browser is warned of, not taken as opened.
#[test]
fn the_dev_server_example_warns_of_a_server_it_cannot_open() {
    let f = fixture();
    assert_eq!(
        f.rt.load(spec(
            7,
            include_str!("../../../examples/plugins/dev-server/init.lua"),
            false,
        ))
        .recv_timeout(Duration::from_secs(20))
        .unwrap(),
        Ok(Value::Null)
    );
    f.rt.notice(
        7,
        notice::EVENT,
        json!({ "event": "ports_changed", "id": 9, "complete": true,
            "ports": [{ "port": 4999, "address": "127.0.0.1", "pid": 9, "command": "vite" }] }),
    );
    let warned = next(&f, "log");
    assert_eq!(warned["level"], "warn", "{warned}");
    let message = warned["message"].as_str().unwrap();
    assert!(
        message.contains("http://localhost:4999/") && message.contains("no application"),
        "{warned}"
    );
}

/// The dev-server example takes `commands` as a list, or one program as a string, and warns of
/// anything else rather than match nothing.
#[test]
fn the_dev_server_example_takes_one_command_as_a_string() {
    let f = fixture();
    let event = json!({ "event": "ports_changed", "id": 9, "complete": true,
        "ports": [{ "port": 4400, "address": "127.0.0.1", "pid": 9, "command": "astro dev" }] });
    let mut s = spec(
        7,
        include_str!("../../../examples/plugins/dev-server/init.lua"),
        false,
    );
    s.settings = json!({ "commands": "astro" });
    assert_eq!(
        f.rt.load(s).recv_timeout(Duration::from_secs(20)).unwrap(),
        Ok(Value::Null)
    );
    f.rt.notice(7, notice::EVENT, event.clone());
    assert_eq!(
        next(&f, "exec")["argv"],
        json!(["open", "http://localhost:4400/"])
    );

    let mut s = spec(
        8,
        include_str!("../../../examples/plugins/dev-server/init.lua"),
        false,
    );
    s.settings = json!({ "commands": 5 });
    assert_eq!(
        f.rt.load(s).recv_timeout(Duration::from_secs(20)).unwrap(),
        Ok(Value::Null)
    );
    let warned = next(&f, "log");
    assert_eq!(warned["level"], "warn", "{warned}");
    assert!(
        warned["message"].as_str().unwrap().contains("commands"),
        "{warned}"
    );
}

#[test]
fn extreme_timer_durations_do_not_crash_shared_runtime() {
    let f = fixture();
    // Background plugin sleeping for a huge duration (must clamp instead of panicking on Instant + Duration).
    let sleeper = f.rt.load(spec(10, "thurm.sleep(1e11)", false));
    std::thread::sleep(Duration::from_millis(50));

    let r = run(
        &f,
        r#"
        local t1 = thurm.after(1e11, function() end)
        local t2 = thurm.after(math.huge, function() end)
        local fired = false
        local t3 = thurm.after(0/0, function() fired = true end)
        thurm.sleep(0/0)
        thurm.sleep(-math.huge)
        thurm.sleep(0.02)
        t1.cancel()
        t2.cancel()
        t3.cancel()
        return { alive = true, fired = fired }
        "#,
    )
    .unwrap();
    assert_eq!(r, json!({ "alive": true, "fired": true }));
    f.rt.unload(10);
    let _ = sleeper.recv_timeout(Duration::from_secs(5));
}

#[test]
fn io_open_handles_errors_without_leaking_fds_and_no_close_fd() {
    use std::io::Read;
    use std::os::unix::net::UnixStream;

    // Direct RAII check on RegularFile: :close(), <close> on error, and Drop close OwnedFd immediately.
    let (mut r1, w1) = UnixStream::pair().unwrap();
    let (mut r2, w2) = UnixStream::pair().unwrap();
    let (mut r3, w3) = UnixStream::pair().unwrap();
    {
        let lua = Lua::new();
        let ud1 = lua.create_userdata(RegularFile(Some(w1.into()))).unwrap();
        let ud2 = lua.create_userdata(RegularFile(Some(w2.into()))).unwrap();
        let ud3 = lua.create_userdata(RegularFile(Some(w3.into()))).unwrap();
        lua.globals().set("h1", ud1).unwrap();
        lua.globals().set("h2", ud2).unwrap();
        lua.globals().set("h3", ud3).unwrap();
        let p: String = lua.load("return h1:path()").eval().unwrap();
        assert!(!p.is_empty());
        lua.load("h1:close()").exec().unwrap();
        let mut buf = [0u8; 4];
        assert_eq!(r1.read(&mut buf).unwrap(), 0, ":close() must close OwnedFd");

        // Lua 5.4 <close> deterministically invokes MetaMethod::Close even when an error is raised.
        let ok: bool = lua
            .load("return pcall(function() local g <close> = h3; error('boom') end)")
            .eval()
            .unwrap();
        assert!(!ok);
        assert_eq!(
            r3.read(&mut buf).unwrap(),
            0,
            "<close> must close OwnedFd on error unwind"
        );
    }
    let mut buf = [0u8; 4];
    assert_eq!(r2.read(&mut buf).unwrap(), 0, "Drop must close OwnedFd");

    // Through the Lua runtime: verify P.close_fd is gone and repeated io.open errors never leak FDs.
    let dir = std::env::temp_dir().join(format!("thurm-lua-fdleak-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("sample.txt");
    std::fs::write(&file, "ok").unwrap();

    let f = fixture();
    // Verify primitives table does not expose close_fd at all.
    let eng = Engine::new(
        f.host.clone(),
        f.rt.tx.clone(),
        Arc::new(AtomicUsize::new(0)),
    );
    let lua = Lua::new();
    let shared = Rc::new(RefCell::new(Shared::default()));
    let prims = eng.primitives(&lua, &spec(98, "", true), &shared).unwrap();
    assert!(
        prims.get::<mlua::Value>("close_fd").unwrap().is_nil(),
        "P.close_fd must be removed"
    );

    let r = run(
        &f,
        &format!(
            r#"
            local dir = {dir:?}
            local file = {file:?}
            -- "rb+" passes open_regular's mode check (`replace('b', "") == "r+"`) then raises in
            -- Lua's io_open; pcall + handle:close() must close the handle FD every time.
            for _ = 1, 500 do
                local ok = pcall(io.open, file, "rb+")
                assert(not ok)
            end
            local d, dwhy = io.open(dir, "r")
            local bad, bwhy = io.open(file, "invalid")
            local num_ok = pcall(io.open, file, 123)
            local fh = assert(io.open(file, "r"))
            local content = fh:read("a")
            fh:close()
            return {{
                dir_rejected = d == nil and tostring(dwhy):find("not a regular file") ~= nil,
                bad_rejected = bad == nil and tostring(bwhy):find("invalid mode") ~= nil,
                num_rejected = not num_ok,
                content = content,
            }}
            "#,
            dir = dir.display().to_string(),
            file = file.display().to_string(),
        ),
    )
    .unwrap();
    assert_eq!(
        r,
        json!({
            "dir_rejected": true,
            "bad_rejected": true,
            "num_rejected": true,
            "content": "ok",
        })
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn cross_coroutine_ticket_hijack_is_rejected() {
    let f = fixture();
    let done = f.rt.load(spec(
        50,
        r#"
        thurm.action{ name = "test.slow_wait", run = function()
            local r = thurm.exec({ "slowprog" })
            return r.stdout
        end }
        thurm.action{ name = "test.hijack", run = function()
            for ticket = 1, 200 do
                coroutine.yield(ticket)
            end
            return "escaped"
        end }
        "#,
        false,
    ));
    assert_eq!(
        done.recv_timeout(Duration::from_secs(20)).unwrap(),
        Ok(Value::Null)
    );

    // Coroutine A starts waiting on a slow exec call.
    f.rt.notice(
        50,
        notice::ACTION_INVOKE,
        json!({ "id": 100, "name": "test.slow_wait", "ctx": {} }),
    );
    std::thread::sleep(Duration::from_millis(30));

    // Coroutine B sweeps candidate tickets trying to yield into A's waiting slot.
    f.rt.notice(
        50,
        notice::ACTION_INVOKE,
        json!({ "id": 101, "name": "test.hijack", "ctx": {} }),
    );

    let mut answers = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(20);
    while answers.len() < 2 {
        assert!(Instant::now() < deadline);
        let p = next(&f, "actions.result");
        answers.push(p);
    }
    let hijack = answers.iter().find(|a| a["id"] == 101).unwrap();
    let slow = answers.iter().find(|a| a["id"] == 100).unwrap();
    assert!(
        hijack["error"]
            .as_str()
            .unwrap_or_default()
            .contains("coroutine.yield outside a coroutine of your own"),
        "{hijack}"
    );
    assert_eq!(slow["result"], json!("ran slowprog"), "{slow}");
}

#[test]
fn action_keywords_and_unaction_remove_handler() {
    let f = fixture();
    let done = f.rt.load(spec(
        51,
        r#"
        thurm.action{
            name = "leaf.open",
            title = "Open Document",
            keywords = "pdf markdown epub",
            run = function() return "opened" end,
        }
        thurm.action{
            name = "leaf.play",
            title = "Read Aloud",
            keywords = { "tts", "voice" },
            run = function() return "playing" end,
        }
        thurm.action{
            name = "leaf.stop",
            run = function() return "stopped" end,
        }
        "#,
        false,
    ));
    assert_eq!(
        done.recv_timeout(Duration::from_secs(20)).unwrap(),
        Ok(Value::Null)
    );

    let calls = f.host.calls.lock().unwrap().clone();
    let open_reg = calls
        .iter()
        .find(|(m, p)| m == "actions.register" && p["actions"][0]["name"] == "leaf.open")
        .unwrap();
    assert_eq!(
        open_reg.1["actions"][0]["keywords"],
        json!(["pdf", "markdown", "epub"])
    );
    let play_reg = calls
        .iter()
        .find(|(m, p)| m == "actions.register" && p["actions"][0]["name"] == "leaf.play")
        .unwrap();
    assert_eq!(
        play_reg.1["actions"][0]["keywords"],
        json!(["tts", "voice"])
    );

    // Unregistering via a plugin action drops both the daemon registration and the Lua closure.
    let done = f.rt.load(spec(
        52,
        r#"
        thurm.action{
            name = "leaf.cleanup",
            run = function()
                thurm.unaction("leaf.open")
                thurm.unaction({ "leaf.play", "leaf.stop" })
                return true
            end,
        }
        "#,
        false,
    ));
    assert_eq!(
        done.recv_timeout(Duration::from_secs(20)).unwrap(),
        Ok(Value::Null)
    );
    f.rt.notice(
        52,
        notice::ACTION_INVOKE,
        json!({ "id": 1, "name": "leaf.cleanup", "ctx": {} }),
    );
    let res = next(&f, "actions.result");
    assert_eq!(res["result"], json!(true), "{res}");

    let calls = f.host.calls.lock().unwrap().clone();
    let unregs: Vec<&Value> = calls
        .iter()
        .filter(|(m, _)| m == "actions.unregister")
        .map(|(_, p)| p)
        .collect();
    assert_eq!(
        unregs,
        vec![
            &json!({ "names": ["leaf.open"] }),
            &json!({ "names": ["leaf.play", "leaf.stop"] }),
        ]
    );

    // Unregistering an action owned by the same instance removes its Lua handler too.
    let done = f.rt.load(spec(
        53,
        r#"
        thurm.action{
            name = "leaf.temp",
            run = function()
                thurm.unaction("leaf.temp")
                return "once"
            end,
        }
        "#,
        false,
    ));
    assert_eq!(
        done.recv_timeout(Duration::from_secs(20)).unwrap(),
        Ok(Value::Null)
    );
    f.rt.notice(
        53,
        notice::ACTION_INVOKE,
        json!({ "id": 2, "name": "leaf.temp", "ctx": {} }),
    );
    let first = next(&f, "actions.result");
    assert_eq!(first["result"], json!("once"), "{first}");
    f.rt.notice(
        53,
        notice::ACTION_INVOKE,
        json!({ "id": 3, "name": "leaf.temp", "ctx": {} }),
    );
    let second = next(&f, "actions.result");
    assert!(second["error"].as_str().is_some(), "{second}");
}

#[test]
fn ui_pick_supports_allow_other_and_search_text() {
    let f = fixture();
    let done = f.rt.load(spec(
        54,
        r#"
        local picked, idx = thurm.ui.pick{
            title = "pick_item",
            items = {
                { title = "a.pdf", detail = "10%", search_text = "/tmp/a.pdf" },
                { title = "b.md", detail = "20%", search_text = "/tmp/b.md" },
            },
            allow_other = true,
        }
        local typed, typed_idx = thurm.ui.pick{
            title = "pick_text",
            items = {},
            allow_other = true,
        }
        local typed_nil_items, typed_nil_idx = thurm.ui.pick{
            title = "pick_text",
            allow_other = true,
        }
        local cancelled = thurm.ui.pick{
            title = "pick_cancel",
            allow_other = true,
        }
        local empty_without_allow = thurm.ui.pick{
            title = "pick_text",
            items = {},
        }
        return {
            picked = picked and picked.title,
            idx = idx,
            typed = typed,
            typed_idx_nil = typed_idx == nil,
            typed_nil_items = typed_nil_items,
            typed_nil_idx_nil = typed_nil_idx == nil,
            cancelled_nil = cancelled == nil,
            empty_nil = empty_without_allow == nil,
        }
        "#,
        true,
    ));
    let r = done.recv_timeout(Duration::from_secs(20)).unwrap().unwrap();
    assert_eq!(
        r,
        json!({
            "picked": "b.md",
            "idx": 2,
            "typed": "https://example.com",
            "typed_idx_nil": true,
            "typed_nil_items": "https://example.com",
            "typed_nil_idx_nil": true,
            "cancelled_nil": true,
            "empty_nil": true,
        })
    );
    let calls = f.host.calls.lock().unwrap().clone();
    let picks: Vec<&Value> = calls
        .iter()
        .filter(|(m, _)| m == "ui.pick")
        .map(|(_, p)| p)
        .collect();
    assert_eq!(picks.len(), 4);
    assert_eq!(picks[0]["allow_other"], json!(true));
    assert_eq!(picks[0]["items"][0]["search_text"], json!("/tmp/a.pdf"));
    // Empty items with allow_other omits `items` rather than sending an empty JSON object.
    assert!(picks[1].get("items").is_none(), "{}", picks[1]);
    assert!(picks[2].get("items").is_none(), "{}", picks[2]);
}

#[test]
fn the_leaf_example_manages_dynamic_actions_and_pickers() {
    struct LeafHost {
        calls: Mutex<Vec<(String, Value)>>,
        events: Sender<(String, Value)>,
        next_pane: std::sync::atomic::AtomicU64,
        pick_step: std::sync::atomic::AtomicUsize,
    }

    impl Host for LeafHost {
        fn call(&self, _instance: u64, method: &str, params: Value) -> Result<Value, String> {
            self.calls
                .lock()
                .unwrap()
                .push((method.to_owned(), params.clone()));
            let _ = self.events.send((method.to_owned(), params.clone()));
            match method {
                "exec" => {
                    let argv = params["argv"].as_array().cloned().unwrap_or_default();
                    let args: Vec<&str> = argv.iter().filter_map(Value::as_str).collect();
                    match args.as_slice() {
                        ["leaf", "ui"] => {
                            Ok(json!({ "ok": true, "stdout": "classic\n", "stderr": "" }))
                        }
                        ["leaf", "ui", "toggle"] => {
                            Ok(json!({ "ok": true, "stdout": "Dither UI on.\n", "stderr": "" }))
                        }
                        ["leaf", "open", "--list", "/work", "--recent"] => Ok(json!({
                            "ok": true,
                            "stdout": serde_json::to_string(&json!({
                                "kind": "folder",
                                "dir": "/work",
                                "title": "/work",
                                "items": [
                                    { "id": "dir:/work/docs", "title": "docs/", "subtitle": "/work/docs", "detail": "" },
                                    { "id": "open:/work/a.pdf", "title": "a.pdf", "subtitle": "/work/a.pdf", "detail": "25%" }
                                ]
                            })).unwrap(),
                            "stderr": ""
                        })),
                        ["leaf", "open", "--list", "/work/docs"] => Ok(json!({
                            "ok": true,
                            "stdout": serde_json::to_string(&json!({
                                "kind": "folder",
                                "dir": "/work/docs",
                                "title": "/work/docs",
                                "items": []
                            })).unwrap(),
                            "stderr": ""
                        })),
                        _ => Ok(json!({ "ok": true, "stdout": "", "stderr": "" })),
                    }
                }
                "ui.pick" => {
                    // First pick descends into docs/, second submits a free-text URL via allow_other.
                    let step = self
                        .pick_step
                        .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    if step == 0 {
                        Ok(json!({ "index": 0, "id": 1 }))
                    } else {
                        Ok(json!({ "text": "https://example.com/article" }))
                    }
                }
                "panes.open" => {
                    let id = self
                        .next_pane
                        .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    Ok(json!({ "pane": id, "shown": true }))
                }
                "request" => {
                    let req = &params["request"];
                    if req == "ListPanes" {
                        Ok(json!({ "Panes": [] }))
                    } else if let Some(pane) = req.get("PaneInfo").and_then(|v| v["pane"].as_u64())
                    {
                        match pane {
                            // Idle shell pane -> floats over exact cells.
                            1 => Ok(json!({ "PaneInfo": {
                                "id": 1, "cwd": "/work", "alive": true, "at_prompt": true,
                                "foreground": { "pid": 10, "name": "zsh", "argv": ["zsh"] },
                                "size": { "cols": 100, "rows": 30, "cell_width": 8, "cell_height": 16 },
                                "programs": []
                            } })),
                            // Busy editor pane -> splits right.
                            2 => Ok(json!({ "PaneInfo": {
                                "id": 2, "cwd": "/work", "alive": true, "at_prompt": false,
                                "foreground": { "pid": 20, "name": "nvim", "argv": ["nvim"] },
                                "size": { "cols": 100, "rows": 30, "cell_width": 8, "cell_height": 16 },
                                "programs": []
                            } })),
                            // Active Leaf document reader pane.
                            3 => Ok(json!({ "PaneInfo": {
                                "id": 3, "cwd": "/work", "alive": true, "at_prompt": false,
                                "foreground": { "pid": 30, "name": "leaf", "argv": ["leaf", "open", "a.pdf"] },
                                "size": { "cols": 100, "rows": 30, "cell_width": 8, "cell_height": 16 },
                                "programs": [{ "id": "leaf/reader", "state": "idle", "app": "leaf" }]
                            } })),
                            _ => Err("no such pane".into()),
                        }
                    } else {
                        Ok(Value::Null)
                    }
                }
                _ => Ok(Value::Null),
            }
        }

        fn report(&self, _instance: u64, error: &str) {
            let _ = self
                .events
                .send(("report".into(), Value::String(error.into())));
        }
    }

    let (tx, rx) = unbounded();
    let host = Arc::new(LeafHost {
        calls: Mutex::new(Vec::new()),
        events: tx,
        next_pane: std::sync::atomic::AtomicU64::new(10),
        pick_step: std::sync::atomic::AtomicUsize::new(0),
    });
    let rt = Runtime::start(host.clone()).unwrap();
    let next_ev = |method: &str| {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let (m, p) = rx.recv_deadline(deadline).expect(method);
            if m == method {
                return p;
            }
        }
    };

    assert_eq!(
        rt.load(spec(
            60,
            include_str!("../../../examples/plugins/leaf/init.lua"),
            false,
        ))
        .recv_timeout(Duration::from_secs(20))
        .unwrap(),
        Ok(Value::Null)
    );

    // 1. leaf.open browses folder, then accepts a free-text URL via allow_other and floats over idle shell.
    rt.notice(
        60,
        notice::ACTION_INVOKE,
        json!({ "id": 1, "name": "leaf.open", "ctx": { "pane": 1 } }),
    );
    let opened = next_ev("panes.open");
    assert_eq!(
        opened["command"],
        json!(["leaf", "open", "https://example.com/article"])
    );
    assert_eq!(opened["float"], json!(true));
    assert_eq!(
        opened["cells"],
        json!({ "cols": 100, "rows": 30, "col": 0, "row": 0 })
    );
    let res = next_ev("actions.result");
    assert_eq!(res["id"], json!(1));
    assert!(res.get("error").is_none(), "{res}");

    // 2. leaf.diff on a busy pane (nvim) splits right instead of floating over it.
    rt.notice(
        60,
        notice::ACTION_INVOKE,
        json!({ "id": 2, "name": "leaf.diff", "ctx": { "pane": 2 } }),
    );
    let split = next_ev("panes.open");
    assert_eq!(split["command"], json!(["leaf", "diff"]));
    assert_eq!(split["split"], json!("right"));
    assert_eq!(split["target"], json!(2));
    let res = next_ev("actions.result");
    assert_eq!(res["id"], json!(2));
    assert!(res.get("error").is_none(), "{res}");

    // 3. OSC 7501 pane_changed with leaf/reader dynamically registers ask + reading actions and binds ask_key.
    rt.notice(
        60,
        notice::EVENT,
        json!({
            "event": "pane_changed",
            "pane": {
                "id": 3, "alive": true,
                "foreground": { "pid": 30, "name": "leaf", "argv": ["leaf"] },
                "programs": [{ "id": "leaf/reader", "state": "idle", "app": "leaf" }]
            }
        }),
    );
    let bound = next_ev("keys.bind");
    assert_eq!(bound["action"], json!("leaf.ask"));
    assert_eq!(bound["key"], json!("cmd+shift+a"));

    // 4. leaf.play sends F12 + "play\r" to pane 3.
    rt.notice(
        60,
        notice::ACTION_INVOKE,
        json!({ "id": 3, "name": "leaf.play", "ctx": { "pane": 3 } }),
    );
    let res = next_ev("actions.result");
    assert_eq!(res["id"], json!(3));
    assert!(res.get("error").is_none(), "{res}");
    let sent_input = host.calls.lock().unwrap().iter().any(|(m, p)| {
        m == "request"
            && p["request"]["Input"]["pane"] == json!(3)
            && p["request"]["Input"]["data"]
                == json!(
                    b"\x1b[24~play\r"
                        .iter()
                        .map(|&b| b as u64)
                        .collect::<Vec<_>>()
                )
    });
    assert!(sent_input, "expected F12 play command sent to pane 3");

    // 5. Closing the reader pane unregisters ask + reading actions and unbinds ask_key.
    rt.notice(
        60,
        notice::EVENT,
        json!({ "event": "pane_closed", "id": 3 }),
    );
    let unbound = next_ev("keys.unbind");
    assert_eq!(unbound["key"], json!("cmd+shift+a"));
    let unreg1 = next_ev("actions.unregister");
    let unreg2 = next_ev("actions.unregister");
    assert_eq!(unreg1["names"], json!(["leaf.ask"]));
    assert!(
        unreg2["names"]
            .as_array()
            .unwrap()
            .contains(&json!("leaf.play"))
    );

    // 6. leaf.ui toggles title live from Off to ✓ without reload.
    rt.notice(
        60,
        notice::ACTION_INVOKE,
        json!({ "id": 4, "name": "leaf.ui", "ctx": {} }),
    );
    let rereg = next_ev("actions.register");
    assert_eq!(rereg["actions"][0]["name"], json!("leaf.ui"));
    assert_eq!(rereg["actions"][0]["title"], json!("Dither UI ✓"));
    let res = next_ev("actions.result");
    assert_eq!(res["result"], json!("dither"));
}

#[test]
fn leaf_plugin_stays_quiet_when_leaf_binary_is_missing_and_activates_lazily() {
    struct MissingLeafHost {
        calls: Mutex<Vec<(String, Value)>>,
        events: crossbeam_channel::Sender<(String, Value)>,
    }

    impl Host for MissingLeafHost {
        fn call(&self, _instance: u64, method: &str, params: Value) -> Result<Value, String> {
            self.calls
                .lock()
                .unwrap()
                .push((method.to_owned(), params.clone()));
            let _ = self.events.send((method.to_owned(), params.clone()));
            match method {
                "exec" => Ok(json!({
                    "ok": false,
                    "code": 127,
                    "stdout": "",
                    "stderr": "sh: leaf: command not found\n",
                    "timed_out": false,
                })),
                "request" if params["request"] == json!("ListPanes") => Ok(json!({ "Panes": [] })),
                _ => Ok(Value::Null),
            }
        }

        fn report(&self, _instance: u64, error: &str) {
            panic!("unexpected plugin error: {error}");
        }
    }

    let (ev_tx, ev_rx) = unbounded();
    let host = Arc::new(MissingLeafHost {
        calls: Mutex::new(Vec::new()),
        events: ev_tx,
    });
    let rt = Runtime::start(host.clone()).unwrap();
    let done = rt.load(Spec {
        instance: 61,
        name: "leaf".into(),
        source: include_str!("../../../examples/plugins/leaf/init.lua").into(),
        file: "bundled:leaf.lua".into(),
        dir: None,
        modules: Default::default(),
        settings: json!({ "keys": { "open": "cmd+shift+o" } }),
        args: Vec::new(),
        pane: None,
        log: None,
        script: false,
    });
    assert_eq!(done.recv_timeout(Duration::from_secs(5)).unwrap(), Ok(Value::Null));

    // When `leaf` is not installed, zero actions or bindings are registered.
    {
        let calls = host.calls.lock().unwrap();
        assert!(
            calls.iter().all(|(m, _)| m != "actions.register"),
            "missing leaf should register no actions: {calls:?}"
        );
        assert!(
            calls.iter().all(|(m, _)| m != "keys.bind"),
            "missing leaf should bind no keys: {calls:?}"
        );
    }

    // If the user later launches Leaf in a pane, OSC 7501 activates the plugin lazily.
    rt.notice(
        61,
        notice::EVENT,
        json!({
            "event": "pane_changed",
            "pane": {
                "id": 9, "alive": true,
                "foreground": { "pid": 90, "name": "leaf", "argv": ["leaf"] },
                "programs": [{ "id": "leaf/reader", "state": "idle", "app": "leaf" }]
            }
        }),
    );

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut saw_open = false;
    let mut saw_ask_bind = false;
    while Instant::now() < deadline && !(saw_open && saw_ask_bind) {
        if let Ok((m, p)) = ev_rx.recv_timeout(Duration::from_millis(200)) {
            if m == "actions.register" && p["actions"][0]["name"] == json!("leaf.open") {
                saw_open = true;
            }
            if m == "keys.bind" && p["action"] == json!("leaf.ask") {
                saw_ask_bind = true;
            }
        }
    }
    assert!(saw_open, "expected lazy activation to register leaf.open");
    assert!(saw_ask_bind, "expected lazy activation to bind leaf.ask");
}

#[test]
fn leaf_open_opens_picker_when_target_is_directory() {
    struct DirLeafHost {
        dir: String,
        picked_file: String,
        opened_commands: Mutex<Vec<Value>>,
        listed_dirs: Mutex<Vec<String>>,
        results: crossbeam_channel::Sender<Value>,
    }

    impl Host for DirLeafHost {
        fn call(&self, _instance: u64, method: &str, params: Value) -> Result<Value, String> {
            match method {
                "exec" => {
                    let argv = params["argv"].as_array().cloned().unwrap_or_default();
                    let args: Vec<&str> = argv.iter().filter_map(|v| v.as_str()).collect();
                    match args.as_slice() {
                        ["leaf", "version"] => Ok(json!({
                            "ok": true, "code": 0, "stdout": "leaf 1.0\n", "stderr": "", "timed_out": false
                        })),
                        ["test", "-d", path] => Ok(json!({
                            "ok": *path == self.dir, "code": 0, "stdout": "", "stderr": "", "timed_out": false
                        })),
                        ["leaf", "open", "--list", path, "--recent"] => {
                            self.listed_dirs.lock().unwrap().push((*path).to_owned());
                            let listing = json!({
                                "title": path,
                                "dir": path,
                                "items": [{ "id": format!("open:{}", self.picked_file), "title": "guide.md" }]
                            });
                            Ok(json!({
                                "ok": true, "code": 0, "stdout": listing.to_string(), "stderr": "", "timed_out": false
                            }))
                        }
                        _ => Ok(json!({
                            "ok": false, "code": 1, "stdout": "", "stderr": "unexpected exec", "timed_out": false
                        })),
                    }
                }
                "ui.pick" => Ok(json!({ "id": format!("open:{}", self.picked_file), "index": 0 })),
                "panes.open" => {
                    self.opened_commands
                        .lock()
                        .unwrap()
                        .push(params["command"].clone());
                    Ok(json!({ "pane": 55 }))
                }
                "actions.result" => {
                    let _ = self.results.send(params);
                    Ok(Value::Null)
                }
                "request" if params["request"] == json!("ListPanes") => Ok(json!({ "Panes": [] })),
                _ => Ok(Value::Null),
            }
        }

        fn report(&self, _instance: u64, error: &str) {
            panic!("unexpected plugin error: {error}");
        }
    }

    let tmp = std::env::temp_dir().join(format!("thurm-leaf-dir-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();
    let dir = tmp.to_string_lossy().into_owned();
    let picked_file = tmp.join("guide.md").to_string_lossy().into_owned();
    std::fs::write(&picked_file, "# Guide\n").unwrap();

    let (res_tx, res_rx) = unbounded();
    let host = Arc::new(DirLeafHost {
        dir: dir.clone(),
        picked_file: picked_file.clone(),
        opened_commands: Mutex::new(Vec::new()),
        listed_dirs: Mutex::new(Vec::new()),
        results: res_tx,
    });
    let rt = Runtime::start(host.clone()).unwrap();
    let done = rt.load(Spec {
        instance: 62,
        name: "leaf".into(),
        source: include_str!("../../../examples/plugins/leaf/init.lua").into(),
        file: "bundled:leaf.lua".into(),
        dir: None,
        modules: Default::default(),
        settings: json!({}),
        args: Vec::new(),
        pane: None,
        log: None,
        script: false,
    });
    assert_eq!(done.recv_timeout(Duration::from_secs(5)).unwrap(), Ok(Value::Null));

    rt.notice(
        62,
        notice::ACTION_INVOKE,
        json!({ "id": 70, "name": "leaf.open", "args": { "target": dir }, "ctx": {} }),
    );
    let result = res_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    let _ = std::fs::remove_dir_all(&tmp);
    assert_eq!(result["id"], json!(70));
    assert_eq!(result["result"]["pane"], json!(55));
    assert_eq!(result["result"]["target"], json!(picked_file));
    assert_eq!(host.listed_dirs.lock().unwrap().as_slice(), &[dir]);
    assert_eq!(
        host.opened_commands.lock().unwrap().as_slice(),
        &[json!(["leaf", "open", picked_file])]
    );
}

#[test]
fn ui_open_forwards_target_pane_leaf_and_invocation() {
    struct OpenHost {
        calls: Mutex<Vec<Value>>,
        results: crossbeam_channel::Sender<Value>,
    }

    impl Host for OpenHost {
        fn call(&self, _instance: u64, method: &str, params: Value) -> Result<Value, String> {
            match method {
                "ui.open" => {
                    self.calls.lock().unwrap().push(params.clone());
                    let opened = params["target"] != "https://cancel.example";
                    Ok(json!({ "opened": opened }))
                }
                "actions.result" => {
                    let _ = self.results.send(params);
                    Ok(Value::Null)
                }
                _ => Ok(Value::Null),
            }
        }

        fn report(&self, _instance: u64, error: &str) {
            panic!("unexpected plugin error: {error}");
        }
    }

    let (res_tx, res_rx) = unbounded();
    let host = Arc::new(OpenHost {
        calls: Mutex::new(Vec::new()),
        results: res_tx,
    });
    let rt = Runtime::start(host.clone()).unwrap();
    let done = rt.load(Spec {
        instance: 63,
        name: "opener".into(),
        source: r#"
            thurm.action{
              name = "opener.go",
              run = function(ctx, args)
                local a = thurm.ui.open("https://example.com", { pane = ctx.pane, leaf = true })
                local b = thurm.ui.open("https://cancel.example")
                local c = thurm.ui.open("src/main.rs:42", { pane = ctx.pane, app = "zed" })
                local bad_ok = pcall(thurm.ui.open, "src/main.rs", { app = 123 })
                return { a = a, b = b, c = c, bad_ok = bad_ok }
              end,
            }
        "#
        .into(),
        file: "opener.lua".into(),
        dir: None,
        modules: Default::default(),
        settings: json!({}),
        args: Vec::new(),
        pane: None,
        log: None,
        script: false,
    });
    assert_eq!(done.recv_timeout(Duration::from_secs(5)).unwrap(), Ok(Value::Null));

    rt.notice(
        63,
        notice::ACTION_INVOKE,
        json!({ "id": 91, "name": "opener.go", "args": null, "ctx": { "pane": 12 } }),
    );
    let result = res_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(result["id"], json!(91));
    assert_eq!(
        result["result"],
        json!({ "a": true, "b": false, "c": true, "bad_ok": false })
    );

    let calls = host.calls.lock().unwrap().clone();
    assert_eq!(calls.len(), 3);
    assert_eq!(calls[0]["target"], json!("https://example.com"));
    assert_eq!(calls[0]["pane"], json!(12));
    assert_eq!(calls[0]["leaf"], json!(true));
    assert_eq!(calls[0]["invocation"], json!(91));
    assert!(calls[0].get("app").is_none());
    assert_eq!(calls[1]["target"], json!("https://cancel.example"));
    assert_eq!(calls[1]["invocation"], json!(91));
    assert!(calls[1].get("leaf").is_none());
    assert!(calls[1].get("app").is_none());
    assert_eq!(calls[2]["target"], json!("src/main.rs:42"));
    assert_eq!(calls[2]["pane"], json!(12));
    assert_eq!(calls[2]["app"], json!("zed"));
    assert_eq!(calls[2]["invocation"], json!(91));
}

#[test]
fn mode_api_registers_bindings_functions_and_enter_exit() {
    struct ModeHost {
        calls: Mutex<Vec<(String, Value)>>,
        results: crossbeam_channel::Sender<Value>,
    }

    impl Host for ModeHost {
        fn call(&self, _instance: u64, method: &str, params: Value) -> Result<Value, String> {
            self.calls
                .lock()
                .unwrap()
                .push((method.to_owned(), params.clone()));
            if method == "actions.result" {
                let _ = self.results.send(params);
            }
            Ok(Value::Null)
        }

        fn report(&self, _instance: u64, error: &str) {
            panic!("unexpected plugin error: {error}");
        }
    }

    let (res_tx, res_rx) = unbounded();
    let host = Arc::new(ModeHost {
        calls: Mutex::new(Vec::new()),
        results: res_tx,
    });
    let rt = Runtime::start(host.clone()).unwrap();
    let done = rt.load(Spec {
        instance: 64,
        name: "modes".into(),
        source: r#"
            thurm.mode("resize", {
              title = "Resize Splits",
              sticky = true,
              exclusive = true,
              timeout_ms = 5000,
              bindings = {
                h = "resize_left",
                j = { "resize_down", title = "Shrink Down" },
                k = function(ctx) return "up:" .. tostring(ctx.pane) end,
              }
            })
            thurm.mode("quick", {
              sticky = false,
              c = "new_tab",
            })
            thurm.bind("ctrl+a>r", "mode:resize")
            thurm.enter_mode("resize")
            thurm.exit_mode()
            thurm.unmode("quick")
        "#
        .into(),
        file: "modes.lua".into(),
        dir: None,
        modules: Default::default(),
        settings: json!({}),
        args: Vec::new(),
        pane: None,
        log: None,
        script: false,
    });
    assert_eq!(done.recv_timeout(Duration::from_secs(5)).unwrap(), Ok(Value::Null));

    let calls = host.calls.lock().unwrap().clone();
    let define_resize = calls
        .iter()
        .find(|(m, p)| m == "modes.define" && p["name"] == json!("resize"))
        .expect("resize mode defined");
    assert_eq!(define_resize.1["title"], json!("Resize Splits"));
    assert_eq!(define_resize.1["sticky"], json!(true));
    assert_eq!(define_resize.1["exclusive"], json!(true));
    assert_eq!(define_resize.1["timeout_ms"], json!(5000));
    let bindings = define_resize.1["bindings"].as_array().unwrap();
    assert_eq!(bindings.len(), 3);
    assert_eq!(bindings[0]["key"], json!("h"));
    assert_eq!(bindings[0]["action"], json!("resize_left"));
    assert_eq!(bindings[1]["key"], json!("j"));
    assert_eq!(bindings[1]["action"], json!("resize_down"));
    assert_eq!(bindings[1]["title"], json!("Shrink Down"));
    assert_eq!(bindings[2]["key"], json!("k"));
    let fn_action = bindings[2]["action"].as_str().unwrap().to_owned();
    assert!(fn_action.starts_with("modes.key."));

    let define_quick = calls
        .iter()
        .find(|(m, p)| m == "modes.define" && p["name"] == json!("quick"))
        .expect("quick mode defined");
    assert_eq!(define_quick.1["sticky"], json!(false));
    assert_eq!(define_quick.1["bindings"][0]["key"], json!("c"));
    assert_eq!(define_quick.1["bindings"][0]["action"], json!("new_tab"));

    assert!(calls.iter().any(|(m, p)| {
        m == "keys.bind" && p["key"] == json!("ctrl+a>r") && p["action"] == json!("mode:resize")
    }));
    assert!(calls.iter().any(|(m, p)| m == "modes.enter" && p["name"] == json!("resize")));
    assert!(calls.iter().any(|(m, _)| m == "modes.exit"));
    assert!(calls.iter().any(|(m, p)| m == "modes.remove" && p["name"] == json!("quick")));

    // Invoking the function action inside the mode executes the Lua callback.
    rt.notice(
        64,
        notice::ACTION_INVOKE,
        json!({ "id": 101, "name": fn_action, "ctx": { "pane": 7 } }),
    );
    let result = res_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(result["result"], json!("up:7"));
}

#[test]
fn mode_and_bind_rollback_and_cleanup_on_failure_redefine_and_unmode() {
    struct RollbackHost {
        calls: Mutex<Vec<(String, Value)>>,
    }

    impl Host for RollbackHost {
        fn call(&self, _instance: u64, method: &str, params: Value) -> Result<Value, String> {
            self.calls
                .lock()
                .unwrap()
                .push((method.to_owned(), params.clone()));
            if method == "keys.bind" && params["key"] == json!("bad>") {
                return Err("empty step".into());
            }
            if method == "modes.define" && params["name"] == json!("exit") {
                return Err("invalid mode name".into());
            }
            Ok(Value::Null)
        }

        fn report(&self, _instance: u64, error: &str) {
            panic!("unexpected plugin error: {error}");
        }
    }

    let host = Arc::new(RollbackHost {
        calls: Mutex::new(Vec::new()),
    });
    let rt = Runtime::start(host.clone()).unwrap();
    let done = rt.load(Spec {
        instance: 65,
        name: "rollback".into(),
        source: r#"
            -- Invalid binding inside mode must fail BEFORE any actions.register RPC.
            local ok_pre = pcall(thurm.mode, "pre", {
              a = function() end,
              b = 123,
            })
            assert(not ok_pre)

            -- Daemon failure on keys.bind unregisters the function action.
            local ok_bind = pcall(thurm.bind, "bad>", function() end)
            assert(not ok_bind)

            -- Daemon failure on modes.define unregisters batched mode function actions.
            local ok_mode = pcall(thurm.mode, "exit", {
              a = function() end,
              b = function() end,
            })
            assert(not ok_mode)

            -- Batching, redefinition cleanup, and unmode cleanup.
            thurm.mode("nav", {
              a = function() end,
              b = function() end,
            })
            thurm.mode("nav", {
              c = "new_tab",
            })
            thurm.mode("temp", {
              x = function() end,
            })
            thurm.unmode("temp")
        "#
        .into(),
        file: "rollback.lua".into(),
        dir: None,
        modules: Default::default(),
        settings: json!({}),
        args: Vec::new(),
        pane: None,
        log: None,
        script: false,
    });
    assert_eq!(done.recv_timeout(Duration::from_secs(5)).unwrap(), Ok(Value::Null));

    let calls = host.calls.lock().unwrap().clone();
    let reg_calls: Vec<&Value> = calls
        .iter()
        .filter(|(m, _)| m == "actions.register")
        .map(|(_, p)| p)
        .collect();
    // 1 for bad keys.bind, 1 batched (2 actions) for failed "exit" mode,
    // 1 batched (2 actions) for "nav", 1 (1 action) for "temp".
    // Zero registrations from the pre-validation error in "pre"!
    assert_eq!(reg_calls.len(), 4, "{reg_calls:?}");
    assert_eq!(reg_calls[1]["actions"].as_array().unwrap().len(), 2);
    assert_eq!(reg_calls[2]["actions"].as_array().unwrap().len(), 2);

    let unreg_names: Vec<String> = calls
        .iter()
        .filter(|(m, _)| m == "actions.unregister")
        .flat_map(|(_, p)| {
            p["names"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
        })
        .collect();
    // Every registered function action (1 + 2 + 2 + 1 = 6) was unregistered.
    assert_eq!(unreg_names.len(), 6, "{unreg_names:?}");
}

#[test]
fn lua_get_and_set_serialize_toml_and_validate_inputs() {
    struct SettingsHost {
        calls: Mutex<Vec<(String, Value)>>,
    }

    impl Host for SettingsHost {
        fn call(&self, _instance: u64, method: &str, params: Value) -> Result<Value, String> {
            self.calls
                .lock()
                .unwrap()
                .push((method.to_owned(), params.clone()));
            match method {
                "settings.get" => {
                    if params["key"] == json!("window.pane_headers") {
                        Ok(json!({ "value": "hover" }))
                    } else {
                        Err("unknown setting".into())
                    }
                }
                "request" => {
                    let req = &params["request"]["SetSetting"];
                    if req["key"] == json!("window.nope") {
                        return Err("unknown setting".into());
                    }
                    Ok(json!({ "Text": "/tmp/config.toml" }))
                }
                _ => Ok(Value::Null),
            }
        }

        fn report(&self, _instance: u64, error: &str) {
            panic!("unexpected plugin error: {error}");
        }
    }

    let host = Arc::new(SettingsHost {
        calls: Mutex::new(Vec::new()),
    });
    let rt = Runtime::start(host.clone()).unwrap();
    let done = rt.load(Spec {
        instance: 77,
        name: "settings-test".into(),
        source: r#"
            assert(thurm.get("window.pane_headers") == "hover")
            local ok_bad_get = pcall(thurm.get, "window.unknown")
            assert(not ok_bad_get)
            assert(not pcall(thurm.get, ""))

            local path = thurm.set("window.focus_follows_mouse", true)
            assert(path == "/tmp/config.toml")
            thurm.set("font.size", 15.5)
            thurm.set("window.pane_headers", "hover")
            thurm.set("window.sidebar_host", "line1\n\"quoted\"\\box" .. string.char(127))
            thurm.set("notifications.working.notify", true)
            thurm.set("font.fallback", { "SF Mono", "Menlo" })

            assert(not pcall(thurm.set, "font.size", nil))
            assert(not pcall(thurm.set, "font.size", 0/0))
            assert(not pcall(thurm.set, "font.fallback", { a = 1 }))
            assert(not pcall(thurm.set, "window.nope", true))
        "#
        .into(),
        file: "settings.lua".into(),
        dir: None,
        modules: Default::default(),
        settings: json!({}),
        args: Vec::new(),
        pane: None,
        log: None,
        script: false,
    });
    assert_eq!(done.recv_timeout(Duration::from_secs(5)).unwrap(), Ok(Value::Null));

    let calls = host.calls.lock().unwrap().clone();
    let set_reqs: Vec<Value> = calls
        .into_iter()
        .filter(|(m, _)| m == "request")
        .map(|(_, p)| p["request"]["SetSetting"].clone())
        .collect();
    assert_eq!(set_reqs[0], json!({ "key": "window.focus_follows_mouse", "value": "true" }));
    assert_eq!(set_reqs[1], json!({ "key": "font.size", "value": "15.5" }));
    assert_eq!(set_reqs[2], json!({ "key": "window.pane_headers", "value": "\"hover\"" }));
    assert_eq!(
        set_reqs[3],
        json!({ "key": "window.sidebar_host", "value": "\"line1\\n\\\"quoted\\\"\\\\box\\u007f\"" })
    );
    assert_eq!(
        set_reqs[4],
        json!({ "key": "notifications.working.notify", "value": "true" })
    );
    assert_eq!(
        set_reqs[5],
        json!({ "key": "font.fallback", "value": "[\"SF Mono\", \"Menlo\"]" })
    );
}

#[test]
fn lua_pending_answer_and_interrupt_validate_and_send_expected_wire_payloads() {
    struct PermissionHost {
        calls: Mutex<Vec<Value>>,
        pending_none: std::sync::atomic::AtomicBool,
    }

    impl Host for PermissionHost {
        fn call(&self, _instance: u64, method: &str, params: Value) -> Result<Value, String> {
            assert_eq!(method, "request");
            let req = params["request"].clone();
            self.calls.lock().unwrap().push(req.clone());
            if req == json!("FocusHistory") {
                return Ok(json!({
                    "FocusHistory": [
                        { "pane": 11, "focused": false },
                        { "pane": 9, "focused": true }
                    ]
                }));
            }
            if let Some(obj) = req.get("GetPendingPrompt") {
                if self.pending_none.load(std::sync::atomic::Ordering::SeqCst)
                    || obj["pane"] == json!(8)
                {
                    return Ok(json!({ "PendingPrompt": null }));
                }
                return Ok(json!({
                    "PendingPrompt": {
                        "pane": obj["pane"],
                        "prompt": 42,
                        "title": "Claude Code",
                        "body": "Run tool",
                        "request": "Bash: git status"
                    }
                }));
            }
            if req.get("AnswerPermissionWith").is_some() || req.get("InterruptAgent").is_some() {
                return Ok(json!("Ok"));
            }
            Err(format!("unexpected request {req}"))
        }

        fn report(&self, _instance: u64, error: &str) {
            panic!("unexpected plugin error: {error}");
        }
    }

    let host = Arc::new(PermissionHost {
        calls: Mutex::new(Vec::new()),
        pending_none: std::sync::atomic::AtomicBool::new(false),
    });
    let rt = Runtime::start(host.clone()).unwrap();

    // 1. Run with thurm.pane = nil so thurm.focused() resolves pane 9.
    let done = rt.load(Spec {
        instance: 88,
        name: "perm-focused".into(),
        source: r#"
            local p = thurm.pending()
            assert(p.pane == 9 and p.prompt == 42 and p.request == "Bash: git status")
            assert(thurm.pending(8) == nil)
            assert(thurm.interrupt() == true)
            assert(thurm.pending(7).pane == 7)
            assert(thurm.answer({ pane = 7, prompt = 42, action = "allow_for_session" }) == true)
            assert(thurm.answer({ pane = 7, action = "deny_with_reason", reason = "  line1\r\nline2\nline3  " }) == true)
            assert(thurm.answer({ pane = 7, prompt = 42, action = "allow_once" }) == true)
            assert(thurm.answer({ pane = 7, prompt = 42, action = "deny" }) == true)
            assert(thurm.answer({ pane = 7, prompt = 42, action = "deny_with_reason", reason = "\u{00A0}" .. string.rep("a", 4096) .. "\u{3000}" }) == true)
            assert(thurm.interrupt(7) == true)

            -- Validation failures (must not send wire requests)
            assert(not pcall(thurm.answer, "not-a-table"))
            assert(not pcall(thurm.answer, { pane = 7, prompt = 42, action = "bogus" }))
            assert(not pcall(thurm.answer, { pane = 7, prompt = 42, action = "deny_with_reason" }))
            assert(not pcall(thurm.answer, { pane = 7, prompt = 42, action = "deny_with_reason", reason = "" }))
            assert(not pcall(thurm.answer, { pane = 7, prompt = 42, action = "deny_with_reason", reason = "   \n " }))
            assert(not pcall(thurm.answer, { pane = 7, prompt = 42, action = "deny_with_reason", reason = "\u{00A0}\u{2003}\u{3000}" }))
            assert(not pcall(thurm.answer, { pane = 7, prompt = 42, action = "deny_with_reason", reason = "bad\x1besc" }))
            assert(not pcall(thurm.answer, { pane = 7, prompt = 42, action = "deny_with_reason", reason = "bad\x7fdel" }))
            assert(not pcall(thurm.answer, { pane = 7, prompt = 42, action = "deny_with_reason", reason = "bad\u{0085}nel" }))
            assert(not pcall(thurm.answer, { pane = 7, prompt = 42, action = "deny_with_reason", reason = string.rep("a", 4097) }))
            assert(not pcall(thurm.pending, -1))
            assert(not pcall(thurm.pending, 1.5))
            assert(not pcall(thurm.interrupt, "7"))
            -- Auto-lookup when no prompt is pending fails cleanly.
            assert(not pcall(thurm.answer, { pane = 8, action = "deny" }))
        "#
        .into(),
        file: "perm.lua".into(),
        dir: None,
        modules: Default::default(),
        settings: json!({}),
        args: Vec::new(),
        pane: None,
        log: None,
        script: false,
    });
    assert_eq!(done.recv_timeout(Duration::from_secs(5)).unwrap(), Ok(Value::Null));

    // 2. Run with thurm.pane = 15 so thurm.pending() / thurm.interrupt() use thurm.pane without FocusHistory.
    let pre_count = host.calls.lock().unwrap().len();
    let done2 = rt.load(Spec {
        instance: 89,
        name: "perm-ctx-pane".into(),
        source: r#"
            assert(thurm.pending().pane == 15)
            assert(thurm.answer({ action = "allow_once" }) == true)
            assert(thurm.interrupt() == true)
        "#
        .into(),
        file: "perm2.lua".into(),
        dir: None,
        modules: Default::default(),
        settings: json!({}),
        args: Vec::new(),
        pane: Some(15),
        log: None,
        script: false,
    });
    assert_eq!(done2.recv_timeout(Duration::from_secs(5)).unwrap(), Ok(Value::Null));

    let calls = host.calls.lock().unwrap().clone();
    assert_eq!(
        &calls[..pre_count],
        &[
            json!("FocusHistory"),
            json!({ "GetPendingPrompt": { "pane": 9 } }),
            json!({ "GetPendingPrompt": { "pane": 8 } }),
            json!("FocusHistory"),
            json!({ "InterruptAgent": { "pane": 9 } }),
            json!({ "GetPendingPrompt": { "pane": 7 } }),
            json!({ "AnswerPermissionWith": { "pane": 7, "prompt": 42, "action": "AllowForSession" } }),
            json!({ "GetPendingPrompt": { "pane": 7 } }),
            json!({
                "AnswerPermissionWith": {
                    "pane": 7,
                    "prompt": 42,
                    "action": { "DenyWithReason": { "reason": "line1 line2 line3" } }
                }
            }),
            json!({ "AnswerPermissionWith": { "pane": 7, "prompt": 42, "action": "AllowOnce" } }),
            json!({ "AnswerPermissionWith": { "pane": 7, "prompt": 42, "action": "Deny" } }),
            json!({
                "AnswerPermissionWith": {
                    "pane": 7,
                    "prompt": 42,
                    "action": { "DenyWithReason": { "reason": "a".repeat(4096) } }
                }
            }),
            json!({ "InterruptAgent": { "pane": 7 } }),
            json!({ "GetPendingPrompt": { "pane": 8 } }),
        ]
    );
    assert_eq!(
        &calls[pre_count..],
        &[
            json!({ "GetPendingPrompt": { "pane": 15 } }),
            json!({ "GetPendingPrompt": { "pane": 15 } }),
            json!({ "AnswerPermissionWith": { "pane": 15, "prompt": 42, "action": "AllowOnce" } }),
            json!({ "InterruptAgent": { "pane": 15 } }),
        ]
    );
}

#[test]
fn lua_git_diff_and_commits_validate_and_send_expected_wire_payloads() {
    let f = fixture();
    let r = run(
        &f,
        r#"
        local d0 = thurm.git.diff()
        local d1 = thurm.git.diff(7)
        local d2 = thurm.git.diff({ pane = 7, scope = "staged" })
        local d3 = thurm.git.diff({ pane = 7, scope = "unstaged" })
        local d4 = thurm.git.diff({ pane = 7, scope = "commit", rev = "HEAD~1" })
        local d5 = thurm.git.diff({ rev = "abc123" })
        local d6 = thurm.git.diff({ pane = 7, scope = "commit" })
        local c0 = thurm.git.commits()
        local c1 = thurm.git.commits(7)
        local c2 = thurm.git.commits({ pane = 7, limit = 10 })

        -- Validation errors must fail before sending wire requests.
        assert(not pcall(thurm.git.diff, 1.5))
        assert(not pcall(thurm.git.diff, -1))
        assert(not pcall(thurm.git.diff, "staged"))
        assert(not pcall(thurm.git.diff, { pane = 1.5 }))
        assert(not pcall(thurm.git.diff, { pane = -1 }))
        assert(not pcall(thurm.git.diff, { scope = "bogus" }))
        assert(not pcall(thurm.git.diff, { scope = "staged", rev = "HEAD~1" }))
        assert(not pcall(thurm.git.diff, { rev = "--flag" }))
        assert(not pcall(thurm.git.diff, { rev = "main..feat" }))
        assert(not pcall(thurm.git.diff, { rev = "HEAD\u{00a0}1" }))
        assert(not pcall(thurm.git.diff, { rev = "HEAD\u{0080}" }))
        assert(not pcall(thurm.git.diff, { rev = string.rep("\xc3\xa9", 129) }))
        assert(not pcall(thurm.git.diff, { rev = 123 }))
        assert(not pcall(thurm.git.commits, 1.5))
        assert(not pcall(thurm.git.commits, -1))
        assert(not pcall(thurm.git.commits, "7"))
        assert(not pcall(thurm.git.commits, { pane = 1.5 }))
        assert(not pcall(thurm.git.commits, { limit = 0 }))
        assert(not pcall(thurm.git.commits, { limit = 51 }))
        assert(not pcall(thurm.git.commits, { limit = 1.5 }))

        return {
            branch = d0.branch,
            file = d0.files[1].path,
            d1_root = d1.root,
            d2_added = d2.files[1].added,
            d3_len = #d3.files,
            d4_trunc = d4.truncated,
            d5_branch = d5.branch,
            d6_branch = d6.branch,
            c0_oid = c0[1].short_oid,
            c1_author = c1[1].author,
            c2_ts = c2[1].timestamp,
        }
        "#,
    )
    .unwrap();
    assert_eq!(
        r,
        json!({
            "branch": "main",
            "file": "src/lib.rs",
            "d1_root": "/tmp/repo",
            "d2_added": 2,
            "d3_len": 1,
            "d4_trunc": false,
            "d5_branch": "main",
            "d6_branch": "main",
            "c0_oid": "0123456",
            "c1_author": "Test",
            "c2_ts": 1_700_000_000u64,
        })
    );

    let reqs: Vec<Value> = f
        .host
        .calls
        .lock()
        .unwrap()
        .iter()
        .filter(|(m, _)| m == "request")
        .map(|(_, p)| p["request"].clone())
        .collect();
    assert_eq!(
        reqs,
        vec![
            json!({ "GitDiffScoped": { "pane": 3, "scope": "working" } }),
            json!({ "GitDiffScoped": { "pane": 7, "scope": "working" } }),
            json!({ "GitDiffScoped": { "pane": 7, "scope": "staged" } }),
            json!({ "GitDiffScoped": { "pane": 7, "scope": "unstaged" } }),
            json!({ "GitDiffScoped": { "pane": 7, "scope": { "commit": { "rev": "HEAD~1" } } } }),
            json!({ "GitDiffScoped": { "pane": 3, "scope": { "commit": { "rev": "abc123" } } } }),
            json!({ "GitDiffScoped": { "pane": 7, "scope": { "commit": {} } } }),
            json!({ "GitCommits": { "pane": 3 } }),
            json!({ "GitCommits": { "pane": 7 } }),
            json!({ "GitCommits": { "pane": 7, "limit": 10 } }),
        ]
    );
}

#[test]
fn lua_browser_api_validates_suspends_and_passes_invocation() {
    struct BrowserHost {
        calls: Mutex<Vec<(String, Value)>>,
        events: crossbeam_channel::Sender<(String, Value)>,
    }

    impl Host for BrowserHost {
        fn call(&self, _instance: u64, method: &str, params: Value) -> Result<Value, String> {
            self.calls
                .lock()
                .unwrap()
                .push((method.to_owned(), params.clone()));
            if method == "actions.result" {
                let _ = self.events.send((method.to_owned(), params));
                return Ok(Value::Null);
            }
            match method {
                "browser.open" => Ok(json!({
                    "id": params.get("id").and_then(Value::as_str).unwrap_or("b-1"),
                    "url": params["url"],
                    "logical_url": params["url"],
                    "mode": if params.get("float") == Some(&json!(true)) { "float" } else { "split" },
                    "minimized": false,
                    "pane": params["pane"]
                })),
                "browser.navigate" => Ok(json!({ "id": params["id"], "url": params["url"] })),
                "browser.reload" => Ok(json!({ "id": params["id"], "reloaded": true })),
                "browser.close" => Ok(json!({ "closed": true })),
                "browser.list" => Ok(json!([{ "id": "b-1", "url": "http://localhost:5173" }])),
                "browser.screenshot" => Ok(json!({
                    "png_base64": "ZmFrZQ==",
                    "width": 800,
                    "height": 600,
                    "id": "b-1",
                    "url": "http://localhost:5173"
                })),
                "browser.console" => Ok(json!({
                    "entries": [{ "level": "warn", "message": "deprecated", "source": "app.js", "line": 4 }]
                })),
                "browser.network" => Ok(json!({
                    "entries": [{ "method": "GET", "status": 200, "durationMs": 12, "resourceType": "fetch", "url": "http://localhost:5173/data" }]
                })),
                "browser.eval" => {
                    if params["script"] == "null" {
                        Ok(json!({ "value": null, "type": "null" }))
                    } else {
                        Ok(json!({ "value": { "sum": 42 }, "type": "object" }))
                    }
                }
                "browser.click" => Ok(json!({ "clicked": true, "tag": "BUTTON", "selector": params["selector"] })),
                "browser.wait" => {
                    if params.get("text") == Some(&json!("slow")) {
                        std::thread::sleep(Duration::from_millis(250));
                    }
                    Ok(json!({ "satisfied": true, "url": "http://localhost:5173", "title": "Ready" }))
                }
                _ => Ok(Value::Null),
            }
        }

        fn report(&self, _instance: u64, error: &str) {
            panic!("unexpected plugin error: {error}");
        }
    }

    let (tx, rx) = unbounded();
    let host = Arc::new(BrowserHost {
        calls: Mutex::new(Vec::new()),
        events: tx,
    });
    let rt = Runtime::start(host.clone()).unwrap();

    // 1. Validation failures must fail before calling Host.
    let done_val = rt.load(Spec {
        instance: 90,
        name: "browser-script".into(),
        source: r##"
            assert(not pcall(thurm.browser.open, ""))
            assert(not pcall(thurm.browser.open, 123))
            assert(not pcall(thurm.browser.open, "http://localhost:3000", { split = "right", float = true }))
            assert(not pcall(thurm.browser.open, "http://localhost:3000", { tab = true, minimized = true }))
            assert(not pcall(thurm.browser.open, "http://localhost:3000", { frame = { 0, 0, 0, 0.5 } }))
            assert(not pcall(thurm.browser.open, "http://localhost:3000", { frame = { 0, 0, 1.5, 0.5 } }))
            assert(not pcall(thurm.browser.open, "http://localhost:3000", { split = "diagonal" }))
            assert(not pcall(thurm.browser.open, "http://localhost:3000", { hide_address_bar = "yes" }))
            assert(not pcall(thurm.browser.console, { level = "fatal" }))
            assert(not pcall(thurm.browser.console, { limit = 0 }))
            assert(not pcall(thurm.browser.network, { status = "" }))
            assert(not pcall(thurm.browser.eval, ""))
            assert(not pcall(thurm.browser.eval, string.rep("x", 65537)))
            assert(not pcall(thurm.browser.click, ""))
            assert(not pcall(thurm.browser.click, "#go", { timeout = -1 }))
            assert(not pcall(thurm.browser.click, "#go", { timeout = 1, timeout_ms = 1000 }))
            assert(not pcall(thurm.browser.wait, {}))
            assert(not pcall(thurm.browser.wait, { visible = true }))
            assert(not pcall(thurm.browser.wait, { load = true, timeout = 0 }))

            local info = thurm.browser.open("http://localhost:5173", { split = "right", reuse = true, hide_address_bar = true })
            local info_show = thurm.browser.open("http://localhost:5173", { id = "b-1", reuse = true, hide_address_bar = false })
            local nav1 = thurm.browser.navigate("http://localhost:5173/a")
            local nav2 = thurm.browser.navigate("b-1", "http://localhost:5173/b")
            local rel = thurm.browser.reload("b-1", { hard = true })
            local lst = thurm.browser.list()
            local shot = thurm.browser.screenshot("b-1", { selector = "#app", full_page = true })
            local con = thurm.browser.console({ level = "warn", limit = 20, clear = true })
            local net = thurm.browser.network("b-1", { status = "2xx", failed = false, limit = 5 })
            local ev1 = thurm.browser.eval("b-1", "1+1")
            local ev2 = thurm.browser.eval("null")
            local clk = thurm.browser.click("b-1", "#btn", { timeout = 2.5 })
            local wt = thurm.browser.wait("b-1", { selector = "#ready", visible = true, timeout = 1.5 })
            local cls = thurm.browser.close("b-1")
            return {
                id = info.id,
                id_show = info_show.id,
                nav1 = nav1.url,
                nav2 = nav2.id,
                reloaded = rel.reloaded,
                list_n = #lst,
                shot_w = shot.width,
                con_msg = con[1].message,
                net_status = net[1].status,
                ev_sum = ev1.sum,
                ev2_is_nil = ev2 == nil,
                clk_tag = clk.tag,
                wt_ok = wt.satisfied,
                closed = cls.closed,
            }
        "##
        .into(),
        file: "browser.lua".into(),
        dir: None,
        modules: Default::default(),
        settings: json!({}),
        args: Vec::new(),
        pane: Some(5),
        log: None,
        script: true,
    });
    let res = done_val.recv_timeout(Duration::from_secs(5)).unwrap().unwrap();
    assert_eq!(
        res,
        json!({
            "id": "b-1",
            "id_show": "b-1",
            "nav1": "http://localhost:5173/a",
            "nav2": "b-1",
            "reloaded": true,
            "list_n": 1,
            "shot_w": 800,
            "con_msg": "deprecated",
            "net_status": 200,
            "ev_sum": 42,
            "ev2_is_nil": true,
            "clk_tag": "BUTTON",
            "wt_ok": true,
            "closed": true,
        })
    );

    let calls = host.calls.lock().unwrap().clone();
    assert_eq!(calls.len(), 14, "all validation errors should fail before RPC: {calls:?}");
    assert_eq!(calls[0].0, "browser.open");
    assert_eq!(calls[0].1["pane"], 5);
    assert_eq!(calls[0].1["split"], "right");
    assert_eq!(calls[0].1["reuse"], true);
    assert_eq!(calls[0].1["hide_address_bar"], true);
    assert_eq!(calls[1].0, "browser.open");
    assert_eq!(calls[1].1["id"], "b-1");
    assert_eq!(calls[1].1["hide_address_bar"], false);
    assert_eq!(calls[2].0, "browser.navigate");
    assert_eq!(calls[2].1["pane"], 5);
    assert_eq!(calls[3].0, "browser.navigate");
    assert_eq!(calls[3].1["id"], "b-1");
    assert_eq!(calls[11].0, "browser.click");
    assert_eq!(calls[11].1["timeout_ms"], 2500);
    assert_eq!(calls[12].0, "browser.wait");
    assert_eq!(calls[12].1["timeout_ms"], 1500);

    // 2. Coroutine suspension & invocation forwarding: slow browser.wait does not block fast action.
    host.calls.lock().unwrap().clear();
    let done_plugin = rt.load(Spec {
        instance: 91,
        name: "browser-plugin".into(),
        source: r#"
            thurm.action{
                name = "b.slow_wait",
                run = function()
                    return thurm.browser.wait("b-1", { text = "slow", timeout_ms = 5000 })
                end
            }
            thurm.action{
                name = "b.fast",
                run = function() return "fast" end
            }
        "#
        .into(),
        file: "plugin.lua".into(),
        dir: None,
        modules: Default::default(),
        settings: json!({}),
        args: Vec::new(),
        pane: None,
        log: None,
        script: false,
    });
    assert_eq!(
        done_plugin.recv_timeout(Duration::from_secs(5)).unwrap(),
        Ok(Value::Null)
    );
    rt.notice(
        91,
        notice::ACTION_INVOKE,
        json!({ "id": 77, "name": "b.slow_wait", "ctx": {} }),
    );
    rt.notice(
        91,
        notice::ACTION_INVOKE,
        json!({ "id": 78, "name": "b.fast", "ctx": {} }),
    );
    let (_, first) = rx.recv_timeout(Duration::from_secs(5)).unwrap();
    let (_, second) = rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(first, json!({ "id": 78, "result": "fast" }));
    assert_eq!(second["id"], 77);
    assert_eq!(second["result"]["satisfied"], true);

    let wait_call = host
        .calls
        .lock()
        .unwrap()
        .iter()
        .find(|(m, _)| m == "browser.wait")
        .map(|(_, p)| p.clone())
        .unwrap();
    assert_eq!(wait_call["invocation"], 77);
}

#[test]
fn lua_todo_api_validates_parses_markdown_and_sends_wire_payloads() {
    struct TodoHost {
        calls: Mutex<Vec<(String, Value)>>,
    }

    impl Host for TodoHost {
        fn call(&self, _instance: u64, method: &str, params: Value) -> Result<Value, String> {
            self.calls
                .lock()
                .unwrap()
                .push((method.to_owned(), params.clone()));
            assert_eq!(method, "request");
            let req = &params["request"];
            if *req == json!("FocusHistory") {
                return Ok(json!({ "FocusHistory": [{ "pane": 9, "focused": true }] }));
            }
            if *req == json!("TodoListAll") {
                return Ok(json!({
                    "TodoLists": [{
                        "list": { "pane": 9 },
                        "groups": [],
                        "next_id": 1,
                        "rev": 1,
                        "updated_at_ms": 10
                    }]
                }));
            }
            if let Some(get) = req.get("TodoGet") {
                if get["list"] == json!({ "named": "empty" }) {
                    return Ok(json!({ "TodoList": null }));
                }
                return Ok(json!({
                    "TodoList": {
                        "list": get["list"],
                        "groups": [{
                            "title": "Core",
                            "progress": null,
                            "items": [{ "id": 1, "text": "Task 1", "status": "active" }]
                        }],
                        "next_id": 2,
                        "rev": 3,
                        "updated_at_ms": 100
                    }
                }));
            }
            if let Some(set) = req.get("TodoSet") {
                let empty = set["groups"].as_array().is_some_and(Vec::is_empty);
                if empty {
                    return Ok(json!({ "TodoList": null }));
                }
                return Ok(json!({
                    "TodoList": {
                        "list": set["list"],
                        "groups": set["groups"],
                        "next_id": 5,
                        "rev": 4,
                        "updated_at_ms": 200
                    }
                }));
            }
            if let Some(mut_req) = req.get("TodoMutate") {
                return Ok(json!({
                    "TodoMutated": {
                        "list": {
                            "list": mut_req["list"],
                            "groups": [],
                            "next_id": 4,
                            "rev": 5,
                            "updated_at_ms": 300
                        },
                        "added_id": if mut_req["op"].get("add_item").is_some() { json!(3) } else { Value::Null }
                    }
                }));
            }
            if req.get("TodoClear").is_some() {
                return Ok(json!("Ok"));
            }
            Err(format!("unexpected request {req}"))
        }

        fn report(&self, _instance: u64, error: &str) {
            panic!("unexpected plugin error: {error}");
        }
    }

    let host = Arc::new(TodoHost {
        calls: Mutex::new(Vec::new()),
    });
    let rt = Runtime::start(host.clone()).unwrap();
    let done = rt.load(Spec {
        instance: 92,
        name: "todo-test".into(),
        source: r##"
            -- Validation failures must error before sending RPCs.
            assert(not pcall(thurm.todo.get, -1))
            assert(not pcall(thurm.todo.get, 1.5))
            assert(not pcall(thurm.todo.get, ""))
            assert(not pcall(thurm.todo.get, "  padded  "))
            assert(not pcall(thurm.todo.get, "bad/name"))
            assert(not pcall(thurm.todo.get, string.rep("a", 129)))
            assert(not pcall(thurm.todo.get, {}))
            assert(not pcall(thurm.todo.get, { pane = 1, named = "x" }))
            assert(not pcall(thurm.todo.set, 1, 123))
            assert(not pcall(thurm.todo.set, 1, { groups = { { items = { { text = "   " } } } } }))
            assert(not pcall(thurm.todo.set, 1, { groups = { { items = { { text = "x", status = "bogus" } } } } }))
            assert(not pcall(thurm.todo.set, 1, { groups = { { progress = 1.5, items = {} } } }))
            assert(not pcall(thurm.todo.add_item, 1, "  "))
            assert(not pcall(thurm.todo.set_status, 1, 1, "bogus"))
            assert(not pcall(thurm.todo.set_status, 1, {}, "pending"))
            assert(not pcall(thurm.todo.toggle, 1, 0))
            assert(not pcall(thurm.todo.edit, 1, 1, " "))
            assert(not pcall(thurm.todo.remove, 1, {}))
            assert(not pcall(thurm.todo.set_group_progress, 1, "Core", 1.2))
            assert(not pcall(thurm.todo.set_group_progress, 1, "Core", 0/0))

            local all = thurm.todo.list_all()
            assert(#all == 1 and all[1].list.pane == 9)

            local g1 = thurm.todo.get(7)
            assert(g1.groups[1].items[1].status == "active")
            assert(thurm.todo.get("empty") == nil)
            assert(thurm.todo.get({ named = "sprint" }).list.named == "sprint")
            assert(thurm.todo.get({ pane = 8 }).list.pane == 8)

            local md_set = thurm.todo.set(7, "# Phase 1\n- [x] Done {#10}\n- [~] Doing\n- [ ] Later\n")
            assert(md_set.groups[1].title == "Phase 1")
            assert(md_set.groups[1].items[1].status == "done" and md_set.groups[1].items[1].id == 10)
            assert(md_set.groups[1].items[2].status == "active")
            assert(md_set.groups[1].items[3].status == "pending")

            -- Empty markdown clears via empty groups array.
            assert(thurm.todo.set(7, "") == nil)

            local struct_set = thurm.todo.set("sprint", {
                title = "Fallback Title",
                groups = { { progress = 0.5, items = { { text = "Item A", status = "active" } } } },
            })
            assert(struct_set.groups[1].title == "Fallback Title")

            assert(thurm.todo.add_group(7, "Ship").list.rev == 5)
            local added = thurm.todo.add_item(7, "Write tests", "Ship")
            assert(added.added_id == 3)
            thurm.todo.add_item(7, "Verify CI", { group = "Ship" })
            thurm.todo.set_status(7, 3, "active")
            thurm.todo.set_status(7, { 3, 4 }, "done")
            thurm.todo.toggle(7, 3)
            thurm.todo.next(7)
            thurm.todo.edit(7, 3, "Updated text")
            thurm.todo.remove(7, 3)
            thurm.todo.remove(7, { 4, 5 })
            thurm.todo.set_group_progress(7, "Ship", 0.75)
            thurm.todo.set_group_progress(7, 1, nil)
            thurm.todo.rename_group(7, "Ship", "Release")
            thurm.todo.remove_group(7, "Release")
            thurm.todo.clear(7)
        "##
        .into(),
        file: "todo.lua".into(),
        dir: None,
        modules: Default::default(),
        settings: json!({}),
        args: Vec::new(),
        pane: None,
        log: None,
        script: true,
    });
    assert_eq!(
        done.recv_timeout(Duration::from_secs(5)).unwrap(),
        Ok(Value::Null)
    );

    let reqs: Vec<Value> = host
        .calls
        .lock()
        .unwrap()
        .iter()
        .map(|(_, p)| p["request"].clone())
        .collect();
    assert_eq!(reqs[0], json!("TodoListAll"));
    assert_eq!(reqs[1], json!({ "TodoGet": { "list": { "pane": 7 } } }));
    assert_eq!(reqs[2], json!({ "TodoGet": { "list": { "named": "empty" } } }));
    assert_eq!(reqs[3], json!({ "TodoGet": { "list": { "named": "sprint" } } }));
    assert_eq!(reqs[4], json!({ "TodoGet": { "list": { "pane": 8 } } }));
    assert_eq!(
        reqs[6],
        json!({ "TodoSet": { "list": { "pane": 7 }, "groups": [] } })
    );
    assert_eq!(
        reqs[8],
        json!({ "TodoMutate": { "list": { "pane": 7 }, "op": { "add_group": { "title": "Ship" } } } })
    );
    assert_eq!(
        reqs[9],
        json!({ "TodoMutate": { "list": { "pane": 7 }, "op": { "add_item": { "group": "Ship", "text": "Write tests" } } } })
    );
    assert_eq!(
        reqs[10],
        json!({ "TodoMutate": { "list": { "pane": 7 }, "op": { "add_item": { "group": "Ship", "text": "Verify CI" } } } })
    );
    assert_eq!(
        reqs[11],
        json!({ "TodoMutate": { "list": { "pane": 7 }, "op": { "set_status": { "ids": [3], "status": "active" } } } })
    );
    assert_eq!(
        reqs[12],
        json!({ "TodoMutate": { "list": { "pane": 7 }, "op": { "set_status": { "ids": [3, 4], "status": "done" } } } })
    );
    assert_eq!(
        reqs[13],
        json!({ "TodoMutate": { "list": { "pane": 7 }, "op": { "toggle_item": { "id": 3 } } } })
    );
    assert_eq!(
        reqs[14],
        json!({ "TodoMutate": { "list": { "pane": 7 }, "op": "next" } })
    );
    assert_eq!(
        reqs[15],
        json!({ "TodoMutate": { "list": { "pane": 7 }, "op": { "edit_item": { "id": 3, "text": "Updated text" } } } })
    );
    assert_eq!(
        reqs[16],
        json!({ "TodoMutate": { "list": { "pane": 7 }, "op": { "remove_items": { "ids": [3] } } } })
    );
    assert_eq!(
        reqs[17],
        json!({ "TodoMutate": { "list": { "pane": 7 }, "op": { "remove_items": { "ids": [4, 5] } } } })
    );
    assert_eq!(
        reqs[18],
        json!({ "TodoMutate": { "list": { "pane": 7 }, "op": { "set_group_progress": { "group": "Ship", "progress": 0.75 } } } })
    );
    assert_eq!(
        reqs[19],
        json!({ "TodoMutate": { "list": { "pane": 7 }, "op": { "set_group_progress": { "group": "1" } } } })
    );
    assert_eq!(
        reqs[20],
        json!({ "TodoMutate": { "list": { "pane": 7 }, "op": { "rename_group": { "group": "Ship", "title": "Release" } } } })
    );
    assert_eq!(
        reqs[21],
        json!({ "TodoMutate": { "list": { "pane": 7 }, "op": { "remove_group": { "group": "Release" } } } })
    );
    assert_eq!(
        reqs[22],
        json!({ "TodoClear": { "list": { "pane": 7 } } })
    );
}

#[test]
fn lua_close_undoable_and_undo_close_validate_and_send_wire_payloads() {
    struct UndoHost {
        calls: Mutex<Vec<Value>>,
    }

    impl Host for UndoHost {
        fn call(&self, _instance: u64, method: &str, params: Value) -> Result<Value, String> {
            assert_eq!(method, "request");
            let req = params["request"].clone();
            self.calls.lock().unwrap().push(req.clone());
            if req == json!("UndoClose") {
                return Ok(json!({
                    "UndoRestored": {
                        "panes": [
                            { "id": 10, "title": "zsh", "alive": true },
                            { "id": 11, "title": "vim", "alive": true }
                        ]
                    }
                }));
            }
            Ok(json!("Ok"))
        }

        fn report(&self, _instance: u64, error: &str) {
            panic!("unexpected plugin error: {error}");
        }
    }

    let host = Arc::new(UndoHost {
        calls: Mutex::new(Vec::new()),
    });
    let rt = Runtime::start(host.clone()).unwrap();
    let done = rt.load(Spec {
        instance: 93,
        name: "undo-test".into(),
        source: r#"
            assert(not pcall(thurm.close, -1))
            assert(not pcall(thurm.close, 1, { undoable_for_secs = 601 }))
            assert(not pcall(thurm.close, 1, { undoable_for_secs = -1 }))
            assert(not pcall(thurm.close_many, {}))
            assert(not pcall(thurm.close_many, { 1, 1 }))
            local too_many = {}
            for i = 1, 33 do too_many[i] = i end
            assert(not pcall(thurm.close_many, too_many, { undoable_for_secs = 10 }))

            thurm.close(4)
            thurm.close(5, { undoable_for_secs = 30 })
            thurm.close_many({ 6, 7 })
            thurm.close_many({ 8, 9 }, { undoable_for_secs = 120 })
            local restored = thurm.undo_close()
            assert(#restored == 2 and restored[1].id == 10 and restored[2].id == 11)
        "#
        .into(),
        file: "undo.lua".into(),
        dir: None,
        modules: Default::default(),
        settings: json!({}),
        args: Vec::new(),
        pane: None,
        log: None,
        script: true,
    });
    assert_eq!(
        done.recv_timeout(Duration::from_secs(5)).unwrap(),
        Ok(Value::Null)
    );
    let calls = host.calls.lock().unwrap().clone();
    assert_eq!(
        calls,
        vec![
            json!({ "ClosePane": { "pane": 4 } }),
            json!({ "ClosePaneUndoable": { "pane": 5, "undoable_for_secs": 30 } }),
            json!({ "ClosePane": { "pane": 6 } }),
            json!({ "ClosePane": { "pane": 7 } }),
            json!({ "ClosePanesUndoable": { "panes": [8, 9], "undoable_for_secs": 120 } }),
            json!("UndoClose"),
        ]
    );
}

#[test]
fn lua_agent_and_git_status_validate_and_send_wire_payloads() {
    struct AgentHost {
        calls: Mutex<Vec<Value>>,
    }

    impl Host for AgentHost {
        fn call(&self, _instance: u64, method: &str, params: Value) -> Result<Value, String> {
            assert_eq!(method, "request");
            let req = params["request"].clone();
            self.calls.lock().unwrap().push(req.clone());
            if req == json!("FocusHistory") {
                return Ok(json!({ "FocusHistory": [{ "pane": 12, "focused": true }] }));
            }
            if let Some(p) = req.get("AgentPrompt") {
                return Ok(json!({
                    "AgentPrompt": if p["wait"] == json!(true) { "Completed" } else { "Submitted" }
                }));
            }
            if let Some(e) = req.get("AgentExplain") {
                return Ok(json!({
                    "AgentExplanation": {
                        "pane": e["pane"],
                        "state": { "name": "Claude Code", "kind": "claude", "status": "Working" },
                        "source": "hooks",
                        "rules": ["hook:session-start"],
                        "screen_tail": "> working",
                        "idle_ms": 120,
                        "idle_after_ms": 5000
                    }
                }));
            }
            if let Some(p) = req.get("AgentStreamPageV2") {
                return Ok(json!({
                    "AgentStreamV2": {
                        "pane": p["pane"],
                        "supported": true,
                        "agent_kind": "claude",
                        "items": [{ "seq": 5, "kind": { "Assistant": { "text": "ok" } }, "attachments": [] }],
                        "has_more": false,
                        "total_items": 5
                    }
                }));
            }
            if let Some(info) = req.get("PaneInfo") {
                let git = if info["pane"] == json!(12) {
                    json!({ "root": "/repo", "branch": "feat/test", "added": 4, "removed": 1 })
                } else {
                    Value::Null
                };
                return Ok(json!({
                    "PaneInfo": { "id": info["pane"], "title": "sh", "alive": true, "git": git }
                }));
            }
            if req.get("GetPendingPrompt").is_some() {
                return Ok(json!({
                    "PendingPrompt": { "pane": 12, "prompt": 9, "title": "Claude", "body": "Run?" }
                }));
            }
            if req.get("AnswerPermissionWith").is_some() || req.get("InterruptAgent").is_some() {
                return Ok(json!("Ok"));
            }
            Err(format!("unexpected request {req}"))
        }

        fn report(&self, _instance: u64, error: &str) {
            panic!("unexpected plugin error: {error}");
        }
    }

    let host = Arc::new(AgentHost {
        calls: Mutex::new(Vec::new()),
    });
    let rt = Runtime::start(host.clone()).unwrap();
    let done = rt.load(Spec {
        instance: 94,
        name: "agent-test".into(),
        source: r#"
            assert(not pcall(thurm.agent.prompt, 12, "   "))
            assert(not pcall(thurm.agent.prompt, 12, "bad\x1b"))
            assert(not pcall(thurm.agent.prompt, 12, "hi", { timeout = 1, timeout_ms = 1000 }))
            assert(not pcall(thurm.agent.prompt, 12, "hi", { timeout_ms = 0 }))
            assert(not pcall(thurm.agent.prompt, 12, "hi", { timeout_ms = 86400001 }))
            assert(not pcall(thurm.agent.page, 12, { limit = 0 }))

            -- Default wait = false, timeout_ms = 30000
            assert(thurm.agent.prompt("check tests") == "Submitted")
            assert(thurm.agent.prompt(12, "run\tline1\nline2", { wait = true, timeout = 12.5 }) == "Completed")
            assert(thurm.agent.prompt({ pane = 14, text = "quick", wait = false, timeout_ms = 5000 }) == "Submitted")

            local exp = thurm.agent.explain()
            assert(exp.pane == 12 and exp.source == "hooks" and exp.state.status == "Working")

            local pg = thurm.agent.page(12, { before_seq = 10, limit = 20 })
            assert(pg.supported and pg.total_items == 5)
            local hist = thurm.agent.history({ pane = 12, limit = 5 })
            assert(hist.items[1].seq == 5)

            assert(thurm.agent.pending().prompt == 9)
            assert(thurm.agent.answer(12, "allow_once", { prompt = 9 }) == true)
            assert(thurm.agent.interrupt(12) == true)

            local gs = thurm.git.status()
            assert(gs.branch == "feat/test" and gs.added == 4 and gs.removed == 1)
            assert(thurm.git.status(99) == nil)
        "#
        .into(),
        file: "agent.lua".into(),
        dir: None,
        modules: Default::default(),
        settings: json!({}),
        args: Vec::new(),
        pane: None,
        log: None,
        script: true,
    });
    assert_eq!(
        done.recv_timeout(Duration::from_secs(5)).unwrap(),
        Ok(Value::Null)
    );
    let calls = host.calls.lock().unwrap().clone();
    assert_eq!(
        calls,
        vec![
            json!("FocusHistory"),
            json!({ "AgentPrompt": { "pane": 12, "text": "check tests", "wait": false, "timeout_ms": 30000 } }),
            json!({ "AgentPrompt": { "pane": 12, "text": "run\tline1\nline2", "wait": true, "timeout_ms": 12500 } }),
            json!({ "AgentPrompt": { "pane": 14, "text": "quick", "wait": false, "timeout_ms": 5000 } }),
            json!("FocusHistory"),
            json!({ "AgentExplain": { "pane": 12 } }),
            json!({ "AgentStreamPageV2": { "pane": 12, "before_seq": 10, "limit": 20 } }),
            json!({ "AgentStreamPageV2": { "pane": 12, "limit": 5 } }),
            json!("FocusHistory"),
            json!({ "GetPendingPrompt": { "pane": 12 } }),
            json!({ "AnswerPermissionWith": { "pane": 12, "prompt": 9, "action": "AllowOnce" } }),
            json!({ "InterruptAgent": { "pane": 12 } }),
            json!("FocusHistory"),
            json!({ "PaneInfo": { "pane": 12 } }),
            json!({ "PaneInfo": { "pane": 99 } }),
        ]
    );
}

#[test]
fn lua_ui_badges_panels_callbacks_eviction_and_widgets() {
    struct WidgetHost {
        calls: Mutex<Vec<(String, Value)>>,
        events: Sender<(String, Value)>,
    }

    impl Host for WidgetHost {
        fn call(&self, _instance: u64, method: &str, params: Value) -> Result<Value, String> {
            self.calls
                .lock()
                .unwrap()
                .push((method.to_owned(), params.clone()));
            let _ = self.events.send((method.to_owned(), params.clone()));
            match method {
                "ui.badge.set" => Ok(json!({ "seq": 1 })),
                "ui.badge.clear" => Ok(json!({ "removed": 1 })),
                "ui.panel.set" => {
                    if params["title"] == json!("V2-fail") {
                        return Err("widget update rate limit exceeded".into());
                    }
                    Ok(json!({ "seq": 2 }))
                }
                "ui.panel.clear" => Ok(json!({ "removed": 1 })),
                "ui.widgets.list" => Ok(json!({
                    "badges": [{ "plugin": "plugin:w", "id": "b1", "text": "ok" }],
                    "panels": [],
                    "seq": 2
                })),
                "exec" => Ok(json!({ "ok": true, "stdout": "done" })),
                _ => Ok(Value::Null),
            }
        }

        fn report(&self, _instance: u64, error: &str) {
            let _ = self
                .events
                .send(("report".into(), Value::String(error.to_owned())));
        }
    }

    let (tx, rx) = unbounded();
    let host = Arc::new(WidgetHost {
        calls: Mutex::new(Vec::new()),
        events: tx,
    });
    let rt = Runtime::start(host.clone()).unwrap();

    let done = rt.load(Spec {
        instance: 95,
        name: "widget-plugin".into(),
        source: r#"
            assert(not pcall(thurm.ui.badge.set, { id = "", text = "bad" }))
            assert(not pcall(thurm.ui.badge.set, { id = "b", text = "bad", tone = "magenta" }))
            assert(not pcall(thurm.ui.badge.set, { id = "b", text = "bad", target = "footer" }))
            assert(not pcall(thurm.ui.panel.set, {
                id = "p",
                title = "Dup",
                nodes = {
                    { kind = "button", id = "dup", label = "A" },
                    { kind = "button", id = "dup", label = "B" },
                }
            }))
            assert(not pcall(thurm.ui.panel.set, {
                id = "p",
                title = "Conflict",
                nodes = {
                    { kind = "button", id = "b", label = "A", action = "x.y", on_click = function() end },
                }
            }))

            thurm.ui.badge({
                id = "b1",
                pane = 4,
                text = "main (+2)",
                icon = "git-branch",
                tone = "accent",
                tooltip = "2 changes",
                target = "both",
                order = 5,
            })

            thurm.ui.panel({
                id = "pulse",
                pane = 4,
                title = "Pulse",
                icon = "waveform.path.ecg",
                order = 1,
                nodes = {
                    {
                        kind = "section",
                        title = "Controls",
                        children = {
                            { kind = "list", title = "Empty", items = {} },
                            {
                                kind = "row",
                                children = {
                                    {
                                        kind = "button",
                                        id = "run-btn",
                                        label = "Run",
                                        style = "primary",
                                        on_click = function(ev)
                                            -- Yielding call inside on_click coroutine must work!
                                            local r = thurm.exec({ "echo", "hi" })
                                            thurm.log("clicked", ev.panel_id, ev.button_id, ev.pane, r.stdout)
                                        end
                                    },
                                    {
                                        kind = "button",
                                        id = "err-btn",
                                        label = "Boom",
                                        on_click = function()
                                            error("boom!")
                                        end
                                    }
                                }
                            }
                        }
                    }
                }
            })

            -- Global panel with fallback when ev.pane is set.
            thurm.ui.panel({
                id = "global",
                title = "Global",
                nodes = {
                    {
                        kind = "button",
                        id = "ping",
                        label = "Ping",
                        on_click = function(ev)
                            thurm.log("global-click", tostring(ev.pane))
                        end
                    }
                }
            })

            local snap = thurm.ui.widgets(4)
            assert(#snap.badges == 1 and snap.badges[1].id == "b1")
        "#
        .into(),
        file: "widgets.lua".into(),
        dir: None,
        modules: Default::default(),
        settings: json!({}),
        args: Vec::new(),
        pane: None,
        log: None,
        script: false,
    });
    assert_eq!(
        done.recv_timeout(Duration::from_secs(5)).unwrap(),
        Ok(Value::Null)
    );

    // Verify wire JSON stripped on_click and encoded empty items as [].
    {
        let calls = host.calls.lock().unwrap();
        let panel_call = calls
            .iter()
            .find(|(m, p)| m == "ui.panel.set" && p["id"] == "pulse")
            .map(|(_, p)| p.clone())
            .unwrap();
        let children = panel_call["nodes"][0]["children"].as_array().unwrap();
        assert_eq!(children[0]["items"], json!([]));
        let run_btn = &children[1]["children"][0];
        assert_eq!(run_btn["id"], "run-btn");
        assert!(run_btn.get("on_click").is_none());
    }

    // Trigger on_click for pane-scoped button and global fallback button.
    rt.notice(
        95,
        notice::UI_PANEL_ACTION,
        json!({ "plugin": "plugin:widget-plugin", "panel_id": "pulse", "button_id": "run-btn", "pane": 4, "source": "Thurm.app" }),
    );
    rt.notice(
        95,
        notice::UI_PANEL_ACTION,
        json!({ "plugin": "plugin:widget-plugin", "panel_id": "global", "button_id": "ping", "pane": 7, "source": "Thurm.app" }),
    );
    rt.notice(
        95,
        notice::UI_PANEL_ACTION,
        json!({ "plugin": "plugin:widget-plugin", "panel_id": "pulse", "button_id": "err-btn", "pane": 4, "source": "Thurm.app" }),
    );

    let mut logs = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(5);
    while logs.len() < 3 && Instant::now() < deadline {
        if let Ok((m, p)) = rx.recv_timeout(Duration::from_millis(250))
            && m == "log"
        {
            logs.push((
                p["level"].as_str().unwrap().to_owned(),
                p["message"].as_str().unwrap().to_owned(),
            ));
        }
    }
    assert!(
        logs.contains(&("info".into(), "clicked pulse run-btn 4 done".into())),
        "{logs:?}"
    );
    assert!(
        logs.contains(&("info".into(), "global-click 7".into())),
        "{logs:?}"
    );
    assert!(
        logs.iter()
            .any(|(lvl, msg)| lvl == "error" && msg.contains("pulse/err-btn") && msg.contains("boom!")),
        "{logs:?}"
    );

    // Now test atomic rollback on failed ui.panel.set, followed by callback eviction on update and clear.
    let update_res = rt
        .load(Spec {
            instance: 96,
            name: "evict-test".into(),
            source: r#"
                thurm.ui.panel({
                    id = "p",
                    pane = 2,
                    title = "V1",
                    nodes = {
                        { kind = "button", id = "old", label = "Old", on_click = function() thurm.log("old-v1") end },
                    }
                })
                -- V2 fails on host -> old callback must stay alive!
                local ok = pcall(thurm.ui.panel.set, {
                    id = "p",
                    pane = 2,
                    title = "V2-fail",
                    nodes = {
                        { kind = "button", id = "new", label = "New", on_click = function() thurm.log("new-v2") end },
                    }
                })
                assert(not ok)
            "#
            .into(),
            file: "evict.lua".into(),
            dir: None,
            modules: Default::default(),
            settings: json!({}),
            args: Vec::new(),
            pane: None,
            log: None,
            script: false,
        })
        .recv_timeout(Duration::from_secs(5))
        .unwrap();
    assert_eq!(update_res, Ok(Value::Null));

    // Old callback still works after failed V2 update.
    rt.notice(
        96,
        notice::UI_PANEL_ACTION,
        json!({ "plugin": "plugin:evict-test", "panel_id": "p", "button_id": "old", "pane": 2, "source": "Thurm.app" }),
    );
    let mut saw_old = false;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if let Ok((m, p)) = rx.recv_timeout(Duration::from_millis(100))
            && m == "log"
            && p["message"] == "old-v1"
        {
            saw_old = true;
            break;
        }
    }
    assert!(saw_old, "old callback must remain active when ui.panel.set fails");

    // Register an action on instance 95 to update/clear its panels and verify eviction.
    // Use a dedicated plugin 97 for clean eviction assertions.
    let done97 = rt.load(Spec {
        instance: 97,
        name: "evict2".into(),
        source: r#"
            thurm.ui.panel({
                id = "p",
                pane = 1,
                title = "V1",
                nodes = {
                    { kind = "button", id = "b1", label = "B1", on_click = function() thurm.log("b1-v1") end },
                }
            })
            thurm.action{
                name = "evict2.update",
                run = function()
                    thurm.ui.panel({
                        id = "p",
                        pane = 1,
                        title = "V2",
                        nodes = {
                            { kind = "button", id = "b2", label = "B2", on_click = function() thurm.log("b2-v2") end },
                        }
                    })
                end
            }
            thurm.action{
                name = "evict2.clear",
                run = function()
                    thurm.ui.panel.clear("p", 1)
                    thurm.ui.badge.clear_all()
                end
            }
            thurm.action{
                name = "evict2.clear_all",
                run = function()
                    thurm.ui.panel.clear_all()
                end
            }
        "#
        .into(),
        file: "evict2.lua".into(),
        dir: None,
        modules: Default::default(),
        settings: json!({}),
        args: Vec::new(),
        pane: None,
        log: None,
        script: false,
    });
    assert_eq!(
        done97.recv_timeout(Duration::from_secs(5)).unwrap(),
        Ok(Value::Null)
    );

    // Update panel p -> b1 is evicted, b2 works.
    rt.notice(
        97,
        notice::ACTION_INVOKE,
        json!({ "id": 1, "name": "evict2.update", "ctx": {} }),
    );
    next_for(&rx, "actions.result");
    rt.notice(
        97,
        notice::UI_PANEL_ACTION,
        json!({ "plugin": "plugin:evict2", "panel_id": "p", "button_id": "b1", "pane": 1, "source": "Thurm.app" }),
    );
    rt.notice(
        97,
        notice::UI_PANEL_ACTION,
        json!({ "plugin": "plugin:evict2", "panel_id": "p", "button_id": "b2", "pane": 1, "source": "Thurm.app" }),
    );
    let mut b2_logs = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        if let Ok((m, p)) = rx.recv_timeout(Duration::from_millis(100))
            && m == "log"
        {
            b2_logs.push(p["message"].as_str().unwrap().to_owned());
            if b2_logs.contains(&"b2-v2".to_owned()) {
                break;
            }
        }
    }
    assert_eq!(b2_logs, vec!["b2-v2"]);

    // Clear panel p -> b2 is evicted too.
    rt.notice(
        97,
        notice::ACTION_INVOKE,
        json!({ "id": 2, "name": "evict2.clear", "ctx": {} }),
    );
    next_for(&rx, "actions.result");
    rt.notice(
        97,
        notice::UI_PANEL_ACTION,
        json!({ "plugin": "plugin:evict2", "panel_id": "p", "button_id": "b2", "pane": 1, "source": "Thurm.app" }),
    );
    std::thread::sleep(Duration::from_millis(100));
    let late_logs: Vec<_> = rx
        .try_iter()
        .filter(|(m, _)| m == "log")
        .collect();
    assert!(late_logs.is_empty(), "cleared panel callback must not fire: {late_logs:?}");
}

fn next_for(rx: &Receiver<(String, Value)>, method: &str) -> Value {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        let (m, p) = rx.recv_timeout(left).unwrap_or_else(|_| panic!("no {method}"));
        if m == method {
            return p;
        }
    }
}

#[test]
fn workspace_pulse_example_plugin_exercises_widgets_todos_agent_git_and_undo() {
    use thurm_proto::ext::{BadgeSpec, PanelSpec, validate_badge_spec, validate_panel_spec};

    struct PulseHost {
        calls: Mutex<Vec<(String, Value)>>,
        events: Sender<(String, Value)>,
    }

    impl Host for PulseHost {
        fn call(&self, _instance: u64, method: &str, params: Value) -> Result<Value, String> {
            self.calls
                .lock()
                .unwrap()
                .push((method.to_owned(), params.clone()));
            let _ = self.events.send((method.to_owned(), params.clone()));
            match method {
                "request" => {
                    let req = &params["request"];
                    if *req == json!("FocusHistory") {
                        return Ok(json!({ "FocusHistory": [{ "pane": 4, "focused": true }] }));
                    }
                    if let Some(info) = req.get("PaneInfo") {
                        return Ok(json!({
                            "PaneInfo": {
                                "id": info["pane"],
                                "title": "Claude",
                                "alive": true,
                                "git": {
                                    "root": "/tmp/workspace",
                                    "branch": "main",
                                    "added": 3,
                                    "removed": 1
                                }
                            }
                        }));
                    }
                    if req.get("GitCommits").is_some() {
                        return Ok(json!({
                            "GitCommits": [{
                                "oid": "0123456789abcdef0123456789abcdef01234567",
                                "short_oid": "0123456",
                                "summary": "feat: pulse check",
                                "author": "Builder",
                                "timestamp": 1_700_000_000u64
                            }]
                        }));
                    }
                    if let Some(get) = req.get("TodoGet") {
                        return Ok(json!({
                            "TodoList": {
                                "list": get["list"],
                                "groups": [{
                                    "title": "Pulse",
                                    "items": [
                                        { "id": 1, "text": "Check tests", "status": "done" },
                                        { "id": 2, "text": "Review diff", "status": "active" }
                                    ]
                                }],
                                "next_id": 3,
                                "rev": 1,
                                "updated_at_ms": 100
                            }
                        }));
                    }
                    if let Some(mut_req) = req.get("TodoMutate") {
                        return Ok(json!({
                            "TodoMutated": {
                                "list": mut_req["list"],
                                "added_id": 3
                            }
                        }));
                    }
                    if let Some(exp) = req.get("AgentExplain") {
                        return Ok(json!({
                            "AgentExplanation": {
                                "pane": exp["pane"],
                                "state": { "name": "Claude Code", "kind": "claude", "status": "Working" },
                                "source": "hooks",
                                "rules": [],
                                "screen_tail": "",
                                "idle_ms": 50,
                                "idle_after_ms": 5000
                            }
                        }));
                    }
                    if req.get("ClosePaneUndoable").is_some() || req.get("ClosePane").is_some() {
                        return Ok(json!("Ok"));
                    }
                    if *req == json!("UndoClose") {
                        return Ok(json!({
                            "UndoRestored": {
                                "panes": [{ "id": 44, "title": "sh", "alive": true }]
                            }
                        }));
                    }
                    Ok(Value::Null)
                }
                "panes.open" => Ok(json!({ "pane": 44, "shown": false })),
                "ui.badge.set" => Ok(json!({ "seq": 1 })),
                "ui.badge.clear" => Ok(json!({ "removed": 1 })),
                "ui.panel.set" => Ok(json!({ "seq": 2 })),
                "ui.panel.clear" => Ok(json!({ "removed": 1 })),
                _ => Ok(Value::Null),
            }
        }

        fn report(&self, _instance: u64, error: &str) {
            panic!("workspace-pulse reported error: {error}");
        }
    }

    let (tx, rx) = unbounded();
    let host = Arc::new(PulseHost {
        calls: Mutex::new(Vec::new()),
        events: tx,
    });
    let rt = Runtime::start(host.clone()).unwrap();
    let mut s = spec(
        50,
        include_str!("../../../examples/plugins/workspace-pulse/init.lua"),
        false,
    );
    s.pane = None;
    s.settings = json!({ "refresh_seconds": 60.0 });
    let done = rt.load(s);
    assert_eq!(
        done.recv_timeout(Duration::from_secs(10)).unwrap(),
        Ok(Value::Null)
    );

    // Initial load refreshes focused pane 4 -> badge + panel set.
    let badge = next_for(&rx, "ui.badge.set");
    let badge_spec: BadgeSpec = serde_json::from_value(badge.clone()).unwrap();
    validate_badge_spec(&badge_spec).unwrap();
    assert_eq!(badge_spec.id, "pulse-status");
    assert_eq!(badge_spec.pane, Some(4));
    assert!(badge_spec.text.contains("main"), "{badge_spec:?}");
    assert!(badge_spec.text.contains("1/2"), "{badge_spec:?}");

    let panel = next_for(&rx, "ui.panel.set");
    let panel_spec: PanelSpec = serde_json::from_value(panel.clone()).unwrap();
    validate_panel_spec(&panel_spec).unwrap();
    assert_eq!(panel_spec.id, "workspace-pulse");
    assert_eq!(panel_spec.pane, Some(4));

    // Verify all 3 interactive buttons work via UI_PANEL_ACTION.
    rt.notice(
        50,
        notice::UI_PANEL_ACTION,
        json!({ "plugin": "plugin:test", "panel_id": "workspace-pulse", "button_id": "add-todo", "pane": 4, "source": "Thurm.app" }),
    );
    let toast1 = next_for(&rx, "ui.toast");
    assert!(toast1["text"].as_str().unwrap().contains("#3"), "{toast1}");

    rt.notice(
        50,
        notice::UI_PANEL_ACTION,
        json!({ "plugin": "plugin:test", "panel_id": "workspace-pulse", "button_id": "explain-agent", "pane": 4, "source": "Thurm.app" }),
    );
    let toast2 = next_for(&rx, "ui.toast");
    assert!(toast2["text"].as_str().unwrap().contains("Working"), "{toast2}");

    rt.notice(
        50,
        notice::UI_PANEL_ACTION,
        json!({ "plugin": "plugin:test", "panel_id": "workspace-pulse", "button_id": "test-scratch-undo", "pane": 4, "source": "Thurm.app" }),
    );
    let toast3 = next_for(&rx, "ui.toast");
    assert!(toast3["text"].as_str().unwrap().contains("44"), "{toast3}");

    // Pane close clears both badge and panel for pane 4.
    rt.notice(50, notice::EVENT, json!({ "event": "pane_closed", "id": 4 }));
    let badge_clear = next_for(&rx, "ui.badge.clear");
    assert_eq!(badge_clear, json!({ "id": "pulse-status", "pane": 4 }));
    let panel_clear = next_for(&rx, "ui.panel.clear");
    assert_eq!(panel_clear, json!({ "id": "workspace-pulse", "pane": 4 }));

    // Verify undo round-trip requests were actually sent.
    let calls = host.calls.lock().unwrap();
    assert!(calls.iter().any(|(m, _)| m == "panes.open"));
    assert!(calls.iter().any(|(m, p)| m == "request"
        && p["request"] == json!({ "ClosePaneUndoable": { "pane": 44, "undoable_for_secs": 15 } })));
    assert!(calls.iter().any(|(m, p)| m == "request" && p["request"] == json!("UndoClose")));
}

#[test]
fn plugin_block_lifecycle_define_init_event_key_save_unmount() {
    struct BlockHost {
        events: Sender<(String, Value)>,
    }
    impl Host for BlockHost {
        fn call(&self, _instance: u64, method: &str, params: Value) -> Result<Value, String> {
            let _ = self.events.send((method.to_owned(), params));
            Ok(json!({ "ok": true }))
        }
        fn report(&self, _instance: u64, error: &str) {
            let _ = self.events.send(("report".into(), Value::String(error.to_owned())));
        }
    }
    let (tx, rx) = unbounded();
    let host = Arc::new(BlockHost { events: tx });
    let rt = Runtime::start(host.clone()).unwrap();
    let next_for = |rx: &Receiver<(String, Value)>, want: &str| -> Value {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let (m, p) = rx.recv_timeout(left).unwrap_or_else(|e| panic!("waiting for {want}: {e}"));
            if m == want {
                return p;
            }
            assert_ne!(m, "report", "unexpected lua error: {p}");
        }
    };
    let src = r#"
        local unmounted = false
        thurm.block.define("board", {
            title = "Board",
            icon = "chart.bar",
            init = function(cx, args, saved)
                return {
                    count = (saved and saved.count) or 0,
                    tab = "overview",
                    project = args and args.project or "none",
                }
            end,
            view = function(state, cx)
                return {
                    title = "Board: " .. state.project,
                    nodes = {
                        { kind = "badge", text = "count=" .. tostring(state.count), tone = "success" },
                        { kind = "tabs", id = "t", active = state.tab, tabs = { { id = "overview", label = "Overview" } } },
                    },
                    dock = {
                        { kind = "button", id = "inc", label = "+1", style = "primary" },
                    },
                }
            end,
            event = function(state, ev, cx)
                if ev.kind == "button" and ev.control_id == "inc" then
                    state.count = state.count + 1
                    cx:save()
                elseif ev.kind == "tab" and ev.tab_id then
                    state.tab = ev.tab_id
                end
            end,
            key = function(state, key, cx, mods)
                if key == "Enter" then
                    state.count = state.count + 10
                    cx:save()
                end
            end,
            save = function(state)
                return { count = state.count }
            end,
            unmount = function(state, cx)
                unmounted = true
                thurm.call("ui.toast", { text = "unmounted:" .. tostring(state.count) })
            end,
        })
    "#;
    let done = rt.load(spec(91, src, false));
    assert!(done.recv().unwrap().is_ok());

    let def = next_for(&rx, "blocks.define");
    assert_eq!(def["id"], "board");
    assert_eq!(def["title"], "Board");

    rt.notice(
        91,
        notice::BLOCK_INVOKE_INIT,
        json!({
            "id": "blk-1",
            "plugin": "plugin:test",
            "kind": "board",
            "args": { "project": "thurm" },
            "saved": { "count": 2 },
        }),
    );
    let r1 = next_for(&rx, "blocks.render");
    assert_eq!(r1["title"], "Board: thurm");
    assert_eq!(r1["nodes"][0]["text"], "count=2");
    assert_eq!(r1["dock"].as_array().unwrap().len(), 1);

    rt.notice(
        91,
        notice::BLOCK_INVOKE_EVENT,
        json!({
            "id": "blk-1",
            "kind": "board",
            "event": { "id": "blk-1", "kind": "button", "control_id": "inc" },
            "source": "Thurm.app",
        }),
    );
    let saved1 = next_for(&rx, "blocks.state_save");
    assert_eq!(saved1["state"]["count"], 3);
    let r2 = next_for(&rx, "blocks.render");
    assert_eq!(r2["nodes"][0]["text"], "count=3");

    rt.notice(
        91,
        notice::BLOCK_INVOKE_KEY,
        json!({
            "id": "blk-1",
            "kind": "board",
            "key": "Enter",
            "modifiers": ["shift"],
            "source": "Thurm.app",
        }),
    );
    let saved2 = next_for(&rx, "blocks.state_save");
    assert_eq!(saved2["state"]["count"], 13);
    let r3 = next_for(&rx, "blocks.render");
    assert_eq!(r3["nodes"][0]["text"], "count=13");

    rt.notice(
        91,
        notice::BLOCK_INVOKE_CLOSE,
        json!({ "id": "blk-1", "kind": "board" }),
    );
    let toast = next_for(&rx, "ui.toast");
    assert_eq!(toast["text"], "unmounted:13");
}

#[test]
fn plugin_block_reentrant_guards_async_close_and_define_rollback() {
    struct GuardHost {
        events: Sender<(String, Value)>,
        fail_define: std::sync::atomic::AtomicBool,
        gate_enter: Sender<()>,
        gate_release: Receiver<()>,
    }
    impl Host for GuardHost {
        fn call(&self, _instance: u64, method: &str, params: Value) -> Result<Value, String> {
            let _ = self.events.send((method.to_owned(), params.clone()));
            if method == "exec" && params.get("cmd") == Some(&json!("gate-init")) {
                let _ = self.gate_enter.send(());
                self.gate_release
                    .recv_timeout(Duration::from_secs(5))
                    .map_err(|_| "gate timeout".to_owned())?;
                return Ok(json!({ "ok": true }));
            }
            if method == "blocks.define" && self.fail_define.load(std::sync::atomic::Ordering::SeqCst)
            {
                return Err("define rejected".into());
            }
            Ok(json!({ "ok": true }))
        }
        fn report(&self, _instance: u64, error: &str) {
            let _ = self.events.send(("report".into(), Value::String(error.to_owned())));
        }
    }
    let (tx, rx) = unbounded();
    let (gate_enter_tx, gate_enter_rx) = unbounded();
    let (gate_release_tx, gate_release_rx) = unbounded();
    let host = Arc::new(GuardHost {
        events: tx,
        fail_define: std::sync::atomic::AtomicBool::new(false),
        gate_enter: gate_enter_tx,
        gate_release: gate_release_rx,
    });
    let rt = Runtime::start(host.clone()).unwrap();
    let src = r#"
        thurm.block.define("reent", {
            title = "Reentrant",
            init = function(cx, args, saved)
                if args and args.slow then
                    thurm.call("exec", { cmd = "gate-init" })
                    thurm.call("ui.toast", { text = "init-resumed" })
                end
                return { n = 1, cx = cx }
            end,
            view = function(state, cx)
                -- Re-entrant render and save must be ignored without stack overflow.
                cx:render()
                cx:save()
                return {
                    nodes = { { kind = "text", text = "n=" .. tostring(state.n) } },
                }
            end,
            event = function(state, ev, cx)
                if ev and ev.control_id == "try-bad-redef" then
                    local ok = pcall(function()
                        thurm.block.define("reent", {
                            title = "Broken",
                            view = function() return { nodes = { { kind = "text", text = "broken" } } } end,
                        })
                    end)
                    assert(not ok, "redefine should have failed")
                    thurm.call("ui.toast", { text = "redef-failed" })
                end
            end,
            save = function(state)
                -- Re-entrant save must be ignored without stack overflow.
                if state.cx then state.cx:save() end
                return { n = state.n }
            end,
            unmount = function(state, cx)
                thurm.call("ui.toast", { text = "closed-during-init" })
            end,
        })
    "#;
    let done = rt.load(spec(92, src, false));
    assert!(done.recv().unwrap().is_ok());

    // Normal init triggers exactly one render and one save (no infinite recursion).
    rt.notice(
        92,
        notice::BLOCK_INVOKE_INIT,
        json!({ "id": "blk-r", "plugin": "plugin:test", "kind": "reent", "args": {} }),
    );
    let mut renders = 0;
    let mut saves = 0;
    let mut saw_ready = false;
    let ready_deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < ready_deadline {
        let (m, p) = rx
            .recv_timeout(Duration::from_secs(2))
            .expect("expected normal init completion");
        assert_ne!(m, "report", "unexpected lua error: {p}");
        if m == "blocks.render" && p["id"] == "blk-r" {
            renders += 1;
        } else if m == "blocks.state_save" && p["id"] == "blk-r" {
            saves += 1;
        } else if m == "blocks.ready" && p["id"] == "blk-r" {
            saw_ready = true;
            break;
        }
    }
    assert!(saw_ready, "expected blocks.ready after normal init");
    assert_eq!(renders, 1, "re-entrant cx:render inside view must be guarded");
    assert_eq!(saves, 1, "re-entrant cx:save must run at most once without recursing");

    // Async init gated on exec: send close while init is parked, wait for unmount, then release
    // init and wait for init-resumed + a queue barrier before asserting blk-slow never rendered.
    rt.notice(
        92,
        notice::BLOCK_INVOKE_INIT,
        json!({ "id": "blk-slow", "plugin": "plugin:test", "kind": "reent", "args": { "slow": true } }),
    );
    gate_enter_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("init did not reach gated exec");
    rt.notice(
        92,
        notice::BLOCK_INVOKE_CLOSE,
        json!({ "id": "blk-slow", "kind": "reent" }),
    );
    let mut slow_unmounted = false;
    let mut slow_rendered = false;
    let unmount_deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < unmount_deadline {
        let (m, p) = rx
            .recv_timeout(Duration::from_secs(2))
            .expect("expected closed-during-init unmount");
        assert_ne!(m, "report", "unexpected lua error: {p}");
        if m == "blocks.render" && p["id"] == "blk-slow" {
            slow_rendered = true;
        }
        if m == "ui.toast" && p["text"] == "closed-during-init" {
            slow_unmounted = true;
            break;
        }
    }
    assert!(slow_unmounted, "close during yielding init must invoke unmount");
    gate_release_tx.send(()).unwrap();
    let mut saw_resumed = false;
    let resume_deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < resume_deadline {
        let (m, p) = rx
            .recv_timeout(Duration::from_secs(2))
            .expect("expected init-resumed marker");
        assert_ne!(m, "report", "unexpected lua error: {p}");
        if m == "blocks.render" && p["id"] == "blk-slow" {
            slow_rendered = true;
        }
        if m == "ui.toast" && p["text"] == "init-resumed" {
            saw_resumed = true;
            break;
        }
    }
    assert!(saw_resumed, "init did not resume after gate release");
    // Queue barrier: send a synchronous call via redefine failure probe below and drain first.
    let barrier = rt.load(spec(93, r#"thurm.call("ui.toast", { text = "barrier" })"#, false));
    assert!(barrier.recv().unwrap().is_ok());
    while let Ok((m, p)) = rx.try_recv() {
        assert_ne!(m, "report", "unexpected lua error: {p}");
        if m == "blocks.render" && p["id"] == "blk-slow" {
            slow_rendered = true;
        }
    }
    assert!(!slow_rendered, "closed block must not render after init resumes");

    // Rejected blocks.define in the SAME VM must not clobber the original definition.
    host.fail_define.store(true, std::sync::atomic::Ordering::SeqCst);
    rt.notice(
        92,
        notice::BLOCK_INVOKE_EVENT,
        json!({
            "id": "blk-r",
            "kind": "reent",
            "event": { "id": "blk-r", "kind": "button", "control_id": "try-bad-redef" },
            "source": "test",
        }),
    );
    let mut saw_redef_failed = false;
    let redef_deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < redef_deadline {
        let (m, p) = rx
            .recv_timeout(Duration::from_secs(2))
            .expect("expected redef-failed signal");
        assert_ne!(m, "report", "unexpected lua error: {p}");
        if m == "ui.toast" && p["text"] == "redef-failed" {
            saw_redef_failed = true;
            break;
        }
    }
    assert!(saw_redef_failed, "failed redefine did not execute in original VM");

    rt.notice(
        92,
        notice::BLOCK_INVOKE_INIT,
        json!({ "id": "blk-after-fail", "plugin": "plugin:test", "kind": "reent", "args": {} }),
    );
    let mut after_text = None;
    let after_deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < after_deadline {
        let (m, p) = rx
            .recv_timeout(Duration::from_secs(2))
            .expect("expected blk-after-fail render");
        assert_ne!(m, "report", "unexpected lua error: {p}");
        if m == "blocks.render" && p["id"] == "blk-after-fail" {
            after_text = p["nodes"][0]["text"].as_str().map(str::to_owned);
            break;
        }
    }
    assert_eq!(after_text.as_deref(), Some("n=1"), "original block def must stay intact");
}

#[test]
fn plugin_block_preserves_nulls_queues_interactions_coalesces_and_validates() {
    use std::sync::atomic::AtomicUsize;

    struct BlockHost {
        events: Sender<(String, Value)>,
        save_count: AtomicUsize,
        release_save: (Mutex<bool>, std::sync::Condvar),
    }
    impl Host for BlockHost {
        fn call(&self, _instance: u64, method: &str, params: Value) -> Result<Value, String> {
            let _ = self.events.send((method.to_owned(), params.clone()));
            if method == "blocks.state_save" && params["id"] == "blk-coal" {
                let n = self.save_count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if n == 0 {
                    let mut go = self.release_save.0.lock().unwrap();
                    while !*go {
                        go = self
                            .release_save
                            .1
                            .wait_timeout(go, Duration::from_secs(2))
                            .unwrap()
                            .0;
                    }
                }
            }
            Ok(json!({ "ok": true }))
        }
        fn report(&self, _instance: u64, error: &str) {
            let _ = self.events.send(("report".into(), Value::String(error.to_owned())));
        }
    }

    let (tx, rx) = unbounded();
    let host = Arc::new(BlockHost {
        events: tx,
        save_count: AtomicUsize::new(0),
        release_save: (Mutex::new(false), std::sync::Condvar::new()),
    });
    let rt = Runtime::start(host.clone()).unwrap();
    let src = r#"
        thurm.block.define("full", {
            title = "Full",
            init = function(cx, args, saved)
                -- Explicit JSON null fields in saved must survive as thurm.json.null.
                local cursor_is_null = (saved and saved.cursor == thurm.json.null) == true
                local nested_is_null = (saved and saved.nested and saved.nested.filter == thurm.json.null) == true
                assert(cursor_is_null, "expected saved.cursor == thurm.json.null")
                assert(nested_is_null, "expected saved.nested.filter == thurm.json.null")
                if args and args.slow then
                    thurm.call("ui.toast", { text = "full-init-entered" })
                    thurm.sleep(0.15)
                end
                return { log = { "init" }, v = 1 }
            end,
            view = function(state, cx)
                if state.slow_view_once then
                    state.slow_view_once = false
                    thurm.call("ui.toast", { text = "coal-view-entered" })
                    thurm.sleep(0.15)
                end
                if state.bad_button then
                    return {
                        nodes = { { kind = "button", id = "b", label = "B", on_click = function() end } },
                    }
                end
                if state.bad_table then
                    return {
                        nodes = { { kind = "table", selectable = true, columns = {}, rows = {} } },
                    }
                end
                if state.bad_cols then
                    return {
                        nodes = { { kind = "table", id = "t", columns = { extra = 1 }, rows = {} } },
                    }
                end
                if state.bad_tabs then
                    return {
                        nodes = { { kind = "tabs", id = "ts", tabs = { extra = 1 } } },
                    }
                end
                if state.bad_stats then
                    return {
                        nodes = { { kind = "stats", items = { extra = 1 } } },
                    }
                end
                return {
                    nodes = {
                        { kind = "text", text = table.concat(state.log, ",") .. "|v=" .. tostring(state.v) },
                        {
                            kind = "table",
                            id = "tbl-main",
                            selectable = true,
                            columns = { { id = "c1", label = "Col" } },
                            rows = { { id = "r1", cells = { "val" } } },
                        },
                    },
                }
            end,
            event = function(state, ev, cx)
                if ev.control_id == "slow-view" then
                    state.slow_view_once = true
                    return
                end
                if ev.control_id == "bump2" then
                    state.v = 2
                    cx:render()
                    cx:save()
                    return
                end
                if ev.control_id == "bump3" then
                    state.v = 3
                    cx:save()
                    return
                end
                if ev.control_id == "save-nil" then
                    state.save_nil = true
                    cx:save()
                    return
                end
                state.log[#state.log + 1] = "ev:" .. tostring(ev.control_id)
                if ev.control_id == "bad_button" then state.bad_button = true end
                if ev.control_id == "bad_table" then state.bad_table = true end
                if ev.control_id == "bad_cols" then state.bad_cols = true end
                if ev.control_id == "bad_tabs" then state.bad_tabs = true end
                if ev.control_id == "bad_stats" then state.bad_stats = true end
            end,
            key = function(state, key, cx, mods)
                state.log[#state.log + 1] = "key:" .. key
            end,
            save = function(state)
                if state.save_nil then return nil end
                return { v = state.v }
            end,
        })
    "#;
    let done = rt.load(spec(94, src, false));
    assert!(done.recv().unwrap().is_ok());

    // 1) Explicit nulls in saved survive, and interactions arriving during yielding init are
    // queued and flushed in order after initial render.
    rt.notice(
        94,
        notice::BLOCK_INVOKE_INIT,
        json!({
            "id": "blk-q",
            "plugin": "plugin:test",
            "kind": "full",
            "args": { "slow": true },
            "saved": { "cursor": null, "nested": { "filter": null } },
        }),
    );
    loop {
        let (m, p) = rx.recv_timeout(Duration::from_secs(2)).expect("init-entered");
        assert_ne!(m, "report", "unexpected lua error: {p}");
        if m == "ui.toast" && p["text"] == "full-init-entered" {
            break;
        }
    }
    rt.notice(
        94,
        notice::BLOCK_INVOKE_EVENT,
        json!({
            "id": "blk-q",
            "kind": "full",
            "event": { "id": "blk-q", "kind": "button", "control_id": "first" },
            "source": "test",
        }),
    );
    rt.notice(
        94,
        notice::BLOCK_INVOKE_KEY,
        json!({ "id": "blk-q", "kind": "full", "key": "j", "source": "test" }),
    );
    let mut texts = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline && texts.len() < 3 {
        let (m, p) = rx.recv_timeout(Duration::from_secs(2)).expect("render");
        assert_ne!(m, "report", "unexpected lua error: {p}");
        if m == "blocks.render" && p["id"] == "blk-q" {
            assert_eq!(p["nodes"][1]["id"], "tbl-main");
            texts.push(p["nodes"][0]["text"].as_str().unwrap().to_owned());
        }
    }
    assert_eq!(texts, vec!["init|v=1", "init,ev:first|v=1", "init,ev:first,key:j|v=1"]);

    // 2) Concurrent render and save from other coroutines while in flight must coalesce
    // and run again with the newer state (v=3).
    rt.notice(
        94,
        notice::BLOCK_INVOKE_INIT,
        json!({
            "id": "blk-coal",
            "plugin": "plugin:test",
            "kind": "full",
            "args": {},
            "saved": { "cursor": null, "nested": { "filter": null } },
        }),
    );
    loop {
        let (m, p) = rx.recv_timeout(Duration::from_secs(2)).expect("init render");
        assert_ne!(m, "report", "unexpected lua error: {p}");
        if m == "blocks.render" && p["id"] == "blk-coal" {
            break;
        }
    }
    // Start a yielding view() call.
    rt.notice(
        94,
        notice::BLOCK_INVOKE_EVENT,
        json!({
            "id": "blk-coal",
            "kind": "full",
            "event": { "id": "blk-coal", "kind": "button", "control_id": "slow-view" },
            "source": "test",
        }),
    );
    loop {
        let (m, p) = rx.recv_timeout(Duration::from_secs(2)).expect("coal-view-entered");
        assert_ne!(m, "report", "unexpected lua error: {p}");
        if m == "ui.toast" && p["text"] == "coal-view-entered" {
            break;
        }
    }
    // While view() is yielded, trigger bump2 (sets render_pending and starts async state_save v=2).
    rt.notice(
        94,
        notice::BLOCK_INVOKE_EVENT,
        json!({
            "id": "blk-coal",
            "kind": "full",
            "event": { "id": "blk-coal", "kind": "button", "control_id": "bump2" },
            "source": "test",
        }),
    );
    loop {
        let (m, p) = rx.recv_timeout(Duration::from_secs(2)).expect("save v=2");
        assert_ne!(m, "report", "unexpected lua error: {p}");
        if m == "blocks.state_save" && p["id"] == "blk-coal" {
            assert_eq!(p["state"]["v"], 2);
            break;
        }
    }
    // While state_save(v=2) is blocked on the worker thread, trigger bump3 (sets save_pending).
    rt.notice(
        94,
        notice::BLOCK_INVOKE_EVENT,
        json!({
            "id": "blk-coal",
            "kind": "full",
            "event": { "id": "blk-coal", "kind": "button", "control_id": "bump3" },
            "source": "test",
        }),
    );
    std::thread::sleep(Duration::from_millis(20));
    {
        *host.release_save.0.lock().unwrap() = true;
        host.release_save.1.notify_all();
    }
    let mut saw_v3_render = false;
    let mut saw_v3_save = false;
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline && !(saw_v3_render && saw_v3_save) {
        let (m, p) = rx.recv_timeout(Duration::from_secs(2)).expect("coalesced v=3");
        assert_ne!(m, "report", "unexpected lua error: {p}");
        if m == "blocks.render" && p["id"] == "blk-coal"
            && p["nodes"][0]["text"].as_str().unwrap().contains("v=3")
        {
            saw_v3_render = true;
        }
        if m == "blocks.state_save" && p["id"] == "blk-coal" && p["state"]["v"] == 3 {
            saw_v3_save = true;
        }
    }
    assert!(saw_v3_render, "concurrent cx:render must coalesce and re-render with v=3");
    assert!(saw_v3_save, "concurrent cx:save must coalesce and save v=3");

    // 3) Saving nil sends explicit "state": null.
    rt.notice(
        94,
        notice::BLOCK_INVOKE_EVENT,
        json!({
            "id": "blk-q",
            "kind": "full",
            "event": { "id": "blk-q", "kind": "button", "control_id": "save-nil" },
            "source": "test",
        }),
    );
    let mut saw_explicit_null_save = false;
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline && !saw_explicit_null_save {
        let (m, p) = rx.recv_timeout(Duration::from_secs(2)).expect("save-nil");
        assert_ne!(m, "report", "unexpected lua error: {p}");
        if m == "blocks.state_save" && p["id"] == "blk-q" {
            let obj = p.as_object().unwrap();
            assert!(obj.contains_key("state") && obj["state"].is_null());
            saw_explicit_null_save = true;
        }
    }
    assert!(saw_explicit_null_save);

    // 4) Block button on_click, selectable table without id, and non-array hash tables are rejected.
    for (ctrl, expect) in [
        ("bad_button", "on_click"),
        ("bad_table", "id"),
        ("bad_cols", "table.columns"),
        ("bad_tabs", "tabs.tabs"),
        ("bad_stats", "stats.items"),
    ] {
        let bid = format!("blk-{ctrl}");
        rt.notice(
            94,
            notice::BLOCK_INVOKE_INIT,
            json!({
                "id": bid,
                "plugin": "plugin:test",
                "kind": "full",
                "args": {},
                "saved": { "cursor": null, "nested": { "filter": null } },
            }),
        );
        loop {
            let (m, p) = rx.recv_timeout(Duration::from_secs(2)).expect("init render");
            if m == "blocks.render" && p["id"] == bid {
                break;
            }
        }
        rt.notice(
            94,
            notice::BLOCK_INVOKE_EVENT,
            json!({
                "id": bid,
                "kind": "full",
                "event": { "id": bid, "kind": "button", "control_id": ctrl },
                "source": "test",
            }),
        );
        let mut saw_err = false;
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && !saw_err {
            let (m, p) = rx.recv_timeout(Duration::from_secs(2)).expect("log error");
            if m == "log" && p["level"] == "error" {
                let msg = p["message"].as_str().unwrap_or_default();
                assert!(msg.contains(expect), "{ctrl}: expected {expect:?} in {msg:?}");
                saw_err = true;
            }
        }
        assert!(saw_err, "{ctrl}: expected validation error");
    }
}

#[test]
fn plugin_block_failed_init_reports_blocks_init_failed_and_yield_queue_stays_fifo() {
    struct GateHost {
        tx: std::sync::mpsc::Sender<(String, Value)>,
        entered_a: (std::sync::Mutex<bool>, std::sync::Condvar),
        release_a: (std::sync::Mutex<bool>, std::sync::Condvar),
    }
    impl Host for GateHost {
        fn call(&self, _plugin: u64, method: &str, params: Value) -> Result<Value, String> {
            let _ = self.tx.send((method.to_owned(), params.clone()));
            if method == "ui.toast" && params["text"] == "enter-a" {
                *self.entered_a.0.lock().unwrap() = true;
                self.entered_a.1.notify_all();
                let mut g = self.release_a.0.lock().unwrap();
                while !*g {
                    let (ng, res) = self
                        .release_a
                        .1
                        .wait_timeout(g, Duration::from_secs(2))
                        .unwrap();
                    assert!(!res.timed_out(), "timed out waiting for release_a");
                    g = ng;
                }
            }
            if method == "blocks.define" {
                return Ok(json!({ "ok": true }));
            }
            if method == "blocks.render" {
                return Ok(json!({ "seq": 1 }));
            }
            if method == "blocks.ready" {
                return Ok(json!({ "ok": true, "seq": 2 }));
            }
            if method == "blocks.init_failed" {
                return Ok(json!({ "ok": true, "seq": 3 }));
            }
            Ok(json!({ "ok": true }))
        }

        fn report(&self, _instance: u64, error: &str) {
            let _ = self.tx.send(("report".to_owned(), json!(error)));
        }
    }

    let (tx, rx) = std::sync::mpsc::channel();
    let host = Arc::new(GateHost {
        tx,
        entered_a: (std::sync::Mutex::new(false), std::sync::Condvar::new()),
        release_a: (std::sync::Mutex::new(false), std::sync::Condvar::new()),
    });
    let rt = Runtime::start(host.clone()).unwrap();
    let src = r#"
        thurm.block.define("bad", {
            title = "Bad",
            init = function() error("kaboom") end,
            view = function() return { nodes = {} } end,
        })
        thurm.block.define("fifo", {
            title = "FIFO",
            init = function() return { seq = "" } end,
            key = function(state, key, cx)
                if key == "A" then
                    thurm.call("ui.toast", { text = "enter-a" })
                end
                state.seq = state.seq .. key
            end,
            view = function(state)
                return { nodes = { { kind = "text", text = state.seq } } }
            end,
        })
    "#;
    rt.load(spec(95, src, false)).recv().unwrap().unwrap();

    // 1) Throwing init notifies blocks.init_failed before discarding the instance.
    rt.notice(
        95,
        notice::BLOCK_INVOKE_INIT,
        json!({ "id": "blk-bad", "plugin": "plugin:test", "kind": "bad", "args": {} }),
    );
    let mut saw_failed = false;
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline && !saw_failed {
        let (m, p) = rx.recv_timeout(Duration::from_secs(2)).expect("init_failed");
        if m == "blocks.init_failed" && p["id"] == "blk-bad" {
            assert!(p["error"].as_str().unwrap_or_default().contains("kaboom"));
            saw_failed = true;
        }
    }
    assert!(saw_failed, "expected blocks.init_failed notice");

    // 2) Yielding first handler keeps B and new key C strictly behind A -> "ABC".
    rt.notice(
        95,
        notice::BLOCK_INVOKE_INIT,
        json!({ "id": "blk-fifo", "plugin": "plugin:test", "kind": "fifo", "args": {} }),
    );
    loop {
        let (m, p) = rx.recv_timeout(Duration::from_secs(2)).expect("fifo ready");
        if m == "blocks.ready" && p["id"] == "blk-fifo" {
            break;
        }
    }
    rt.notice(
        95,
        notice::BLOCK_INVOKE_KEY,
        json!({ "id": "blk-fifo", "kind": "fifo", "key": "A", "source": "test" }),
    );
    rt.notice(
        95,
        notice::BLOCK_INVOKE_KEY,
        json!({ "id": "blk-fifo", "kind": "fifo", "key": "B", "source": "test" }),
    );
    {
        let mut g = host.entered_a.0.lock().unwrap();
        while !*g {
            let (ng, res) = host
                .entered_a
                .1
                .wait_timeout(g, Duration::from_secs(2))
                .unwrap();
            assert!(!res.timed_out(), "timed out waiting for handler A");
            g = ng;
        }
    }
    // Send C while A is suspended.
    rt.notice(
        95,
        notice::BLOCK_INVOKE_KEY,
        json!({ "id": "blk-fifo", "kind": "fifo", "key": "C", "source": "test" }),
    );
    std::thread::sleep(Duration::from_millis(20));
    {
        *host.release_a.0.lock().unwrap() = true;
        host.release_a.1.notify_all();
    }
    let mut saw_abc = false;
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline && !saw_abc {
        let (m, p) = rx.recv_timeout(Duration::from_secs(2)).expect("fifo render");
        if m == "blocks.render" && p["id"] == "blk-fifo" {
            let text = p["nodes"][0]["text"].as_str().unwrap_or_default();
            assert!(
                text.is_empty() || text == "A" || text == "AB" || text == "ABC",
                "out-of-order key replay observed: {text:?}"
            );
            if text == "ABC" {
                saw_abc = true;
            }
        }
    }
    assert!(saw_abc, "expected final state ABC");
}

#[test]
fn closed_block_late_init_failure_does_not_poison_replacement() {
    struct InitGateHost {
        tx: std::sync::mpsc::Sender<(String, serde_json::Value)>,
        entered_first: (std::sync::Mutex<u32>, std::sync::Condvar),
        release_first: (std::sync::Mutex<bool>, std::sync::Condvar),
    }

    impl Host for InitGateHost {
        fn call(&self, _instance: u64, method: &str, params: serde_json::Value) -> Result<serde_json::Value, String> {
            let _ = self.tx.send((method.to_owned(), params));
            if method == "ui.confirm" {
                let mut count = self.entered_first.0.lock().unwrap();
                *count += 1;
                let this_call = *count;
                self.entered_first.1.notify_all();
                drop(count);
                if this_call == 1 {
                    let mut rel = self.release_first.0.lock().unwrap();
                    while !*rel {
                        let (ng, res) = self
                            .release_first
                            .1
                            .wait_timeout(rel, Duration::from_secs(2))
                            .unwrap();
                        assert!(!res.timed_out(), "timed out waiting for release_first");
                        rel = ng;
                    }
                    return Err("late first init boom".into());
                }
            }
            if method == "blocks.render" {
                return Ok(json!({ "seq": 1 }));
            }
            Ok(json!({ "ok": true }))
        }

        fn report(&self, _instance: u64, error: &str) {
            let _ = self.tx.send(("report".to_owned(), json!(error)));
        }
    }

    let (tx, rx) = std::sync::mpsc::channel();
    let host = Arc::new(InitGateHost {
        tx,
        entered_first: (std::sync::Mutex::new(0), std::sync::Condvar::new()),
        release_first: (std::sync::Mutex::new(false), std::sync::Condvar::new()),
    });
    let rt = Runtime::start(host.clone()).unwrap();
    let src = r#"
        thurm.block.define("racy", {
            title = "Racy",
            init = function()
                local _, err = thurm.call("ui.confirm", { title = "wait" })
                if err then error(err) end
                return { ok = true }
            end,
            view = function(state)
                return { nodes = { { kind = "text", text = state.ok and "ready" or "pending" } } }
            end,
        })
    "#;
    rt.load(spec(96, src, false)).recv().unwrap().unwrap();

    // Start first opening (generation 1) and wait until its init suspends.
    rt.notice(
        96,
        notice::BLOCK_INVOKE_INIT,
        json!({ "id": "blk-race", "kind": "racy", "generation": 1 }),
    );
    {
        let mut g = host.entered_first.0.lock().unwrap();
        while *g < 1 {
            let (ng, res) = host
                .entered_first
                .1
                .wait_timeout(g, Duration::from_secs(2))
                .unwrap();
            assert!(!res.timed_out(), "timed out waiting for first init");
            g = ng;
        }
    }

    // Close and reopen the same explicit ID with generation 2.
    rt.notice(96, notice::BLOCK_INVOKE_CLOSE, json!({ "id": "blk-race" }));
    rt.notice(
        96,
        notice::BLOCK_INVOKE_INIT,
        json!({ "id": "blk-race", "kind": "racy", "generation": 2 }),
    );
    {
        let mut g = host.entered_first.0.lock().unwrap();
        while *g < 2 {
            let (ng, res) = host
                .entered_first
                .1
                .wait_timeout(g, Duration::from_secs(2))
                .unwrap();
            assert!(!res.timed_out(), "timed out waiting for replacement init");
            g = ng;
        }
    }

    // Release first init so it throws; it must NOT send blocks.init_failed.
    {
        *host.release_first.0.lock().unwrap() = true;
        host.release_first.1.notify_all();
    }

    let mut saw_ready_gen2 = false;
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok((m, p)) => {
                assert_ne!(
                    m, "blocks.init_failed",
                    "stale closed init must not report blocks.init_failed: {p}"
                );
                if m == "blocks.ready" && p["id"] == "blk-race" && p["generation"] == 2 {
                    saw_ready_gen2 = true;
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) if saw_ready_gen2 => break,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    assert!(saw_ready_gen2, "expected replacement blocks.ready with generation 2");
}


#[test]
fn lens_define_parse_render_and_undefine() {
    struct LensHost {
        events: Sender<(String, Value)>,
    }
    impl Host for LensHost {
        fn call(&self, _instance: u64, method: &str, params: Value) -> Result<Value, String> {
            let _ = self.events.send((method.to_owned(), params));
            Ok(json!({ "ok": true }))
        }
        fn report(&self, _instance: u64, error: &str) {
            let _ = self.events.send(("report".to_owned(), json!(error)));
        }
    }
    let (tx, rx) = unbounded();
    let host = Arc::new(LensHost { events: tx });
    let rt = Runtime::start(host).unwrap();
    let next_for = |rx: &Receiver<(String, Value)>, want: &str| -> Value {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let (m, p) = rx
                .recv_timeout(left)
                .unwrap_or_else(|e| panic!("waiting for {want}: {e}"));
            if m == want {
                return p;
            }
            assert_ne!(m, "report", "unexpected lua error: {p}");
        }
    };
    let src = r#"
        thurm.lens.define("demo.echo", {
            title = "Demo Echo",
            match = { "echo *" },
            priority = 10,
            parse = function(run, lines)
                if #lines == 0 then return nil end
                if lines[1].text == "empty_table" then
                    return {
                        {
                            kind = "table",
                            columns = { { id = "c", label = "Col" } },
                            rows = {},
                            empty_text = "No rows",
                        }
                    }
                end
                return {
                    { kind = "badge", text = lines[1].text, tone = "accent" }
                }
            end,
        })
        thurm.on("test_undefine", function()
            thurm.lens.undefine("demo.echo")
        end)
        thurm.on("test_marker", function()
            thurm.log("marker_done")
        end)
    "#;
    let done = rt.load(spec(94, src, false));
    assert!(done.recv().unwrap().is_ok());

    let def = next_for(&rx, "lenses.define");
    assert_eq!(def["id"], "demo.echo");
    assert_eq!(def["title"], "Demo Echo");
    assert_eq!(def["patterns"], json!(["echo *"]));
    assert_eq!(def["priority"], 10);

    rt.notice(
        94,
        notice::LENS_INVOKE_PARSE,
        json!({
            "pane": 7,
            "block_id": 42,
            "lens_id": "demo.echo",
            "command": "echo",
            "exit_code": 0,
            "lines": [{ "text": "hello", "links": [] }],
        }),
    );
    let rendered = next_for(&rx, "lenses.render");
    assert_eq!(rendered["pane"], 7);
    assert_eq!(rendered["block_id"], 42);
    assert_eq!(rendered["lens_id"], "demo.echo");
    assert_eq!(rendered["nodes"][0]["kind"], "badge");
    assert_eq!(rendered["nodes"][0]["text"], "hello");

    // #49: Empty rows table serializes as JSON array `[]`, not object `{}`.
    rt.notice(
        94,
        notice::LENS_INVOKE_PARSE,
        json!({
            "pane": 7,
            "block_id": 43,
            "lens_id": "demo.echo",
            "command": "echo",
            "exit_code": 0,
            "lines": [{ "text": "empty_table", "links": [] }],
        }),
    );
    let rendered_empty = next_for(&rx, "lenses.render");
    assert_eq!(rendered_empty["nodes"][0]["rows"], json!([]));

    // #67: Exercise undefine before unloading and confirm subsequent parse sends no render.
    rt.notice(94, notice::EVENT, json!({ "event": "test_undefine" }));
    let undef = next_for(&rx, "lenses.undefine");
    assert_eq!(undef["id"], "demo.echo");

    rt.notice(
        94,
        notice::LENS_INVOKE_PARSE,
        json!({
            "pane": 7,
            "block_id": 44,
            "lens_id": "demo.echo",
            "command": "echo",
            "exit_code": 0,
            "lines": [{ "text": "after_undefine", "links": [] }],
        }),
    );
    rt.notice(94, notice::EVENT, json!({ "event": "test_marker" }));
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    loop {
        let (method, params) = rx
            .recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
            .expect("expected marker log");
        assert_ne!(method, "lenses.render", "undefined lens must not render");
        if method == "log" && params.to_string().contains("marker_done") {
            break;
        }
    }

    rt.unload(94);
}
