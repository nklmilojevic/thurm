//! Host-only, one process group per managed turn. Only host configuration
//! selects executables. Prompts and provider credentials never enter argv.
use serde_json::{Value, json};
use std::os::unix::fs::PermissionsExt;
use std::{
    env,
    path::{Path, PathBuf},
    process::Command,
    sync::mpsc::Receiver,
};
mod acp;
mod agy;
mod codex;
mod pi;
mod sdk;
#[cfg(test)]
mod tests;
mod transport;
use transport::{Message, Process};

pub(super) const MAX_EVENT: usize = 16 * 1024;

type Emit<'a> = &'a mut dyn FnMut(Value);
type Outcome = Result<(), String>;

#[derive(Default)]
pub(super) struct Steering(std::collections::VecDeque<Value>);

impl Steering {
    fn queue(&mut self, control: Value) -> Outcome {
        if self.0.len() >= 64 || field(&control, "text")?.len() > 32 * 1024 {
            return Err("too much pending steering".into());
        }
        self.0.push_back(control);
        Ok(())
    }
}

fn executable(path: &Path) -> bool {
    path.is_absolute()
        && path
            .metadata()
            .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

fn program(name: &str) -> Result<PathBuf, String> {
    thurm_config::host_tool_dirs()
        .into_iter()
        .map(|dir| dir.join(name))
        .find(|file| executable(file))
        .ok_or_else(|| format!("missing host executable {name}"))
}

fn command(id: &str) -> Result<Command, String> {
    let cmd = match id {
        "codex" => {
            let mut cmd = Command::new(program("codex")?);
            cmd.args([
                "app-server",
                "--stdio",
                "--disable",
                "hooks",
                "--disable",
                "plugins",
                "--disable",
                "shell_snapshot",
                "--disable",
                "multi_agent",
                "-c",
                "web_search=\"disabled\"",
                "-c",
                "mcp_servers={}",
                "-c",
                "notify=[]",
                "-c",
                "allow_login_shell=false",
                "-c",
                "shell_environment_policy.inherit=\"none\"",
            ]);
            cmd
        }
        "pi" => {
            let mut cmd = Command::new(program("pi")?);
            pi::restrict_tools(&mut cmd);
            cmd
        }
        "agy" => {
            let mut cmd = Command::new(program("agy")?);
            cmd.args([
                "acp",
                "--sandbox",
                "--include-default-customizations=false",
                "--disable-telemetry",
            ]);
            cmd
        }
        "acp" => {
            let args: Vec<String> =
                serde_json::from_str(&env::var("THURM_ACP_COMMAND").unwrap_or_default())
                    .map_err(|_| "configure THURM_ACP_COMMAND")?;
            let path = args
                .first()
                .filter(|p| executable(Path::new(p)))
                .ok_or("invalid ACP executable")?;
            let mut cmd = Command::new(path);
            cmd.args(&args[1..]);
            cmd
        }
        "claude" | "opencode" => sdk::command(id)?,
        _ => return Err("unknown managed provider".into()),
    };
    prepare(cmd)
}

fn prepare(mut cmd: Command) -> Result<Command, String> {
    // Avoid relative PATH entries even for interpreters used by host shims.
    let path = env::join_paths(thurm_config::host_tool_dirs()).map_err(|_| "invalid host PATH")?;
    cmd.current_dir("/")
        .env("PATH", path)
        .env("PWD", "/")
        .env_remove("NODE_OPTIONS")
        .env_remove("NODE_PATH")
        .env_remove("BASH_ENV")
        .env_remove("ENV");
    Ok(cmd)
}

const PROVIDERS: &[(&str, &str, &[&str])] = &[
    (
        "codex",
        "Codex",
        &["steer", "questions", "plan", "effort", "images", "usage"],
    ),
    (
        "claude",
        "Claude",
        &["effort", "usage", "tools", "approval"],
    ),
    ("acp", "ACP", &["approval", "tools"]),
    // Codex still exposes model tools without a shell or execution environment.
    // Only Pi disables all tools, including extensions and MCP.
    ("pi", "Pi", &["steer", "effort", "usage", "scoped_delegate"]),
    ("opencode", "OpenCode", &["usage"]),
    // Clients select the first available provider for an empty draft.
    ("agy", "Antigravity", &["approval", "tools"]),
];

struct StoragePolicy {
    persistent: bool,
    provider_history: bool,
    acp_ephemeral: bool,
}

impl StoragePolicy {
    fn host(persistent: bool) -> Self {
        Self {
            persistent,
            provider_history: env::var("THURM_MANAGED_PROVIDER_HISTORY").as_deref() == Ok("1"),
            acp_ephemeral: env::var("THURM_MANAGED_ACP_EPHEMERAL").as_deref() == Ok("1"),
        }
    }

    fn native(&self, id: &str) -> bool {
        match id {
            "codex" | "pi" => self.persistent && self.provider_history,
            "acp" => self.persistent || self.acp_ephemeral,
            _ => self.persistent,
        }
    }

    fn catalog(&self, mut providers: Vec<Value>) -> Vec<Value> {
        for provider in &mut providers {
            let id = provider["id"].as_str().unwrap_or_default();
            if !self.native(id) {
                if matches!(id, "acp" | "agy") {
                    provider["available"] = json!(false);
                }
                if let Some(caps) = provider["capabilities"].as_array_mut() {
                    caps.retain(|c| c != "resume_session");
                }
            }
        }
        providers
    }

    fn apply(&self, id: &str, input: &mut Value) -> Outcome {
        if !self.native(id) {
            if id == "agy" {
                return Err("Antigravity requires persistent chat history".into());
            }
            if id == "acp" {
                return Err("memory-only ACP requires THURM_MANAGED_ACP_EPHEMERAL=1".into());
            }
            if !input["native_id"].is_null() {
                return Err("native session storage is disabled".into());
            }
        }
        // Adapters only see permission to use their own native history.
        input["persistent"] = json!(self.persistent && self.native(id));
        Ok(())
    }
}

pub(super) fn for_storage(providers: Vec<Value>, persistent: bool) -> Vec<Value> {
    StoragePolicy::host(persistent).catalog(providers)
}

pub(crate) fn providers() -> Vec<Value> {
    catalog(codex::Access::standard(codex::write_enabled()))
}

pub(super) fn providers_with_full_access() -> Vec<Value> {
    catalog(codex::Access::Full)
}

pub(super) fn write_enabled() -> bool {
    codex::write_enabled()
}

fn catalog(access: codex::Access) -> Vec<Value> {
    PROVIDERS
        .iter()
        .map(|(id, name, features)| {
            let mut capabilities = vec!["interrupt_turn", "handoff", "resume_session"];
            capabilities.extend_from_slice(features);
            if *id == "codex" && access != codex::Access::ReadOnly {
                if access == codex::Access::WorkspaceWrite {
                    capabilities.push("approval");
                }
                capabilities.extend(["tools", "commands", "diffs"]);
            }
            json!({
                "id":id, "name":name, "models":[], "capabilities":capabilities,
                "available":command(id).is_ok() && (*id != "codex" || access != codex::Access::WorkspaceWrite || codex::managed_home().is_ok())
            })
        })
        .collect()
}

fn field<'a>(v: &'a Value, key: &str) -> Result<&'a str, String> {
    v[key]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("missing provider field {key}"))
}

