use super::*;

pub(super) fn restrict_tools(cmd: &mut Command) {
    cmd.args([
        "--mode",
        "rpc",
        "--no-tools",
        "--no-extensions",
        "--no-mcp",
        "--no-approve",
        "--no-skills",
        "--no-prompt-templates",
        "--no-context-files",
        "--no-themes",
        // Pi discovers both agent prompts even with --no-context-files.
        // Literal overrides can be interpreted as paths in the checkout.
        "--system-prompt",
        "/dev/null",
        "--append-system-prompt",
        "/dev/null",
    ]);
}

pub(super) fn configure(cmd: &mut Command, input: &Value) {
    if let Some(m) = model(input) {
        cmd.arg("--model").arg(m);
    }
    if let Some(e) = input["options"]["effort"].as_str() {
        cmd.arg("--thinking").arg(e);
    }
    if input["persistent"] != true {
        cmd.arg("--no-session");
    } else if let Some(s) = input["native_id"].as_str() {
        cmd.arg("--session").arg(s);
    }
}

pub(super) fn state(p: &mut Process, early: &mut Steering) -> Result<Value, String> {
    p.send(json!({"id":"state","type":"get_state"}))?;
    loop {
        let v = match p.next()? {
            Message::Provider(v) => v,
            Message::Control(c) if c["op"] == "steer" => {
                early.queue(c)?;
                continue;
            }
            Message::Control(_) => return Err("Pi startup interrupted".into()),
        };
        if v["type"] == "response" && v["id"] == "state" && v["success"] == true {
            return Ok(v["data"].clone());
        }
        if v["type"] != "session_start" {
            return Err("Pi RPC unavailable".into());
        }
    }
}

fn interrupt(p: &mut Process, mut pending: usize) -> Outcome {
    // Pi continues queued messages after abort. On failure or timeout, let
    // Process drop kill the group without issuing an unsafe abort.
    p.cancelling();
    // Pi handles input lines concurrently. A steer still in preflight
    // could otherwise land in the queue after clear_queue.
    while pending > 0 {
        let Message::Provider(v) = p.next()? else {
            return Err("Pi cancellation interrupted".into());
        };
        if v["type"] == "response" && v["command"] == "steer" {
            pending -= 1;
        }
    }
    p.send(json!({"id":"clear","type":"clear_queue"}))?;
    while let Message::Provider(v) = p.next()? {
        if v["type"] == "response" && v["id"] == "clear" {
            if v["success"] == true {
                return p.interrupt(json!({"type":"abort"}));
            }
            break;
        }
    }
    Err("Pi failed to clear queue".into())
}

fn steer(p: &mut Process, control: &Value) -> Outcome {
    p.send(json!({"type":"steer","message":field(control,"text")?}))
}

pub(super) fn run(p: &mut Process, input: &Value, emit: Emit<'_>) -> Outcome {
    let mut early = Steering::default();
    let data = state(p, &mut early)?;
    let session = field(&data, "sessionId")?;
    if !identifier(session) || input["native_id"].as_str().is_some_and(|s| s != session) {
        return Err("Pi resume mismatch".into());
    }
    if data["model"]["id"] == "unknown" {
        return Err("Sign in to Pi on the host".into());
    }
    if input["persistent"] == true {
        event(emit, "native_id", session);
    } else if !data["sessionFile"].is_null() {
        return Err("Pi session storage is enabled".into());
    }
    p.send(json!({"id":"turn","type":"prompt","message":input["text"]}))?;
    let mut accepted = false;
    let mut pending = 0usize;
    let mut item = 0u64;
    let mut streamed = false;
    let mut completed = false;
    loop {
        let v = match p.next()? {
            Message::Control(c) => {
                match field(&c, "op")? {
                    "interrupt" => return interrupt(p, pending),
                    "steer" if !accepted => early.queue(c)?,
                    "steer" => {
                        steer(p, &c)?;
                        pending += 1;
                    }
                    _ => return Err("unsupported Pi control".into()),
                }
                continue;
            }
            Message::Provider(v) => v,
        };
        match field(&v, "type")? {
            "response" if v["success"] != true => {
                return Err("Pi rejected command. Check login and model".into());
            }
            "response" if v["id"] == "turn" && !accepted => {
                accepted = true;
                p.ready();
                for control in early.0.drain(..) {
                    steer(p, &control)?;
                    pending += 1;
                }
            }
            "response" if v["command"] == "steer" && pending > 0 => pending -= 1,
            "message_update" if v["assistantMessageEvent"]["type"] == "text_delta" => {
                let delta = &v["assistantMessageEvent"];
                output(
                    emit,
                    "delta",
                    delta["delta"].as_str().ok_or("invalid Pi delta")?,
                    Some(&item.to_string()),
                );
                streamed = true;
            }
            "message_end" if v["message"]["role"] == "assistant" => {
                let message = &v["message"];
                completed = matches!(field(message, "stopReason")?, "stop" | "length");
                if !streamed {
                    for part in message["content"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter(|v| v["type"] == "text")
                    {
                        output(
                            emit,
                            "assistant",
                            field(part, "text")?,
                            Some(&item.to_string()),
                        );
                    }
                }
                item += 1;
                streamed = false;
                if message["usage"].is_object() {
                    event(emit, "usage", &message["usage"].to_string())
                }
            }
            "agent_settled" if pending > 0 || !early.0.is_empty() => {
                event(
                    emit,
                    "notice",
                    "Pi may have missed a steering message. Check the reply before retrying.",
                );
                return Err("Pi settled before confirming steering delivery.".into());
            }
            "agent_settled" => {
                return if completed && v["aborted"] == false {
                    Ok(())
                } else {
                    Err("Pi turn failed. Check authentication and model".into())
                };
            }
            "extension_ui_request" | "tool_execution_start" => {
                return Err("unexpected Pi tool request".into());
            }
            _ => {}
        }
    }
}
