//! Pluggable AI model backend (`[ai]` in the config).
//!
//! Supports:
//! - `apple`: Apple Intelligence's on-device model through the `thurm-intelligence` helper
//!   next to `thurmd` (JSON lines on stdio).
//! - `ollama`: Local or remote Ollama `/api/chat` HTTP API.
//! - `mlx`: Local or remote MLX-LM OpenAI-compatible `/v1/chat/completions` HTTP API.
//! - `openai_compatible`: Generic OpenAI-compatible `/v1/chat/completions` HTTP API.

use std::io::{BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, RecvTimeoutError};
use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};
use thurm_config::{AiConfig, AiProvider, REDACTED_SENTINEL, validate_ai_endpoint};
use thurm_term::redact::{REDACTED, redact_secrets};
use zeroize::Zeroizing;

/// Longest wait for one answer from the `thurm-intelligence` helper (the first one loads the
/// model).
const ANSWER_TIMEOUT: Duration = Duration::from_secs(30);
/// How long an unavailable `thurm-intelligence` helper is left alone before being tried again.
const RETRY_UNAVAILABLE: Duration = Duration::from_secs(300);
/// Most text sent with a prompt. The model's context is 4096 tokens, instructions and
/// answer included.
const MAX_CONTEXT_CHARS: usize = 6000;
/// Hard ceiling on HTTP AI response bodies (1 MiB).
pub const MAX_AI_RESPONSE_BYTES: usize = 1024 * 1024;
const DEFAULT_OLLAMA_ENDPOINT: &str = "http://127.0.0.1:11434";
const DEFAULT_MLX_ENDPOINT: &str = "http://127.0.0.1:8080";

/// One request to the model.
#[derive(Serialize, Debug, Clone, PartialEq)]
pub struct Ask {
    pub instructions: &'static str,
    pub prompt: String,
    /// Constrain the answer to one of these.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub choices: Option<&'static [&'static str]>,
    pub max_tokens: u32,
}

#[derive(Serialize)]
struct Envelope<'a> {
    id: u64,
    #[serde(flatten)]
    ask: &'a Ask,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Reply {
    ready: Option<bool>,
    id: Option<u64>,
    text: Option<String>,
    error: Option<String>,
}

struct Helper {
    child: Child,
    stdin: ChildStdin,
    lines: Receiver<String>,
}

impl Drop for Helper {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[derive(Default)]
struct Inner {
    helper: Option<Helper>,
    next_id: u64,
}

#[derive(Default)]
struct HttpState {
    cfg: AiConfig,
    agent_timeout_secs: u32,
    agent: Option<ureq::Agent>,
}

pub struct Model {
    path: Option<PathBuf>,
    /// Held for a whole Apple helper exchange.
    inner: Mutex<Inner>,
    /// Kept apart so that checking it never waits for an answer (`Apple` helper only).
    unavailable: Mutex<Option<(Instant, String)>>,
    /// Lock-isolated HTTP backend config & cached `ureq::Agent`. Always cloned and dropped
    /// before any HTTP I/O so `configure()`, `stop()`, and concurrent `ask()` calls never block.
    http: RwLock<HttpState>,
}

fn build_http_agent(timeout_secs: u32) -> ureq::Agent {
    let timeout = Duration::from_secs(u64::from(timeout_secs.clamp(1, 120)));
    ureq::Agent::config_builder()
        .timeout_global(Some(timeout))
        .max_redirects(0)
        .http_status_as_error(false)
        .tls_config(
            ureq::tls::TlsConfig::builder()
                .provider(ureq::tls::TlsProvider::Rustls)
                .unversioned_rustls_crypto_provider(Arc::new(
                    rustls::crypto::aws_lc_rs::default_provider(),
                ))
                .build(),
        )
        .build()
        .into()
}

impl Model {
    /// The helper next to this executable (`THURM_INTELLIGENCE` overrides it).
    pub fn new() -> Self {
        let path = std::env::var_os("THURM_INTELLIGENCE")
            .map(PathBuf::from)
            .or_else(|| {
                let exe = std::env::current_exe().ok()?;
                crate::bundle::helper_path(&exe, "thurm-intelligence")
            });
        Self::with_helper(path)
    }

    pub fn with_helper(path: Option<PathBuf>) -> Self {
        Self {
            path,
            inner: Mutex::new(Inner::default()),
            unavailable: Mutex::new(None),
            http: RwLock::new(HttpState::default()),
        }
    }

    /// Updates `[ai]` backend configuration without blocking on in-flight HTTP requests.
    pub fn configure(&self, cfg: AiConfig) {
        let mut http = self.http.write();
        let timeout_secs = cfg.timeout_secs.clamp(1, 120);
        if cfg.provider != AiProvider::Apple
            && (http.agent.is_none() || http.agent_timeout_secs != timeout_secs)
        {
            http.agent = Some(build_http_agent(timeout_secs));
            http.agent_timeout_secs = timeout_secs;
        }
        http.cfg = cfg;
    }

    /// Stops the Apple helper (`[ai]` turned off or switched away); the next request starts it again.
    pub fn stop(&self) {
        *self.unavailable.lock() = None;
        self.inner.lock().helper = None;
    }

    /// Whether requests currently fail fast because the Apple on-device helper is unavailable.
    ///
    /// HTTP backends (`ollama`, `mlx`, `openai_compatible`) never latch a 300s unavailable cache
    /// so transient connection/timeout failures recover immediately on the next request.
    pub fn unavailable(&self) -> Option<String> {
        if self.http.read().cfg.provider != AiProvider::Apple {
            return None;
        }
        self.unavailable
            .lock()
            .as_ref()
            .filter(|(at, _)| at.elapsed() < RETRY_UNAVAILABLE)
            .map(|(_, why)| why.clone())
    }

