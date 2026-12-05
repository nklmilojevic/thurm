mod alacritty;
mod ghostty;
mod iterm2;
mod kitty;
mod tmux;
mod wezterm;
mod zellij;

use std::collections::BTreeMap;

use thurm_config::{DEFAULT_THEME, builtin_theme};

use super::Tool;
use super::normalize::{
    is_valid_action, normalize_hex_color, resolve_theme_spec, split_shell_words, validate_setting,
};

#[derive(Default, Debug)]
pub struct ParsedMigration {
    pub settings: BTreeMap<String, toml::Value>,
    pub keybindings: BTreeMap<String, String>,
    pub warnings: Vec<String>,
    palette_slots: [Option<String>; 16],
}

impl ParsedMigration {
    pub fn warn(&mut self, msg: impl Into<String>) {
        let msg = msg.into();
        if !self.warnings.contains(&msg) {
            self.warnings.push(msg);
        }
    }

    pub fn set_value(&mut self, key: &str, val: toml::Value) {
        if let Err(err) = validate_setting(key, &val) {
            self.warn(format!("skipping {err}"));
            return;
        }
        self.settings.insert(key.to_owned(), val);
    }

    pub fn set_str(&mut self, key: &str, val: impl Into<String>) {
        self.set_value(key, toml::Value::String(val.into()));
    }

    pub fn set_f64(&mut self, key: &str, val: f64) {
        self.set_value(key, toml::Value::Float(val));
    }

    pub fn set_i64(&mut self, key: &str, val: i64) {
        self.set_value(key, toml::Value::Integer(val));
    }

    pub fn set_bool(&mut self, key: &str, val: bool) {
        self.set_value(key, toml::Value::Boolean(val));
    }

    pub fn set_str_list(&mut self, key: &str, vals: Vec<String>) {
        let arr = vals.into_iter().map(toml::Value::String).collect();
        self.set_value(key, toml::Value::Array(arr));
    }

    pub fn set_color(&mut self, key: &str, raw: &str) {
        match normalize_hex_color(raw) {
            Some(hex) => self.set_str(key, hex),
            None => self.warn(format!("ignoring invalid color {raw:?} for {key}")),
        }
    }

    pub fn set_palette_color(&mut self, index: usize, raw: &str) {
        if index >= 16 {
            return;
        }
        match normalize_hex_color(raw) {
            Some(hex) => self.palette_slots[index] = Some(hex),
            None => self.warn(format!(
                "ignoring invalid palette color {raw:?} at index {index}"
            )),
        }
    }

    pub fn set_theme(&mut self, raw: &str) {
        match resolve_theme_spec(raw) {
            Some(spec) => self.set_str("colors.theme", spec),
            None => self.warn(format!(
                "theme {raw:?} does not match a built-in Thurm theme; skipped"
            )),
        }
    }

    pub fn set_shell_cmd(&mut self, raw: &str) {
        match split_shell_words(raw) {
            Ok(argv) => self.set_str_list("terminal.shell", argv),
            Err(err) => self.warn(format!("skipping shell command {raw:?}: {err}")),
        }
    }

    pub fn add_keybinding(&mut self, chord: &str, action: &str) {
        if !is_valid_action(action) {
            self.warn(format!(
                "skipping keybinding {chord:?}: unknown Thurm action {action:?}"
            ));
            return;
        }
        self.keybindings.insert(chord.to_owned(), action.to_owned());
    }

    pub fn finalize(&mut self) {
        if self.palette_slots.iter().any(Option::is_some) {
            let theme_name = self
                .settings
                .get("colors.theme")
                .and_then(|v| v.as_str())
                .and_then(|s| s.split(',').next())
                .map(|s| {
                    s.strip_prefix("dark:")
                        .or_else(|| s.strip_prefix("light:"))
                        .unwrap_or(s)
                })
                .unwrap_or(DEFAULT_THEME);
            let base = builtin_theme(theme_name)
                .or_else(|| builtin_theme(DEFAULT_THEME))
                .expect("default theme exists");
            let palette = self
                .palette_slots
                .iter()
                .enumerate()
                .map(|(i, slot)| {
                    slot.clone()
                        .unwrap_or_else(|| format!("#{:06x}", base.palette[i]))
                })
                .collect();
            self.set_str_list("colors.palette", palette);
        }
    }
}

pub fn parse_source(
    tool: Tool,
    bytes: &[u8],
    path_hint: Option<&str>,
) -> Result<ParsedMigration, String> {
    if tool == Tool::ITerm2 {
        return iterm2::parse(bytes, path_hint);
    }
    let text = std::str::from_utf8(bytes)
        .map_err(|_| format!("{} config is not valid UTF-8", tool.name()))?;
    let mut parsed = match tool {
        Tool::Ghostty => ghostty::parse(text),
        Tool::Alacritty => alacritty::parse(text)?,
        Tool::Kitty => kitty::parse(text),
        Tool::Tmux => tmux::parse(text),
        Tool::WezTerm => wezterm::parse(text),
        Tool::Zellij => zellij::parse(text)?,
        Tool::ITerm2 => unreachable!(),
    };
    parsed.finalize();
    Ok(parsed)
}
