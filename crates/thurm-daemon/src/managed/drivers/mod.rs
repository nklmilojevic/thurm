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

fn executable(path: &Path) -> bool {
    path.is_absolute()
        && path
            .metadata()
            .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

fn program(name: &str) -> Result<PathBuf, String> {
    env::split_paths(&env::var_os("PATH").unwrap_or_default())
        .map(|dir| dir.join(name))
        .find(|file| executable(file))
        .ok_or_else(|| format!("missing host executable {name}"))
}

fn command(id: &str) -> Result<Command, String> {
    let mut cmd = match id {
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
    // Avoid relative PATH entries even for interpreters used by host shims.
    let path = env::join_paths(
        env::split_paths(&env::var_os("PATH").unwrap_or_default()).filter(|p| p.is_absolute()),
    )
    .map_err(|_| "invalid host PATH")?;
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
];

// The engine needs the static capabilities for validation. Only offer a
// resume action in the list when a native ID can actually be retained.
pub(super) fn for_storage(mut providers: Vec<Value>, persistent: bool) -> Vec<Value> {
    if !persistent {
        for provider in &mut providers {
            if matches!(
                provider["id"].as_str(),
                Some("codex" | "pi" | "claude" | "opencode")
            ) && let Some(caps) = provider["capabilities"].as_array_mut()
            {
                caps.retain(|c| c != "resume_session");
            }
        }
    }
    providers
}

pub(crate) fn providers() -> Vec<Value> {
    catalog(codex::write_enabled())
}

fn catalog(write: bool) -> Vec<Value> {
    PROVIDERS
        .iter()
        .map(|(id, name, features)| {
            let mut capabilities = vec!["interrupt_turn", "handoff", "resume_session"];
            capabilities.extend_from_slice(features);
            if *id == "codex" && write {
                capabilities.extend(["approval", "tools", "commands", "diffs"]);
            }
            json!({
                "id":id, "name":name, "models":[], "capabilities":capabilities,
                "available":command(id).is_ok()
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

fn event(emit: Emit<'_>, mut kind: &str, mut text: &str) {
    while !text.is_empty() {
        let wrapper = json!({"kind":kind,"text":""}).to_string().len();
        let chunk = prefix(text, MAX_EVENT - wrapper);
        emit(json!({"kind":kind,"text":chunk}));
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

fn identifier(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 256
        && s.as_bytes()[0].is_ascii_alphanumeric()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

// Resolve host paths before changing directory. In particular, a daemon
// launched by a package manager can inherit a project-local node_modules/.bin.
fn restrict_launch(cmd: &mut Command, cwd: &Path) -> Outcome {
    let external = |path: &Path| {
        path.canonicalize().is_ok_and(|p| !p.starts_with(cwd)) && !path.starts_with(cwd)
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
        env::split_paths(&env::var_os("PATH").unwrap_or_default())
            .filter(|p| p.is_absolute() && external(p)),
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
    if matches!(id, "acp" | "pi") {
        cmd.current_dir(cwd).env("PWD", cwd);
    }
}

pub(crate) fn run(
    input: Value,
    controls: Receiver<Value>,
    mut emit: impl FnMut(Value) + Send,
) -> Outcome {
    let id = field(&input, "provider")?;
    if id != "acp" && input["persistent"] != true && !input["native_id"].is_null() {
        return Err("native session storage is disabled".into());
    }
    let (_, _, features) = PROVIDERS
        .iter()
        .find(|p| p.0 == id)
        .ok_or("unsupported provider")?;
    let cwd = Path::new(field(&input, "cwd")?);
    if !cwd.is_absolute() || !cwd.is_dir() {
        return Err("invalid provider directory".into());
    }
    field(&input, "text")?;
    if let Some(m) = model(&input)
        && !m.split('/').all(identifier)
    {
        return Err("invalid model".into());
    }
    if !input["native_id"].is_null() {
        let native = field(&input, "native_id")?;
        let valid = if id == "acp" {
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
    restrict_launch(&mut cmd, cwd)?;
    native_directory(&mut cmd, id, cwd);
    let write = codex::write_enabled();
    if id == "codex" {
        codex::configure(&mut cmd, cwd, write)?;
    } else if id == "pi" {
        pi::configure(&mut cmd, &input);
    }
    let mut process = Process::start(&mut cmd, controls)?;
    match id {
        "codex" => codex::run(&mut process, &input, &mut emit, write),
        "acp" => acp::run(&mut process, &input, &mut emit),
        "pi" => pi::run(&mut process, &input, &mut emit),
        _ => sdk::run(&mut process, &input, &mut emit),
    }
}
