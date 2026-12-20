//! Byte-stream pre-filter in front of libghostty-vt's parser.
//!
//! Thurm handles APC strings (kitty graphics) and a handful of OSC sequences itself (cwd
//! reporting, desktop notifications, shell-integration prompt marks, clipboard access). The
//! filter splits the PTY stream into pass-through bytes and intercepted sequences, preserving
//! their order so that intercepted commands can be executed at the exact cursor position they
//! were emitted at.

use std::borrow::Cow;

/// OSC numbers Thurm handles (libghostty-vt has no way to report them, or Thurm does more).
const INTERCEPTED_OSC: &[u32] = &[
    52,   // clipboard reads (handled by daemon) and writes (libghostty-vt via Private)
    99,   // kitty desktop notifications
    133,  // FinalTerm / shell integration prompt marks
    633,  // VS Code shell integration (same semantics as 133 for our purposes)
    3008, // context signalling (OSC 3008) – swallowed
    5522, // kitty clipboard protocol (libghostty-vt via Private; never forwarded)
    7501, // program status
    7502, // explicit TUI scroll-region hint (forwarded to client copies, never to VT)
    7577, // program resume (daemon-only; never forwarded to clients or libghostty-vt)
];

/// Intercepted OSC numbers libghostty-vt gets too, as they came, without forwarding them
/// to clients' copies of the pane (`Event::Output`).
const PRIVATE_OSC: &[u32] = &[52, 5522, 7501];

const MAX_PENDING_TITLE: usize = 4096;

#[derive(Debug, Default)]
pub struct TitleScan {
    pending: Vec<u8>,
}

impl TitleScan {
    pub fn only_titles(&mut self, bytes: &[u8]) -> bool {
        let owned;
        let input: &[u8] = if self.pending.is_empty() {
            bytes
        } else {
            let mut buf = std::mem::take(&mut self.pending);
            buf.extend_from_slice(bytes);
            owned = buf;
            &owned
        };
        let mut rest = input;
        while !rest.is_empty() {
            if title_start(rest) {
                self.keep(rest);
                return true;
            }
            let Some(body) = rest.strip_prefix(b"\x1b]") else {
                return false;
            };
            if !matches!(body, [b'0'..=b'2', b';', ..]) {
                return false;
            }
            let Some(end) = memchr::memchr2(0x07, 0x1b, body) else {
                self.keep(rest);
                return true;
            };
            rest = match &body[end..] {
                [0x07, after @ ..] => after,
                [0x1b] => {
                    self.keep(rest);
                    return true;
                }
                [0x1b, b'\\', after @ ..] => after,
                _ => return false,
            };
        }
        !input.is_empty()
    }

    fn keep(&mut self, unfinished: &[u8]) {
        if unfinished.len() <= MAX_PENDING_TITLE {
            self.pending = unfinished.to_vec();
        }
    }
}

fn title_start(bytes: &[u8]) -> bool {
    matches!(bytes, [0x1b] | [0x1b, b']'] | [0x1b, b']', b'0'..=b'2'])
}

/// Longest OSC we buffer before giving up and passing it through untouched.
const MAX_OSC: usize = 8 * 1024 * 1024;
/// Longest OSC 7577 body we buffer before discarding until its terminator (ignored per spec).
/// Well above the spec's 2048-byte minimum and the daemon's 64 KiB protocol limit so oversized
/// reports up to 128 KiB can still be MAC-verified and rejected, while huge streams stay bounded.
const MAX_OSC_7577: usize = 128 * 1024;
/// Longest APC we accept (kitty chunks are ≤ 4 KiB, but be generous).
const MAX_APC: usize = 64 * 1024 * 1024;
/// Longest `thurm;...` APC body we buffer before discarding incrementally (prefix + 64 KiB JSON).
const MAX_FLOW_APC: usize =
    thurm_proto::ext::FLOW_APC_PREFIX.len() + thurm_proto::ext::FLOW_MAX_APC_BYTES;

#[derive(Debug, PartialEq, Eq)]
pub enum Chunk<'a> {
    /// Bytes for the regular VT parser.
    Pass(Cow<'a, [u8]>),
    /// APC body (without `ESC _` and the terminator).
    Apc(Vec<u8>),
    /// OSC body (without `ESC ]` and the terminator), for an intercepted number.
    Osc(Vec<u8>),
    /// A whole OSC for the VT parser, not to forward (see `PRIVATE_OSC`).
    Private(Vec<u8>),
    /// Program Resume Protocol (OSC 7577) body after `7577;` and the full sequence byte length
    /// (including `ESC ]`, `7577;`, body, and BEL/ST). Daemon-only: never forwarded or sent to VT.
    ProgramResume { body: Vec<u8>, total_len: usize },
    /// An alternate-screen or interactive mode sequence completed at this point in the stream
    /// (`?9h`, `?47h`, `?66h`, `?1047h`, `?1049h`, `?1000h`, `?1002h`, `?1003h`, `?1005h`,
    /// `?1006h`, `?1015h`, `?1016h`, or `ESC =` DECKPAM). Emitted in-order relative to OSC marks.
    ModeEnter,
    /// Ordered marker emitted immediately after `\x1b[3J` (ED 3, `full_reset: false`) or
    /// `\x1bc` (RIS, `full_reset: true`) in the pass-through stream so callers clear screen-local
    /// metadata and blocks at the exact point in the byte stream.
    ClearScrollback { full_reset: bool },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Ground,
    /// Saw ESC in ground state.
    Esc,
    /// Inside a CSI (passed through; watched for DECSTBM).
    Csi,
    /// OSC number not complete yet (buffered until we know whether it is ours).
    OscNum,
    /// Buffering an intercepted OSC.
    Osc,
    /// Saw ESC inside an intercepted OSC.
    OscEsc,
    /// Passing an OSC we don't intercept through as it arrives.
    OscPass,
    /// Saw ESC inside a passed-through OSC.
    OscPassEsc,
    /// Passing a private OSC (past MAX_OSC) to VT without forwarding to clients.
    OscPrivatePass,
    /// Saw ESC inside a private passed-through OSC.
    OscPrivatePassEsc,
    /// APC control data not complete yet (buffered until we know whether it is ours).
    ApcCtl,
    /// Buffering an intercepted APC.
    Apc,
    ApcEsc,
    /// Passing an APC we don't intercept through as it arrives.
    ApcPass,
    /// Saw ESC inside a passed-through APC.
    ApcPassEsc,
    /// APC too long: discard until the terminator.
    Discard,
    DiscardEsc,
    /// OSC 7577 too long: discard until ST/BEL/CAN/SUB, recovering on an aborting ESC.
    DiscardOsc,
    DiscardOscEsc,
}

/// Longest APC control data we look at (kitty keys before the `;`).
const MAX_APC_CTL: usize = 1024;
/// Longest OSC number we look at (the intercepted ones have at most 4 digits).
const MAX_OSC_NUM: usize = 6;
/// Longest CSI parameter string we remember (DECSTBM needs a handful).
const MAX_CSI_PARAMS: usize = 16;

/// A mouse report format: DEC private mode 1005, 1006, 1015 or 1016, or none of them (X10).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MouseFormat {
    #[default]
    X10,
    Utf8,
    Sgr,
    Urxvt,
    SgrPixels,
}

impl MouseFormat {
    fn from_mode(mode: u16) -> Option<Self> {
        Some(match mode {
            1005 => Self::Utf8,
            1006 => Self::Sgr,
            1015 => Self::Urxvt,
            1016 => Self::SgrPixels,
            _ => return None,
        })
    }
}

/// A change of the mouse report format.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FormatChange {
    /// This format is selected: its mode set, or (X10) a format mode reset, or RIS.
    To(MouseFormat),
    /// This format's mode was restored (XTRESTORE): the format if the mode is now set, X10
    /// otherwise.
    Restored(MouseFormat),
}

/// The parameters of a DEC private mode CSI (`?`) as they arrive, however long the list.
#[derive(Debug, Default)]
struct ModeParams {
    /// The parameter being read.
    num: u16,
    /// The last mouse format mode in the list so far.
    format: Option<MouseFormat>,
    /// True if an alt-screen or interactive mode number appeared in the list.
    interactive: bool,
}

impl ModeParams {
    fn feed(&mut self, b: u8) {
        if b == b';' {
            self.end();
        } else {
            self.num = self
                .num
                .saturating_mul(10)
                .saturating_add((b - b'0') as u16);
        }
    }

    fn end(&mut self) {
        if let Some(f) = MouseFormat::from_mode(self.num) {
            self.format = Some(f);
        }
        if matches!(
            self.num,
            9 | 47 | 66 | 1047 | 1049 | 1000 | 1002 | 1003 | 1005 | 1006 | 1015 | 1016
        ) {
            self.interactive = true;
        }
        self.num = 0;
    }
}

/// The parameters of a plain CSI ED (`J`) as they arrive, however long the list.
/// Matches Ghostty's parameter counting: a trailing `;` commits the preceding parameter without
/// appending an empty second argument (`CSI 3;J`), while a leading `;`, multiple arguments, or
/// `:` subparameters invalidate ED 3.
#[derive(Debug, Default)]
struct EdParams {
    count: u8,
    has_digit: bool,
    invalid: bool,
    first: u32,
    cur: u32,
}

impl EdParams {
    fn feed(&mut self, b: u8) {
        if self.invalid {
            return;
        }
        match b {
            b'0'..=b'9' => {
                self.has_digit = true;
                self.cur = self.cur.saturating_mul(10).saturating_add((b - b'0') as u32);
            }
            b';' => {
                if !self.has_digit && self.count == 0 {
                    self.invalid = true;
                    return;
                }
                if self.count == 0 {
                    self.first = self.cur;
                }
                self.count = self.count.saturating_add(1);
                if self.count > 1 {
                    self.invalid = true;
                }
                self.has_digit = false;
                self.cur = 0;
            }
            _ => {
                self.invalid = true;
            }
        }
    }

    fn is_ed3(&self) -> bool {
        if self.invalid {
            return false;
        }
        if self.has_digit {
            self.count == 0 && self.cur == 3
        } else {
            self.count == 1 && self.first == 3
        }
    }
}

#[derive(Debug)]
pub struct StreamFilter {
    state: State,
    buf: Vec<u8>,
    /// Terminator used by the OSC being buffered (BEL vs ST) to replay it verbatim.
    osc_bel: bool,
    /// Parameters of the CSI being passed through, or of a DEC private one (`?`).
    csi_params: Vec<u8>,
    /// True if the current plain CSI parameter buffer exceeded `MAX_CSI_PARAMS` and truncated.
    csi_params_overflow: bool,
    /// Incremental ED (`J`) parameter tracking across all bytes, independent of `MAX_CSI_PARAMS`.
    csi_ed: EdParams,
    csi_private: Option<ModeParams>,
    /// The scroll region the stream set since the last [`StreamFilter::take_scroll_region`]
    /// (`Some(None)`: reset to the full screen).
    scroll_region: Option<Option<(u16, u16)>>,
    /// The last mouse format change since the last [`StreamFilter::take_mouse_format`].
    mouse_format: Option<FormatChange>,
    /// Take every APC out of the stream (kitty graphics turned off), not only transmissions
    /// libghostty-vt can't read itself.
    pub all_apc: bool,
    /// A chunked file / shared memory transmission is being taken out: its continuation
    /// chunks are too.
    media_more: bool,
    /// True if `\x1b[3J` (ED 3) or `\x1bc` (RIS) was seen since the last check.
    scrollback_cleared: bool,
    /// Pending ordered clear marker set by `record_plain_csi_params` for the current CSI.
    pending_clear: Option<bool>,
    /// True if an erase-display / cursor-home / scroll / RIS sequence likely invalidated the
    /// primary active row 0 boundary since the last check.
    broke_scroll_boundary: bool,
    /// Active byte cap for the APC currently being buffered (`MAX_FLOW_APC` for `thurm;...`).
    apc_max: usize,
    /// True while buffering a `thurm;...` APC so oversized drops are counted and `0x9c` stays
    /// inside UTF-8 JSON payloads.
    apc_is_flow: bool,
    /// True while discarding an oversized `thurm;...` APC so `0x9c` stays inside the discarded
    /// payload.
    discard_is_flow: bool,
    /// Number of oversized `thurm;...` APC frames dropped since the last `take_flow_dropped`.
    flow_dropped: u64,
    /// Longest `buf` an intercepted OSC body reached (see [`StreamFilter::osc_append`]).
    #[cfg(test)]
    osc_peak: usize,
    /// Longest `buf` an intercepted APC body reached (see [`StreamFilter::apc_append`]).
    #[cfg(test)]
    apc_peak: usize,
}

