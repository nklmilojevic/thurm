//! Scratch-screen line normalizer with ANSI/SGR stripping, `\r` overwrite handling,
//! OSC 8 hyperlink extraction, SGR 8 concealed-text blanking, and interactive abort detection.

use serde::{Deserialize, Serialize};
use thurm_proto::ext::is_forbidden_widget_scalar;

/// Maximum raw capture size accepted by the lens line normalizer (16 MiB).
pub const LENS_MAX_CAPTURE_BYTES: usize = 16 * 1024 * 1024;

/// Maximum number of normalized lines retained for a single capture.
pub const LENS_MAX_NORMALIZED_LINES: usize = 65_536;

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
    /// Raw capture exceeded [`LENS_MAX_CAPTURE_BYTES`] or [`LENS_MAX_NORMALIZED_LINES`].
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
    /// Field slices separated by raw `\t` bytes when the line contained un-overwritten tabs.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tab_fields: Vec<String>,
}

/// Validates an OSC 8 hyperlink URL: permits only `http://` and `https://` without userinfo.
pub fn validate_osc8_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_LINK_URL_BYTES {
        return None;
    }
    thurm_proto::ext::validate_widget_url(trimmed).ok()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TabKind {
    None,
    Start,
    Pad,
}

#[derive(Clone, Copy)]
struct Cell {
    ch: char,
    link: Option<u16>,
    tab: TabKind,
}

impl Default for Cell {
    fn default() -> Self {
        Self {
            ch: ' ',
            link: None,
            tab: TabKind::None,
        }
    }
}

struct LineBuilder {
    cells: Vec<Cell>,
    col: usize,
    link_pool: Vec<String>,
    active_link_idx: Option<u16>,
}

impl LineBuilder {
    fn new(inherited_link: Option<&str>) -> Self {
        let mut b = Self {
            cells: Vec::new(),
            col: 0,
            link_pool: Vec::new(),
            active_link_idx: None,
        };
        if let Some(url) = inherited_link {
            b.set_active_link(url);
        }
        b
    }

    fn set_active_link(&mut self, url: &str) {
        if let Some(pos) = self.link_pool.iter().position(|u| u == url) {
            self.active_link_idx = u16::try_from(pos).ok();
            return;
        }
        if self.link_pool.len() >= MAX_LINKS_PER_LINE {
            self.active_link_idx = None;
            return;
        }
        let Ok(idx) = u16::try_from(self.link_pool.len()) else {
            self.active_link_idx = None;
            return;
        };
        self.link_pool.push(url.to_owned());
        self.active_link_idx = Some(idx);
    }

    fn clear_active_link(&mut self) {
        self.active_link_idx = None;
    }

    fn write_cell(&mut self, ch: char, concealed: bool, tab: TabKind) {
        let out = Cell {
            ch: if concealed { ' ' } else { ch },
            link: if concealed { None } else { self.active_link_idx },
            tab,
        };
        if self.col < self.cells.len() {
            self.cells[self.col] = out;
        } else {
            while self.cells.len() < self.col {
                self.cells.push(Cell::default());
            }
            self.cells.push(out);
        }
        self.col += 1;
    }

    fn push_char(&mut self, ch: char, concealed: bool) {
        self.write_cell(ch, concealed, TabKind::None);
    }

    fn push_tab(&mut self, concealed: bool) {
        let spaces = 4 - (self.col % 4);
        for k in 0..spaces {
            let kind = if k == 0 { TabKind::Start } else { TabKind::Pad };
            self.write_cell(' ', concealed, kind);
        }
    }

    fn carriage_return(&mut self) {
        self.col = 0;
    }

