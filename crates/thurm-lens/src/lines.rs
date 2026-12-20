//! Scratch-screen line normalizer with ANSI/SGR stripping, `\r` overwrite handling,
//! OSC 8 hyperlink extraction, SGR 8 concealed-text blanking, and interactive abort detection.

use serde::{Deserialize, Serialize};
use thurm_proto::ext::is_forbidden_widget_scalar;

/// Maximum raw capture size accepted by the lens line normalizer (16 MiB).
pub const LENS_MAX_CAPTURE_BYTES: usize = 16 * 1024 * 1024;

/// Maximum length of a validated OSC 8 hyperlink URL.
const MAX_LINK_URL_BYTES: usize = 2048;

/// Maximum number of hyperlinks preserved on a single normalized line.
const MAX_LINKS_PER_LINE: usize = 64;

/// Reason a lens capture aborted cleanly so raw terminal output stays untouched.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CaptureAbort {
    /// Alternate screen mode (`?1049h`, `?47h`, `?1047h`) detected.
    AltScreen,
    /// Interactive terminal mode (mouse reporting, keypad application mode, DSR) detected.
    InteractiveMode,
    /// Raw capture exceeded [`LENS_MAX_CAPTURE_BYTES`].
    Oversized { bytes: usize },
}

/// A validated OSC 8 hyperlink attached to a normalized line.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LensLink {
    pub url: String,
    pub start_col: usize,
    pub end_col: usize,
}

/// One normalized line of command output with concealed text blanked and ANSI stripped.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LensLine {
    pub text: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub links: Vec<LensLink>,
}

/// Validates an OSC 8 hyperlink URL: permits only `http://`, `https://`, and `file://`.
pub fn validate_osc8_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_LINK_URL_BYTES {
        return None;
    }
    if trimmed
        .chars()
        .any(|c| c.is_whitespace() || is_forbidden_widget_scalar(c, false))
    {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("https://") {
        let rest = &trimmed["https://".len()..];
        if rest.is_empty() {
            return None;
        }
        Some(format!("https://{rest}"))
    } else if lower.starts_with("http://") {
        let rest = &trimmed["http://".len()..];
        if rest.is_empty() {
            return None;
        }
        Some(format!("http://{rest}"))
    } else if lower.starts_with("file://") {
        let rest = &trimmed["file://".len()..];
        if rest.is_empty() {
            return None;
        }
        Some(format!("file://{rest}"))
    } else {
        None
    }
}

struct ActiveLink {
    url: String,
    start_col: usize,
}

struct LineBuilder {
    cells: Vec<char>,
    col: usize,
    links: Vec<LensLink>,
    active_link: Option<ActiveLink>,
}

impl LineBuilder {
    fn new() -> Self {
        Self {
            cells: Vec::new(),
            col: 0,
            links: Vec::new(),
            active_link: None,
        }
    }

    fn push_char(&mut self, ch: char, concealed: bool) {
        let out = if concealed { ' ' } else { ch };
        if self.col < self.cells.len() {
            self.cells[self.col] = out;
        } else {
            while self.cells.len() < self.col {
                self.cells.push(' ');
            }
            self.cells.push(out);
        }
        self.col += 1;
    }

    fn carriage_return(&mut self) {
        self.close_link();
        self.col = 0;
    }

    fn open_link(&mut self, url: String) {
        self.close_link();
        self.active_link = Some(ActiveLink {
            url,
            start_col: self.col,
        });
    }

    fn close_link(&mut self) {
        if let Some(link) = self.active_link.take()
            && self.col > link.start_col
            && self.links.len() < MAX_LINKS_PER_LINE
        {
            self.links.push(LensLink {
                url: link.url,
                start_col: link.start_col,
                end_col: self.col,
            });
        }
    }

    fn finish(mut self) -> LensLine {
        self.close_link();
        let mut text: String = self.cells.into_iter().collect();
        let trimmed_len = text.trim_end_matches(' ').len();
        text.truncate(trimmed_len);
        let max_chars = text.chars().count();
        self.links.retain(|l| l.start_col < max_chars);
        for l in &mut self.links {
            if l.end_col > max_chars {
                l.end_col = max_chars;
            }
        }
        LensLine {
            text,
            links: self.links,
        }
    }
}