impl Default for StreamFilter {
    fn default() -> Self {
        Self::new()
    }
}

impl StreamFilter {
    pub fn new() -> Self {
        Self {
            state: State::Ground,
            buf: Vec::new(),
            osc_bel: false,
            csi_params: Vec::new(),
            csi_params_overflow: false,
            csi_ed: EdParams::default(),
            csi_private: None,
            scroll_region: None,
            mouse_format: None,
            all_apc: false,
            media_more: false,
            scrollback_cleared: false,
            pending_clear: None,
            broke_scroll_boundary: false,
            apc_max: MAX_APC,
            apc_is_flow: false,
            discard_is_flow: false,
            flow_dropped: 0,
            #[cfg(test)]
            osc_peak: 0,
            #[cfg(test)]
            apc_peak: 0,
        }
    }

    /// Number of oversized `thurm;...` APC frames dropped incrementally since the last call.
    pub fn take_flow_dropped(&mut self) -> u64 {
        std::mem::take(&mut self.flow_dropped)
    }

    fn reset_apc_meta(&mut self) {
        self.apc_max = MAX_APC;
        self.apc_is_flow = false;
    }

    /// Appends to the body of the intercepted APC being buffered (tests watch how long it gets
    /// before a terminator or oversize drop clears it).
    fn apc_append(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
        #[cfg(test)]
        {
            self.apc_peak = self.apc_peak.max(self.buf.len());
        }
    }

    /// Appends to the body of the intercepted OSC being buffered (tests watch how long it gets
    /// before a terminator clears it).
    fn osc_append(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
        #[cfg(test)]
        {
            self.osc_peak = self.osc_peak.max(self.buf.len());
        }
    }

    /// Whether an oversized OSC 7577 is being discarded: `1` inside its body, `2` right after
    /// an ESC in it, `0` otherwise. Its start is gone (never buffered), so an in-place upgrade
    /// carries this instead, and [`StreamFilter::restore_osc_7577_discard`] puts it back: the
    /// rest of the report must not reach the terminal or clients.
    pub fn osc_7577_discard(&self) -> u8 {
        match self.state {
            State::DiscardOsc => 1,
            State::DiscardOscEsc => 2,
            _ => 0,
        }
    }

    /// Resumes discarding an oversized OSC 7577 (see [`StreamFilter::osc_7577_discard`]).
    pub fn restore_osc_7577_discard(&mut self, state: u8) {
        let next = match state {
            1 => State::DiscardOsc,
            2 => State::DiscardOscEsc,
            _ => return,
        };
        self.buf = Vec::new();
        self.state = next;
    }

    /// The scroll region set (DECSTBM, or reset by RIS) in what was fed since the last call:
    /// `Some(None)` when it went back to the full screen.
    pub fn take_scroll_region(&mut self) -> Option<Option<(u16, u16)>> {
        self.scroll_region.take()
    }

    /// The last change of the mouse report format in what was fed since the last call:
    /// libghostty-vt selects a format as its mode is set or reset, and doesn't say which.
    pub fn take_mouse_format(&mut self) -> Option<FormatChange> {
        self.mouse_format.take()
    }

    /// Whether `\x1b[3J` (ED 3) or `\x1bc` (RIS) was processed since the last call.
    pub fn take_scrollback_cleared(&mut self) -> bool {
        std::mem::take(&mut self.scrollback_cleared)
    }

    /// Whether a screen-clearing / cursor-repositioning / scroll / RIS sequence was processed
    /// since the last call.
    pub fn take_broke_scroll_boundary(&mut self) -> bool {
        std::mem::take(&mut self.broke_scroll_boundary)
    }

    /// Whether feeding `incoming` could begin or continue a Kitty graphics APC (`\x1b_G...`).
    pub fn may_receive_kitty_apc(&self, incoming: &[u8]) -> bool {
        if incoming.windows(3).any(|w| w == b"\x1b_G") {
            return true;
        }
        match self.state {
            State::Esc
            | State::OscEsc
            | State::OscPassEsc
            | State::OscPrivatePassEsc
            | State::ApcPassEsc
            | State::DiscardOscEsc => incoming.starts_with(b"_G"),
            State::ApcCtl => {
                self.buf.starts_with(b"G") || (self.buf.is_empty() && incoming.starts_with(b"G"))
            }
            State::Apc => self.buf.starts_with(b"G"),
            State::ApcEsc => self.buf.starts_with(b"G") || incoming.starts_with(b"_G"),
            _ => false,
        }
    }

    /// Split `input` into chunks, appending them to `out`.
    pub fn feed<'a>(&mut self, input: &'a [u8], out: &mut Vec<Chunk<'a>>) {
        let mut i = 0;
        // Start of the pending pass-through slice of `input`.
        let mut pass_start = 0;

        macro_rules! flush_pass {
            ($end:expr) => {
                if $end > pass_start {
                    out.push(Chunk::Pass(Cow::Borrowed(&input[pass_start..$end])));
                }
            };
        }
        // An ESC in pass-through bytes: it stays in the pending slice (most are CSIs, which
        // pass through) until what follows says otherwise.
        macro_rules! at_esc {
            () => {
                self.state = State::Esc;
                i += 1;
            };
        }
        // What precedes the ESC before `i`, when that ESC starts a sequence we take out.
        macro_rules! flush_before_esc {
            () => {
                if i > 0 {
                    flush_pass!(i - 1);
                }
            };
        }

