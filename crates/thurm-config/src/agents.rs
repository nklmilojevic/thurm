//! Coding-agent definitions used for detection, status tracking, launching and resuming.

use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, Default)]
#[serde(default)]
pub struct AgentDef {
    /// Stable identifier ("claude").
    pub kind: String,
    /// Display name ("Claude Code").
    pub name: String,
    /// Executable basenames of the foreground process that identify the agent.
    pub processes: Vec<String>,
    /// Substrings of the foreground process' argv that identify the agent (for agents that
    /// run as `node …/cli.js` or `python -m …`).
    pub argv: Vec<String>,
    /// Screen text meaning "the agent is working" (e.g. "esc to interrupt").
    pub working: Vec<String>,
    /// Window-title words meaning "the agent is working" (its spinner frames). Once the agent
    /// has shown one, the title decides between working and idle instead of output activity.
    pub working_title: Vec<String>,
    /// Screen text meaning "the agent waits for the user" (permission prompts, questions).
    pub attention: Vec<String>,
    /// Command used by launch presets.
    pub launch: Option<Vec<String>>,
    /// Command that resumes the last conversation in the same directory, used when restoring
    /// a session after a reboot.
    pub resume: Option<Vec<String>>,
    /// Resumes one specific session; `{session}` is replaced with the id reported by the
    /// agent's hooks. Preferred over `resume` when the id is known.
    pub resume_session: Option<Vec<String>>,
    /// Starts a copy of one session (`{session}` as above), for "Fork Agent Session".
    pub fork_session: Option<Vec<String>>,
    /// Key sequence sent to interrupt the agent while working (Escape by default, Ctrl-C for Cursor).
    /// Empty for deserialized overrides so [`AgentDef::interrupt_bytes`] applies `kind`/`working` fallbacks.
    #[serde(skip)]
    pub interrupt_key: &'static [u8],
}

fn s(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
}

/// The braille spinner's frames.
const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