    /// Runs `ask` and returns the model's answer.
    pub fn ask(&self, ask: &Ask) -> Result<String, String> {
        let (cfg, cached_agent) = {
            let http = self.http.read();
            (http.cfg.clone(), http.agent.clone())
        };

        match cfg.provider {
            AiProvider::Apple => {
                let sanitized_ask = sanitize_ask(ask, None, None);
                self.ask_apple(&sanitized_ask)
            }
            AiProvider::Ollama | AiProvider::Mlx | AiProvider::OpenaiCompatible => {
                let env_secret = resolve_env_secret(&cfg.api_key_env)?;
                let cfg_secret = cfg
                    .api_key
                    .as_ref()
                    .map(|s| Zeroizing::new(s.expose().to_owned()))
                    .filter(|s| !s.is_empty());
                let sanitized_ask = sanitize_ask(
                    ask,
                    cfg_secret.as_deref().map(String::as_str),
                    env_secret.as_deref().map(String::as_str),
                );
                let api_key = env_secret
                    .filter(|s| !s.trim().is_empty())
                    .or_else(|| cfg_secret.filter(|s| !s.trim().is_empty()));
                if let Some(ref k) = api_key {
                    validate_resolved_api_key(k)?;
                }
                let agent = cached_agent
                    .unwrap_or_else(|| build_http_agent(cfg.timeout_secs.clamp(1, 120)));
                Self::ask_http(
                    &cfg,
                    &agent,
                    api_key.as_deref().map(String::as_str),
                    &sanitized_ask,
                )
            }
        }
    }

    fn ask_apple(&self, ask: &Ask) -> Result<String, String> {
        if let Some(why) = self
            .unavailable
            .lock()
            .as_ref()
            .filter(|(at, _)| at.elapsed() < RETRY_UNAVAILABLE)
            .map(|(_, why)| why.clone())
        {
            return Err(why);
        }
        let mut inner = self.inner.lock();
        if inner.helper.is_none() {
            match self.start() {
                Ok(h) => inner.helper = Some(h),
                Err(why) => {
                    log::warn!("on-device model unavailable: {why}");
                    *self.unavailable.lock() = Some((Instant::now(), why.clone()));
                    return Err(why);
                }
            }
        }
        inner.next_id += 1;
        let id = inner.next_id;
        let result = Self::exchange(inner.helper.as_mut().expect("started"), id, ask);
        if result.as_ref().is_err_and(|e| e.fatal) {
            // Gone or hung: start over with the next request.
            inner.helper = None;
        }
        result.map_err(|e| e.message)
    }

    fn ask_http(
        cfg: &AiConfig,
        agent: &ureq::Agent,
        api_key: Option<&str>,
        ask: &Ask,
    ) -> Result<String, String> {
        let model = cfg.model.trim();
        if model.is_empty() {
            return Err("ai.model is required for HTTP AI providers".into());
        }
        if model
            .chars()
            .any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))
        {
            return Err("ai.model must not contain control characters".into());
        }

        let raw_endpoint = cfg.endpoint.trim();
        let base_endpoint = if raw_endpoint.is_empty() {
            match cfg.provider {
                AiProvider::Ollama => DEFAULT_OLLAMA_ENDPOINT,
                AiProvider::Mlx => DEFAULT_MLX_ENDPOINT,
                AiProvider::OpenaiCompatible => {
                    return Err("ai.endpoint is required for openai_compatible provider".into());
                }
                AiProvider::Apple => unreachable!(),
            }
        } else {
            raw_endpoint
        };

        let info = validate_ai_endpoint(base_endpoint)?;
        if !info.is_loopback && !cfg.allow_remote_send {
            return Err(
                "refusing to send terminal context to non-loopback AI endpoint; \
                 set `allow_remote_send = true` under [ai] to allow"
                    .into(),
            );
        }

        let base_trimmed = info.url.trim_end_matches('/');
        let url = match cfg.provider {
            AiProvider::Ollama => {
                if base_trimmed.ends_with("/api/chat") {
                    base_trimmed.to_owned()
                } else {
                    format!("{base_trimmed}/api/chat")
                }
            }
            AiProvider::Mlx | AiProvider::OpenaiCompatible => {
                if base_trimmed.ends_with("/v1/chat/completions") {
                    base_trimmed.to_owned()
                } else if base_trimmed.ends_with("/v1") {
                    format!("{base_trimmed}/chat/completions")
                } else {
                    format!("{base_trimmed}/v1/chat/completions")
                }
            }
            AiProvider::Apple => unreachable!(),
        };

        let system_prompt = match ask.choices {
            Some(choices) => format!(
                "{} Respond with exactly one of: {}",
                ask.instructions,
                choices.join(", ")
            ),
            None => ask.instructions.to_owned(),
        };

        let payload = match cfg.provider {
            AiProvider::Ollama => serde_json::json!({
                "model": model,
                "messages": [
                    { "role": "system", "content": system_prompt },
                    { "role": "user", "content": ask.prompt },
                ],
                "stream": false,
                "options": {
                    "temperature": 0.2,
                    "num_predict": ask.max_tokens,
                }
            }),
            AiProvider::Mlx | AiProvider::OpenaiCompatible => serde_json::json!({
                "model": model,
                "messages": [
                    { "role": "system", "content": system_prompt },
                    { "role": "user", "content": ask.prompt },
                ],
                "temperature": 0.2,
                "max_tokens": ask.max_tokens,
                "stream": false,
            }),
            AiProvider::Apple => unreachable!(),
        };
        let body_str =
            serde_json::to_string(&payload).map_err(|e| format!("failed to encode AI request: {e}"))?;