    fn finish(self) -> LensLine {
        let mut last_non_space = self.cells.len();
        while last_non_space > 0 && self.cells[last_non_space - 1].ch == ' ' {
            last_non_space -= 1;
        }
        let cells = &self.cells[..last_non_space];
        let mut text = String::with_capacity(cells.len());
        let mut links: Vec<LensLink> = Vec::new();
        let mut has_tab_sep = false;

        let mut cur_link: Option<(u16, usize)> = None;
        for (idx, cell) in cells.iter().enumerate() {
            text.push(cell.ch);
            if cell.tab == TabKind::Start {
                has_tab_sep = true;
            }
            match (cur_link, cell.link) {
                (Some((prev, start)), Some(next)) if prev == next => {
                    let _ = (prev, start);
                }
                (Some((prev, start)), next) => {
                    if links.len() < MAX_LINKS_PER_LINE
                        && let Some(url) = self.link_pool.get(prev as usize)
                    {
                        links.push(LensLink {
                            url: url.clone(),
                            start_col: start,
                            end_col: idx,
                        });
                    }
                    cur_link = next.map(|n| (n, idx));
                }
                (None, Some(next)) => {
                    cur_link = Some((next, idx));
                }
                (None, None) => {}
            }
        }
        if let Some((prev, start)) = cur_link
            && cells.len() > start
            && links.len() < MAX_LINKS_PER_LINE
            && let Some(url) = self.link_pool.get(prev as usize)
        {
            links.push(LensLink {
                url: url.clone(),
                start_col: start,
                end_col: cells.len(),
            });
        }

        let tab_fields = if has_tab_sep {
            let mut fields = Vec::new();
            let mut field = String::new();
            let mut in_tab = false;
            for cell in cells {
                match cell.tab {
                    TabKind::Start => {
                        fields.push(std::mem::take(&mut field));
                        in_tab = true;
                    }
                    TabKind::Pad if in_tab => {}
                    _ => {
                        in_tab = false;
                        field.push(cell.ch);
                    }
                }
            }
            fields.push(field);
            fields
        } else {
            Vec::new()
        };

        LensLine {
            text,
            links,
            tab_fields,
        }
    }
}

fn parse_sgr_code(raw: &str) -> Option<u32> {
    if raw.is_empty() {
        return Some(0);
    }
    if !raw.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    raw.parse::<u32>().ok()
}

fn update_sgr_concealed(params: &str, concealed: &mut bool) {
    if params.is_empty() {
        *concealed = false;
        return;
    }
    let parts: Vec<&str> = params.split(';').collect();
    let mut i = 0;
    while i < parts.len() {
        let part = parts[i];
        // Ignore sub-parameter forms (e.g. `38:2:r:g:b` or `4:3`) so `:8` is never misread as SGR 8.
        if part.contains(':') {
            i += 1;
            continue;
        }
        match parse_sgr_code(part) {
            Some(38 | 48 | 58) => match parts.get(i + 1).copied().and_then(parse_sgr_code) {
                Some(5) => i += 3,
                Some(2) => {
                    if parts.get(i + 2) == Some(&"") {
                        i += 6;
                    } else {
                        i += 5;
                    }
                }
                _ => i += 1,
            },
            Some(0) => {
                *concealed = false;
                i += 1;
            }
            Some(8) => {
                *concealed = true;
                i += 1;
            }
            Some(28) => {
                *concealed = false;
                i += 1;
            }
            _ => {
                i += 1;
            }
        }
    }
}

fn check_csi_abort(params: &str, final_byte: u8) -> Option<CaptureAbort> {
    if final_byte == b'h'
        && let Some(priv_params) = params.strip_prefix('?')
    {
        for mode in priv_params.split(';') {
            if mode.contains(':') {
                continue;
            }
            match parse_sgr_code(mode) {
                Some(1049 | 47 | 1047) => return Some(CaptureAbort::AltScreen),
                Some(1000 | 1002 | 1003 | 1005 | 1006 | 1015 | 1016) => {
                    return Some(CaptureAbort::InteractiveMode);
                }
                _ => {}
            }
        }
    }
    if final_byte == b'n' && parse_sgr_code(params) == Some(6) {
        return Some(CaptureAbort::InteractiveMode);
    }
    None
}

fn handle_osc(payload: &[u8], active_link_url: &mut Option<String>, current: &mut LineBuilder) {
    let text = String::from_utf8_lossy(payload);
    let Some(rest) = text.strip_prefix("8;") else {
        return;
    };
    let Some((_params, uri)) = rest.split_once(';') else {
        return;
    };
    if uri.is_empty() {
        *active_link_url = None;
        current.clear_active_link();
    } else if let Some(valid) = validate_osc8_url(uri) {
        current.set_active_link(&valid);
        *active_link_url = Some(valid);
    } else {
        *active_link_url = None;
        current.clear_active_link();
    }
}

/// Decodes one token from `raw` at `i`: either a valid UTF-8 scalar, a standalone C1 control
/// byte (`0x80..=0x9f`), or `U+FFFD` for an invalid byte. Returns `(scalar, next_index, is_raw_c1)`.
fn next_scalar(raw: &[u8], i: usize) -> (char, usize, bool) {
    let b = raw[i];
    if b < 0x80 {
        return (b as char, i + 1, false);
    }
    let expected = if b & 0xE0 == 0xC0 {
        2
    } else if b & 0xF0 == 0xE0 {
        3
    } else if b & 0xF8 == 0xF0 {
        4
    } else {
        0
    };
    if expected > 0
        && i + expected <= raw.len()
        && let Ok(s) = std::str::from_utf8(&raw[i..i + expected])
        && let Some(ch) = s.chars().next()
    {
        return (ch, i + expected, false);
    }
    if (0x80..=0x9f).contains(&b) {
        return (b as char, i + 1, true);
    }
    ('\u{FFFD}', i + 1, false)
}

