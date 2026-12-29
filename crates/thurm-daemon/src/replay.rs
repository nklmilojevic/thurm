//! Bounded per-pane asciicast v2 (`.cast`) replay ring buffer, SGR-8 / echo-off suppression,
//! and secret-redacted export.

use std::borrow::Cow;
use std::collections::VecDeque;
use std::ops::Range;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use serde::Serialize;
use thurm_proto::{PaneId, PaneSize, ReplayCast};
use thurm_term::redact::{REDACTED, Sgr8StreamFilter, redact_secrets};

/// Maximum UTF-8 output bytes retained per pane in `ReplayRing` (4 MiB).
pub const REPLAY_RING_MAX_BYTES: usize = 4 * 1024 * 1024;
/// Maximum events retained per pane in `ReplayRing`.
pub const REPLAY_RING_MAX_EVENTS: usize = 16_384;
/// Maximum serialized `.cast` document bytes returned by [`ReplayRing::export_cast`] (16 MiB).
pub const REPLAY_EXPORT_MAX_BYTES: usize = 16 * 1024 * 1024;

const COALESCE_WINDOW_US: u64 = 50_000;
const COALESCE_MAX_BYTES: usize = 16 * 1024;
const MAX_SINGLE_EVENT_BYTES: usize = 256 * 1024;
const PASSWORD_MARKER: &str = "[REDACTED: password input]\r\n";

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReplayEvent {
    Output {
        dt_us: u64,
        data: String,
        suppressed: bool,
    },
    Resize {
        dt_us: u64,
        size: PaneSize,
    },
}

impl ReplayEvent {
    fn dt_us(&self) -> u64 {
        match self {
            Self::Output { dt_us, .. } | Self::Resize { dt_us, .. } => *dt_us,
        }
    }
}

/// Snapshot of [`ReplayRing`] cloned under `pane.state` so redaction and asciicast v2
/// serialization can run completely off-lock.
#[derive(Clone, Debug)]
pub struct ReplayExportSnapshot {
    initial_size: PaneSize,
    start_unix: u64,
    events: VecDeque<ReplayEvent>,
    truncated: bool,
}

/// Bounded per-pane asciicast v2 recorder.
pub struct ReplayRing {
    initial_size: PaneSize,
    start: Instant,
    start_unix: u64,
    events: VecDeque<ReplayEvent>,
    total_bytes: usize,
    truncated: bool,
    sgr8_filter: Sgr8StreamFilter,
    utf8_carry: Vec<u8>,
    password_suppressed: bool,
}

impl ReplayRing {
    pub fn new(initial_size: PaneSize) -> Self {
        let start_unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        Self {
            initial_size,
            start: Instant::now(),
            start_unix,
            events: VecDeque::new(),
            total_bytes: 0,
            truncated: false,
            sgr8_filter: Sgr8StreamFilter::new(),
            utf8_carry: Vec::new(),
            password_suppressed: false,
        }
    }

    fn monotonic_dt_us(&self) -> u64 {
        let now = self.start.elapsed().as_micros().min(u64::MAX as u128) as u64;
        self.events.back().map_or(now, |e| now.max(e.dt_us()))
    }

    pub fn push_output(&mut self, vt_bytes: &[u8], password_mode: bool) {
        let dt_us = self.monotonic_dt_us();
        self.push_output_at(vt_bytes, password_mode, dt_us);
    }

    fn push_output_at(&mut self, vt_bytes: &[u8], password_mode: bool, dt_us: u64) {
        let dt_us = self.events.back().map_or(dt_us, |e| dt_us.max(e.dt_us()));
        if password_mode {
            if !self.password_suppressed {
                self.password_suppressed = true;
                self.utf8_carry.clear();
                self.sgr8_filter.reset();
                self.push_output_str(Cow::Borrowed(PASSWORD_MARKER), dt_us, true);
            }
            return;
        }
        self.password_suppressed = false;
        if vt_bytes.is_empty() {
            return;
        }
        let filtered = self.sgr8_filter.filter(vt_bytes);
        let text = self.decode_utf8_stream(filtered);
        if !text.is_empty() {
            self.push_output_str(text, dt_us, false);
        }
    }

    pub fn push_resize(&mut self, size: PaneSize) {
        let dt_us = self.monotonic_dt_us();
        self.push_resize_at(size, dt_us);
    }

    fn push_resize_at(&mut self, size: PaneSize, dt_us: u64) {
        let dt_us = self.events.back().map_or(dt_us, |e| dt_us.max(e.dt_us()));
        self.events.push_back(ReplayEvent::Resize { dt_us, size });
        self.evict_to_cap();
    }

    pub fn reset_filter(&mut self) {
        self.sgr8_filter.reset();
        self.utf8_carry.clear();
    }

    pub fn snapshot_for_export(&self) -> ReplayExportSnapshot {
        ReplayExportSnapshot {
            initial_size: self.initial_size,
            start_unix: self.start_unix,
            events: self.events.clone(),
            truncated: self.truncated,
        }
    }