pub fn builtin_agents() -> Vec<AgentDef> {
    vec![
        AgentDef {
            kind: "claude".into(),
            name: "Claude Code".into(),
            processes: s(&["claude"]),
            argv: s(&["@anthropic-ai/claude-code", "claude-code/cli"]),
            working: s(&["esc to interrupt", "ctrl+c to interrupt"]),
            // Half circles since 2.1.228, braille before; idle shows "✳".
            working_title: ['◐', '◑', '◒', '◓']
                .into_iter()
                .chain((0x2801..=0x28ff).filter_map(char::from_u32))
                .map(String::from)
                .collect(),
            attention: s(&[
                "Do you want to proceed?",
                "Do you want to make this edit",
                "Do you want to create",
                "Do you want to allow",
                "❯ 1. Yes",
                "Would you like to proceed?",
            ]),
            launch: Some(s(&["claude"])),
            resume: Some(s(&["claude", "--continue"])),
            resume_session: Some(s(&["claude", "--resume", "{session}"])),
            fork_session: Some(s(&["claude", "--resume", "{session}", "--fork-session"])),
            interrupt_key: b"\x1b",
        },
        AgentDef {
            kind: "codex".into(),
            name: "Codex".into(),
            processes: s(&["codex"]),
            argv: s(&["@openai/codex"]),
            working: s(&["esc to interrupt", "Esc to interrupt"]),
            working_title: s(&SPINNER),
            attention: s(&[
                "Allow command?",
                "Would you like to run the following command?",
                "Would you like to make the following edits?",
                "Yes, proceed",
            ]),
            launch: Some(s(&["codex"])),
            resume: Some(s(&["codex", "resume", "--last"])),
            resume_session: Some(s(&["codex", "resume", "{session}"])),
            fork_session: Some(s(&["codex", "fork", "{session}"])),
            interrupt_key: b"\x1b",
        },
        AgentDef {
            kind: "pi".into(),
            name: "Pi".into(),
            processes: s(&["pi"]),
            argv: s(&["@earendil-works/pi-coding-agent"]),
            // "⠋ Working..." above the editor, "── ⠋ Working ──" on its border.
            working: ["Working...".to_owned()]
                .into_iter()
                .chain(SPINNER.iter().map(|f| format!("{f} Working")))
                .collect(),
            working_title: Vec::new(),
            attention: Vec::new(),
            launch: Some(s(&["pi"])),
            resume: Some(s(&["pi", "--continue"])),
            resume_session: Some(s(&["pi", "--session", "{session}"])),
            fork_session: Some(s(&["pi", "--fork", "{session}"])),
            interrupt_key: b"\x1b",
        },
        AgentDef {
            kind: "agy".into(),
            name: "Antigravity".into(),
            processes: s(&["agy"]),
            argv: s(&["antigravity-cli"]),
            working: s(&["esc to cancel"]),
            working_title: Vec::new(),
            attention: Vec::new(),
            launch: Some(s(&["agy"])),
            resume: Some(s(&["agy", "--continue"])),
            resume_session: Some(s(&["agy", "--conversation", "{session}"])),
            fork_session: None,
            interrupt_key: b"\x1b",
        },
        AgentDef {
            kind: "gemini".into(),
            name: "Gemini CLI".into(),
            processes: s(&["gemini"]),
            argv: s(&["@google/gemini-cli"]),
            working: s(&["esc to cancel"]),
            working_title: Vec::new(),
            attention: s(&[
                "Allow execution",
                "Apply this change?",
                "Waiting for user confirmation",
            ]),
            launch: Some(s(&["gemini"])),
            resume: None,
            resume_session: None,
            fork_session: None,
            interrupt_key: b"\x1b",
        },
        AgentDef {
            kind: "aider".into(),
            name: "Aider".into(),
            processes: s(&["aider"]),
            argv: s(&["aider"]),
            working: s(&[]),
            working_title: Vec::new(),
            attention: s(&["(Y)es/(N)o", "[Yes]:"]),
            launch: Some(s(&["aider"])),
            resume: Some(s(&["aider", "--restore-chat-history"])),
            resume_session: None,
            fork_session: None,
            interrupt_key: b"\x1b",
        },
        AgentDef {
            kind: "opencode".into(),
            name: "OpenCode".into(),
            processes: s(&["opencode"]),
            argv: s(&["opencode-ai"]),
            working: s(&["esc interrupt", "esc to interrupt"]),
            working_title: Vec::new(),
            attention: s(&["Permission required", "Allow once"]),
            launch: Some(s(&["opencode"])),
            resume: Some(s(&["opencode", "--continue"])),
            resume_session: Some(s(&["opencode", "--session", "{session}"])),
            fork_session: Some(s(&["opencode", "--session", "{session}", "--fork"])),
            interrupt_key: b"\x1b",
        },
        AgentDef {
            kind: "goose".into(),
            name: "Goose".into(),
            processes: s(&["goose"]),
            argv: s(&[]),
            working: s(&[]),
            working_title: Vec::new(),
            attention: s(&["Allow?"]),
            launch: Some(s(&["goose", "session"])),
            resume: Some(s(&["goose", "session", "--resume"])),
            resume_session: None,
            fork_session: None,
            interrupt_key: b"\x1b",
        },
        AgentDef {
            kind: "cursor".into(),
            name: "Cursor Agent".into(),
            processes: s(&["cursor-agent"]),
            argv: s(&["cursor-agent"]),
            working: s(&["ctrl+c to stop"]),
            working_title: Vec::new(),
            attention: s(&["Run this command?", "(y) (enter)"]),
            launch: Some(s(&["cursor-agent"])),
            resume: Some(s(&["cursor-agent", "resume"])),
            resume_session: None,
            fork_session: None,
            interrupt_key: b"\x03",
        },
        AgentDef {
            kind: "amp".into(),
            name: "Amp".into(),
            processes: s(&["amp"]),
            argv: s(&["@sourcegraph/amp"]),
            working: s(&["Esc to cancel"]),
            working_title: Vec::new(),
            attention: s(&["Approve", "Allow"]),
            launch: Some(s(&["amp"])),
            resume: None,
            resume_session: None,
            fork_session: None,
            interrupt_key: b"\x1b",
        },
        AgentDef {
            kind: "copilot".into(),
            name: "Copilot CLI".into(),
            processes: s(&["copilot"]),
            argv: s(&["@github/copilot"]),
            working: s(&["Esc to cancel"]),
            working_title: Vec::new(),
            attention: s(&["Do you want to run this command?", "Allow"]),
            launch: Some(s(&["copilot"])),
            resume: Some(s(&["copilot", "--continue"])),
            resume_session: None,
            fork_session: None,
            interrupt_key: b"\x1b",
        },
        AgentDef {
            kind: "qwen".into(),
            name: "Qwen Code".into(),
            processes: s(&["qwen"]),
            argv: s(&["@qwen-code/qwen-code"]),
            working: s(&["esc to cancel"]),
            working_title: Vec::new(),
            attention: s(&["Allow execution", "Apply this change?"]),
            launch: Some(s(&["qwen"])),
            resume: None,
            resume_session: None,
            fork_session: None,
            interrupt_key: b"\x1b",
        },
        AgentDef {
            kind: "crush".into(),
            name: "Crush".into(),
            processes: s(&["crush"]),
            argv: s(&[]),
            working: s(&[]),
            working_title: Vec::new(),
            attention: s(&["Allow", "Permission"]),
            launch: Some(s(&["crush"])),
            resume: None,
            resume_session: None,
            fork_session: None,
            interrupt_key: b"\x1b",
        },
        AgentDef {
            kind: "droid".into(),
            name: "Factory Droid".into(),
            processes: s(&["droid"]),
            argv: s(&[]),
            working: s(&["esc to stop"]),
            working_title: Vec::new(),
            attention: s(&["Allow", "Approve"]),
            launch: Some(s(&["droid"])),
            resume: None,
            resume_session: None,
            fork_session: None,
            interrupt_key: b"\x1b",
        },
        AgentDef {
            kind: "kiro".into(),
            name: "Kiro CLI".into(),
            processes: s(&["kiro-cli", "q"]),
            argv: s(&[]),
            working: s(&[]),
            working_title: Vec::new(),
            attention: s(&["Allow this action?"]),
            launch: Some(s(&["kiro-cli", "chat"])),
            resume: Some(s(&["kiro-cli", "chat", "--resume"])),
            resume_session: None,
            fork_session: None,
            interrupt_key: b"\x1b",
        },
        AgentDef {
            kind: "grok".into(),
            name: "Grok CLI".into(),
            processes: s(&["grok"]),
            argv: s(&["@vibe-kit/grok-cli"]),
            working: s(&[]),
            working_title: Vec::new(),
            attention: s(&["Do you want to proceed"]),
            launch: Some(s(&["grok"])),
            resume: None,
            resume_session: None,
            fork_session: None,
            interrupt_key: b"\x1b",
        },
    ]
}

