use super::*;
use std::collections::{HashMap, HashSet, VecDeque};

pub(super) fn write_enabled() -> bool {
    env::var("THURM_MANAGED_CODEX_WRITE").as_deref() == Ok("1")
}

pub(super) fn configure(cmd: &mut Command, cwd: &Path, write: bool) -> Outcome {
    if !write {
        cmd.args(["--disable", "shell_tool", "--disable", "unified_exec"]);
    }
    // A single TOML inline table keeps dots in paths out of CLI dotted keys.
    let path = cwd
        .to_str()
        .filter(|s| !s.chars().any(char::is_control))
        .ok_or("invalid Codex directory")?;
    cmd.arg("-c").arg(format!(
        "projects={{{}={{trust_level=\"untrusted\"}}}}",
        json!(path)
    ));
    Ok(())
}

fn request(p: &mut Process, id: u64, method: &str, params: Value) -> Outcome {
    p.send(json!({"id":id,"method":method,"params":params}))
}

fn response(p: &mut Process, id: u64) -> Result<Value, String> {
    loop {
        let Message::Provider(v) = p.next()? else {
            return Err("turn interrupted before start".into());
        };
        if v.get("method").is_some() {
            if v.get("id").is_some() {
                return Err("unexpected Codex startup request".into());
            }
            continue;
        }
        if v["id"] != id || !v["result"].is_object() {
            return Err(
                "Codex request failed. Check login, version and session availability".into(),
            );
        }
        return Ok(v["result"].clone());
    }
}

pub(super) fn open(p: &mut Process, input: &Value, write: bool) -> Result<Value, String> {
    request(
        p,
        1,
        "initialize",
        json!({"clientInfo":{"name":"thurm","version":env!("CARGO_PKG_VERSION")},"capabilities":{"experimentalApi":true}}),
    )?;
    response(p, 1)?;
    p.send(json!({"method":"initialized","params":{}}))?;
    request(
        p,
        2,
        "config/read",
        json!({"cwd":input["cwd"],"includeLayers":true}),
    )?;
    let config = response(p, 2)?;
    if config["layers"]
        .as_array()
        .ok_or("missing Codex configuration layers")?
        .iter()
        .any(|l| {
            l["name"]["type"] == "project" && l["disabledReason"].as_str().is_none_or(str::is_empty)
        })
    {
        return Err("Codex project configuration must be disabled".into());
    }
    let policy = if write { "on-request" } else { "untrusted" };
    let mut params = json!({"cwd":input["cwd"],"approvalPolicy":policy,"approvalsReviewer":"user","sandbox":if write{"workspace-write"}else{"read-only"}});
    if write {
        params["config"] = json!({"sandbox_workspace_write":{"network_access":false,"exclude_tmpdir_env_var":true,"exclude_slash_tmp":true,"writable_roots":[]}});
    } else {
        params["environments"] = json!([])
    }
    // Empty TOML tables merge with host settings. Disable every entry
    // individually before Codex initializes thread-local MCP transports.
    for server in config["config"]["mcp_servers"]
        .as_object()
        .ok_or("missing MCP configuration")?
        .keys()
    {
        if !identifier(server) || server.contains('.') {
            return Err("unsupported Codex MCP server name".into());
        }
        params["config"][format!("mcp_servers.{server}.enabled")] = json!(false);
    }
    if let Some(m) = model(input) {
        params["model"] = json!(m)
    }
    let method = if let Some(id) = input["native_id"].as_str() {
        params["threadId"] = json!(id);
        params["excludeTurns"] = json!(true);
        "thread/resume"
    } else {
        "thread/start"
    };
    request(p, 3, method, params)?;
    let result = response(p, 3)?;
    let thread = field(&result["thread"], "id")?;
    let sandbox = &result["sandbox"];
    let environments = &result["thread"]["environments"];
    let roots = json!([input["cwd"]]);
    let local = result["runtimeWorkspaceRoots"] == roots
        && environments.as_array().is_some_and(|a| {
            a.len() == 1
                && a[0]["environmentId"] == "local"
                && a[0]["cwd"] == input["cwd"]
                && a[0]["runtimeWorkspaceRoots"] == roots
        });
    let restricted = if write {
        sandbox["type"] == "workspaceWrite"
            && sandbox["excludeTmpdirEnvVar"] == true
            && sandbox["excludeSlashTmp"] == true
            && sandbox["writableRoots"] == json!([])
            && local
    } else {
        // Resume can restore the local environment. Disable it explicitly
        // on turn/start as well as disabling both shell features at launch.
        sandbox["type"] == "readOnly"
            && (environments == &json!([]) || (method == "thread/resume" && local))
    };
    if !identifier(thread)
        || input["native_id"].as_str().is_some_and(|s| s != thread)
        || result["cwd"] != input["cwd"]
        || result["approvalPolicy"] != policy
        || result["approvalsReviewer"] != "user"
        || !restricted
        || sandbox["networkAccess"] != false
    {
        return Err("Codex did not confirm managed session restrictions".into());
    }
    Ok(result)
}

