//! Project-scoped composer metadata. Never forward raw provider records:
//! they can contain endpoints, headers, paths and configuration errors.
use super::{drivers, engine};
use serde_json::{Value, json};
use std::path::PathBuf;

const LIMIT: usize = 100;

pub(super) fn lookup(scope: &Value, roots: &[PathBuf]) -> Result<Value, String> {
    let provider = scope["provider"].as_str().ok_or("missing provider")?;
    let permission = match provider {
        "codex" if drivers::write_enabled() => "Workspace write · approval on request",
        "codex" => "Read-only",
        "pi" => "Tools disabled",
        "claude" => "Read, edit and write with approval",
        "opencode" => "Tools denied",
        "agy" => "Sandbox · agent policy",
        "acp" => "Host agent policy · one-time approvals",
        _ => return Err("unknown catalog provider".into()),
    };
    // Discovery is optional even on an installed provider. Preserve manual
    // model entry on old protocol versions and never start a session to probe.
    let (models, skills) = drivers::discover(scope, roots).unwrap_or_default();
    Ok(json!({
        "permission": permission,
        "models": model_options(provider, &models),
        "skills": if provider == "codex" { skill_options(&scope["cwd"], &skills) } else { vec![] },
        // Shell execution capability does not imply support for slash commands.
        "commands": []
    }))
}

fn items(value: &Value) -> impl Iterator<Item = &Value> {
    value.as_array().into_iter().flatten().take(512)
}

fn model_options(provider: &str, response: &Value) -> Vec<Value> {
    let mut options = Vec::new();
    let data = &response["data"];
    let records = if provider == "pi" {
        &data["models"]
    } else {
        data
    };
    for model in items(records) {
        if model["hidden"] == true {
            continue;
        }
        let mut efforts = Vec::new();
        let id = if provider == "pi" {
            let (Some(owner), Some(name)) = (model["provider"].as_str(), model["id"].as_str())
            else {
                continue;
            };
            if !drivers::identifier(owner) || name.len() > 256 {
                continue;
            }
            if model["reasoning"] == true {
                for effort in ["minimal", "low", "medium", "high", "xhigh", "max"] {
                    let supported = match model["thinkingLevelMap"].get(effort) {
                        None => !matches!(effort, "xhigh" | "max"),
                        Some(mapping) => mapping.is_string(),
                    };
                    if supported {
                        efforts.push(effort);
                    }
                }
            }
            format!("{owner}/{name}")
        } else {
            let Some(name) = model["model"].as_str().filter(|s| s.len() <= 256) else {
                continue;
            };
            // Antigravity encodes effort in the model ID.
            if provider != "agy" {
                for entry in items(&model["supportedReasoningEfforts"]) {
                    if let Some(effort) = entry["reasoningEffort"].as_str()
                        && engine::valid_effort(provider, effort)
                        && !efforts.contains(&effort)
                    {
                        efforts.push(effort);
                    }
                }
            }
            name.to_owned()
        };
        if id != "default"
            && id.len() <= 256
            && id.split('/').all(drivers::identifier)
            && !options.iter().any(|v: &Value| v["id"] == id)
        {
            options.push(json!({"id":id,"efforts":efforts}));
            if options.len() == LIMIT {
                break;
            }
        }
    }
    options
}

