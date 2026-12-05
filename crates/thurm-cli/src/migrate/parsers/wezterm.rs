use super::ParsedMigration;
use crate::migrate::normalize::normalize_chord_parts;

/// Strictly static WezTerm `.wezterm.lua` parser — NEVER executes `lua` or `wezterm`.
pub fn parse(text: &str) -> ParsedMigration {
    let mut out = ParsedMigration::default();
    let stripped = strip_lua_comments(text);

    let mut left_alt_composed: Option<bool> = None;
    let mut right_alt_composed: Option<bool> = None;

    // Collect `config.<field> = <expr>` and top-level `return { <field> = <expr>, ... }` entries.
    let assignments = extract_assignments(&stripped);

    for (field, expr) in assignments {
        let val = expr.trim();
        match field.as_str() {
            "font" => parse_font_expr(&mut out, val),
            "font_size" => {
                if let Some(n) = parse_lua_number(val) {
                    out.set_f64("font.size", n);
                }
            }
            "line_height" => {
                if let Some(n) = parse_lua_number(val) {
                    out.set_f64("font.line_height", n);
                }
            }
            "harfbuzz_features" => {
                let items = parse_lua_string_array(val);
                if items.iter().any(|f| f == "calt=0" || f == "liga=0") {
                    out.set_bool("font.ligatures", false);
                }
            }
            "color_scheme" => {
                if let Some(s) = parse_lua_string(val) {
                    out.set_theme(&s);
                }
            }
            "colors" => parse_colors_table(&mut out, val),
            "window_background_opacity" => {
                if let Some(n) = parse_lua_number(val) {
                    out.set_f64("window.opacity", n);
                }
            }
            "macos_window_background_blur" => {
                if let Some(n) = parse_lua_number(val) {
                    out.set_i64("window.blur", (n.round() as i64).clamp(0, 100));
                }
            }
            "default_cursor_style" => {
                if let Some(s) = parse_lua_string(val) {
                    match s.as_str() {
                        "SteadyBlock" => {
                            out.set_str("cursor.style", "block");
                            out.set_bool("cursor.blink", false);
                        }
                        "BlinkingBlock" => {
                            out.set_str("cursor.style", "block");
                            out.set_bool("cursor.blink", true);
                        }
                        "SteadyBar" => {
                            out.set_str("cursor.style", "beam");
                            out.set_bool("cursor.blink", false);
                        }
                        "BlinkingBar" => {
                            out.set_str("cursor.style", "beam");
                            out.set_bool("cursor.blink", true);
                        }
                        "SteadyUnderline" => {
                            out.set_str("cursor.style", "underline");
                            out.set_bool("cursor.blink", false);
                        }
                        "BlinkingUnderline" => {
                            out.set_str("cursor.style", "underline");
                            out.set_bool("cursor.blink", true);
                        }
                        _ => out.warn(format!("wezterm: unknown default_cursor_style {s:?}")),
                    }
                }
            }
            "scrollback_lines" => {
                if let Some(n) = parse_lua_number(val) {
                    out.set_i64("terminal.scrollback", n.round() as i64);
                }
            }
            "initial_cols" => {
                if let Some(n) = parse_lua_number(val) {
                    out.set_i64("window.columns", n.round() as i64);
                }
            }
            "initial_rows" => {
                if let Some(n) = parse_lua_number(val) {
                    out.set_i64("window.rows", n.round() as i64);
                }
            }
            "window_padding" => parse_window_padding(&mut out, val),
            "send_composed_key_when_left_alt_is_pressed" => {
                left_alt_composed = parse_lua_bool(val);
            }
            "send_composed_key_when_right_alt_is_pressed" => {
                right_alt_composed = parse_lua_bool(val);
            }
            "window_close_confirmation" => {
                if let Some(s) = parse_lua_string(val) {
                    match s.as_str() {
                        "NeverPrompt" => out.set_bool("window.confirm_close", false),
                        "AlwaysPrompt" => out.set_bool("window.confirm_close", true),
                        _ => {}
                    }
                }
            }
            "inactive_pane_hsb" => {
                let fields = parse_lua_table_kv(val);
                if let Some(b) = fields.get("brightness").and_then(|v| parse_lua_number(v))
                    && (0.0..=1.0).contains(&b)
                {
                    let dim = ((1.0 - b) * 1000.0).round() / 1000.0;
                    out.set_f64("window.unfocused_split_dim", dim);
                }
            }
            "default_prog" => {
                let argv = parse_lua_string_array(val);
                if !argv.is_empty() {
                    out.set_str_list("terminal.shell", argv);
                }
            }
            "term" => {
                if let Some(s) = parse_lua_string(val) {
                    out.set_str("terminal.term", s);
                }
            }
            "keys" => parse_keys_array(&mut out, val),
            _ => {}
        }
    }

    match (left_alt_composed, right_alt_composed) {
        (Some(false), Some(false)) => out.set_str("window.option_as_alt", "both"),
        (Some(false), Some(true)) | (Some(false), None) => {
            out.set_str("window.option_as_alt", "left")
        }
        (Some(true), Some(false)) | (None, Some(false)) => {
            out.set_str("window.option_as_alt", "right")
        }
        (Some(true), Some(true)) => out.set_str("window.option_as_alt", "none"),
        (Some(true), None) | (None, Some(true)) | (None, None) => {}
    }

    out
}