fn text_input(text: &Value) -> Value {
    json!({"type":"text","text":text,"text_elements":[]})
}

struct Pending {
    id: Value,
    questions: VecDeque<Value>,
    answers: Value,
    reject: &'static str,
}

impl Pending {
    fn show(&self, emit: Emit<'_>, key: &str) -> Outcome {
        let q = self.questions.front().ok_or("missing Codex question")?;
        if q["isSecret"] == true {
            return Err("secret questions are unsupported".into());
        }
        let choices: Vec<_> = q["options"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|o| o["label"].as_str())
            .collect();
        emit(
            json!({"kind":"question","text":field(q,"question")?,"data":{"decision_id":key,"choices":choices}}),
        );
        Ok(())
    }
}

#[derive(Default)]
struct Turn {
    streamed: HashSet<String>,
    pending: HashMap<String, Pending>,
    serial: u64,
    edits: HashMap<String, String>,
}

impl Turn {
    fn decide(&mut self, v: &Value, emit: Emit<'_>) -> Outcome {
        if !self.pending.is_empty() {
            return Err("too many pending decisions".into());
        }
        let params = &v["params"];
        self.serial += 1;
        let key = format!("decision-{}", self.serial);
        let mut pending = Pending {
            id: v["id"].clone(),
            questions: VecDeque::new(),
            answers: json!({}),
            reject: "decline",
        };
        match field(v, "method")? {
            "item/tool/requestUserInput" => {
                pending.questions = params["questions"]
                    .as_array()
                    .filter(|qs| qs.len() <= 16)
                    .ok_or("invalid Codex questions")?
                    .clone()
                    .into();
                pending.show(emit, &key)?;
            }
            "item/commandExecution/requestApproval" | "item/fileChange/requestApproval" => {
                // Never offer persistent grants, rule amendments or hidden/truncated commands.
                let text = if v["method"] == "item/commandExecution/requestApproval" {
                    if params["kind"]
                        .as_str()
                        .is_some_and(|kind| kind != "command")
                        || params["environmentId"]
                            .as_str()
                            .is_some_and(|name| name != "local")
                    {
                        return Err("unsupported command approval".into());
                    }
                    if let Some(decisions) = params["availableDecisions"].as_array() {
                        if !decisions.iter().any(|x| x == "accept") {
                            return Err("unsupported Codex approval choices".into());
                        }
                        if !decisions.iter().any(|x| x == "decline") {
                            if !decisions.iter().any(|x| x == "cancel") {
                                return Err("missing safe rejection".into());
                            }
                            pending.reject = "cancel";
                        }
                    }
                    format!(
                        "Run outside the sandbox in {}?\n{}\nPermissions: {}\nNetwork: {}\nReason: {}",
                        json!(field(params, "cwd")?),
                        json!(field(params, "command")?),
                        params["additionalPermissions"],
                        params["networkApprovalContext"],
                        params["reason"]
                    )
                } else {
                    let change = self
                        .edits
                        .get(field(params, "itemId")?)
                        .ok_or("missing file change details")?;
                    format!(
                        "Allow file change {}?\nRoot: {}\nReason: {}",
                        change, params["grantRoot"], params["reason"]
                    )
                };
                if text.len() > 4096 {
                    return Err("approval too large".into());
                }
                emit(
                    json!({"kind":"approval","text":text,"data":{"decision_id":key,"choices":[pending.reject,"accept"]}}),
                );
            }
            _ => return Err("unsupported Codex approval request".into()),
        }
        self.pending.insert(key, pending);
        Ok(())
    }

    fn answer(&mut self, p: &mut Process, c: &Value, emit: Emit<'_>) -> Outcome {
        let mut pending = self
            .pending
            .remove(field(c, "decision_id")?)
            .ok_or("expired decision")?;
        let answer = field(c, "answer")?;
        let result = if let Some(q) = pending.questions.pop_front() {
            pending.answers[field(&q, "id")?] = json!({"answers":[answer]});
            if !pending.questions.is_empty() {
                self.serial += 1;
                let key = format!("decision-{}", self.serial);
                pending.show(emit, &key)?;
                self.pending.insert(key, pending);
                return Ok(());
            }
            json!({"answers":pending.answers})
        } else {
            if answer != pending.reject && answer != "accept" {
                return Err("invalid approval".into());
            }
            json!({"decision":answer})
        };
        p.send(json!({"id":pending.id,"result":result}))
    }

