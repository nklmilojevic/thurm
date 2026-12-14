use super::*;
use codex::Access;
use std::sync::mpsc;

// Run explicitly with THURM_SMOKE pointing at a disposable absolute directory.
// These checks stop at initialization. No model prompt is sent.
fn smoke(id: &str, write: bool) {
    let home = PathBuf::from(env::var_os("THURM_SMOKE").expect("set THURM_SMOKE"));
    assert!(home.is_absolute() && home.is_dir());
    let cwd = home.join("project");
    std::fs::create_dir_all(&cwd).unwrap();
    std::fs::create_dir_all(home.join("codex")).unwrap();
    let mut cmd = command(id).unwrap();
    let path = cmd
        .get_envs()
        .find(|(k, _)| *k == "PATH")
        .unwrap()
        .1
        .unwrap()
        .to_owned();
    let sdk = cmd
        .get_envs()
        .filter_map(|(k, v)| {
            k.to_str()?
                .starts_with("THURM_SDK_")
                .then_some((k.to_owned(), v?.to_owned()))
        })
        .collect::<Vec<_>>();
    cmd.env_clear()
        .envs(sdk)
        .env("PATH", path)
        .env("HOME", &home)
        .env("CODEX_HOME", home.join("codex"))
        .env("PI_CODING_AGENT_DIR", home.join("pi"))
        .env("CLAUDE_CONFIG_DIR", home.join("claude"))
        .env("OPENCODE_DISABLE_MODELS_FETCH", "1");
    restrict_paths(&mut cmd, &cwd, &[]).unwrap();
    native_directory(&mut cmd, id, &cwd);
    if id == "pi" {
        pi::configure(&mut cmd, &json!({}));
    }
    if id == "codex" {
        let profile = write.then(|| {
            let managed = home.join("managed");
            std::fs::create_dir_all(&managed).unwrap();
            codex::checked_home(&managed, &home.join("codex")).unwrap()
        });
        codex::configure(&mut cmd, &cwd, profile).unwrap()
    }
    let _profile = (id == "opencode")
        .then(|| sdk::Profile::create(&mut cmd))
        .transpose()
        .unwrap();
    let (_tx, rx) = mpsc::channel();
    let mut p = Process::start(&mut cmd, rx).unwrap();
    let input = json!({"provider":id,"cwd":cwd});
    match id {
        "codex" => {
            codex::open(
                &mut p,
                &input,
                Access::standard(write),
                &mut Default::default(),
            )
            .unwrap();
        }
        "pi" => {
            let state = pi::state(&mut p, &mut Steering::default()).unwrap();
            assert!(state["sessionId"].is_string());
            assert!(state["sessionFile"].is_null());
        }
        "acp" => {
            assert!(acp::initialize(&mut p).unwrap().is_object());
        }
        _ => sdk::start(&mut p, &input).unwrap(),
    }
}
#[test]
#[ignore]
fn live_codex_read() {
    smoke("codex", false)
}
#[test]
#[ignore]
fn live_codex_write() {
    smoke("codex", true)
}
#[test]
#[ignore]
fn live_pi() {
    smoke("pi", false)
}
#[test]
#[ignore]
fn live_acp() {
    smoke("acp", false)
}
#[test]
#[ignore]
fn live_claude() {
    smoke("claude", false)
}
#[test]
#[ignore]
fn live_opencode() {
    smoke("opencode", false)
}

fn fixture(script: &str) -> (mpsc::Sender<Value>, Process) {
    let mut cmd = Command::new("/bin/sh");
    cmd.env_clear()
        .env("PATH", "/usr/bin:/bin")
        .args(["-ec", script]);
    let (tx, rx) = mpsc::channel();
    (tx, Process::start(&mut cmd, rx).unwrap())
}

const OPEN: &str = r#"
read -r init
echo '{"id":1,"result":{}}'
read -r initialized
read -r config
echo '{"id":2,"result":{"layers":[],"config":{"mcp_servers":{"demo":{"enabled":true}}}}}'
read -r start
case "$start" in *'"mcp_servers.demo.enabled":false'*) ;; *) exit 1;; esac
case "$start" in *thread/resume*) ;; *) exit 1;; esac
echo '{"id":3,"result":{"thread":{"id":"s","environments":[{"environmentId":"local","cwd":"/work","runtimeWorkspaceRoots":["/work"]}]},"runtimeWorkspaceRoots":["/work"],"model":"m","cwd":"/work","approvalPolicy":"on-request","approvalsReviewer":"user","sandbox":{"type":"workspaceWrite","networkAccess":false,"excludeTmpdirEnvVar":true,"excludeSlashTmp":true,"writableRoots":[]}}}'
read -r turn
echo '{"id":4,"result":{"turn":{"id":"t"}}}'
"#;

fn full_access_result(method: &str, cwd: &Path) -> Value {
    json!({
        "thread":{"id":"s","ephemeral":method=="thread/start","environments":[
            {"environmentId":"local","cwd":cwd,"runtimeWorkspaceRoots":[cwd]}
        ]},
        "runtimeWorkspaceRoots":[cwd],"model":"m","cwd":cwd,
        "approvalPolicy":"never","approvalsReviewer":"user","sandbox":{"type":"dangerFullAccess"}
    })
}

fn full_access_script(method: &str, result: &Value) -> String {
    let init = OPEN.split_once("read -r start").unwrap().0;
    format!(
        r#"{init}
read -r start
case "$start" in *{method}*) ;; *) exit 1;; esac
case "$start" in *'"approvalPolicy":"never"'*) ;; *) exit 1;; esac
case "$start" in *'"sandbox":"danger-full-access"'*) ;; *) exit 1;; esac
case "$start" in *environments*|*sandbox_workspace_write*) exit 1;; esac
echo '{{"id":3,"result":{result}}}'
read -r turn
case "$turn" in *environments*) exit 1;; esac
echo '{{"id":4,"result":{{"turn":{{"id":"t"}}}}}}'
"#
    )
}