        while i < input.len() {
            let b = input[i];
            match self.state {
                State::Ground => match find_esc(&input[i..]) {
                    Some(off) => {
                        i += off;
                        match self.whole_csi(&input[i..]) {
                            Some((n, entered_mode)) => {
                                i += n;
                                let clear = self.pending_clear.take();
                                if entered_mode || clear.is_some() {
                                    flush_pass!(i);
                                    if entered_mode {
                                        out.push(Chunk::ModeEnter);
                                    }
                                    if let Some(full_reset) = clear {
                                        out.push(Chunk::ClearScrollback { full_reset });
                                    }
                                    pass_start = i;
                                }
                            }
                            None => {
                                at_esc!();
                            }
                        }
                    }
                    None => i = input.len(),
                },
                State::Esc => {
                    match b {
                        b']' => {
                            flush_before_esc!();
                            self.state = State::OscNum;
                            self.buf.clear();
                            pass_start = i + 1;
                        }
                        b'_' => {
                            flush_before_esc!();
                            self.state = State::ApcCtl;
                            self.buf.clear();
                            pass_start = i + 1;
                        }
                        _ => {
                            self.state = State::Ground;
                            // The ESC may have been in a previous chunk or outside the pass slice
                            // (e.g. reprocessed after dropping an aborted OSC 7577).
                            if pass_start >= i || i == 0 || input[i - 1] != 0x1b {
                                out.push(Chunk::Pass(Cow::Owned(vec![0x1b])));
                                pass_start = i;
                            }
                            // Otherwise ESC is part of the pending pass slice already.
                            match b {
                                0x1b => {
                                    // ESC ESC: flush the first, stay in Esc for the second.
                                    flush_pass!(i);
                                    pass_start = i;
                                    self.state = State::Esc;
                                }
                                b'[' => {
                                    self.state = State::Csi;
                                    self.csi_params.clear();
                                    self.csi_params_overflow = false;
                                    self.csi_ed = EdParams::default();
                                    self.csi_private = None;
                                }
                                b'c' => {
                                    // RIS resets everything. Emit ClearScrollback { full_reset: true }
                                    // after passing ESC c so callers clear blocks/cards/events at
                                    // the exact reset boundary.
                                    self.scroll_region = Some(None);
                                    self.mouse_format = Some(FormatChange::To(MouseFormat::X10));
                                    self.media_more = false;
                                    self.scrollback_cleared = true;
                                    self.broke_scroll_boundary = true;
                                    flush_pass!(i + 1);
                                    out.push(Chunk::ClearScrollback { full_reset: true });
                                    pass_start = i + 1;
                                }
                                b'=' => {
                                    // DECKPAM (application keypad mode) indicates an interactive TUI.
                                    flush_pass!(i + 1);
                                    out.push(Chunk::ModeEnter);
                                    pass_start = i + 1;
                                }
                                _ => {}
                            }
                        }
                    }
                    i += 1;
                }
                State::Csi => {
                    if b == b'?' && self.csi_params.is_empty() && self.csi_private.is_none() {
                        self.csi_private = Some(ModeParams::default());
                        i += 1;
                    } else if b.is_ascii_digit() || b == b';' {
                        let rest = &input[i..];
                        let n = rest
                            .iter()
                            .position(|c| !(c.is_ascii_digit() || *c == b';'))
                            .unwrap_or(rest.len());
                        if let Some(p) = &mut self.csi_private {
                            rest[..n].iter().for_each(|&c| p.feed(c));
                        } else {
                            rest[..n].iter().for_each(|&c| self.csi_ed.feed(c));
                            let room = MAX_CSI_PARAMS.saturating_sub(self.csi_params.len());
                            if n > room {
                                self.csi_params_overflow = true;
                            }
                            self.csi_params.extend_from_slice(&rest[..n.min(room)]);
                        }
                        i += n;
                    } else {
                        let mut mode_enter = false;
                        if let Some(mut p) = self.csi_private.take() {
                            p.end();
                            if let Some(c) = p.format.and_then(|f| format_change(f, b)) {
                                self.mouse_format = Some(c);
                            }
                            if b == b'h' && p.interactive {
                                mode_enter = true;
                            }
                        } else {
                            let truncated = self.csi_params_overflow;
                            self.csi_params_overflow = false;
                            let is_ed3 = std::mem::take(&mut self.csi_ed).is_ed3();
                            let params = std::mem::take(&mut self.csi_params);
                            self.record_plain_csi_params(b, &params, truncated, is_ed3);
                            self.csi_params = params;
                        }
                        let clear_event = self.pending_clear.take();
                        self.end_csi(b);
                        if b == 0x1b {
                            at_esc!();
                        } else {
                            i += 1;
                            if mode_enter || clear_event.is_some() {
                                flush_pass!(i);
                                if mode_enter {
                                    out.push(Chunk::ModeEnter);
                                }
                                if let Some(full_reset) = clear_event {
                                    out.push(Chunk::ClearScrollback { full_reset });
                                }
                                pass_start = i;
                            }
                        }
                    }
                }
                State::OscNum => {
                    if b.is_ascii_digit() && self.buf.len() < MAX_OSC_NUM {
                        self.buf.push(b);
                        i += 1;
                    } else if b == 0x07 || b == 0x1b {
                        // Ends before any `;`: decide on the whole body, as before.
                        self.state = State::Osc;
                    } else if b == b';' && is_intercepted(&self.buf) {
                        self.buf.push(b);
                        self.state = State::Osc;
                        i += 1;
                    } else {
                        // Not ours: replay the prefix and pass the rest through as it comes.
                        let mut raw = Vec::with_capacity(self.buf.len() + 2);
                        raw.extend_from_slice(b"\x1b]");
                        raw.extend_from_slice(&self.buf);
                        out.push(Chunk::Pass(Cow::Owned(raw)));
                        self.buf.clear();
                        self.state = State::OscPass;
                    }
                    pass_start = i;
                }
                State::OscPass => match memchr::memchr2(0x07, 0x1b, &input[i..]) {
                    Some(off) => {
                        i += off;
                        if input[i] == 0x07 {
                            i += 1;
                            self.state = State::Ground;
                        } else {
                            self.state = State::OscPassEsc;
                            i += 1;
                        }
                    }
                    None => i = input.len(),
                },
                State::OscPassEsc => {
                    if b == b'\\' {
                        // ST: pass it, with the ESC if that came in an earlier chunk.
                        if pass_start > i || i == 0 || input[i - 1] != 0x1b {
                            out.push(Chunk::Pass(Cow::Owned(vec![0x1b])));
                            pass_start = i;
                        }
                        self.state = State::Ground;
                        i += 1;
                    } else {
                        // ESC ended the OSC and starts a new sequence.
                        self.state = State::Esc;
                    }
                }
                State::OscPrivatePass => {
                    match input[i..]
                        .iter()
                        .position(|&b| matches!(b, 0x07 | 0x1b | CAN | SUB))
                    {
                        Some(off) if matches!(input[i + off], CAN | SUB) => {
                            if off > 0 {
                                out.push(Chunk::Private(input[i..i + off].to_vec()));
                            }
                            self.state = State::Ground;
                            i += off;
                        }
                        Some(off) => {
                            if input[i + off] == 0x07 {
                                out.push(Chunk::Private(input[i..=i + off].to_vec()));
                                self.state = State::Ground;
                            } else {
                                if off > 0 {
                                    out.push(Chunk::Private(input[i..i + off].to_vec()));
                                }
                                self.state = State::OscPrivatePassEsc;
                            }
                            i += off + 1;
                        }
                        None => {
                            if i < input.len() {
                                out.push(Chunk::Private(input[i..].to_vec()));
                            }
                            i = input.len();
                        }
                    }
                    pass_start = i;
                }
                State::OscPrivatePassEsc => {
                    if b == b'\\' {
                        out.push(Chunk::Private(vec![0x1b, b'\\']));
                        self.state = State::Ground;
                        i += 1;
                        pass_start = i;
                    } else {
                        // ESC aborted the private OSC and starts a new sequence.
                        self.state = State::Esc;
                        pass_start = i;
                    }
                }
                State::Osc => {
                    let is_7577 = osc_number(&self.buf) == Some(7577);
                    match input[i..]
                        .iter()
                        .position(|&b| matches!(b, 0x07 | 0x1b | CAN | SUB))
                    {
                        Some(off) if matches!(input[i + off], CAN | SUB) => {
                            // CAN/SUB cancel the sequence: hand it to the terminal as it came,
                            // which drops it (except OSC 7577, which stays daemon-only; private
                            // OSCs go only to the local VT, never forwarded to clients).
                            if is_7577 {
                                self.buf.clear();
                            } else {
                                self.osc_append(&input[i..i + off]);
                                let is_private = osc_number(&self.buf)
                                    .is_some_and(|n| PRIVATE_OSC.contains(&n));
                                let mut raw = b"\x1b]".to_vec();
                                raw.append(&mut self.buf);
                                if is_private {
                                    out.push(Chunk::Private(raw));
                                } else {
                                    out.push(Chunk::Pass(Cow::Owned(raw)));
                                }
                            }
                            self.state = State::Ground;
                            i += off;
                        }
                        Some(off) => {
                            if is_7577 && self.buf.len().saturating_add(off) > MAX_OSC_7577 {
                                // Enforce the OSC 7577 buffer cap before copying excess bytes.
                                self.buf = Vec::new();
                                i += off;
                                self.state = if input[i] == 0x07 {
                                    State::Ground
                                } else {
                                    State::DiscardOscEsc
                                };
                                i += 1;
                            } else {
                                self.osc_append(&input[i..i + off]);
                                i += off;
                                if input[i] == 0x07 {
                                    self.osc_bel = true;
                                    self.finish_osc(out);
                                } else {
                                    self.state = State::OscEsc;
                                }
                                i += 1;
                            }
                        }
                        None => {
                            let rem = input.len() - i;
                            if is_7577 && self.buf.len().saturating_add(rem) > MAX_OSC_7577 {
                                // OSC 7577 longer than our parser holds: discard without copying
                                // excess bytes or forwarding so clients never see it.
                                self.buf = Vec::new();
                                self.state = State::DiscardOsc;
                                i = input.len();
                            } else {
                                self.osc_append(&input[i..]);
                                i = input.len();
                            }
                        }
                    }
                    if self.state == State::Osc && !is_7577 && self.buf.len() > MAX_OSC {
                        // Give up intercepting: replay what we have and stream the rest.
                        // Private OSCs (52 writes, 5522, 7501) stream to Chunk::Private so
                        // huge clipboard payloads never leak into forwarded Event::Output.
                        let is_private =
                            osc_number(&self.buf).is_some_and(|n| PRIVATE_OSC.contains(&n));
                        let mut raw = b"\x1b]".to_vec();
                        raw.append(&mut self.buf);
                        if is_private {
                            out.push(Chunk::Private(raw));
                            self.state = State::OscPrivatePass;
                        } else {
                            out.push(Chunk::Pass(Cow::Owned(raw)));
                            self.state = State::OscPass;
                        }
                    }
                    pass_start = i;
                }
                State::OscEsc => {
                    if b == b'\\' {
                        self.osc_bel = false;
                        self.finish_osc(out);
                        i += 1;
                        pass_start = i;
                    } else if osc_number(&self.buf) == Some(7577) {
                        // ESC aborted OSC 7577: drop the sequence (never forwarded) and reprocess
                        // ESC + b through normal escape handling so CSI/RIS/OSC/APC state stays
                        // in sync with libghostty-vt.
                        self.buf.clear();
                        self.state = State::Esc;
                        pass_start = i;
                    } else if osc_number(&self.buf).is_some_and(|n| PRIVATE_OSC.contains(&n)) {
                        // ESC aborted a private OSC: flush buffered bytes to local VT only,
                        // then reprocess ESC + b normally.
                        let mut raw = b"\x1b]".to_vec();
                        raw.append(&mut self.buf);
                        out.push(Chunk::Private(raw));
                        self.state = State::Esc;
                        pass_start = i;
                    } else {
                        // ESC aborted the OSC: replay it raw and reprocess ESC + b through normal
                        // escape handling so CSI/RIS/OSC/APC state stays in sync with libghostty-vt.
                        let mut raw = b"\x1b]".to_vec();
                        raw.append(&mut self.buf);
                        out.push(Chunk::Pass(Cow::Owned(raw)));
                        self.state = State::Esc;
                        pass_start = i;
                    }
                }
                State::ApcCtl => {
                    let rest = &input[i..];
                    let room = MAX_APC_CTL.saturating_sub(self.buf.len());
                    let scan = &rest[..rest.len().min(room)];
                    match memchr::memchr3(b';', 0x1b, 0x07, scan) {
                        Some(off) => {
                            self.buf.extend_from_slice(&scan[..off]);
                            i += off;
                            let semicolon = input[i] == b';';
                            if self.takes_apc() {
                                self.state = State::Apc;
                                if semicolon {
                                    self.buf.push(b';');
                                    i += 1;
                                }
                            } else {
                                self.pass_apc_prefix(out);
                            }
                        }
                        None if scan.len() < rest.len() => {
                            // Control data this long is not a transmission we read.
                            self.buf.extend_from_slice(scan);
                            i += scan.len();
                            self.pass_apc_prefix(out);
                        }
                        None => {
                            self.buf.extend_from_slice(scan);
                            i = input.len();
                        }
                    }
                    pass_start = i;
                }
                State::ApcPass => match memchr::memchr(0x1b, &input[i..]) {
                    Some(off) => {
                        i += off + 1;
                        self.state = State::ApcPassEsc;
                    }
                    None => i = input.len(),
                },
                State::ApcPassEsc => {
                    if b == b'\\' {
                        // ST: pass it, with the ESC if that came in an earlier chunk.
                        if pass_start > i || i == 0 || input[i - 1] != 0x1b {
                            out.push(Chunk::Pass(Cow::Owned(vec![0x1b])));
                            pass_start = i;
                        }
                        self.state = State::Ground;
                        i += 1;
                    } else {
                        // ESC ended the APC and starts a new sequence.
                        self.state = State::Esc;
                    }
                }
                State::Apc => {
                    let is_flow = self.apc_is_flow;
                    let term_pos = if is_flow {
                        input[i..]
                            .iter()
                            .position(|&b| matches!(b, 0x1b | 0x07 | CAN | SUB))
                    } else {
                        input[i..]
                            .iter()
                            .position(|&b| matches!(b, 0x1b | 0x07 | 0x9c | CAN | SUB))
                    };
                    match term_pos {
                        Some(off) if matches!(input[i + off], CAN | SUB) => {
                            // Cancelled: drop it; CAN/SUB go on to the terminal.
                            self.buf.clear();
                            self.reset_apc_meta();
                            self.state = State::Ground;
                            i += off;
                        }
                        Some(off) => {
                            let piece = &input[i..i + off];
                            let term = input[i + off];
                            if self.buf.len().saturating_add(piece.len()) > self.apc_max {
                                if is_flow {
                                    self.flow_dropped = self.flow_dropped.saturating_add(1);
                                }
                                self.discard_is_flow = is_flow;
                                self.buf = Vec::new();
                                self.reset_apc_meta();
                                self.state = if term == 0x1b {
                                    State::DiscardEsc
                                } else {
                                    self.discard_is_flow = false;
                                    State::Ground
                                };
                                i += off + 1;
                            } else {
                                self.apc_append(piece);
                                i += off;
                                if term == 0x1b {
                                    self.state = State::ApcEsc;
                                } else {
                                    out.push(Chunk::Apc(std::mem::take(&mut self.buf)));
                                    self.reset_apc_meta();
                                    self.state = State::Ground;
                                }
                                i += 1;
                            }
                        }
                        None => {
                            let piece = &input[i..];
                            if self.buf.len().saturating_add(piece.len()) > self.apc_max {
                                if is_flow {
                                    self.flow_dropped = self.flow_dropped.saturating_add(1);
                                }
                                self.discard_is_flow = is_flow;
                                self.buf = Vec::new();
                                self.reset_apc_meta();
                                self.state = State::Discard;
                            } else {
                                self.apc_append(piece);
                            }
                            i = input.len();
                        }
                    }
                    pass_start = i;
                }
                State::ApcEsc => {
                    if b == b'\\' {
                        out.push(Chunk::Apc(std::mem::take(&mut self.buf)));
                        self.reset_apc_meta();
                        self.state = State::Ground;
                        i += 1;
                    } else {
                        // Aborted APC: drop it, reprocess ESC + b.
                        self.buf.clear();
                        self.reset_apc_meta();
                        self.state = State::Esc;
                        out.push(Chunk::Pass(Cow::Owned(Vec::new())));
                        out.pop();
                    }
                    pass_start = i;
                }
                State::Discard => {
                    let term_pos = if self.discard_is_flow {
                        input[i..]
                            .iter()
                            .position(|&b| matches!(b, 0x1b | 0x07 | CAN | SUB))
                    } else {
                        input[i..]
                            .iter()
                            .position(|&b| matches!(b, 0x1b | 0x07 | 0x9c | CAN | SUB))
                    };
                    match term_pos {
                        Some(off) if matches!(input[i + off], CAN | SUB) => {
                            self.discard_is_flow = false;
                            self.state = State::Ground;
                            i += off;
                        }
                        Some(off) => {
                            i += off;
                            self.state = if input[i] == 0x1b {
                                State::DiscardEsc
                            } else {
                                self.discard_is_flow = false;
                                State::Ground
                            };
                            i += 1;
                        }
                        None => i = input.len(),
                    }
                    pass_start = i;
                }
                State::DiscardEsc => {
                    self.discard_is_flow = false;
                    if b == b'\\' {
                        self.state = State::Ground;
                        i += 1;
                        pass_start = i;
                    } else {
                        // ESC aborted the oversized APC: reprocess ESC + b normally.
                        self.state = State::Esc;
                        pass_start = i;
                    }
                }
                State::DiscardOsc => {
                    match input[i..]
                        .iter()
                        .position(|&b| matches!(b, 0x1b | 0x07 | CAN | SUB))
                    {
                        Some(off) if matches!(input[i + off], CAN | SUB) => {
                            self.state = State::Ground;
                            i += off;
                        }
                        Some(off) => {
                            i += off;
                            self.state = if input[i] == 0x07 {
                                State::Ground
                            } else {
                                State::DiscardOscEsc
                            };
                            i += 1;
                        }
                        None => i = input.len(),
                    }
                    pass_start = i;
                }
                State::DiscardOscEsc => {
                    if b == b'\\' {
                        self.state = State::Ground;
                        i += 1;
                        pass_start = i;
                    } else {
                        // ESC aborted the oversized OSC 7577: reprocess ESC + b normally.
                        self.state = State::Esc;
                        pass_start = i;
                    }
                }
            }
        }