    fn update(&mut self, method: &str, v: &Value, emit: Emit<'_>) -> Result<bool, String> {
        match method {
            "item/agentMessage/delta" => {
                if self.streamed.len() >= 4096 {
                    return Err("too many Codex items".into());
                }
                self.streamed.insert(field(v, "itemId")?.to_owned());
                event(emit, "delta", field(v, "delta")?);
            }
            "item/started" if v["item"]["type"] == "fileChange" => {
                let item = &v["item"];
                let changes = item["changes"]
                    .as_array()
                    .filter(|changes| !changes.is_empty())
                    .ok_or("missing file changes")?;
                let text = json!(changes).to_string();
                if text.len() <= 4096 && self.edits.len() < 16 {
                    self.edits.insert(field(item, "id")?.to_owned(), text);
                }
            }
            "item/completed" => {
                let item = &v["item"];
                match field(item, "type")? {
                    "agentMessage" if !self.streamed.remove(field(item, "id")?) => {
                        event(emit, "assistant", field(item, "text")?)
                    }
                    "plan" => event(emit, "plan", field(item, "text")?),
                    "fileChange" => {
                        self.edits.remove(field(item, "id")?);
                        event(emit, "diff", &item["changes"].to_string())
                    }
                    "commandExecution" => event(
                        emit,
                        "tool",
                        &format!(
                            "{}\n{}",
                            field(item, "command")?,
                            item["aggregatedOutput"].as_str().unwrap_or("")
                        ),
                    ),
                    "mcpToolCall" | "dynamicToolCall" | "collabAgentToolCall" | "webSearch" => {
                        event(emit, "tool", &item.to_string())
                    }
                    _ => {}
                }
            }
            "turn/plan/updated" => event(emit, "plan", &v["plan"].to_string()),
            "turn/diff/updated" => event(emit, "diff", field(v, "diff")?),
            "thread/tokenUsage/updated" => {
                event(emit, "usage", &v["tokenUsage"]["last"].to_string())
            }
            "error" if v["willRetry"] != true => {
                return Err("Codex error. Check authentication and model access".into());
            }
            "turn/completed" => {
                return match field(&v["turn"], "status")? {
                    "completed" if self.pending.is_empty() => Ok(true),
                    "interrupted" => Err("Codex turn interrupted".into()),
                    _ => Err("Codex turn failed. Check login and model access".into()),
                };
            }
            _ => {}
        }
        Ok(false)
    }
}

pub(super) fn run(p: &mut Process, input: &Value, emit: Emit<'_>, write: bool) -> Outcome {
    let session = open(p, input, write)?;
    let thread = field(&session["thread"], "id")?;
    event(emit, "native_id", thread);
    let options = &input["options"];
    let mut items = vec![text_input(&input["text"])];
    for image in options["images"].as_array().into_iter().flatten() {
        items.push(json!({"type":"image","url":image}))
    }
    let mut params = json!({"threadId":thread,"input":items,"effort":options["effort"]});
    if !write {
        params["environments"] = json!([])
    }
    params["collaborationMode"] = json!({"mode":if options["plan"]==true{"plan"}else{"default"},"settings":{"model":field(&session,"model")?,"reasoning_effort":options["effort"],"developer_instructions":null}});
    request(p, 4, "turn/start", params)?;
    let mut state = Turn::default();
    let mut turn = None;
    let mut seq = 4;
    p.ready();
    loop {
        let v = match p.next()? {
            Message::Control(c) => {
                let Some(id) = turn.as_deref() else {
                    return Err("interrupted before Codex started".into());
                };
                match field(&c, "op")? {
                    "interrupt" => {
                        return p.interrupt(json!({
                            "id":seq+1, "method":"turn/interrupt",
                            "params":{"threadId":thread,"turnId":id}
                        }));
                    }
                    "steer" => {
                        seq += 1;
                        request(
                            p,
                            seq,
                            "turn/steer",
                            json!({
                                "threadId":thread,"expectedTurnId":id,"input":[text_input(&c["text"])]
                            }),
                        )?;
                    }
                    "respond" => state.answer(p, &c, emit)?,
                    _ => return Err("unsupported Codex control".into()),
                }
                continue;
            }
            Message::Provider(v) => v,
        };
        if v["method"].is_null() {
            if !v["error"].is_null() {
                return Err("Codex rejected request. Check authentication and model access".into());
            }
            if v["id"] == 4 {
                let id = field(&v["result"]["turn"], "id")?;
                if turn.as_deref().is_some_and(|t| t != id) {
                    return Err("Codex turn mismatch".into());
                }
                turn = Some(id.to_owned());
            }
            continue;
        }
        let method = field(&v, "method")?;
        let params = &v["params"];
        if params["threadId"] != thread {
            if !v["id"].is_null() {
                return Err("unexpected Codex request".into());
            }
            continue;
        }
        let id = params["turnId"]
            .as_str()
            .or_else(|| params["turn"]["id"].as_str());
        if method == "turn/started" && turn.is_none() {
            turn = id.map(str::to_owned)
        }
        if turn.is_none() || id != turn.as_deref() {
            if !v["id"].is_null() {
                return Err("unexpected Codex turn".into());
            }
            continue;
        }
        if !v["id"].is_null() {
            if method == "item/permissions/requestApproval" {
                p.send(json!({"id":v["id"],"result":{"permissions":{},"scope":"turn"}}))?;
                continue;
            }
            if !write && method != "item/tool/requestUserInput" {
                return Err("tool consent disabled for read-only Codex".into());
            }
            state.decide(&v, emit)?
        } else if state.update(method, params, emit)? {
            return Ok(());
        }
    }
}
