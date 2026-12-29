use std::collections::BTreeMap;

use super::ParsedMigration;
use crate::migrate::normalize::{normalize_chord, resolve_theme_spec};

const MAX_KDL_DEPTH: usize = 32;

#[derive(Debug)]
struct KdlNode {
    name: String,
    args: Vec<String>,
    props: BTreeMap<String, String>,
    children: Vec<KdlNode>,
}

pub fn parse(text: &str) -> Result<ParsedMigration, String> {
    let nodes = parse_kdl(text)?;
    let mut out = ParsedMigration::default();
    let mut selected_theme: Option<String> = None;
    let mut custom_themes: BTreeMap<String, Vec<KdlNode>> = BTreeMap::new();

    for node in nodes {
        match node.name.as_str() {
            "theme" => {
                if let Some(name) = node.args.first() {
                    selected_theme = Some(name.clone());
                }
            }
            "themes" => {
                for theme_node in node.children {
                    custom_themes.insert(theme_node.name, theme_node.children);
                }
            }
            "scroll_buffer_size" => {
                if let Some(raw) = node.args.first() {
                    match raw.replace('_', "").parse::<i64>() {
                        Ok(n) => out.set_i64("terminal.scrollback", n),
                        Err(_) => out.warn(format!("zellij: invalid scroll_buffer_size {raw:?}")),
                    }
                }
            }
            "copy_on_select" => {
                if let Some(b) = node.args.first().and_then(|s| parse_kdl_bool(s)) {
                    out.set_bool("terminal.copy_on_select", b);
                }
            }
            "default_shell" => {
                if let Some(shell) = node.args.first()
                    && !shell.trim().is_empty()
                {
                    out.set_shell_cmd(shell);
                }
            }
            "pane_frames" => {
                if let Some(b) = node.args.first().and_then(|s| parse_kdl_bool(s)) {
                    out.set_bool("window.pane_headers", b);
                }
            }
            "keybinds" => {
                if node.props.get("clear-defaults").map(String::as_str) == Some("true") {
                    out.warn("zellij: `keybinds clear-defaults=true` has no global equivalent in Thurm; unbind individual chords with `\"none\"`".to_owned());
                }
                parse_keybinds(&mut out, &node.children);
            }
            _ => {}
        }
    }

    if let Some(theme_name) = selected_theme {
        if resolve_theme_spec(&theme_name).is_some() {
            out.set_theme(&theme_name);
        } else if let Some(colors) = custom_themes.get(&theme_name) {
            apply_custom_zellij_theme(&mut out, colors);
        } else {
            out.set_theme(&theme_name);
        }
    }

    Ok(out)
}

fn apply_custom_zellij_theme(out: &mut ParsedMigration, entries: &[KdlNode]) {
    const ANSI: [(&str, usize); 8] = [
        ("black", 0),
        ("red", 1),
        ("green", 2),
        ("yellow", 3),
        ("blue", 4),
        ("magenta", 5),
        ("cyan", 6),
        ("white", 7),
    ];
    for e in entries {
        let color = if e.args.len() == 3
            && let (Ok(r), Ok(g), Ok(b)) = (
                e.args[0].parse::<u8>(),
                e.args[1].parse::<u8>(),
                e.args[2].parse::<u8>(),
            ) {
            Some(format!("#{r:02x}{g:02x}{b:02x}"))
        } else {
            e.args.first().cloned()
        };
        let Some(c) = color else {
            continue;
        };
        match e.name.as_str() {
            "fg" => out.set_color("colors.foreground", &c),
            "bg" => out.set_color("colors.background", &c),
            name => {
                if let Some((_, idx)) = ANSI.iter().find(|(n, _)| *n == name) {
                    out.set_palette_color(*idx, &c);
                }
            }
        }
    }
}

fn parse_keybinds(out: &mut ParsedMigration, mode_nodes: &[KdlNode]) {
    for mode in mode_nodes {
        let mode_name = mode.name.as_str();
        let is_direct_mode = match mode_name {
            "shared" | "normal" => true,
            "shared_except" => !mode.args.iter().any(|a| a == "normal"),
            "shared_among" => mode.args.iter().any(|a| a == "normal"),
            _ => false,
        };

        if mode_name == "bind" {
            handle_bind_node(out, "shared", mode, true);
            continue;
        }
        for child in &mode.children {
            if child.name == "bind" {
                handle_bind_node(out, mode_name, child, is_direct_mode);
            }
        }
    }
}

fn handle_bind_node(out: &mut ParsedMigration, mode: &str, node: &KdlNode, is_direct_mode: bool) {
    let Some(mapped) = map_zellij_actions(&node.children) else {
        return;
    };
    for raw_key in &node.args {
        if is_direct_mode {
            if let Some(chord) = normalize_chord(raw_key) {
                out.add_keybinding(&chord, mapped);
            } else {
                out.warn(format!(
                    "zellij: binding {raw_key:?} in `{mode}` -> {mapped} requires modifiers for Thurm [keybindings]"
                ));
            }
        } else {
            out.warn(format!(
                "zellij: modal binding `{mode}` {raw_key:?} -> {mapped} cannot be mapped to a direct Thurm chord"
            ));
        }
    }
}