fn strip_lua_comments(src: &str) -> String {
    let bytes = src.as_bytes();
    let mut out = String::with_capacity(src.len());
    let mut i = 0;

    while i < bytes.len() {
        // String literals `'...'` or `"..."`
        if bytes[i] == b'\'' || bytes[i] == b'"' {
            let quote = bytes[i];
            let start = i;
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'\\' && i + 1 < bytes.len() {
                    i += 2;
                    continue;
                }
                if bytes[i] == quote {
                    i += 1;
                    break;
                }
                i += 1;
            }
            out.push_str(&src[start..i]);
            continue;
        }
        // Long string `[[...]]`
        if bytes[i..].starts_with(b"[[") {
            if let Some(end) = src[i + 2..].find("]]") {
                out.push_str(&src[i..i + 2 + end + 2]);
                i += 2 + end + 2;
            } else {
                out.push_str(&src[i..]);
                break;
            }
            continue;
        }
        // Block comment `--[[ ... ]]`
        if bytes[i..].starts_with(b"--[[") {
            if let Some(end) = src[i + 4..].find("]]") {
                i += 4 + end + 2;
            } else {
                break;
            }
            continue;
        }
        // Line comment `-- ...`
        if bytes[i..].starts_with(b"--") {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        let ch = src[i..].chars().next().expect("valid utf8 boundary");
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Extracts `(field_name, rhs_expression)` from `<var>.<field> = <expr>` and `return { ... }`.
fn extract_assignments(src: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let bytes = src.as_bytes();
    let mut i = 0;

    while i < bytes.len() {
        skip_ws(src, &mut i);
        if i >= bytes.len() {
            break;
        }
        // Check for `return { ... }`
        if src[i..].starts_with("return")
            && src[i + 6..]
                .chars()
                .next()
                .is_some_and(|c| c.is_whitespace() || c == '{')
        {
            let mut j = i + 6;
            skip_ws(src, &mut j);
            if j < bytes.len()
                && bytes[j] == b'{'
                && let Some((inner, next)) = read_balanced(src, j, b'{', b'}')
            {
                out.extend(parse_lua_table_kv_ordered(inner));
                i = next;
                continue;
            }
        }
        // Look for `<ident>.<field> = <expr>`
        if let Some((ident, after_ident)) = read_ident(src, i) {
            let mut j = after_ident;
            if j < bytes.len() && bytes[j] == b'.' && ident != "wezterm" {
                j += 1;
                if let Some((field, after_field)) = read_ident(src, j) {
                    let mut k = after_field;
                    skip_ws(src, &mut k);
                    if k < bytes.len() && bytes[k] == b'=' && !src[k..].starts_with("==") {
                        k += 1;
                        let (expr, next) = read_lua_expr(src, k);
                        out.push((field.to_owned(), expr.to_owned()));
                        i = next;
                        continue;
                    }
                }
            }
        }
        // Advance past current character/string safely.
        if bytes[i] == b'\'' || bytes[i] == b'"' {
            i = skip_quoted(src, i);
        } else if src[i..].starts_with("[[") {
            i = src[i + 2..].find("]]").map_or(bytes.len(), |e| i + 4 + e);
        } else {
            let ch = src[i..].chars().next().expect("utf8");
            i += ch.len_utf8();
        }
    }
    out
}

fn skip_ws(src: &str, i: &mut usize) {
    while *i < src.len() {
        let ch = src[*i..].chars().next().expect("utf8");
        if ch.is_whitespace() {
            *i += ch.len_utf8();
        } else {
            break;
        }
    }
}

fn read_ident(src: &str, start: usize) -> Option<(&str, usize)> {
    let mut i = start;
    let first = src[i..].chars().next()?;
    if !(first.is_ascii_alphabetic() || first == '_') {
        return None;
    }
    i += 1;
    while i < src.len() {
        let b = src.as_bytes()[i];
        if b.is_ascii_alphanumeric() || b == b'_' {
            i += 1;
        } else {
            break;
        }
    }
    Some((&src[start..i], i))
}

fn skip_quoted(src: &str, start: usize) -> usize {
    let bytes = src.as_bytes();
    let quote = bytes[start];
    let mut i = start + 1;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            i += 2;
            continue;
        }
        if bytes[i] == quote {
            return i + 1;
        }
        i += 1;
    }
    bytes.len()
}