        match self.state {
            State::Ground | State::Csi | State::OscPass | State::ApcPass => {
                flush_pass!(input.len())
            }
            State::Esc | State::OscPassEsc | State::ApcPassEsc => {
                // Pending ESC at the end: emit everything before it; the ESC itself is
                // re-emitted once we know what follows.
                let end = input.len() - 1;
                if pass_start <= end && input.get(end) == Some(&0x1b) {
                    flush_pass!(end);
                }
            }
            _ => {}
        }
    }

    /// Fast path for a complete, well-formed CSI at the start of `bytes` (which starts with
    /// ESC): its length and whether it entered an alt-screen or interactive mode, after noting
    /// DECSTBM and mouse format modes. `None` leaves it to the state machine (split across chunks,
    /// or bytes the state machine treats specially).
    fn whole_csi(&mut self, bytes: &[u8]) -> Option<(usize, bool)> {
        if bytes.get(1) != Some(&b'[') {
            return None;
        }
        // One pass: parameter bytes, then intermediates, then the final byte.
        let mut j = 2;
        let mut numeric = true;
        while let Some(&c) = bytes.get(j) {
            if !(0x30..=0x3f).contains(&c) {
                break;
            }
            numeric &= c <= b';' && c != b':';
            j += 1;
        }
        let params_end = j;
        while let Some(&c) = bytes.get(j) {
            if !(0x20..=0x2f).contains(&c) {
                break;
            }
            j += 1;
        }
        let fin = *bytes.get(j)?;
        if !(0x40..=0x7e).contains(&fin) {
            return None;
        }
        if numeric && params_end == j {
            let mut ed = EdParams::default();
            bytes[2..params_end].iter().for_each(|&c| ed.feed(c));
            let param_len = params_end - 2;
            let truncated = param_len > MAX_CSI_PARAMS;
            let params = &bytes[2..params_end.min(2 + MAX_CSI_PARAMS)];
            self.record_plain_csi_params(fin, params, truncated, ed.is_ed3());
        }
        let mut entered_mode = false;
        if bytes[2] == b'?' && params_end == j {
            let (fmt, interactive) = scan_mode_params(&bytes[3..params_end]);
            if let Some(c) = fmt.and_then(|f| format_change(f, fin)) {
                self.mouse_format = Some(c);
            }
            if fin == b'h' && interactive {
                entered_mode = true;
            }
        }
        Some((j + 1, entered_mode))
    }

    /// Whether the APC whose control data is in `buf` is taken out of the stream:
    /// `thurm;flow;...` cards (capped at `MAX_FLOW_APC`), kitty graphics transmissions from a
    /// file, temporary file or shared memory (and their continuation chunks), which Thurm reads
    /// itself; everything when graphics are off.
    fn takes_apc(&mut self) -> bool {
        if self.buf == b"thurm" {
            self.apc_max = MAX_FLOW_APC;
            self.apc_is_flow = true;
            return true;
        }
        self.reset_apc_meta();
        if self.all_apc {
            return true;
        }
        let Some(ctl) = self.buf.strip_prefix(b"G") else {
            return false;
        };
        let (mut medium, mut more, mut command) = (b'd', false, false);
        for kv in ctl.split(|&b| b == b',') {
            match kv {
                [b't', b'=', m, ..] => {
                    medium = *m;
                    command = true;
                }
                [b'a', b'=', ..] => command = true,
                [b'm', b'=', rest @ ..] => more = rest == b"1",
                _ => {}
            }
        }
        // A new command ends an unfinished chunked transmission instead of continuing it.
        if command {
            self.media_more = false;
        }
        let media = self.media_more || matches!(medium, b'f' | b't' | b's');
        if media {
            self.media_more = more;
        }
        media
    }

    /// Not ours: replay the buffered start of the APC and pass the rest through as it comes.
    fn pass_apc_prefix(&mut self, out: &mut Vec<Chunk<'_>>) {
        let mut raw = Vec::with_capacity(self.buf.len() + 2);
        raw.extend_from_slice(b"\x1b_");
        raw.extend_from_slice(&self.buf);
        out.push(Chunk::Pass(Cow::Owned(raw)));
        self.buf.clear();
        self.state = State::ApcPass;
    }

    /// A CSI ended with `b` (its final byte, or whatever interrupted it).
    fn end_csi(&mut self, b: u8) {
        self.state = if b == 0x1b { State::Esc } else { State::Ground };
    }

    fn record_plain_csi_params(&mut self, fin: u8, params: &[u8], truncated: bool, is_ed3: bool) {
        match fin {
            b'r' => self.scroll_region = Some(parse_decstbm(params)),
            b'J' => {
                if is_ed3 {
                    self.scrollback_cleared = true;
                    self.pending_clear = Some(false);
                    self.broke_scroll_boundary = true;
                } else if truncated
                    || params.is_empty()
                    || csi_has_param(params, 0)
                    || csi_has_param(params, 1)
                    || csi_has_param(params, 2)
                {
                    self.broke_scroll_boundary = true;
                }
            }
            b'H' | b'f' | b'S' | b'T' => {
                self.broke_scroll_boundary = true;
            }
            _ => {}
        }
    }

    fn finish_osc(&mut self, out: &mut Vec<Chunk<'_>>) {
        self.state = State::Ground;
        let body = std::mem::take(&mut self.buf);
        let num = osc_number(&body);
        if num == Some(7577) {
            if body.len() <= MAX_OSC_7577
                && let Some(payload) = body.strip_prefix(b"7577;")
            {
                let term_len = if self.osc_bel { 1 } else { 2 };
                let total_len = 2 + body.len() + term_len;
                out.push(Chunk::ProgramResume {
                    body: payload.to_vec(),
                    total_len,
                });
            }
        } else if num == Some(52) && is_osc52_query(&body) {
            out.push(Chunk::Osc(body));
        } else if num.is_some_and(|n| PRIVATE_OSC.contains(&n)) {
            let mut raw = Vec::with_capacity(body.len() + 4);
            raw.extend_from_slice(b"\x1b]");
            raw.extend_from_slice(&body);
            raw.extend_from_slice(if self.osc_bel { b"\x07" } else { b"\x1b\\" });
            out.push(Chunk::Private(raw));
        } else if num.is_some_and(|n| INTERCEPTED_OSC.contains(&n)) {
            out.push(Chunk::Osc(body));
        } else {
            let mut raw = Vec::with_capacity(body.len() + 4);
            raw.extend_from_slice(b"\x1b]");
            raw.extend_from_slice(&body);
            if self.osc_bel {
                raw.push(0x07);
            } else {
                raw.extend_from_slice(b"\x1b\\");
            }
            out.push(Chunk::Pass(Cow::Owned(raw)));
        }
    }
}

/// Offset of the next ESC. Escapes usually come a few bytes apart (SGR runs), where a plain
/// loop beats memchr's setup; long runs of text go to memchr.
#[inline]
fn find_esc(bytes: &[u8]) -> Option<usize> {
    let head = bytes.len().min(16);
    if let Some(off) = bytes[..head].iter().position(|&c| c == 0x1b) {
        return Some(off);
    }
    memchr::memchr(0x1b, &bytes[head..]).map(|off| off + head)
}

fn csi_has_param(params: &[u8], target: u32) -> bool {
    !params.is_empty()
        && params.split(|&b| b == b';').any(|p| {
            !p.is_empty()
                && std::str::from_utf8(p)
                    .ok()
                    .and_then(|s| s.parse::<u32>().ok())
                    == Some(target)
        })
}

/// DECSTBM parameters to a scroll region (`None`: the full screen).
fn parse_decstbm(params: &[u8]) -> Option<(u16, u16)> {
    let p = String::from_utf8_lossy(params);
    let mut it = p.split(';').map(|v| v.parse::<u16>().ok());
    let top = it.next().flatten().unwrap_or(1).max(1);
    let bottom = it.next().flatten();
    if top == 1 && bottom.is_none() {
        return None;
    }
    bottom.map(|b| (top, b)).filter(|&(t, b)| b > t)
}

/// The last mouse format mode in a DEC private mode CSI's parameters: libghostty-vt applies
/// the modes in order, so it is the one that counts.
fn scan_mode_params(params: &[u8]) -> (Option<MouseFormat>, bool) {
    let mut p = ModeParams::default();
    params.iter().for_each(|&c| p.feed(c));
    p.end();
    (p.format, p.interactive)
}

/// The mouse format change a DEC private mode set (`h`), reset (`l`) or restore (`r`,
/// XTRESTORE) of `format`'s mode makes.
fn format_change(format: MouseFormat, fin: u8) -> Option<FormatChange> {
    match fin {
        b'h' => Some(FormatChange::To(format)),
        b'l' => Some(FormatChange::To(MouseFormat::X10)),
        b'r' => Some(FormatChange::Restored(format)),
        _ => None,
    }
}

fn osc_number(body: &[u8]) -> Option<u32> {
    let num_end = body.iter().position(|&b| b == b';').unwrap_or(body.len());
    std::str::from_utf8(&body[..num_end]).ok()?.parse().ok()
}

