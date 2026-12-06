//! Keybinding chord & multi-key sequence parsing, normalization, and conflict detection.

use serde::{Deserialize, Serialize};

/// Maximum number of chord steps allowed in a multi-key sequence (e.g. `ctrl+a>x>1`).
pub const MAX_SEQUENCE_STEPS: usize = 4;

/// Kind of collision between two keybindings.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConflictKind {
    /// Two bindings claim the exact same chord or sequence.
    Exact,
    /// One binding's chord/sequence is a strict prefix of another's, shadowing it.
    Prefix,
}

/// A collision detected between two keybindings.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeybindingConflict {
    pub kind: ConflictKind,
    pub first_key: String,
    pub first_action: String,
    pub first_source: String,
    pub second_key: String,
    pub second_action: String,
    pub second_source: String,
}

/// Parses and canonicalizes a single chord (`"Shift+Cmd+L"` -> `"shift+cmd+l"`,
/// `"cmd++"` -> `"cmd+plus"`).
///
/// Modifier order is `ctrl`, `alt`, `shift`, `cmd` (matching `thurm-daemon` and `thurm-cli`).
pub fn parse_chord(spec: &str) -> Result<String, String> {
    if has_disallowed_control(spec) {
        return Err(format!("control characters are not allowed in {spec:?}"));
    }
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return Err("empty key chord".into());
    }

    let (raw_mods, raw_key): (Vec<&str>, &str) = if trimmed == "+" {
        (Vec::new(), "+")
    } else if let Some(prefix) = trimmed.strip_suffix("++") {
        let mut mods = Vec::new();
        for part in prefix.split('+') {
            let p = part.trim();
            if p.is_empty() {
                return Err(format!("invalid key chord {spec:?}"));
            }
            mods.push(p);
        }
        (mods, "+")
    } else {
        let parts: Vec<&str> = trimmed.split('+').map(str::trim).collect();
        if parts.iter().any(|p| p.is_empty()) {
            return Err(format!("invalid key chord {spec:?}"));
        }
        let (&last, mods) = parts
            .split_last()
            .ok_or_else(|| format!("empty key chord {spec:?}"))?;
        (mods.to_vec(), last)
    };

    let mut ctrl = false;
    let mut alt = false;
    let mut shift = false;
    let mut cmd = false;
    for m in raw_mods {
        match m.to_ascii_lowercase().as_str() {
            "ctrl" | "control" => {
                if ctrl {
                    return Err(format!("duplicate modifier {m:?} in {spec:?}"));
                }
                ctrl = true;
            }
            "alt" | "opt" | "option" => {
                if alt {
                    return Err(format!("duplicate modifier {m:?} in {spec:?}"));
                }
                alt = true;
            }
            "shift" => {
                if shift {
                    return Err(format!("duplicate modifier {m:?} in {spec:?}"));
                }
                shift = true;
            }
            "cmd" | "command" | "super" => {
                if cmd {
                    return Err(format!("duplicate modifier {m:?} in {spec:?}"));
                }
                cmd = true;
            }
            _ => return Err(format!("unknown modifier {m:?} in {spec:?}")),
        }
    }

    let key = canonical_key_name(raw_key)
        .ok_or_else(|| format!("unknown key {raw_key:?} in {spec:?}"))?;

    let mut out = Vec::new();
    if ctrl {
        out.push("ctrl");
    }
    if alt {
        out.push("alt");
    }
    if shift {
        out.push("shift");
    }
    if cmd {
        out.push("cmd");
    }
    out.push(&key);
    Ok(out.join("+"))
}

fn has_disallowed_control(s: &str) -> bool {
    s.chars()
        .any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))
}

