use super::ParsedMigration;
use crate::migrate::normalize::{is_key_sequence, normalize_chord, parse_bool_word};

pub fn parse(text: &str) -> ParsedMigration {
    let mut out = ParsedMigration::default();
    let mut kitty_mod = "ctrl+shift".to_owned();

    for raw_line in join_continuations(text) {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut parts = line.splitn(2, char::is_whitespace);
        let key = parts.next().unwrap_or("").trim();
        let val = parts.next().unwrap_or("").trim();
        if key.is_empty() {
            continue;
        }

        match key {
            "include" => {
                out.warn(format!(
                    "kitty: referenced include {val:?} is not automatically followed"
                ));
            }
            "kitty_mod" => {
                if !val.is_empty() {
                    kitty_mod = val.to_owned();
                }
            }
            "font_family" => parse_kitty_font(&mut out, val),
            "bold_font" => {
                if val != "auto" && !val.is_empty() {
                    out.set_str("font.family_bold", val);
                }
            }
            "italic_font" => {
                if val != "auto" && !val.is_empty() {
                    out.set_str("font.family_italic", val);
                }
            }
            "bold_italic_font" => {
                if val != "auto" && !val.is_empty() {
                    out.set_str("font.family_bold_italic", val);
                }
            }
            "font_size" => match val.parse::<f64>() {
                Ok(n) => out.set_f64("font.size", n),
                Err(_) => out.warn(format!("kitty: invalid font_size {val:?}")),
            },
            "disable_ligatures" => match val.to_ascii_lowercase().as_str() {
                "always" => out.set_bool("font.ligatures", false),
                "never" => out.set_bool("font.ligatures", true),
                "cursor" => {
                    out.set_bool("font.ligatures", true);
                    out.warn(
                        "kitty: disable_ligatures=cursor mapped to font.ligatures = true"
                            .to_owned(),
                    );
                }
                _ => out.warn(format!("kitty: unknown disable_ligatures {val:?}")),
            },
            "foreground" => out.set_color("colors.foreground", val),
            "background" => out.set_color("colors.background", val),
            "cursor" => {
                if !val.eq_ignore_ascii_case("none") {
                    out.set_color("colors.cursor", val);
                }
            }
            "cursor_text_color" => {
                if !val.eq_ignore_ascii_case("background") {
                    out.set_color("colors.cursor_text", val);
                }
            }
            "selection_foreground" => {
                if !val.eq_ignore_ascii_case("none") {
                    out.set_color("colors.selection_foreground", val);
                }
            }
            "selection_background" => {
                if !val.eq_ignore_ascii_case("none") {
                    out.set_color("colors.selection_background", val);
                }
            }
            _ if key.starts_with("color") => {
                if let Ok(idx) = key["color".len()..].parse::<usize>()
                    && idx < 16
                {
                    out.set_palette_color(idx, val);
                }
            }
            "background_opacity" => match val.parse::<f64>() {
                Ok(n) => out.set_f64("window.opacity", n),
                Err(_) => out.warn(format!("kitty: invalid background_opacity {val:?}")),
            },
            "background_blur" => {
                if let Ok(n) = val.parse::<i64>() {
                    out.set_i64("window.blur", n.clamp(0, 100));
                }
            }
            "window_padding_width" => parse_padding(&mut out, val),
            "initial_window_width" => {
                if let Some(cols) = val
                    .strip_suffix('c')
                    .and_then(|s| s.trim().parse::<i64>().ok())
                {
                    out.set_i64("window.columns", cols);
                }
            }
            "initial_window_height" => {
                if let Some(rows) = val
                    .strip_suffix('c')
                    .and_then(|s| s.trim().parse::<i64>().ok())
                {
                    out.set_i64("window.rows", rows);
                }
            }
            "macos_option_as_alt" => match val.to_ascii_lowercase().as_str() {
                "yes" | "true" | "both" => out.set_str("window.option_as_alt", "both"),
                "no" | "false" | "none" => out.set_str("window.option_as_alt", "none"),
                "left" => out.set_str("window.option_as_alt", "left"),
                "right" => out.set_str("window.option_as_alt", "right"),
                _ => out.warn(format!("kitty: unknown macos_option_as_alt {val:?}")),
            },
            "macos_quit_when_last_window_closed" => {
                if let Some(b) = parse_bool_word(val) {
                    out.set_bool("window.quit_after_last_window", b);
                }
            }
            "confirm_os_window_close" => {
                if let Ok(n) = val.parse::<i64>() {
                    out.set_bool("window.confirm_close", n != 0);
                }
            }
            "inactive_text_alpha" => {
                if let Ok(alpha) = val.parse::<f64>()
                    && (0.0..=1.0).contains(&alpha)
                {
                    let dim = ((1.0 - alpha) * 1000.0).round() / 1000.0;
                    out.set_f64("window.unfocused_split_dim", dim);
                }
            }
            "cursor_shape" => match val.to_ascii_lowercase().as_str() {
                "block" => out.set_str("cursor.style", "block"),
                "beam" => out.set_str("cursor.style", "beam"),
                "underline" => out.set_str("cursor.style", "underline"),
                _ => out.warn(format!("kitty: unknown cursor_shape {val:?}")),
            },
            "cursor_blink_interval" => {
                if let Ok(n) = val.split_whitespace().next().unwrap_or("").parse::<f64>() {
                    out.set_bool("cursor.blink", n != 0.0);
                }
            }
            "scrollback_lines" => match val.parse::<i64>() {
                Ok(n) if n < 0 => {
                    out.set_i64("terminal.scrollback", 10_000_000);
                    out.warn(
                        "kitty: negative scrollback_lines (unlimited) clamped to 10000000"
                            .to_owned(),
                    );
                }
                Ok(n) => out.set_i64("terminal.scrollback", n),
                Err(_) => out.warn(format!("kitty: invalid scrollback_lines {val:?}")),
            },
            "copy_on_select" => match val.to_ascii_lowercase().as_str() {
                "yes" | "true" | "clipboard" => out.set_bool("terminal.copy_on_select", true),
                "no" | "false" => out.set_bool("terminal.copy_on_select", false),
                _ => out.warn(format!("kitty: unknown copy_on_select {val:?}")),
            },
            "shell" => {
                if val != "." && !val.is_empty() {
                    out.set_shell_cmd(val);
                }
            }
            "term" => {
                if !val.is_empty() {
                    out.set_str("terminal.term", val);
                }
            }
            "wheel_scroll_multiplier" => {
                if let Ok(n) = val.parse::<f64>() {
                    out.set_f64("terminal.scroll_multiplier", n);
                }
            }
            "map" => parse_map(&mut out, &kitty_mod, val),
            _ => {}
        }
    }

    out
}