impl AgentDef {
    pub fn interrupt_bytes(&self) -> &'static [u8] {
        if !self.interrupt_key.is_empty() {
            self.interrupt_key
        } else if self.kind == "cursor"
            || self
                .working
                .iter()
                .any(|w| w.to_ascii_lowercase().contains("ctrl+c"))
        {
            b"\x03"
        } else {
            b"\x1b"
        }
    }

    /// The `working_title` pattern `title` shows as a word of its own ("◐ Task", "thurm ⠙"):
    /// a braille letter inside a word of the session's name is no spinner.
    pub fn title_spinner(&self, title: &str) -> Option<&str> {
        title.split_whitespace().find_map(|word| {
            self.working_title
                .iter()
                .find(|p| p.as_str() == word)
                .map(String::as_str)
        })
    }

    /// Does this definition describe the given process?
    pub fn matches(&self, name: &str, argv: &[String]) -> bool {
        let base = name.rsplit('/').next().unwrap_or(name);
        if self.processes.iter().any(|p| p == base) {
            return true;
        }
        // Interpreters: check argv[0] basename and argv substrings.
        if let Some(first) = argv.first() {
            let first = first.rsplit('/').next().unwrap_or(first);
            if self.processes.iter().any(|p| p == first) {
                return true;
            }
        }
        if self.argv.is_empty() {
            return false;
        }
        let interp = matches!(
            base,
            "node" | "bun" | "deno" | "python" | "python3" | "uv" | "npx"
        ) || base.starts_with("python");
        interp
            && argv
                .iter()
                .skip(1)
                .any(|a| self.argv.iter().any(|needle| a.contains(needle.as_str())))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn def(kind: &str) -> AgentDef {
        builtin_agents()
            .into_iter()
            .find(|d| d.kind == kind)
            .unwrap()
    }

    #[test]
    fn matches_binaries_and_interpreters() {
        let claude = def("claude");
        assert!(claude.matches("claude", &[]));
        assert!(claude.matches("/usr/local/bin/claude", &["claude".into()]));
        assert!(claude.matches(
            "node",
            &[
                "node".into(),
                "/opt/homebrew/lib/node_modules/@anthropic-ai/claude-code/cli.js".into()
            ]
        ));
        assert!(!claude.matches("node", &["node".into(), "server.js".into()]));
        assert!(!claude.matches("vim", &["vim".into(), "@anthropic-ai/claude-code".into()]));
        let aider = def("aider");
        assert!(aider.matches(
            "python3.12",
            &["python3.12".into(), "/usr/bin/aider".into()]
        ));
    }

    #[test]
    fn title_spinner_is_a_word_of_its_own() {
        let claude = def("claude");
        assert_eq!(claude.title_spinner("◐ Fix the sidebar"), Some("◐"));
        assert_eq!(claude.title_spinner("⠂ Fix the sidebar"), Some("⠂"));
        assert_eq!(claude.title_spinner("✳ Fix the sidebar"), None);
        // Braille in the session's name.
        assert_eq!(claude.title_spinner("✳ Translate ⠓⠑⠇⠇⠕"), None);
        assert_eq!(def("codex").title_spinner("thurm ⠙"), Some("⠙"));
        assert_eq!(def("codex").title_spinner("thurm"), None);
    }

    #[test]
    fn interrupt_keys_default_to_escape_and_use_ctrl_c_for_cursor() {
        assert_eq!(def("cursor").interrupt_key, b"\x03");
        assert_eq!(def("cursor").interrupt_bytes(), b"\x03");
        for kind in ["claude", "codex", "opencode", "gemini", "agy"] {
            assert_eq!(def(kind).interrupt_key, b"\x1b", "{kind}");
            assert_eq!(def(kind).interrupt_bytes(), b"\x1b", "{kind}");
        }

        // Config-deserialized defs (including overriding `cursor` or custom `ctrl+c` working
        // hints) leave `interrupt_key` empty so `interrupt_bytes()` applies the fallback.
        let cursor_override: AgentDef =
            serde_json::from_str(r#"{"kind":"cursor","name":"Cursor"}"#).unwrap();
        assert!(cursor_override.interrupt_key.is_empty());
        assert_eq!(cursor_override.interrupt_bytes(), b"\x03");

        let custom_ctrl_c: AgentDef = serde_json::from_str(
            r#"{"kind":"custom","name":"Custom","working":["ctrl+c to stop"]}"#,
        )
        .unwrap();
        assert_eq!(custom_ctrl_c.interrupt_bytes(), b"\x03");

        let custom_esc: AgentDef = serde_json::from_str(
            r#"{"kind":"custom-esc","name":"CustomEsc","working":["esc to cancel"]}"#,
        )
        .unwrap();
        assert_eq!(custom_esc.interrupt_bytes(), b"\x1b");
    }
}
