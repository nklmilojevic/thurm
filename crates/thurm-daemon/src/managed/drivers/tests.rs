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
    if id == "codex" {
        codex::configure(&mut cmd, &cwd, write).unwrap()
    }
    let (_tx, rx) = mpsc::channel();
    let mut p = Process::start(&mut cmd, rx).unwrap();
    let input = json!({"provider":id,"cwd":cwd});
    match id {
        "codex" => {
            codex::open(&mut p, &input, write).unwrap();
        }
        "pi" => {
            assert!(pi::state(&mut p).unwrap()["sessionId"].is_string());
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
    json!({"native_id":"s","cwd":"/work","text":"synthetic"})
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
echo '{"method":"item/tool/requestUserInput","id":18,"params":{"threadId":"s","turnId":"t","questions":[{"id":"q","question":"Continue?","options":[{"label":"yes"}]}]}}'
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
        codex::open(&mut p, &input(), true)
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
fn codex_interrupt_and_disconnect() {
    let (tx, mut p) = fixture(&format!(
        "{OPEN}{}",
        r#"
echo '{"method":"item/agentMessage/delta","params":{"threadId":"s","turnId":"t","itemId":"x","delta":"ok"}}'
read -r interrupt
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
fn rejects_malformed_frames_unknown_controls_and_oversize() {
    for provider in ["codex", "claude", "acp", "pi", "opencode"] {
        for script in ["echo garbage", "echo '[]'", "exit 0", "read -r start"] {
            let (tx, mut p) = fixture(script);
            if script.starts_with("read") {
                tx.send(json!({"op":"unexpected"})).unwrap();
            }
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
    for id in ["claude", "opencode"] {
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