fn is_osc52_query(body: &[u8]) -> bool {
    let Some(rest) = body.strip_prefix(b"52;") else {
        return false;
    };
    let Some(split) = rest.iter().position(|&b| b == b';') else {
        return false;
    };
    &rest[split + 1..] == b"?"
}

fn is_intercepted(body: &[u8]) -> bool {
    osc_number(body).is_some_and(|n| INTERCEPTED_OSC.contains(&n))
}

/// CAN and SUB cancel an escape sequence in progress (ECMA-48).
const CAN: u8 = 0x18;
const SUB: u8 = 0x1a;

/// Where the unterminated end of `bytes` starts: an escape sequence that has no final byte or
/// terminator yet, or the start of an incomplete UTF-8 character. `bytes.len()` when the
/// stream ends between sequences. Replaying that tail into a fresh parser before the rest of
/// the stream (a daemon upgraded in place) completes the sequence instead of cutting it.
pub fn unterminated_tail(bytes: &[u8]) -> usize {
    let Some(esc) = memchr::memrchr(0x1b, bytes) else {
        return utf8_tail(bytes, 0);
    };
    let seq = &bytes[esc..];
    // ESC \ (ST) ends whatever string sequence came before.
    if seq.get(1) == Some(&b'\\') {
        return utf8_tail(bytes, esc + 2);
    }
    if sequence_complete(seq) {
        return utf8_tail(bytes, esc + sequence_len(seq));
    }
    // A lone ESC at the end may be the start of the ST of a string sequence opened earlier:
    // then the tail starts at that sequence.
    if seq.len() == 1 {
        return string_opener(&bytes[..esc]).unwrap_or(esc);
    }
    esc
}

fn is_flow_apc_body(body: &[u8]) -> bool {
    body.starts_with(b"thurm;")
}

fn flow_apc_terminated(body: &[u8]) -> bool {
    body.iter().any(|&b| matches!(b, 0x07 | CAN | SUB))
}

/// The start of an unterminated string sequence (OSC, DCS, APC, PM, SOS) whose last byte is
/// in `bytes`, when `bytes` ends inside one.
fn string_opener(bytes: &[u8]) -> Option<usize> {
    let esc = memchr::memrchr(0x1b, bytes)?;
    let kind = *bytes.get(esc + 1)?;
    let body = &bytes[esc + 2..];
    let open = match kind {
        b']' => !body.contains(&0x07),
        b'_' if is_flow_apc_body(body) => !flow_apc_terminated(body),
        b'P' | b'_' | b'^' | b'X' => true,
        _ => false,
    };
    open.then_some(esc)
}

/// Whether `seq` (starting with ESC) is a complete escape sequence.
fn sequence_complete(seq: &[u8]) -> bool {
    sequence_len(seq) <= seq.len() && sequence_len(seq) > 0
}

/// Length of the escape sequence at the start of `seq`, or `usize::MAX` when it isn't complete.
fn sequence_len(seq: &[u8]) -> usize {
    let Some(&kind) = seq.get(1) else {
        return usize::MAX;
    };
    match kind {
        b'[' => seq[2..]
            .iter()
            .position(|b| (0x40..=0x7e).contains(b))
            .map_or(usize::MAX, |i| i + 3),
        // OSC ends with BEL or ST; intercepted flow APCs also end with BEL/CAN/SUB; the others
        // with ST (ESC \, whose ESC we'd have found last).
        b']' => seq[2..]
            .iter()
            .position(|&b| b == 0x07)
            .map_or(usize::MAX, |i| i + 3),
        b'_' if is_flow_apc_body(&seq[2..]) => seq[2..]
            .iter()
            .position(|&b| matches!(b, 0x07 | CAN | SUB))
            .map_or(usize::MAX, |i| i + 3),
        b'P' | b'_' | b'^' | b'X' => usize::MAX,
        // ESC, intermediates, final byte.
        _ => seq[1..]
            .iter()
            .position(|b| (0x30..=0x7e).contains(b))
            .map_or(usize::MAX, |i| i + 2),
    }
}

