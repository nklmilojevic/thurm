use super::*;

fn request(p: &mut Process, id: u64, method: &str, params: Value) -> Outcome {
    p.send(json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}))
}

pub(super) fn initialize(p: &mut Process) -> Result<Value, String> {
    request(
        p,
        1,
        "initialize",
        json!({"protocolVersion":1,"clientCapabilities":{},"clientInfo":{"name":"thurm","version":env!("CARGO_PKG_VERSION")}}),
    )?;
    let response = wait(p, 1)?;
    if response["protocolVersion"] != 1 {
        return Err("incompatible ACP protocol".into());
    }
    Ok(response["agentCapabilities"].clone())
}

fn wait(p: &mut Process, id: u64) -> Result<Value, String> {
    loop {
        let Message::Provider(v) = p.next()? else {
            return Err("ACP startup interrupted".into());
        };
        if v["jsonrpc"] != "2.0" {
            return Err("invalid ACP frame".into());
        }
        // session/load replays history before replying. It is already in the journal.
        if v["id"].is_null() && v["method"].is_string() {
            continue;
        }
        if v["id"] != id || !v["error"].is_null() || v.get("result").is_none() {
            return Err("ACP session unavailable. Check host login and configuration".into());
        }
        return Ok(v["result"].clone());
    }
}

pub(super) fn valid_session_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 1024 && !id.chars().any(char::is_control)
}

fn select_model(
    p: &mut Process,
    session: &Value,
    id: &str,
    model: &str,
    antigravity: bool,
) -> Outcome {
    let selector = session["configOptions"].as_array().and_then(|options| {
        options
            .iter()
            .find(|o| o["category"] == "model" && o["type"] == "select")
    });
    // Antigravity lists effort-specific IDs in models and only families in configOptions.
    let listed = session["models"]["availableModels"]
        .as_array()
        .is_some_and(|ms| ms.iter().any(|entry| entry["modelId"] == model));
    if let Some(selector) = selector.filter(|_| !antigravity || !listed) {
        let available = selector["options"].as_array().is_some_and(|options| {
            options.iter().any(|o| match o["options"].as_array() {
                Some(group) => group.iter().any(|item| item["value"] == model),
                None => o["value"] == model,
            })
        });
        if !available {
            return Err("ACP model unavailable".into());
        }
        request(
            p,
            3,
            "session/set_config_option",
            json!({"sessionId":id,"configId":field(selector,"id")?,"value":model}),
        )?;
    } else if listed {
        request(
            p,
            3,
            "session/set_model",
            json!({"sessionId":id,"modelId":model}),
        )?;
    } else {
        return Err("ACP model unavailable".into());
    }
    wait(p, 3)?;
    Ok(())
}

struct Permission {
    rpc: Value,
    key: String,
    allow: String,
    reject: Option<String>,
}

fn unique_option(options: &[Value], kind: &str) -> Option<String> {
    let mut matches = options.iter().filter(|o| o["kind"] == kind);
    let id = matches.next()?["optionId"].as_str()?;
    (matches.next().is_none()
        && !id.is_empty()
        && options.iter().filter(|o| o["optionId"] == id).count() == 1)
        .then(|| id.to_owned())
}

fn permission_response(rpc: &Value, selected: Option<&str>) -> Value {
    let outcome = match selected {
        Some(id) => json!({"outcome":"selected","optionId":id}),
        None => json!({"outcome":"cancelled"}),
    };
    json!({"jsonrpc":"2.0","id":rpc,"result":{"outcome":outcome}})
}

fn cancel(p: &mut Process, id: &str, rpc: Option<&Value>) -> Outcome {
    let notification = json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":id}});
    p.cancelling();
    p.send(notification)?;
    if let Some(rpc) = rpc {
        p.send(permission_response(rpc, None))?;
    }
    // Controls can win the poll while a permission is already buffered.
    while let Ok(message) = p.next() {
        let Message::Provider(v) = message else {
            continue;
        };
        if v["method"].is_null() && v["id"] == 4 {
            break;
        }
        if v["method"] == "session/request_permission"
            && v["params"]["sessionId"] == id
            && !v["id"].is_null()
        {
            p.send(permission_response(&v["id"], None))?;
        }
    }
    Err("interrupted".into())
}

fn identified_action(details: &Value) -> bool {
    let input = &details["rawInput"];
    let present = |v: &Value| v.as_str().is_some_and(|s| !s.trim().is_empty());
    let command = present(&input["command"])
        || input["command"]
            .as_array()
            .is_some_and(|a| !a.is_empty() && a.iter().all(present));
    let path = present(&input["path"])
        || present(&input["file_path"])
        || details["locations"]
            .as_array()
            .is_some_and(|a| !a.is_empty() && a.iter().all(|loc| present(&loc["path"])));
    match details["kind"].as_str() {
        Some("execute") => command,
        Some("read" | "edit" | "delete") => path,
        Some("move") => present(&input["source"]) && present(&input["destination"]),
        None | Some("other") => command || path,
        _ => false,
    }
}

#[derive(Default)]
struct Tools(std::collections::HashMap<String, Value>);

