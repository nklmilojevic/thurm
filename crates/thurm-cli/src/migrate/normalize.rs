use thurm_config::{builtin_theme, parse_color};

/// All valid `[keybindings]` action names recognized by Thurm (plus `"none"` to unbind).
const VALID_ACTIONS: &[&str] = &[
    "none",
    "about",
    "open_config",
    "reload_config",
    "remotes",
    "secure_keyboard_entry",
    "hide",
    "hide_others",
    "show_all",
    "quit",
    "new_tab",
    "new_workspace",
    "switch_workspace",
    "switch_agent",
    "agent_attention_inbox",
    "go_to_anything",
    "agent_wall",
    "rename_workspace",
    "close_workspace",
    "split_right",
    "split_down",
    "new_browser",
    "browser_pick_element",
    "browser_toggle_address_bar",
    "copy_pane_id",
    "command_palette",
    "processes",
    "forward_port",
    "close_pane",
    "close_tab",
    "undo_close",
    "copy",
    "paste",
    "insert_path",
    "insert_files",
    "insert_photos",
    "select_all",
    "clear_screen",
    "clear_scrollback",
    "explain",
    "previous_command_block",
    "next_command_block",
    "copy_command_output",
    "toggle_fold_command_block",
    "pin_command_output",
    "send_failure_to_agent",
    "find",
    "find_next",
    "find_previous",
    "increase_font_size",
    "decrease_font_size",
    "reset_font_size",
    "toggle_tab_style",
    "toggle_sidebar_group_by_repo",
    "toggle_sidebar_all_workspaces",
    "toggle_sidebar_by_host",
    "toggle_sidebar_active_only",
    "toggle_sidebar_compact",
    "toggle_sidebar_usage_claude",
    "toggle_sidebar_usage_codex",
    "toggle_sidebar_usage_agy",
    "toggle_sidebar",
    "toggle_todo_inspector",
    "toggle_pane_chat",
    "toggle_diff_inspector",
    "toggle_active_pane_border",
    "zoom_split",
    "toggle_floating_panes",
    "new_floating_pane",
    "float_pane",
    "minimize_floating_pane",
    "float_pane_to_tab",
    "equalize_splits",
    "focus_left",
    "focus_right",
    "focus_up",
    "focus_down",
    "resize_left",
    "resize_right",
    "resize_up",
    "resize_down",
    "move_pane_left",
    "move_pane_right",
    "move_pane_up",
    "move_pane_down",
    "toggle_fullscreen",
    "minimize",
    "maximize",
    "previous_tab",
    "next_tab",
    "tab_back",
    "tab_forward",
    "select_tab_1",
    "select_tab_2",
    "select_tab_3",
    "select_tab_4",
    "select_tab_5",
    "select_tab_6",
    "select_tab_7",
    "select_tab_8",
    "select_last_tab",
    "move_tab_to_new_window",
    "move_tab_to_new_workspace",
    "merge_all_windows",
    "toggle_mute_tab",
    "mark_tab_unread",
    "toggle_pin_tab",
    "quick_terminal",
    "bring_all_to_front",
    "open_config_file",
];

pub fn is_valid_action(action: &str) -> bool {
    VALID_ACTIONS.contains(&action)
}

/// Normalizes `#rrggbb`, `#rgb`, `0xrrggbb`, `rrggbb`, or `rgb(r,g,b)` into `#rrggbb`.
pub fn normalize_hex_color(raw: &str) -> Option<String> {
    let s = raw.trim().trim_matches('"').trim_matches('\'');
    if let Some(rgb) = parse_color(s) {
        return Some(format!("#{:06x}", rgb));
    }
    if let Some(inner) = s
        .strip_prefix("rgb(")
        .and_then(|rest| rest.strip_suffix(')'))
    {
        let parts: Vec<&str> = inner.split(',').map(str::trim).collect();
        if parts.len() == 3 {
            let r: u8 = parts[0].parse().ok()?;
            let g: u8 = parts[1].parse().ok()?;
            let b: u8 = parts[2].parse().ok()?;
            return Some(format!("#{r:02x}{g:02x}{b:02x}"));
        }
    }
    None
}

/// Resolves a single theme name against Thurm's built-in themes (case-insensitive,
/// hyphen/underscore/space tolerant).
pub fn resolve_single_theme(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_matches('"').trim_matches('\'');
    if trimmed.is_empty() {
        return None;
    }
    if let Some(t) = builtin_theme(trimmed) {
        return Some(t.name);
    }
    let spaced = trimmed.replace(['-', '_'], " ");
    if let Some(t) = builtin_theme(&spaced) {
        return Some(t.name);
    }
    let hyphened = trimmed.replace([' ', '_'], "-");
    if let Some(t) = builtin_theme(&hyphened) {
        return Some(t.name);
    }
    None
}

