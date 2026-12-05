use super::ParsedMigration;
use crate::migrate::normalize::{is_key_sequence, normalize_chord, parse_bool_word};

pub fn parse(text: &str) -> ParsedMigration {
    let mut out = ParsedMigration::default();
    let mut font_families = Vec::new();
    let mut font_features = Vec::new();

    for (line_no, raw_line) in text.lines().enumerate() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((raw_key, raw_val)) = line.split_once('=') else {
            out.warn(format!(
                "ghostty line {}: expected `key = value`",
                line_no + 1
            ));
            continue;
        };
        let key = raw_key.trim();
        let val = unquote(raw_val.trim());

        match key {
            "font-family" => {
                if !val.is_empty() {
                    font_families.push(val.to_owned());
                }
            }
            "font-style" => {
                if !val.is_empty() {
                    out.set_str("font.style", val);
                }
            }
            "font-family-bold" => {
                if !val.is_empty() {
                    out.set_str("font.family_bold", val);
                }
            }
            "font-family-italic" => {
                if !val.is_empty() {
                    out.set_str("font.family_italic", val);
                }
            }
            "font-family-bold-italic" => {
                if !val.is_empty() {
                    out.set_str("font.family_bold_italic", val);
                }
            }
            "font-size" => match val.parse::<f64>() {
                Ok(n) => out.set_f64("font.size", n),
                Err(_) => out.warn(format!("ghostty: invalid font-size {val:?}")),
            },
            "font-feature" => {
                if !val.is_empty() {
                    font_features.push(val.to_owned());
                }
            }
            "font-thicken" => {
                if let Some(b) = parse_bool_word(val) {
                    out.set_bool("font.thicken", b);
                }
            }
            "font-thicken-strength" => {
                if let Ok(n) = val.parse::<i64>() {
                    out.set_i64("font.thicken_strength", n);
                }
            }
            "theme" => {
                if !val.is_empty() {
                    out.set_theme(val);
                }
            }
            "background" => out.set_color("colors.background", val),
            "foreground" => out.set_color("colors.foreground", val),
            "cursor-color" => out.set_color("colors.cursor", val),
            "cursor-text" => out.set_color("colors.cursor_text", val),
            "selection-background" => out.set_color("colors.selection_background", val),
            "selection-foreground" => out.set_color("colors.selection_foreground", val),
            "palette" => {
                if let Some((idx_raw, color_raw)) = val.split_once('=') {
                    if let Ok(idx) = idx_raw.trim().parse::<usize>() {
                        if idx < 16 {
                            out.set_palette_color(idx, color_raw);
                        } else {
                            out.warn(format!("ghostty: palette index {idx} > 15 ignored"));
                        }
                    } else {
                        out.warn(format!("ghostty: invalid palette entry {val:?}"));
                    }
                } else {
                    out.warn(format!("ghostty: invalid palette entry {val:?}"));
                }
            }
            "bold-is-bright" => {
                if let Some(b) = parse_bool_word(val) {
                    out.set_bool("colors.bold_is_bright", b);
                }
            }
            "background-opacity" => match val.parse::<f64>() {
                Ok(n) => out.set_f64("window.opacity", n),
                Err(_) => out.warn(format!("ghostty: invalid background-opacity {val:?}")),
            },
            "background-blur" | "background-blur-radius" => {
                if let Ok(n) = val.parse::<i64>() {
                    out.set_i64("window.blur", n.clamp(0, 100));
                } else if let Some(b) = parse_bool_word(val) {
                    out.set_i64("window.blur", if b { 20 } else { 0 });
                }
            }
            "window-padding-x" => parse_padding(&mut out, "window.padding_x", val),
            "window-padding-y" => parse_padding(&mut out, "window.padding_y", val),
            "window-width" => {
                if let Ok(n) = val.parse::<i64>() {
                    out.set_i64("window.columns", n);
                }
            }
            "window-height" => {
                if let Ok(n) = val.parse::<i64>() {
                    out.set_i64("window.rows", n);
                }
            }
            "macos-option-as-alt" => {
                let mapped = match val.to_ascii_lowercase().as_str() {
                    "true" | "yes" | "both" => Some("both"),
                    "false" | "no" | "none" => Some("none"),
                    "left" => Some("left"),
                    "right" => Some("right"),
                    _ => None,
                };
                match mapped {
                    Some(v) => out.set_str("window.option_as_alt", v),
                    None => out.warn(format!("ghostty: unknown macos-option-as-alt {val:?}")),
                }
            }
            "confirm-close-surface" => match val.to_ascii_lowercase().as_str() {
                "true" | "yes" | "always" => out.set_bool("window.confirm_close", true),
                "false" | "no" => out.set_bool("window.confirm_close", false),
                _ => out.warn(format!("ghostty: unknown confirm-close-surface {val:?}")),
            },
            "quit-after-last-window-closed" => {
                if let Some(b) = parse_bool_word(val) {
                    out.set_bool("window.quit_after_last_window", b);
                }
            }
            "unfocused-split-opacity" => {
                if let Ok(op) = val.parse::<f64>()
                    && (0.0..=1.0).contains(&op)
                {
                    let dim = ((1.0 - op) * 1000.0).round() / 1000.0;
                    out.set_f64("window.unfocused_split_dim", dim);
                }
            }
            "cursor-style" => match val.to_ascii_lowercase().as_str() {
                "block" => out.set_str("cursor.style", "block"),
                "bar" | "beam" => out.set_str("cursor.style", "beam"),
                "underline" => out.set_str("cursor.style", "underline"),
                "block_hollow" => {
                    out.set_str("cursor.style", "block");
                    out.warn("ghostty: cursor-style = block_hollow mapped to \"block\"".to_owned());
                }
                _ => out.warn(format!("ghostty: unknown cursor-style {val:?}")),
            },
            "cursor-style-blink" => {
                if let Some(b) = parse_bool_word(val) {
                    out.set_bool("cursor.blink", b);
                }
            }
            "scrollback-limit" => match val.parse::<i64>() {
                Ok(n) if n < 0 => {
                    out.warn(format!("ghostty: negative scrollback-limit {n} skipped"));
                }
                Ok(n) if n > 100_000 => {
                    let approx_lines = (n / 100).clamp(1, 10_000_000);
                    out.warn(format!(
                        "ghostty: scrollback-limit is measured in bytes ({n}); approximated as {approx_lines} lines in Thurm"
                    ));
                    out.set_i64("terminal.scrollback", approx_lines);
                }
                Ok(n) => {
                    out.set_i64("terminal.scrollback", n.clamp(0, 10_000_000));
                }
                Err(_) => out.warn(format!("ghostty: invalid scrollback-limit {val:?}")),
            },
            "copy-on-select" => match val.to_ascii_lowercase().as_str() {
                "true" | "yes" | "clipboard" => out.set_bool("terminal.copy_on_select", true),
                "false" | "no" => out.set_bool("terminal.copy_on_select", false),
                _ => out.warn(format!("ghostty: unknown copy-on-select {val:?}")),
            },
            "command" => out.set_shell_cmd(val),
            "term" => {
                if !val.is_empty() {
                    out.set_str("terminal.term", val);
                }
            }
            "keybind" => parse_keybind(&mut out, val),
            "config-file" => {
                out.warn(format!(
                    "ghostty: referenced config-file {val:?} is not automatically included"
                ));
            }
            _ => {}
        }
    }

    if let Some(primary) = font_families.first() {
        out.set_str("font.family", primary);
        if font_families.len() > 1 {
            out.set_str_list("font.fallback", font_families[1..].to_vec());
        }
    }
    if !font_features.is_empty() {
        out.set_str_list("font.features", font_features);
    }

    out
}