fn read_balanced(src: &str, start: usize, open: u8, close: u8) -> Option<(&str, usize)> {
    let bytes = src.as_bytes();
    if bytes.get(start) != Some(&open) {
        return None;
    }
    let mut depth = 0usize;
    let mut i = start;
    while i < bytes.len() {
        if bytes[i] == b'\'' || bytes[i] == b'"' {
            i = skip_quoted(src, i);
            continue;
        }
        if bytes[i] == open {
            depth += 1;
        } else if bytes[i] == close {
            depth -= 1;
            if depth == 0 {
                return Some((&src[start + 1..i], i + 1));
            }
        }
        i += 1;
    }
    None
}

fn read_lua_expr(src: &str, start: usize) -> (&str, usize) {
    let bytes = src.as_bytes();
    let mut i = start;
    let mut brace_depth = 0usize;
    let mut paren_depth = 0usize;
    let mut seen_non_ws = false;

    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\'' || b == b'"' {
            seen_non_ws = true;
            i = skip_quoted(src, i);
            continue;
        }
        if b == b'{' {
            seen_non_ws = true;
            brace_depth += 1;
        } else if b == b'}' {
            if brace_depth == 0 {
                break;
            }
            brace_depth -= 1;
        } else if b == b'(' {
            seen_non_ws = true;
            paren_depth += 1;
        } else if b == b')' {
            if paren_depth == 0 {
                break;
            }
            paren_depth -= 1;
        } else if brace_depth == 0 && paren_depth == 0 {
            if b == b';' {
                let end = i;
                i += 1;
                return (src[start..end].trim(), i);
            }
            if b == b'\n' && seen_non_ws {
                // Check if expression ended cleanly (doesn't end with an operator or `,`).
                let so_far = src[start..i].trim_end();
                if !so_far.ends_with(',') && !so_far.ends_with('=') && !so_far.ends_with('.') {
                    return (src[start..i].trim(), i + 1);
                }
            }
            if !b.is_ascii_whitespace() {
                seen_non_ws = true;
            }
        }
        let ch = src[i..].chars().next().expect("utf8");
        i += ch.len_utf8();
    }
    (src[start..i].trim(), i)
}

fn parse_lua_table_kv(expr: &str) -> std::collections::BTreeMap<String, String> {
    parse_lua_table_kv_ordered(expr).into_iter().collect()
}

fn parse_lua_table_kv_ordered(expr: &str) -> Vec<(String, String)> {
    let inner = expr
        .trim()
        .strip_prefix('{')
        .and_then(|s| s.strip_suffix('}'))
        .unwrap_or(expr.trim());
    let mut out = Vec::new();
    for entry in split_top_level(inner, ',') {
        let entry = entry.trim();
        if entry.is_empty() {
            continue;
        }
        if let Some((k, v)) = split_top_level_once(entry, '=') {
            let key = k
                .trim()
                .trim_start_matches('[')
                .trim_end_matches(']')
                .trim()
                .trim_matches('"')
                .trim_matches('\'');
            if !key.is_empty() {
                out.push((key.to_owned(), v.trim().to_owned()));
            }
        }
    }
    out
}