/// Resolves either a single theme name or Ghostty-style `light:...,dark:...` theme spec.
pub fn resolve_theme_spec(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_matches('"').trim_matches('\'');
    if trimmed.contains("light:") || trimmed.contains("dark:") {
        let mut light = None;
        let mut dark = None;
        for part in trimmed.split(',').map(str::trim).filter(|p| !p.is_empty()) {
            if let Some(v) = part.strip_prefix("light:") {
                light = Some(resolve_single_theme(v)?);
            } else {
                let v = part.strip_prefix("dark:")?;
                dark = Some(resolve_single_theme(v)?);
            }
        }
        return match (light, dark) {
            (Some(l), Some(d)) if l == d => Some(d),
            (Some(l), Some(d)) => Some(format!("light:{l},dark:{d}")),
            (Some(l), None) => Some(l),
            (None, Some(d)) => Some(d),
            (None, None) => None,
        };
    }
    resolve_single_theme(trimmed)
}

#[derive(Default, Clone, Copy)]
struct ModMask {
    cmd: bool,
    ctrl: bool,
    alt: bool,
    shift: bool,
}

impl ModMask {
    fn any(self) -> bool {
        self.cmd || self.ctrl || self.alt || self.shift
    }

    fn has_primary_mod(self) -> bool {
        self.cmd || self.ctrl || self.alt
    }

    fn apply_token(&mut self, token: &str) -> bool {
        match token.to_ascii_lowercase().as_str() {
            "cmd" | "command" | "super" | "mod" => self.cmd = true,
            "ctrl" | "control" => self.ctrl = true,
            "alt" | "opt" | "option" | "meta" => self.alt = true,
            "shift" => self.shift = true,
            _ => return false,
        }
        true
    }

    fn push_parts(self, out: &mut Vec<String>) {
        if self.cmd {
            out.push("cmd".to_owned());
        }
        if self.ctrl {
            out.push("ctrl".to_owned());
        }
        if self.alt {
            out.push("alt".to_owned());
        }
        if self.shift {
            out.push("shift".to_owned());
        }
    }
}

/// Normalizes a key name into Thurm's `[keybindings]` spelling (matching `MainMenu.swift`).
/// Returns `(canonical_key, implied_shift)`.
fn normalize_key_name(raw: &str) -> Option<(String, bool)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.chars().count() == 1 {
        let ch = trimmed.chars().next()?;
        if ch.is_control() {
            return None;
        }
        let named = match ch {
            '+' => Some("plus"),
            '-' => Some("minus"),
            '=' => Some("equal"),
            ',' => Some("comma"),
            '.' => Some("period"),
            '/' => Some("slash"),
            '\\' => Some("backslash"),
            ';' => Some("semicolon"),
            '\'' => Some("quote"),
            '`' => Some("grave"),
            '[' => Some("left_bracket"),
            ']' => Some("right_bracket"),
            ' ' => Some("space"),
            '\t' => Some("tab"),
            _ => None,
        };
        if let Some(n) = named {
            return Some((n.to_owned(), false));
        }
        if ch.is_ascii_uppercase() {
            return Some((ch.to_ascii_lowercase().to_string(), true));
        }
        return Some((ch.to_string(), false));
    }

    let lower = trimmed.to_ascii_lowercase();
    let canonical = match lower.as_str() {
        "plus" | "kp_add" => "plus",
        "minus" | "subtract" | "kp_subtract" => "minus",
        "equal" | "equals" | "kp_equal" => "equal",
        "comma" => "comma",
        "period" | "dot" => "period",
        "slash" => "slash",
        "backslash" => "backslash",
        "semicolon" => "semicolon",
        "quote" | "apostrophe" => "quote",
        "grave" | "grave_accent" | "backtick" | "tilde" => "grave",
        "left_bracket" | "lbracket" | "bracketleft" => "left_bracket",
        "right_bracket" | "rbracket" | "bracketright" => "right_bracket",
        "enter" | "return" | "kp_enter" => "enter",
        "esc" | "escape" => "esc",
        "space" => "space",
        "tab" => "tab",
        "btab" | "backtab" => return Some(("tab".to_owned(), true)),
        "backspace" | "bspace" => "backspace",
        "delete" | "del" | "dc" => "delete",
        "left" | "leftarrow" | "left_arrow" => "left",
        "right" | "rightarrow" | "right_arrow" => "right",
        "up" | "uparrow" | "up_arrow" => "up",
        "down" | "downarrow" | "down_arrow" => "down",
        "pageup" | "page_up" | "ppage" => "page_up",
        "pagedown" | "page_down" | "npage" => "page_down",
        "home" => "home",
        "end" => "end",
        _ => {
            if let Some(n) = lower
                .strip_prefix('f')
                .and_then(|rest| rest.parse::<u8>().ok())
                && (1..=35).contains(&n)
            {
                return Some((format!("f{n}"), false));
            }
            return None;
        }
    };
    Some((canonical.to_owned(), false))
}

