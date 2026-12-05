use super::ParsedMigration;
use crate::migrate::normalize::{normalize_tmux_key, parse_bool_word};

pub fn parse(text: &str) -> ParsedMigration {
    let mut out = ParsedMigration::default();
    let mut prefix = "C-b".to_owned();
    let mut has_default_shell = false;
    let mut default_command: Option<String> = None;

    for stmt in split_tmux_statements(text) {
        let words = tokenize_tmux(&stmt);
        if words.is_empty() {
            continue;
        }
        let cmd = words[0].as_str();
        match cmd {
            "set" | "set-option" | "setw" | "set-window-option" => {
                handle_set(
                    &mut out,
                    &words[1..],
                    &mut prefix,
                    &mut has_default_shell,
                    &mut default_command,
                );
            }
            "bind" | "bind-key" => {
                handle_bind(&mut out, &words[1..], &prefix);
            }
            "source" | "source-file" => {
                if let Some(target) = words.get(1) {
                    out.warn(format!(
                        "tmux: referenced source-file {target:?} is not automatically followed"
                    ));
                }
            }
            _ => {}
        }
    }

    if !has_default_shell && let Some(cmd) = default_command {
        out.set_shell_cmd(&cmd);
    }

    out
}

fn split_tmux_statements(text: &str) -> Vec<String> {
    let mut joined = Vec::new();
    let mut buf = String::new();
    for raw in text.lines() {
        let trimmed_end = raw.trim_end();
        if let Some(prefix) = trimmed_end.strip_suffix('\\')
            && !prefix.ends_with('\\')
        {
            buf.push_str(prefix);
            buf.push(' ');
        } else {
            buf.push_str(raw);
            joined.push(std::mem::take(&mut buf));
        }
    }
    if !buf.is_empty() {
        joined.push(buf);
    }

    let mut out = Vec::new();
    for line in joined {
        let mut cur = String::new();
        let mut in_single = false;
        let mut in_double = false;
        let mut chars = line.chars().peekable();
        while let Some(c) = chars.next() {
            if !in_single && !in_double && c == '#' {
                // Only treat `#` as comment at start of statement or after whitespace.
                if cur.trim().is_empty() || cur.ends_with(char::is_whitespace) {
                    break;
                }
            }
            match c {
                '\'' if !in_double => {
                    in_single = !in_single;
                    cur.push(c);
                }
                '"' if !in_single => {
                    in_double = !in_double;
                    cur.push(c);
                }
                '\\' if !in_single => {
                    if let Some(&next) = chars.peek() {
                        if next == ';' && !in_double {
                            // `\;` separates chained commands in tmux bind; keep as literal token
                            // boundary for bind parsing.
                            cur.push('\\');
                            cur.push(next);
                            chars.next();
                            continue;
                        }
                        cur.push(c);
                        cur.push(next);
                        chars.next();
                    }
                }
                ';' if !in_single && !in_double => {
                    if !cur.trim().is_empty() {
                        out.push(std::mem::take(&mut cur));
                    }
                }
                _ => cur.push(c),
            }
        }
        if !cur.trim().is_empty() {
            out.push(cur);
        }
    }
    out
}

fn tokenize_tmux(stmt: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut cur = String::new();
    let mut in_token = false;
    let mut chars = stmt.chars().peekable();

    while let Some(c) = chars.next() {
        match c {
            ' ' | '\t' => {
                if in_token {
                    tokens.push(std::mem::take(&mut cur));
                    in_token = false;
                }
            }
            '\'' => {
                in_token = true;
                for sc in chars.by_ref() {
                    if sc == '\'' {
                        break;
                    }
                    cur.push(sc);
                }
            }
            '"' => {
                in_token = true;
                while let Some(dc) = chars.next() {
                    if dc == '"' {
                        break;
                    }
                    if dc == '\\'
                        && let Some(&next) = chars.peek()
                    {
                        cur.push(next);
                        chars.next();
                        continue;
                    }
                    cur.push(dc);
                }
            }
            '\\' => {
                in_token = true;
                if let Some(next) = chars.next() {
                    cur.push(next);
                }
            }
            _ => {
                in_token = true;
                cur.push(c);
            }
        }
    }
    if in_token {
        tokens.push(cur);
    }
    tokens
}

fn handle_set(
    out: &mut ParsedMigration,
    args: &[String],
    prefix: &mut String,
    has_default_shell: &mut bool,
    default_command: &mut Option<String>,
) {
    let mut i = 0;
    let mut unset = false;
    while i < args.len() {
        let a = args[i].as_str();
        if a == "-t" && i + 1 < args.len() {
            i += 2;
            continue;
        }
        if let Some(flags) = a.strip_prefix('-')
            && !flags.is_empty()
            && flags.chars().all(|c| "gswuaoqFp".contains(c))
        {
            if flags.contains('u') {
                unset = true;
            }
            i += 1;
            continue;
        }
        break;
    }
    if unset || i + 1 >= args.len() {
        return;
    }
    let key = args[i].as_str();
    let val = args[i + 1].as_str();

    match key {
        "history-limit" => match val.parse::<i64>() {
            Ok(n) => out.set_i64("terminal.scrollback", n),
            Err(_) => out.warn(format!("tmux: invalid history-limit {val:?}")),
        },
        "default-shell" => {
            *has_default_shell = true;
            out.set_shell_cmd(val);
        }
        "default-command" => {
            *default_command = Some(val.to_owned());
        }
        "default-terminal" => {
            if !val.is_empty() {
                out.set_str("terminal.term", val);
            }
        }
        "prefix" => {
            *prefix = val.to_owned();
            out.warn(format!(
                "tmux: prefix {val:?} has no direct equivalent; Thurm uses direct chord [keybindings]"
            ));
        }
        "prefix2" => {
            out.warn(format!(
                "tmux: prefix2 {val:?} has no direct equivalent in Thurm"
            ));
        }
        "mouse" => {
            if let Some(b) = parse_bool_word(val)
                && !b
            {
                out.warn("tmux: `mouse off` ignored; Thurm always supports mouse scrolling and pane selection".to_owned());
            }
        }
        "set-clipboard" => match val {
            "off" => out.set_str("terminal.osc52", "disabled"),
            "on" | "external" => out.set_str("terminal.osc52", "copy"),
            _ => {}
        },
        _ => {}
    }
}