#[test]
fn codex_full_access_checks_start_and_resume_before_turn() {
    for method in ["thread/start", "thread/resume"] {
        let mut request = input();
        if method == "thread/start" {
            request["native_id"] = Value::Null;
            request["persistent"] = json!(false);
        }
        let result = full_access_result(method, Path::new("/work"));
        let script = full_access_script(method, &result);
        for (field, changed) in [
            ("/approvalPolicy", json!("on-request")),
            ("/sandbox", json!({"type":"workspaceWrite"})),
            (
                "/sandbox",
                json!({"type":"dangerFullAccess","networkAccess":false}),
            ),
            ("/thread/environments/0/environmentId", json!("remote")),
            ("/approvalsReviewer", Value::Null),
        ] {
            let mut drift = result.clone();
            *drift.pointer_mut(field).unwrap() = changed;
            let (_tx, mut p) = fixture(&full_access_script(method, &drift));
            assert!(
                codex::open(&mut p, &request, Access::Full, &mut Default::default())
                    .unwrap_err()
                    .contains("restrictions")
            );
        }
        let (_tx, mut p) = fixture(&format!(
            "{script}{}",
            r#"
echo '{"method":"item/commandExecution/requestApproval","id":17,"params":{"threadId":"s","turnId":"t","command":"echo test","cwd":"/work"}}'
"#
        ));
        let err = codex::run(
            &mut p,
            &request,
            &mut |v| assert_eq!(v["kind"], "native_id"),
            Access::Full,
        )
        .unwrap_err();
        assert!(err.contains("consent disabled"));
    }
}

fn input() -> Value {
    json!({"persistent":true,"native_id":"s","cwd":"/work","text":"synthetic"})
}

#[test]
fn codex_resume_steer_decide_and_stream_once() {
    let script = r#"
echo '{"method":"item/agentMessage/delta","params":{"threadId":"other","turnId":"t","itemId":"x","delta":"wrong"}}'
echo '{"method":"item/agentMessage/delta","params":{"threadId":"s","turnId":"t","itemId":"x","delta":"ok"}}'
read -r steer
case "$steer" in *turn/steer*) ;; *) exit 1;; esac
echo '{"method":"item/completed","params":{"threadId":"s","turnId":"t","item":{"type":"agentMessage","id":"x","text":"ok"}}}'
echo '{"method":"item/commandExecution/requestApproval","id":17,"params":{"threadId":"s","turnId":"t","command":"echo test","cwd":"/work","availableDecisions":["accept",{"acceptWithExecpolicyAmendment":{}},"cancel"]}}'
read -r approval
case "$approval" in *'"decision":"accept"'*) ;; *) exit 1;; esac
echo '{"method":"item/tool/requestUserInput","id":18,"params":{"threadId":"s","turnId":"t","questions":[{"id":"q","question":"Continue?","options":[{"label":"yes","description":"Keep the changes"}]}]}}'
read -r answer
case "$answer" in *'"q":{"answers":["yes"]}'*) ;; *) exit 1;; esac
echo '{"method":"item/completed","params":{"threadId":"s","turnId":"t","item":{"type":"commandExecution","command":"echo test","aggregatedOutput":"test"}}}'
echo '{"method":"turn/diff/updated","params":{"threadId":"s","turnId":"t","diff":"+line"}}'
echo '{"method":"turn/plan/updated","params":{"threadId":"s","turnId":"t","plan":[{"step":"step"}]}}'
echo '{"method":"thread/tokenUsage/updated","params":{"threadId":"s","turnId":"t","tokenUsage":{"last":{"totalTokens":5}}}}'
echo '{"method":"turn/completed","params":{"threadId":"s","turn":{"id":"t","status":"completed"}}}'
"#;
    let (tx, mut p) = fixture(&format!("{OPEN}{script}"));
    let mut events = vec![];
    let mut emit = |v: Value| {
        match v["kind"].as_str().unwrap() {
            "delta" => tx.send(json!({"op":"steer","text":"next"})).unwrap(),
            "approval" | "question" => {
                let answer = if v["kind"] == "approval" {
                    assert_eq!(v["data"]["choices"], json!(["cancel", "accept"]));
                    "accept"
                } else {
                    assert_eq!(v["data"]["choices"], json!(["yes"]));
                    assert!(
                        v["text"]
                            .as_str()
                            .unwrap()
                            .contains("yes — Keep the changes")
                    );
                    "yes"
                };
                tx.send(json!({
                    "op":"respond", "decision_id":v["data"]["decision_id"], "answer":answer
                }))
                .unwrap()
            }
            _ => {}
        }
        events.push(v)
    };
    codex::run(&mut p, &input(), &mut emit, Access::WorkspaceWrite).unwrap();
    let kinds: Vec<_> = events.iter().map(|v| v["kind"].as_str().unwrap()).collect();
    assert_eq!(
        kinds,
        [
            "native_id",
            "delta",
            "approval",
            "question",
            "tool",
            "diff",
            "plan",
            "usage"
        ]
    );
    assert_eq!(events[1]["text"], "ok");
    assert_eq!(events[1]["data"]["item_id"], "x");
}

#[test]
fn codex_rejects_policy_drift_and_redacts_expired_login() {
    let (_tx, mut p) = fixture(&OPEN.replace("\"networkAccess\":false", "\"networkAccess\":true"));
    assert!(
        codex::open(
            &mut p,
            &input(),
            Access::WorkspaceWrite,
            &mut Default::default()
        )
        .unwrap_err()
        .contains("restrictions")
    );
    let (_tx, mut p) = fixture(&format!(
        "{OPEN}{}",
        r#"echo '{"method":"turn/completed","params":{"threadId":"s","turn":{"id":"t","status":"failed","error":{"message":"expired login SECRET"}}}}'"#
    ));
    let error = codex::run(&mut p, &input(), &mut |_| {}, Access::WorkspaceWrite).unwrap_err();
    assert!(error.contains("login") && !error.contains("SECRET"));
}

#[test]
fn codex_interrupt() {
    let (tx, mut p) = fixture(&format!(
        "{OPEN}{}",
        r#"
echo '{"method":"item/agentMessage/delta","params":{"threadId":"s","turnId":"t","itemId":"x","delta":"ok"}}'
read -r interrupt
printf '%s\n' "$interrupt"
"#
    ));
    let result = codex::run(
        &mut p,
        &input(),
        &mut |v| {
            if v["kind"] == "delta" {
                tx.send(json!({"op":"interrupt"})).unwrap()
            }
        },
        Access::WorkspaceWrite,
    );
    assert_eq!(result.unwrap_err(), "interrupted");
    let Message::Provider(rpc) = p.next().unwrap() else {
        panic!("missing interrupt RPC");
    };
    assert_eq!(rpc["method"], "turn/interrupt");
    assert_eq!(rpc["params"], json!({"threadId":"s","turnId":"t"}));
}

#[test]
fn disconnected_controls_stop_process() {
    let (tx, mut p) = fixture("read -r line");
    drop(tx);
    assert!(p.next().is_err());
}