fn update_sgr_concealed(params: &str, concealed: &mut bool) {
    if params.is_empty() {
        *concealed = false;
        return;
    }
    for part in params.split(';') {
        // Ignore sub-parameter forms (e.g. `38:2:r:g:b` or `4:3`) so `:8` is never misread as SGR 8.
        if part.contains(':') {
            continue;
        }
        match part {
            "" | "0" => *concealed = false,
            "8" => *concealed = true,
            "28" => *concealed = false,
            _ => {}
        }
    }
}

fn check_csi_abort(params: &str, final_byte: char) -> Option<CaptureAbort> {
    if final_byte == 'h' && let Some(priv_params) = params.strip_prefix('?') {
        for mode in priv_params.split(';') {
            match mode {
                "1049" | "47" | "1047" => return Some(CaptureAbort::AltScreen),
                "1000" | "1002" | "1003" | "1005" | "1006" | "1015" => {
                    return Some(CaptureAbort::InteractiveMode);
                }
                _ => {}
            }
        }
    }
    if final_byte == 'n' && params == "6" {
        return Some(CaptureAbort::InteractiveMode);
    }
    None
}

fn handle_osc(payload: &str, current: &mut LineBuilder) {
    let Some(rest) = payload.strip_prefix("8;") else {
        return;
    };
    let Some((_params, uri)) = rest.split_once(';') else {
        return;
    };
    if uri.is_empty() {
        current.close_link();
    } else if let Some(valid) = validate_osc8_url(uri) {
        current.open_link(valid);
    } else {
        current.close_link();
    }
}