fn map_zellij_actions(actions: &[KdlNode]) -> Option<&'static str> {
    for act in actions {
        let arg = act.args.first().map(String::as_str).unwrap_or("");
        let mapped = match act.name.as_str() {
            "NewTab" => Some("new_tab"),
            "NewPane" => {
                if arg.eq_ignore_ascii_case("down") {
                    Some("split_down")
                } else {
                    Some("split_right")
                }
            }
            "CloseFocus" => Some("close_pane"),
            "CloseTab" => Some("close_tab"),
            "MoveFocus" | "MoveFocusOrTab" => match arg.to_ascii_lowercase().as_str() {
                "left" => Some("focus_left"),
                "right" => Some("focus_right"),
                "up" => Some("focus_up"),
                "down" => Some("focus_down"),
                _ => None,
            },
            "MovePane" => match arg.to_ascii_lowercase().as_str() {
                "left" => Some("move_pane_left"),
                "right" => Some("move_pane_right"),
                "up" => Some("move_pane_up"),
                "down" => Some("move_pane_down"),
                _ => None,
            },
            "Resize" => {
                let lower = arg.to_ascii_lowercase();
                if lower.contains("left") {
                    Some("resize_left")
                } else if lower.contains("right") {
                    Some("resize_right")
                } else if lower.contains("up") {
                    Some("resize_up")
                } else if lower.contains("down") {
                    Some("resize_down")
                } else {
                    None
                }
            }
            "ToggleFocusFullscreen" => Some("zoom_split"),
            "GoToNextTab" => Some("next_tab"),
            "GoToPreviousTab" => Some("previous_tab"),
            "GoToTab" => match arg {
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
            "Detach" | "Quit" => Some("quit"),
            _ => None,
        };
        if mapped.is_some() {
            return mapped;
        }
    }
    None
}

fn parse_kdl_bool(s: &str) -> Option<bool> {
    match s {
        "true" | "#true" => Some(true),
        "false" | "#false" => Some(false),
        _ => None,
    }
}

// --- Minimal bounded KDL lexer + parser ---

#[derive(Debug, PartialEq)]
enum Tok {
    Word(String),
    Str(String),
    LBrace,
    RBrace,
    Semi,
    Newline,
    Equals,
    Slashdash,
}