#[test]
fn acp_negotiates_load_and_only_grants_once() {
    let (tx, mut p) = fixture(
        r#"
read -r init
echo '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"agentCapabilities":{"loadSession":true}}}'
read -r load
case "$load" in *'"cwd":"/work"'*) ;; *) exit 1;; esac
case "$load" in *session/load*) ;; *) exit 1;; esac
echo '{"jsonrpc":"2.0","id":2,"result":{}}'
read -r turn
echo '{"jsonrpc":"2.0","method":"session/request_permission","id":23,"params":{"sessionId":"s","toolCall":{"toolCallId":"tool","title":"test","kind":"execute","rawInput":{"command":"echo test"}},"options":[{"kind":"allow_always","optionId":"bad"},{"kind":"allow_once","optionId":"ok"}]}}'
read -r answer
case "$answer" in *'"optionId":"ok"'*) ;; *) exit 1;; esac
echo '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"reply"}}}}'
echo '{"jsonrpc":"2.0","id":4,"result":{"stopReason":"end_turn"}}'
"#,
    );
    let mut events = vec![];
    acp::run(&mut p,&input(),&mut |v|{
        if v["kind"]=="approval"{
            assert_eq!(v["data"]["choices"],json!(["deny","allow_once"]));
            tx.send(json!({"op":"respond","decision_id":v["data"]["decision_id"],"answer":"allow_once"})).unwrap();
        }
        events.push(v);
    }).unwrap();
    assert_eq!(events[2]["text"], "reply");
}

#[test]
fn pi_waits_for_settled_and_deduplicates_stream() {
    let (_tx, mut p) = fixture(
        r#"
read -r state
echo '{"type":"response","id":"state","success":true,"data":{"sessionId":"s","model":{"id":"m"}}}'
read -r turn
echo '{"type":"agent_end","willRetry":true}'
echo '{"type":"message_update","assistantMessageEvent":{"type":"text_delta","delta":"reply"}}'
echo '{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"reply"}],"stopReason":"stop"}}'
echo '{"type":"agent_settled","aborted":false}'
"#,
    );
    let mut events = vec![];
    pi::run(&mut p, &input(), &mut |v| events.push(v)).unwrap();
    assert_eq!(events.len(), 2);
    assert_eq!(events[1]["text"], "reply");
    assert_eq!(events[1]["data"]["item_id"], "0");
}

#[test]
fn sdk_checks_identity_and_completion() {
    for id in ["claude", "opencode"] {
        for (native, complete) in [("s", true), ("other", true), ("s", false)] {
            let finish = if complete {
                r#"echo '{"kind":"completed"}'"#
            } else {
                ""
            };
            let (_tx, mut p) = fixture(&format!(
                r#"
read -r start
echo '{{"kind":"ready"}}'
read -r prompt
echo '{{"kind":"native_id","text":"{native}"}}'
echo '{{"kind":"assistant","text":"reply","data":{{"item_id":"sdk-1"}}}}'
{finish}
"#
            ));
            let mut events = vec![];
            let mut request = input();
            request["provider"] = json!(id);
            let result = sdk::run(&mut p, &request, &mut |v| events.push(v));
            assert_eq!(result.is_ok(), native == "s" && complete);
            if !complete {
                assert!(result.unwrap_err().contains("exited before completing"));
                assert_eq!(events[1]["data"]["item_id"], "sdk-1");
            }
            assert_eq!(events.len(), if native == "s" { 2 } else { 0 });
        }
    }
}

#[test]
fn rejects_malformed_frames_and_oversize() {
    for provider in ["codex", "claude", "acp", "pi", "opencode"] {
        for script in ["echo garbage", "echo '[]'", "exit 0"] {
            let (_tx, mut p) = fixture(script);
            let mut emit = |_| panic!("unexpected provider output");
            let result = match provider {
                "codex" => codex::run(&mut p, &input(), &mut emit, Access::ReadOnly),
                "pi" => pi::run(&mut p, &input(), &mut emit),
                "acp" => acp::run(&mut p, &input(), &mut emit),
                _ => sdk::run(&mut p, &input(), &mut emit),
            };
            assert!(result.is_err());
        }
    }
    let (_tx, mut p) = fixture("head -c 4194305 /dev/zero");
    assert!(matches!(p.next(),Err(e) if e.contains("too large")));
}

#[test]
fn codex_disables_restored_read_only_environment_on_turn_start() {
    let script = OPEN
        .replace("workspaceWrite", "readOnly")
        .replace("on-request", "untrusted")
        .replace(
            "read -r turn",
            r#"read -r turn
case "$turn" in *'"environments":[]'*) ;; *) exit 1;; esac"#,
        );
    let (_tx, mut p) = fixture(&format!(
        "{script}{}",
        r#"
echo '{"method":"turn/completed","params":{"threadId":"s","turn":{"id":"t","status":"completed"}}}'
"#
    ));
    codex::run(&mut p, &input(), &mut |_| {}, Access::ReadOnly).unwrap();
}

#[test]
fn project_binaries_are_rejected_and_long_replies_preserved() {
    let mut cmd = Command::new(std::env::current_exe().unwrap());
    let dir = std::env::current_exe().unwrap();
    assert!(restrict_paths(&mut cmd, dir.parent().unwrap(), &[]).is_err());
    let text = "é".repeat(18000);
    let mut received = String::new();
    event(
        &mut |v| received.push_str(v["text"].as_str().unwrap()),
        "assistant",
        &text,
    );
    assert_eq!(text, received);
}

#[test]
fn acp_new_session_uses_trusted_directory() {
    let (_tx, mut p) = fixture(
        r#"
read -r init
echo '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"agentCapabilities":{}}}'
read -r start
case "$start" in *session/new*) ;; *) exit 1;; esac
case "$start" in *'"cwd":"/project with spaces"'*) ;; *) exit 1;; esac
echo '{"jsonrpc":"2.0","id":2,"result":{"sessionId":"s"}}'
read -r turn
echo '{"jsonrpc":"2.0","id":4,"result":{"stopReason":"end_turn"}}'
"#,
    );
    acp::run(
        &mut p,
        &json!({"text":"synthetic","cwd":"/project with spaces"}),
        &mut |_| {},
    )
    .unwrap();
}