fn join_continuations(text: &str) -> Vec<String> {
    // Kitty continues a logical line when the *next* line starts with `\`
    // (after optional leading whitespace), not with a trailing `\`.
    let mut lines: Vec<String> = Vec::new();
    for raw in text.lines() {
        let trimmed_start = raw.trim_start();
        if let Some(rest) = trimmed_start.strip_prefix('\\')
            && let Some(prev) = lines.last_mut()
            && !prev.trim_start().starts_with('#')
        {
            if !prev.ends_with(char::is_whitespace) && !rest.starts_with(char::is_whitespace) {
                prev.push(' ');
            }
            prev.push_str(rest);
            continue;
        }
        lines.push(raw.to_owned());
    }
    lines
}

fn parse_kitty_font(out: &mut ParsedMigration, val: &str) {
    if val.contains("family=") {
        if let Some(idx) = val.find("family=") {
            let rest = &val[idx + "family=".len()..];
            let fam = if let Some(quoted) = rest.strip_prefix('"') {
                quoted.split('"').next().unwrap_or("")
            } else {
                rest.split_whitespace().next().unwrap_or("")
            };
            if !fam.is_empty() {
                out.set_str("font.family", fam);
            }
        }
        return;
    }
    if val != "auto" && !val.is_empty() {
        out.set_str("font.family", val);
    }
}

fn parse_padding(out: &mut ParsedMigration, raw: &str) {
    let nums: Vec<f64> = raw
        .split_whitespace()
        .filter_map(|p| p.parse::<f64>().ok())
        .collect();
    match nums.as_slice() {
        [all] => {
            out.set_f64("window.padding_x", *all);
            out.set_f64("window.padding_y", *all);
        }
        [vert, horiz] => {
            out.set_f64("window.padding_y", *vert);
            out.set_f64("window.padding_x", *horiz);
        }
        [top, right, bottom, left] => {
            out.set_f64("window.padding_x", (left + right) / 2.0);
            out.set_f64("window.padding_y", (top + bottom) / 2.0);
        }
        _ => out.warn(format!("kitty: invalid window_padding_width {raw:?}")),
    }
}

