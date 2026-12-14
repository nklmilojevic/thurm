use super::*;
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
    restrict_launch(&mut cmd, &cwd).unwrap();
    native_directory(&mut cmd, id, &cwd);
    if id == "pi" {
        pi::configure(&mut cmd, &json!({}));
    }
    if id == "codex" {
        codex::configure(&mut cmd, &cwd, write).unwrap()
    }
    let (_tx, rx) = mpsc::channel();
    let mut p = Process::start(&mut cmd, rx).unwrap();
    let input = json!({"provider":id,"cwd":cwd});
    match id {
        "codex" => {
            codex::open(&mut p, &input, write, &mut Default::default()).unwrap();
        }
        "pi" => {
            let state = pi::state(&mut p).unwrap();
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
    codex::run(&mut p, &input(), &mut emit, true).unwrap();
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
}

#[test]
fn codex_rejects_policy_drift_and_redacts_expired_login() {
    let (_tx, mut p) = fixture(&OPEN.replace("\"networkAccess\":false", "\"networkAccess\":true"));
    assert!(
        codex::open(&mut p, &input(), true, &mut Default::default())
            .unwrap_err()
            .contains("restrictions")
    );
    let (_tx, mut p) = fixture(&format!(
        "{OPEN}{}",
        r#"echo '{"method":"turn/completed","params":{"threadId":"s","turn":{"id":"t","status":"failed","error":{"message":"expired login SECRET"}}}}'"#
    ));
    let error = codex::run(&mut p, &input(), &mut |_| {}, true).unwrap_err();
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
        true,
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
echo '{"jsonrpc":"2.0","method":"session/request_permission","id":23,"params":{"sessionId":"s","toolCall":{"title":"test"},"options":[{"kind":"allow_always","optionId":"bad"},{"kind":"allow_once","optionId":"ok"}]}}'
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
}

#[test]
fn sdk_checks_identity_and_completion() {
    for id in ["claude", "opencode"] {
        for native in ["s", "other"] {
            let (_tx, mut p) = fixture(&format!(
                r#"
read -r start
echo '{{"kind":"ready"}}'
read -r prompt
echo '{{"kind":"native_id","text":"{native}"}}'
echo '{{"kind":"assistant","text":"reply"}}'
echo '{{"kind":"completed"}}'
"#
            ));
            let mut events = vec![];
            let mut request = input();
            request["provider"] = json!(id);
            let result = sdk::run(&mut p, &request, &mut |v| events.push(v));
            assert_eq!(result.is_ok(), native == "s");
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
                "codex" => codex::run(&mut p, &input(), &mut emit, false),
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
    codex::run(&mut p, &input(), &mut |_| {}, false).unwrap();
}

#[test]
fn project_binaries_are_rejected_and_long_replies_preserved() {
    let mut cmd = Command::new(std::env::current_exe().unwrap());
    let dir = std::env::current_exe().unwrap();
    assert!(restrict_launch(&mut cmd, dir.parent().unwrap()).is_err());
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
    for id in ["pi", "acp"] {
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
            "codex" => codex::run(&mut p, &request, &mut emit, true),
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
            true,
        )
        .unwrap();
    }
    let (tx, mut p) = fixture(OPEN);
    codex::run(
        &mut p,
        &input(),
        &mut |_| tx.send(json!({"op":"interrupt"})).unwrap(),
        true,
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
    codex::isolated_home(&mut cmd, &cwd, &managed, &ordinary).unwrap();
    assert!(
        cmd.get_envs()
            .any(|(k, v)| k == "CODEX_HOME" && v == Some(managed.as_os_str()))
    );
    assert!(codex::isolated_home(&mut cmd, &cwd, &ordinary, &ordinary).is_err());
    std::fs::rename(ordinary.join("rules"), managed.join("rules")).unwrap();
    assert!(codex::isolated_home(&mut cmd, &cwd, &managed, &ordinary).is_err());
    let layers = json!([{"name":{"type":"system","file":managed.join("config.toml")}}]);
    let (_tx, mut p) = fixture(&OPEN.replace("\"layers\":[]", &format!("\"layers\":{layers}")));
    assert!(
        codex::open(&mut p, &input(), true, &mut Default::default())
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
    let request = json!({"cwd":"/work","text":"synthetic"});
    let (_tx, mut p) = fixture(&format!(
        "{script}{}",
        r#"
echo '{"method":"turn/completed","params":{"threadId":"s","turn":{"id":"t","status":"completed"}}}'
"#
    ));
    codex::run(&mut p, &request, &mut |_| panic!("no durable id"), true).unwrap();
    let (_tx, mut p) =
        fixture(&script.replace("\"ephemeral\":true,\"id\"", "\"ephemeral\":false,\"id\""));
    assert!(
        codex::run(&mut p, &request, &mut |_| {}, true)
            .unwrap_err()
            .contains("restrictions")
    );
}

#[test]
fn pi_memory_turn_disables_session_files() {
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
    let request = json!({"text":"synthetic"});
    pi::configure(&mut cmd, &request);
    let (_tx, rx) = mpsc::channel();
    let mut p = Process::start(&mut cmd, rx).unwrap();
    pi::run(&mut p, &request, &mut |v| {
        assert_eq!(v["kind"], "assistant")
    })
    .unwrap();
    assert!(!dir.0.join("session.jsonl").exists());
}

#[test]
fn scoped_delegation_requires_tool_free_pi() {
    for write in [false, true] {
        for provider in catalog(write) {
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
        for provider in for_storage(providers(), persistent) {
            if provider["id"] != "acp" {
                assert_eq!(
                    provider["capabilities"]
                        .as_array()
                        .unwrap()
                        .contains(&json!("resume_session")),
                    persistent
                );
                if !persistent {
                    let (_tx, rx) = mpsc::channel();
                    let request =
                        json!({"provider":provider["id"],"native_id":"s","persistent":false});
                    assert_eq!(
                        run(request, rx, |_| {}).unwrap_err(),
                        "native session storage is disabled"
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