#[test]
fn native_process_and_sdk_use_trusted_directory() {
    let cwd = Path::new("/project with spaces");
    for id in ["pi", "acp", "agy"] {
        let mut cmd = Command::new("/bin/sh");
        native_directory(&mut cmd, id, cwd);
        assert_eq!(cmd.get_current_dir(), Some(cwd));
    }
    {
        let id = "claude";
        let (tx, mut p) = fixture(
            r#"
read -r start
case "$start" in *'"cwd":"/project with spaces"'*) ;; *) exit 1;; esac
echo '{"kind":"ready"}'
read -r turn
echo '{"kind":"native_id","text":"s"}'
echo '{"kind":"approval","decision_id":"sdk-1","text":"read test"}'
read -r answer
case "$answer" in *'"answer":"deny"'*) ;; *) exit 1;; esac
echo '{"kind":"completed"}'
"#,
        );
        let request = json!({"provider":id,"text":"synthetic","cwd":cwd});
        sdk::run(&mut p, &request, &mut |v| {
            if v["kind"] == "approval" {
                tx.send(json!({"op":"respond","decision_id":"sdk-1","answer":"deny"}))
                    .unwrap();
            }
        })
        .unwrap();
    }
}

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        use std::os::unix::fs::DirBuilderExt;
        let path = env::temp_dir().join(format!(
            "thurm-driver-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&path)
            .unwrap();
        Self(path.canonicalize().unwrap())
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).unwrap();
    }
}

#[test]
fn unsupported_controls_during_active_turn() {
    let sdk = r#"
read -r start
echo '{"kind":"ready"}'
read -r prompt
echo '{"kind":"native_id","text":"s"}'
echo '{"kind":"delta","text":"started"}'
"#;
    for (id, script, error) in [
        (
            "codex",
            &format!(
                "{OPEN}{}",
                r#"
echo '{"method":"item/agentMessage/delta","params":{"threadId":"s","turnId":"t","itemId":"x","delta":"started"}}'
"#
            ) as &str,
            "unsupported Codex control",
        ),
        (
            "pi",
            r#"
read -r state
echo '{"type":"response","id":"state","success":true,"data":{"sessionId":"s"}}'
read -r turn
echo '{"type":"message_update","assistantMessageEvent":{"type":"text_delta","delta":"started"}}'
"#,
            "unsupported Pi control",
        ),
        (
            "acp",
            r#"
read -r init
echo '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"agentCapabilities":{"loadSession":true}}}'
read -r load
echo '{"jsonrpc":"2.0","id":2,"result":{}}'
read -r turn
echo '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"started"}}}}'
"#,
            "unsupported ACP control",
        ),
        ("claude", sdk, "unsupported SDK control"),
        ("opencode", sdk, "unsupported SDK control"),
    ] {
        let (tx, mut p) = fixture(&format!("{script}\nread -r wait"));
        let mut request = input();
        request["provider"] = json!(id);
        let mut emit = |v: Value| {
            if v["text"] == "started" {
                tx.send(json!({"op":"unexpected"})).unwrap()
            }
        };
        let result = match id {
            "codex" => codex::run(&mut p, &request, &mut emit, Access::WorkspaceWrite),
            "pi" => pi::run(&mut p, &request, &mut emit),
            "acp" => acp::run(&mut p, &request, &mut emit),
            _ => sdk::run(&mut p, &request, &mut emit),
        };
        assert_eq!(result.unwrap_err(), error, "{id}");
    }
}

#[test]
fn codex_queues_steering_until_turn_id() {
    for start in [
        r#"{"id":4,"result":{"turn":{"id":"t"}}}"#,
        r#"{"method":"turn/started","params":{"threadId":"s","turn":{"id":"t"}}}"#,
    ] {
        let script = OPEN.split("echo '{\"id\":4").next().unwrap();
        let (tx, mut p) = fixture(&format!(
            "{script}sleep 0.05\necho '{start}'\n{}",
            r#"
for word in first second; do
    read -r steer
    case "$steer" in *turn/steer*'"expectedTurnId":"t"'*"$word"*) ;; *) exit 1;; esac
done
echo '{"method":"turn/completed","params":{"threadId":"s","turn":{"id":"t","status":"completed"}}}'
"#
        ));
        tx.send(json!({"op":"steer","text":"first"})).unwrap();
        codex::run(
            &mut p,
            &input(),
            &mut |v| {
                if v["kind"] == "native_id" {
                    tx.send(json!({"op":"steer","text":"second"})).unwrap()
                }
            },
            Access::WorkspaceWrite,
        )
        .unwrap();
    }
    let (tx, mut p) = fixture(OPEN);
    codex::run(
        &mut p,
        &input(),
        &mut |_| tx.send(json!({"op":"interrupt"})).unwrap(),
        Access::WorkspaceWrite,
    )
    .expect_err("interrupt before start");
}

#[test]
fn diff_preview_fits_serialized_event() {
    let text = "\n\\\"\u{1}😀".repeat(MAX_EVENT);
    let mut events = vec![];
    event(&mut |v| events.push(v), "diff", &text);
    assert_eq!(events.len(), 2);
    assert_eq!(events[0]["kind"], "diff");
    assert_eq!(events[1]["kind"], "notice");
    let shown = events[0]["text"].as_str().unwrap();
    assert!(text.starts_with(shown) && !shown.is_empty());
    assert!(events[0].to_string().len() <= MAX_EVENT);
    let mut replay = vec![];
    event(&mut |v| replay.push(v), "diff", shown);
    assert_eq!(replay, events[..1]);
}

#[test]
fn interactive_allow_rules_are_isolated_and_active_rules_block_writes() {
    let dir = Scratch::new();
    let ordinary = dir.0.join("interactive");
    let managed = dir.0.join("managed");
    std::fs::create_dir_all(ordinary.join("rules")).unwrap();
    std::fs::create_dir(&managed).unwrap();
    std::fs::write(
        ordinary.join("rules/default.rules"),
        r#"prefix_rule(pattern=["echo","test"],decision="allow")"#,
    )
    .unwrap();
    let cwd = dir.0.join("project");
    let mut cmd = Command::new("codex");
    let profile = codex::checked_home(&managed, &ordinary).unwrap();
    assert!(codex::configure(&mut cmd, &managed, Some(profile.clone())).is_err());
    codex::configure(&mut cmd, &cwd, Some(profile)).unwrap();
    assert!(
        cmd.get_envs()
            .any(|(k, v)| k == "CODEX_HOME" && v == Some(managed.as_os_str()))
    );
    assert!(codex::checked_home(&ordinary, &ordinary).is_err());
    std::fs::rename(ordinary.join("rules"), managed.join("rules")).unwrap();
    assert!(codex::checked_home(&managed, &ordinary).is_err());
    let layers = json!([{"name":{"type":"system","file":managed.join("config.toml")}}]);
    let (_tx, mut p) = fixture(&OPEN.replace("\"layers\":[]", &format!("\"layers\":{layers}")));
    assert!(
        codex::open(
            &mut p,
            &input(),
            Access::WorkspaceWrite,
            &mut Default::default()
        )
        .unwrap_err()
        .contains("rules")
    );
}