fn unquote(s: &str) -> &str {
    if s.len() >= 2
        && ((s.starts_with('"') && s.ends_with('"')) || (s.starts_with('\'') && s.ends_with('\'')))
    {
        &s[1..s.len() - 1]
    } else {
        s
    }
}

fn parse_padding(out: &mut ParsedMigration, key: &str, raw: &str) {
    let part = raw.split(',').next().unwrap_or(raw).trim();
    match part.parse::<f64>() {
        Ok(n) => out.set_f64(key, n),
        Err(_) => out.warn(format!("ghostty: invalid padding {raw:?} for {key}")),
    }
}

fn parse_keybind(out: &mut ParsedMigration, raw: &str) {
    if raw == "clear" {
        out.warn("ghostty: `keybind = clear` has no direct equivalent; Thurm keeps default menu bindings unless individually set to \"none\"".to_owned());
        return;
    }
    let Some((raw_trigger, raw_action)) = raw.split_once('=') else {
        out.warn(format!("ghostty: invalid keybind {raw:?}"));
        return;
    };
    let mut trigger = raw_trigger.trim();
    loop {
        let mut stripped_any = false;
        for prefix in ["global:", "all:", "unconsumed:", "performable:", "local:"] {
            if let Some(rest) = trigger.strip_prefix(prefix) {
                if prefix == "global:" {
                    out.warn(format!(
                        "ghostty: global prefix stripped from keybind {raw_trigger:?}"
                    ));
                }
                trigger = rest;
                stripped_any = true;
                break;
            }
        }
        if !stripped_any {
            break;
        }
    }
    if is_key_sequence(trigger) {
        out.warn(format!(
            "ghostty: key sequence {trigger:?} cannot be represented as a single Thurm chord"
        ));
        return;
    }
    let Some(chord) = normalize_chord(trigger) else {
        out.warn(format!("ghostty: unsupported keybind trigger {trigger:?}"));
        return;
    };
    let action_str = raw_action.trim();
    let Some(thurm_action) = map_ghostty_action(action_str) else {
        out.warn(format!(
            "ghostty: unmapped keybind action {action_str:?} for {chord}"
        ));
        return;
    };
    out.add_keybinding(&chord, thurm_action);
}

