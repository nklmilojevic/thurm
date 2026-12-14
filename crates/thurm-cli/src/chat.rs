//! Managed chat requests share a single capability check and mutation envelope with MCP.
mod attach;

use std::io::{Read, Write};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::{Engine, engine::general_purpose::STANDARD};
use clap::Subcommand;
use serde_json::{Value, json};
use thurm_client::{Client, ClientError};
use thurm_proto::{PaneId, Request, Response};

#[derive(clap::Args)]
#[command(
    after_help = "Use - for TEXT or ANSWER to read stdin. Use --json for compact JSON.\nPreview a handoff first, then pass its preview_id to commit."
)]
pub struct Args {
    /// Repeat the identical mutation after a transport error using its UUID@MILLIS.
    #[arg(long, global = true, value_name = "UUID@MILLIS")]
    retry: Option<String>,
    #[command(subcommand)]
    command: Command,
}

#[derive(clap::Args)]
struct Options {
    /// Provider-specific reasoning effort.
    #[arg(long)]
    effort: Option<String>,
    /// Request plan mode.
    #[arg(long)]
    plan: bool,
    /// Attach a local PNG, JPEG or WebP file. Up to four images per turn.
    #[arg(long, value_name = "FILE")]
    image: Vec<std::path::PathBuf>,
}

#[derive(Subcommand)]
enum Command {
    /// List threads, providers, capabilities and persistence.
    List,
    /// Start a thread in the pane's working directory.
    Start {
        /// Run Codex without a sandbox or approval prompts on an opted-in host.
        #[arg(long)]
        full_access: bool,
        #[arg(long)]
        pane: Option<PaneId>,
        #[arg(long)]
        provider: String,
        #[arg(long)]
        model: Option<String>,
        #[command(flatten)]
        options: Options,
        text: String,
    },
    /// Open or reuse a terminal pane for an existing conversation.
    Terminal { thread_id: String },
    /// Join a conversation in this terminal. Use /stop, /answer TEXT, /confirm or /quit.
    Attach { thread_id: String },
    /// Read events after a sequence number.
    Page {
        thread_id: String,
        #[arg(long, default_value_t = 0)]
        after: u64,
        #[arg(long, default_value_t=100, value_parser=clap::value_parser!(u64).range(1..=100))]
        limit: u64,
        /// Poll with one subscription until Ctrl-C. Emits a page on each change.
        #[arg(long)]
        follow: bool,
    },
    /// Submit a turn to an existing conversation.
    Submit {
        thread_id: String,
        #[command(flatten)]
        options: Options,
        text: String,
    },
    /// Stop the current turn.
    Interrupt { thread_id: String, turn_id: String },
    /// Send guidance during a turn.
    Steer {
        thread_id: String,
        turn_id: String,
        text: String,
    },
    /// Answer a pending question or approval using IDs from page.
    Respond {
        thread_id: String,
        turn_id: String,
        decision_id: String,
        answer: String,
    },
    /// Remove a managed thread.
    Delete { thread_id: String },
    /// Inspect outgoing content and checkout before committing a handoff.
    Preview {
        thread_id: String,
        #[arg(long,value_parser=["continue","review","fork","delegate"])]
        mode: String,
        #[arg(long)]
        provider: String,
        #[arg(long)]
        model: Option<String>,
        /// Source event cursor from page. For forks, select the branch point.
        #[arg(long)]
        seq: u64,
        /// Shared lets the target edit the current checkout. Worktrees require a local daemon.
        #[arg(long,value_parser=["shared","worktree"])]
        isolation: String,
        text: String,
    },
    /// Accept a reviewed preview and launch the target.
    Commit { preview_id: String },
    /// List delegated tasks and their status for a parent thread.
    #[command(visible_alias = "status")]
    Tasks { thread_id: String },
    /// Cancel a delegated task.
    Cancel { task_id: String, turn_id: String },
    /// Read the status and result of a delegated task.
    Result { task_id: String },
}

