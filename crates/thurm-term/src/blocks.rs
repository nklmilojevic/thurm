//! Semantic command blocks built passively on OSC 133 / 633 shell-integration marks,
//! plus non-destructive scrollback folding and coordinate projection.

use std::collections::VecDeque;

use crate::program_status::invisible_format;
use crate::vt;

pub const MAX_COMMAND_BLOCKS: usize = 512;
pub const MAX_COMMAND_LINE_BYTES: usize = 4096;
pub const MAX_BLOCK_EXTRACT_BYTES: usize = 512 * 1024;
pub const MAX_FAILURE_CONTEXT_LINES: usize = 120;
pub const MAX_FAILURE_CONTEXT_BYTES: usize = 16 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlockPhase {
    /// Saw OSC 133;A (and optionally 133;B), waiting for 133;C.
    Prompt,
    /// Saw OSC 133;C (and optionally 633;E), waiting for 133;D.
    Running,
    /// Saw OSC 133;D or finalized when the next 133;A arrived.
    Finished,
}

pub(crate) struct TabSpan {
    pub(crate) start: vt::Tracked,
    pub(crate) last: vt::Tracked,
    pub(crate) width: usize,
}

pub struct CommandBlock {
    pub id: u64,
    /// Authoritative daemon-assigned block ID when synchronized via attach replay.
    pub daemon_id: Option<u64>,
    pub phase: BlockPhase,
    pub command_line: Option<String>,
    /// Sanitized command line preserving trailing spaces for lens matching (e.g. `rg foo\ `).
    pub(crate) lens_command_line: Option<String>,
    /// True when `lens_command_line` came from the input grid fallback rather than `633;E`.
    pub(crate) lens_command_from_grid: bool,
    pub exit_code: Option<i32>,
    pub started_at: Option<web_time::Instant>,
    pub finished_at: Option<web_time::Instant>,
    pub duration_ms: Option<u64>,
    pub folded: bool,
    pub has_output: bool,
    /// True if alternate screen or interactive mode activated while this block was running
    /// (suppresses lens extraction).
    pub(crate) used_alt_screen: bool,
    pub(crate) output_below_prompt: bool,
    pub(crate) inline_output_col: Option<usize>,
    pub(crate) pre_c_tail_hash: Option<u64>,
    pub(crate) last_end_row: usize,
    pub(crate) end_col: usize,
    pub(crate) zero_sb_anchor_scroll: u64,
    /// True once a finished block's anchors and wrap-extended end have all moved strictly into
    /// scrollback (`< history`), so active-screen mutations cannot alter its layout. Reset on
    /// resize/config changes that may reflow scrollback rows back onto the active screen.
    pub(crate) fully_in_scrollback: bool,
    pub(crate) prompt_anchor: Option<vt::Tracked>,
    pub(crate) input_anchor: Option<vt::Tracked>,
    pub(crate) command_end_anchor: Option<vt::Tracked>,
    pub(crate) output_anchor: Option<vt::Tracked>,
    pub(crate) end_anchor: Option<vt::Tracked>,
    /// Reflow-aware tracked endpoints `(first_cell, last_cell, width)` for each horizontal tab.
    pub(crate) tab_spans: Vec<TabSpan>,
}

/// Resolved snapshot-relative / history-relative coordinates emitted for FFI/UI.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommandBlockView {
    pub id: u64,
    pub daemon_id: Option<u64>,
    pub phase: BlockPhase,
    pub command: String,
    pub exit_code: Option<i32>,
    pub duration_ms: Option<u64>,
    pub folded: bool,
    pub total_output_lines: u32,
    pub hidden_output_lines: u32,
    pub prompt_abs_row: usize,
    pub command_abs_row: usize,
    pub output_abs_row: usize,
    pub end_abs_row: usize,
    pub viewport_prompt_row: Option<i32>,
    pub viewport_end_row: Option<i32>,
}

/// A visible OSC 8 hyperlink span extracted from a command block line (excluding concealed cells).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BlockLensLink {
    pub url: String,
    pub start_col: usize,
    pub end_col: usize,
}

/// One logical line of command block output extracted for command lens parsing.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BlockLensLine {
    pub text: String,
    pub links: Vec<BlockLensLink>,
    /// Non-empty when unoverwritten tab boundaries were recorded on this logical line.
    pub tab_fields: Vec<String>,
}