fn handle_bind(out: &mut ParsedMigration, args: &[String], prefix: &str) {
    let mut i = 0;
    let mut table = "prefix".to_owned();
    while i < args.len() {
        let a = args[i].as_str();
        if a == "-n" {
            table = "root".to_owned();
            i += 1;
        } else if a == "-T" && i + 1 < args.len() {
            table = args[i + 1].clone();
            i += 2;
        } else if a == "-N" && i + 1 < args.len() {
            i += 2;
        } else if a == "-r" {
            i += 1;
        } else if a.starts_with('-') && a.len() > 1 && a[1..].chars().all(|c| "nr".contains(c)) {
            if a.contains('n') {
                table = "root".to_owned();
            }
            i += 1;
        } else {
            break;
        }
    }
    if i + 1 >= args.len() {
        return;
    }
    let key = &args[i];
    let cmd_tokens: Vec<&str> = args[i + 1..].iter().map(String::as_str).collect();
    // Skip `if-shell` wrappers gently or map the primary tmux command.
    let action = map_tmux_command(&cmd_tokens);

    if table == "root" {
        match (normalize_tmux_key(key), action) {
            (Some(chord), Some(thurm_action)) => out.add_keybinding(&chord, thurm_action),
            (Some(chord), None) if cmd_tokens.first() == Some(&"copy-mode") => {
                out.warn(format!(
                    "tmux: root binding {chord} -> copy-mode has no direct Thurm action (use `find` or mouse selection)"
                ));
            }
            (None, Some(thurm_action)) => {
                out.warn(format!(
                    "tmux: root binding {key:?} -> {thurm_action} skipped (needs modifier or function key in Thurm)"
                ));
            }
            _ => {}
        }
    } else if table == "prefix"
        && let Some(thurm_action) = action
    {
        out.warn(format!(
            "tmux: prefix binding `{prefix} {key}` -> {thurm_action} requires a prefix sequence; bind a direct chord in [keybindings] instead"
        ));
    } else if table == "prefix" && cmd_tokens.first() == Some(&"copy-mode") {
        out.warn(format!(
            "tmux: prefix binding `{prefix} {key}` -> copy-mode has no direct Thurm equivalent"
        ));
    }
}

fn map_tmux_command(tokens: &[&str]) -> Option<&'static str> {
    let first_cmd: Vec<&str> = tokens
        .iter()
        .copied()
        .take_while(|t| *t != ";" && *t != "\\;")
        .collect();
    let cmd = *first_cmd.first()?;
    match cmd {
        "split-window" | "splitw" => {
            if split_window_is_horizontal(&first_cmd[1..]) {
                Some("split_right")
            } else {
                Some("split_down")
            }
        }
        "new-window" | "neww" => Some("new_tab"),
        "kill-pane" | "killp" => Some("close_pane"),
        "kill-window" | "killw" => Some("close_tab"),
        "next-window" | "next" => Some("next_tab"),
        "previous-window" | "prev" => Some("previous_tab"),
        "select-pane" | "selectp" => {
            if first_cmd.contains(&"-L") {
                Some("focus_left")
            } else if first_cmd.contains(&"-R") {
                Some("focus_right")
            } else if first_cmd.contains(&"-U") {
                Some("focus_up")
            } else if first_cmd.contains(&"-D") {
                Some("focus_down")
            } else {
                None
            }
        }
        "resize-pane" | "resizep" => {
            if first_cmd.contains(&"-Z") {
                Some("zoom_split")
            } else if first_cmd.contains(&"-L") {
                Some("resize_left")
            } else if first_cmd.contains(&"-R") {
                Some("resize_right")
            } else if first_cmd.contains(&"-U") {
                Some("resize_up")
            } else if first_cmd.contains(&"-D") {
                Some("resize_down")
            } else {
                None
            }
        }
        "select-window" | "selectw" => {
            let idx = first_cmd.iter().position(|t| *t == "-t")?;
            let target = first_cmd.get(idx + 1)?;
            let num = target.trim_start_matches(':').trim_start_matches('=');
            match num {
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
            }
        }
        _ => None,
    }
}

fn split_window_is_horizontal(args: &[&str]) -> bool {
    let mut horizontal = false;
    let mut i = 0;
    while i < args.len() {
        let tok = args[i];
        if tok == "--" {
            break;
        }
        if let Some(flags) = tok.strip_prefix('-')
            && !flags.is_empty()
        {
            let mut consumes_next = false;
            for (pos, ch) in flags.char_indices() {
                if ch == 'h' {
                    horizontal = true;
                } else if matches!(ch, 'c' | 't' | 'l' | 'p' | 'e' | 'F') {
                    // Rest of this flag token is the attached argument, or next token is.
                    if pos + ch.len_utf8() == flags.len() {
                        consumes_next = true;
                    }
                    break;
                }
            }
            if consumes_next {
                i += 2;
                continue;
            }
        }
        i += 1;
    }
    horizontal
}