fn uuid() -> Result<String, String> {
    let mut b = [0u8; 16];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut b))
        .map_err(|e| e.to_string())?;
    b[6] = b[6] & 15 | 64;
    b[8] = b[8] & 63 | 128;
    let n = u128::from_be_bytes(b);
    Ok(format!(
        "{:08x}-{:04x}-{:04x}-{:04x}-{:012x}",
        n >> 96,
        (n >> 80) as u16,
        (n >> 64) as u16,
        (n >> 48) as u16,
        n & 0xffffffffffff
    ))
}

pub(crate) fn envelope(payload: &mut Value, retry: Option<&str>) -> Result<(), String> {
    if matches!(
        payload["op"].as_str(),
        Some("terminal" | "list" | "page" | "tasks" | "result" | "unsubscribe")
    ) {
        if retry.is_some() {
            return Err("--retry requires a mutation".into());
        }
        return Ok(());
    }
    let (id, time) = if let Some(token) = retry {
        payload["receipt_only"] = json!(true);
        let invalid = "expected --retry UUID@MILLIS";
        let (id, t) = token.split_once('@').ok_or(invalid)?;
        if id.len() != 36
            || !id.bytes().enumerate().all(|(i, b)| {
                if matches!(i, 8 | 13 | 18 | 23) {
                    b == b'-'
                } else {
                    b.is_ascii_hexdigit()
                }
            })
        {
            return Err(invalid.into());
        }
        (id.to_owned(), t.parse::<u64>().map_err(|_| invalid)?)
    } else {
        (
            uuid()?,
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_err(|e| e.to_string())?
                .as_millis() as u64,
        )
    };
    payload["operation_id"] = json!(id);
    payload["issued_at_ms"] = json!(time);
    Ok(())
}

pub(crate) fn request(
    client: &Client,
    mut payload: Value,
    retry: Option<&str>,
) -> Result<Value, String> {
    envelope(&mut payload, retry)?;
    let req = wire_request(client, &payload)?;
    match client.request_timeout(req, Some(Duration::from_secs(30))) {
        Ok(reply) => decode(reply),
        Err(ClientError::Daemon(e)) => Err(crate::escape_resume_display(&e)),
        Err(e) => match payload["operation_id"].as_str() {
            Some(id) => Err(format!(
                "{e}. To retry this exact operation use --retry {id}@{}",
                payload["issued_at_ms"]
            )),
            None => Err(e.to_string()),
        },
    }
}

fn wire_request(client: &Client, payload: &Value) -> Result<Request, String> {
    if !client.has_capability(thurm_proto::CAP_MANAGED_CHAT) {
        return Err("managed chat is unavailable on this daemon (requires managed-chat-v2)".into());
    }
    let wire = payload.to_string();
    if wire.len() > thurm_proto::MANAGED_CHAT_MAX_BYTES {
        return Err("managed chat request exceeds 4 MiB after encoding".into());
    }
    Ok(Request::ManagedChat { payload: wire })
}

fn decode(reply: Response) -> Result<Value, String> {
    let Response::ManagedChat { payload } = reply else {
        return Err("unexpected managed chat reply".into());
    };
    serde_json::from_str::<Value>(&payload)
        .ok()
        .filter(Value::is_object)
        .ok_or_else(|| "invalid managed chat reply".into())
}

pub(crate) enum SendError {
    Rejected(String),
    Uncertain(String),
}

pub(crate) fn send_prepared(client: &Client, payload: &Value) -> Result<Value, SendError> {
    let req = wire_request(client, payload).map_err(SendError::Uncertain)?;
    match client.request_timeout(req, Some(Duration::from_secs(30))) {
        Ok(reply) => decode(reply).map_err(SendError::Uncertain),
        Err(ClientError::Daemon(e)) if e.starts_with("Delegation rejected: ") => {
            Err(SendError::Rejected(crate::escape_resume_display(&e)))
        }
        Err(e) => Err(SendError::Uncertain(crate::escape_resume_display(
            &e.to_string(),
        ))),
    }
}

