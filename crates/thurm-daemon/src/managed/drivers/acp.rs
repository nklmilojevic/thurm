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

pub(super) fn run(p: &mut Process, input: &Value, emit: Emit<'_>) -> Outcome {
    let capabilities = initialize(p)?;
    let resume = input["native_id"].as_str();
    if resume.is_some() && capabilities["loadSession"] != true {
        return Err("ACP agent cannot resume sessions".into());
    }
    let mut params = json!({"cwd":field(input, "cwd")?,"mcpServers":[]});
    let method = if let Some(id) = resume {
        params["sessionId"] = json!(id);
        "session/load"
    } else {
        "session/new"
    };
    request(p, 2, method, params)?;
    let session = wait(p, 2)?;
    let id = match resume {
        Some(id) => id,
        None => field(&session, "sessionId")?,
    };
    if !identifier(id) {
        return Err("invalid ACP session".into());
    }
    if capabilities["loadSession"] == true {
        event(emit, "native_id", id)
    }
    if let Some(m) = model(input) {
        if !session["models"]["availableModels"]
            .as_array()
            .is_some_and(|ms| ms.iter().any(|entry| entry["modelId"] == m))
        {
            return Err("ACP model unavailable".into());
        }
        request(
            p,
            3,
            "session/set_model",
            json!({"sessionId":id,"modelId":m}),
        )?;
        wait(p, 3)?;
    }
    request(
        p,
        4,
        "session/prompt",
        json!({"sessionId":id,"prompt":[{"type":"text","text":input["text"]}]}),
    )?;
    p.ready();
    let mut pending = None;
    let mut serial = 0;
    loop {
        let v = match p.next()? {
            Message::Control(c) => {
                match field(&c,"op")?{
                    "interrupt"=>return p.interrupt(json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":id}})),
                    "respond"=>{
                        let (rpc,key,allow)=pending.take().ok_or("no pending ACP permission")?;
                        if c["decision_id"]!=key{return Err("expired ACP permission".into())}
                        let outcome=match field(&c,"answer")?{
                            "allow_once"=>json!({"outcome":"selected","optionId":allow}),
                            "deny"=>json!({"outcome":"cancelled"}),
                            _=>return Err("invalid ACP permission".into()),
                        };
                        p.send(json!({"jsonrpc":"2.0","id":rpc,"result":{"outcome":outcome}}))?;
                    }
                    _=>return Err("unsupported ACP control".into())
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
            let allow = options
                .iter()
                .find(|o| o["kind"] == "allow_once")
                .and_then(|o| o["optionId"].as_str());
            let text = params["toolCall"].to_string();
            let Some(allow) = allow.filter(|s| {
                !s.is_empty()
                    && options.iter().filter(|o| o["optionId"] == *s).count() == 1
                    && text.len() <= 4096
                    && params["toolCall"].is_object()
            }) else {
                p.send(json!({"jsonrpc":"2.0","id":v["id"],"result":{"outcome":{"outcome":"cancelled"}}}))?;
                continue;
            };
            serial += 1;
            let key = format!("acp-{serial}");
            emit(
                json!({"kind":"approval","text":text,"data":{"decision_id":key,"choices":["deny","allow_once"]}}),
            );
            pending = Some((v["id"].clone(), key, allow.to_owned()));
        } else if v["method"] == "session/update" {
            let update = &params["update"];
            match field(update, "sessionUpdate")? {
                "agent_message_chunk" if update["content"]["type"] == "text" => {
                    event(emit, "delta", field(&update["content"], "text")?)
                }
                "tool_call" | "tool_call_update" => event(emit, "tool", &update.to_string()),
                "plan" => event(emit, "plan", &update["entries"].to_string()),
                _ => {}
            }
        }
    }
}