fn parse_map(out: &mut ParsedMigration, kitty_mod: &str, raw: &str) {
    let mut parts = raw.splitn(2, char::is_whitespace);
    let raw_key = parts.next().unwrap_or("").trim();
    let action = parts.next().unwrap_or("").trim();
    if raw_key.is_empty() || action.is_empty() {
        return;
    }
    if is_key_sequence(raw_key) {
        out.warn(format!(
            "kitty: multi-key map {raw_key:?} cannot be represented as a single Thurm chord"
        ));
        return;
    }
    let expanded = raw_key.replace("kitty_mod", kitty_mod);
    let Some(chord) = normalize_chord(&expanded) else {
        out.warn(format!("kitty: unsupported map trigger {raw_key:?}"));
        return;
    };
    let Some(mapped) = map_kitty_action(action) else {
        out.warn(format!("kitty: unmapped map action {action:?} for {chord}"));
        return;
    };
    out.add_keybinding(&chord, mapped);
}

fn map_kitty_action(action: &str) -> Option<&'static str> {
    let words: Vec<&str> = action.split_whitespace().collect();
    let cmd = *words.first()?;
    match cmd {
        "new_tab" | "new_tab_with_cwd" => Some("new_tab"),
        "new_os_window" | "new_os_window_with_cwd" => Some("new_workspace"),
        "close_window" => Some("close_pane"),
        "close_tab" => Some("close_tab"),
        "next_tab" => Some("next_tab"),
        "previous_tab" => Some("previous_tab"),
        "goto_tab" => match *words.get(1)? {
            "1" => Some("select_tab_1"),
            "2" => Some("select_tab_2"),
            "3" => Some("select_tab_3"),
            "4" => Some("select_tab_4"),
            "5" => Some("select_tab_5"),
            "6" => Some("select_tab_6"),
            "7" => Some("select_tab_7"),
            "8" => Some("select_tab_8"),
            "9" | "-1" => Some("select_last_tab"),
            _ => None,
        },
        "launch" => {
            if words.iter().any(|w| w.contains("--location=vsplit")) {
                Some("split_right")
            } else if words.iter().any(|w| w.contains("--location=hsplit")) {
                Some("split_down")
            } else {
                None
            }
        }
        "neighboring_window" => match *words.get(1)? {
            "left" => Some("focus_left"),
            "right" => Some("focus_right"),
            "up" | "top" => Some("focus_up"),
            "down" | "bottom" => Some("focus_down"),
            _ => None,
        },
        "move_window" => match *words.get(1)? {
            "left" => Some("move_pane_left"),
            "right" => Some("move_pane_right"),
            "up" | "top" => Some("move_pane_up"),
            "down" | "bottom" => Some("move_pane_down"),
            _ => None,
        },
        "resize_window" => match *words.get(1)? {
            "narrower" => Some("resize_left"),
            "wider" => Some("resize_right"),
            "taller" => Some("resize_up"),
            "shorter" => Some("resize_down"),
            _ => None,
        },
        "toggle_layout" if words.get(1) == Some(&"stack") => Some("zoom_split"),
        "copy_to_clipboard" => Some("copy"),
        "paste_from_clipboard" => Some("paste"),
        "clear_terminal" => match *words.get(1).unwrap_or(&"") {
            "scrollback" | "scroll" => Some("clear_scrollback"),
            "reset" | "to_cursor" | "screen" => Some("clear_screen"),
            _ => None,
        },
        "change_font_size" => {
            let delta = *words.get(2).or_else(|| words.get(1))?;
            if delta == "0" {
                Some("reset_font_size")
            } else if delta.starts_with('+') {
                Some("increase_font_size")
            } else if delta.starts_with('-') {
                Some("decrease_font_size")
            } else {
                None
            }
        }
        "load_config_file" => Some("reload_config"),
        "edit_config_file" => Some("open_config"),
        "toggle_fullscreen" => Some("toggle_fullscreen"),
        "quit" => Some("quit"),
        "no_op" | "discard_event" => Some("none"),
        _ => None,
    }
}
