//! JSON-RPC 2.0 framing, lifecycle gating, and stdio transport for `thurm mcp`.

use std::io::{BufRead, BufReader, BufWriter, Write};
use std::process::ExitCode;
use std::sync::Arc;

use serde_json::{Value, json};
use thurm_client::Client;

use super::scope::AuthorizedScope;
use super::tools::{self, ToolCallError};

/// Maximum newline-delimited JSON-RPC request size (`2 MiB`).
pub(crate) const MAX_JSONRPC_LINE_BYTES: usize = 2 * 1024 * 1024;

pub(crate) const SUPPORTED_PROTOCOL_VERSIONS: &[&str] =
    &["2025-06-18", "2025-03-26", "2024-11-05"];
pub(crate) const DEFAULT_PROTOCOL_VERSION: &str = "2025-03-26";

pub(crate) const PARSE_ERROR: i64 = -32700;
pub(crate) const INVALID_REQUEST: i64 = -32600;
pub(crate) const METHOD_NOT_FOUND: i64 = -32601;
pub(crate) const INVALID_PARAMS: i64 = -32602;
pub(crate) const INTERNAL_ERROR: i64 = -32603;
pub(crate) const SERVER_NOT_INITIALIZED: i64 = -32002;

/// Per-session MCP lifecycle state (one per stdio connection or HTTP `Mcp-Session-Id`).
#[derive(Debug, Clone)]
pub(crate) struct McpSessionState {
    tasks: super::delegation::SessionTasks,
    pub(crate) initialized: bool,
    pub(crate) protocol_version: String,
}

impl Default for McpSessionState {
    fn default() -> Self {
        Self {
            tasks: Default::default(),
            initialized: false,
            protocol_version: DEFAULT_PROTOCOL_VERSION.to_owned(),
        }
    }
}

/// Runs the newline-delimited JSON-RPC 2.0 server over `stdin` / `stdout`.
///
/// `stdout` is reserved strictly for `\n`-delimited JSON-RPC responses; all diagnostics go to
/// `stderr`.
pub(crate) fn serve_stdio(client: Arc<Client>, scope: Arc<AuthorizedScope>) -> crate::R {
    let stdin = std::io::stdin().lock();
    let stdout = std::io::stdout().lock();
    let mut reader = BufReader::new(stdin);
    let mut writer = BufWriter::new(stdout);
    serve_stdio_rw(&mut reader, &mut writer, &client, &scope)?;
    Ok(ExitCode::SUCCESS)
}

pub(crate) fn serve_stdio_rw<R: BufRead, W: Write>(
    reader: &mut R,
    writer: &mut W,
    client: &Client,
    scope: &AuthorizedScope,
) -> std::io::Result<()> {
    let mut session = McpSessionState::default();
    loop {
        match read_bounded_line(reader, MAX_JSONRPC_LINE_BYTES)? {
            BoundedLine::Eof => break,
            BoundedLine::TooLong => {
                let err = jsonrpc_error(
                    Value::Null,
                    PARSE_ERROR,
                    format!("Parse error: line exceeds {MAX_JSONRPC_LINE_BYTES} byte limit"),
                );
                write_json_line(writer, &err)?;
            }
            BoundedLine::InvalidUtf8 => {
                let err = jsonrpc_error(Value::Null, PARSE_ERROR, "Parse error: invalid UTF-8");
                write_json_line(writer, &err)?;
            }
            BoundedLine::Line(line) => {
                if line.trim().is_empty() {
                    continue;
                }
                if let Some(resp) = handle_jsonrpc_message(&line, &mut session, client, scope) {
                    write_json_line(writer, &resp)?;
                }
            }
        }
    }
    Ok(())
}

fn write_json_line<W: Write>(writer: &mut W, msg: &Value) -> std::io::Result<()> {
    serde_json::to_writer(&mut *writer, msg).map_err(std::io::Error::other)?;
    writer.write_all(b"\n")?;
    writer.flush()
}