#[test]
fn codex_memory_turn_requires_ephemeral_confirmation() {
    let script = OPEN
        .replace("*thread/resume*", r#"*thread/start*'"ephemeral":true'*"#)
        .replace(
            r#""thread":{"id":"s""#,
            r#""thread":{"ephemeral":true,"id":"s""#,
        );
    for persistent in [false, true] {
        let mut request = json!({"persistent":persistent,"cwd":"/work","text":"synthetic"});
        StoragePolicy {
            persistent,
            provider_history: false,
            acp_ephemeral: false,
        }
        .apply("codex", &mut request)
        .unwrap();
        let (_tx, mut p) = fixture(&format!(
            "{script}{}",
            r#"
echo '{"method":"turn/completed","params":{"threadId":"s","turn":{"id":"t","status":"completed"}}}'
"#
        ));
        codex::run(
            &mut p,
            &request,
            &mut |_| panic!("no durable id"),
            Access::WorkspaceWrite,
        )
        .unwrap();
        let (_tx, mut p) =
            fixture(&script.replace("\"ephemeral\":true,\"id\"", "\"ephemeral\":false,\"id\""));
        assert!(
            codex::run(&mut p, &request, &mut |_| {}, Access::WorkspaceWrite)
                .unwrap_err()
                .contains("restrictions")
        );
    }
}

#[test]
fn pi_memory_turn_disables_session_files() {
    for persistent in [false, true] {
        let dir = Scratch::new();
        let mut cmd = Command::new("/bin/sh");
        cmd.current_dir(&dir.0).args(["-ec",r#"
read -r state
echo '{"type":"response","id":"state","success":true,"data":{"sessionId":"s"}}'
read -r turn
if [ "$1" != "--no-session" ]; then echo "$turn" > session.jsonl; fi
echo '{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"reply"}],"stopReason":"stop"}}'
echo '{"type":"agent_settled","aborted":false}'
"#,"pi"]);
        let mut request = json!({"persistent":persistent,"text":"synthetic"});
        StoragePolicy {
            persistent,
            provider_history: false,
            acp_ephemeral: false,
        }
        .apply("pi", &mut request)
        .unwrap();
        pi::configure(&mut cmd, &request);
        let (_tx, rx) = mpsc::channel();
        let mut p = Process::start(&mut cmd, rx).unwrap();
        pi::run(&mut p, &request, &mut |v| {
            assert_eq!(v["kind"], "assistant")
        })
        .unwrap();
        assert!(!dir.0.join("session.jsonl").exists());
    }
}

#[test]
fn scoped_delegation_requires_tool_free_pi() {
    for write in [false, true] {
        for provider in catalog(Access::standard(write)) {
            let caps = provider["capabilities"].as_array().unwrap();
            assert_eq!(
                caps.contains(&json!("scoped_delegate")),
                provider["id"] == "pi"
            );
            if provider["id"] == "opencode" {
                assert!(!caps.contains(&json!("tools")) && !caps.contains(&json!("approval")));
            }
        }
    }
    let mut cmd = Command::new("/bin/true");
    pi::restrict_tools(&mut cmd);
    for flag in [
        "--no-tools",
        "--no-extensions",
        "--no-mcp",
        "--no-approve",
        "--no-skills",
        "--no-context-files",
    ] {
        assert!(cmd.get_args().any(|a| a == flag), "{flag}");
    }
    let (_tx, mut p) = fixture(
        r#"
read -r state
echo '{"type":"response","id":"state","success":true,"data":{"sessionId":"s"}}'
read -r turn
echo '{"type":"tool_execution_start"}'
"#,
    );
    assert_eq!(
        pi::run(&mut p, &input(), &mut |_| {}).unwrap_err(),
        "unexpected Pi tool request"
    );
}

#[test]
fn storage_policy_controls_resume_and_sdk_session_ids() {
    for persistent in [false, true] {
        for provider_history in [false, true] {
            for acp_ephemeral in [false, true] {
                let policy = StoragePolicy {
                    persistent,
                    provider_history,
                    acp_ephemeral,
                };
                let mut list = catalog(Access::ReadOnly);
                for p in &mut list {
                    p["available"] = json!(true);
                }
                for provider in policy.catalog(list) {
                    let id = provider["id"].as_str().unwrap();
                    let native = match id {
                        "acp" => persistent || acp_ephemeral,
                        "pi" | "codex" => persistent && provider_history,
                        _ => persistent,
                    };
                    assert_eq!(
                        provider["capabilities"]
                            .as_array()
                            .unwrap()
                            .contains(&json!("resume_session")),
                        native
                    );
                    assert_eq!(
                        provider["available"],
                        !matches!(id, "acp" | "agy") || native
                    );
                    assert_eq!(policy.apply(id, &mut input()).is_ok(), native);
                    let mut start = json!({});
                    assert_eq!(
                        policy.apply(id, &mut start).is_ok(),
                        !matches!(id, "acp" | "agy") || native
                    );
                }
            }
        }
        for id in ["claude", "opencode"] {
            let (_tx, mut p) = fixture(&format!(
                r#"
read -r start
case "$start" in *'"persistent":{persistent}'*) ;; *) exit 1;; esac
echo '{{"kind":"ready"}}'
read -r prompt
echo '{{"kind":"native_id","text":"s"}}'
echo '{{"kind":"completed"}}'
"#
            ));
            let mut events = vec![];
            let request =
                json!({"provider":id,"cwd":"/work","text":"synthetic","persistent":persistent});
            sdk::run(&mut p, &request, &mut |v| events.push(v)).unwrap();
            assert_eq!(events.len(), usize::from(persistent));
        }
    }
}

#[test]
fn opencode_profile_lasts_until_forced_exit() {
    let path = {
        let mut cmd = Command::new("/bin/sh");
        cmd.env_clear().args([
            "-ec",
            r#"
cd "$THURM_MANAGED_OPENCODE_HOME"
echo '{}' > marker
echo '{"ready":true}'
read -r wait
"#,
        ]);
        let _profile = sdk::Profile::create(&mut cmd).unwrap();
        let path = PathBuf::from(
            cmd.get_envs()
                .find(|(k, _)| *k == "THURM_MANAGED_OPENCODE_HOME")
                .unwrap()
                .1
                .unwrap(),
        );
        assert!(path.is_absolute());
        assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o700);
        let (_tx, rx) = mpsc::channel();
        let mut process = Process::start(&mut cmd, rx).unwrap();
        assert!(matches!(process.next(),Ok(Message::Provider(v)) if v["ready"]==true));
        assert!(path.join("marker").exists());
        path
    };
    assert!(!path.exists());
}