/// Scans a control string starting right after its introducer (OSC, DCS, SOS, PM, APC).
/// `allow_bel` MUST be true only for OSC; non-OSC strings terminate only on ST (`ESC \` or C1 ST).
/// Returns `(payload_end_exclusive, next_index)`.
fn scan_control_string(raw: &[u8], start: usize, allow_bel: bool) -> (usize, usize) {
    let mut i = start;
    while i < raw.len() {
        let b = raw[i];
        if allow_bel && b == 0x07 {
            return (i, i + 1);
        }
        if b == 0x1b && i + 1 < raw.len() && raw[i + 1] == b'\\' {
            return (i, i + 2);
        }
        if b == 0x9c {
            return (i, i + 1);
        }
        // UTF-8 encoded U+009C (0xC2 0x9C)
        if b == 0xC2 && i + 1 < raw.len() && raw[i + 1] == 0x9C {
            return (i, i + 2);
        }
        let (_ch, next_i, _) = next_scalar(raw, i);
        i = next_i;
    }
    (raw.len(), raw.len())
}

fn scan_csi(raw: &[u8], start: usize) -> (&[u8], u8, usize) {
    let mut i = start;
    while i < raw.len() {
        let b = raw[i];
        i += 1;
        if (b'@'..=b'~').contains(&b) {
            return (&raw[start..i - 1], b, i);
        }
    }
    (&raw[start..raw.len()], 0, raw.len())
}

fn push_line(
    line: LensLine,
    lines: &mut Vec<LensLine>,
    pending_blanks: &mut usize,
    raw_len: usize,
) -> Result<(), CaptureAbort> {
    if line.text.is_empty() {
        *pending_blanks = pending_blanks.saturating_add(1);
        return Ok(());
    }
    let needed = lines.len().saturating_add(*pending_blanks).saturating_add(1);
    if needed > LENS_MAX_NORMALIZED_LINES {
        return Err(CaptureAbort::Oversized { bytes: raw_len });
    }
    if *pending_blanks > 0 {
        lines.resize_with(lines.len() + *pending_blanks, LensLine::default);
        *pending_blanks = 0;
    }
    lines.push(line);
    Ok(())
}

/// Normalizes raw command output bytes into [`LensLine`]s.
///
/// - Enforces [`LENS_MAX_CAPTURE_BYTES`] and [`LENS_MAX_NORMALIZED_LINES`].
/// - Aborts on alternate-screen and interactive terminal escape sequences.
/// - Strips ANSI/CSI/OSC/DCS/APC escapes (including raw 8-bit C1 forms).
/// - Blanks SGR 8 concealed text to spaces and strips hyperlinks over concealed cells.
/// - Resolves `\r` progress-bar overwrites and removes overwritten OSC 8 spans.
/// - Preserves validated `http`/`https` OSC 8 hyperlinks across LF/CRLF line breaks.
/// - Preserves explicit newlines (does not infer soft-wrapping from column width alone).
/// - Preserves raw `\t` field boundaries in [`LensLine::tab_fields`].
pub fn normalize_lines_with_cols(
    raw: &[u8],
    _wrap_cols: Option<usize>,
) -> Result<Vec<LensLine>, CaptureAbort> {
    let mut concealed = false;
    let mut active_link_url: Option<String> = None;
    normalize_lines_with_state(raw, &mut concealed, &mut active_link_url)
}