/// Concealed-blanked snapshot captured at the exact `CommandFinished` boundary for one block.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommandLensSnapshot {
    pub block_id: u64,
    pub command_line: Option<String>,
    pub exit_code: Option<i32>,
    pub lines: Vec<BlockLensLine>,
}

/// Bounded, sanitized failure context extracted from a command block.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BlockFailureContext {
    pub id: u64,
    pub command: String,
    pub exit_code: Option<i32>,
    pub duration_ms: Option<u64>,
    pub cwd: Option<String>,
    pub output_tail: String,
    pub truncated: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ResolvedAnchors {
    pub prompt_abs: usize,
    pub prompt_alive: bool,
    pub command_end_abs: usize,
    pub command_end_col: usize,
    pub command_end_alive: bool,
    pub output_abs: usize,
    pub end_abs: usize,
    pub first_hidden_abs: usize,
    pub foldable: bool,
}

impl CommandBlock {
    /// Resolve current physical history-relative row coordinates from `vt::Tracked` anchors.
    /// Returns `None` if the block's anchors are gone or invalid.
    pub(crate) fn resolve_anchors(&self, physical_total_rows: usize) -> Option<ResolvedAnchors> {
        if physical_total_rows == 0 {
            return None;
        }
        let max_row = physical_total_rows - 1;
        let prompt_pt = self.prompt_anchor.as_ref().and_then(|t| t.screen_point());
        let prompt_alive = prompt_pt.is_some();
        let prompt_abs = prompt_pt.map_or(0, |(_, y)| (y as usize).min(max_row));

        let cmd_end_pt = self
            .command_end_anchor
            .as_ref()
            .and_then(|t| t.screen_point());
        let command_end_alive = cmd_end_pt.is_some();
        let command_end_abs = cmd_end_pt
            .map_or(prompt_abs, |(_, y)| (y as usize).min(max_row))
            .max(prompt_abs);
        let command_end_col = cmd_end_pt.map_or(0, |(x, _)| x as usize);

        let output_pt = self.output_anchor.as_ref().and_then(|t| t.screen_point());
        let output_abs = match self.phase {
            BlockPhase::Prompt => prompt_abs,
            BlockPhase::Running | BlockPhase::Finished => {
                if !prompt_alive && output_pt.is_none() {
                    0
                } else {
                    output_pt
                        .map_or(command_end_abs, |(_, y)| (y as usize).min(max_row))
                        .max(prompt_abs)
                }
            }
        };

        let end_abs = match self.phase {
            BlockPhase::Prompt => prompt_abs,
            BlockPhase::Running => output_abs,
            BlockPhase::Finished => {
                if self.has_output {
                    let end_pt = self.end_anchor.as_ref().and_then(|t| t.screen_point())?;
                    (end_pt.1 as usize).min(max_row)
                } else {
                    command_end_abs.max(output_abs)
                }
            }
        };

        let first_hidden_abs = if command_end_alive {
            output_abs.max(command_end_abs.saturating_add(1))
        } else {
            output_abs
        };
        let foldable = self.phase == BlockPhase::Finished
            && self.has_output
            && prompt_alive
            && first_hidden_abs <= end_abs;

        Some(ResolvedAnchors {
            prompt_abs,
            prompt_alive,
            command_end_abs,
            command_end_col,
            command_end_alive,
            output_abs,
            end_abs,
            first_hidden_abs,
            foldable,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct FoldSpan {
    pub block_id: u64,
    pub first_hidden: usize,
    pub end: usize,
    pub proj_row: usize,
    pub hidden_lines: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ProjectedRow {
    Physical(usize),
    Summary {
        block_id: u64,
        physical_first_hidden: usize,
        hidden_lines: u32,
    },
    Blank,
}

/// Pure coordinate projection mapping physical VT rows (`0..physical_total_rows`)
/// to/from folded viewport rows.
#[derive(Clone, Debug, Default)]
pub(crate) struct FoldProjection {
    physical_total_rows: usize,
    projected_total_rows: usize,
    spans: Vec<FoldSpan>,
}

impl FoldProjection {
    pub fn build(
        blocks: &VecDeque<CommandBlock>,
        physical_total_rows: usize,
        mut extend_end: impl FnMut(usize) -> usize,
    ) -> Self {
        let mut raw_spans: Vec<(usize, usize, u64)> = Vec::new();
        for b in blocks {
            if !b.folded {
                continue;
            }
            if let Some(res) = b.resolve_anchors(physical_total_rows) {
                let end_abs = extend_end(res.end_abs);
                let foldable = b.phase == BlockPhase::Finished
                    && b.has_output
                    && res.prompt_alive
                    && res.first_hidden_abs <= end_abs;
                if foldable {
                    raw_spans.push((res.first_hidden_abs, end_abs, b.id));
                }
            }
        }
        raw_spans.sort_by_key(|&(first, end, id)| (first, end, id));

        let mut spans = Vec::with_capacity(raw_spans.len());
        let mut cum_skipped = 0usize;
        let mut min_next_first = 0usize;
        for (first_hidden, end, block_id) in raw_spans {
            if first_hidden < min_next_first || first_hidden > end || end >= physical_total_rows {
                continue;
            }
            let hidden_lines = u32::try_from(end - first_hidden + 1).unwrap_or(u32::MAX);
            let proj_row = first_hidden - cum_skipped;
            spans.push(FoldSpan {
                block_id,
                first_hidden,
                end,
                proj_row,
                hidden_lines,
            });
            cum_skipped += end - first_hidden;
            min_next_first = end + 1;
        }
        let projected_total_rows = physical_total_rows.saturating_sub(cum_skipped);
        Self {
            physical_total_rows,
            projected_total_rows,
            spans,
        }
    }

    pub fn projected_history(&self, viewport_rows: usize) -> usize {
        self.projected_total_rows.saturating_sub(viewport_rows)
    }

    pub fn row_at(&self, proj_abs_row: usize) -> ProjectedRow {
        if proj_abs_row >= self.projected_total_rows {
            return ProjectedRow::Blank;
        }
        let mut cum_skipped = 0usize;
        for span in &self.spans {
            if proj_abs_row < span.proj_row {
                return ProjectedRow::Physical(proj_abs_row + cum_skipped);
            }
            if proj_abs_row == span.proj_row {
                return ProjectedRow::Summary {
                    block_id: span.block_id,
                    physical_first_hidden: span.first_hidden,
                    hidden_lines: span.hidden_lines,
                };
            }
            cum_skipped += span.end - span.first_hidden;
        }
        ProjectedRow::Physical(proj_abs_row + cum_skipped)
    }

    pub fn physical_to_projected(&self, phys_abs_row: usize) -> usize {
        let mut cum_skipped = 0usize;
        for span in &self.spans {
            if phys_abs_row < span.first_hidden {
                return phys_abs_row - cum_skipped;
            }
            if phys_abs_row <= span.end {
                return span.proj_row;
            }
            cum_skipped += span.end - span.first_hidden;
        }
        phys_abs_row - cum_skipped
    }

    pub fn physical_to_projected_line(
        &self,
        phys_line: i32,
        phys_history: usize,
        viewport_rows: usize,
    ) -> i32 {
        let phys_abs = (phys_history as i64 + phys_line as i64)
            .clamp(0, self.physical_total_rows.saturating_sub(1) as i64) as usize;
        let proj_abs = self.physical_to_projected(phys_abs);
        let proj_history = self.projected_history(viewport_rows);
        (proj_abs as i64 - proj_history as i64).clamp(i32::MIN as i64, i32::MAX as i64) as i32
    }

    pub fn is_physical_hidden(&self, phys_abs_row: usize) -> Option<u64> {
        self.spans
            .iter()
            .find(|s| phys_abs_row >= s.first_hidden && phys_abs_row <= s.end)
            .map(|s| s.block_id)
    }

    pub fn overlaps_hidden_lines(&self, start_line: i32, end_line: i32, phys_history: usize) -> bool {
        !self
            .blocks_overlapping_lines(start_line, end_line, phys_history)
            .is_empty()
    }

    pub fn blocks_overlapping_lines(
        &self,
        start_line: i32,
        end_line: i32,
        phys_history: usize,
    ) -> Vec<u64> {
        let (lo, hi) = if start_line <= end_line {
            (start_line, end_line)
        } else {
            (end_line, start_line)
        };
        let lo_abs = (phys_history as i64 + lo as i64).max(0) as usize;
        let hi_abs = (phys_history as i64 + hi as i64).max(0) as usize;
        self.spans
            .iter()
            .filter(|s| lo_abs <= s.end && hi_abs >= s.first_hidden)
            .map(|s| s.block_id)
            .collect()
    }
}

pub(crate) fn truncate_utf8(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

pub(crate) fn truncate_utf8_tail(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut start = s.len() - max_bytes;
    while start < s.len() && !s.is_char_boundary(start) {
        start += 1;
    }
    &s[start..]
}

/// Strip ANSI/OSC/APC/DCS/PM/SOS escape sequences, C0/C1 controls, and bidi/format characters.
fn sanitize_text(s: &str, allow_newlines_and_tabs: bool) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            match chars.peek().copied() {
                Some('[') => {
                    chars.next();
                    for d in chars.by_ref() {
                        if ('\x40'..='\x7e').contains(&d) {
                            break;
                        }
                    }
                }
                Some(k @ (']' | 'P' | 'X' | '^' | '_')) => {
                    chars.next();
                    while let Some(d) = chars.next() {
                        if (k == ']' && d == '\x07')
                            || (d == '\x1b' && chars.peek() == Some(&'\\'))
                        {
                            if d == '\x1b' {
                                chars.next();
                            }
                            break;
                        }
                    }
                }
                Some('\x20'..='\x2f') => {
                    while chars
                        .next_if(|&d| ('\x20'..='\x2f').contains(&d))
                        .is_some()
                    {}
                    chars.next();
                }
                Some(_) => {
                    chars.next();
                }
                None => {}
            }
            continue;
        }
        if invisible_format(c) {
            continue;
        }
        let code = c as u32;
        // 8-bit C1 CSI (0x9B ... 0x40..=0x7E)
        if code == 0x9b {
            for d in chars.by_ref() {
                if ('\x40'..='\x7e').contains(&d) {
                    break;
                }
            }
            continue;
        }
        // 8-bit C1 DCS (0x90), SOS (0x98), OSC (0x9D), PM (0x9E), APC (0x9F) ... ST (0x9C or ESC \)
        if matches!(code, 0x90 | 0x98 | 0x9d | 0x9e | 0x9f) {
            while let Some(d) = chars.next() {
                if d == '\u{009c}'
                    || (code == 0x9d && d == '\x07')
                    || (d == '\x1b' && chars.peek() == Some(&'\\'))
                {
                    if d == '\x1b' {
                        chars.next();
                    }
                    break;
                }
            }
            continue;
        }
        if code <= 0x1f || code == 0x7f || (0x80..=0x9f).contains(&code) {
            if allow_newlines_and_tabs {
                if c == '\n' || c == '\t' {
                    out.push(c);
                }
            } else if c == '\t' || c == '\n' || c == '\r' {
                out.push(' ');
            }
            continue;
        }
        if !allow_newlines_and_tabs && matches!(c, '\u{2028}' | '\u{2029}') {
            out.push(' ');
            continue;
        }
        out.push(c);
    }
    out
}

pub(crate) fn sanitize_command_line(s: &str) -> String {
    let cleaned = sanitize_text(s, false);
    let trimmed = cleaned.trim_end();
    truncate_utf8(trimmed, MAX_COMMAND_LINE_BYTES).to_owned()
}

pub(crate) fn sanitize_command_line_preserve_trailing(s: &str) -> String {
    let cleaned = sanitize_text(s, false);
    truncate_utf8(&cleaned, MAX_COMMAND_LINE_BYTES).to_owned()
}

pub(crate) fn sanitize_single_line(s: &str) -> String {
    sanitize_text(s, false).trim().to_owned()
}

pub(crate) fn sanitize_failure_text(s: &str) -> String {
    sanitize_text(s, true)
}

/// Splits a logical lens line into fields at verified unoverwritten tab spans `(start_char, end_char)`.
pub(crate) fn split_tab_fields(text: &str, tabs: &[(usize, usize)]) -> Vec<String> {
    if tabs.is_empty() {
        return Vec::new();
    }
    let char_bytes: Vec<usize> = text.char_indices().map(|(i, _)| i).collect();
    let total_chars = char_bytes.len();
    let byte_at = |col: usize| -> usize {
        if col >= total_chars {
            text.len()
        } else {
            char_bytes[col]
        }
    };
    let mut fields = Vec::with_capacity(tabs.len() + 1);
    let mut pos = 0usize;
    for &(s, e) in tabs {
        if s < pos || e <= s || e > total_chars {
            continue;
        }
        fields.push(text[byte_at(pos)..byte_at(s)].to_owned());
        pos = e;
    }
    fields.push(text[byte_at(pos)..].to_owned());
    fields
}
