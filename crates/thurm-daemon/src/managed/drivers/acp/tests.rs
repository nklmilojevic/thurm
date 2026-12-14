use super::*;
use std::sync::mpsc;

fn fixture(
    capabilities: Value,
    session: Value,
    setup: &str,
    turn: &str,
) -> (mpsc::Sender<Value>, Process) {
    let script = format!(
        r#"
read -r init
echo '{{"jsonrpc":"2.0","id":1,"result":{{"protocolVersion":1,"agentCapabilities":{capabilities}}}}}'
read -r start
echo '{{"jsonrpc":"2.0","id":2,"result":{session}}}'
{setup}
read -r prompt
case "$prompt" in *session/prompt*) ;; *) exit 1;; esac
{turn}
echo '{{"jsonrpc":"2.0","id":4,"result":{{"stopReason":"end_turn"}}}}'
echo '{{"ack":true}}'
"#
    );
    let mut cmd = Command::new("/bin/sh");
    cmd.env_clear().args(["-ec", &script]);
    let (tx, rx) = mpsc::channel();
    (tx, Process::start(&mut cmd, rx).unwrap())
}

#[test]
fn opaque_session_round_trips_with_resume_only_and_prefers_resume_to_load() {
    let mut input = json!({"cwd":"/work","text":"hello"});
    let caps = json!({"sessionCapabilities":{"resume":{}}});
    let (_tx, mut p) = fixture(caps.clone(), json!({"sessionId":"host:thread/1"}), "", "");
    run(&mut p, &input.clone(), &mut |v| {
        assert_eq!(v["kind"], "native_id");
        input["native_id"] = v["text"].clone();
    })
    .unwrap();
    assert_eq!(input["native_id"], "host:thread/1");
    for capabilities in [
        caps,
        json!({"sessionCapabilities":{"resume":{}},"loadSession":true}),
    ] {
        let (_tx, mut p) = fixture(
            capabilities,
            json!({}),
            r#"
case "$start" in *session/resume*) ;; *) exit 1;; esac
case "$start" in *'"sessionId":"host:thread/1"'*) ;; *) exit 1;; esac
"#,
            "",
        );
        run(&mut p, &input, &mut |_| {}).unwrap();
    }
    assert!(valid_session_id(&"x".repeat(1024)));
    for invalid in ["", "a\nb", &"x".repeat(1025)] {
        assert!(!valid_session_id(invalid));
    }
}

#[test]
fn model_selection_uses_advertised_protocol() {
    assert!(valid_model("acp", "claude:opus[1m]"));
    assert!(!valid_model("codex", "claude:opus[1m]"));
    for invalid in ["", "abc\n", &"x".repeat(257)] {
        assert!(!valid_model("acp", invalid));
    }
    let mut session =
        json!({"sessionId":"s","models":{"availableModels":[{"modelId":"claude:opus[1m]"}]}});
    for options in [
        Value::Null,
        json!([{"value":"claude:opus[1m]"}]),
        json!([{"group":"g","options":[{"value":"claude:opus[1m]"}]}]),
    ] {
        let check = if options.is_null() {
            r#"case "$choice" in *session/set_model*) ;; *) exit 1;; esac
case "$choice" in *'"modelId":"claude:opus[1m]"'*) ;; *) exit 1;; esac
case "$choice" in *'"sessionId":"s"'*) ;; *) exit 1;; esac"#
        } else {
            session["configOptions"] =
                json!([{"type":"select","id":"which","category":"model","options":options}]);
            r#"case "$choice" in *session/set_config_option*) ;; *) exit 1;; esac
case "$choice" in *'"configId":"which"'*) ;; *) exit 1;; esac
case "$choice" in *'"sessionId":"s"'*) ;; *) exit 1;; esac
case "$choice" in *'"value":"claude:opus[1m]"'*) ;; *) exit 1;; esac"#
        };
        let setup = format!(
            r#"
read -r choice
{check}
echo '{{"jsonrpc":"2.0","id":3,"result":{{}}}}'
"#
        );
        let (_tx, mut p) = fixture(json!({}), session.clone(), &setup, "");
        run(
            &mut p,
            &json!({"cwd":"/work","model":"claude:opus[1m]","text":"test"}),
            &mut |_| {},
        )
        .unwrap();
    }
    session["configOptions"][0]["options"] = json!([{"value":"other"}]);
    let (_tx, mut p) = fixture(json!({}), session, "", "");
    assert_eq!(
        run(
            &mut p,
            &json!({"cwd":"/work","model":"claude:opus[1m]"}),
            &mut |_| {}
        )
        .unwrap_err(),
        "ACP model unavailable"
    );
}

