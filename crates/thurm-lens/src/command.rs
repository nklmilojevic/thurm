//! Declarative command-line normalizer and glob matcher for command lenses.

/// A normalized simple shell command ready for lens glob matching.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NormalizedCommand {
    /// Executable basename (e.g. `"git"` for `/usr/bin/git`).
    pub program: String,
    /// Arguments with leading env vars, wrappers, and stdin/stderr redirections removed.
    pub args: Vec<String>,
    /// Normalized space-joined command line (e.g. `"git status --short"`).
    pub line: String,
    /// Whether the original command had a stripped stdin redirection (`< file`, `0< file`).
    pub has_stdin_redirect: bool,
}

const WRAPPERS: &[&str] = &[
    "sudo",
    "doas",
    "exec",
    "time",
    "nice",
    "nohup",
    "env",
    "command",
    "builtin",
    "caffeinate",
    "npx",
    "bunx",
    "pnpx",
    "uvx",
    "pipx",
];

/// Returns `true` if `token` is a POSIX `NAME=value` environment variable assignment.
fn is_env_assignment(token: &str) -> bool {
    let Some((name, _value)) = token.split_once('=') else {
        return false;
    };
    let mut bytes = name.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == b'_')
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// Returns the basename of an executable path (handling `/` separators).
fn program_basename(raw: &str) -> &str {
    raw.rsplit('/').next().unwrap_or(raw)
}

fn is_word_space(ch: char) -> bool {
    matches!(ch, ' ' | '\t')
}

fn is_line_break(ch: char) -> bool {
    matches!(ch, '\n' | '\r' | '\u{2028}' | '\u{2029}')
}

/// Splits a simple shell command line into words while rejecting pipelines, lists,
/// stdout redirections, subshells, heredocs, and command substitutions.
///
/// Stdin/stderr redirections (`< file`, `0< file`, `2>&1`, `2>/dev/null`, `2>file`, `2>>file`)
/// are stripped so commands like `git status 2>&1` remain eligible for lenses.
pub fn split_simple_command(input: &str) -> Option<Vec<String>> {
    split_simple_command_inner(input).map(|(words, _)| words)
}

fn split_simple_command_inner(input: &str) -> Option<(Vec<String>, bool)> {
    let chars: Vec<char> = input.chars().collect();
    let len = chars.len();
    let mut i = 0usize;
    let mut words: Vec<String> = Vec::new();
    let mut has_stdin_redirect = false;

    while i < len {
        // Skip word whitespace outside quotes; reject line breaks outside quotes.
        while i < len && is_word_space(chars[i]) {
            i += 1;
        }
        if i >= len {
            break;
        }

        // Reject shell control operators and line breaks outside quotes.
        let ch = chars[i];
        if is_line_break(ch) {
            return None;
        }
        match ch {
            '|' | ';' | '(' | ')' | '{' | '}' | '`' => return None,
            '&' => return None,
            '>' => return None, // stdout redirection or >> or >&
            '<' => {
                // Reject heredocs (<<, <<<) and process substitution (<( ).
                if i + 1 < len && (chars[i + 1] == '<' || chars[i + 1] == '(') {
                    return None;
                }
                // Strip stdin redirection: `<file` or `< file`.
                i += 1;
                while i < len && is_word_space(chars[i]) {
                    i += 1;
                }
                if i >= len || is_line_break(chars[i]) {
                    return None;
                }
                // Consume the redirected target word.
                let (_, next_i) = parse_word(&chars, i)?;
                has_stdin_redirect = true;
                i = next_i;
                continue;
            }
            '$' if i + 1 < len && chars[i + 1] == '(' => return None,
            _ => {}
        }

        // Check for fd-prefixed redirections (`0<...`, `1>...`, `2>...`, `2>&1`, `2>>...`, `&>...`).
        if ch.is_ascii_digit() && i + 1 < len && (chars[i + 1] == '>' || chars[i + 1] == '<') {
            let fd = ch;
            let op = chars[i + 1];
            if fd == '1' && op == '>' {
                return None; // stdout redirection
            }
            if fd == '2' && op == '>' {
                i += 2;
                if i < len && chars[i] == '>' {
                    i += 1;
                }
                if i < len && chars[i] == '&' {
                    i += 1;
                    // `2>&1` or `2>&-`
                    while i < len && !is_word_space(chars[i]) {
                        if is_line_break(chars[i])
                            || matches!(chars[i], '|' | ';' | '&' | '>' | '<' | '(' | ')' | '`')
                        {
                            return None;
                        }
                        i += 1;
                    }
                    continue;
                }
                while i < len && is_word_space(chars[i]) {
                    i += 1;
                }
                if i >= len || is_line_break(chars[i]) {
                    return None;
                }
                let (_, next_i) = parse_word(&chars, i)?;
                i = next_i;
                continue;
            }
            if fd == '0' && op == '<' {
                if i + 2 < len && (chars[i + 2] == '<' || chars[i + 2] == '(') {
                    return None;
                }
                i += 2;
                while i < len && is_word_space(chars[i]) {
                    i += 1;
                }
                if i >= len || is_line_break(chars[i]) {
                    return None;
                }
                let (_, next_i) = parse_word(&chars, i)?;
                has_stdin_redirect = true;
                i = next_i;
                continue;
            }
            return None;
        }

        let (word, next_i) = parse_word(&chars, i)?;
        i = next_i;

        // If the word was attached directly to a trailing stdin/stderr redir we already stopped inside parse_word.
        if i < len && chars[i] == '>' {
            // Only allow `2>` which we handle above; attached `foo>bar` is a stdout redirect.
            return None;
        }

        words.push(word);

        // If immediately after a word there's `<` without space, handle in next iteration.
        if i < len && chars[i] == '<' && i + 1 < len && chars[i + 1] == '<' {
            return None;
        }
    }

    if words.is_empty() {
        None
    } else {
        Some((words, has_stdin_redirect))
    }
}