// Count UTF-8 and JSON escapes exactly as serde_json does. Stop scanning
// at the first character that would overflow the serialized event.
fn prefix(text: &str, budget: usize) -> &str {
    let mut remaining = budget;
    for (i, ch) in text.char_indices() {
        let bytes = match ch {
            '"' | '\\' | '\n' | '\r' | '\t' | '\x08' | '\x0c' => 2,
            '\0'..='\x1f' => 6,
            _ => ch.len_utf8(),
        };
        if remaining < bytes {
            return &text[..i];
        }
        remaining -= bytes;
    }
    text
}

fn event(emit: Emit<'_>, kind: &str, text: &str) {
    output(emit, kind, text, None);
}

fn item_id<'a>(v: &'a Value, key: &str) -> Result<&'a str, String> {
    let id = field(v, key)?;
    if id.len() > 256 || id.chars().any(char::is_control) {
        return Err("invalid provider item ID".into());
    }
    Ok(id)
}

fn output(emit: Emit<'_>, mut kind: &str, mut text: &str, item: Option<&str>) {
    while !text.is_empty() {
        let mut frame = json!({"kind":kind,"text":""});
        if let Some(id) = item {
            frame["data"] = json!({"item_id":id});
        }
        let wrapper = frame.to_string().len();
        let chunk = prefix(text, MAX_EVENT - wrapper);
        frame["text"] = json!(chunk);
        emit(frame);
        text = &text[chunk.len()..];
        if !matches!(kind, "assistant" | "delta") {
            if !text.is_empty() {
                emit(json!({"kind":"notice","text":"Provider output truncated"}))
            }
            break;
        }
        kind = "delta";
    }
}