    #[allow(dead_code)]
    pub fn export_cast(
        &self,
        pane: PaneId,
        title: Option<&str>,
        literal_secret: Option<&str>,
    ) -> ReplayCast {
        let secrets = literal_secret.filter(|s| !s.is_empty());
        let slice = secrets.as_slice();
        self.snapshot_for_export()
            .export_cast_with_secrets(pane, title, slice)
    }

    #[cfg(test)]
    pub(crate) fn total_bytes(&self) -> usize {
        self.total_bytes
    }

    #[cfg(test)]
    pub(crate) fn event_count(&self) -> usize {
        self.events.len()
    }

    #[cfg(test)]
    pub(crate) fn initial_size(&self) -> PaneSize {
        self.initial_size
    }

    #[cfg(test)]
    pub(crate) fn is_truncated(&self) -> bool {
        self.truncated
    }

    fn decode_utf8_stream<'a>(&mut self, bytes: impl Into<Cow<'a, [u8]>>) -> Cow<'a, str> {
        let input = bytes.into();
        if self.utf8_carry.is_empty() {
            match input {
                Cow::Owned(vec) => match String::from_utf8(vec) {
                    Ok(valid) => return Cow::Owned(valid),
                    Err(err) => {
                        let first_err = err.utf8_error();
                        let slice = err.into_bytes();
                        return Cow::Owned(Self::decode_utf8_lossy_with_carry(
                            &mut self.utf8_carry,
                            &slice,
                            first_err,
                        ));
                    }
                },
                Cow::Borrowed(slice) => match std::str::from_utf8(slice) {
                    Ok(valid) => return Cow::Borrowed(valid),
                    Err(first_err) => {
                        return Cow::Owned(Self::decode_utf8_lossy_with_carry(
                            &mut self.utf8_carry,
                            slice,
                            first_err,
                        ));
                    }
                },
            }
        }
        let mut combined = std::mem::take(&mut self.utf8_carry);
        combined.extend_from_slice(&input);
        match String::from_utf8(combined) {
            Ok(valid) => Cow::Owned(valid),
            Err(err) => {
                let first_err = err.utf8_error();
                let slice = err.into_bytes();
                Cow::Owned(Self::decode_utf8_lossy_with_carry(
                    &mut self.utf8_carry,
                    &slice,
                    first_err,
                ))
            }
        }
    }

    fn decode_utf8_lossy_with_carry(
        utf8_carry: &mut Vec<u8>,
        slice: &[u8],
        first_err: std::str::Utf8Error,
    ) -> String {
        let mut out = String::with_capacity(slice.len());
        let mut pos = 0;
        let mut current_err = Some(first_err);
        while pos < slice.len() {
            let err = match current_err.take() {
                Some(err) => err,
                None => match std::str::from_utf8(&slice[pos..]) {
                    Ok(valid) => {
                        out.push_str(valid);
                        break;
                    }
                    Err(err) => err,
                },
            };
            let valid_up_to = err.valid_up_to();
            if valid_up_to > 0 {
                let valid = std::str::from_utf8(&slice[pos..pos + valid_up_to])
                    .expect("valid_up_to is valid UTF-8");
                out.push_str(valid);
                pos += valid_up_to;
            }
            match err.error_len() {
                Some(bad_len) => {
                    out.push('\u{FFFD}');
                    pos += bad_len;
                }
                None => {
                    let rem = &slice[pos..];
                    if rem.len() <= 3 {
                        utf8_carry.extend_from_slice(rem);
                    } else {
                        out.push('\u{FFFD}');
                    }
                    break;
                }
            }
        }
        out
    }

    fn push_output_str(&mut self, text: Cow<'_, str>, dt_us: u64, suppressed: bool) {
        if text.is_empty() {
            return;
        }
        if text.len() > REPLAY_RING_MAX_BYTES {
            for ev in self.events.drain(..) {
                if let ReplayEvent::Resize { size, .. } = ev {
                    self.initial_size = size;
                }
            }
            self.total_bytes = 0;
            self.truncated = true;
            let mut start = text.len() - REPLAY_RING_MAX_BYTES;
            while start < text.len() && !text.is_char_boundary(start) {
                start += 1;
            }
            self.push_chunked(&text[start..], dt_us, suppressed);
            self.evict_to_cap();
            return;
        }
        if text.len() > MAX_SINGLE_EVENT_BYTES {
            self.push_chunked(&text, dt_us, suppressed);
            self.evict_to_cap();
            return;
        }
        if !suppressed
            && let Some(ReplayEvent::Output {
                dt_us: back_dt,
                data,
                suppressed: false,
            }) = self.events.back_mut()
            && dt_us.saturating_sub(*back_dt) <= COALESCE_WINDOW_US
            && data.len().saturating_add(text.len()) <= COALESCE_MAX_BYTES
        {
            data.push_str(&text);
            self.total_bytes = self.total_bytes.saturating_add(text.len());
            self.evict_to_cap();
            return;
        }
        let len = text.len();
        let mut owned = text.into_owned();
        if owned.capacity() > len.saturating_mul(2) && owned.capacity().saturating_sub(len) > 256 {
            owned.shrink_to_fit();
        }
        self.events.push_back(ReplayEvent::Output {
            dt_us,
            data: owned,
            suppressed,
        });
        self.total_bytes = self.total_bytes.saturating_add(len);
        self.evict_to_cap();
    }

    fn push_chunked(&mut self, text: &str, dt_us: u64, suppressed: bool) {
        let mut pos = 0;
        while pos < text.len() {
            let mut end = (pos + MAX_SINGLE_EVENT_BYTES).min(text.len());
            while end > pos && !text.is_char_boundary(end) {
                end -= 1;
            }
            if end == pos {
                break;
            }
            let chunk = &text[pos..end];
            self.events.push_back(ReplayEvent::Output {
                dt_us,
                data: chunk.to_owned(),
                suppressed,
            });
            self.total_bytes = self.total_bytes.saturating_add(chunk.len());
            pos = end;
        }
    }

    fn evict_to_cap(&mut self) {
        while self.total_bytes > REPLAY_RING_MAX_BYTES || self.events.len() > REPLAY_RING_MAX_EVENTS
        {
            let Some(old) = self.events.pop_front() else {
                self.total_bytes = 0;
                break;
            };
            self.truncated = true;
            match old {
                ReplayEvent::Output { data, .. } => {
                    self.total_bytes = self.total_bytes.saturating_sub(data.len());
                }
                ReplayEvent::Resize { size, .. } => {
                    self.initial_size = size;
                }
            }
        }
    }
}