        let mut req = agent
            .post(&url)
            .header("Content-Type", "application/json");
        if let Some(key) = api_key {
            req = req.header("Authorization", &format!("Bearer {key}"));
        }

        let response = req
            .send(&body_str)
            .map_err(|e| sanitize_transport_error(&e, api_key))?;

        let status = response.status().as_u16();
        if (300..=399).contains(&status) {
            return Err(format!(
                "AI provider returned redirect HTTP {status} (redirects are disabled)"
            ));
        }
        if status == 401 || status == 403 {
            return Err(format!("AI provider rejected authentication (HTTP {status})"));
        }
        if !(200..=299).contains(&status) {
            return Err(format!("AI provider returned HTTP {status}"));
        }

        let mut raw_body = Vec::new();
        response
            .into_body()
            .into_reader()
            .take((MAX_AI_RESPONSE_BYTES as u64) + 1)
            .read_to_end(&mut raw_body)
            .map_err(|e| sanitize_io_error(&e, api_key))?;

        if raw_body.len() > MAX_AI_RESPONSE_BYTES {
            return Err(format!(
                "AI response exceeded {MAX_AI_RESPONSE_BYTES} byte limit"
            ));
        }

        let json: serde_json::Value =
            serde_json::from_slice(&raw_body).map_err(|_| "AI provider returned invalid JSON".to_owned())?;

        let reply_text = match cfg.provider {
            AiProvider::Ollama => json
                .get("message")
                .and_then(|m| m.get("content"))
                .and_then(|c| c.as_str()),
            AiProvider::Mlx | AiProvider::OpenaiCompatible => json
                .get("choices")
                .and_then(|c| c.as_array())
                .and_then(|arr| arr.first())
                .and_then(|first| first.get("message"))
                .and_then(|m| m.get("content"))
                .and_then(|c| c.as_str()),
            AiProvider::Apple => unreachable!(),
        }
        .ok_or_else(|| "AI provider returned no completion text".to_owned())?;

        match ask.choices {
            Some(choices) => normalize_choice(reply_text, choices),
            None => Ok(reply_text.to_owned()),
        }
    }

    fn start(&self) -> Result<Helper, String> {
        let path = self
            .path
            .as_ref()
            .filter(|p| p.is_file())
            .ok_or("thurm-intelligence is not installed next to thurmd")?;
        let mut child = crate::pty::spawn_locked(
            Command::new(path)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null()),
        )
        .map_err(|e| format!("cannot start {}: {e}", path.display()))?;
        let stdin = child.stdin.take().ok_or("no stdin")?;
        let stdout = child.stdout.take().ok_or("no stdout")?;
        let (tx, lines) = crossbeam_channel::unbounded();
        std::thread::Builder::new()
            .name("ai-helper".into())
            .spawn(move || {
                for line in BufReader::new(stdout).lines() {
                    let Ok(line) = line else { break };
                    if tx.send(line).is_err() {
                        break;
                    }
                }
            })
            .map_err(|e| e.to_string())?;
        let helper = Helper {
            child,
            stdin,
            lines,
        };
        let first = helper
            .lines
            .recv_timeout(ANSWER_TIMEOUT)
            .map_err(|_| "thurm-intelligence did not start".to_owned())?;
        let reply: Reply = serde_json::from_str(&first).unwrap_or_default();
        match reply.ready {
            Some(true) => {
                log::info!("on-device model ready");
                Ok(helper)
            }
            _ => Err(reply
                .error
                .unwrap_or_else(|| "the on-device model is unavailable".into())),
        }
    }

    fn exchange(helper: &mut Helper, id: u64, ask: &Ask) -> Result<String, ExchangeError> {
        let mut line = serde_json::to_string(&Envelope { id, ask }).map_err(ExchangeError::soft)?;
        line.push('\n');
        helper
            .stdin
            .write_all(line.as_bytes())
            .and_then(|()| helper.stdin.flush())
            .map_err(ExchangeError::fatal)?;
        let deadline = Instant::now() + ANSWER_TIMEOUT;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let line = helper.lines.recv_timeout(left).map_err(|e| match e {
                RecvTimeoutError::Timeout => ExchangeError::fatal("the model took too long"),
                RecvTimeoutError::Disconnected => ExchangeError::fatal("thurm-intelligence exited"),
            })?;
            let reply: Reply = serde_json::from_str(&line).unwrap_or_default();
            // A late answer to a request that timed out earlier.
            if reply.id != Some(id) {
                continue;
            }
            return match (reply.text, reply.error) {
                (Some(text), _) => Ok(text),
                (None, e) => Err(ExchangeError::soft(e.unwrap_or_else(|| "no answer".into()))),
            };
        }
    }
}

fn resolve_env_secret(env_name: &str) -> Result<Option<Zeroizing<String>>, String> {
    if env_name.is_empty() {
        return Ok(None);
    }
    if env_name.len() > 128 {
        return Err("ai.api_key_env exceeds 128 characters".into());
    }
    let bytes = env_name.as_bytes();
    if !(bytes[0].is_ascii_alphabetic() || bytes[0] == b'_')
        || !bytes[1..]
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || *b == b'_')
    {
        return Err("ai.api_key_env must match ^[A-Za-z_][A-Za-z0-9_]*$".into());
    }
    Ok(std::env::var(env_name)
        .ok()
        .map(Zeroizing::new)
        .filter(|v| !v.is_empty()))
}

fn validate_resolved_api_key(key: &str) -> Result<(), String> {
    if key.trim() == REDACTED_SENTINEL {
        return Err("AI API key cannot be [REDACTED]".into());
    }
    if key
        .chars()
        .any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))
    {
        return Err("AI API key must not contain control characters".into());
    }
    Ok(())
}