#[test]
fn pi_scoped_prompt_excludes_host_and_checkout_prompts() {
    let dir = Scratch::new();
    for path in [dir.0.join("host"), dir.0.join(".pi")] {
        std::fs::create_dir(&path).unwrap();
        for name in ["SYSTEM.md", "APPEND_SYSTEM.md"] {
            std::fs::write(path.join(name), "private").unwrap();
        }
    }
    let mut cmd = Command::new("/bin/sh");
    cmd.env_clear().current_dir(&dir.0).env("PI_CODING_AGENT_DIR",dir.0.join("host"))
        .args(["-ec",r#"
system="$PI_CODING_AGENT_DIR/SYSTEM.md"
append="$PI_CODING_AGENT_DIR/APPEND_SYSTEM.md"
while [ "$#" -gt 0 ]; do
  case "$1" in
    --system-prompt) shift; system="$1";;
    --append-system-prompt) shift; append="$1";;
  esac
  shift
done
[ "$system" = /dev/null ] && [ "$append" = /dev/null ] || exit 1
read -r state
echo '{"type":"response","id":"state","success":true,"data":{"sessionId":"s"}}'
read -r turn
case "$turn" in *'"message":"task"'*) ;; *) exit 1;; esac
echo '{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"reply"}],"stopReason":"stop"}}'
echo '{"type":"agent_settled","aborted":false}'
"#,"pi"]);
    pi::restrict_tools(&mut cmd);
    let input = json!({"text":"task"});
    pi::configure(&mut cmd, &input);
    let (_tx, rx) = mpsc::channel();
    let mut process = Process::start(&mut cmd, rx).unwrap();
    pi::run(&mut process, &input, &mut |v| {
        assert_eq!(v["text"], "reply")
    })
    .unwrap();
}

#[test]
fn codex_custom_answer_requires_is_other_and_all_descriptions_must_fit() {
    for (other, oversized) in [(true, false), (false, false), (true, true)] {
        let q = json!({"id":"q","question":"Choose","isOther":other,"options":[
            {"label":"a","description":"First"},
            {"label":"b","description":if oversized {"\"".repeat(MAX_EVENT/2)}else{"Second".to_string()}}
        ]});
        let (tx, mut p) = fixture(&format!(
            r#"{OPEN}
echo '{{"method":"item/tool/requestUserInput","id":18,"params":{{"threadId":"s","turnId":"t","questions":[{q}]}}}}'
read -r answer
case "$answer" in *'"q":{{"answers":["custom"]}}'*) ;; *) exit 1;; esac
echo '{{"method":"turn/completed","params":{{"threadId":"s","turn":{{"id":"t","status":"completed"}}}}}}'
"#
        ));
        let mut shown = false;
        let result = codex::run(
            &mut p,
            &input(),
            &mut |v| {
                if v["kind"] == "question" {
                    shown = true;
                    assert_eq!(v["data"]["choices"], json!(["a", "b"]));
                    assert_eq!(v["data"]["free_text"], other);
                    assert!(v["text"].as_str().unwrap().contains("b — Second"));
                    tx.send(json!({"op":"respond","decision_id":v["data"]["decision_id"],"answer":"custom"})).unwrap();
                }
            },
            Access::WorkspaceWrite,
        );
        assert_eq!(shown, !oversized);
        if oversized {
            assert_eq!(result.unwrap_err(), "Codex question too large");
        } else if other {
            result.unwrap();
        } else {
            assert_eq!(result.unwrap_err(), "invalid Codex choice");
        }
    }
}