#[derive(Debug, PartialEq, Eq)]
enum BoundedLine {
    Eof,
    Line(String),
    TooLong,
    InvalidUtf8,
}

/// Reads a single `\n`-terminated line up to `max_bytes` (excluding trailing `\r\n` / `\n`).
/// When a line exceeds `max_bytes`, discards the remainder through the next `\n` (or EOF)
/// without unbounded allocation and returns `BoundedLine::TooLong`.
fn read_bounded_line<R: BufRead>(reader: &mut R, max_bytes: usize) -> std::io::Result<BoundedLine> {
    let mut buf = Vec::new();
    let mut oversized = false;

    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            if oversized {
                return Ok(BoundedLine::TooLong);
            }
            if buf.is_empty() {
                return Ok(BoundedLine::Eof);
            }
            break;
        }

        if let Some(nl_pos) = available.iter().position(|&b| b == b'\n') {
            if !oversized {
                let chunk = &available[..nl_pos];
                if buf.len().saturating_add(chunk.len()) > max_bytes {
                    oversized = true;
                } else {
                    buf.extend_from_slice(chunk);
                }
            }
            reader.consume(nl_pos + 1);
            if oversized {
                return Ok(BoundedLine::TooLong);
            }
            break;
        } else {
            let chunk_len = available.len();
            if !oversized {
                if buf.len().saturating_add(chunk_len) > max_bytes {
                    oversized = true;
                    buf.clear();
                    buf.shrink_to_fit();
                } else {
                    buf.extend_from_slice(available);
                }
            }
            reader.consume(chunk_len);
        }
    }

    if buf.last() == Some(&b'\r') {
        buf.pop();
    }

    match String::from_utf8(buf) {
        Ok(s) => Ok(BoundedLine::Line(s)),
        Err(_) => Ok(BoundedLine::InvalidUtf8),
    }
}

/// Parses and dispatches one JSON-RPC 2.0 message against `session`, returning `None` for
/// notifications.
pub(crate) fn handle_jsonrpc_message(
    raw: &str,
    session: &mut McpSessionState,
    client: &Client,
    scope: &AuthorizedScope,
) -> Option<Value> {
    let val: Value = match serde_json::from_str(raw) {
        Ok(v) => v,
        Err(_) => return Some(jsonrpc_error(Value::Null, PARSE_ERROR, "Parse error")),
    };

    let Some(obj) = val.as_object() else {
        return Some(jsonrpc_error(
            Value::Null,
            INVALID_REQUEST,
            "Invalid Request: expected JSON object",
        ));
    };

    let id = match obj.get("id") {
        None => None,
        Some(v) if is_valid_jsonrpc_id(v) => Some(v.clone()),
        Some(_) => {
            return Some(jsonrpc_error(
                Value::Null,
                INVALID_REQUEST,
                "Invalid Request: 'id' must be a string, number, or null",
            ));
        }
    };

    // Notifications (messages without `"id"`) must never emit a JSON-RPC response.
    let is_notification = id.is_none();
    let reply_id = id.unwrap_or(Value::Null);

    let jsonrpc_ok_ver = obj.get("jsonrpc").and_then(Value::as_str) == Some("2.0");
    if !jsonrpc_ok_ver {
        return (!is_notification).then(|| {
            jsonrpc_error(
                reply_id,
                INVALID_REQUEST,
                "Invalid Request: 'jsonrpc' must be \"2.0\"",
            )
        });
    }

    let Some(method_name) = obj
        .get("method")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    else {
        return (!is_notification).then(|| {
            jsonrpc_error(
                reply_id,
                INVALID_REQUEST,
                "Invalid Request: missing or invalid 'method'",
            )
        });
    };

    if is_notification {
        // Notifications such as `notifications/initialized` and `notifications/cancelled`
        // emit no response on stdout (and 202 Accepted on HTTP).
        return None;
    }

    let params = obj.get("params");

    match method_name {
        "initialize" => Some(handle_initialize(reply_id, params, session, scope)),
        "ping" => Some(jsonrpc_ok(reply_id, json!({}))),
        "tools/list" => {
            if !session.initialized {
                return Some(jsonrpc_error(
                    reply_id,
                    SERVER_NOT_INITIALIZED,
                    "server not initialized",
                ));
            }
            if let Some(p) = params
                && !p.is_null()
                && !p.is_object()
            {
                return Some(jsonrpc_error(
                    reply_id,
                    INVALID_PARAMS,
                    "Invalid params: expected object",
                ));
            }
            let tools = if scope.delegation.is_some() {
                super::delegation::definitions()
            } else {
                tools::tool_definitions()
            };
            Some(jsonrpc_ok(reply_id, json!({ "tools": tools })))
        }
        "tools/call" => {
            if !session.initialized {
                return Some(jsonrpc_error(
                    reply_id,
                    SERVER_NOT_INITIALIZED,
                    "server not initialized",
                ));
            }
            Some(handle_tools_call(reply_id, params, session, client, scope))
        }
        other => Some(jsonrpc_error(
            reply_id,
            METHOD_NOT_FOUND,
            format!("Method not found: {other}"),
        )),
    }
}