fn is_function_key(key: &str) -> bool {
    key.starts_with('f')
        && key.len() > 1
        && key[1..].parse::<u8>().is_ok_and(|n| (1..=35).contains(&n))
}

/// Normalizes a modifier list + key name into a Thurm chord like `"cmd+shift+d"`.
/// Rejects bare printable characters (without `cmd`/`ctrl`/`alt`) so typing in a pane isn't
/// broken.
pub fn normalize_chord_parts(mods: &[&str], raw_key: &str) -> Option<String> {
    let mut mask = ModMask::default();
    for m in mods {
        let m = m.trim();
        if m.is_empty() {
            continue;
        }
        if !mask.apply_token(m) {
            return None;
        }
    }
    let (key, implied_shift) = normalize_key_name(raw_key)?;
    if implied_shift {
        mask.shift = true;
    }
    // Require a primary modifier (`cmd`/`ctrl`/`alt`) unless it is a function key (`f1`..`f35`),
    // or `shift+tab` / `shift+<nav>` where appropriate; never bind bare letters or digits.
    let safe_without_primary = is_function_key(&key)
        || (mask.shift
            && matches!(
                key.as_str(),
                "tab" | "left" | "right" | "up" | "down" | "page_up" | "page_down" | "home" | "end"
            ));
    if !mask.has_primary_mod() && !safe_without_primary {
        return None;
    }
    if !mask.any() && !is_function_key(&key) {
        return None;
    }
    let mut parts = Vec::new();
    mask.push_parts(&mut parts);
    parts.push(key);
    Some(parts.join("+"))
}

/// Whether `spec` is a multi-key leader sequence such as `"ctrl+a>c"`.
pub fn is_key_sequence(spec: &str) -> bool {
    spec.trim()
        .split_once('>')
        .is_some_and(|(before, after)| !before.trim().is_empty() && !after.trim().is_empty())
}

/// Parses a `+`-delimited (or space-delimited) chord such as `"cmd+shift+d"` or `"Ctrl Shift t"`.
pub fn normalize_chord(spec: &str) -> Option<String> {
    let trimmed = spec.trim();
    if trimmed.is_empty() || is_key_sequence(trimmed) {
        return None;
    }
    let tokens: Vec<&str> = if trimmed.contains(char::is_whitespace)
        && !trimmed
            .split_whitespace()
            .any(|w| w.contains('+') && w.len() > 1)
    {
        let raw: Vec<&str> = trimmed.split_whitespace().collect();
        let last_idx = raw.len().saturating_sub(1);
        raw.into_iter()
            .enumerate()
            .filter(|&(idx, tok)| idx == last_idx || tok != "+")
            .map(|(_, tok)| tok)
            .collect()
    } else if trimmed.contains('+') {
        if let Some(prefix) = trimmed.strip_suffix("++") {
            let mut list: Vec<&str> = prefix.split('+').map(str::trim).collect();
            list.push("+");
            return split_and_normalize(&list);
        }
        trimmed.split('+').map(str::trim).collect()
    } else if trimmed.contains('|') {
        trimmed.split('|').map(str::trim).collect()
    } else {
        trimmed.split_whitespace().collect()
    };
    split_and_normalize(&tokens)
}

fn split_and_normalize(tokens: &[&str]) -> Option<String> {
    let (raw_key, mods) = tokens.split_last()?;
    normalize_chord_parts(mods, raw_key)
}