/// Normalizes raw command output bytes into [`LensLine`]s.
///
/// - Enforces [`LENS_MAX_CAPTURE_BYTES`].
/// - Aborts on alternate-screen and interactive terminal escape sequences.
/// - Strips ANSI/CSI/OSC/DCS/APC escapes.
/// - Blanks SGR 8 concealed text to spaces.
/// - Resolves `\r` progress-bar overwrites.
/// - Preserves validated `http`/`https`/`file` OSC 8 hyperlinks.
/// - Joins soft-wrapped lines when `wrap_cols` is supplied and a line exactly fills `wrap_cols`
///   with non-whitespace right at the margin.
pub fn normalize_lines_with_cols(
    raw: &[u8],
    wrap_cols: Option<usize>,
) -> Result<Vec<LensLine>, CaptureAbort> {
    if raw.len() > LENS_MAX_CAPTURE_BYTES {
        return Err(CaptureAbort::Oversized { bytes: raw.len() });
    }
    let decoded = String::from_utf8_lossy(raw);
    let chars: Vec<char> = decoded.chars().collect();
    let len = chars.len();
    let mut i = 0usize;
    let mut lines: Vec<LensLine> = Vec::new();
    let mut current = LineBuilder::new();
    let mut concealed = false;

    while i < len {
        let ch = chars[i];
        match ch {
            '\x1b' => {
                if i + 1 >= len {
                    break;
                }
                let next = chars[i + 1];
                match next {
                    '[' => {
                        i += 2;
                        let start = i;
                        let mut final_byte = '\0';
                        while i < len {
                            let c = chars[i];
                            i += 1;
                            if ('@'..='~').contains(&c) {
                                final_byte = c;
                                break;
                            }
                        }
                        let end = if final_byte != '\0' { i - 1 } else { i };
                        let params: String = chars[start..end].iter().collect();
                        if let Some(abort) = check_csi_abort(&params, final_byte) {
                            return Err(abort);
                        }
                        if final_byte == 'm' {
                            update_sgr_concealed(&params, &mut concealed);
                        }
                    }
                    ']' => {
                        i += 2;
                        let start = i;
                        while i < len {
                            let c = chars[i];
                            if c == '\x07' || c == '\u{009c}' {
                                let payload: String = chars[start..i].iter().collect();
                                handle_osc(&payload, &mut current);
                                i += 1;
                                break;
                            }
                            if c == '\x1b' && i + 1 < len && chars[i + 1] == '\\' {
                                let payload: String = chars[start..i].iter().collect();
                                handle_osc(&payload, &mut current);
                                i += 2;
                                break;
                            }
                            i += 1;
                        }
                    }
                    'P' | 'X' | '^' | '_' => {
                        i += 2;
                        while i < len {
                            let c = chars[i];
                            if c == '\x07' || c == '\u{009c}' {
                                i += 1;
                                break;
                            }
                            if c == '\x1b' && i + 1 < len && chars[i + 1] == '\\' {
                                i += 2;
                                break;
                            }
                            i += 1;
                        }
                    }
                    '=' => {
                        // DECKPAM (application keypad mode) indicates an interactive TUI.
                        return Err(CaptureAbort::InteractiveMode);
                    }
                    _ => {
                        i += 2;
                        while i < len && (' '..='/').contains(&chars[i - 1]) {
                            i += 1;
                        }
                    }
                }
            }
            '\u{009b}' => {
                i += 1;
                let start = i;
                let mut final_byte = '\0';
                while i < len {
                    let c = chars[i];
                    i += 1;
                    if ('@'..='~').contains(&c) {
                        final_byte = c;
                        break;
                    }
                }
                let end = if final_byte != '\0' { i - 1 } else { i };
                let params: String = chars[start..end].iter().collect();
                if let Some(abort) = check_csi_abort(&params, final_byte) {
                    return Err(abort);
                }
                if final_byte == 'm' {
                    update_sgr_concealed(&params, &mut concealed);
                }
            }
            '\u{009d}' | '\u{0090}' | '\u{0098}' | '\u{009e}' | '\u{009f}' => {
                let is_osc = ch == '\u{009d}';
                i += 1;
                let start = i;
                while i < len {
                    let c = chars[i];
                    if c == '\x07' || c == '\u{009c}' {
                        if is_osc {
                            let payload: String = chars[start..i].iter().collect();
                            handle_osc(&payload, &mut current);
                        }
                        i += 1;
                        break;
                    }
                    if c == '\x1b' && i + 1 < len && chars[i + 1] == '\\' {
                        if is_osc {
                            let payload: String = chars[start..i].iter().collect();
                            handle_osc(&payload, &mut current);
                        }
                        i += 2;
                        break;
                    }
                    i += 1;
                }
            }
            '\r' => {
                if i + 1 < len && chars[i + 1] == '\n' {
                    lines.push(current.finish());
                    current = LineBuilder::new();
                    i += 2;
                } else {
                    current.carriage_return();
                    i += 1;
                }
            }
            '\n' => {
                lines.push(current.finish());
                current = LineBuilder::new();
                i += 1;
            }
            '\t' => {
                let spaces = 4 - (current.col % 4);
                for _ in 0..spaces {
                    current.push_char(' ', concealed);
                }
                i += 1;
            }
            c if is_forbidden_widget_scalar(c, false) => {
                i += 1;
            }
            c => {
                current.push_char(c, concealed);
                i += 1;
            }
        }
    }

    if !current.cells.is_empty() || lines.is_empty() {
        let last = current.finish();
        if !last.text.is_empty() || !lines.is_empty() {
            lines.push(last);
        }
    }

    // Trim trailing empty lines.
    while lines.last().is_some_and(|l| l.text.is_empty()) {
        lines.pop();
    }

    // Join soft-wrapped lines when caller provides viewport width.
    if let Some(cols) = wrap_cols.filter(|&c| c >= 20) {
        let mut joined: Vec<LensLine> = Vec::with_capacity(lines.len());
        let mut iter = lines.into_iter().peekable();
        while let Some(mut line) = iter.next() {
            while line.text.chars().count() == cols
                && !line.text.ends_with(' ')
                && let Some(next) = iter.peek()
                && !next.text.is_empty()
                && !next.text.starts_with(' ')
            {
                let next = iter.next().expect("peeked");
                let offset = line.text.chars().count();
                line.text.push_str(&next.text);
                for mut link in next.links {
                    if line.links.len() >= MAX_LINKS_PER_LINE {
                        break;
                    }
                    link.start_col += offset;
                    link.end_col += offset;
                    line.links.push(link);
                }
            }
            joined.push(line);
        }
        return Ok(joined);
    }

    Ok(lines)
}

/// Normalizes raw command output bytes with default settings (no soft-wrap heuristic).
pub fn normalize_lines(raw: &[u8]) -> Result<Vec<LensLine>, CaptureAbort> {
    normalize_lines_with_cols(raw, None)
}

/// Normalizes text already extracted from the terminal grid (where soft wraps are already
/// resolved and `A_HIDDEN` cells are already blanked).
pub fn normalize_plain_lines(text: &str) -> Result<Vec<LensLine>, CaptureAbort> {
    normalize_lines(text.as_bytes())
}