/// `from`, or the start of an incomplete UTF-8 character at the end of `bytes[from..]`.
fn utf8_tail(bytes: &[u8], from: usize) -> usize {
    let end = bytes.len();
    let start = end.saturating_sub(3).max(from);
    for i in (start..end).rev() {
        let b = bytes[i];
        if b & 0xc0 == 0x80 {
            continue; // continuation byte
        }
        let need = match b {
            0xc0..=0xdf => 2,
            0xe0..=0xef => 3,
            0xf0..=0xf7 => 4,
            _ => 1,
        };
        return if end - i < need { i } else { end };
    }
    end
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn title_scan_tells_titles_from_output() {
        let only = |bytes: &[u8]| TitleScan::default().only_titles(bytes);
        assert!(only(b"\x1b]0;Command Code\x07"));
        assert!(only(b"\x1b]2;a\x1b\\\x1b]1;b\x07"));
        assert!(!only(b""));
        assert!(!only(b"\x1b]0;title\x07x"));
        assert!(!only(b"\x1b]7;file:///tmp\x07"));
        assert!(!only(b"\x1b[2J"));
    }

    #[test]
    fn title_scan_follows_a_title_across_reads() {
        let mut scan = TitleScan::default();
        assert!(scan.only_titles(b"\x1b]0;Comm"));
        assert!(scan.only_titles(b"and Code\x1b"));
        assert!(scan.only_titles(b"\\"));
        assert!(scan.only_titles(b"\x1b"));
        assert!(!scan.only_titles(b"[2J"));
        assert!(scan.only_titles(b"\x1b]0;x\x07"));
    }

    /// Feed `input` split at every possible position and in one piece; all must agree.
    fn run(input: &[u8]) -> (Vec<u8>, Vec<Chunk<'static>>) {
        let collect = |parts: &[&[u8]]| {
            let mut f = StreamFilter::new();
            let mut pass = Vec::new();
            let mut seqs = Vec::new();
            for p in parts {
                let mut out = Vec::new();
                f.feed(p, &mut out);
                for c in out {
                    match c {
                        Chunk::Pass(b) => pass.extend_from_slice(&b),
                        Chunk::Apc(a) => seqs.push(Chunk::Apc(a)),
                        Chunk::Osc(o) => seqs.push(Chunk::Osc(o)),
                        Chunk::Private(o) => seqs.push(Chunk::Private(o)),
                        Chunk::ProgramResume { body, total_len } => {
                            seqs.push(Chunk::ProgramResume { body, total_len })
                        }
                        Chunk::ModeEnter | Chunk::ClearScrollback { .. } => {}
                    }
                }
            }
            (pass, seqs)
        };
        let whole = collect(&[input]);
        for split in 0..=input.len() {
            let (a, b) = input.split_at(split);
            assert_eq!(collect(&[a, b]), whole, "split at {split}");
        }
        let bytes: Vec<&[u8]> = input.chunks(1).collect();
        assert_eq!(collect(&bytes), whole, "byte by byte");
        whole
    }

    #[test]
    fn private_osc_is_kept_whole_with_its_terminator() {
        let (pass, seqs) = run(b"a\x1b]7501;state=done\x07b\x1b]7501;?\x1b\\c");
        assert_eq!(pass, b"abc");
        assert_eq!(
            seqs,
            vec![
                Chunk::Private(b"\x1b]7501;state=done\x07".to_vec()),
                Chunk::Private(b"\x1b]7501;?\x1b\\".to_vec()),
            ]
        );
    }

    #[test]
    fn program_resume_osc_is_daemon_only_and_bounded() {
        let (pass, seqs) = run(b"a\x1b]7577;pid=1:time=2:clear=1:mac=aa\x07b\x1b]7577;?\x1b\\c");
        assert_eq!(pass, b"abc");
        assert_eq!(
            seqs,
            vec![
                Chunk::ProgramResume {
                    body: b"pid=1:time=2:clear=1:mac=aa".to_vec(),
                    total_len: b"\x1b]7577;pid=1:time=2:clear=1:mac=aa\x07".len(),
                },
                Chunk::ProgramResume {
                    body: b"?".to_vec(),
                    total_len: b"\x1b]7577;?\x1b\\".len(),
                },
            ]
        );
        // Bare `OSC 7577` without semicolon is dropped without leaking.
        let (pass, seqs) = run(b"a\x1b]7577\x07b");
        assert_eq!(pass, b"ab");
        assert!(seqs.is_empty());
        // Aborted OSC 7577 is dropped (ignored) and does not leak bytes to clients.
        let (pass, seqs) = run(b"a\x1b]7577;pid=1\x18b\x1b]7577;pid=2\x1b[1mc");
        assert_eq!(pass, b"a\x18b\x1b[1mc");
        assert!(seqs.is_empty());
        // Oversized OSC 7577 (> MAX_OSC_7577) is discarded without buffering excess bytes.
        for term in [&b"\x1b\\"[..], &b"\x07"[..]] {
            let mut huge = b"a\x1b]7577;".to_vec();
            huge.extend(std::iter::repeat_n(b'A', MAX_OSC_7577 + 128));
            huge.extend_from_slice(term);
            huge.push(b'b');
            let mut f = StreamFilter::new();
            let mut out = Vec::new();
            f.feed(&huge, &mut out);
            // Checked where the body is copied: the terminator clears the buffer, so its size
            // afterwards would not show a copy of the whole body made first.
            assert!(
                f.osc_peak <= MAX_OSC_7577,
                "oversized OSC 7577 was buffered beyond the cap: {}",
                f.osc_peak
            );
            let mut pass = Vec::new();
            let mut resumes = 0;
            for c in out {
                match c {
                    Chunk::Pass(b) => pass.extend_from_slice(&b),
                    Chunk::ProgramResume { .. } => resumes += 1,
                    _ => {}
                }
            }
            assert_eq!(pass, b"ab");
            assert_eq!(resumes, 0);
        }

        // While an oversized OSC 7577 is still arriving (no terminator yet) its body is never
        // copied: in one chunk four times the cap, or in pieces that cross it.
        {
            let mut f = StreamFilter::new();
            let mut out = Vec::new();
            let mut chunk = b"\x1b]7577;".to_vec();
            chunk.extend(std::iter::repeat_n(b'A', MAX_OSC_7577 * 4));
            f.feed(&chunk, &mut out);
            assert_eq!(f.osc_7577_discard(), 1);
            assert!(f.buf.capacity() <= 2 * MAX_OSC_7577, "{}", f.buf.capacity());
            let piece = vec![b'A'; MAX_OSC_7577 / 3];
            let mut out = Vec::new();
            let mut f = StreamFilter::new();
            f.feed(b"\x1b]7577;", &mut out);
            for _ in 0..8 {
                f.feed(&piece, &mut out);
                assert!(f.buf.capacity() <= 2 * MAX_OSC_7577, "{}", f.buf.capacity());
            }
            assert_eq!(f.osc_7577_discard(), 1);
        }

        // A discard handed to a new filter (an in-place upgrade) keeps the rest out.
        for (state, rest) in [
            (1u8, &b"AAAA\x07b"[..]),
            (2, &b"\\b"[..]),
            (1, &b"AA\x1b\\b"[..]),
        ] {
            let mut f = StreamFilter::new();
            f.restore_osc_7577_discard(state);
            assert_eq!(f.osc_7577_discard(), state);
            let mut out = Vec::new();
            f.feed(rest, &mut out);
            let pass: Vec<u8> = out
                .iter()
                .filter_map(|c| match c {
                    Chunk::Pass(b) => Some(b.to_vec()),
                    _ => None,
                })
                .flatten()
                .collect();
            assert_eq!(pass, b"b", "state {state}");
            assert_eq!(f.osc_7577_discard(), 0);
        }
        // Nothing to restore leaves the filter as it was.
        let mut f = StreamFilter::new();
        f.restore_osc_7577_discard(0);
        assert_eq!(f.osc_7577_discard(), 0);

        // Oversized zero-padded OSC `07577;` across split feeds never leaks to clients or VT.
        {
            let mut f = StreamFilter::new();
            let mut pass = Vec::new();
            let mut resumes = 0;
            let mut feed = |chunk: &[u8]| {
                let mut out = Vec::new();
                f.feed(chunk, &mut out);
                assert!(f.buf.len() <= MAX_OSC_7577);
                for c in out {
                    match c {
                        Chunk::Pass(b) => pass.extend_from_slice(&b),
                        Chunk::ProgramResume { .. } => resumes += 1,
                        _ => {}
                    }
                }
            };
            feed(b"a\x1b]07577;");
            for _ in 0..3 {
                feed(&vec![b'X'; MAX_OSC_7577 / 2 + 1024]);
            }
            feed(b"\x1b");
            feed(b"\\b");
            assert_eq!(pass, b"ab");
            assert_eq!(resumes, 0);
        }

        // Aborted OSC 7577 followed by DECSTBM keeps scroll-region tracking in sync (single & split).
        for chunks in [
            vec![&b"a\x1b]7577;pid=1\x1b[5;20rb"[..]],
            vec![&b"a\x1b]7577;pid=1\x1b"[..], &b"[5;20rb"[..]],
            vec![&b"a\x1b]7577;pid=1"[..], &b"\x1b[5;20rb"[..]],
        ] {
            let mut f = StreamFilter::new();
            let mut pass = Vec::new();
            for c in chunks {
                let mut out = Vec::new();
                f.feed(c, &mut out);
                for item in out {
                    match item {
                        Chunk::Pass(b) => pass.extend_from_slice(&b),
                        Chunk::ProgramResume { .. } => panic!("unexpected resume"),
                        _ => {}
                    }
                }
            }
            assert_eq!(pass, b"a\x1b[5;20rb");
            assert_eq!(f.take_scroll_region(), Some(Some((5, 20))));
        }

        // Oversized OSC 7577 aborted by ESC + CSI recovers identically in single and split feeds.
        let payload = vec![b'Z'; MAX_OSC_7577 + 64];
        let mut whole = b"a\x1b]7577;".to_vec();
        whole.extend_from_slice(&payload);
        whole.extend_from_slice(b"\x1b[3;12rb");
        for split in [
            whole.len(),
            12 + MAX_OSC_7577,
            whole.len() - 8,
            whole.len() - 7,
        ] {
            let mut f = StreamFilter::new();
            let mut pass = Vec::new();
            let (first, second) = whole.split_at(split);
            for part in [first, second] {
                if part.is_empty() {
                    continue;
                }
                let mut out = Vec::new();
                f.feed(part, &mut out);
                for item in out {
                    match item {
                        Chunk::Pass(b) => pass.extend_from_slice(&b),
                        Chunk::ProgramResume { .. } => panic!("unexpected resume"),
                        _ => {}
                    }
                }
            }
            assert_eq!(pass, b"a\x1b[3;12rb", "split={split}");
            assert_eq!(f.take_scroll_region(), Some(Some((3, 12))), "split={split}");
        }
    }

    #[test]
    fn unterminated_tails() {
        fn tail(b: &[u8]) -> &[u8] {
            &b[unterminated_tail(b)..]
        }
        assert_eq!(tail(b"plain text\r\n"), b"");
        assert_eq!(tail(b"red \x1b[31mtext"), b"");
        assert_eq!(tail(b"red \x1b[31"), b"\x1b[31");
        assert_eq!(tail(b"red \x1b"), b"\x1b");
        assert_eq!(tail(b"x \x1b]0;title"), b"\x1b]0;title");
        assert_eq!(tail(b"x \x1b]0;title\x07"), b"");
        assert_eq!(tail(b"x \x1b]0;title\x1b"), b"\x1b]0;title\x1b");
        assert_eq!(tail(b"x \x1b]0;title\x1b\\"), b"");
        assert_eq!(tail(b"x \x1b_Ga=T;AAAA"), b"\x1b_Ga=T;AAAA");
        assert_eq!(tail(b"x \x1b_Ga=T;AAAA\x1b\\done"), b"");
        assert_eq!(tail(b"x \x1b(B"), b"");
        assert_eq!(tail(b"x \x1b("), b"\x1b(");
        assert_eq!(tail("caf\u{e9}".as_bytes()), b"");
        assert_eq!(tail(&"caf\u{e9}".as_bytes()[..4]), &[0xc3]);
        assert_eq!(
            tail(&"\u{1f600}".as_bytes()[..3]),
            &"\u{1f600}".as_bytes()[..3]
        );
        assert_eq!(tail(&[b'\x1b', b'[', b'm', 0xe2, 0x94]), &[0xe2, 0x94]);
    }

    #[test]
    fn can_and_sub_cancel_sequences() {
        // A cancelled APC transmission is dropped; CAN goes on, and so does the text after.
        let (pass, seqs) = run(b"\x1b_Ga=T,t=f;L3Rt\x18after");
        assert_eq!(pass, b"\x18after");
        assert!(seqs.is_empty());
        // A cancelled OSC reaches the terminal as it came (which drops it), not as an OSC.
        let (pass, seqs) = run(b"\x1b]0;title\x1aafter");
        assert_eq!(pass, b"\x1b]0;title\x1aafter");
        assert!(seqs.is_empty());
    }

    #[test]
    fn plain_text_passes() {
        let (pass, seqs) = run(b"hello \x1b[31mworld\x1b[0m\r\n");
        assert_eq!(pass, b"hello \x1b[31mworld\x1b[0m\r\n");
        assert!(seqs.is_empty());
    }

    #[test]
    fn direct_apc_passes_through() {
        for input in [
            &b"a\x1b_Gi=1,a=q;AAAA\x1b\\b"[..],
            b"a\x1b_Ga=d,d=i,i=7\x1b\\b",
            b"a\x1b_Ga=T,t=d,m=1;AAAA\x1b\\\x1b_Gm=0;BBBB\x1b\\b",
            b"a\x1b_other\x1b\\b",
            // Aborted by another sequence.
            b"a\x1b_Gi=1;AA\x1b[1mb",
        ] {
            let (pass, seqs) = run(input);
            assert_eq!(pass, input.to_vec(), "{input:?}");
            assert!(seqs.is_empty(), "{input:?}");
        }
    }

    #[test]
    fn file_transmissions_are_extracted() {
        let (pass, seqs) =
            run(b"a\x1b_Ga=T,t=f,m=1;L3Rt\x1b\\\x1b_Gm=0;cA==\x1b\\b\x1b_Ga=p,i=1\x1b\\");
        assert_eq!(pass, b"ab\x1b_Ga=p,i=1\x1b\\");
        assert_eq!(
            seqs,
            vec![
                Chunk::Apc(b"Ga=T,t=f,m=1;L3Rt".to_vec()),
                Chunk::Apc(b"Gm=0;cA==".to_vec())
            ]
        );
        for m in *b"st" {
            let input = [&b"\x1b_Ga=t,t="[..], &[m], b";eA==\x1b\\"].concat();
            let (pass, seqs) = run(&input);
            assert!(pass.is_empty());
            assert_eq!(seqs.len(), 1);
        }
    }

    #[test]
    fn unfinished_file_transmission_does_not_eat_the_next_command() {
        // A chunked file transmission that never ends, then a direct image: it passes through.
        let (pass, seqs) = run(b"\x1b_Ga=T,t=f,m=1;L3Rt\x1b\\\x1b_Ga=T,f=100;AAAA\x1b\\");
        assert_eq!(pass, b"\x1b_Ga=T,f=100;AAAA\x1b\\");
        assert_eq!(seqs, vec![Chunk::Apc(b"Ga=T,t=f,m=1;L3Rt".to_vec())]);
        // RIS ends it too.
        let (pass, seqs) = run(b"\x1b_Ga=T,t=f,m=1;L3Rt\x1b\\\x1bc\x1b_Gm=0;AAAA\x1b\\");
        assert_eq!(pass, b"\x1bc\x1b_Gm=0;AAAA\x1b\\");
        assert_eq!(seqs.len(), 1);
    }

    #[test]
    fn all_apc_when_graphics_are_off() {
        let mut f = StreamFilter::new();
        f.all_apc = true;
        let mut out = Vec::new();
        f.feed(b"a\x1b_Gi=1;AAAA\x1b\\b", &mut out);
        assert_eq!(
            out,
            vec![
                Chunk::Pass(Cow::Borrowed(&b"a"[..])),
                Chunk::Apc(b"Gi=1;AAAA".to_vec()),
                Chunk::Pass(Cow::Borrowed(&b"b"[..])),
            ]
        );
    }

    #[test]
    fn intercepted_osc_st_and_bel() {
        let (pass, seqs) = run(b"x\x1b]99;;hi\x07y\x1b]133;A\x1b\\z");
        assert_eq!(pass, b"xyz");
        assert_eq!(
            seqs,
            vec![
                Chunk::Osc(b"99;;hi".to_vec()),
                Chunk::Osc(b"133;A".to_vec())
            ]
        );
        // OSC 52 query: intercepted without forwarding in Chunk::Pass.
        let (pass, seqs) = run(b"x\x1b]52;c;?\x1b\\y");
        assert_eq!(pass, b"xy");
        assert_eq!(seqs, vec![Chunk::Osc(b"52;c;?".to_vec())]);
        // OSC 52 write and OSC 5522: routed to Chunk::Private only.
        let (pass, seqs) = run(b"x\x1b]52;c;aGVsbG8=\x07y\x1b]5522;type=write;aGVsbG8=\x1b\\z");
        assert_eq!(pass, b"xyz");
        assert_eq!(
            seqs,
            vec![
                Chunk::Private(b"\x1b]52;c;aGVsbG8=\x07".to_vec()),
                Chunk::Private(b"\x1b]5522;type=write;aGVsbG8=\x1b\\".to_vec()),
            ]
        );
    }

    #[test]
    fn other_osc_passes_verbatim() {
        let input = b"\x1b]0;title\x07\x1b]8;;http://x\x1b\\link\x1b]8;;\x1b\\";
        let (pass, seqs) = run(input);
        assert_eq!(pass, input.to_vec());
        assert!(seqs.is_empty());
    }

    #[test]
    fn aborted_osc_is_replayed() {
        let (pass, seqs) = run(b"\x1b]0;ti\x1b[1m");
        assert_eq!(pass, b"\x1b]0;ti\x1b[1m");
        assert!(seqs.is_empty());
    }

    #[test]
    fn double_escape() {
        let (pass, seqs) = run(b"\x1b\x1b]99;;hi\x07!");
        assert_eq!(pass, b"\x1b!");
        assert_eq!(seqs, vec![Chunk::Osc(b"99;;hi".to_vec())]);
    }

    #[test]
    fn osc_aborted_by_new_osc() {
        let (pass, seqs) = run(b"\x1b]0;a\x1b]99;;hello\x1b\\");
        assert_eq!(pass, b"\x1b]0;a");
        assert_eq!(seqs, vec![Chunk::Osc(b"99;;hello".to_vec())]);
    }

    #[test]
    fn utf8_passes() {
        let (pass, _) = run("żółw ⇒ 🦀".as_bytes());
        assert_eq!(pass, "żółw ⇒ 🦀".as_bytes());
    }
    #[test]
    fn tracks_scroll_region_across_chunks() {
        let mut f = StreamFilter::new();
        let mut feed = |b: &[u8]| {
            f.feed(b, &mut Vec::new());
            f.take_scroll_region()
        };
        assert_eq!(feed(b"plain text without escapes"), None);
        assert_eq!(feed(b"abc\x1b[5;20rdef"), Some(Some((5, 20))));
        // Split mid-sequence, including right after the ESC.
        assert_eq!(feed(b"xyz\x1b"), None);
        assert_eq!(feed(b"[2;1"), None);
        assert_eq!(feed(b"0r tail"), Some(Some((2, 10))));
        assert_eq!(feed(b"\x1b[r"), Some(None));
        assert_eq!(feed(b"\x1b[3;9r\x1bc"), Some(None));
        // Other sequences leave it alone.
        assert_eq!(feed(b"\x1b[1;31mred\x1b[0m\x1b[2J\x1b[?25l"), None);
    }

    #[test]
    fn tracks_mouse_format_across_chunks() {
        use FormatChange::*;
        use MouseFormat::*;
        let mut f = StreamFilter::new();
        let mut feed = |b: &[u8]| {
            f.feed(b, &mut Vec::new());
            f.take_mouse_format()
        };
        assert_eq!(feed(b"\x1b[?1000h\x1b[?25l\x1b[1006h"), None);
        assert_eq!(feed(b"\x1b[?1006h\x1b[?1016h"), Some(To(SgrPixels)));
        assert_eq!(feed(b"\x1b[?1000;1015;1006;1003h"), Some(To(Sgr)));
        assert_eq!(feed(b"\x1b[?1016l"), Some(To(X10)));
        assert_eq!(feed(b"\x1b[?1006r"), Some(Restored(Sgr)));
        assert_eq!(feed(b"\x1b[?1006s\x1b[?1000l"), None);
        // Split mid-sequence, including right after the ESC and the `?`.
        assert_eq!(feed(b"xyz\x1b"), None);
        assert_eq!(feed(b"[?"), None);
        assert_eq!(feed(b"10"), None);
        assert_eq!(feed(b"05h tail"), Some(To(Utf8)));
        // A long list split mid-way: the format mode after the first chunk counts.
        let modes = (1..40).map(|m| m.to_string()).collect::<Vec<_>>().join(";");
        assert_eq!(feed(format!("\x1b[?{modes}").as_bytes()), None);
        assert_eq!(feed(b";1016;25h"), Some(To(SgrPixels)));
        assert_eq!(feed(b"\x1b[?1006h\x1bc"), Some(To(X10)));
        // DECSTBM is not a mode restore, nor the other way round.
        assert_eq!(feed(b"\x1b[1006r"), None);
        assert_eq!(feed(b"\x1b[?1;10r"), None);
        assert_eq!(f.take_scroll_region(), Some(None));
    }

    #[test]
    fn other_osc_streams_through() {
        for input in [
            &b"a\x1b]6;some long data\x07b"[..],
            b"a\x1b]6;data\x1b\\b",
            b"a\x1b]12345678;x\x07b",
            b"a\x1b];no number\x07b",
            b"a\x1b]L?\x1b\\b",
            // Aborted by another sequence, or by an OSC we intercept.
            b"a\x1b]6;xy\x1b[1mb",
            b"\x1b]6;xy\x1b]99;;t\x07z",
            b"a\x1b]7;file://h/tmp\x07b",
            b"a\x1b]1337;CurrentDir=/tmp\x07b",
        ] {
            let (pass, seqs) = run(input);
            let expected: Vec<u8> = if input.starts_with(b"\x1b]6;xy\x1b]99") {
                b"\x1b]6;xyz".to_vec()
            } else {
                input.to_vec()
            };
            assert_eq!(pass, expected, "{input:?}");
            assert_eq!(seqs.is_empty(), !input.ends_with(b"\x07z"), "{input:?}");
        }
        // Passed through without being buffered.
        let mut f = StreamFilter::new();
        let mut out = Vec::new();
        f.feed(b"\x1b]6;", &mut out);
        out.clear();
        f.feed(b"payload", &mut out);
        assert_eq!(out, vec![Chunk::Pass(Cow::Borrowed(&b"payload"[..]))]);
    }

    #[test]
    fn oversized_private_osc_stays_private_and_recovers_on_abort_or_cancel() {
        let feed_parts = |parts: &[&[u8]]| -> (Vec<u8>, Vec<u8>, bool) {
            let mut f = StreamFilter::new();
            let mut pass = Vec::new();
            let mut priv_bytes = Vec::new();
            let mut other = false;
            for p in parts {
                let mut out = Vec::new();
                f.feed(p, &mut out);
                for c in out {
                    match c {
                        Chunk::Pass(b) => pass.extend_from_slice(&b),
                        Chunk::Private(b) => priv_bytes.extend_from_slice(&b),
                        _ => other = true,
                    }
                }
            }
            (pass, priv_bytes, other)
        };

        // Exceed MAX_OSC (8 MiB) on OSC 52 write and OSC 5522: must stream via Chunk::Private
        // and never leak into Chunk::Pass, even when split right across ESC and '\'.
        for prefix in [&b"\x1b]52;c;"[..], b"\x1b]5522;type=write;"] {
            let mut body = b"before".to_vec();
            body.extend_from_slice(prefix);
            body.extend(std::iter::repeat_n(b'A', MAX_OSC + 1024));
            body.extend_from_slice(b"\x1b\\after");

            let (pass, priv_bytes, other) = feed_parts(&[&body]);
            assert!(!other);
            assert_eq!(pass, b"beforeafter");
            let mut expected = prefix.to_vec();
            expected.extend(std::iter::repeat_n(b'A', MAX_OSC + 1024));
            expected.extend_from_slice(b"\x1b\\");
            assert_eq!(priv_bytes, expected);

            // Split between ESC and '\' of ST inside OscPrivatePass.
            let split_at = body.len() - b"\\after".len();
            let (a, b) = body.split_at(split_at);
            let (pass2, priv2, other2) = feed_parts(&[a, b]);
            assert!(!other2);
            assert_eq!(pass2, b"beforeafter");
            assert_eq!(priv2, expected);
        }

        // CAN / SUB inside OscPrivatePass returns to Ground without leaking payload.
        let mut can_input = b"\x1b]52;c;".to_vec();
        can_input.extend(std::iter::repeat_n(b'B', MAX_OSC + 64));
        can_input.push(CAN);
        can_input.extend_from_slice(b"after");
        let (pass, _, other) = feed_parts(&[&can_input]);
        assert!(!other);
        assert_eq!(pass, b"\x18after");

        // ESC + non-'\' inside OscPrivatePassEsc aborts cleanly into normal CSI parsing
        // (both whole and split right after ESC).
        let mut esc_input = b"\x1b]5522;".to_vec();
        esc_input.extend(std::iter::repeat_n(b'C', MAX_OSC + 64));
        esc_input.extend_from_slice(b"\x1b[1mafter");
        let (pass, _, other) = feed_parts(&[&esc_input]);
        assert!(!other);
        assert_eq!(pass, b"\x1b[1mafter");

        let split_esc = esc_input.len() - b"[1mafter".len();
        let (a, b) = esc_input.split_at(split_esc);
        let (pass_split, _, other_split) = feed_parts(&[a, b]);
        assert!(!other_split);
        assert_eq!(pass_split, b"\x1b[1mafter");
    }

    #[test]
    fn non_private_osc_abort_reprocesses_ed3_ris_and_tracks_kitty_apc_across_states() {
        let mut f = StreamFilter::new();
        let mut out = Vec::new();
        f.feed(b"\x1b]133;A\x1b[3J", &mut out);
        assert!(f.take_scrollback_cleared(), "aborted OSC followed by ED 3 must clear scrollback");
        assert!(f.take_broke_scroll_boundary());

        let mut f2 = StreamFilter::new();
        let mut out2 = Vec::new();
        f2.feed(b"\x1b]133;A\x1bc", &mut out2);
        assert!(f2.take_scrollback_cleared(), "aborted OSC followed by RIS must clear scrollback");
        assert!(f2.take_broke_scroll_boundary());

        // may_receive_kitty_apc in State::Esc / State::Osc / *Esc states
        let mut f_esc = StreamFilter::new();
        f_esc.feed(b"\x1b", &mut Vec::new());
        assert!(f_esc.may_receive_kitty_apc(b"[0m\x1b_Ga=T"));
        assert!(f_esc.may_receive_kitty_apc(b"_Ga=T"));
        assert!(!f_esc.may_receive_kitty_apc(b"[0m"));

        let mut f_osc = StreamFilter::new();
        f_osc.feed(b"\x1b]2;title", &mut Vec::new());
        assert!(f_osc.may_receive_kitty_apc(b"\x07\x1b_Ga=T"));
        assert!(!f_osc.may_receive_kitty_apc(b"\x07ok"));

        let mut f_oscesc = StreamFilter::new();
        f_oscesc.feed(b"\x1b]2;title\x1b", &mut Vec::new());
        assert!(f_oscesc.may_receive_kitty_apc(b"_Ga=T"));
    }

    #[test]
    fn title_scan_borrowed_fast_path_and_split_chunks() {
        let mut scan = TitleScan::default();
        assert!(!scan.only_titles(b""));
        assert!(!scan.only_titles(b"plain terminal output\r\n"));
        assert!(scan.only_titles(b"\x1b]0;hello\x07"));
        assert!(scan.only_titles(b"\x1b]2;world\x1b\\"));
        assert!(scan.only_titles(b"\x1b]0;a\x07\x1b]1;b\x1b\\"));
        assert!(!scan.only_titles(b"\x1b]0;a\x07visible"));

        // Split title across multiple chunks (pending populated then drained).
        assert!(scan.only_titles(b"\x1b"));
        assert!(scan.only_titles(b"]"));
        assert!(scan.only_titles(b"2;split-title"));
        assert!(scan.only_titles(b"\x1b"));
        assert!(scan.only_titles(b"\\"));
        // After draining, ordinary text returns false cleanly.
        assert!(!scan.only_titles(b"normal output"));

        // Aborted pending title followed by non-title clears pending and returns false.
        assert!(scan.only_titles(b"\x1b]0;partial"));
        assert!(!scan.only_titles(b"\x07trailing-text"));
        assert!(scan.only_titles(b"\x1b]0;fresh\x07"));
    }

    #[test]
    fn flow_apc_framed_split_and_capped_incrementally() {
        let mut f = StreamFilter::new();
        let mut out = Vec::new();
        // Valid frame split across chunks with ESC \.
        let payload = br#"{"v":1,"title":"ok","nodes":[{"kind":"text","text":"hi"}]}"#;
        f.feed(b"before\x1b_thurm;flow;", &mut out);
        f.feed(&payload[..10], &mut out);
        f.feed(&payload[10..], &mut out);
        f.feed(b"\x1b\\after", &mut out);
        let mut expected_apc = b"thurm;flow;".to_vec();
        expected_apc.extend_from_slice(payload);
        assert!(out.contains(&Chunk::Apc(expected_apc)));
        assert_eq!(f.take_flow_dropped(), 0);

        // Oversized single-write flow APC is dropped without buffering past MAX_FLOW_APC.
        f.apc_peak = 0;
        let mut big = b"\x1b_thurm;flow;".to_vec();
        big.extend(std::iter::repeat_n(b'a', MAX_FLOW_APC + 4096));
        big.extend_from_slice(b"\x1b\\tail");
        let mut out2 = Vec::new();
        f.feed(&big, &mut out2);
        assert_eq!(f.take_flow_dropped(), 1);
        assert!(!out2.iter().any(|c| matches!(c, Chunk::Apc(_))));
        assert!(
            f.apc_peak <= MAX_FLOW_APC,
            "buffered {} bytes before oversize drop (limit {MAX_FLOW_APC})",
            f.apc_peak
        );
        assert!(out2.contains(&Chunk::Pass(Cow::Borrowed(b"tail"))));

        // Oversized chunked flow APC terminated with BEL (0x07) recovers cleanly.
        f.apc_peak = 0;
        let mut out3 = Vec::new();
        f.feed(b"\x1b_thurm;flow;", &mut out3);
        let chunk = vec![b'x'; MAX_FLOW_APC];
        f.feed(&chunk, &mut out3);
        f.feed(b"overflow\x07recovered", &mut out3);
        assert_eq!(f.take_flow_dropped(), 1);
        assert!(!out3.iter().any(|c| matches!(c, Chunk::Apc(_))));
        assert!(
            f.apc_peak <= MAX_FLOW_APC,
            "chunked buffered {} bytes before oversize drop (limit {MAX_FLOW_APC})",
            f.apc_peak
        );
        assert!(out3.contains(&Chunk::Pass(Cow::Borrowed(b"recovered"))));

        // Kitty graphics off (all_apc = true) still caps thurm;flow; at MAX_FLOW_APC.
        f.all_apc = true;
        let mut out4 = Vec::new();
        f.feed(&big, &mut out4);
        assert_eq!(f.take_flow_dropped(), 1);
        assert!(!out4.iter().any(|c| matches!(c, Chunk::Apc(_))));
    }

    #[test]
    fn flow_apc_preserves_utf8_0x9c_bytes_and_handles_split_st_bel_can_sub() {
        let mut f = StreamFilter::new();
        // ✓ (E2 9C 93), ✅ (E2 9C 85), and “ (E2 80 9C) all contain raw byte 0x9c.
        let utf8_payload = "thurm;flow;{\"v\":1,\"title\":\"✓ ✅ “ok”\",\"nodes\":[{\"kind\":\"text\",\"text\":\"✓\"}]}".as_bytes();
        assert!(utf8_payload.contains(&0x9c));
        let mut frame = b"\x1b_".to_vec();
        frame.extend_from_slice(utf8_payload);
        frame.extend_from_slice(b"\x1b\\after");
        let mut out = Vec::new();
        f.feed(&frame, &mut out);
        assert!(out.contains(&Chunk::Apc(utf8_payload.to_vec())));
        assert_eq!(out.iter().filter(|c| matches!(c, Chunk::Pass(_))).count(), 1);
        assert!(out.contains(&Chunk::Pass(Cow::Borrowed(b"after"))));

        // Split ESC + \ across two feed calls.
        let mut out_split = Vec::new();
        f.feed(b"\x1b_", &mut out_split);
        f.feed(utf8_payload, &mut out_split);
        f.feed(b"\x1b", &mut out_split);
        assert!(out_split.is_empty());
        f.feed(b"\\done", &mut out_split);
        assert!(out_split.contains(&Chunk::Apc(utf8_payload.to_vec())));
        assert!(out_split.contains(&Chunk::Pass(Cow::Borrowed(b"done"))));

        // BEL termination delivers the APC intact.
        let mut bel_frame = b"\x1b_".to_vec();
        bel_frame.extend_from_slice(utf8_payload);
        bel_frame.extend_from_slice(b"\x07ok");
        let mut out_bel = Vec::new();
        f.feed(&bel_frame, &mut out_bel);
        assert!(out_bel.contains(&Chunk::Apc(utf8_payload.to_vec())));
        assert!(out_bel.contains(&Chunk::Pass(Cow::Borrowed(b"ok"))));

        // CAN and SUB cancel the APC and forward CAN/SUB to the terminal.
        for cancel in [CAN, SUB] {
            let mut out_c = Vec::new();
            let tail = [cancel, b'X'];
            f.feed(b"\x1b_thurm;flow;{\"v\":1", &mut out_c);
            f.feed(&tail, &mut out_c);
            assert!(!out_c.iter().any(|c| matches!(c, Chunk::Apc(_))));
            let passed: Vec<u8> = out_c
                .iter()
                .filter_map(|c| match c {
                    Chunk::Pass(b) => Some(b.as_ref()),
                    _ => None,
                })
                .flatten()
                .copied()
                .collect();
            assert_eq!(passed, vec![cancel, b'X']);
        }
    }

    #[test]
    fn oversized_flow_apc_aborted_by_esc_sequences_reprocesses_escape() {
        let mut f = StreamFilter::new();
        let make_overflow = |tail: &[u8]| {
            let mut b = b"\x1b_thurm;flow;".to_vec();
            b.extend(std::iter::repeat_n(b'a', MAX_FLOW_APC + 16));
            b.extend_from_slice(tail);
            b
        };

        // ESC [ 3 J clears scrollback and passes through cleanly.
        let mut out1 = Vec::new();
        let buf1 = make_overflow(b"\x1b[3Jafter");
        f.feed(&buf1, &mut out1);
        assert_eq!(f.take_flow_dropped(), 1);
        assert!(f.take_scrollback_cleared());
        let p1: Vec<u8> = out1
            .iter()
            .filter_map(|c| match c {
                Chunk::Pass(b) => Some(b.as_ref()),
                _ => None,
            })
            .flatten()
            .copied()
            .collect();
        assert_eq!(p1, b"\x1b[3Jafter");

        // ESC c (RIS) clears scrollback and passes through cleanly.
        let mut out2 = Vec::new();
        let buf2 = make_overflow(b"\x1bcnext");
        f.feed(&buf2, &mut out2);
        assert_eq!(f.take_flow_dropped(), 1);
        assert!(f.take_scrollback_cleared());
        let p2: Vec<u8> = out2
            .iter()
            .filter_map(|c| match c {
                Chunk::Pass(b) => Some(b.as_ref()),
                _ => None,
            })
            .flatten()
            .copied()
            .collect();
        assert_eq!(p2, b"\x1bcnext");

        // ESC ESC \ aborts discard, reprocesses ESC \, and returns to Ground.
        let mut out3 = Vec::new();
        let buf3 = make_overflow(b"\x1b\x1b\\live");
        f.feed(&buf3, &mut out3);
        assert_eq!(f.take_flow_dropped(), 1);
        let p3: Vec<u8> = out3
            .iter()
            .filter_map(|c| match c {
                Chunk::Pass(b) => Some(b.as_ref()),
                _ => None,
            })
            .flatten()
            .copied()
            .collect();
        assert!(p3.ends_with(b"live"), "got {p3:?}");
        // Verify filter is back in Ground by framing a valid APC next.
        let mut out4 = Vec::new();
        f.feed(b"\x1b_thurm;flow;{\"v\":1}\x1b\\", &mut out4);
        assert!(out4.contains(&Chunk::Apc(b"thurm;flow;{\"v\":1}".to_vec())));
    }

    #[test]
    fn non_flow_kitty_apc_preserves_8bit_st_and_flow_unterminated_tail_matches_terminators() {
        let mut f = StreamFilter::new();
        let mut out = Vec::new();
        // Intercepted Kitty file APC terminated by 8-bit ST (0x9c) completes cleanly.
        f.feed(b"\x1b_Gt=f,a=t;YWJj\x9cafter", &mut out);
        assert!(out.contains(&Chunk::Apc(b"Gt=f,a=t;YWJj".to_vec())));
        assert!(out.contains(&Chunk::Pass(Cow::Borrowed(b"after"))));

        // Closed flow APCs (BEL, CAN, SUB) followed by plain text leave no pending carry.
        fn tail(b: &[u8]) -> &[u8] {
            &b[unterminated_tail(b)..]
        }
        assert_eq!(tail(b"\x1b_thurm;flow;{\"v\":1}\x07plain"), b"");
        assert_eq!(tail(b"\x1b_thurm;flow;{\"v\":1}\x18plain"), b"");
        assert_eq!(tail(b"\x1b_thurm;flow;{\"v\":1}\x1aplain"), b"");
        assert_eq!(tail(b"\x1b_thurm;flow;{\"v\":1}\x07plain\x1b"), b"\x1b");
        // Genuinely split flow APC stays in the carry tail.
        assert_eq!(
            tail(b"ok\x1b_thurm;flow;{\"v\":1"),
            b"\x1b_thurm;flow;{\"v\":1"
        );
        assert_eq!(
            tail(b"ok\x1b_thurm;flow;{\"v\":1\x1b"),
            b"\x1b_thurm;flow;{\"v\":1\x1b"
        );
    }

    #[test]
    fn ed3_clear_marker_requires_single_parameter() {
        for rejected in [
            &b"\x1b[3;0J"[..],
            &b"\x1b[0;3J"[..],
            &b"\x1b[3;3J"[..],
            &b"\x1b[3;;J"[..],
            &b"\x1b[;3J"[..],
            &b"\x1b[3:0J"[..],
            &b"\x1b[0000000000000003;0J"[..],
            &b"\x1b[0000000000000003;;J"[..],
            &b"\x1b[00000000000000003;1J"[..],
            &b"\x1b[4294967299J"[..],
        ] {
            // Whole CSI in one feed.
            let mut f = StreamFilter::new();
            let mut out = Vec::new();
            f.feed(rejected, &mut out);
            assert!(
                !out.iter().any(|c| matches!(c, Chunk::ClearScrollback { .. })),
                "multi-param or truncated ED {rejected:?} must not emit ClearScrollback"
            );
            assert!(!f.take_scrollback_cleared(), "must not set scrollback_cleared for {rejected:?}");

            // Split byte-by-byte across feeds.
            let mut f_split = StreamFilter::new();
            let mut out_split = Vec::new();
            for byte in rejected {
                f_split.feed(std::slice::from_ref(byte), &mut out_split);
            }
            assert!(
                !out_split.iter().any(|c| matches!(c, Chunk::ClearScrollback { .. })),
                "split multi-param or truncated ED {rejected:?} must not emit ClearScrollback"
            );
            assert!(!f_split.take_scrollback_cleared());
        }

        // Valid single-parameter ED 3 (including leading zeros past MAX_CSI_PARAMS and Ghostty's
        // trailing semicolon) emits ClearScrollback.
        for accepted in [
            &b"\x1b[3J"[..],
            &b"\x1b[03J"[..],
            &b"\x1b[3;J"[..],
            &b"\x1b[0000000000000003;J"[..],
            &b"\x1b[00000000000000003J"[..],
            &b"\x1b[00000000000000003;J"[..],
        ] {
            let mut f = StreamFilter::new();
            let mut out = Vec::new();
            f.feed(accepted, &mut out);
            assert!(
                out.contains(&Chunk::ClearScrollback { full_reset: false }),
                "expected ClearScrollback for {accepted:?}"
            );
            assert!(f.take_scrollback_cleared(), "expected scrollback_cleared for {accepted:?}");

            let mut f_split = StreamFilter::new();
            let mut out_split = Vec::new();
            for byte in accepted {
                f_split.feed(std::slice::from_ref(byte), &mut out_split);
            }
            assert!(
                out_split.contains(&Chunk::ClearScrollback { full_reset: false }),
                "expected split ClearScrollback for {accepted:?}"
            );
            assert!(f_split.take_scrollback_cleared());
        }
    }
}