impl Tools {
    fn merge(&mut self, update: &Value) -> Option<String> {
        let key = update["toolCallId"].as_str().filter(|s| !s.is_empty());
        let mut details = key
            .and_then(|id| self.0.remove(id))
            .unwrap_or_else(|| json!({}));
        if update["sessionUpdate"] == "tool_call" {
            details = json!({});
        }
        for (name, value) in update.as_object()? {
            if name != "sessionUpdate" && !value.is_null() {
                details[name] = value.clone();
            }
        }
        let text = details.to_string();
        if text.len() > 4096 {
            return None;
        }
        let identified = key.is_some()
            && identified_action(&details)
            && details["title"].as_str().is_some_and(|s| {
                !s.trim().is_empty() && Some(s.trim()) != key && !s.chars().any(char::is_control)
            });
        if let Some(key) = key
            && self.0.len() < 64
        {
            self.0.insert(key.to_owned(), details);
        }
        identified.then_some(text)
    }
}

pub(super) fn run(p: &mut Process, input: &Value, emit: Emit<'_>) -> Outcome {
    let resume = match &input["native_id"] {
        Value::Null => None,
        Value::String(id) if valid_session_id(id) => Some(id.as_str()),
        _ => return Err("invalid ACP session".into()),
    };
    let capabilities = initialize(p)?;
    let restore = if capabilities["sessionCapabilities"]["resume"].is_object() {
        Some("session/resume")
    } else if capabilities["loadSession"] == true {
        Some("session/load")
    } else {
        None
    };
    let mut params = json!({"cwd":field(input,"cwd")?,"mcpServers":[]});
    let method = if let Some(id) = resume {
        params["sessionId"] = json!(id);
        restore.ok_or("ACP agent cannot resume sessions")?
    } else {
        "session/new"
    };
    request(p, 2, method, params)?;
    let session = wait(p, 2)?;
    let id = match resume {
        Some(id) => id,
        None => field(&session, "sessionId")?,
    };
    if !valid_session_id(id) {
        return Err("invalid ACP session".into());
    }
    if restore.is_some() {
        event(emit, "native_id", id)
    }
    if let Some(m) = model(input) {
        select_model(p, &session, id, m, input["provider"] == "agy")?;
    }
    request(
        p,
        4,
        "session/prompt",
        json!({"sessionId":id,"prompt":[{"type":"text","text":input["text"]}]}),
    )?;
    p.ready();
    let mut tools = Tools::default();
    let mut pending: Option<Permission> = None;
    let mut serial = 0;
    let mut item = 0u64;
    loop {
        let v = match p.next()? {
            Message::Control(c) => {
                match field(&c, "op")? {
                    "interrupt" => {
                        return cancel(p, id, pending.as_ref().map(|permission| &permission.rpc));
                    }
                    "respond" => {
                        let permission = pending.take().ok_or("no pending ACP permission")?;
                        if c["decision_id"] != permission.key {
                            return Err("expired ACP permission".into());
                        }
                        let selected = match field(&c, "answer")? {
                            "allow_once" => &permission.allow,
                            "deny" => match &permission.reject {
                                Some(reject) => reject,
                                None => return cancel(p, id, Some(&permission.rpc)),
                            },
                            _ => return Err("invalid ACP permission".into()),
                        };
                        p.send(permission_response(&permission.rpc, Some(selected)))?;
                    }
                    _ => return Err("unsupported ACP control".into()),
                }
                continue;
            }
            Message::Provider(v) => v,
        };
        if v["jsonrpc"] != "2.0" {
            return Err("invalid ACP frame".into());
        }
        if v["method"].is_null() {
            return if v["id"] == 4 && v["result"]["stopReason"] == "end_turn" && pending.is_none() {
                Ok(())
            } else {
                Err("ACP turn failed or stopped early".into())
            };
        }
        let params = &v["params"];
        if params["sessionId"] != id && v["id"].is_null() {
            continue;
        }
        if params["sessionId"] != id {
            return Err("wrong ACP session".into());
        }
        if !v["id"].is_null() {
            if v["method"] != "session/request_permission" || pending.is_some() {
                return Err("unexpected ACP request".into());
            }
            let options = params["options"].as_array().ok_or("missing ACP choices")?;
            let reject = unique_option(options, "reject_once");
            let Some((allow, mut text)) =
                unique_option(options, "allow_once").zip(tools.merge(&params["toolCall"]))
            else {
                if reject.is_none() {
                    event(
                        emit,
                        "notice",
                        "Cannot safely reject this ACP action. Cancelling the turn.",
                    );
                    return cancel(p, id, Some(&v["id"]));
                }
                p.send(permission_response(&v["id"], reject.as_deref()))?;
                continue;
            };
            if reject.is_none() {
                text.push_str(
                    "\nDeny will cancel this turn because the agent offers no one-time rejection.",
                );
            }
            serial += 1;
            let key = format!("acp-{serial}");
            emit(
                json!({"kind":"approval","text":text,"data":{"decision_id":key,"choices":["deny","allow_once"]}}),
            );
            pending = Some(Permission {
                rpc: v["id"].clone(),
                key,
                allow,
                reject,
            });
        } else if v["method"] == "session/update" {
            let update = &params["update"];
            match field(update, "sessionUpdate")? {
                "agent_message_chunk" if update["content"]["type"] == "text" => {
                    let fallback = item.to_string();
                    let id = if update["messageId"].is_null() {
                        fallback.as_str()
                    } else {
                        item_id(update, "messageId")?
                    };
                    output(
                        emit,
                        "delta",
                        update["content"]["text"]
                            .as_str()
                            .ok_or("invalid ACP text chunk")?,
                        Some(id),
                    )
                }
                "tool_call" | "tool_call_update" => {
                    item += 1;
                    tools.merge(update);
                    event(emit, "tool", &update.to_string())
                }
                "plan" => event(emit, "plan", &update["entries"].to_string()),
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod tests;