const ACTION: &str = r#"
echo '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":"tool_call","toolCallId":"a","title":"Read file"}}}'
echo '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":"tool_call_update","toolCallId":"a","rawInput":{"path":"target.txt"}}}}'
"#;

const ASK: &str = r#"
echo '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":"tool_call_update","toolCallId":"a","rawInput":null}}}'
echo '{"jsonrpc":"2.0","id":17,"method":"session/request_permission","params":{"sessionId":"s","toolCall":{"toolCallId":"a"},"options":[{"kind":"allow_once","optionId":"yes"},{"kind":"reject_once","optionId":"no"}]}}'
"#;

const DENIED: &str = r#"
read -r answer
case "$answer" in *'"id":17'*) ;; *) exit 1;; esac
case "$answer" in *'"optionId":"no"'*) ;; *) exit 1;; esac
case "$answer" in *'"outcome":"selected"'*) ;; *) exit 1;; esac
"#;

#[test]
fn deny_selects_reject_once_and_empty_chunks_do_not_end_the_turn() {
    let turn = [ACTION, ASK, DENIED, r#"
echo '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":""}}}}'
echo '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"done"}}}}'
"#].concat();
    let (tx, mut p) = fixture(json!({}), json!({"sessionId":"s"}), "", &turn);
    let mut approvals = 0;
    let mut deltas = vec![];
    run(&mut p, &json!({"cwd":"/work","text":"hi"}), &mut |v| {
        if v["kind"] == "approval" {
            approvals += 1;
            let text = v["text"].as_str().unwrap();
            assert!(text.contains("Read file") && text.contains("target.txt"));
            tx.send(json!({"op":"respond","decision_id":v["data"]["decision_id"],"answer":"deny"}))
                .unwrap();
        } else if v["kind"] == "delta" {
            deltas.push(v["text"].clone());
        }
    })
    .unwrap();
    assert_eq!(approvals, 1);
    assert_eq!(deltas, [json!("done")]);
}

#[test]
fn bare_tool_id_cannot_borrow_another_actions_details() {
    for prior in [
        String::new(),
        ACTION.lines().take(2).collect::<Vec<_>>().join("\n"),
        ACTION.replace(
            r#""title":"Read file""#,
            r#""title":"Execute","kind":"execute""#,
        ),
        ACTION.replace(r#""a""#, r#""b""#),
    ] {
        let (_tx, mut p) = fixture(
            json!({}),
            json!({"sessionId":"s"}),
            "",
            &(prior + ASK + DENIED),
        );
        run(&mut p, &json!({"cwd":"/work","text":"hi"}), &mut |v| {
            assert_ne!(v["kind"], "approval")
        })
        .unwrap();
    }
}

#[test]
fn interrupt_or_ambiguous_denial_cancels_prompt_and_permission() {
    for (interrupt, buffered) in [(true, false), (false, false), (true, true)] {
        let ask = if interrupt {
            ASK.to_owned()
        } else {
            ASK.replace(
                r#""optionId":"no""#,
                r#""optionId":"no"},{"kind":"reject_always","optionId":"no""#,
            )
        };
        let turn = [
            ACTION,
            &ask,
            r#"
read -r cancel
case "$cancel" in *session/cancel*'"sessionId":"s"'*) ;; *) exit 1;; esac
read -r answer
case "$answer" in *'"id":17'*) ;; *) exit 1;; esac
case "$answer" in *'"outcome":"cancelled"'*) ;; *) exit 1;; esac
"#,
        ]
        .concat();
        let (tx, mut p) = fixture(json!({}), json!({"sessionId":"s"}), "", &turn);
        let result = run(&mut p, &json!({"cwd":"/work","text":"hi"}), &mut |v| {
            if buffered && v["kind"] == "tool" && v["text"].as_str().unwrap().contains("target.txt")
            {
                tx.send(json!({"op":"interrupt"})).unwrap();
            } else if v["kind"] == "approval" {
                assert!(!buffered);
                let control = if interrupt {
                    json!({"op":"interrupt"})
                } else {
                    assert!(v["text"].as_str().unwrap().contains("cancel"));
                    json!({"op":"respond","decision_id":v["data"]["decision_id"],"answer":"deny"})
                };
                tx.send(control).unwrap();
            }
        });
        assert_eq!(result.unwrap_err(), "interrupted");
        assert!(matches!(p.next(),Ok(Message::Provider(v)) if v["ack"] == true));
    }
}