/// Parses a tmux key token such as `"C-S-Left"`, `"M-x"`, `"^A"`, `"F5"`.
pub fn normalize_tmux_key(raw: &str) -> Option<String> {
    let mut s = raw.trim();
    if s.is_empty() {
        return None;
    }
    let mut mods = Vec::new();
    loop {
        if let Some(rest) = s.strip_prefix("C-").or_else(|| s.strip_prefix("c-")) {
            mods.push("ctrl");
            s = rest;
        } else if let Some(rest) = s.strip_prefix("M-").or_else(|| s.strip_prefix("m-")) {
            mods.push("alt");
            s = rest;
        } else if let Some(rest) = s.strip_prefix("S-").or_else(|| s.strip_prefix("s-")) {
            mods.push("shift");
            s = rest;
        } else if let Some(rest) = s.strip_prefix('^')
            && !rest.is_empty()
        {
            mods.push("ctrl");
            s = rest;
        } else {
            break;
        }
    }
    let has_ctrl = mods.contains(&"ctrl");
    let has_shift = mods.contains(&"shift");
    let lowered;
    let key = if has_ctrl && !has_shift && s.len() == 1 && s.chars().all(|c| c.is_ascii_uppercase())
    {
        lowered = s.to_ascii_lowercase();
        lowered.as_str()
    } else {
        s
    };
    normalize_chord_parts(&mods, key)
}

/// Splits a shell command string safely into argv (handling single/double quotes and backslash
/// escapes outside single quotes), rejecting empty commands, unclosed quotes, and control chars.
pub fn split_shell_words(input: &str) -> Result<Vec<String>, String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err("empty command".to_owned());
    }
    if trimmed.chars().any(|c| matches!(c, '\0' | '\n' | '\r')) {
        return Err("command contains forbidden control characters".to_owned());
    }
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_token = false;
    let mut chars = trimmed.chars().peekable();

    while let Some(c) = chars.next() {
        match c {
            ' ' | '\t' => {
                if in_token {
                    out.push(std::mem::take(&mut cur));
                    in_token = false;
                }
            }
            '\'' => {
                in_token = true;
                let mut closed = false;
                for sc in chars.by_ref() {
                    if sc == '\'' {
                        closed = true;
                        break;
                    }
                    cur.push(sc);
                }
                if !closed {
                    return Err("unclosed single quote in command".to_owned());
                }
            }
            '"' => {
                in_token = true;
                let mut closed = false;
                while let Some(dc) = chars.next() {
                    if dc == '"' {
                        closed = true;
                        break;
                    }
                    if dc == '\\'
                        && let Some(&next) = chars.peek()
                        && matches!(next, '"' | '\\' | '$' | '`')
                    {
                        cur.push(next);
                        chars.next();
                        continue;
                    }
                    cur.push(dc);
                }
                if !closed {
                    return Err("unclosed double quote in command".to_owned());
                }
            }
            '\\' => {
                in_token = true;
                if let Some(next) = chars.next() {
                    cur.push(next);
                } else {
                    return Err("trailing backslash in command".to_owned());
                }
            }
            _ => {
                in_token = true;
                cur.push(c);
            }
        }
    }
    if in_token {
        out.push(cur);
    }
    if out.is_empty() {
        return Err("empty command".to_owned());
    }
    Ok(out)
}

pub fn parse_bool_word(raw: &str) -> Option<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "true" | "yes" | "on" | "1" => Some(true),
        "false" | "no" | "off" | "0" => Some(false),
        _ => None,
    }
}