fn parse_word(chars: &[char], mut i: usize) -> Option<(String, usize)> {
    let len = chars.len();
    let mut word = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut saw_any = false;

    while i < len {
        let ch = chars[i];
        if in_single {
            if ch == '\'' {
                in_single = false;
            } else {
                word.push(ch);
            }
            i += 1;
            continue;
        }
        if in_double {
            match ch {
                '"' => {
                    in_double = false;
                    i += 1;
                }
                '\\' => {
                    if i + 1 >= len {
                        return None;
                    }
                    let next = chars[i + 1];
                    match next {
                        '\n' => {
                            // POSIX line continuation inside double quotes.
                            i += 2;
                        }
                        '$' | '`' | '"' | '\\' => {
                            word.push(next);
                            i += 2;
                        }
                        _ => {
                            word.push('\\');
                            word.push(next);
                            i += 2;
                        }
                    }
                }
                '`' => return None,
                '$' if i + 1 < len && chars[i + 1] == '(' => return None,
                _ => {
                    word.push(ch);
                    i += 1;
                }
            }
            continue;
        }

        if is_line_break(ch) {
            return None;
        }
        if is_word_space(ch) {
            break;
        }
        match ch {
            '|' | ';' | '&' | '>' | '<' | '(' | ')' | '{' | '}' | '`' => break,
            '$' if i + 1 < len && chars[i + 1] == '(' => return None,
            '\'' => {
                in_single = true;
                saw_any = true;
                i += 1;
            }
            '"' => {
                in_double = true;
                saw_any = true;
                i += 1;
            }
            '\\' => {
                if i + 1 >= len {
                    return None;
                }
                word.push(chars[i + 1]);
                saw_any = true;
                i += 2;
            }
            _ => {
                word.push(ch);
                saw_any = true;
                i += 1;
            }
        }
    }

    if in_single || in_double {
        return None;
    }
    if !saw_any {
        return None;
    }
    Some((word, i))
}