fn input(text: String) -> Result<String, String> {
    let mut s = text;
    if s == "-" {
        s.clear();
        std::io::stdin()
            .take(32_769)
            .read_to_string(&mut s)
            .map_err(|e| e.to_string())?;
    }
    if s.len() > 32_768 || s.trim().is_empty() {
        return Err("expected nonempty text up to 32 KiB".into());
    }
    Ok(s)
}

impl Options {
    fn apply(self, payload: &mut Value) -> Result<(), String> {
        if let Some(e) = self.effort {
            payload["options"]["effort"] = json!(e)
        }
        if self.plan {
            payload["options"]["plan"] = json!(true)
        }
        let mut remaining = 4 * 1024 * 1024;
        let mut images = vec![];
        if self.image.len() > 4 {
            return Err("at most four images per turn".into());
        }
        for path in self.image {
            let mut data = vec![];
            std::fs::File::open(&path)
                .and_then(|f| f.take(remaining + 1).read_to_end(&mut data))
                .map_err(|e| format!("{}: {e}", path.display()))?;
            remaining = remaining
                .checked_sub(data.len() as u64)
                .ok_or("images exceed 4 MiB")?;
            let kind = if data.starts_with(b"\x89PNG\r\n\x1a\n") {
                "png"
            } else if data.starts_with(b"\xff\xd8\xff") {
                "jpeg"
            } else if data.starts_with(b"RIFF") && data.get(8..12) == Some(b"WEBP") {
                "webp"
            } else {
                return Err("expected a PNG, JPEG or WebP image".into());
            };
            images.push(format!(
                "data:image/{kind};base64,{}",
                STANDARD.encode(data)
            ));
        }
        if !images.is_empty() {
            payload["options"]["images"] = json!(images)
        }
        Ok(())
    }
}

impl Command {
    fn payload(self) -> Result<Value, String> {
        let mut v = match self {
            Self::Terminal { thread_id } => json!({"op":"terminal","thread_id":thread_id}),
            Self::Attach { .. } => return Err("attach requires an interactive session".into()),
            Self::List => json!({"op":"list"}),
            Self::Start {
                full_access,
                pane,
                provider,
                model,
                options,
                text,
            } => {
                let mut v = json!({"op":"start","pane":crate::current_pane(pane)?,"provider":provider,"model":model,"text":input(text)?});
                if full_access {
                    if provider != "codex" {
                        return Err("--full-access requires --provider codex".into());
                    }
                    v["codex_full_access"] = json!(true);
                }
                options.apply(&mut v)?;
                v
            }
            Self::Submit {
                thread_id,
                text,
                options,
            } => {
                let mut v = json!({"op":"submit","thread_id":thread_id,"text":input(text)?});
                options.apply(&mut v)?;
                v
            }
            Self::Page {
                thread_id,
                after,
                limit,
                ..
            } => json!({"op":"page","thread_id":thread_id,"after":after,"limit":limit}),
            Self::Steer {
                turn_id,
                thread_id,
                text,
            } => {
                json!({"op":"steer","turn_id":turn_id,"thread_id":thread_id,"text":input(text)?})
            }
            Self::Interrupt { turn_id, thread_id } => {
                json!({"op":"interrupt","turn_id":turn_id,"thread_id":thread_id})
            }
            Self::Respond {
                thread_id,
                turn_id,
                decision_id,
                answer,
            } => {
                json!({"op":"respond","thread_id":thread_id,"turn_id":turn_id,"decision_id":decision_id,"answer":input(answer)?})
            }
            Self::Delete { thread_id } => json!({"op":"delete","thread_id":thread_id}),
            Self::Preview {
                thread_id,
                mode,
                seq,
                provider,
                model,
                isolation,
                text,
            } => {
                json!({"op":"preview","thread_id":thread_id,"mode":mode,"seq":seq,"provider":provider,"model":model,"isolation":isolation,"text":input(text)?})
            }
            Self::Commit { preview_id } => json!({"op":"commit","preview_id":preview_id}),
            Self::Tasks { thread_id } => json!({"op":"tasks","thread_id":thread_id}),
            Self::Result { task_id } => json!({"op":"result","task_id":task_id}),
            Self::Cancel { turn_id, task_id } => {
                json!({"op":"cancel","turn_id":turn_id,"task_id":task_id})
            }
        };
        v.as_object_mut().unwrap().retain(|_, v| !v.is_null());
        Ok(v)
    }
}