/// Validates a mapped `section.key` and TOML value against Thurm's schema bounds.
pub fn validate_setting(key: &str, value: &toml::Value) -> Result<(), String> {
    let check_f64 = |lo: f64, hi: f64| -> Result<(), String> {
        let v = value
            .as_float()
            .or_else(|| value.as_integer().map(|i| i as f64))
            .ok_or_else(|| format!("{key}: expected number"))?;
        if v.is_finite() && (lo..=hi).contains(&v) {
            Ok(())
        } else {
            Err(format!("{key} = {v} out of range ({lo}..={hi})"))
        }
    };
    let check_u64 = |lo: i64, hi: i64| -> Result<(), String> {
        let v = value
            .as_integer()
            .ok_or_else(|| format!("{key}: expected integer"))?;
        if (lo..=hi).contains(&v) {
            Ok(())
        } else {
            Err(format!("{key} = {v} out of range ({lo}..={hi})"))
        }
    };
    match key {
        "font.family"
        | "font.style"
        | "font.family_bold"
        | "font.family_italic"
        | "font.family_bold_italic"
        | "terminal.term" => {
            let s = value
                .as_str()
                .ok_or_else(|| format!("{key}: expected string"))?;
            if s.trim().is_empty() {
                return Err(format!("{key}: cannot be empty"));
            }
            Ok(())
        }
        "font.size" => check_f64(4.0, 200.0),
        "font.line_height" => check_f64(0.5, 4.0),
        "font.letter_spacing" => check_f64(-20.0, 100.0),
        "font.thicken_strength" => check_u64(0, 255),
        "font.ligatures"
        | "font.thicken"
        | "window.confirm_close"
        | "window.quit_after_last_window"
        | "window.focus_follows_mouse"
        | "window.pinch_to_zoom"
        | "cursor.blink"
        | "colors.bold_is_bright"
        | "terminal.copy_on_select" => {
            value
                .as_bool()
                .ok_or_else(|| format!("{key}: expected boolean"))?;
            Ok(())
        }
        "font.features" | "font.fallback" => {
            let arr = value
                .as_array()
                .ok_or_else(|| format!("{key}: expected array"))?;
            if arr.iter().any(|v| v.as_str().is_none()) {
                return Err(format!("{key}: expected array of strings"));
            }
            Ok(())
        }
        "window.padding_x" | "window.padding_y" => check_f64(0.0, 200.0),
        "window.opacity" | "window.unfocused_split_dim" => check_f64(0.0, 1.0),
        "window.blur" => check_u64(0, 100),
        "window.columns" | "window.rows" => check_u64(1, 1000),
        "window.pane_headers" => match value {
            toml::Value::Boolean(_) => Ok(()),
            toml::Value::String(s) if matches!(s.as_str(), "always" | "hover" | "hidden") => {
                Ok(())
            }
            _ => Err(format!("{key}: invalid pane_headers")),
        },
        "window.toolbar_visibility" => match value.as_str() {
            Some("always" | "hover" | "hidden") => Ok(()),
            _ => Err(format!("{key}: invalid toolbar_visibility")),
        },
        "terminal.terminal_anchor" => match value.as_str() {
            Some("top" | "bottom") => Ok(()),
            _ => Err(format!("{key}: invalid terminal_anchor")),
        },
        "window.option_as_alt" => match value.as_str() {
            Some("none" | "left" | "right" | "both" | "automatic") => Ok(()),
            _ => Err(format!("{key}: invalid option_as_alt")),
        },
        "cursor.style" => match value.as_str() {
            Some("block" | "beam" | "underline") => Ok(()),
            _ => Err(format!("{key}: invalid cursor style")),
        },
        "colors.theme" => {
            let s = value
                .as_str()
                .ok_or_else(|| format!("{key}: expected string"))?;
            if resolve_theme_spec(s).is_some() {
                Ok(())
            } else {
                Err(format!("{key}: unknown theme {s:?}"))
            }
        }
        "colors.foreground"
        | "colors.background"
        | "colors.cursor"
        | "colors.cursor_text"
        | "colors.selection_foreground"
        | "colors.selection_background" => {
            let s = value
                .as_str()
                .ok_or_else(|| format!("{key}: expected color string"))?;
            if parse_color(s).is_some() {
                Ok(())
            } else {
                Err(format!("{key}: invalid color {s:?}"))
            }
        }
        "colors.palette" => {
            let arr = value
                .as_array()
                .ok_or_else(|| format!("{key}: expected array"))?;
            if arr.len() > 16 {
                return Err(format!("{key}: at most 16 palette entries"));
            }
            let mut has_color = false;
            for item in arr {
                let s = item
                    .as_str()
                    .ok_or_else(|| format!("{key}: palette items must be strings"))?;
                if s.is_empty() {
                    continue;
                }
                if parse_color(s).is_none() {
                    return Err(format!("{key}: invalid palette color {s:?}"));
                }
                has_color = true;
            }
            if !has_color {
                return Err(format!("{key}: needs at least one palette color"));
            }
            Ok(())
        }
        "terminal.scrollback" => check_u64(0, 10_000_000),
        "terminal.scroll_multiplier" => check_f64(0.01, 100.0),
        "terminal.osc52" => match value.as_str() {
            Some("disabled" | "copy" | "paste" | "copy-paste") => Ok(()),
            _ => Err(format!("{key}: invalid osc52 mode")),
        },
        "terminal.shell" => {
            let arr = value
                .as_array()
                .ok_or_else(|| format!("{key}: expected argv array"))?;
            if arr.is_empty() || arr.iter().any(|v| v.as_str().is_none_or(str::is_empty)) {
                return Err(format!("{key}: shell argv cannot be empty"));
            }
            Ok(())
        }
        _ => {
            if let Some(env_key) = key.strip_prefix("terminal.env.")
                && !env_key.is_empty()
                && !env_key.contains('=')
                && !env_key.chars().any(|c| matches!(c, '\0' | '\n' | '\r'))
                && value.as_str().is_some()
            {
                return Ok(());
            }
            Err(format!("unsupported target setting {key:?}"))
        }
    }
}
