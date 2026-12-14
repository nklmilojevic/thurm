use super::*;
use std::io::Read;

pub(super) fn command(id: &str) -> Result<Command, String> {
    let root = PathBuf::from(
        env::var_os("THURM_MANAGED_NODE_MODULES").ok_or("configure host SDK directory")?,
    );
    let (package, version, entry) = match id {
        "claude" => ("@anthropic-ai/claude-agent-sdk", "0.3.346", "sdk.mjs"),
        _ => ("@opencode-ai/sdk", "1.19.6", "dist/v2/index.js"),
    };
    let dir = root.join(package);
    let manifest = dir.join("package.json");
    if !dir.is_absolute()
        || !manifest
            .metadata()
            .is_ok_and(|m| m.is_file() && m.len() < 65536)
        || !dir.join(entry).is_file()
    {
        return Err("missing managed SDK".into());
    }
    let mut bytes = vec![];
    std::fs::File::open(manifest)
        .and_then(|f| f.take(65536).read_to_end(&mut bytes))
        .map_err(|_| "cannot read SDK metadata")?;
    let info: Value = serde_json::from_slice(&bytes).map_err(|_| "invalid SDK metadata")?;
    if info["version"] != version || info["name"] != package {
        return Err(format!("requires {package}@{version}"));
    }
    let mut cmd = Command::new(program("node")?);
    cmd.args([
        "--max-old-space-size=256",
        "--input-type=module",
        "-e",
        include_str!("sdk.mjs"),
    ])
    .env("THURM_SDK_MODULE", dir.join(entry))
    .env("THURM_SDK_CLI", program(id)?);
    Ok(cmd)
}

pub(super) fn start(p: &mut Process, input: &Value) -> Outcome {
    p.send(json!({"provider":input["provider"],"model":model(input),"effort":input["options"]["effort"],"native_id":input["native_id"]}))?;
    match p.next()? {
        Message::Provider(v) if v["kind"] == "ready" => Ok(()),
        _ => Err("SDK startup failed. Check host SDK and CLI versions, login and session".into()),
    }
}

pub(super) fn run(p: &mut Process, input: &Value, emit: Emit<'_>) -> Outcome {
    start(p, input)?;
    p.send(json!({"text":input["text"]}))?;
    p.ready();
    let mut session = false;
    loop {
        let v = match p.next()? {
            Message::Control(c) if c["op"] == "interrupt" => {
                return p.interrupt(json!({"op":"interrupt"}));
            }
            Message::Control(_) => return Err("unsupported SDK control".into()),
            Message::Provider(v) => v,
        };
        match field(&v, "kind")? {
            "native_id" if !session => {
                let id = field(&v, "text")?;
                if !identifier(id) || input["native_id"].as_str().is_some_and(|s| s != id) {
                    return Err("SDK session mismatch".into());
                }
                event(emit, "native_id", id);
                session = true;
            }
            kind @ ("delta" | "assistant" | "usage") if session => {
                event(emit, kind, field(&v, "text")?)
            }
            "completed" if session => return Ok(()),
            _ => return Err("SDK turn failed. Check authentication and model access".into()),
        }
    }
}