fn split_top_level(src: &str, sep: char) -> Vec<&str> {
    let bytes = src.as_bytes();
    let mut out = Vec::new();
    let mut start = 0;
    let mut i = 0;
    let mut brace = 0usize;
    let mut paren = 0usize;
    let mut bracket = 0usize;

    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\'' || b == b'"' {
            i = skip_quoted(src, i);
            continue;
        }
        match b {
            b'{' => brace += 1,
            b'}' => brace = brace.saturating_sub(1),
            b'(' => paren += 1,
            b')' => paren = paren.saturating_sub(1),
            b'[' => bracket += 1,
            b']' => bracket = bracket.saturating_sub(1),
            _ if b == sep as u8 && brace == 0 && paren == 0 && bracket == 0 => {
                out.push(&src[start..i]);
                start = i + 1;
            }
            _ => {}
        }
        let ch = src[i..].chars().next().expect("utf8");
        i += ch.len_utf8();
    }
    if start <= src.len() {
        out.push(&src[start..]);
    }
    out
}

fn split_top_level_once(src: &str, sep: char) -> Option<(&str, &str)> {
    let bytes = src.as_bytes();
    let mut i = 0;
    let mut brace = 0usize;
    let mut paren = 0usize;
    let mut bracket = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\'' || b == b'"' {
            i = skip_quoted(src, i);
            continue;
        }
        match b {
            b'{' => brace += 1,
            b'}' => brace = brace.saturating_sub(1),
            b'(' => paren += 1,
            b')' => paren = paren.saturating_sub(1),
            b'[' => bracket += 1,
            b']' => bracket = bracket.saturating_sub(1),
            _ if b == sep as u8 && brace == 0 && paren == 0 && bracket == 0 => {
                return Some((&src[..i], &src[i + 1..]));
            }
            _ => {}
        }
        let ch = src[i..].chars().next().expect("utf8");
        i += ch.len_utf8();
    }
    None
}

fn parse_lua_string(expr: &str) -> Option<String> {
    let s = expr.trim();
    if s.len() >= 2
        && ((s.starts_with('"') && s.ends_with('"')) || (s.starts_with('\'') && s.ends_with('\'')))
    {
        return Some(s[1..s.len() - 1].replace("\\\"", "\"").replace("\\'", "'"));
    }
    None
}

fn parse_lua_number(expr: &str) -> Option<f64> {
    expr.trim().parse::<f64>().ok().filter(|n| n.is_finite())
}

fn parse_lua_bool(expr: &str) -> Option<bool> {
    match expr.trim() {
        "true" => Some(true),
        "false" => Some(false),
        _ => None,
    }
}

fn parse_lua_string_array(expr: &str) -> Vec<String> {
    let inner = expr
        .trim()
        .strip_prefix('{')
        .and_then(|s| s.strip_suffix('}'))
        .unwrap_or(expr.trim());
    let mut out = Vec::new();
    for item in split_top_level(inner, ',') {
        let item = item.trim();
        if let Some(s) = parse_lua_string(item) {
            out.push(s);
        } else if let Some(fam) = extract_font_call_family(item) {
            out.push(fam);
        }
    }
    out
}

fn extract_font_call_family(expr: &str) -> Option<String> {
    let s = expr.trim();
    let idx = s.find("font(").or_else(|| s.find("font {"))?;
    let after = &s[idx + 4..].trim_start();
    let arg = if after.starts_with('(') {
        read_balanced(after, 0, b'(', b')')?.0.trim()
    } else if after.starts_with('{') {
        after
    } else {
        return None;
    };
    let first_arg = split_top_level(arg, ',').into_iter().next()?.trim();
    if let Some(name) = parse_lua_string(first_arg) {
        return Some(name);
    }
    let kv = parse_lua_table_kv(first_arg);
    kv.get("family").and_then(|v| parse_lua_string(v))
}