fn sanitize_ask(ask: &Ask, cfg_secret: Option<&str>, env_secret: Option<&str>) -> Ask {
    let mut prompt = redact_secrets(&ask.prompt);
    for secret in [cfg_secret, env_secret].into_iter().flatten() {
        if !secret.is_empty() && prompt.contains(secret) {
            prompt = prompt.replace(secret, REDACTED);
        }
    }
    if prompt.len() > MAX_CONTEXT_CHARS {
        prompt = clip(&prompt, MAX_CONTEXT_CHARS).to_owned();
    }
    Ask {
        instructions: ask.instructions,
        prompt,
        choices: ask.choices,
        max_tokens: ask.max_tokens,
    }
}

fn normalize_choice(reply: &str, choices: &[&'static str]) -> Result<String, String> {
    let mut s = reply.trim();
    loop {
        let trimmed = s
            .trim_matches(|c: char| matches!(c, '"' | '\'' | '`' | '“' | '”' | '‘' | '’'))
            .trim()
            .trim_end_matches(['.', '!', '?'])
            .trim();
        if trimmed == s {
            break;
        }
        s = trimmed;
    }
    for &choice in choices {
        if s.eq_ignore_ascii_case(choice) {
            return Ok(choice.to_owned());
        }
    }
    Err("AI response did not match allowed choices".into())
}

fn redact_err_text(raw: &str, api_key: Option<&str>) -> String {
    let mut msg = redact_secrets(raw);
    if let Some(k) = api_key
        && !k.is_empty()
        && msg.contains(k)
    {
        msg = msg.replace(k, REDACTED);
    }
    msg
}

fn sanitize_transport_error(err: &ureq::Error, api_key: Option<&str>) -> String {
    match err {
        ureq::Error::Timeout(_) => "AI request timed out".to_owned(),
        ureq::Error::TooManyRedirects | ureq::Error::RedirectFailed => {
            "AI provider attempted a redirect (redirects are disabled)".to_owned()
        }
        other => format!(
            "AI request failed: {}",
            redact_err_text(&other.to_string(), api_key)
        ),
    }
}

fn sanitize_io_error(err: &std::io::Error, api_key: Option<&str>) -> String {
    if err.kind() == std::io::ErrorKind::TimedOut {
        return "AI request timed out".to_owned();
    }
    format!(
        "failed to read AI response: {}",
        redact_err_text(&err.to_string(), api_key)
    )
}

struct ExchangeError {
    message: String,
    fatal: bool,
}

impl ExchangeError {
    fn fatal(e: impl ToString) -> Self {
        Self {
            message: e.to_string(),
            fatal: true,
        }
    }

    fn soft(e: impl ToString) -> Self {
        Self {
            message: e.to_string(),
            fatal: false,
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Prompts
// ---------------------------------------------------------------------------------------------

/// The status fallback's answers (plain yes/no: the model is much better at those than at
/// descriptive labels).
pub const WAITING: &str = "yes";
pub const IDLE: &str = "no";
const STATUS_CHOICES: &[&str] = &[WAITING, IDLE];

/// A short tab title for an agent session.
pub fn title(agent: &str, prompt: Option<&str>, screen: &str) -> Ask {
    let mut text = String::new();
    if let Some(p) = prompt {
        text.push_str(&format!("The user's request:\n{}\n\n", clip(p, 1500)));
    }
    text.push_str(&format!(
        "The terminal running {agent}:\n{}\n\nTitle:",
        clip(screen, MAX_CONTEXT_CHARS - text.len().min(1500))
    ));
    Ask {
        instructions: "You name terminal tabs. Given what a user asked a coding agent, reply \
            with a title of 2 to 5 words for the task, like \"Fix flaky login test\" or \
            \"Add CSV export\". Reply with the title only: no quotes, no punctuation at the \
            end. If no task is visible, reply NONE.",
        prompt: text,
        choices: None,
        max_tokens: 20,
    }
}

/// Is a quiet agent waiting for the user to answer something?
pub fn status(agent: &str, screen: &str) -> Ask {
    let screen = crate::agents::current_activity(agent, screen);
    Ask {
        instructions: "You classify terminal screens. Answer yes if the bottom of the screen \
            has a CURRENT, UNANSWERED question or asks the user to approve, confirm, or choose between \
            options (for example 'Allow?', '(y/n)', 'Which do you prefer?', or a numbered list \
            to pick from). Earlier requests followed by command output or a completion message \
            are already resolved: answer no. A completed command can contain a question in its \
            text; that is not a pending request. Answer no for results, a banner, an input \
            placeholder, or an empty input line. If no pending request is clear, answer no.",
        prompt: format!(
            "The screen of {agent}:\n{}\n\nDoes the bottom of this screen ask the user a \
             question, or to approve, confirm, or choose?",
            clip(screen, MAX_CONTEXT_CHARS)
        ),
        choices: Some(STATUS_CHOICES),
        max_tokens: 10,
    }
}

/// What the agent asks the user for, in one line.
pub fn attention(agent: &str, hint: Option<&str>, screen: &str) -> Ask {
    let screen = crate::agents::current_activity(agent, screen);
    let hint = hint
        .map(|h| format!("The agent's own notification: {h}\n"))
        .unwrap_or_default();
    Ask {
        instructions: "You write macOS notifications for a developer. A coding agent in a \
            terminal may be waiting for the user. Look only at the bottom of the screen: if it \
            shows a pending question, approval prompt or list of options, say in one short \
            sentence (at most 15 words) what the agent needs, naming the exact command, file \
            or choice shown there, e.g. \"Approve `rm -rf build`?\" or \"Asks \
            which database to use: Postgres or SQLite\". Earlier output and commands that \
            already ran don't count. If the bottom of the screen asks nothing, reply NONE. \
            Reply with the sentence or NONE only.",
        prompt: format!(
            "{hint}The screen of {agent}:\n{}\n\nNotification:",
            clip(screen, MAX_CONTEXT_CHARS)
        ),
        choices: None,
        max_tokens: 40,
    }
}

/// What a finished agent turn did, in one line.
pub fn summary(agent: &str, screen: &str) -> Ask {
    Ask {
        instructions: "You write macOS notifications for a developer. A coding agent in a \
            terminal just finished a turn. In one short sentence (at most 15 words), say what \
            it did or concluded, using the screen's facts (files, tests, errors), e.g. \
            \"Refactored auth middleware; 3 tests still fail\". Reply with the sentence only.",
        prompt: format!(
            "The screen of {agent}:\n{}\n\nNotification:",
            clip(screen, MAX_CONTEXT_CHARS)
        ),
        choices: None,
        max_tokens: 40,
    }
}

/// What happened in the last command.
pub fn explain(output: &str, exit: Option<i32>) -> Ask {
    let status = match exit {
        Some(0) => "It exited successfully.".to_owned(),
        Some(c) => format!("It failed with exit status {c}."),
        None => String::new(),
    };
    Ask {
        instructions: "You help a developer read terminal output. Explain what happened in \
            the command below in 2 to 4 short sentences: for a failure, the error that \
            matters and its most likely cause, quoting the relevant line. Only use what the \
            output shows; say so when it does not show the cause. Plain text, no markdown \
            headings.",
        prompt: format!(
            "The command, then its output. {status}\n\n{}",
            clip(output, MAX_CONTEXT_CHARS)
        ),
        choices: None,
        max_tokens: 200,
    }
}

/// The end of `text`, at most `max` bytes (the newest output matters most).
fn clip(text: &str, max: usize) -> &str {
    if text.len() <= max {
        return text;
    }
    let mut start = text.len() - max;
    while !text.is_char_boundary(start) {
        start += 1;
    }
    // Start on a whole line.
    match text[start..].find('\n') {
        Some(nl) if nl + 1 < text.len() - start => &text[start + nl + 1..],
        _ => &text[start..],
    }
}

/// A usable tab title from the model's answer, or `None`.
pub fn clean_title(answer: &str) -> Option<String> {
    let line = clean_line(answer, 60)?;
    let line = line
        .strip_prefix("Title:")
        .map(str::trim)
        .unwrap_or(&line)
        .trim_end_matches(['.', '!'])
        .to_owned();
    let words = line.split_whitespace().count();
    if words == 0 || words > 7 || line.eq_ignore_ascii_case("none") {
        return None;
    }
    Some(line)
}

/// A notification line from the model's answer; `None` when it saw nothing to say (NONE).
pub fn clean_detail(answer: &str) -> Option<String> {
    clean_line(answer, 140).filter(|l| !l.trim_end_matches('.').eq_ignore_ascii_case("none"))
}

/// The first line of the model's answer without wrapping quotes, cut to `max` characters.
pub fn clean_line(answer: &str, max: usize) -> Option<String> {
    let line = answer.lines().map(str::trim).find(|l| !l.is_empty())?;
    let line = line
        .trim_matches(|c| matches!(c, '"' | '“' | '”' | '\''))
        .trim();
    if line.is_empty() {
        return None;
    }
    if line.chars().count() <= max {
        return Some(line.to_owned());
    }
    let cut: String = line.chars().take(max - 1).collect();
    Some(format!("{}…", cut.trim_end()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use thurm_config::RedactedSecret;

    #[test]
    fn titles_cleaned() {
        assert_eq!(
            clean_title("\"Fix flaky login test.\"\n").as_deref(),
            Some("Fix flaky login test")
        );
        assert_eq!(
            clean_title("Title: Add CSV export").as_deref(),
            Some("Add CSV export")
        );
        assert_eq!(clean_title("NONE"), None);
        assert_eq!(clean_title("  \n"), None);
        assert_eq!(
            clean_title("This is far too long to be a tab title for anything"),
            None
        );
    }

    #[test]
    fn nothing_to_say() {
        assert_eq!(clean_detail("NONE"), None);
        assert_eq!(clean_detail("None."), None);
        assert_eq!(
            clean_detail("Asks which file to edit").as_deref(),
            Some("Asks which file to edit")
        );
    }

    #[test]
    fn lines_cleaned_and_cut() {
        assert_eq!(
            clean_line("\n  “Hello”  \nmore", 20).as_deref(),
            Some("Hello")
        );
        assert_eq!(clean_line("abcdefghij", 5).as_deref(), Some("abcd…"));
    }

    #[test]
    fn clip_keeps_the_end_on_a_line() {
        assert_eq!(clip("short", 10), "short");
        assert_eq!(clip("line one\nline two\nline three", 14), "line three");
        // Multi-byte text is cut on a character boundary.
        assert_eq!(clip("ééééé", 3), "é");
    }

    #[test]
    fn status_and_attention_exclude_completed_codex_requests() {
        let screen = include_str!("../tests/fixtures/codex-completed-approval.txt");
        for ask in [status("Codex", screen), attention("Codex", None, screen)] {
            assert!(ask.prompt.contains("Pushed to main"));
            assert!(!ask.prompt.contains("Would you like to run"));
            assert!(!ask.prompt.contains("git commit"));
        }
        // Summaries still need the command results.
        assert!(summary("Codex", screen).prompt.contains("git commit"));
    }

    #[test]
    fn prompts_fit_the_context() {
        let screen = "x".repeat(20_000);
        for ask in [
            title("Codex", Some(&"p".repeat(5000)), &screen),
            status("Codex", &screen),
            attention("Codex", Some("hint"), &screen),
            summary("Codex", &screen),
            explain(&screen, Some(1)),
        ] {
            assert!(
                ask.prompt.len() < MAX_CONTEXT_CHARS + 400,
                "{}",
                ask.prompt.len()
            );
        }
        assert_eq!(status("Codex", "").choices, Some(STATUS_CHOICES));
    }

    /// Against the real model: `THURM_INTELLIGENCE=…/thurm-intelligence cargo test -p
    /// thurm-daemon real_model -- --ignored --nocapture` on a Mac with Apple Intelligence.
    #[test]
    #[ignore]
    fn real_model() {
        let model = Model::new();
        let ask = |a: Ask| {
            let t = model.ask(&a).unwrap();
            println!("{:?} -> {t:?}", &a.instructions[..30]);
            t
        };
        let permission = "• I'll remove the stale build output.\n\n  $ rm -rf build/\n\nAllow \
            Codex to run this command?\n  › 1. Yes, just this once\n    2. Yes, always\n    \
            3. No, tell Codex what to do differently";
        let empty = "╭──────────────────────────╮\n│ >_ OpenAI Codex (v0.50)  │\n│ model: gpt-5 \
            │\n╰──────────────────────────╯\n\n  To get started, describe a task\n\n› \n\n  \
            ⏎ send   ⌃J newline   ⌃T transcript   ⌃C quit";
        let turn = "› the login test is flaky, fix it\n\n• Ran cargo test -p auth login\n  └ test \
            login::retries ... FAILED (timeout)\n• Edited src/auth/login.rs (+12 -4)\n  Made \
            the retry wait on the mock clock instead of sleeping.\n• Ran cargo test -p auth\n  \
            └ test result: ok. 24 passed; 0 failed\n\n  The flaky test now passes \
            reliably.\n\n› ";
        assert_eq!(ask(status("Codex", permission)), WAITING);
        assert_eq!(ask(status("Codex", empty)), IDLE);
        assert_eq!(ask(status("Codex", turn)), IDLE);
        let completed = include_str!("../tests/fixtures/codex-completed-approval.txt");
        assert_eq!(ask(status("Codex", completed)), IDLE);
        assert!(clean_detail(&ask(attention("Codex", None, completed))).is_none());
        let question = "• Read the configuration.\n• Which database should I use?\n  1. Postgres\n  2. SQLite\n› ";
        assert_eq!(ask(status("Codex", question)), WAITING);
        assert!(clean_title(&ask(title("Codex", None, turn))).is_some());
        assert!(
            clean_title(&ask(title(
                "Codex",
                Some("add a CSV export to the reports page"),
                empty
            )))
            .is_some()
        );
        assert!(clean_line(&ask(attention("Codex", None, permission)), 140).is_some());
        assert!(clean_line(&ask(summary("Codex", turn)), 140).is_some());
        let output = "$ cargo build\n   Compiling app v0.1.0\nerror[E0425]: cannot find value \
            `cfg` in this scope\n  --> src/main.rs:12:5\n   |\n12 |     cfg.load();\n   |     \
            ^^^ not found in this scope\nerror: could not compile `app` due to 1 previous error";
        assert!(!ask(explain(output, Some(101))).is_empty());
    }

    #[cfg(unix)]
    fn fake_helper(name: &str, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = std::env::temp_dir().join(format!("thurm-ai-{name}-{}", std::process::id()));
        // While the file is open for writing, a process another test starts would inherit it,
        // and running the helper would then fail with "Text file busy".
        let _spawning = crate::pty::SPAWN_LOCK.lock();
        std::fs::write(&path, format!("#!/bin/sh\n{body}")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    #[cfg(unix)]
    #[test]
    fn talks_to_the_helper() {
        let path = fake_helper(
            "ok",
            r#"echo '{"ready":true}'
while read -r line; do
  id=$(printf '%s' "$line" | sed -E 's/.*"id":([0-9]+).*/\1/')
  case "$line" in
    *choices*) echo "{\"id\":$id,\"text\":\"no\"}" ;;
    *fail*) echo "{\"id\":$id,\"error\":\"guardrail\"}" ;;
    *) echo "{\"id\":$id,\"text\":\"Fix login bug\"}" ;;
  esac
done
"#,
        );
        let model = Model::with_helper(Some(path.clone()));
        assert_eq!(
            model.ask(&title("Codex", None, "fix the login")).unwrap(),
            "Fix login bug"
        );
        assert_eq!(model.ask(&status("Codex", "> ")).unwrap(), IDLE);
        assert_eq!(
            model.ask(&summary("Codex", "fail")).unwrap_err(),
            "guardrail"
        );
        // A soft error keeps the helper: the next request still works.
        assert_eq!(model.ask(&status("Codex", "> ")).unwrap(), IDLE);
        let _ = std::fs::remove_file(path);
    }

    #[cfg(unix)]
    #[test]
    fn unavailable_model_fails_fast() {
        let path = fake_helper(
            "off",
            r#"echo '{"ready":false,"error":"Apple Intelligence is turned off"}'"#,
        );
        let model = Model::with_helper(Some(path.clone()));
        let ask = status("Codex", "> ");
        assert_eq!(
            model.ask(&ask).unwrap_err(),
            "Apple Intelligence is turned off"
        );
        assert_eq!(
            model.unavailable().as_deref(),
            Some("Apple Intelligence is turned off")
        );
        assert!(model.ask(&ask).is_err());
        model.stop();
        assert_eq!(model.unavailable(), None);
        let _ = std::fs::remove_file(path);

        let missing = Model::with_helper(Some("/nonexistent/thurm-intelligence".into()));
        assert!(missing.ask(&ask).is_err());
    }

    struct CapturedRequest {
        request_line: String,
        headers: String,
        body: String,
    }

    fn spawn_http_once(
        status_line: &str,
        extra_headers: &str,
        body_bytes: Vec<u8>,
    ) -> (String, std::thread::JoinHandle<CapturedRequest>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let status_line = status_line.to_owned();
        let extra_headers = extra_headers.to_owned();
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut raw = Vec::new();
            let mut buf = [0u8; 4096];
            let header_end;
            loop {
                let n = stream.read(&mut buf).unwrap();
                assert!(n > 0);
                raw.extend_from_slice(&buf[..n]);
                if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                    header_end = pos + 4;
                    break;
                }
            }
            let head_str = String::from_utf8_lossy(&raw[..header_end]).into_owned();
            let content_len = head_str
                .lines()
                .find_map(|l| {
                    let (k, v) = l.split_once(':')?;
                    k.trim()
                        .eq_ignore_ascii_case("content-length")
                        .then(|| v.trim().parse::<usize>().ok())
                        .flatten()
                })
                .unwrap_or(0);
            while raw.len() < header_end + content_len {
                let n = stream.read(&mut buf).unwrap();
                if n == 0 {
                    break;
                }
                raw.extend_from_slice(&buf[..n]);
            }
            let body =
                String::from_utf8_lossy(&raw[header_end..header_end + content_len]).into_owned();
            let request_line = head_str.lines().next().unwrap_or("").to_owned();

            let resp = format!(
                "{status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n{extra_headers}\r\n",
                body_bytes.len()
            );
            stream.write_all(resp.as_bytes()).unwrap();
            stream.write_all(&body_bytes).unwrap();
            stream.flush().unwrap();

            CapturedRequest {
                request_line,
                headers: head_str,
                body,
            }
        });
        (format!("http://{addr}"), handle)
    }

    #[test]
    fn ollama_endpoint_payload_choices_and_secret_redaction() {
        let (base_url, handle) = spawn_http_once(
            "HTTP/1.1 200 OK",
            "",
            br#"{"message":{"role":"assistant","content":"\"Yes.\""}}"#.to_vec(),
        );
        let model = Model::with_helper(None);
        model.configure(AiConfig {
            enabled: true,
            provider: AiProvider::Ollama,
            endpoint: base_url,
            model: "qwen2.5:7b".into(),
            api_key: Some(RedactedSecret::new("custom-literal-key-xyz".into())),
            timeout_secs: 10,
            ..Default::default()
        });

        let mut ask = status("Codex", "Bearer sk_live_abc1234567890 and custom-literal-key-xyz");
        ask.prompt.push_str("\ngh_token=ghp_1234567890abcdefghijklmnop");
        let answer = model.ask(&ask).unwrap();
        assert_eq!(answer, WAITING);
        assert_eq!(model.unavailable(), None);

        let cap = handle.join().unwrap();
        assert!(cap.request_line.starts_with("POST /api/chat HTTP/"), "{}", cap.request_line);
        assert!(
            cap.headers
                .to_ascii_lowercase()
                .contains("authorization: bearer custom-literal-key-xyz"),
            "{}",
            cap.headers
        );
        let sent: serde_json::Value = serde_json::from_str(&cap.body).unwrap();
        assert_eq!(sent["model"], "qwen2.5:7b");
        assert_eq!(sent["stream"], false);
        assert_eq!(sent["options"]["num_predict"], ask.max_tokens);
        let sys = sent["messages"][0]["content"].as_str().unwrap();
        assert!(sys.contains("Respond with exactly one of: yes, no"), "{sys}");
        let user = sent["messages"][1]["content"].as_str().unwrap();
        assert!(!user.contains("sk_live_abc1234567890"), "{user}");
        assert!(!user.contains("custom-literal-key-xyz"), "{user}");
        assert!(!user.contains("ghp_1234567890abcdefghijklmnop"), "{user}");
        assert!(user.contains("[REDACTED]"), "{user}");
    }

    #[test]
    fn mlx_and_openai_compatible_path_joining_and_choices_validation() {
        for (suffix, expected_path) in [
            ("", "/v1/chat/completions"),
            ("/v1", "/v1/chat/completions"),
            ("/v1/chat/completions", "/v1/chat/completions"),
        ] {
            let (base_url, handle) = spawn_http_once(
                "HTTP/1.1 200 OK",
                "",
                br#"{"choices":[{"message":{"content":"No!"}}]}"#.to_vec(),
            );
            let model = Model::with_helper(None);
            model.configure(AiConfig {
                enabled: true,
                provider: AiProvider::Mlx,
                endpoint: format!("{base_url}{suffix}"),
                model: "mlx-community/Qwen".into(),
                ..Default::default()
            });
            let ans = model.ask(&status("Codex", "> ")).unwrap();
            assert_eq!(ans, IDLE);
            let cap = handle.join().unwrap();
            assert!(
                cap.request_line
                    .starts_with(&format!("POST {expected_path} HTTP/")),
                "suffix={suffix} line={}",
                cap.request_line
            );
        }

        // Unrecognized choice returns Err.
        let (base_url, handle) = spawn_http_once(
            "HTTP/1.1 200 OK",
            "",
            br#"{"choices":[{"message":{"content":"maybe"}}]}"#.to_vec(),
        );
        let model = Model::with_helper(None);
        model.configure(AiConfig {
            enabled: true,
            provider: AiProvider::OpenaiCompatible,
            endpoint: base_url,
            model: "gpt-4o-mini".into(),
            ..Default::default()
        });
        let err = model.ask(&status("Codex", "> ")).unwrap_err();
        assert!(err.contains("allowed choices"), "{err}");
        let _ = handle.join().unwrap();
    }

    #[test]
    fn remote_send_guardrail_redirects_oversize_and_error_redaction() {
        let model = Model::with_helper(None);
        model.configure(AiConfig {
            enabled: true,
            provider: AiProvider::OpenaiCompatible,
            endpoint: "https://api.example.com/v1".into(),
            model: "gpt-4o-mini".into(),
            allow_remote_send: false,
            ..Default::default()
        });
        let err = model.ask(&explain("ls", Some(0))).unwrap_err();
        assert!(err.contains("allow_remote_send"), "{err}");

        // Redirects are rejected (max_redirects(0)) and Authorization is never echoed in errors.
        let (base_url, handle) = spawn_http_once(
            "HTTP/1.1 302 Found",
            "Location: https://evil.example.com/steal\r\n",
            b"{}".to_vec(),
        );
        model.configure(AiConfig {
            enabled: true,
            provider: AiProvider::OpenaiCompatible,
            endpoint: base_url,
            model: "gpt-4o-mini".into(),
            api_key: Some(RedactedSecret::new("super-secret-bearer-token-999".into())),
            ..Default::default()
        });
        let err = model.ask(&explain("ls", Some(0))).unwrap_err();
        assert!(err.contains("redirect"), "{err}");
        assert!(!err.contains("super-secret-bearer-token-999"), "{err}");
        let _ = handle.join().unwrap();

        // Oversized (> 1 MiB) response is rejected.
        let oversized = vec![b'a'; MAX_AI_RESPONSE_BYTES + 128];
        let (base_url, handle) = spawn_http_once("HTTP/1.1 200 OK", "", oversized);
        model.configure(AiConfig {
            enabled: true,
            provider: AiProvider::Ollama,
            endpoint: base_url,
            model: "llama3".into(),
            ..Default::default()
        });
        let err = model.ask(&explain("ls", Some(0))).unwrap_err();
        assert!(err.contains("limit"), "{err}");
        let _ = handle.join().unwrap();
        // Transient HTTP error does NOT latch 300s unavailable().
        assert_eq!(model.unavailable(), None);
    }

    #[test]
    fn http_timeout_does_not_block_configure_or_concurrent_ask() {
        // Stalled server holds connection open without writing headers.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (accepted_tx, accepted_rx) = crossbeam_channel::bounded(1);
        let (release_tx, release_rx) = crossbeam_channel::bounded(1);
        let stalled_server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let _ = accepted_tx.send(());
            let _ = release_rx.recv_timeout(Duration::from_secs(5));
            drop(stream);
        });

        let model = Arc::new(Model::with_helper(None));
        model.configure(AiConfig {
            enabled: true,
            provider: AiProvider::Ollama,
            endpoint: format!("http://{addr}"),
            model: "llama3".into(),
            timeout_secs: 2,
            ..Default::default()
        });

        let m2 = Arc::clone(&model);
        let slow_call = std::thread::spawn(move || m2.ask(&explain("sleep 10", Some(0))));
        accepted_rx.recv_timeout(Duration::from_secs(2)).unwrap();

        // While `slow_call` is blocked on HTTP I/O, `configure()` and another `ask()` against a
        // fast server must complete immediately without blocking on `slow_call`.
        let (fast_url, fast_handle) = spawn_http_once(
            "HTTP/1.1 200 OK",
            "",
            br#"{"choices":[{"message":{"content":"Fast reply."}}]}"#.to_vec(),
        );
        let t0 = Instant::now();
        model.configure(AiConfig {
            enabled: true,
            provider: AiProvider::Mlx,
            endpoint: fast_url,
            model: "fast-model".into(),
            timeout_secs: 5,
            ..Default::default()
        });
        let fast_res = model.ask(&explain("echo ok", Some(0))).unwrap();
        assert_eq!(fast_res, "Fast reply.");
        assert!(
            t0.elapsed() < Duration::from_millis(800),
            "configure/ask blocked on stalled HTTP call: {:?}",
            t0.elapsed()
        );
        let _ = fast_handle.join().unwrap();

        // Slow call finishes with timeout (no 300s unavailable latch).
        let slow_err = slow_call.join().unwrap().unwrap_err();
        assert!(
            slow_err.contains("timed out") || slow_err.contains("AI request failed"),
            "{slow_err}"
        );
        assert_eq!(model.unavailable(), None);
        let _ = release_tx.send(());
        let _ = stalled_server.join();
    }

    #[cfg(unix)]
    #[test]
    fn apple_provider_ignores_invalid_api_key_env() {
        let path = fake_helper(
            "apple-ignore-env",
            r#"echo '{"ready":true}'
while read -r line; do
  id=$(printf '%s' "$line" | sed -E 's/.*"id":([0-9]+).*/\1/')
  case "$line" in
    *sk-proj-*) echo "{\"id\":$id,\"error\":\"unredacted secret leaked\"}" ;;
    *stale-word*) echo "{\"id\":$id,\"text\":\"Apple ok.\"}" ;;
    *) echo "{\"id\":$id,\"error\":\"stale key redacted or missing prompt\"}" ;;
  esac
done
"#,
        );
        let model = Model::with_helper(Some(path.clone()));
        model.configure(AiConfig {
            enabled: true,
            provider: AiProvider::Apple,
            api_key_env: "INVALID=ENV_NAME".into(),
            api_key: Some(RedactedSecret::new("stale-word".into())),
            ..Default::default()
        });
        let reply = model
            .ask(&explain(
                "echo stale-word sk-proj-1234567890abcdef1234",
                Some(0),
            ))
            .unwrap();
        assert_eq!(reply, "Apple ok.");

        model.configure(AiConfig {
            enabled: true,
            provider: AiProvider::Apple,
            api_key_env: "A".repeat(129),
            api_key: Some(RedactedSecret::new("[REDACTED]".into())),
            ..Default::default()
        });
        let reply2 = model.ask(&explain("echo stale-word", Some(0))).unwrap();
        assert_eq!(reply2, "Apple ok.");
        let _ = std::fs::remove_file(path);
    }
}