fn normalize_lines_with_state(
    raw: &[u8],
    concealed: &mut bool,
    active_link_url: &mut Option<String>,
) -> Result<Vec<LensLine>, CaptureAbort> {
    if raw.len() > LENS_MAX_CAPTURE_BYTES {
        return Err(CaptureAbort::Oversized { bytes: raw.len() });
    }
    let len = raw.len();
    let mut i = 0usize;
    let mut lines: Vec<LensLine> = Vec::new();
    let mut pending_blanks = 0usize;
    let mut current = LineBuilder::new(active_link_url.as_deref());

    while i < len {
        let (ch, next_i, is_raw_c1) = next_scalar(raw, i);
        match ch {
            '\x1b' => {
                if i + 1 >= len {
                    break;
                }
                let next = raw[i + 1];
                match next {
                    b'[' => {
                        let (params_bytes, final_byte, after) = scan_csi(raw, i + 2);
                        let params = String::from_utf8_lossy(params_bytes);
                        if let Some(abort) = check_csi_abort(&params, final_byte) {
                            return Err(abort);
                        }
                        if final_byte == b'm' {
                            update_sgr_concealed(&params, concealed);
                        }
                        i = after;
                    }
                    b']' => {
                        let (end, after) = scan_control_string(raw, i + 2, true);
                        handle_osc(&raw[i + 2..end], active_link_url, &mut current);
                        i = after;
                    }
                    b'P' | b'X' | b'^' | b'_' => {
                        let (_end, after) = scan_control_string(raw, i + 2, false);
                        i = after;
                    }
                    b'=' => {
                        // DECKPAM (application keypad mode) indicates an interactive TUI.
                        return Err(CaptureAbort::InteractiveMode);
                    }
                    _ => {
                        i += 2;
                        while i < len && (b' '..=b'/').contains(&raw[i - 1]) {
                            i += 1;
                        }
                    }
                }
            }
            '\u{009b}' => {
                let (params_bytes, final_byte, after) = scan_csi(raw, next_i);
                let params = String::from_utf8_lossy(params_bytes);
                if let Some(abort) = check_csi_abort(&params, final_byte) {
                    return Err(abort);
                }
                if final_byte == b'm' {
                    update_sgr_concealed(&params, concealed);
                }
                i = after;
            }
            '\u{009d}' | '\u{0090}' | '\u{0098}' | '\u{009e}' | '\u{009f}' => {
                let is_osc = ch == '\u{009d}';
                let (end, after) = scan_control_string(raw, next_i, is_osc);
                if is_osc {
                    handle_osc(&raw[next_i..end], active_link_url, &mut current);
                }
                i = after;
            }
            '\r' => {
                if next_i < len && raw[next_i] == b'\n' {
                    push_line(current.finish(), &mut lines, &mut pending_blanks, len)?;
                    current = LineBuilder::new(active_link_url.as_deref());
                    i = next_i + 1;
                } else {
                    current.carriage_return();
                    i = next_i;
                }
            }
            '\n' => {
                push_line(current.finish(), &mut lines, &mut pending_blanks, len)?;
                current = LineBuilder::new(active_link_url.as_deref());
                i = next_i;
            }
            '\t' => {
                current.push_tab(*concealed);
                i = next_i;
            }
            _ if is_raw_c1 => {
                i = next_i;
            }
            c if is_forbidden_widget_scalar(c, false) => {
                i = next_i;
            }
            c => {
                current.push_char(c, *concealed);
                i = next_i;
            }
        }
    }

    if !current.cells.is_empty() {
        let last = current.finish();
        if !last.text.is_empty() {
            push_line(last, &mut lines, &mut pending_blanks, len)?;
        }
    }

    Ok(lines)
}

/// Normalizes physical terminal rows with explicit soft-wrap flags into logical [`LensLine`]s.
pub fn normalize_grid_rows(rows: &[(impl AsRef<[u8]>, bool)]) -> Result<Vec<LensLine>, CaptureAbort> {
    let mut out: Vec<LensLine> = Vec::new();
    let mut current = LensLine::default();
    let mut has_current = false;
    let mut concealed = false;
    let mut active_link_url: Option<String> = None;
    let total_bytes: usize = rows.iter().map(|(b, _)| b.as_ref().len()).sum();
    if total_bytes > LENS_MAX_CAPTURE_BYTES {
        return Err(CaptureAbort::Oversized { bytes: total_bytes });
    }
    for (bytes, wrapped) in rows {
        let mut parsed =
            normalize_lines_with_state(bytes.as_ref(), &mut concealed, &mut active_link_url)?;
        let text = if parsed.is_empty() {
            LensLine::default()
        } else if parsed.len() == 1 {
            parsed.pop().expect("len == 1")
        } else {
            return Err(CaptureAbort::Oversized { bytes: total_bytes });
        };
        if has_current {
            let offset = current.text.chars().count();
            current.text.push_str(&text.text);
            for mut link in text.links {
                if current.links.len() >= MAX_LINKS_PER_LINE {
                    break;
                }
                link.start_col += offset;
                link.end_col += offset;
                current.links.push(link);
            }
        } else {
            current = text;
            has_current = true;
        }
        if !*wrapped {
            if out.len() >= LENS_MAX_NORMALIZED_LINES {
                return Err(CaptureAbort::Oversized { bytes: total_bytes });
            }
            out.push(std::mem::take(&mut current));
            has_current = false;
        }
    }
    if has_current {
        if out.len() >= LENS_MAX_NORMALIZED_LINES {
            return Err(CaptureAbort::Oversized { bytes: total_bytes });
        }
        out.push(current);
    }
    while out.last().is_some_and(|l| l.text.is_empty()) {
        out.pop();
    }
    Ok(out)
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