#[test]
fn tool_cache_is_bounded_and_drops_stale_details() {
    let mut tools = Tools::default();
    for i in 0..65 {
        tools.merge(&json!({"toolCallId":i.to_string(),"title":"Read target.txt"}));
    }
    assert_eq!(tools.0.len(), 64);
    assert!(tools.merge(&json!({"toolCallId":"64"})).is_none());
    assert!(
        tools
            .merge(&json!({"toolCallId":"1","rawInput":"x".repeat(4097)}))
            .is_none()
    );
    assert!(tools.merge(&json!({"toolCallId":"1"})).is_none());
    for title in ["", "  ", "2", "\u{7}"] {
        assert!(
            tools
                .merge(&json!({"toolCallId":"2","title":title}))
                .is_none()
        );
    }
    assert!(
        tools
            .merge(&json!({"toolCallId":"3","sessionUpdate":"tool_call"}))
            .is_none()
    );
}

#[test]
fn malformed_text_is_not_an_empty_chunk() {
    let (_tx, mut p) = fixture(
        json!({}),
        json!({"sessionId":"s"}),
        "",
        r#"
echo '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":1}}}}'
"#,
    );
    assert_eq!(
        run(&mut p, &json!({"cwd":"/work","text":"test"}), &mut |_| {}).unwrap_err(),
        "invalid ACP text chunk"
    );
}

// Uses the host login and creates an empty native session. No prompt is sent.
#[test]
#[ignore = "requires authenticated agy and a disposable THURM_SMOKE directory"]
fn live_agy() {
    let cwd = PathBuf::from(env::var_os("THURM_SMOKE").expect("set THURM_SMOKE"))
        .canonicalize()
        .unwrap();
    let roots = std::slice::from_ref(&cwd);
    let (catalog, _) = discover(&json!({"provider":"agy","cwd":cwd}), roots).unwrap();
    let model = field(&catalog["data"][0], "model").unwrap();
    let mut params = json!({"cwd":cwd,"mcpServers":[]});
    for method in ["session/new", "session/resume"] {
        let mut cmd = command("agy").unwrap();
        restrict_paths(&mut cmd, &cwd, roots).unwrap();
        native_directory(&mut cmd, "agy", &cwd);
        let (_tx, rx) = mpsc::channel();
        let mut process = Process::start(&mut cmd, rx).unwrap();
        let caps = initialize(&mut process).unwrap();
        assert!(caps["sessionCapabilities"]["resume"].is_object());
        request(&mut process, 2, method, params.clone()).unwrap();
        let session = wait(&mut process, 2).unwrap();
        if method == "session/new" {
            params["sessionId"] = json!(field(&session, "sessionId").unwrap());
        }
        let id = field(&params, "sessionId").unwrap();
        select_model(&mut process, &session, id, model, true).unwrap();
    }
}