fn parse_font_expr(out: &mut ParsedMigration, expr: &str) {
    if expr.contains("font_with_fallback")
        && let Some(idx) = expr.find("font_with_fallback")
        && let Some(paren_start) = expr[idx..].find('(')
        && let Some((inner, _)) = read_balanced(&expr[idx + paren_start..], 0, b'(', b')')
    {
        let list = parse_lua_string_array(inner);
        if let Some(first) = list.first() {
            out.set_str("font.family", first);
            if list.len() > 1 {
                out.set_str_list("font.fallback", list[1..].to_vec());
            }
            return;
        }
    }
    if let Some(fam) = extract_font_call_family(expr) {
        out.set_str("font.family", fam);
    } else if let Some(fam) = parse_lua_string(expr) {
        out.set_str("font.family", fam);
    } else {
        out.warn("wezterm: could not statically extract `font` expression".to_owned());
    }
}

fn parse_colors_table(out: &mut ParsedMigration, expr: &str) {
    let kv = parse_lua_table_kv(expr);
    if let Some(v) = kv.get("foreground").and_then(|s| parse_lua_string(s)) {
        out.set_color("colors.foreground", &v);
    }
    if let Some(v) = kv.get("background").and_then(|s| parse_lua_string(s)) {
        out.set_color("colors.background", &v);
    }
    if let Some(v) = kv.get("cursor_bg").and_then(|s| parse_lua_string(s)) {
        out.set_color("colors.cursor", &v);
    }
    if let Some(v) = kv.get("cursor_fg").and_then(|s| parse_lua_string(s)) {
        out.set_color("colors.cursor_text", &v);
    }
    if let Some(v) = kv.get("selection_bg").and_then(|s| parse_lua_string(s)) {
        out.set_color("colors.selection_background", &v);
    }
    if let Some(v) = kv.get("selection_fg").and_then(|s| parse_lua_string(s)) {
        out.set_color("colors.selection_foreground", &v);
    }
    if let Some(ansi) = kv.get("ansi") {
        for (i, c) in parse_lua_string_array(ansi).into_iter().take(8).enumerate() {
            out.set_palette_color(i, &c);
        }
    }
    if let Some(brights) = kv.get("brights") {
        for (i, c) in parse_lua_string_array(brights)
            .into_iter()
            .take(8)
            .enumerate()
        {
            out.set_palette_color(8 + i, &c);
        }
    }
}

fn parse_window_padding(out: &mut ParsedMigration, expr: &str) {
    if let Some(n) = parse_lua_number(expr) {
        out.set_f64("window.padding_x", n);
        out.set_f64("window.padding_y", n);
        return;
    }
    let kv = parse_lua_table_kv(expr);
    let left = kv.get("left").and_then(|v| parse_lua_number(v));
    let right = kv.get("right").and_then(|v| parse_lua_number(v));
    let top = kv.get("top").and_then(|v| parse_lua_number(v));
    let bottom = kv.get("bottom").and_then(|v| parse_lua_number(v));

    match (left, right) {
        (Some(l), Some(r)) => out.set_f64("window.padding_x", (l + r) / 2.0),
        (Some(x), None) | (None, Some(x)) => out.set_f64("window.padding_x", x),
        (None, None) => {}
    }
    match (top, bottom) {
        (Some(t), Some(b)) => out.set_f64("window.padding_y", (t + b) / 2.0),
        (Some(y), None) | (None, Some(y)) => out.set_f64("window.padding_y", y),
        (None, None) => {}
    }
}

fn parse_keys_array(out: &mut ParsedMigration, expr: &str) {
    let inner = expr
        .trim()
        .strip_prefix('{')
        .and_then(|s| s.strip_suffix('}'))
        .unwrap_or(expr.trim());
    for entry in split_top_level(inner, ',') {
        let entry = entry.trim();
        if entry.is_empty() {
            continue;
        }
        let kv = parse_lua_table_kv(entry);
        let Some(key) = kv.get("key").and_then(|s| parse_lua_string(s)) else {
            continue;
        };
        let mods_raw = kv
            .get("mods")
            .and_then(|s| parse_lua_string(s))
            .unwrap_or_default();
        if mods_raw
            .split(['|', '-'])
            .any(|m| m.trim().eq_ignore_ascii_case("leader"))
        {
            out.warn(format!(
                "wezterm: LEADER keybinding {key:?} cannot be represented as a single Thurm chord"
            ));
            continue;
        }
        let mods: Vec<&str> = mods_raw
            .split(['|', '-'])
            .map(str::trim)
            .filter(|m| !m.is_empty() && !m.eq_ignore_ascii_case("none"))
            .collect();
        let Some(chord) = normalize_chord_parts(&mods, &key) else {
            out.warn(format!(
                "wezterm: unsupported keybinding key={key:?} mods={mods_raw:?}"
            ));
            continue;
        };
        let Some(action_expr) = kv.get("action") else {
            continue;
        };
        let Some(mapped) = map_wezterm_action(action_expr) else {
            out.warn(format!("wezterm: unmapped keybinding action for {chord}"));
            continue;
        };
        out.add_keybinding(&chord, mapped);
    }
}