impl ReplayExportSnapshot {
    pub fn export_cast_with_secrets(
        &self,
        pane: PaneId,
        title: Option<&str>,
        literal_secrets: &[&str],
    ) -> ReplayCast {
        let mut lines: Vec<CastLine> = Vec::with_capacity(self.events.len());
        let mut run: Vec<(u64, &str)> = Vec::new();

        let flush_run = |run: &mut Vec<(u64, &str)>, lines: &mut Vec<CastLine>| {
            if run.is_empty() {
                return;
            }
            for (dt_us, chunk) in redact_output_run(run, literal_secrets) {
                lines.extend(CastLine::output(dt_us, &chunk));
            }
            run.clear();
        };

        for ev in &self.events {
            match ev {
                ReplayEvent::Output {
                    dt_us,
                    data,
                    suppressed: true,
                } => {
                    flush_run(&mut run, &mut lines);
                    lines.extend(CastLine::output(*dt_us, data));
                }
                ReplayEvent::Output {
                    dt_us,
                    data,
                    suppressed: false,
                } => {
                    run.push((*dt_us, data.as_str()));
                }
                ReplayEvent::Resize { dt_us, size } => {
                    flush_run(&mut run, &mut lines);
                    lines.extend(CastLine::resize(*dt_us, *size));
                }
            }
        }
        flush_run(&mut run, &mut lines);

        let clean_title = sanitize_header_title(title);
        let mut header_size = self.initial_size;
        let mut truncated = self.truncated;
        let mut start_idx = 0usize;
        let mut events_bytes: usize = lines.iter().map(CastLine::max_len).sum();

        loop {
            // A resize ahead of the first output belongs in the header: left as an event it
            // would pin the start of the recording to an idle pane's creation time.
            while let Some(line) = lines.get(start_idx)
                && let Some(size) = line.resize
            {
                header_size = size;
                events_bytes = events_bytes.saturating_sub(line.max_len());
                start_idx += 1;
            }
            // Event times are stored relative to pane creation. Players wait out the time
            // before the first event, so the export starts at the first event it keeps.
            let base_us = lines.get(start_idx).map_or(0, |line| line.dt_us);
            let timestamp = self.start_unix.saturating_add(base_us / 1_000_000);
            let header = format_header_line(header_size, timestamp, clean_title.as_deref());
            if header.len().saturating_add(events_bytes) <= REPLAY_EXPORT_MAX_BYTES
                || start_idx >= lines.len()
            {
                let mut cast = String::with_capacity(
                    header
                        .len()
                        .saturating_add(events_bytes)
                        .min(REPLAY_EXPORT_MAX_BYTES),
                );
                if header.len() <= REPLAY_EXPORT_MAX_BYTES {
                    cast.push_str(&header);
                    if header.len().saturating_add(events_bytes) <= REPLAY_EXPORT_MAX_BYTES {
                        for line in &lines[start_idx..] {
                            line.write(base_us, &mut cast);
                        }
                    } else {
                        truncated = true;
                    }
                } else {
                    truncated = true;
                    let minimal = format_header_line(header_size, timestamp, None);
                    cast.push_str(&minimal);
                }
                return ReplayCast {
                    pane,
                    cast,
                    truncated,
                };
            }
            truncated = true;
            events_bytes = events_bytes.saturating_sub(lines[start_idx].max_len());
            start_idx += 1;
        }
    }
}

