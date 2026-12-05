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

fn match_long_bracket(bytes: &[u8]) -> Option<(usize, usize)> {
    if bytes.first() != Some(&b'[') {
        return None;
    }
    let mut eq = 0usize;
    while bytes.get(1 + eq) == Some(&b'=') {
        eq += 1;
    }
    if bytes.get(1 + eq) == Some(&b'[') {
        Some((eq, 2 + eq))
    } else {
        None
    }
}

fn find_long_bracket_end(
    src: &str,
    start: usize,
    eq_count: usize,
    header_len: usize,
) -> Option<usize> {
    let bytes = src.as_bytes();
    let mut i = start + header_len;
    while i < bytes.len() {
        if bytes[i] == b']'
            && bytes[i + 1..].len() > eq_count
            && bytes[i + 1..i + 1 + eq_count].iter().all(|&b| b == b'=')
            && bytes[i + 1 + eq_count] == b']'
        {
            return Some(i + 2 + eq_count);
        }
        i += 1;
    }
    None
}

fn skip_long_bracket(src: &str, start: usize, eq_count: usize, header_len: usize) -> usize {
    find_long_bracket_end(src, start, eq_count, header_len).unwrap_or(src.len())
}

fn strip_lua_comments(src: &str) -> String {
    let bytes = src.as_bytes();
    let mut out = String::with_capacity(src.len());
    let mut i = 0;

    while i < bytes.len() {
        // String literals `'...'` or `"..."`
        if bytes[i] == b'\'' || bytes[i] == b'"' {
            let end = skip_quoted(src, i);
            out.push_str(&src[i..end]);
            i = end;
            continue;
        }
        // Long string `[=[...]=]`
        if let Some((eq, hdr)) = match_long_bracket(&bytes[i..]) {
            let end = skip_long_bracket(src, i, eq, hdr);
            out.push_str(&src[i..end]);
            i = end;
            continue;
        }
        // Block comment `--[=[ ... ]=]`
        if bytes[i..].starts_with(b"--")
            && let Some((eq, hdr)) = match_long_bracket(&bytes[i + 2..])
        {
            i = skip_long_bracket(src, i + 2, eq, hdr);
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
        if bytes[i] == b'\'' || bytes[i] == b'"' {
            i = skip_quoted(src, i);
            continue;
        }
        if let Some((eq, hdr)) = match_long_bracket(&bytes[i..]) {
            i = skip_long_bracket(src, i, eq, hdr);
            continue;
        }
        if let Some((ident, after_ident)) = read_ident(src, i) {
            if ident == "return" {
                let mut j = after_ident;
                skip_ws(src, &mut j);
                if j < bytes.len()
                    && bytes[j] == b'{'
                    && let Some((inner, next)) = read_balanced(src, j, b'{', b'}')
                {
                    out.extend(parse_lua_table_kv_ordered(inner));
                    i = next;
                    continue;
                }
            } else {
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
            i = after_ident;
            continue;
        }
        let ch = src[i..].chars().next().expect("utf8");
        i += ch.len_utf8();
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
            let next_len = src[i + 1..].chars().next().map_or(1, char::len_utf8);
            i += 1 + next_len;
            continue;
        }
        if bytes[i] == quote {
            return i + 1;
        }
        let ch = src[i..].chars().next().expect("utf8");
        i += ch.len_utf8();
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
        if let Some((eq, hdr)) = match_long_bracket(&bytes[i..]) {
            i = skip_long_bracket(src, i, eq, hdr);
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
        let ch = src[i..].chars().next().expect("utf8");
        i += ch.len_utf8();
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
        if let Some((eq, hdr)) = match_long_bracket(&bytes[i..]) {
            seen_non_ws = true;
            i = skip_long_bracket(src, i, eq, hdr);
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
    for entry in split_top_level_delims(inner, b",;") {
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
    split_top_level_delims(src, &[sep as u8])
}

fn split_top_level_delims<'a>(src: &'a str, seps: &[u8]) -> Vec<&'a str> {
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
        if let Some((eq, hdr)) = match_long_bracket(&bytes[i..]) {
            i = skip_long_bracket(src, i, eq, hdr);
            continue;
        }
        match b {
            b'{' => brace += 1,
            b'}' => brace = brace.saturating_sub(1),
            b'(' => paren += 1,
            b')' => paren = paren.saturating_sub(1),
            b'[' => bracket += 1,
            b']' => bracket = bracket.saturating_sub(1),
            _ if seps.contains(&b) && brace == 0 && paren == 0 && bracket == 0 => {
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
        if let Some((eq, hdr)) = match_long_bracket(&bytes[i..]) {
            i = skip_long_bracket(src, i, eq, hdr);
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
    let bytes = s.as_bytes();
    if let Some((eq, hdr)) = match_long_bracket(bytes) {
        let end = find_long_bracket_end(s, 0, eq, hdr)?;
        if end == s.len() && end >= hdr + 2 + eq {
            let content = &s[hdr..end - (2 + eq)];
            return Some(content.strip_prefix('\n').unwrap_or(content).to_owned());
        }
        return None;
    }
    let quote = *bytes.first()?;
    if quote != b'"' && quote != b'\'' {
        return None;
    }
    let mut out = String::new();
    let mut i = 1;
    let mut closed = false;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            let next_ch = s[i + 1..].chars().next()?;
            let esc = match next_ch {
                'n' => '\n',
                't' => '\t',
                'r' => '\r',
                '\\' => '\\',
                '"' => '"',
                '\'' => '\'',
                other => other,
            };
            out.push(esc);
            i += 1 + next_ch.len_utf8();
            continue;
        }
        if bytes[i] == quote {
            i += 1;
            closed = true;
            break;
        }
        let ch = s[i..].chars().next()?;
        out.push(ch);
        i += ch.len_utf8();
    }
    if closed && i == bytes.len() {
        Some(out)
    } else {
        None
    }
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
    for item in split_top_level_delims(inner, b",;") {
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
    for entry in split_top_level_delims(inner, b",;") {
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

fn parse_action_call(expr: &str) -> Option<(&str, &str)> {
    let s = expr.trim();
    for prefix in ["wezterm.action.", "act."] {
        if let Some(rest) = s.strip_prefix(prefix) {
            let (name, after) = read_ident(rest, 0)?;
            return Some((name, rest[after..].trim()));
        }
    }
    for prefix in ["wezterm.action", "act"] {
        if let Some(rest) = s.strip_prefix(prefix) {
            let rest = rest.trim_start();
            if let Some((inner, _)) = read_balanced(rest, 0, b'{', b'}')
                && let Some((k_slice, v_slice)) = split_top_level_once(inner.trim(), '=')
            {
                return Some((k_slice.trim(), v_slice.trim()));
            }
        }
    }
    if let Some((name, after)) = read_ident(s, 0) {
        return Some((name, s[after..].trim()));
    }
    None
}

fn unwrap_lua_arg(arg_expr: &str) -> &str {
    let t = arg_expr.trim();
    if let Some((inner, _)) = read_balanced(t, 0, b'(', b')') {
        return inner.trim();
    }
    if let Some((inner, _)) = read_balanced(t, 0, b'{', b'}') {
        return inner.trim();
    }
    t
}

fn map_wezterm_action(expr: &str) -> Option<&'static str> {
    let s = expr.trim();
    if parse_lua_string(s).as_deref() == Some("DisableDefaultAssignment") {
        return Some("none");
    }
    let (action_name, arg_expr) = parse_action_call(s)?;
    match action_name {
        "SplitHorizontal" => Some("split_right"),
        "SplitVertical" => Some("split_down"),
        "SpawnTab" => Some("new_tab"),
        "SpawnWindow" => Some("new_workspace"),
        "CloseCurrentPane" => Some("close_pane"),
        "CloseCurrentTab" => Some("close_tab"),
        "TogglePaneZoomState" => Some("zoom_split"),
        "ActivatePaneDirection" => {
            let dir = parse_lua_string(unwrap_lua_arg(arg_expr))?;
            match dir.as_str() {
                "Left" => Some("focus_left"),
                "Right" => Some("focus_right"),
                "Up" => Some("focus_up"),
                "Down" => Some("focus_down"),
                _ => None,
            }
        }
        "AdjustPaneSize" => {
            let inner = unwrap_lua_arg(unwrap_lua_arg(arg_expr));
            let first = split_top_level_delims(inner, b",;").into_iter().next()?;
            let dir = parse_lua_string(first)?;
            match dir.as_str() {
                "Left" => Some("resize_left"),
                "Right" => Some("resize_right"),
                "Up" => Some("resize_up"),
                "Down" => Some("resize_down"),
                _ => None,
            }
        }
        "ActivateTabRelative" => {
            let n = unwrap_lua_arg(arg_expr).parse::<i64>().ok()?;
            match n {
                -1 => Some("previous_tab"),
                1 => Some("next_tab"),
                _ => None,
            }
        }
        "ActivateTab" => {
            let n = unwrap_lua_arg(arg_expr).parse::<i64>().ok()?;
            match n {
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
            }
        }
        "CopyTo" => Some("copy"),
        "PasteFrom" => Some("paste"),
        "IncreaseFontSize" => Some("increase_font_size"),
        "DecreaseFontSize" => Some("decrease_font_size"),
        "ResetFontSize" => Some("reset_font_size"),
        "ClearScrollback" => Some("clear_scrollback"),
        "Search" => Some("find"),
        "ToggleFullScreen" => Some("toggle_fullscreen"),
        "ReloadConfiguration" => Some("reload_config"),
        "ActivateCommandPalette" => Some("command_palette"),
        "QuitApplication" => Some("quit"),
        _ => None,
    }
}