fn print_reply(reply: &Value, compact: bool) -> std::io::Result<()> {
    let text = if compact {
        reply.to_string()
    } else {
        format!("{reply:#}")
    };
    let mut out = std::io::stdout().lock();
    writeln!(out, "{}", crate::escape_resume_json(&text))?;
    out.flush()
}

pub fn run(client: &Client, args: Args, compact: bool) -> crate::R {
    if let Command::Attach { thread_id } = args.command {
        if compact || args.retry.is_some() {
            return Err("chat attach does not support --json or --retry".into());
        }
        return attach::run(client, &thread_id);
    }
    let follow = matches!(args.command, Command::Page { follow: true, .. });
    let mut payload = args.command.payload()?;
    // Receipt-only retries cannot launch a new turn after host revocation.
    if args.retry.is_none() && payload["codex_full_access"] == true {
        let catalog = request(client, json!({"op":"list"}), None)?;
        if !catalog["features"].as_array().is_some_and(|features| {
            features
                .iter()
                .any(|feature| feature == "codex_full_access")
        }) {
            return Err("Codex Full Access is unavailable on this host".into());
        }
    }
    if !follow {
        print_reply(&request(client, payload, args.retry.as_deref())?, compact)?;
        return Ok(std::process::ExitCode::SUCCESS);
    }
    let id = uuid()?;
    payload["subscription_id"] = json!(id);
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    envelope(&mut payload, args.retry.as_deref())?;
    signal_hook::flag::register_conditional_shutdown(libc::SIGINT, 130, stop.clone())?;
    signal_hook::flag::register(libc::SIGINT, stop.clone())?;
    let mut previous = Value::Null;
    while !stop.load(std::sync::atomic::Ordering::Relaxed) {
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        client.send_with_reply(wire_request(client, &payload)?, move |reply| {
            let _ = tx.try_send(reply);
        })?;
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        let reply = loop {
            match rx.recv_timeout(Duration::from_millis(50)) {
                Ok(result) => {
                    break Some(decode(
                        result.map_err(|e| crate::escape_resume_display(&e))?,
                    )?);
                }
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    return Err("daemon disconnected".into());
                }
                Err(_) if stop.load(std::sync::atomic::Ordering::Relaxed) => break None,
                Err(_) if std::time::Instant::now() >= deadline => {
                    return Err("page timed out".into());
                }
                Err(_) => {}
            }
        };
        let Some(reply) = reply else { break };
        let events = reply["events"].as_array().ok_or("missing events")?;
        if previous != reply["thread"] || !events.is_empty() || reply["reset"] == true {
            print_reply(&reply, compact)?;
            previous = reply["thread"].clone();
        }
        if reply["reset"] == true {
            payload["after"] = json!(0)
        }
        if let Some(event) = events.last() {
            let next = event["seq"].as_u64().ok_or("missing event sequence")?;
            if next <= payload["after"].as_u64().unwrap() {
                return Err("event cursor did not advance".into());
            }
            payload["after"] = json!(next);
        }
        if reply["more"] != true || events.is_empty() {
            for _ in 0..10 {
                if stop.load(std::sync::atomic::Ordering::Relaxed) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    }
    // Disconnect also releases the view if the daemon has stopped answering.
    let unsubscribe = wire_request(client, &json!({"op":"unsubscribe","subscription_id":id}))?;
    let _ = client.request_timeout(unsubscribe, Some(Duration::from_millis(150)));
    Ok(std::process::ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    fn parse(args: &[&str]) -> Result<Value, String> {
        let cli =
            crate::Cli::try_parse_from(["thurm", "chat"].into_iter().chain(args.iter().copied()))
                .map_err(|e| e.to_string())?;
        let crate::Cmd::Chat(chat) = cli.cmd else {
            unreachable!()
        };
        let mut body = chat.command.payload()?;
        envelope(&mut body, chat.retry.as_deref())?;
        Ok(body)
    }

    #[test]
    fn full_access_is_explicit_and_codex_only() {
        let start = |provider| {
            parse(&[
                "start",
                "--pane",
                "4",
                "--provider",
                provider,
                "--full-access",
                "test",
            ])
        };
        assert_eq!(start("codex").unwrap()["codex_full_access"], true);
        assert!(start("pi").is_err());
        let standard = parse(&["start", "--pane", "4", "--provider", "codex", "test"]).unwrap();
        assert!(standard.get("codex_full_access").is_none());
        assert!(parse(&["submit", "t", "--full-access", "test"]).is_err());
    }

    #[test]
    fn mutation_ids_and_scoped_requests() {
        for args in [
            &["start", "--pane", "4", "--provider", "codex", "test"][..],
            &["submit", "t", "test"],
            &["interrupt", "t", "turn"],
            &["steer", "t", "turn", "test"],
            &["respond", "t", "turn", "decision", "approve"],
            &["delete", "t"],
            &[
                "preview",
                "t",
                "--mode",
                "fork",
                "--seq",
                "3",
                "--isolation",
                "worktree",
                "--provider",
                "codex",
                "test",
            ],
            &["commit", "p"],
            &["cancel", "task", "turn"],
        ] {
            let body = parse(args).unwrap();
            assert_eq!(body["op"], args[0]);
            if matches!(args[0], "interrupt" | "steer" | "cancel") {
                assert_eq!(body["turn_id"], "turn");
                assert!(parse(&args[..args.len() - 1]).is_err());
            }
            assert!(body["issued_at_ms"].is_u64());
            let id = body["operation_id"].as_str().unwrap();
            assert_eq!(id.len(), 36);
            assert_eq!(&id[14..15], "4");
            assert_ne!(body["operation_id"], parse(args).unwrap()["operation_id"]);
            assert!(!body.as_object().unwrap().values().any(Value::is_null));
        }
        assert_eq!(
            parse(&["terminal", "t"]).unwrap(),
            json!({"op":"terminal","thread_id":"t"})
        );
        assert!(parse(&["terminal", "t", "--retry", "invalid"]).is_err());
        assert_eq!(parse(&["list"]).unwrap(), json!({"op":"list"}));
        assert_eq!(
            parse(&["page", "t", "--after", "8"]).unwrap(),
            json!({"op":"page","after":8,"limit":100,"thread_id":"t"})
        );
        assert_eq!(
            parse(&["tasks", "t"]).unwrap(),
            json!({"op":"tasks","thread_id":"t"})
        );
        assert_eq!(
            parse(&["result", "x"]).unwrap(),
            json!({"op":"result","task_id":"x"})
        );
        assert!(parse(&["page", "t", "--limit", "101"]).is_err());
        assert!(parse(&["submit", "t", "test", "--retry", "invalid"]).is_err());
        assert!(parse(&["list", "--retry", "invalid"]).is_err());
        let retry = parse(&[
            "submit",
            "t",
            "test",
            "--retry",
            "00000000-0000-4000-8000-000000000000@1",
        ])
        .unwrap();
        assert_eq!(retry["receipt_only"], true);
    }
}