fn canonical_key_name(raw: &str) -> Option<String> {
    if has_disallowed_control(raw) {
        return None;
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() || (trimmed.contains('>') && trimmed != ">") {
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
            '>' => Some("greater"),
            ' ' => Some("space"),
            '\t' => Some("tab"),
            _ => None,
        };
        if let Some(name) = named {
            return Some(name.to_owned());
        }
        if ch.is_whitespace() {
            return None;
        }
        let lower: String = ch.to_lowercase().collect();
        if lower.chars().count() != 1 {
            return None;
        }
        return Some(lower);
    }

    let lower = trimmed.to_ascii_lowercase();
    let named = match lower.as_str() {
        "plus" => Some("plus"),
        "minus" => Some("minus"),
        "equal" => Some("equal"),
        "comma" => Some("comma"),
        "period" => Some("period"),
        "slash" => Some("slash"),
        "backslash" => Some("backslash"),
        "semicolon" => Some("semicolon"),
        "quote" => Some("quote"),
        "grave" | "backtick" => Some("grave"),
        "left_bracket" => Some("left_bracket"),
        "right_bracket" => Some("right_bracket"),
        "greater" => Some("greater"),
        "enter" | "return" => Some("enter"),
        "esc" | "escape" => Some("esc"),
        "space" => Some("space"),
        "tab" => Some("tab"),
        "backspace" => Some("backspace"),
        "delete" => Some("delete"),
        "left" => Some("left"),
        "right" => Some("right"),
        "up" => Some("up"),
        "down" => Some("down"),
        "pageup" | "page_up" => Some("page_up"),
        "pagedown" | "page_down" => Some("page_down"),
        "home" => Some("home"),
        "end" => Some("end"),
        _ => None,
    };
    if let Some(name) = named {
        return Some(name.to_owned());
    }
    if let Some(rest) = lower.strip_prefix('f')
        && let Ok(n) = rest.parse::<u8>()
        && (1..=35).contains(&n)
    {
        return Some(format!("f{n}"));
    }
    None
}

/// Splits a sequence on `>` separators while keeping `+>` (e.g. `cmd+>`) together as one step.
fn split_sequence_steps(spec: &str) -> Vec<&str> {
    let mut steps = Vec::new();
    let mut start = 0;
    let mut prev_non_space: Option<char> = None;
    for (idx, ch) in spec.char_indices() {
        if ch == '>' && prev_non_space != Some('+') {
            steps.push(&spec[start..idx]);
            start = idx + 1;
            prev_non_space = Some('>');
            continue;
        }
        if !ch.is_whitespace() {
            prev_non_space = Some(ch);
        }
    }
    steps.push(&spec[start..]);
    steps
}

/// Parses a single chord or `>`-separated multi-key sequence (1 to [`MAX_SEQUENCE_STEPS`] steps).
pub fn parse_key_sequence(spec: &str) -> Result<Vec<String>, String> {
    if has_disallowed_control(spec) {
        return Err(format!("control characters are not allowed in {spec:?}"));
    }
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return Err("empty keybinding".into());
    }
    let raw_steps = split_sequence_steps(trimmed);
    if raw_steps.iter().any(|s| s.trim().is_empty()) {
        return Err(format!("empty step in key sequence {spec:?}"));
    }
    if raw_steps.len() > MAX_SEQUENCE_STEPS {
        return Err(format!(
            "key sequence {spec:?} has {} steps (at most {MAX_SEQUENCE_STEPS})",
            raw_steps.len()
        ));
    }
    raw_steps.into_iter().map(parse_chord).collect()
}

/// Normalizes a chord or multi-key sequence to its canonical `>`-separated string.
pub fn normalize_key_sequence(spec: &str) -> Result<String, String> {
    Ok(parse_key_sequence(spec)?.join(">"))
}