fn tokenize_kdl(src: &str) -> Result<Vec<Tok>, String> {
    let bytes = src.as_bytes();
    let mut tokens = Vec::new();
    let mut i = 0;

    while i < bytes.len() {
        let b = bytes[i];
        if b == b' ' || b == b'\t' || b == b'\r' {
            i += 1;
            continue;
        }
        if b == b'\n' {
            tokens.push(Tok::Newline);
            i += 1;
            continue;
        }
        // Line comment `//`
        if bytes[i..].starts_with(b"//") {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        // Slashdash `/-`
        if bytes[i..].starts_with(b"/-") {
            tokens.push(Tok::Slashdash);
            i += 2;
            continue;
        }
        // Nested block comment `/* ... */`
        if bytes[i..].starts_with(b"/*") {
            let mut depth = 1usize;
            i += 2;
            while i < bytes.len() && depth > 0 {
                if bytes[i..].starts_with(b"/*") {
                    depth += 1;
                    i += 2;
                } else if bytes[i..].starts_with(b"*/") {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            if depth > 0 {
                return Err("zellij KDL: unterminated block comment".to_owned());
            }
            continue;
        }
        match b {
            b'{' => {
                tokens.push(Tok::LBrace);
                i += 1;
            }
            b'}' => {
                tokens.push(Tok::RBrace);
                i += 1;
            }
            b';' => {
                tokens.push(Tok::Semi);
                i += 1;
            }
            b'=' => {
                tokens.push(Tok::Equals);
                i += 1;
            }
            b'\\' => {
                // Line continuation
                i += 1;
                while i < bytes.len() && matches!(bytes[i], b' ' | b'\t' | b'\r') {
                    i += 1;
                }
                if i < bytes.len() && bytes[i] == b'\n' {
                    i += 1;
                }
            }
            b'"' => {
                i += 1;
                let mut s = String::new();
                let mut closed = false;
                while i < bytes.len() {
                    if bytes[i] == b'\\' && i + 1 < bytes.len() {
                        let next_ch = src[i + 1..].chars().next().ok_or("invalid UTF-8")?;
                        let esc = match next_ch {
                            'n' => '\n',
                            't' => '\t',
                            'r' => '\r',
                            '\\' => '\\',
                            '"' => '"',
                            other => other,
                        };
                        s.push(esc);
                        i += 1 + next_ch.len_utf8();
                        continue;
                    }
                    if bytes[i] == b'"' {
                        i += 1;
                        closed = true;
                        break;
                    }
                    let ch = src[i..].chars().next().ok_or("invalid UTF-8")?;
                    s.push(ch);
                    i += ch.len_utf8();
                }
                if !closed {
                    return Err("zellij KDL: unterminated string".to_owned());
                }
                tokens.push(Tok::Str(s));
            }
            _ => {
                let start = i;
                while i < bytes.len() {
                    let c = bytes[i];
                    if c.is_ascii_whitespace()
                        || matches!(c, b'{' | b'}' | b';' | b'=' | b'"' | b'\\')
                        || bytes[i..].starts_with(b"//")
                        || bytes[i..].starts_with(b"/*")
                    {
                        break;
                    }
                    let ch = src[i..].chars().next().ok_or("invalid UTF-8")?;
                    i += ch.len_utf8();
                }
                tokens.push(Tok::Word(src[start..i].to_owned()));
            }
        }
    }
    Ok(tokens)
}

fn parse_kdl(src: &str) -> Result<Vec<KdlNode>, String> {
    let tokens = tokenize_kdl(src)?;
    let mut idx = 0;
    parse_kdl_nodes(&tokens, &mut idx, false, 0)
}

fn parse_kdl_nodes(
    tokens: &[Tok],
    idx: &mut usize,
    stop_on_rbrace: bool,
    depth: usize,
) -> Result<Vec<KdlNode>, String> {
    if depth > MAX_KDL_DEPTH {
        return Err("zellij KDL: nesting depth limit exceeded".to_owned());
    }
    let mut nodes = Vec::new();
    while *idx < tokens.len() {
        while *idx < tokens.len() && matches!(tokens[*idx], Tok::Newline | Tok::Semi) {
            *idx += 1;
        }
        if *idx >= tokens.len() {
            break;
        }
        if stop_on_rbrace && tokens[*idx] == Tok::RBrace {
            *idx += 1;
            return Ok(nodes);
        }
        if tokens[*idx] == Tok::RBrace {
            return Err("zellij KDL: unexpected `}`".to_owned());
        }
        let slashdashed = if tokens[*idx] == Tok::Slashdash {
            *idx += 1;
            while *idx < tokens.len() && tokens[*idx] == Tok::Newline {
                *idx += 1;
            }
            if *idx >= tokens.len() {
                break;
            }
            if tokens[*idx] == Tok::LBrace {
                *idx += 1;
                let _ = parse_kdl_nodes(tokens, idx, true, depth + 1)?;
                continue;
            }
            true
        } else {
            false
        };
        let name = match &tokens[*idx] {
            Tok::Word(w) | Tok::Str(w) => w.clone(),
            other => return Err(format!("zellij KDL: expected node name, got {other:?}")),
        };
        *idx += 1;

        let mut args = Vec::new();
        let mut props = BTreeMap::new();
        let mut children = Vec::new();

        while *idx < tokens.len() {
            match &tokens[*idx] {
                Tok::Newline | Tok::Semi => {
                    *idx += 1;
                    break;
                }
                Tok::RBrace => break,
                Tok::LBrace => {
                    *idx += 1;
                    children = parse_kdl_nodes(tokens, idx, true, depth + 1)?;
                    break;
                }
                Tok::Slashdash => {
                    *idx += 1;
                    while *idx < tokens.len() && tokens[*idx] == Tok::Newline {
                        *idx += 1;
                    }
                    if *idx >= tokens.len() {
                        break;
                    }
                    match &tokens[*idx] {
                        Tok::LBrace => {
                            *idx += 1;
                            let _ = parse_kdl_nodes(tokens, idx, true, depth + 1)?;
                        }
                        Tok::Word(_) | Tok::Str(_) => {
                            if *idx + 2 < tokens.len() && tokens[*idx + 1] == Tok::Equals {
                                *idx += 3;
                            } else {
                                *idx += 1;
                            }
                        }
                        other => {
                            return Err(format!(
                                "zellij KDL: unexpected token after `/-`: {other:?}"
                            ));
                        }
                    }
                }
                Tok::Word(w) | Tok::Str(w) => {
                    if *idx + 2 < tokens.len() && tokens[*idx + 1] == Tok::Equals {
                        let key = w.clone();
                        let val = match &tokens[*idx + 2] {
                            Tok::Word(v) | Tok::Str(v) => v.clone(),
                            other => {
                                return Err(format!(
                                    "zellij KDL: expected property value, got {other:?}"
                                ));
                            }
                        };
                        props.insert(key, val);
                        *idx += 3;
                    } else {
                        args.push(w.clone());
                        *idx += 1;
                    }
                }
                Tok::Equals => {
                    return Err("zellij KDL: unexpected `=`".to_owned());
                }
            }
        }
        if !slashdashed {
            nodes.push(KdlNode {
                name,
                args,
                props,
                children,
            });
        }
    }
    if stop_on_rbrace {
        return Err("zellij KDL: unclosed `{`".to_owned());
    }
    Ok(nodes)
}