fn handle_initialize(
    id: Value,
    params: Option<&Value>,
    session: &mut McpSessionState,
    scope: &AuthorizedScope,
) -> Value {
    let requested_version = match params {
        None | Some(Value::Null) => None,
        Some(Value::Object(map)) => match map.get("protocolVersion") {
            None => None,
            Some(Value::String(s)) => Some(s.as_str()),
            Some(_) => {
                return jsonrpc_error(
                    id,
                    INVALID_PARAMS,
                    "Invalid params: 'protocolVersion' must be a string",
                );
            }
        },
        Some(_) => {
            return jsonrpc_error(id, INVALID_PARAMS, "Invalid params: expected object");
        }
    };

    let negotiated = match requested_version {
        Some(v) if SUPPORTED_PROTOCOL_VERSIONS.contains(&v) => v,
        _ => SUPPORTED_PROTOCOL_VERSIONS[0],
    };

    session.initialized = true;
    session.protocol_version = negotiated.to_owned();

    jsonrpc_ok(
        id,
        json!({
            "protocolVersion": negotiated,
            "capabilities": {
                "tools": { "listChanged": false }
            },
            "serverInfo": {
                "name": "thurm-mcp",
                "version": env!("CARGO_PKG_VERSION"),
            },
            "instructions": format!(
                "Workspace-scoped Thurm MCP server (scope: {}).",
                scope.describe_json()
            ),
        }),
    )
}

fn handle_tools_call(
    id: Value,
    params: Option<&Value>,
    session: &McpSessionState,
    client: &Client,
    scope: &AuthorizedScope,
) -> Value {
    let Some(map) = params.and_then(Value::as_object) else {
        return jsonrpc_error(
            id,
            INVALID_PARAMS,
            "Invalid params: 'tools/call' requires an object",
        );
    };

    let Some(tool_name) = map
        .get("name")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    else {
        return jsonrpc_error(
            id,
            INVALID_PARAMS,
            "Invalid params: 'name' must be a non-empty string",
        );
    };

    let arguments = match map.get("arguments") {
        None | Some(Value::Null) => Value::Object(Default::default()),
        Some(v @ Value::Object(_)) => v.clone(),
        Some(_) => {
            return jsonrpc_error(
                id,
                INVALID_PARAMS,
                "Invalid params: 'arguments' must be a JSON object",
            );
        }
    };

    let result = match &scope.delegation {
        Some(grant) => session
            .tasks
            .call(client, scope, grant, tool_name, arguments),
        None => tools::call_tool(client, scope, tool_name, arguments),
    };
    match result {
        Ok(val) => {
            let text = match serde_json::to_string(&val) {
                Ok(s) => s,
                Err(e) => {
                    return jsonrpc_error(
                        id,
                        INTERNAL_ERROR,
                        format!("failed to serialize tool result: {e}"),
                    );
                }
            };
            let mut result = json!({
                "content": [{ "type": "text", "text": text }],
                "isError": false,
            });
            if session.protocol_version == "2025-06-18" {
                result["structuredContent"] = val;
            }
            jsonrpc_ok(id, result)
        }
        Err(ToolCallError::InvalidParams(msg)) => {
            jsonrpc_error(id, INVALID_PARAMS, format!("Invalid params: {msg}"))
        }
        Err(err @ ToolCallError::Runtime { .. }) => {
            let text = err.error_payload().to_string();
            jsonrpc_ok(
                id,
                json!({
                    "content": [{ "type": "text", "text": text }],
                    "isError": true,
                }),
            )
        }
    }
}