#[test]
fn rejected_steer_preserves_turn_result_but_start_errors_fail() {
    let (tx, mut p) = fixture(&format!(
        "{OPEN}{}",
        r#"
read -r steer
case "$steer" in *turn/steer*) ;; *) exit 1;; esac
echo '{"id":5,"error":{"message":"no active turn to steer"}}'
echo '{"method":"turn/completed","params":{"threadId":"s","turn":{"id":"t","status":"completed"}}}'
"#
    ));
    tx.send(json!({"op":"steer","text":"next"})).unwrap();
    let mut events = vec![];
    codex::run(
        &mut p,
        &input(),
        &mut |v| events.push(v),
        Access::WorkspaceWrite,
    )
    .unwrap();
    assert_eq!(events[1]["kind"], "notice");
    assert!(
        events[1]["text"]
            .as_str()
            .unwrap()
            .contains("not delivered")
    );
    let (_tx, mut p) = fixture(&OPEN.replace(r#""result":{"turn":{"id":"t"}}"#, r#""error":{}"#));
    assert!(
        codex::run(&mut p, &input(), &mut |_| {}, Access::WorkspaceWrite)
            .unwrap_err()
            .contains("rejected request")
    );
}

#[test]
fn split_output_preserves_item_identity() {
    let mut events = vec![];
    output(
        &mut |v| events.push(v),
        "assistant",
        &"\"".repeat(MAX_EVENT),
        Some("sdk-1"),
    );
    assert!(events.len() > 1);
    for v in events {
        assert!(v.to_string().len() <= MAX_EVENT);
        assert_eq!(v["data"]["item_id"], "sdk-1");
    }
}

// Exercise the actual environment boundary without mutating the test runner.
#[test]
fn host_catalog_and_launch_obey_storage_and_write_prerequisites() {
    if let Some(root) = env::var_os("THURM_DRIVER_FIXTURE") {
        let root = PathBuf::from(root);
        let (_tx, rx) = mpsc::channel();
        let cwd = root.join("project");
        let error = run_in_roots(
            json!({"provider":"pi","cwd":cwd,"text":"synthetic"}),
            rx,
            |_| panic!("project Pi must never run"),
            &[cwd, root.clone()],
        )
        .unwrap_err();
        assert!(error.contains("outside the project"));
        let profile = root.join("managed");
        let available = || {
            providers()
                .into_iter()
                .find(|p| p["id"] == "codex")
                .unwrap()["available"]
                == true
        };
        assert_eq!(available(), !write_enabled());
        let codex = providers_with_full_access()
            .into_iter()
            .find(|p| p["id"] == "codex")
            .unwrap();
        assert_eq!(codex["available"], true);
        let caps = codex["capabilities"].as_array().unwrap();
        for cap in ["tools", "commands", "diffs"] {
            assert!(caps.contains(&json!(cap)));
        }
        assert!(!caps.contains(&json!("approval")));
        let mut request = json!({"provider":"codex","cwd":root.join("project"),"text":"test","options":{"codex_full_access":true}});
        for flag in [Value::Null, json!(false), json!("true"), json!(1)] {
            request["codex_full_access"] = flag;
            assert_eq!(Access::for_run(&request), Access::standard(write_enabled()));
        }
        request["codex_full_access"] = json!(true);
        let (_tx, rx) = mpsc::channel();
        run_in_roots(
            request,
            rx,
            |_| panic!("unexpected event"),
            &[root.join("project")],
        )
        .unwrap();
        if !write_enabled() {
            return;
        }
        std::fs::create_dir_all(profile.join("rules")).unwrap();
        assert!(available());
        std::fs::write(profile.join("rules/default.rules"), "allow").unwrap();
        assert!(!available());
        let (_tx, rx) = mpsc::channel();
        let result = run(
            json!({"provider":"acp","cwd":root.join("project"),"text":"secret","persistent":false}),
            rx,
            |_| panic!(),
        );
        assert!(result.unwrap_err().contains("THURM_MANAGED_ACP_EPHEMERAL"));
        assert!(!root.join("received").exists());
        for id in ["pi", "codex"] {
            assert!(!StoragePolicy::host(true).native(id));
        }
        return;
    }
    let root = Scratch::new();
    std::fs::create_dir(root.0.join("project")).unwrap();
    let cli = root.0.join("codex");
    let result = full_access_result("thread/start", &root.0.join("project"));
    let script = full_access_script("thread/start", &result);
    std::fs::write(&cli,format!(r#"#!/bin/sh
set -e
test "$CODEX_HOME" = "$HOME/ordinary"
case "$*" in *shell_tool*|*unified_exec*) exit 1;; esac
{script}
echo '{{"method":"turn/completed","params":{{"threadId":"s","turn":{{"id":"t","status":"completed"}}}}}}'
"#)).unwrap();
    std::fs::set_permissions(&cli, std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
    std::os::unix::fs::symlink("/bin/sh", root.0.join("pi")).unwrap();
    let mut cmd = Command::new(env::current_exe().unwrap());
    cmd.env_clear()
        .env("THURM_DRIVER_FIXTURE", &root.0)
        .env("CODEX_HOME", root.0.join("ordinary"))
        .env("HOME", &root.0)
        .env("PATH", &root.0)
        .env(
            "THURM_ACP_COMMAND",
            json!(["/bin/sh", "-c", "read -r line; echo received > ../received"]).to_string(),
        )
        .env("THURM_MANAGED_CODEX_HOME", root.0.join("managed"))
        .args([
            "--exact",
            "managed::drivers::tests::host_catalog_and_launch_obey_storage_and_write_prerequisites",
        ]);
    for write in ["0", "1"] {
        cmd.env("THURM_MANAGED_CODEX_WRITE", write);
        assert!(
            crate::pty::spawn_locked(&mut cmd)
                .unwrap()
                .wait()
                .unwrap()
                .success()
        );
    }
    assert!(root.0.join("managed/rules/default.rules").exists());
}

const PI_PROMPT: &str = r#"
read -r state
echo '{"type":"response","id":"state","success":true,"data":{"sessionId":"s"}}'
read -r turn
case "$turn" in *'"type":"prompt"'*) ;; *) exit 1;; esac
echo '{"type":"response","id":"turn","success":true,"command":"prompt"}'
"#;

#[test]
fn pi_queues_steering_until_prompt_accepted() {
    let (tx, mut p) = fixture(&format!(
        "{PI_PROMPT}{}",
        r#"
for word in first second; do
    read -r steer
    case "$steer" in *'"type":"steer"'*) ;; *) exit 1;; esac
    case "$steer" in *"$word"*) ;; *) exit 1;; esac
    echo '{"type":"response","command":"steer","success":true}'
done
echo '{"type":"message_end","message":{"role":"assistant","stopReason":"stop"}}'
echo '{"type":"agent_settled","aborted":false}'
"#
    ));
    tx.send(json!({"op":"steer","text":"first"})).unwrap();
    pi::run(&mut p, &input(), &mut |event| {
        if event["kind"] == "native_id" {
            tx.send(json!({"op":"steer","text":"second"})).unwrap();
        }
    })
    .unwrap();
}

#[test]
fn pi_settling_before_steer_acknowledgement_reports_uncertain_delivery() {
    let (tx, mut p) = fixture(&format!(
        "{PI_PROMPT}{}",
        r#"
echo '{"type":"message_end","message":{"role":"assistant","stopReason":"stop"}}'
echo '{"type":"agent_settled","aborted":false}'
read -r steer
read -r next
"#
    ));
    tx.send(json!({"op":"steer","text":"next"})).unwrap();
    let mut events = vec![];
    pi::run(&mut p, &input(), &mut |v| events.push(v)).unwrap_err();
    assert!(
        events
            .iter()
            .any(|v| v["kind"] == "notice" && v["text"].as_str().unwrap().contains("steering"))
    );
}

#[test]
fn pi_clears_steering_before_abort() {
    for success in [true, false] {
        let (tx, mut p) = fixture(&format!(
            "{PI_PROMPT}{}",
            r#"
echo '{"type":"message_update","assistantMessageEvent":{"type":"text_delta","delta":"started"}}'
read -r steer
case "$steer" in *'"type":"steer"'*) ;; *) exit 1;; esac
echo '{"type":"response","command":"steer","success":true}'
read -r clear
case "$clear" in *'"type":"clear_queue"'*) ;; *) exit 1;; esac
echo '{"type":"response","id":"other","success":true}'
echo '{"type":"response","id":"clear","command":"clear_queue","success":SUCCESS}'
read -r abort
printf '%s\n' "$abort"
"#
            .replace("SUCCESS", &success.to_string())
        ));
        let result = pi::run(&mut p, &input(), &mut |v| {
            if v["kind"] == "delta" {
                tx.send(json!({"op":"steer","text":"next"})).unwrap();
                tx.send(json!({"op":"interrupt"})).unwrap();
            }
        });
        if success {
            assert_eq!(result.unwrap_err(), "interrupted");
            let Message::Provider(rpc) = p.next().unwrap() else {
                panic!()
            };
            assert_eq!(rpc["type"], "abort");
        } else {
            assert_eq!(result.unwrap_err(), "Pi failed to clear queue");
        }
    }
}

#[test]
fn nested_launch_rejects_programs_and_sdks_in_any_root() {
    let project = Scratch::new();
    let cwd = project.0.join("src");
    std::fs::create_dir(&cwd).unwrap();
    let bin = project.0.join("node_modules/.bin/codex");
    std::fs::create_dir_all(bin.parent().unwrap()).unwrap();
    std::fs::write(&bin, "").unwrap();
    let roots = [cwd.clone(), project.0.clone()];
    assert!(restrict_paths(&mut Command::new(&bin), &cwd, &roots).is_err());
    for key in ["THURM_SDK_MODULE", "THURM_SDK_CLI"] {
        let mut cmd = Command::new("/bin/sh");
        cmd.env(key, &bin);
        assert!(restrict_paths(&mut cmd, &cwd, &roots).is_err());
    }
}