/// One event line of the export, kept apart from its time so the time can be rebased to the
/// first line the export keeps.
struct CastLine {
    resize: Option<PaneSize>,
    dt_us: u64,
    /// Everything after the time: `"o","..."]\n`.
    rest: String,
}

impl CastLine {
    fn output(dt_us: u64, data: &str) -> Option<Self> {
        if data.is_empty() {
            return None;
        }
        Self::new(None, dt_us, "o", data)
    }

    fn resize(dt_us: u64, size: PaneSize) -> Option<Self> {
        let dims = format!("{}x{}", size.cols.max(1), size.rows.max(1));
        Self::new(Some(size), dt_us, "r", &dims)
    }

    fn new(resize: Option<PaneSize>, dt_us: u64, kind: &str, payload: &str) -> Option<Self> {
        let json = serde_json::to_string(&(kind, payload)).ok()?;
        let mut rest = json.strip_prefix('[')?.to_owned();
        rest.push('\n');
        Some(Self {
            resize,
            dt_us,
            rest,
        })
    }

    /// Upper bound of the written length for any base: a rebased time has no more integer
    /// digits than the stored one, and at most six decimals.
    fn max_len(&self) -> usize {
        let secs = self.dt_us / 1_000_000;
        let secs_digits = secs.checked_ilog10().map_or(1, |d| d as usize + 1);
        // `[` + seconds + `.` and six decimals + `,` + rest
        1 + secs_digits + 7 + 1 + self.rest.len()
    }

    fn write(&self, base_us: u64, out: &mut String) {
        let dt = (self.dt_us.saturating_sub(base_us) as f64) / 1_000_000.0;
        let time = serde_json::to_string(&dt).unwrap_or_else(|_| "0.0".to_owned());
        out.push('[');
        out.push_str(&time);
        out.push(',');
        out.push_str(&self.rest);
    }
}

#[derive(Serialize)]
struct CastHeader<'a> {
    version: u8,
    width: u16,
    height: u16,
    timestamp: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    title: Option<&'a str>,
    env: CastEnv<'a>,
}

#[derive(Serialize)]
struct CastEnv<'a> {
    #[serde(rename = "TERM")]
    term: &'a str,
}

fn sanitize_header_title(title: Option<&str>) -> Option<String> {
    let raw = title?.trim();
    if raw.is_empty() {
        return None;
    }
    let cleaned: String = raw.chars().filter(|c| !c.is_control()).take(256).collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(redact_secrets(trimmed))
    }
}

fn format_header_line(size: PaneSize, timestamp: u64, title: Option<&str>) -> String {
    let header = CastHeader {
        version: 2,
        width: size.cols.max(1),
        height: size.rows.max(1),
        timestamp,
        title,
        env: CastEnv {
            term: "xterm-256color",
        },
    };
    let mut line = serde_json::to_string(&header).expect("serialize asciicast header");
    line.push('\n');
    line
}

/// Redacts secrets across a contiguous run of `(dt_us, data)` output events while preserving
/// individual event boundaries and timestamps.
fn redact_output_run(run: &[(u64, &str)], literal_secrets: &[&str]) -> Vec<(u64, String)> {
    let total_len: usize = run.iter().map(|(_, s)| s.len()).sum();
    let mut joined = String::with_capacity(total_len);
    let mut spans: Vec<(u64, usize, usize)> = Vec::with_capacity(run.len());
    for &(dt_us, s) in run {
        let start = joined.len();
        joined.push_str(s);
        let end = joined.len();
        spans.push((dt_us, start, end));
    }

    let mut redacted = redact_secrets(&joined);
    for &sec in literal_secrets {
        if !sec.is_empty() && redacted.contains(sec) {
            redacted = redacted.replace(sec, REDACTED);
        }
    }

    if redacted == joined {
        return run
            .iter()
            .filter(|(_, s)| !s.is_empty())
            .map(|&(dt_us, s)| (dt_us, s.to_owned()))
            .collect();
    }

    if let Some(edits) = find_redaction_edits(&joined, &redacted) {
        let distributed = distribute_edits(&joined, &spans, &edits);
        debug_assert_eq!(
            distributed
                .iter()
                .map(|(_, s)| s.as_str())
                .collect::<String>(),
            redacted
        );
        return distributed;
    }

    // Safe fallback if complex overlapping patterns cannot be uniquely aligned: emit the fully
    // redacted string at the run's starting timestamp (never leaks secrets).
    let first_dt = run[0].0;
    if redacted.is_empty() {
        Vec::new()
    } else {
        vec![(first_dt, redacted)]
    }
}

fn find_redaction_edits(joined: &str, redacted: &str) -> Option<Vec<Range<usize>>> {
    let mut edits = Vec::new();
    let mut steps = 0usize;
    find_edits_rec(joined, redacted, 0, 0, &mut edits, &mut steps)?;
    Some(edits)
}