fn map_wezterm_action(expr: &str) -> Option<&'static str> {
    let s = expr.trim();
    if parse_lua_string(s).as_deref() == Some("DisableDefaultAssignment") {
        return Some("none");
    }
    if s.contains("SplitHorizontal") {
        return Some("split_right");
    }
    if s.contains("SplitVertical") {
        return Some("split_down");
    }
    if s.contains("SpawnTab") {
        return Some("new_tab");
    }
    if s.contains("SpawnWindow") {
        return Some("new_workspace");
    }
    if s.contains("CloseCurrentPane") {
        return Some("close_pane");
    }
    if s.contains("CloseCurrentTab") {
        return Some("close_tab");
    }
    if s.contains("TogglePaneZoomState") {
        return Some("zoom_split");
    }
    if s.contains("ActivatePaneDirection") {
        if s.contains("\"Left\"") || s.contains("'Left'") {
            return Some("focus_left");
        }
        if s.contains("\"Right\"") || s.contains("'Right'") {
            return Some("focus_right");
        }
        if s.contains("\"Up\"") || s.contains("'Up'") {
            return Some("focus_up");
        }
        if s.contains("\"Down\"") || s.contains("'Down'") {
            return Some("focus_down");
        }
    }
    if s.contains("AdjustPaneSize") {
        if s.contains("\"Left\"") || s.contains("'Left'") {
            return Some("resize_left");
        }
        if s.contains("\"Right\"") || s.contains("'Right'") {
            return Some("resize_right");
        }
        if s.contains("\"Up\"") || s.contains("'Up'") {
            return Some("resize_up");
        }
        if s.contains("\"Down\"") || s.contains("'Down'") {
            return Some("resize_down");
        }
    }
    if s.contains("ActivateTabRelative") {
        if s.contains("-1") {
            return Some("previous_tab");
        }
        if s.contains('1') {
            return Some("next_tab");
        }
    }
    if let Some(idx) = s.find("ActivateTab(")
        && let Some(arg) = s[idx + "ActivateTab(".len()..]
            .split(')')
            .next()
            .and_then(|n| n.trim().parse::<i64>().ok())
    {
        return match arg {
            0 => Some("select_tab_1"),
            1 => Some("select_tab_2"),
            2 => Some("select_tab_3"),
            3 => Some("select_tab_4"),
            4 => Some("select_tab_5"),
            5 => Some("select_tab_6"),
            6 => Some("select_tab_7"),
            7 => Some("select_tab_8"),
            -1 | 8 => Some("select_last_tab"),
            _ => None,
        };
    }
    if s.contains("CopyTo") {
        return Some("copy");
    }
    if s.contains("PasteFrom") {
        return Some("paste");
    }
    if s.contains("IncreaseFontSize") {
        return Some("increase_font_size");
    }
    if s.contains("DecreaseFontSize") {
        return Some("decrease_font_size");
    }
    if s.contains("ResetFontSize") {
        return Some("reset_font_size");
    }
    if s.contains("ClearScrollback") {
        return Some("clear_scrollback");
    }
    if s.contains("Search") {
        return Some("find");
    }
    if s.contains("ToggleFullScreen") {
        return Some("toggle_fullscreen");
    }
    if s.contains("ReloadConfiguration") {
        return Some("reload_config");
    }
    if s.contains("ActivateCommandPalette") {
        return Some("command_palette");
    }
    if s.contains("QuitApplication") {
        return Some("quit");
    }
    None
}