fn is_valid_jsonrpc_id(v: &Value) -> bool {
    match v {
        Value::Null | Value::String(_) => true,
        Value::Number(n) => n.is_i64() || n.is_u64() || n.as_f64().is_some_and(f64::is_finite),
        _ => false,
    }
}

pub(crate) fn jsonrpc_ok(id: Value, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result,
    })
}

pub(crate) fn jsonrpc_error(id: Value, code: i64, message: impl Into<String>) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message.into(),
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use std::io::Cursor;
    use std::os::unix::net::UnixStream;
    use std::sync::Arc;
    use thurm_proto::layout::Workspace;
    use thurm_proto::{
        Envelope, Layout, LayoutNode, PaneInfo, PaneSize, Request, Response, ServerMessage,
        TabLayout, WindowLayout, codec,
    };

    fn test_client_and_scope() -> (
        Arc<Client>,
        Arc<AuthorizedScope>,
        std::thread::JoinHandle<()>,
    ) {
        let layout = Layout {
            windows: vec![WindowLayout {
                tabs: vec![TabLayout {
                    title: None,
                    root: LayoutNode::local(1),
                    focused: 1,
                    zoomed: None,
                    handoff: None,
                    wall: None,
                    floating: Vec::new(),
                    floating_hidden: false,
                    pinned: false,
                    muted: false,
                    unread: false,
                    floating_browsers: Vec::new(),
                    focused_browser: None,
                    zoomed_browser: None,
                }],
                workspace: 1,
                ..Default::default()
            }],
            workspaces: vec![
                Workspace {
                    id: 1,
                    name: "alpha".into(),
                    ..Default::default()
                },
                Workspace {
                    id: 2,
                    name: "beta".into(),
                    tabs: vec![TabLayout {
                        title: None,
                        root: LayoutNode::local(2),
                        focused: 2,
                        zoomed: None,
                        handoff: None,
                        wall: None,
                        floating: Vec::new(),
                        floating_hidden: false,
                        pinned: false,
                        muted: false,
                        unread: false,
                        floating_browsers: Vec::new(),
                        focused_browser: None,
                        zoomed_browser: None,
                    }],
                    ..Default::default()
                },
            ],
            quick: None,
        };
        let layout_json = serde_json::to_string(&layout).unwrap();
        let panes = vec![
            PaneInfo {
                id: 1,
                title: "p1".into(),
                alive: true,
                size: PaneSize::default(),
                ..Default::default()
            },
            PaneInfo {
                id: 2,
                title: "p2".into(),
                alive: true,
                size: PaneSize::default(),
                ..Default::default()
            },
        ];

        let (client_sock, mut server_sock) = UnixStream::pair().unwrap();
        let handle = std::thread::spawn(move || {
            let mut pending = None;
            let mut recovered = false;
            let mut stalled = false;
            let mut cancelled = false;
            while let Ok(Some(env)) = codec::read_message::<_, Envelope>(&mut server_sock) {
                let result = match env.request {
                    Request::Hello { .. } => Ok(Response::Hello {
                        version: thurm_proto::PROTOCOL_VERSION,
                        daemon_pid: std::process::id(),
                        restored: false,
                        build: thurm_proto::BUILD.into(),
                        capabilities: thurm_proto::CAPABILITIES
                            .iter()
                            .map(|c| (*c).to_owned())
                            .collect(),
                    }),
                    Request::ListPanes => Ok(Response::Panes(panes.clone())),
                    Request::PaneInfo { pane } => panes
                        .iter()
                        .find(|p| p.id == pane)
                        .cloned()
                        .map(Response::PaneInfo)
                        .ok_or_else(|| format!("no pane {pane}")),
                    Request::FocusHistory => Ok(Response::FocusHistory(Vec::new())),
                    Request::GetLayout => Ok(Response::Layout(Some(layout_json.clone()))),
                    Request::ManagedChat { payload }
                        if serde_json::from_str::<Value>(&payload).unwrap()["text"] == "reject" =>
                    {
                        Err("Delegation rejected: delete a thread to make room".into())
                    }
                    Request::ManagedChat { payload }
                        if !stalled && serde_json::from_str::<Value>(&payload).unwrap()["receipt_only"] == true =>
                    {
                        stalled = true;
                        Err("chat unavailable. Retry with the same operation ID.".into())
                    }
                    Request::ManagedChat { payload } => {
                        let v: Value = serde_json::from_str(&payload).unwrap();
                        let child = json!({"parent_id":"parent","task_id":"task","id":"child",
                            "provider":"pi","pane":1,"turn_id":if cancelled {"replacement"} else {"turn"},"status":"running","cwd":"private"});
                        let body = match v["op"].as_str().unwrap() {
                            "list" => {
                                json!({"providers":[{"id":"pi","available":pending.is_none(),"capabilities":["scoped_delegate"]}],
                                "threads":[{"id":"parent","pane":1,"seq":if pending.is_some() {6} else {5}},
                                {"id":"other","pane":2,"seq":6}]})
                            }
                            "delegate" => {
                                let mut v = v;
                                let retry = v.as_object_mut().unwrap().remove("receipt_only");
                                assert_eq!(retry, pending.as_ref().map(|_| json!(true)));
                                assert_eq!(v.as_object().unwrap().len(), 8);
                                assert_eq!(v["thread_id"], "parent");
                                assert_eq!(v["pane"], 1);
                                assert_eq!(v["seq"], 5);
                                assert_eq!(v["provider"], "pi");
                                assert_eq!(v["text"], "review");
                                assert!(v["operation_id"].is_string());
                                assert!(v["issued_at_ms"].is_u64());
                                if let Some(first) = &pending {
                                    assert_eq!(&v, first);
                                    assert!(!recovered);
                                    recovered = true;
                                    json!({"thread":child})
                                } else {
                                    pending = Some(v);
                                    Value::Null
                                }
                            }
                            "tasks" => json!({"tasks":[child]}),
                            "result" => {
                                json!({"thread_id":"child","turn_id":"turn","text":"done","status":"completed","truncated":true})
                            }
                            "cancel" => {
                                assert_eq!(v["task_id"], "task");
                                assert_eq!(v["turn_id"], "turn");
                                assert!(!cancelled);
                                cancelled = true;
                                json!({})
                            }
                            _ => panic!("{v}"),
                        };
                        Ok(Response::ManagedChat {
                            payload: body.to_string(),
                        })
                    }
                    other => Err(format!("unexpected request: {other:?}")),
                };
                if codec::write_message(
                    &mut server_sock,
                    &ServerMessage::Response { id: env.id, result },
                )
                .is_err()
                {
                    break;
                }
            }
        });

        let client =
            Client::from_stream(client_sock, "test-mcp-proto", false, &[], |_| {}, || {}).unwrap();
        let scope = Arc::new(
            AuthorizedScope::resolve_from_parts(
                None,
                None,
                false,
                false,
                Some(1),
                HashSet::new(),
                Some(&layout),
                true,
            )
            .unwrap(),
        );
        (client, scope, handle)
    }

    #[test]
    fn delegation_requires_a_matching_parent_and_owns_only_session_tasks() {
        let (client, mut scope, server) = test_client_and_scope();
        let scope = Arc::get_mut(&mut scope).unwrap();
        let mut session = McpSessionState {
            initialized: true,
            protocol_version: "2025-06-18".into(),
            ..Default::default()
        };
        let call = |scope: &AuthorizedScope, session: &McpSessionState, name: &str, args: Value| {
            let params = json!({"name":name,"arguments":args});
            handle_tools_call(json!(1), Some(&params), session, &client, scope)
        };
        let task = json!({"task_id":"task"});
        let input = json!({"text":"review","request_id":"r"});
        assert_eq!(
            call(scope, &session, "task_delegate", input.clone())["error"]["code"],
            INVALID_PARAMS
        );
        scope.delegation = Some(super::super::delegation::Grant {
            parent: "other".into(),
            provider: "pi".into(),
        });
        assert_eq!(
            call(scope, &session, "task_delegate", input.clone())["result"]["isError"],
            true
        );
        scope.delegation.as_mut().unwrap().parent = "parent".into();
        let tools = handle_jsonrpc_message(
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#,
            &mut session,
            &client,
            scope,
        )
        .unwrap();
        assert_eq!(tools["result"]["tools"].as_array().unwrap().len(), 4);
        assert_eq!(
            call(scope, &session, "pane_send", json!({}))["error"]["code"],
            INVALID_PARAMS
        );
        for extra in [
            "pane",
            "thread_id",
            "isolation",
            "provider",
            "command",
            "preview_id",
        ] {
            let args = json!({"text":"review","request_id":"r",(extra):"override"});
            assert_eq!(
                call(scope, &session, "task_delegate", args)["error"]["code"],
                INVALID_PARAMS
            );
        }
        let schema = &tools["result"]["tools"][0]["inputSchema"];
        assert!(
            schema["properties"]["text"]["description"]
                .as_str()
                .unwrap()
                .contains("32768 UTF-8 bytes")
        );
        for invalid in [
            json!({"text":"review"}),
            json!({"text":"文".repeat(11000),"request_id":"r"}),
        ] {
            assert_eq!(
                call(scope, &session, "task_delegate", invalid)["error"]["code"],
                INVALID_PARAMS
            );
        }
        for i in 0..65 {
            let rejected = call(
                scope,
                &session,
                "task_delegate",
                json!({"text":"reject","request_id":i.to_string()}),
            );
            assert!(rejected.to_string().contains("Delegation rejected: "));
            assert!(!rejected.to_string().contains("Retry with"));
        }
        let lost = call(scope, &session, "task_delegate", input.clone());
        assert_eq!(lost["result"]["isError"], true);
        assert!(!lost.to_string().contains("--retry"));
        let changed = call(
            scope,
            &session,
            "task_delegate",
            json!({"text":"different input","request_id":"r"}),
        );
        assert_eq!(changed["error"]["code"], INVALID_PARAMS);
        let unavailable = call(
            scope,
            &session,
            "task_delegate",
            json!({"text":"review","request_id":"new"}),
        );
        assert_eq!(unavailable["result"]["isError"], true);
        let sibling = McpSessionState::default();
        let http_clone = session.clone();
        let uncertain = call(scope, &http_clone, "task_delegate", input.clone());
        assert!(uncertain.to_string().contains("Retry with the same request_id"));
        let created = call(scope, &http_clone, "task_delegate", input.clone());
        assert_eq!(
            created["result"]["structuredContent"],
            json!({"task_id":"task","status":"running","turn_id":"turn"})
        );
        assert_eq!(created, call(scope, &session, "task_delegate", input));
        let cancel = json!({"task_id":"task","turn_id":"turn"});
        for name in ["task_status", "task_result", "task_cancel"] {
            let args = if name == "task_cancel" {
                cancel.clone()
            } else {
                task.clone()
            };
            assert_eq!(
                call(scope, &sibling, name, args.clone())["result"]["isError"],
                true
            );
            let reply = call(scope, &http_clone, name, args);
            assert_eq!(reply["result"]["isError"], false);
            assert!(!reply.to_string().contains("private"));
            if name == "task_result" {
                assert_eq!(reply["result"]["structuredContent"]["text"], "done");
                assert_eq!(reply["result"]["structuredContent"]["truncated"], true);
            }
        }
        for name in ["task_result", "task_status"] {
            assert_eq!(call(scope, &session, name, task.clone())["result"]["isError"], true);
        }
        for args in [cancel, json!({"task_id":"task","turn_id":"replacement"})] {
            assert_eq!(
                call(scope, &session, "task_cancel", args)["result"]["isError"],
                true
            );
        }
        drop(client);
        server.join().unwrap();
    }

    #[test]
    fn lifecycle_gating_ping_notifications_and_protocol_versions() {
        let (client, scope, server) = test_client_and_scope();
        let mut session = McpSessionState::default();

        // ping works before initialize.
        let ping = handle_jsonrpc_message(
            r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#,
            &mut session,
            &client,
            &scope,
        )
        .unwrap();
        assert_eq!(ping["result"], json!({}));

        // tools/list and tools/call before initialize return -32002.
        let list_early = handle_jsonrpc_message(
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#,
            &mut session,
            &client,
            &scope,
        )
        .unwrap();
        assert_eq!(list_early["error"]["code"], SERVER_NOT_INITIALIZED);

        let call_early = handle_jsonrpc_message(
            r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"panes_list","arguments":{}}}"#,
            &mut session,
            &client,
            &scope,
        )
        .unwrap();
        assert_eq!(call_early["error"]["code"], SERVER_NOT_INITIALIZED);

        // initialize negotiates supported version or falls back to latest supported (2025-06-18).
        let init_old = handle_jsonrpc_message(
            r#"{"jsonrpc":"2.0","id":4,"method":"initialize","params":{"protocolVersion":"1999-01-01"}}"#,
            &mut session,
            &client,
            &scope,
        )
        .unwrap();
        assert_eq!(init_old["result"]["protocolVersion"], "2025-06-18");
        assert_eq!(init_old["result"]["serverInfo"]["name"], "thurm-mcp");

        // Negotiating 2025-03-26 omits structuredContent; re-initializing with 2025-06-18 enables it.
        let init_prev = handle_jsonrpc_message(
            r#"{"jsonrpc":"2.0","id":45,"method":"initialize","params":{"protocolVersion":"2025-03-26"}}"#,
            &mut session,
            &client,
            &scope,
        )
        .unwrap();
        assert_eq!(init_prev["result"]["protocolVersion"], "2025-03-26");

        let init_new = handle_jsonrpc_message(
            r#"{"jsonrpc":"2.0","id":5,"method":"initialize","params":{"protocolVersion":"2025-06-18"}}"#,
            &mut session,
            &client,
            &scope,
        )
        .unwrap();
        assert_eq!(init_new["result"]["protocolVersion"], "2025-06-18");

        // notifications/initialized emits zero response.
        assert!(
            handle_jsonrpc_message(
                r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
                &mut session,
                &client,
                &scope,
            )
            .is_none()
        );

        // tools/list returns all 16 tools.
        let listed = handle_jsonrpc_message(
            r#"{"jsonrpc":"2.0","id":6,"method":"tools/list"}"#,
            &mut session,
            &client,
            &scope,
        )
        .unwrap();
        assert_eq!(listed["result"]["tools"].as_array().unwrap().len(), 16);

        // tools/call success includes content + structuredContent on 2025-06-18.
        let ok_call = handle_jsonrpc_message(
            r#"{"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"panes_list","arguments":{}}}"#,
            &mut session,
            &client,
            &scope,
        )
        .unwrap();
        assert_eq!(ok_call["result"]["isError"], false);
        assert_eq!(
            ok_call["result"]["structuredContent"]["panes"]
                .as_array()
                .unwrap()
                .len(),
            1
        );

        // Schema error -> -32602 JSON-RPC error.
        let bad_schema = handle_jsonrpc_message(
            r#"{"jsonrpc":"2.0","id":8,"method":"tools/call","params":{"name":"panes_list","arguments":{"unknown":1}}}"#,
            &mut session,
            &client,
            &scope,
        )
        .unwrap();
        assert_eq!(bad_schema["error"]["code"], INVALID_PARAMS);

        // Cross-workspace authorization error -> isError: true with FORBIDDEN_WORKSPACE.
        let forbidden = handle_jsonrpc_message(
            r#"{"jsonrpc":"2.0","id":9,"method":"tools/call","params":{"name":"pane_info","arguments":{"pane":2}}}"#,
            &mut session,
            &client,
            &scope,
        )
        .unwrap();
        assert_eq!(forbidden["result"]["isError"], true);
        let err_text = forbidden["result"]["content"][0]["text"].as_str().unwrap();
        let err_json: Value = serde_json::from_str(err_text).unwrap();
        assert_eq!(err_json["error"]["code"], "FORBIDDEN_WORKSPACE");

        // Unknown method -> -32601; bad jsonrpc -> -32600; malformed JSON -> -32700.
        assert_eq!(
            handle_jsonrpc_message(
                r#"{"jsonrpc":"2.0","id":10,"method":"nope"}"#,
                &mut session,
                &client,
                &scope,
            )
            .unwrap()["error"]["code"],
            METHOD_NOT_FOUND
        );
        assert_eq!(
            handle_jsonrpc_message(
                r#"{"jsonrpc":"1.0","id":11,"method":"ping"}"#,
                &mut session,
                &client,
                &scope,
            )
            .unwrap()["error"]["code"],
            INVALID_REQUEST
        );
        assert_eq!(
            handle_jsonrpc_message("{not json", &mut session, &client, &scope).unwrap()["error"]
                ["code"],
            PARSE_ERROR
        );

        drop(client);
        server.join().unwrap();
    }

    #[test]
    fn stdio_loop_enforces_2mib_line_limit_and_recovers() {
        let (client, scope, server) = test_client_and_scope();

        // Build an oversized >2 MiB line followed by a valid ping request.
        let mut input = Vec::new();
        input.extend_from_slice(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"");
        input.extend(std::iter::repeat_n(b'a', MAX_JSONRPC_LINE_BYTES));
        input.extend_from_slice(b"\"}\n");
        input.extend_from_slice(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n");
        input.extend_from_slice(b"\n");
        input.extend_from_slice(b"{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"ping\"}\n");

        let mut reader = Cursor::new(input);
        let mut output = Vec::new();
        serve_stdio_rw(&mut reader, &mut output, &client, &scope).unwrap();

        let text = String::from_utf8(output).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2, "expected 2 JSON-RPC responses: {lines:?}");
        let r0: Value = serde_json::from_str(lines[0]).unwrap();
        assert_eq!(r0["error"]["code"], PARSE_ERROR);
        assert_eq!(r0["id"], Value::Null);
        let r1: Value = serde_json::from_str(lines[1]).unwrap();
        assert_eq!(r1["id"], 2);
        assert_eq!(r1["result"], json!({}));

        drop(client);
        server.join().unwrap();
    }
}