fn model(v: &Value) -> Option<&str> {
    v["model"]
        .as_str()
        .filter(|s| !s.is_empty() && *s != "default")
}

fn valid_model(id: &str, m: &str) -> bool {
    !m.is_empty()
        && m.len() <= 256
        && if id == "acp" {
            !m.chars().any(char::is_control)
        } else {
            m.split('/').all(identifier)
        }
}

pub(super) fn identifier(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 256
        && s.as_bytes()[0].is_ascii_alphanumeric()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

// Resolve host paths before changing directory. In particular, a daemon
// launched by a package manager can inherit a project-local node_modules/.bin.
fn restrict_paths(cmd: &mut Command, cwd: &Path, roots: &[PathBuf]) -> Outcome {
    let external = |path: &Path| {
        path.canonicalize().is_ok_and(|p| {
            roots
                .iter()
                .map(PathBuf::as_path)
                .chain([cwd])
                .all(|root| !p.starts_with(root) && !path.starts_with(root))
        })
    };
    if !external(Path::new(cmd.get_program()))
        || cmd.get_envs().any(|(key, value)| {
            (key == "THURM_SDK_MODULE" || key == "THURM_SDK_CLI")
                && !value.is_some_and(|v| external(Path::new(v)))
        })
    {
        return Err("managed programs must be installed outside the project".into());
    }
    let path = env::join_paths(
        thurm_config::host_tool_dirs()
            .into_iter()
            .filter(|p| external(p)),
    )
    .map_err(|_| "invalid host PATH")?;
    cmd.env("PATH", path)
        .env("GIT_CONFIG_COUNT", "2")
        .env("GIT_CONFIG_KEY_0", "core.hooksPath")
        .env("GIT_CONFIG_VALUE_0", "/dev/null")
        .env("GIT_CONFIG_KEY_1", "core.fsmonitor")
        .env("GIT_CONFIG_VALUE_1", "false")
        .env("OPENCODE_DISABLE_PROJECT_CONFIG", "1")
        .env("OPENCODE_DISABLE_AUTOUPDATE", "1")
        .env("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1");
    Ok(())
}

fn native_directory(cmd: &mut Command, id: &str, cwd: &Path) {
    // App Server and SDKs select the directory in their native session API.
    // Start those runtimes outside the project to avoid implicit config loading.
    if matches!(id, "acp" | "agy" | "pi") {
        cmd.current_dir(cwd).env("PWD", cwd);
    }
}

pub(super) fn discover(input: &Value, roots: &[PathBuf]) -> Result<(Value, Value), String> {
    let id = field(input, "provider")?;
    let cwd = Path::new(field(input, "cwd")?);
    let mut cmd = match id {
        "codex" | "pi" => command(id)?,
        "agy" => prepare(Command::new(program("agy")?))?,
        _ => return Err("provider discovery unavailable".into()),
    };
    // A nested pane must not make a project-local executable look external.
    restrict_paths(&mut cmd, cwd, roots)?;
    if id == "agy" {
        return agy::discover(&mut cmd);
    }
    let write = codex::write_enabled();
    if id == "codex" {
        codex::configure(&mut cmd, cwd, write.then(codex::managed_home).transpose()?)?;
    } else {
        cmd.arg("--no-session");
    }
    let (_tx, controls) = std::sync::mpsc::channel();
    let mut p = Process::start(&mut cmd, controls)?;
    p.limit_discovery();
    if id == "codex" {
        return codex::discover(&mut p, input, write);
    }
    p.send(json!({"type":"get_available_models","id":"models"}))?;
    while let Message::Provider(v) = p.next()? {
        if v["type"] == "session_start" {
            continue;
        }
        if v["type"] == "response" && v["id"] == "models" && v["success"] == true {
            return Ok((v, Value::Null));
        }
        break;
    }
    Err("Pi model discovery unavailable".into())
}

#[cfg(test)]
pub(crate) fn run(
    input: Value,
    controls: Receiver<Value>,
    emit: impl FnMut(Value) + Send,
) -> Outcome {
    run_in_roots(input, controls, emit, &[])
}

pub(crate) fn run_in_roots(
    mut input: Value,
    controls: Receiver<Value>,
    mut emit: impl FnMut(Value) + Send,
    roots: &[PathBuf],
) -> Outcome {
    let &(id, _, features) = PROVIDERS
        .iter()
        .find(|p| input["provider"] == p.0)
        .ok_or("unsupported provider")?;
    StoragePolicy::host(input["persistent"] == true).apply(id, &mut input)?;
    let cwd = Path::new(field(&input, "cwd")?);
    if !cwd.is_absolute() || !cwd.is_dir() {
        return Err("invalid provider directory".into());
    }
    field(&input, "text")?;
    if let Some(m) = model(&input)
        && !valid_model(id, m)
    {
        return Err("invalid model".into());
    }
    if !input["native_id"].is_null() {
        let native = field(&input, "native_id")?;
        let valid = if matches!(id, "acp" | "agy") {
            acp::valid_session_id(native)
        } else {
            identifier(native)
        };
        if !valid {
            return Err("invalid session id".into());
        }
    }
    let options = &input["options"];
    if let Some(e) = options["effort"].as_str()
        && (!features.contains(&"effort") || !super::engine::valid_effort(id, e))
    {
        return Err("unsupported effort".into());
    }
    if options["plan"] == true && !features.contains(&"plan") {
        return Err("unsupported plan mode".into());
    }
    if let Some(images) = options["images"].as_array()
        && !images.is_empty()
        && (!features.contains(&"images")
            || images.iter().any(|i| {
                !i.as_str().is_some_and(|url| {
                    ["png", "jpeg", "webp", "gif"]
                        .iter()
                        .any(|t| url.starts_with(&format!("data:image/{t};base64,")))
                })
            }))
    {
        return Err("unsupported image".into());
    }
    let mut cmd = command(id)?;
    restrict_paths(&mut cmd, cwd, roots)?;
    native_directory(&mut cmd, id, cwd);
    let access = codex::Access::for_run(&input);
    if id == "codex" {
        match access {
            codex::Access::Full => codex::restrict_project(&mut cmd, cwd)?,
            codex::Access::ReadOnly => codex::configure(&mut cmd, cwd, None)?,
            codex::Access::WorkspaceWrite => {
                codex::configure(&mut cmd, cwd, Some(codex::managed_home()?))?
            }
        }
    } else if id == "pi" {
        pi::configure(&mut cmd, &input);
    }
    let _profile = (id == "opencode")
        .then(|| sdk::Profile::create(&mut cmd))
        .transpose()?;
    let mut process = Process::start(&mut cmd, controls)?;
    match id {
        "codex" => codex::run(&mut process, &input, &mut emit, access),
        "acp" | "agy" => acp::run(&mut process, &input, &mut emit),
        "pi" => pi::run(&mut process, &input, &mut emit),
        _ => sdk::run(&mut process, &input, &mut emit),
    }
}