fn find_edits_rec(
    joined: &str,
    redacted: &str,
    mut j: usize,
    mut r: usize,
    edits: &mut Vec<Range<usize>>,
    steps: &mut usize,
) -> Option<()> {
    *steps += 1;
    if *steps > 4096 {
        return None;
    }
    let jb = joined.as_bytes();
    let rb = redacted.as_bytes();
    let common_bytes = jb[j..]
        .iter()
        .zip(&rb[r..])
        .take_while(|(a, b)| a == b)
        .count();
    let mut advance = common_bytes;
    while advance > 0
        && (!joined.is_char_boundary(j + advance) || !redacted.is_char_boundary(r + advance))
    {
        advance -= 1;
    }
    j += advance;
    r += advance;

    if j == joined.len() && r == redacted.len() {
        return Some(());
    }

    if !redacted[r..].starts_with(REDACTED) {
        // Rewind if greedy matching stepped into a `[` prefix of `[REDACTED]` (e.g. `PASSWORD=[abc`).
        let mut rewound = false;
        for back in 1..REDACTED.len() {
            if j >= back
                && r >= back
                && joined.is_char_boundary(j - back)
                && redacted.is_char_boundary(r - back)
                && redacted[r - back..].starts_with(REDACTED)
            {
                j -= back;
                r -= back;
                rewound = true;
                break;
            }
        }
        if !rewound {
            return None;
        }
    }

    let r_after = r + REDACTED.len();
    if r_after == redacted.len() {
        edits.push(j..joined.len());
        return Some(());
    }

    let next_marker_rel = redacted[r_after..].find(REDACTED);
    let anchor = match next_marker_rel {
        Some(pos) => &redacted[r_after..r_after + pos],
        None => &redacted[r_after..],
    };

    if anchor.is_empty() {
        return None;
    }

    if next_marker_rel.is_none() {
        if joined.len() >= j + anchor.len() && joined.ends_with(anchor) {
            let j_end = joined.len() - anchor.len();
            edits.push(j..j_end);
            return Some(());
        }
        return None;
    }

    // Fast-skip past PEM private key body if `joined[j..]` begins a PEM block.
    let mut search = j;
    if joined[j..].starts_with("-----BEGIN ")
        && let Some(end_idx) = joined[j..].find("-----END ")
        && let Some(tail_rel) = joined[j + end_idx + 9..].find("-----")
    {
        search = j + end_idx + 9 + tail_rel + 5;
    }

    for _ in 0..16 {
        let Some(rel) = joined[search..].find(anchor) else {
            break;
        };
        let j_end = search + rel;
        let saved = edits.len();
        edits.push(j..j_end);
        if find_edits_rec(
            joined,
            redacted,
            j_end + anchor.len(),
            r_after + anchor.len(),
            edits,
            steps,
        )
        .is_some()
        {
            return Some(());
        }
        edits.truncate(saved);
        let next_step = joined[j_end..].chars().next().map_or(1, char::len_utf8);
        search = j_end + next_step;
    }
    None
}