fn map_ghostty_action(action: &str) -> Option<&'static str> {
    let (name, arg) = action
        .split_once(':')
        .map_or((action, ""), |(a, b)| (a.trim(), b.trim()));
    match name {
        "new_tab" => Some("new_tab"),
        "new_window" => Some("new_workspace"),
        "new_split" => match arg {
            "right" => Some("split_right"),
            "down" => Some("split_down"),
            _ => None,
        },
        "close_surface" => Some("close_pane"),
        "close_tab" => Some("close_tab"),
        "toggle_split_zoom" => Some("zoom_split"),
        "equalize_splits" => Some("equalize_splits"),
        "goto_split" => match arg {
            "left" => Some("focus_left"),
            "right" => Some("focus_right"),
            "up" | "top" => Some("focus_up"),
            "down" | "bottom" => Some("focus_down"),
            _ => None,
        },
        "resize_split" => {
            let dir = arg.split(',').next().unwrap_or("").trim();
            match dir {
                "left" => Some("resize_left"),
                "right" => Some("resize_right"),
                "up" => Some("resize_up"),
                "down" => Some("resize_down"),
                _ => None,
            }
        }
        "previous_tab" => Some("previous_tab"),
        "next_tab" => Some("next_tab"),
        "goto_tab" => match arg {
            "1" => Some("select_tab_1"),
            "2" => Some("select_tab_2"),
            "3" => Some("select_tab_3"),
            "4" => Some("select_tab_4"),
            "5" => Some("select_tab_5"),
            "6" => Some("select_tab_6"),
            "7" => Some("select_tab_7"),
            "8" => Some("select_tab_8"),
            "9" => Some("select_last_tab"),
            _ => None,
        },
        "last_tab" => Some("select_last_tab"),
        "increase_font_size" => Some("increase_font_size"),
        "decrease_font_size" => Some("decrease_font_size"),
        "reset_font_size" => Some("reset_font_size"),
        "copy_to_clipboard" => Some("copy"),
        "paste_from_clipboard" => Some("paste"),
        "select_all" => Some("select_all"),
        "clear_screen" => Some("clear_screen"),
        "reload_config" => Some("reload_config"),
        "open_config" => Some("open_config"),
        "quit" => Some("quit"),
        "toggle_fullscreen" => Some("toggle_fullscreen"),
        "toggle_quick_terminal" => Some("quick_terminal"),
        "toggle_command_palette" => Some("command_palette"),
        "start_search" => Some("find"),
        "search" => match arg {
            "next" => Some("find_next"),
            "previous" => Some("find_previous"),
            _ => None,
        },
        "unbind" | "ignore" => Some("none"),
        _ => None,
    }
}