/// Strips wrapper flags that precede the wrapped command. Returns the index of the wrapped
/// command word, or `None` if the wrapper terminates with no command (e.g. `sudo -l` or `--help`).
fn skip_wrapper_flags(wrapper: &str, words: &[String], mut idx: usize) -> Option<usize> {
    while idx < words.len() {
        let w = words[idx].as_str();
        if w == "--" {
            idx += 1;
            break;
        }
        if is_env_assignment(w) {
            if matches!(wrapper, "env" | "sudo" | "doas") {
                idx += 1;
                continue;
            }
            break;
        }
        if !w.starts_with('-') || w == "-" {
            break;
        }
        match wrapper {
            "sudo" => match w {
                "-h" | "--help" | "-V" | "--version" | "-l" | "--list" | "-v" | "--validate"
                | "-K" | "--remove-timestamp" | "-e" | "--edit" => return None,
                "-u" | "--user" | "-g" | "--group" | "-C" | "--close-from" | "-D" | "--chdir"
                | "-p" | "--prompt" | "-r" | "--role" | "-t" | "--type" | "-U"
                | "--other-user" | "-R" | "--chroot" | "-T" | "--command-timeout" => {
                    idx += 2;
                }
                s if s.starts_with('-') && !s.starts_with("--") && s.len() > 2 => {
                    for ch in s[1..].chars() {
                        match ch {
                            'e' | 'l' | 'v' | 'V' | 'K' | 'h' => return None,
                            // Options taking an argument consume the rest of the group.
                            'u' | 'g' | 'C' | 'D' | 'p' | 'r' | 't' | 'U' | 'R' | 'T' => break,
                            _ => {}
                        }
                    }
                    idx += 1;
                }
                _ => idx += 1,
            },
            "doas" => match w {
                "-u" | "-C" => idx += 2,
                _ => idx += 1,
            },
            "env" => match w {
                "-u" | "--unset" | "-C" | "--chdir" => idx += 2,
                "-S" | "--split-string" | "--version" | "--help" => return None,
                s if s.starts_with("-S") || s.starts_with("--split-string=") => return None,
                _ => idx += 1,
            },
            "nice" => match w {
                "-n" | "--adjustment" => idx += 2,
                _ => idx += 1,
            },
            "time" => match w {
                "-f" | "--format" | "-o" | "--output" => idx += 2,
                _ => idx += 1,
            },
            "caffeinate" => match w {
                "-t" | "-w" => idx += 2,
                _ => idx += 1,
            },
            "command" => match w {
                "-v" | "-V" => return None,
                _ => idx += 1,
            },
            "npx" | "bunx" | "pnpx" | "uvx" | "pipx" => match w {
                "-p" | "--package" | "--from" | "--with" | "--python" | "--spec" => idx += 2,
                "-h" | "--help" | "-V" | "--version" => return None,
                _ => idx += 1,
            },
            _ => idx += 1,
        }
    }
    if idx < words.len() {
        Some(idx)
    } else {
        None
    }
}

/// Normalizes a shell command line into a [`NormalizedCommand`] suitable for matching lenses.
///
/// Returns `None` for empty lines, non-simple commands (pipelines, lists, stdout redirects,
/// subshells, heredocs, command substitutions), or wrapper invocations with no target command.
pub fn normalize_command(raw: &str) -> Option<NormalizedCommand> {
    let (words, has_stdin_redirect) = split_simple_command_inner(raw)?;
    let mut idx = 0usize;

    // Repeatedly strip leading env assignments and known wrappers.
    let mut hops = 0usize;
    while idx < words.len() && hops < 16 {
        hops += 1;
        let current = words[idx].as_str();
        if is_env_assignment(current) {
            idx += 1;
            continue;
        }
        let base = program_basename(current);
        if WRAPPERS.contains(&base) {
            idx = skip_wrapper_flags(base, &words, idx + 1)?;
            continue;
        }
        break;
    }

    if idx >= words.len() {
        return None;
    }
    let program = program_basename(&words[idx]).to_owned();
    if program.is_empty() {
        return None;
    }
    let args = words[idx + 1..].to_vec();
    let line = if args.is_empty() {
        program.clone()
    } else {
        let mut s = String::with_capacity(program.len() + args.iter().map(|a| a.len() + 1).sum::<usize>());
        s.push_str(&program);
        for arg in &args {
            s.push(' ');
            s.push_str(arg);
        }
        s
    };
    Some(NormalizedCommand {
        program,
        args,
        line,
        has_stdin_redirect,
    })
}

/// Matches `text` against a glob `pattern` supporting `*` (any sequence) and `?` (any char).
///
/// Iterative O(N*M) matcher with zero backtracking blowup and zero recursion.
pub fn match_glob(pattern: &str, text: &str) -> bool {
    let pat: Vec<char> = pattern.chars().collect();
    let txt: Vec<char> = text.chars().collect();
    let (mut p, mut t) = (0usize, 0usize);
    let mut star_idx: Option<usize> = None;
    let mut match_idx = 0usize;

    while t < txt.len() {
        if p < pat.len() && (pat[p] == '?' || (pat[p] != '*' && pat[p] == txt[t])) {
            p += 1;
            t += 1;
        } else if p < pat.len() && pat[p] == '*' {
            star_idx = Some(p);
            match_idx = t;
            p += 1;
        } else if let Some(si) = star_idx {
            p = si + 1;
            match_idx += 1;
            t = match_idx;
        } else {
            return false;
        }
    }
    while p < pat.len() && pat[p] == '*' {
        p += 1;
    }
    p == pat.len()
}