fn distribute_edits(
    joined: &str,
    spans: &[(u64, usize, usize)],
    edits: &[Range<usize>],
) -> Vec<(u64, String)> {
    let mut out = Vec::with_capacity(spans.len());
    let mut edit_idx = 0usize;

    for &(dt_us, ev_start, ev_end) in spans {
        while edit_idx < edits.len() && edits[edit_idx].end <= ev_start {
            edit_idx += 1;
        }
        let mut cursor = ev_start;
        let mut chunk = String::new();
        let mut idx = edit_idx;

        while idx < edits.len() {
            let edit = &edits[idx];
            if edit.start >= ev_end {
                break;
            }
            if edit.start < cursor {
                // Continuation of a redaction that already emitted `[REDACTED]` in an earlier event.
                cursor = edit.end.min(ev_end);
                if edit.end <= ev_end {
                    idx += 1;
                    continue;
                } else {
                    break;
                }
            }
            if edit.start > cursor {
                chunk.push_str(&joined[cursor..edit.start]);
            }
            chunk.push_str(REDACTED);
            cursor = edit.end.min(ev_end);
            if edit.end <= ev_end {
                idx += 1;
            } else {
                break;
            }
        }
        if cursor < ev_end {
            chunk.push_str(&joined[cursor..ev_end]);
        }
        if !chunk.is_empty() {
            out.push((dt_us, chunk));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sz(cols: u16, rows: u16) -> PaneSize {
        PaneSize {
            cols,
            rows,
            ..Default::default()
        }
    }

    #[test]
    fn asciicast_v2_header_events_and_sgr8_suppression() {
        let mut ring = ReplayRing::new(sz(100, 32));
        ring.push_output_at(b"hello ", false, 1_000);
        ring.push_output_at(b"\x1b[8msuper-secret\x1b[28m world\r\n", false, 100_000);
        ring.push_resize_at(sz(120, 40), 200_000);
        ring.push_output_at(b"after resize\r\n", false, 250_000);

        let cast = ring.export_cast(7, Some("Build & Test"), None);
        assert_eq!(cast.pane, 7);
        assert!(!cast.truncated);
        assert!(!cast.cast.contains("super-secret"), "{}", cast.cast);

        let lines: Vec<&str> = cast.cast.lines().collect();
        assert_eq!(lines.len(), 5, "{}", cast.cast);
        let header: serde_json::Value = serde_json::from_str(lines[0]).unwrap();
        assert_eq!(header["version"], 2);
        assert_eq!(header["width"], 100);
        assert_eq!(header["height"], 32);
        assert_eq!(header["title"], "Build & Test");
        assert_eq!(header["env"]["TERM"], "xterm-256color");

        let mut prev_dt = 0.0_f64;
        for line in &lines[1..] {
            let arr: Vec<serde_json::Value> = serde_json::from_str(line).unwrap();
            assert_eq!(arr.len(), 3);
            let dt = arr[0].as_f64().unwrap();
            assert!(dt >= prev_dt, "non-monotonic timestamp: {dt} < {prev_dt}");
            prev_dt = dt;
        }
        let resize: Vec<serde_json::Value> = serde_json::from_str(lines[3]).unwrap();
        assert_eq!(resize[1], "r");
        assert_eq!(resize[2], "120x40");
    }

    #[test]
    fn password_mode_suspends_recording_with_single_marker_per_episode() {
        let mut ring = ReplayRing::new(sz(80, 24));
        ring.push_output_at(b"sudo ls\r\nPassword:", false, 1_000);
        ring.push_output_at(b"secret1", true, 100_000);
        ring.push_output_at(b"secret2", true, 120_000);
        ring.push_output_at(b"secret3", true, 140_000);
        ring.push_output_at(b"done\r\n", false, 200_000);

        // Second password episode emits one more marker.
        ring.push_output_at(b"pass1", true, 300_000);
        ring.push_output_at(b"pass2", true, 320_000);

        let cast = ring.export_cast(1, None, None);
        assert!(!cast.cast.contains("secret1"));
        assert!(!cast.cast.contains("secret2"));
        assert!(!cast.cast.contains("pass1"));
        assert_eq!(cast.cast.matches("[REDACTED: password input]").count(), 2);
    }

    #[test]
    fn coalesces_within_50ms_and_16kib_cap() {
        let mut ring = ReplayRing::new(sz(80, 24));
        ring.push_output_at(b"aaa", false, 10_000);
        ring.push_output_at(b"bbb", false, 30_000);
        assert_eq!(ring.event_count(), 1);

        // Outside 50 ms window: starts a new event.
        ring.push_output_at(b"ccc", false, 90_000);
        assert_eq!(ring.event_count(), 2);

        // Exceeds 16 KiB coalesce cap: starts a new event even within 50 ms.
        let big = vec![b'x'; 16 * 1024];
        ring.push_output_at(&big, false, 95_000);
        assert_eq!(ring.event_count(), 3);
    }

    #[test]
    fn utf8_and_sgr8_split_across_chunks() {
        let mut ring = ReplayRing::new(sz(80, 24));
        let stream = b"ok \x1b[8m\xe4\xb8\xadsecret\x1b[0m end";
        for (i, chunk) in stream.chunks(2).enumerate() {
            ring.push_output_at(chunk, false, (i as u64 + 1) * 100_000);
        }
        let cast = ring.export_cast(1, None, None);
        let reconstructed: String = cast
            .cast
            .lines()
            .skip(1)
            .filter_map(|line| {
                let arr: Vec<serde_json::Value> = serde_json::from_str(line).ok()?;
                (arr.get(1)?.as_str()? == "o")
                    .then(|| arr.get(2)?.as_str().map(str::to_owned))
                    .flatten()
            })
            .collect();
        assert!(!reconstructed.contains("secret"), "{reconstructed}");
        assert!(!reconstructed.contains('中'), "{reconstructed}");
        assert!(reconstructed.contains("ok "), "{reconstructed}");
        assert!(reconstructed.contains(" end"), "{reconstructed}");
    }

    #[test]
    fn fifo_eviction_respects_byte_and_event_caps_and_advances_initial_size() {
        // Byte cap eviction + resize header tracking.
        let mut ring = ReplayRing::new(sz(80, 24));
        ring.push_resize_at(sz(100, 30), 1000);
        ring.push_resize_at(sz(132, 43), 2000);
        let chunk = vec![b'a'; 256 * 1024];
        for i in 0..20 {
            ring.push_output_at(&chunk, false, (i + 1) * 100_000);
        }
        assert!(ring.total_bytes() <= REPLAY_RING_MAX_BYTES);
        assert!(ring.is_truncated());
        assert_eq!(ring.initial_size(), sz(132, 43));

        let cast = ring.export_cast(3, None, None);
        assert!(cast.truncated);
        let header: serde_json::Value =
            serde_json::from_str(cast.cast.lines().next().unwrap()).unwrap();
        assert_eq!(header["width"], 132);
        assert_eq!(header["height"], 43);

        // Event cap eviction.
        let mut ev_ring = ReplayRing::new(sz(80, 24));
        for i in 0..(REPLAY_RING_MAX_EVENTS + 50) {
            ev_ring.push_output_at(b"x", false, (i as u64 + 1) * 100_000);
        }
        assert!(ev_ring.event_count() <= REPLAY_RING_MAX_EVENTS);
        assert!(ev_ring.is_truncated());
    }

    #[test]
    fn redacts_secrets_split_across_chunks_preserving_timestamps_and_resizes() {
        let mut ring = ReplayRing::new(sz(80, 24));
        ring.push_output_at(b"export TOKEN=sk-", false, 100_000);
        ring.push_output_at(b"proj-abcdef1234567890", false, 200_000);
        ring.push_output_at(b" && echo ok\r\n", false, 300_000);
        ring.push_resize_at(sz(110, 35), 400_000);
        ring.push_output_at(b"custom=my-lit", false, 500_000);
        ring.push_output_at(b"eral-secret\r\n", false, 600_000);

        let cast = ring.export_cast(5, None, Some("my-literal-secret"));
        assert!(!cast.cast.contains("abcdef1234567890"), "{}", cast.cast);
        assert!(!cast.cast.contains("my-literal-secret"), "{}", cast.cast);
        assert!(
            cast.cast.contains("export TOKEN=[REDACTED]"),
            "{}",
            cast.cast
        );
        assert!(cast.cast.contains(" && echo ok\\r\\n"), "{}", cast.cast);
        assert!(cast.cast.contains("custom=[REDACTED]"), "{}", cast.cast);

        let lines: Vec<&str> = cast.cast.lines().collect();
        // Header + first redacted chunk (0.0s) + tail chunk (0.2s) + resize (0.3s) + custom chunk (0.4s) + \r\n (0.5s)
        assert!(
            lines.iter().any(|l| l.contains(r#""r","110x35""#)),
            "{}",
            cast.cast
        );
        assert!(lines[1].starts_with("[0.0,"), "{}", cast.cast);
        assert!(
            lines.iter().any(|l| l.starts_with("[0.2,")),
            "{}",
            cast.cast
        );
        assert!(
            lines.iter().any(|l| l.starts_with(r#"[0.3,"r""#)),
            "{}",
            cast.cast
        );
    }

    #[test]
    fn export_starts_at_the_first_event_of_an_idle_pane() {
        let snap = ReplayExportSnapshot {
            initial_size: sz(80, 24),
            start_unix: 1_700_000_000,
            events: VecDeque::from([
                ReplayEvent::Resize {
                    dt_us: 20_000,
                    size: sz(190, 49),
                },
                ReplayEvent::Output {
                    dt_us: 724_098_575,
                    data: "t".into(),
                    suppressed: false,
                },
                ReplayEvent::Resize {
                    dt_us: 725_000_000,
                    size: sz(100, 30),
                },
                ReplayEvent::Output {
                    dt_us: 726_301_733,
                    data: "done".into(),
                    suppressed: false,
                },
            ]),
            truncated: false,
        };
        let cast = snap.export_cast_with_secrets(1, None, &[]);
        assert!(!cast.truncated);
        assert_eq!(
            cast.cast,
            concat!(
                r#"{"version":2,"width":190,"height":49,"timestamp":1700000724,"env":{"TERM":"xterm-256color"}}"#,
                "\n",
                r#"[0.0,"o","t"]"#,
                "\n",
                r#"[0.901425,"r","100x30"]"#,
                "\n",
                r#"[2.203158,"o","done"]"#,
                "\n",
            )
        );
    }

    #[test]
    fn export_dropping_old_events_for_size_restarts_the_clock() {
        let chunk = "\x1b".repeat(16 * 1024);
        let events: VecDeque<ReplayEvent> = (0..220u64)
            .map(|i| ReplayEvent::Output {
                dt_us: 600_000_000 + i * 1_500_000,
                data: chunk.clone(),
                suppressed: false,
            })
            .collect();
        let snap = ReplayExportSnapshot {
            initial_size: sz(80, 24),
            start_unix: 1_700_000_000,
            events,
            truncated: false,
        };
        let cast = snap.export_cast_with_secrets(1, None, &[]);
        assert!(cast.truncated);
        assert!(cast.cast.len() <= REPLAY_EXPORT_MAX_BYTES);
        let mut lines = cast.cast.lines();
        let header: serde_json::Value = serde_json::from_str(lines.next().unwrap()).unwrap();
        assert!(header["timestamp"].as_u64().unwrap() > 1_700_000_600);
        assert!(lines.next().unwrap().starts_with("[0.0,"));
        assert!(lines.next().unwrap().starts_with("[1.5,"));
    }

    #[test]
    fn reset_filter_clears_sgr8_state() {
        let mut ring = ReplayRing::new(sz(80, 24));
        ring.push_output_at(b"\x1b[8mhidden", false, 100_000);
        ring.reset_filter();
        ring.push_output_at(b"visible", false, 200_000);
        let cast = ring.export_cast(1, None, None);
        assert!(!cast.cast.contains("hidden"));
        assert!(cast.cast.contains("visible"));
    }

    #[test]
    fn export_cap_trims_from_front_and_advances_header_resize() {
        // Build a synthetic snapshot whose serialized NDJSON exceeds REPLAY_EXPORT_MAX_BYTES
        // by JSON-escaping `\x1b` (`\u001b`, 6x expansion on 3.5 MiB -> ~21 MiB).
        let mut events = VecDeque::new();
        events.push_back(ReplayEvent::Resize {
            dt_us: 1_000,
            size: sz(140, 50),
        });
        let esc_chunk = "\x1b".repeat(16 * 1024);
        for i in 0..220 {
            events.push_back(ReplayEvent::Output {
                dt_us: ((i + 2) as u64) * 10_000,
                data: esc_chunk.clone(),
                suppressed: false,
            });
        }
        let snap = ReplayExportSnapshot {
            initial_size: sz(80, 24),
            start_unix: 1_700_000_000,
            events,
            truncated: false,
        };
        let cast = snap.export_cast_with_secrets(9, None, &[]);
        assert!(cast.truncated);
        assert!(cast.cast.len() <= REPLAY_EXPORT_MAX_BYTES);
        let first = cast.cast.lines().next().unwrap();
        let header: serde_json::Value = serde_json::from_str(first).unwrap();
        assert_eq!(header["width"], 140);
        assert_eq!(header["height"], 50);
    }

    #[test]
    fn decode_utf8_stream_fast_path_and_carry_lossy_handling() {
        let mut ring = ReplayRing::new(sz(80, 24));
        // Borrowed valid UTF-8 returns Cow::Borrowed without allocation.
        let borrowed = ring.decode_utf8_stream(&b"hello world"[..]);
        assert!(matches!(borrowed, Cow::Borrowed("hello world")));

        // Owned valid UTF-8 reuses the Vec buffer without copying.
        let owned_bytes = b"owned utf-8 \xf0\x9f\x9a\x80".to_vec();
        let ptr = owned_bytes.as_ptr();
        let owned = ring.decode_utf8_stream(owned_bytes);
        match owned {
            Cow::Owned(s) => {
                assert_eq!(s, "owned utf-8 🚀");
                assert_eq!(s.as_ptr(), ptr);
            }
            Cow::Borrowed(_) => panic!("expected Cow::Owned"),
        }

        // Split 4-byte UTF-8 sequence across chunks plus invalid byte.
        assert_eq!(ring.decode_utf8_stream(b"a\xffb\xf0\x9f".to_vec()), "a\u{FFFD}b");
        assert_eq!(ring.decode_utf8_stream(b"\x9a\x80!".to_vec()), "🚀!");

        // 4-byte UTF-8 sequence split across three chunks.
        assert_eq!(ring.decode_utf8_stream(&b"\xf0"[..]), "");
        assert_eq!(ring.decode_utf8_stream(&b"\x9f"[..]), "");
        assert_eq!(ring.decode_utf8_stream(&b"\x9a\x80"[..]), "🚀");

        // Carried incomplete sequence followed by an invalid continuation byte.
        assert_eq!(ring.decode_utf8_stream(&b"\xf0\x9f"[..]), "");
        assert_eq!(ring.decode_utf8_stream(&b"X"[..]), "\u{FFFD}X");

        // Cow::Borrowed slice containing invalid and incomplete UTF-8.
        let borrowed_lossy = ring.decode_utf8_stream(&b"hi\xff\xf0\x9f"[..]);
        assert!(matches!(borrowed_lossy, Cow::Owned(ref s) if s == "hi\u{FFFD}"));
        assert_eq!(ring.decode_utf8_stream(&b"\x9a\x80"[..]), "🚀");
    }

    #[test]
    fn concealed_multibyte_output_does_not_retain_oversized_filter_capacity() {
        let mut ring = ReplayRing::new(sz(80, 24));
        // 4096 4-byte UTF-8 characters = 16 KiB raw input, filtered down to 4 KiB spaces.
        let mut raw = Vec::with_capacity(16 * 1024 + 16);
        raw.extend_from_slice(b"\x1b[8m");
        for _ in 0..4096 {
            raw.extend_from_slice("🚀".as_bytes());
        }
        raw.extend_from_slice(b"\x1b[28m");
        ring.push_output_at(&raw, false, 1_000);

        assert_eq!(ring.events.len(), 1);
        let ReplayEvent::Output { data, .. } = &ring.events[0] else {
            panic!("expected ReplayEvent::Output");
        };
        assert!(
            data.len() < 4200,
            "concealed emoji must collapse to spaces: len={}",
            data.len()
        );
        assert!(
            data.capacity() <= data.len().saturating_mul(2),
            "retained event held oversized capacity {} for len {} (raw was {})",
            data.capacity(),
            data.len(),
            raw.len()
        );
    }
}