fn skill_options(cwd: &Value, response: &Value) -> Vec<Value> {
    let Some(project) = items(&response["data"]).find(|entry| entry["cwd"] == *cwd) else {
        return vec![];
    };
    let mut options = Vec::new();
    for skill in items(&project["skills"]) {
        let Some(name) = skill["name"].as_str() else {
            continue;
        };
        if skill["enabled"] != true
            || !skill["pluginId"].is_null()
            || name.len() > 64
            || !drivers::identifier(name)
            || options.iter().any(|v: &Value| v["name"] == name)
        {
            continue;
        }
        let description = skill["shortDescription"]
            .as_str()
            .or_else(|| skill["description"].as_str())
            .unwrap_or_default()
            .chars()
            .take(256)
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect::<String>();
        options.push(json!({"name":name,"description":description}));
        if options.len() == LIMIT {
            break;
        }
    }
    options
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::managed::ManagedChat;

    #[test]
    fn model_efforts_are_scoped_and_records_are_redacted() {
        let codex = json!({"data":[
            {"id":"display","model":"one","supportedReasoningEfforts":[
                {"reasoningEffort":"high"},{"reasoningEffort":"high"},{"reasoningEffort":"unexpected"}]},
            {"model":"default"},{"model":"-flag"},{"model":"hidden","hidden":true},
            {"model":"one"},{"model":"two","supportedReasoningEfforts":[{"reasoningEffort":"none"}]}
        ]});
        assert_eq!(
            model_options("codex", &codex),
            vec![
                json!({"id":"one","efforts":["high"]}),
                json!({"id":"two","efforts":["none"]})
            ]
        );
        let pi = json!({"data":{"models":[
            {"provider":"demo","id":"one","reasoning":true,"headers":{"secret":"excluded"},
             "thinkingLevelMap":{"low":"low","high":null,"off":"none","max":"max"}},
            {"provider":"demo","id":"two","reasoning":false,"thinkingLevelMap":{"low":"low"}},
            {"provider":"demo","id":"three","reasoning":true}
        ]}});
        assert_eq!(
            model_options("pi", &pi),
            vec![
                json!({"id":"demo/one","efforts":["minimal","low","medium","max"]}),
                json!({"id":"demo/two","efforts":[]}),
                json!({"id":"demo/three","efforts":["minimal","low","medium","high"]})
            ]
        );
        let many: Vec<_> = (0..=LIMIT)
            .map(|i| json!({"model":format!("m{i}")}))
            .collect();
        assert_eq!(model_options("codex", &json!({"data":many})).len(), LIMIT);
    }

    #[test]
    fn agy_effort_stays_in_the_model_id() {
        let response = json!({"data":[
            {"model":"gemini-4-neon-high","supportedReasoningEfforts":[{"reasoningEffort":"low"}]},
            {"model":"gemini-4-neon-high"},
            {"model":"gemini-4-neon-low"}
        ]});
        assert_eq!(
            model_options("agy", &response),
            vec![
                json!({"id":"gemini-4-neon-high","efforts":[]}),
                json!({"id":"gemini-4-neon-low","efforts":[]})
            ]
        );
    }

    #[test]
    fn only_enabled_skills_from_requested_directory() {
        let response = json!({"data":[
            {"cwd":"/other","skills":[{"name":"other","enabled":true}]},
            {"cwd":"/work","errors":["excluded"],"skills":[
                {"name":"disabled","enabled":false},{"name":"bad name","enabled":true},
                {"name":"plugin","enabled":true,"pluginId":"disabled"},
                {"name":"review","enabled":true,"description":"run\nreview","path":"/excluded"},
                {"name":"review","enabled":true},{"name":"long","enabled":true,"description":"ä".repeat(1024)}
            ]}
        ]});
        assert_eq!(
            skill_options(&json!("/work"), &response),
            vec![
                json!({"name":"review","description":"run review"}),
                json!({"name":"long","description":"ä".repeat(256)})
            ]
        );
        assert!(skill_options(&json!("/elsewhere"), &response).is_empty());
    }

    #[test]
    fn catalog_requires_authorized_scope_and_never_returns_internal_fields() {
        let root = std::env::temp_dir().canonicalize().unwrap();
        let chat = ManagedChat::new(&thurm_config::AgentsConfig {
            managed_roots: vec![root.clone()],
            ..Default::default()
        });
        let req = json!({"op":"catalog","provider":"claude","pane":1,"cwd":"/"});
        let pane = Some((1, root.clone()));
        let call = |req: Value, pane, local| chat.request(&root, req, pane, 1, local);
        assert!(call(req.clone(), None, true).is_err());
        assert!(call(req.clone(), Some((2, root.clone())), true).is_err());
        assert!(call(req.clone(), Some((1, "/".into())), true).is_err());
        assert!(call(req.clone(), pane.clone(), false).is_err());
        let slot = chat.discovery.lock();
        assert!(call(req.clone(), pane.clone(), true).is_err());
        drop(slot);
        let reply = call(req.clone(), pane.clone(), true).unwrap();
        let value: Value = serde_json::from_str(&reply).unwrap();
        assert_eq!(
            value,
            json!({"permission":"Read, edit and write with approval","models":[],"skills":[],"commands":[]})
        );
        let start = json!({"op":"start","pane":1,"provider":"fake","text":"hello",
            "issued_at_ms":std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis(),
            "operation_id":"12345678-1234-4234-8234-123456789abc"});
        let started: Value =
            serde_json::from_str(&call(start, pane.clone(), true).unwrap()).unwrap();
        let mut thread = req;
        thread["thread_id"] = started["thread"]["id"].clone();
        assert!(call(thread.clone(), pane, true).is_err());
        thread.as_object_mut().unwrap().remove("pane");
        assert_eq!(call(thread.clone(), None, true).unwrap(), reply);
        thread["thread_id"] = json!("missing");
        assert!(call(thread, None, true).is_err());
    }

    #[test]
    #[ignore = "requires installed Codex and Pi with local model catalogs"]
    fn live_catalog() {
        let cwd = std::env::current_dir().unwrap().canonicalize().unwrap();
        for provider in ["codex", "pi"] {
            let result = lookup(
                &json!({"provider":provider,"cwd":cwd}),
                std::slice::from_ref(&cwd),
            )
            .unwrap();
            let models = result["models"].as_array().unwrap();
            eprintln!(
                "{provider} models {} skills {}",
                models.len(),
                result["skills"].as_array().unwrap().len()
            );
            assert!(!models.is_empty(), "{provider}");
        }
    }
}