/// Detects exact and prefix-shadowing conflicts among `(key, action, source)` bindings.
/// Entries bound to `"none"` are skipped unless they collide with a non-`"none"` binding.
pub fn find_keybinding_conflicts<'a>(
    entries: impl IntoIterator<Item = (&'a str, &'a str, &'a str)>,
) -> Vec<KeybindingConflict> {
    struct Parsed<'a> {
        steps: Vec<String>,
        raw_key: &'a str,
        action: &'a str,
        source: &'a str,
    }

    let parsed: Vec<Parsed<'a>> = entries
        .into_iter()
        .filter_map(|(k, a, s)| {
            let steps = parse_key_sequence(k).ok()?;
            Some(Parsed {
                steps,
                raw_key: k,
                action: a.trim(),
                source: s,
            })
        })
        .collect();

    let mut conflicts = Vec::new();
    for i in 0..parsed.len() {
        for j in (i + 1)..parsed.len() {
            let a = &parsed[i];
            let b = &parsed[j];
            if a.action == "none" && b.action == "none" {
                continue;
            }
            if a.steps == b.steps {
                conflicts.push(KeybindingConflict {
                    kind: ConflictKind::Exact,
                    first_key: a.raw_key.to_owned(),
                    first_action: a.action.to_owned(),
                    first_source: a.source.to_owned(),
                    second_key: b.raw_key.to_owned(),
                    second_action: b.action.to_owned(),
                    second_source: b.source.to_owned(),
                });
            } else if (a.steps.len() < b.steps.len() && b.steps.starts_with(&a.steps))
                || (b.steps.len() < a.steps.len() && a.steps.starts_with(&b.steps))
            {
                if a.action == "none" || b.action == "none" {
                    continue;
                }
                conflicts.push(KeybindingConflict {
                    kind: ConflictKind::Prefix,
                    first_key: a.raw_key.to_owned(),
                    first_action: a.action.to_owned(),
                    first_source: a.source.to_owned(),
                    second_key: b.raw_key.to_owned(),
                    second_action: b.action.to_owned(),
                    second_source: b.source.to_owned(),
                });
            }
        }
    }
    conflicts
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_single_chords_and_sequences() {
        assert_eq!(
            parse_key_sequence("Shift+Cmd+L").unwrap(),
            vec!["shift+cmd+l"]
        );
        assert_eq!(parse_key_sequence("cmd++").unwrap(), vec!["cmd+plus"]);
        assert_eq!(parse_key_sequence("cmd+>").unwrap(), vec!["cmd+greater"]);
        assert_eq!(parse_key_sequence("cmd+greater").unwrap(), vec!["cmd+greater"]);
        assert_eq!(
            parse_key_sequence("cmd+>>c").unwrap(),
            vec!["cmd+greater", "c"]
        );
        assert_eq!(
            parse_key_sequence("ctrl+a>cmd+>").unwrap(),
            vec!["ctrl+a", "cmd+greater"]
        );
        assert_eq!(
            parse_key_sequence("ctrl+a > c").unwrap(),
            vec!["ctrl+a", "c"]
        );
        assert_eq!(
            parse_key_sequence("Ctrl+A > Alt+V > 1 > Shift+G").unwrap(),
            vec!["ctrl+a", "alt+v", "1", "shift+g"]
        );
        assert_eq!(
            normalize_key_sequence("  CMD+ctrl+a > escape ").unwrap(),
            "ctrl+cmd+a>esc"
        );
    }

    #[test]
    fn rejects_malformed_and_overlong_sequences() {
        for bad in [
            "",
            "   ",
            "ctrl+a>",
            ">c",
            "ctrl+a>>c",
            "ctrl+a>b>c>d>e",
            "hyper+d",
            "cmd+",
            "ctrl+a>boguskey",
            "cmd+cmd+a",
            "ctrl+control+a",
            "cmd+a\n",
            "cmd+\u{0085}",
            "cmd+\u{0130}",
        ] {
            assert!(parse_key_sequence(bad).is_err(), "expected err for {bad:?}");
        }
    }

    #[test]
    fn detects_exact_and_prefix_conflicts() {
        let conflicts = find_keybinding_conflicts([
            ("ctrl+a", "select_all", "config"),
            ("ctrl+a>c", "new_tab", "config"),
            ("Cmd+Shift+D", "split_down", "default"),
            ("shift+cmd+d", "split_right", "lua"),
        ]);
        assert_eq!(conflicts.len(), 2);
        assert_eq!(conflicts[0].kind, ConflictKind::Prefix);
        assert_eq!(conflicts[1].kind, ConflictKind::Exact);
    }
}