#[test]
fn minimal_daemon_path_finds_profile_providers_and_their_interpreters() {
    if let Some(home) = env::var_os("THURM_PATH_FIXTURE") {
        let home = PathBuf::from(home);
        let cwd = home.join("project");
        let bin = home.join(".nix-profile/bin");
        let mut cmd = command("codex").unwrap();
        assert_eq!(
            program("thurm-fixture-tool").unwrap(),
            bin.join("thurm-fixture-tool")
        );
        restrict_paths(&mut cmd, &cwd, std::slice::from_ref(&cwd)).unwrap();
        let (_, path) = cmd.get_envs().find(|(k, _)| *k == "PATH").unwrap();
        let dirs: Vec<_> = env::split_paths(path.unwrap()).collect();
        assert!(dirs.contains(&bin));
        assert!(
            dirs.iter()
                .all(|dir| dir.is_absolute() && !dir.starts_with(&cwd))
        );
        let sdk = command("claude").unwrap();
        assert!(Path::new(sdk.get_program()).ends_with("node"));
        let module =
            home.join(".config/thurm/managed/node_modules/@anthropic-ai/claude-agent-sdk/sdk.mjs");
        assert!(
            sdk.get_envs()
                .any(|(k, v)| k == "THURM_SDK_MODULE" && v == Some(module.as_os_str()))
        );
        return;
    }
    let root = Scratch::new();
    let bin = root.0.join(".nix-profile/bin");
    let sdk = root
        .0
        .join(".config/thurm/managed/node_modules/@anthropic-ai/claude-agent-sdk");
    for dir in [&bin, &sdk, &root.0.join("project")] {
        std::fs::create_dir_all(dir).unwrap();
    }
    for name in ["node", "codex", "claude", "thurm-fixture-tool"] {
        std::os::unix::fs::symlink("/bin/sh", bin.join(name)).unwrap();
    }
    std::fs::write(sdk.join("sdk.mjs"), "").unwrap();
    std::fs::write(
        sdk.join("package.json"),
        r#"{"name":"@anthropic-ai/claude-agent-sdk","version":"0.3.346"}"#,
    )
    .unwrap();
    let mut cmd = Command::new(env::current_exe().unwrap());
    cmd.env_clear()
        .env("THURM_PATH_FIXTURE", &root.0)
        .env("HOME", &root.0)
        .env("PATH", ".:/usr/bin:/bin:/usr/sbin:/sbin")
        .args(["--exact", "managed::drivers::tests::minimal_daemon_path_finds_profile_providers_and_their_interpreters"]);
    assert!(
        crate::pty::spawn_locked(&mut cmd)
            .unwrap()
            .wait()
            .unwrap()
            .success()
    );
}

#[test]
fn antigravity_runs_its_own_acp_command_and_resumes() {
    if let Some(root) = env::var_os("THURM_AGY_FIXTURE") {
        let root = PathBuf::from(root);
        let cwd = root.join("project");
        let list = for_storage(providers(), true);
        let agy = list.iter().find(|p| p["id"] == "agy").unwrap();
        assert_eq!(agy["name"], "Antigravity");
        assert_eq!(agy["available"], true);
        assert!(
            list.iter()
                .any(|p| p["id"] == "acp" && p["available"] == false)
        );
        for resume in [false, true] {
            let mut req = json!({"provider":"agy","cwd":cwd,"persistent":true,"text":"hello","model":"example-high"});
            if resume {
                req["native_id"] = json!("opaque:session/1");
            }
            let (_tx, rx) = mpsc::channel();
            let mut events = Vec::new();
            run_in_roots(
                req,
                rx,
                |event| events.push(event),
                std::slice::from_ref(&cwd),
            )
            .unwrap();
            assert!(
                events
                    .iter()
                    .any(|e| e["kind"] == "native_id" && e["text"] == "opaque:session/1")
            );
            assert!(
                events
                    .iter()
                    .any(|e| e["kind"] == "delta" && e["text"] == "reply")
            );
        }
        assert!(cwd.join("resumed").exists());
        return;
    }
    let root = Scratch::new();
    std::fs::create_dir(root.0.join("project")).unwrap();
    let cli = root.0.join("agy");
    std::fs::write(&cli,r#"#!/bin/sh
set -eu
test "$*" = "acp --sandbox --include-default-customizations=false --disable-telemetry"
case "$*" in *--dangerously-skip-permissions*) exit 1;; esac
test -d "$HOME/project" && test "$PWD" = "$HOME/project"
read -r init
echo '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"agentCapabilities":{"sessionCapabilities":{"resume":{}}}}}'
read -r start
case "$start" in *session/new*) ;; *session/resume*opaque:session/1*) : > resumed;; *) exit 1;; esac
echo '{"jsonrpc":"2.0","id":2,"result":{"sessionId":"opaque:session/1","configOptions":[{"category":"model","type":"select","id":"model","options":[{"value":"example"}]}],"models":{"availableModels":[{"modelId":"example-high"}]}}}'
read -r model
case "$model" in *session/set_model*example-high*) ;; *) exit 1;; esac
echo '{"jsonrpc":"2.0","id":3,"result":{}}'
read -r prompt
echo '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"opaque:session/1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"reply"}}}}'
echo '{"jsonrpc":"2.0","id":4,"result":{"stopReason":"end_turn"}}'
"#).unwrap();
    std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o700)).unwrap();
    let mut cmd = Command::new(env::current_exe().unwrap());
    cmd.env_clear()
        .env("THURM_AGY_FIXTURE", &root.0)
        .env("HOME", &root.0)
        .env("PATH", &root.0)
        .args([
            "--exact",
            "managed::drivers::tests::antigravity_runs_its_own_acp_command_and_resumes",
        ]);
    assert!(
        crate::pty::spawn_locked(&mut cmd)
            .unwrap()
            .wait()
            .unwrap()
            .success()
    );
}

#[test]
fn discovering_antigravity_preserves_existing_composer_defaults() {
    let list = providers();
    for existing in ["codex", "claude", "acp", "pi", "opencode"] {
        let first = list
            .iter()
            .find(|p| p["id"] == existing || p["id"] == "agy")
            .unwrap();
        assert_eq!(first["id"], existing);
    }
}
