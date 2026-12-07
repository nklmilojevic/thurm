//! Key, mouse, focus and paste encoding, by libghostty-vt's encoders (legacy xterm sequences
//! and the kitty keyboard protocol, configured from the terminal's modes). Thurm maps its
//! events onto libghostty-vt's.

use std::ptr;

use ghostty_vt_rs_sys as ffi;
use thurm_proto::{Key, KeyAction, KeyEvent, MouseButton, MouseEvent, MouseKind, NamedKey, mods};

use crate::vt::Vt;

/// Atomic bitfield encoding all terminal state needed for zero-lock keystroke encoding and
/// fast-path checks in `thurm_key`.
pub mod key_mode {
    pub const KITTY_FLAGS_MASK: u32 = 0x1F;
    pub const APP_CURSOR: u32 = 1 << 5;
    pub const APP_KEYPAD: u32 = 1 << 6;
    pub const IGNORE_KEYPAD_WITH_NUMLOCK: u32 = 1 << 7;
    pub const ALT_ESC_PREFIX: u32 = 1 << 8;
    pub const MODIFY_OTHER_KEYS_2: u32 = 1 << 9;
    pub const BACKARROW_KEY_MODE: u32 = 1 << 10;
    pub const LINE_FEED_NEW_LINE: u32 = 1 << 11;
    pub const HAS_SELECTION: u32 = 1 << 12;
    pub const SCROLLED_BACK: u32 = 1 << 13;

    #[inline]
    pub const fn kitty_report_event_types(bits: u32) -> bool {
        (bits & 0x2) != 0
    }
}

/// Standalone key encoder configured purely from a `key_mode` bitmask, decoupling keystroke
/// encoding from `Vt` / `Terminal` locks.
pub struct StandaloneKeyEncoder {
    key: ffi::KeyEncoder,
    key_event: ffi::KeyEvent,
}

unsafe impl Send for StandaloneKeyEncoder {}

impl Default for StandaloneKeyEncoder {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for StandaloneKeyEncoder {
    fn drop(&mut self) {
        unsafe {
            ffi::ghostty_key_event_free(self.key_event);
            ffi::ghostty_key_encoder_free(self.key);
        }
    }
}

impl StandaloneKeyEncoder {
    pub fn new() -> Self {
        let mut e = Self {
            key: ptr::null_mut(),
            key_event: ptr::null_mut(),
        };
        unsafe {
            ffi::ghostty_key_encoder_new(ptr::null(), &mut e.key);
            ffi::ghostty_key_event_new(ptr::null(), &mut e.key_event);
        }
        e
    }

    pub fn encode(&mut self, mode_bits: u32, ev: &KeyEvent) -> Vec<u8> {
        let flags = (mode_bits & key_mode::KITTY_FLAGS_MASK) as u8;
        let lnm = (mode_bits & key_mode::LINE_FEED_NEW_LINE) != 0;
        encode_with_key_encoder(self.key, self.key_event, ev, flags, lnm, |encoder| unsafe {
            use ffi::KeyEncoderOption as O;
            let set_bool = |opt: O::Type, val: bool| {
                ffi::ghostty_key_encoder_set(encoder, opt, (&val as *const bool).cast());
            };
            set_bool(
                O::CURSOR_KEY_APPLICATION,
                (mode_bits & key_mode::APP_CURSOR) != 0,
            );
            set_bool(
                O::KEYPAD_KEY_APPLICATION,
                (mode_bits & key_mode::APP_KEYPAD) != 0,
            );
            set_bool(
                O::IGNORE_KEYPAD_WITH_NUMLOCK,
                (mode_bits & key_mode::IGNORE_KEYPAD_WITH_NUMLOCK) != 0,
            );
            set_bool(
                O::ALT_ESC_PREFIX,
                (mode_bits & key_mode::ALT_ESC_PREFIX) != 0,
            );
            set_bool(
                O::MODIFY_OTHER_KEYS_STATE_2,
                (mode_bits & key_mode::MODIFY_OTHER_KEYS_2) != 0,
            );
            set_bool(
                O::BACKARROW_KEY_MODE,
                (mode_bits & key_mode::BACKARROW_KEY_MODE) != 0,
            );
            let kitty_flags: ffi::KittyKeyFlags = flags as ffi::KittyKeyFlags;
            ffi::ghostty_key_encoder_set(
                encoder,
                O::KITTY_FLAGS,
                (&kitty_flags as *const ffi::KittyKeyFlags).cast(),
            );
        })
    }
}

/// libghostty-vt's key and mouse encoders, with an event of each kind to fill.
pub struct Encoders {
    key: ffi::KeyEncoder,
    key_event: ffi::KeyEvent,
    mouse: ffi::MouseEncoder,
    mouse_event: ffi::MouseEvent,
}

// Only used behind `&mut` of the terminal that owns them.
unsafe impl Send for Encoders {}

impl Default for Encoders {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for Encoders {
    fn drop(&mut self) {
        unsafe {
            ffi::ghostty_key_event_free(self.key_event);
            ffi::ghostty_key_encoder_free(self.key);
            ffi::ghostty_mouse_event_free(self.mouse_event);
            ffi::ghostty_mouse_encoder_free(self.mouse);
        }
    }
}

/// Where the grid is, for mouse positions: its size in cells and a cell's size in pixels.
#[derive(Clone, Copy, Debug)]
pub struct Grid {
    pub cols: u16,
    pub rows: u16,
    pub cell_width: u32,
    pub cell_height: u32,
}

impl Encoders {
    pub fn new() -> Self {
        let mut e = Self {
            key: ptr::null_mut(),
            key_event: ptr::null_mut(),
            mouse: ptr::null_mut(),
            mouse_event: ptr::null_mut(),
        };
        unsafe {
            ffi::ghostty_key_encoder_new(ptr::null(), &mut e.key);
            ffi::ghostty_key_event_new(ptr::null(), &mut e.key_event);
            ffi::ghostty_mouse_encoder_new(ptr::null(), &mut e.mouse);
            ffi::ghostty_mouse_event_new(ptr::null(), &mut e.mouse_event);
        }
        e
    }

    /// Bytes for the PTY for a key, in the terminal's current modes. `kitty`: the kitty
    /// keyboard protocol is enabled in the config (off: keys stay legacy whatever the program
    /// pushed).
    pub fn key(&mut self, vt: &Vt, ev: &KeyEvent, kitty: bool) -> Vec<u8> {
        let flags = if kitty { vt.kitty_flags() } else { 0 };
        let lnm = vt.mode(crate::vt::mode(20, true));
        encode_with_key_encoder(self.key, self.key_event, ev, flags, lnm, |encoder| unsafe {
            ffi::ghostty_key_encoder_set_from_terminal(encoder, vt.raw());
            if !kitty {
                let none: ffi::KittyKeyFlags = 0;
                ffi::ghostty_key_encoder_set(
                    encoder,
                    ffi::KeyEncoderOption::KITTY_FLAGS,
                    (&none as *const ffi::KittyKeyFlags).cast(),
                );
            }
        })
    }

    pub fn probe_modify_other_keys_2(&mut self, vt: &Vt) -> bool {
        let ev = self.key_event;
        let out = unsafe {
            ffi::ghostty_key_encoder_set_from_terminal(self.key, vt.raw());
            let none: ffi::KittyKeyFlags = 0;
            ffi::ghostty_key_encoder_set(
                self.key,
                ffi::KeyEncoderOption::KITTY_FLAGS,
                (&none as *const ffi::KittyKeyFlags).cast(),
            );
            let alt = ffi::OptionAsAlt::TRUE;
            ffi::ghostty_key_encoder_set(
                self.key,
                ffi::KeyEncoderOption::MACOS_OPTION_AS_ALT,
                (&alt as *const ffi::OptionAsAlt::Type).cast(),
            );
            ffi::ghostty_key_event_set_action(ev, ffi::KeyAction::PRESS);
            ffi::ghostty_key_event_set_key(ev, ffi::Key::A);
            ffi::ghostty_key_event_set_mods(ev, ffi::MODS_ALT);
            ffi::ghostty_key_event_set_consumed_mods(ev, 0);
            ffi::ghostty_key_event_set_unshifted_codepoint(ev, 'a' as u32);
            ffi::ghostty_key_event_set_utf8(
                ev,
                ffi::String {
                    ptr: b"a".as_ptr(),
                    len: 1,
                },
            );
            encode(|buf, len, out| ffi::ghostty_key_encoder_encode(self.key, ev, buf, len, out))
        };
        out == b"\x1b[27;3;97~"
    }

    /// Mouse press/release/motion for an application that grabbed the mouse, if its mode
    /// reports this event.
    pub fn mouse(&mut self, vt: &Vt, ev: &MouseEvent, grid: Grid) -> Option<Vec<u8>> {
        let action = match ev.kind {
            MouseKind::Press => ffi::MouseAction::PRESS,
            MouseKind::Release => ffi::MouseAction::RELEASE,
            MouseKind::Move => ffi::MouseAction::MOTION,
        };
        let button = match ev.button {
            MouseButton::Left => Some(ffi::MouseButton::LEFT),
            MouseButton::Middle => Some(ffi::MouseButton::MIDDLE),
            MouseButton::Right => Some(ffi::MouseButton::RIGHT),
            MouseButton::Back => Some(ffi::MouseButton::EIGHT),
            MouseButton::Forward => Some(ffi::MouseButton::NINE),
            MouseButton::None => None,
        };
        // Within the cell the app put the pointer in (the pixel position may be anywhere).
        let (cw, ch) = (grid.cell_width.max(1), grid.cell_height.max(1));
        let x = ev.col as u32 * cw + ev.x.saturating_sub(ev.col as u32 * cw).min(cw - 1);
        let y = ev.row as u32 * ch + ev.y.saturating_sub(ev.row as u32 * ch).min(ch - 1);
        self.encode_mouse(
            vt,
            action,
            button,
            ev.mods,
            (x, y),
            grid,
            ev.button != MouseButton::None,
        )
    }

    /// Wheel movement (`lines` > 0: up) at a cell. For an application that grabbed the mouse
    /// this is buttons 4 / 5; on the alternate screen with alternate scroll mode (1007), arrow
    /// keys. `None` when neither applies.
    #[allow(clippy::too_many_arguments)]
    pub fn wheel(
        &mut self,
        vt: &Vt,
        lines: i32,
        col: u16,
        row: u16,
        m: u8,
        grid: Grid,
        kitty: bool,
    ) -> Option<Vec<u8>> {
        if lines == 0 {
            return None;
        }
        const MAX_WHEEL_LINES: u32 = 128;
        let count = lines.unsigned_abs().min(MAX_WHEEL_LINES);
        let tracking = [9, 1000, 1002, 1003]
            .iter()
            .any(|&n| vt.mode(crate::vt::mode(n, false)));
        let mut out = Vec::new();
        if tracking {
            let button = if lines > 0 {
                ffi::MouseButton::FOUR
            } else {
                ffi::MouseButton::FIVE
            };
            let pos = (
                col as u32 * grid.cell_width.max(1),
                row as u32 * grid.cell_height.max(1),
            );
            for _ in 0..count {
                out.extend(self.encode_mouse(
                    vt,
                    ffi::MouseAction::PRESS,
                    Some(button),
                    m,
                    pos,
                    grid,
                    false,
                )?);
            }
            return Some(out);
        }
        let alternate_scroll = vt.is_alt_screen() && vt.mode(crate::vt::mode(1007, false));
        if !alternate_scroll {
            return None;
        }
        let arrow = KeyEvent {
            key: Key::Named(if lines > 0 {
                NamedKey::Up
            } else {
                NamedKey::Down
            }),
            mods: 0,
            action: KeyAction::Press,
            text: String::new(),
            shifted: None,
            base_layout: None,
        };
        for _ in 0..count {
            out.extend(self.key(vt, &arrow, kitty));
        }
        Some(out)
    }

    #[allow(clippy::too_many_arguments)]
    fn encode_mouse(
        &mut self,
        vt: &Vt,
        action: ffi::MouseAction::Type,
        button: Option<ffi::MouseButton::Type>,
        m: u8,
        (x, y): (u32, u32),
        grid: Grid,
        pressed: bool,
    ) -> Option<Vec<u8>> {
        let size = ffi::MouseEncoderSize {
            size: std::mem::size_of::<ffi::MouseEncoderSize>(),
            screen_width: grid.cols as u32 * grid.cell_width.max(1),
            screen_height: grid.rows as u32 * grid.cell_height.max(1),
            cell_width: grid.cell_width.max(1),
            cell_height: grid.cell_height.max(1),
            ..Default::default()
        };
        let out = unsafe {
            ffi::ghostty_mouse_encoder_set_from_terminal(self.mouse, vt.raw());
            ffi::ghostty_mouse_encoder_set(
                self.mouse,
                ffi::MouseEncoderOption::SIZE,
                (&size as *const ffi::MouseEncoderSize).cast(),
            );
            let any = pressed && action == ffi::MouseAction::MOTION;
            ffi::ghostty_mouse_encoder_set(
                self.mouse,
                ffi::MouseEncoderOption::ANY_BUTTON_PRESSED,
                (&any as *const bool).cast(),
            );
            let ev = self.mouse_event;
            ffi::ghostty_mouse_event_set_action(ev, action);
            match button {
                Some(b) => ffi::ghostty_mouse_event_set_button(ev, b),
                None => ffi::ghostty_mouse_event_clear_button(ev),
            };
            ffi::ghostty_mouse_event_set_mods(ev, ghostty_mods(m));
            ffi::ghostty_mouse_event_set_position(
                ev,
                ffi::MousePosition {
                    x: x as f32,
                    y: y as f32,
                },
            );
            encode(|buf, len, out| ffi::ghostty_mouse_encoder_encode(self.mouse, ev, buf, len, out))
        };
        (!out.is_empty()).then_some(out)
    }
}

fn encode_with_key_encoder(
    encoder: ffi::KeyEncoder,
    ev_: ffi::KeyEvent,
    ev: &KeyEvent,
    flags: u8,
    lnm: bool,
    configure: impl FnOnce(ffi::KeyEncoder),
) -> Vec<u8> {
    if flags == 0 && ev.mods & mods::SUPER != 0 {
        return Vec::new();
    }
    // libghostty-vt's keys stop at F25; the kitty protocol numbers F26-F35 on.
    if let Key::Named(NamedKey::F(n @ 26..=35)) = ev.key {
        return kitty_function_key(n, ev, flags);
    }
    let (key, unshifted) = match ev.key {
        Key::Char(c) => (physical_key(ev.base_layout.unwrap_or(c)), c as u32),
        Key::Named(k) => (named_key(k), 0),
    };
    let m = ghostty_mods(ev.mods);
    let had_text = !ev.text.is_empty() && !ev.text.chars().all(char::is_control);
    let kitty_active = flags != 0 && flags & KITTY_REPORT_ALL == 0;
    let text = match ev.key {
        Key::Char(_) if !had_text && ev.mods & mods::SUPER != 0 => String::new(),
        Key::Char(c) if !had_text => {
            if ev.mods & mods::SHIFT != 0 && ev.mods & mods::CTRL == 0 {
                ev.shifted.unwrap_or(c).to_string()
            } else {
                c.to_string()
            }
        }
        Key::Named(k) if kitty_active && !had_text && is_keypad(k) => String::new(),
        _ => ev.text.clone(),
    };
    let consumed = match ev.key {
        Key::Char(c) if ev.mods & mods::SHIFT != 0 && ev.mods & mods::CTRL == 0 => {
            let shifted_diff = text != c.to_string() && (had_text || ev.shifted.is_some());
            let already_shifted = c != ' '
                && (ev.shifted == Some(c)
                    || (had_text
                        && (c.is_uppercase()
                            || (!c.is_alphanumeric() && !c.is_whitespace()))));
            if shifted_diff || already_shifted {
                ffi::MODS_SHIFT
            } else {
                0
            }
        }
        _ => 0,
    };
    let action = match ev.action {
        KeyAction::Press => ffi::KeyAction::PRESS,
        KeyAction::Repeat => ffi::KeyAction::REPEAT,
        KeyAction::Release => ffi::KeyAction::RELEASE,
    };
    let mut out = unsafe {
        configure(encoder);
        // Option-as-Alt is decided by the app: ALT only arrives when it applies.
        let alt = ffi::OptionAsAlt::TRUE;
        ffi::ghostty_key_encoder_set(
            encoder,
            ffi::KeyEncoderOption::MACOS_OPTION_AS_ALT,
            (&alt as *const ffi::OptionAsAlt::Type).cast(),
        );
        ffi::ghostty_key_event_set_action(ev_, action);
        ffi::ghostty_key_event_set_key(ev_, key);
        ffi::ghostty_key_event_set_mods(ev_, m);
        ffi::ghostty_key_event_set_consumed_mods(ev_, consumed);
        ffi::ghostty_key_event_set_unshifted_codepoint(ev_, unshifted);
        ffi::ghostty_key_event_set_utf8(
            ev_,
            ffi::String {
                ptr: text.as_ptr(),
                len: text.len(),
            },
        );
        encode(|buf, len, out| ffi::ghostty_key_encoder_encode(encoder, ev_, buf, len, out))
    };
    // Line feed/new line mode (LNM): Return sends CR LF.
    if out == b"\r" && lnm {
        out.push(b'\n');
    }
    out
}

pub fn types_input(ev: &KeyEvent) -> bool {
    ev.action != KeyAction::Release
        && !matches!(
            ev.key,
            Key::Named(
                NamedKey::LeftShift
                    | NamedKey::LeftControl
                    | NamedKey::LeftAlt
                    | NamedKey::LeftSuper
                    | NamedKey::RightShift
                    | NamedKey::RightControl
                    | NamedKey::RightAlt
                    | NamedKey::RightSuper
                    | NamedKey::CapsLock
                    | NamedKey::NumLock
            )
        )
}

/// Focus in / out report (for mode 1004, which the caller checks).
pub fn focus(focused: bool) -> Vec<u8> {
    let ev = if focused {
        ffi::FocusEvent::GAINED
    } else {
        ffi::FocusEvent::LOST
    };
    unsafe { encode(|buf, len, out| ffi::ghostty_focus_encode(ev, buf, len, out)) }
}

/// Pasted text for the PTY: unsafe control bytes replaced, bracketed when the mode is on
/// (otherwise newlines become carriage returns).
pub fn paste(text: &str, bracketed: bool) -> Vec<u8> {
    let mut data = text.as_bytes().to_vec();
    unsafe {
        encode(|buf, len, out| {
            ffi::ghostty_paste_encode(
                data.as_mut_ptr().cast(),
                data.len(),
                bracketed,
                buf,
                len,
                out,
            )
        })
    }
}

/// Whether pasting `text` is safe without asking (no newline, no bracketed-paste end marker).
pub fn paste_is_safe(text: &str) -> bool {
    unsafe { ffi::ghostty_paste_is_safe(text.as_ptr().cast(), text.len()) }
}

/// Runs a libghostty-vt encode call, growing the buffer when it's too small.
unsafe fn encode(mut f: impl FnMut(*mut u8, usize, *mut usize) -> ffi::Result::Type) -> Vec<u8> {
    let mut buf = vec![0u8; 64];
    let mut len = 0usize;
    let mut r = f(buf.as_mut_ptr(), buf.len(), &mut len);
    if r == ffi::Result::OUT_OF_SPACE {
        buf.resize(len, 0);
        r = f(buf.as_mut_ptr(), buf.len(), &mut len);
    }
    if r != ffi::Result::SUCCESS {
        return Vec::new();
    }
    buf.truncate(len);
    buf
}

/// F26-F35 in the kitty keyboard protocol (`CSI code ; mods u`, codes 57389-57398): only
/// with the protocol on (legacy encodings have no sequence for them), presses and repeats,
/// and releases when the program asked for event types.
fn kitty_function_key(n: u8, ev: &KeyEvent, flags: u8) -> Vec<u8> {
    // No legacy form exists: any kitty flag makes them CSI-u.
    if flags == 0 || (ev.action == KeyAction::Release && flags & 2 == 0) {
        return Vec::new();
    }
    let code = 57363 + u32::from(n);
    // The protocol's modifier bits are Thurm's own (shift 1, alt 2, ctrl 4, super 8, hyper
    // 16, meta 32, caps lock 64, num lock 128).
    let mods = u32::from(ev.mods) + 1;
    let event = match ev.action {
        KeyAction::Press => "",
        KeyAction::Repeat if flags & 2 != 0 => ":2",
        KeyAction::Repeat => "",
        KeyAction::Release => ":3",
    };
    if mods == 1 && event.is_empty() {
        format!("\x1b[{code}u").into_bytes()
    } else {
        format!("\x1b[{code};{mods}{event}u").into_bytes()
    }
}

fn ghostty_mods(m: u8) -> ffi::Mods {
    let mut g = 0;
    for (t, f) in [
        (mods::SHIFT, ffi::MODS_SHIFT),
        (mods::CTRL, ffi::MODS_CTRL),
        (mods::ALT, ffi::MODS_ALT),
        (mods::SUPER, ffi::MODS_SUPER),
        (mods::CAPS_LOCK, ffi::MODS_CAPS_LOCK),
        (mods::NUM_LOCK, ffi::MODS_NUM_LOCK),
    ] {
        if m & t != 0 {
            g |= f;
        }
    }
    g
}

/// The US-layout physical key producing `c` unshifted.
fn physical_key(c: char) -> ffi::Key::Type {
    use ffi::Key as K;
    match c {
        'a'..='z' => K::A + (c as u32 - 'a' as u32) as ffi::Key::Type,
        '0'..='9' => K::DIGIT_0 + (c as u32 - '0' as u32) as ffi::Key::Type,
        '`' => K::BACKQUOTE,
        '\\' => K::BACKSLASH,
        '[' => K::BRACKET_LEFT,
        ']' => K::BRACKET_RIGHT,
        ',' => K::COMMA,
        '=' => K::EQUAL,
        '-' => K::MINUS,
        '.' => K::PERIOD,
        '\'' => K::QUOTE,
        ';' => K::SEMICOLON,
        '/' => K::SLASH,
        ' ' => K::SPACE,
        _ => K::UNIDENTIFIED,
    }
}

/// The kitty keyboard flag "report all keys as escape codes".
const KITTY_REPORT_ALL: u8 = 8;

/// Keys on the numeric keypad (digits, operators, Enter and its navigation keys).
fn is_keypad(k: NamedKey) -> bool {
    use NamedKey as N;
    matches!(
        k,
        N::Kp0
            | N::Kp1
            | N::Kp2
            | N::Kp3
            | N::Kp4
            | N::Kp5
            | N::Kp6
            | N::Kp7
            | N::Kp8
            | N::Kp9
            | N::KpDecimal
            | N::KpDivide
            | N::KpMultiply
            | N::KpSubtract
            | N::KpAdd
            | N::KpEnter
            | N::KpEqual
            | N::KpSeparator
            | N::KpLeft
            | N::KpRight
            | N::KpUp
            | N::KpDown
            | N::KpPageUp
            | N::KpPageDown
            | N::KpHome
            | N::KpEnd
            | N::KpInsert
            | N::KpDelete
            | N::KpBegin
    )
}

fn named_key(k: NamedKey) -> ffi::Key::Type {
    use NamedKey as N;
    use ffi::Key as K;
    match k {
        N::Escape => K::ESCAPE,
        N::Enter => K::ENTER,
        N::Tab => K::TAB,
        N::Backspace => K::BACKSPACE,
        N::Insert => K::INSERT,
        N::Delete => K::DELETE,
        N::Left => K::ARROW_LEFT,
        N::Right => K::ARROW_RIGHT,
        N::Up => K::ARROW_UP,
        N::Down => K::ARROW_DOWN,
        N::PageUp => K::PAGE_UP,
        N::PageDown => K::PAGE_DOWN,
        N::Home => K::HOME,
        N::End => K::END,
        N::CapsLock => K::CAPS_LOCK,
        N::ScrollLock => K::SCROLL_LOCK,
        N::NumLock => K::NUM_LOCK,
        N::PrintScreen => K::PRINT_SCREEN,
        N::Pause => K::PAUSE,
        N::Menu => K::CONTEXT_MENU,
        N::F(n @ 1..=25) => K::F1 + (n as ffi::Key::Type - 1),
        N::F(_) => K::UNIDENTIFIED,
        N::Kp0 => K::NUMPAD_0,
        N::Kp1 => K::NUMPAD_1,
        N::Kp2 => K::NUMPAD_2,
        N::Kp3 => K::NUMPAD_3,
        N::Kp4 => K::NUMPAD_4,
        N::Kp5 => K::NUMPAD_5,
        N::Kp6 => K::NUMPAD_6,
        N::Kp7 => K::NUMPAD_7,
        N::Kp8 => K::NUMPAD_8,
        N::Kp9 => K::NUMPAD_9,
        N::KpDecimal => K::NUMPAD_DECIMAL,
        N::KpDivide => K::NUMPAD_DIVIDE,
        N::KpMultiply => K::NUMPAD_MULTIPLY,
        N::KpSubtract => K::NUMPAD_SUBTRACT,
        N::KpAdd => K::NUMPAD_ADD,
        N::KpEnter => K::NUMPAD_ENTER,
        N::KpEqual => K::NUMPAD_EQUAL,
        N::KpSeparator => K::NUMPAD_SEPARATOR,
        N::KpLeft => K::NUMPAD_LEFT,
        N::KpRight => K::NUMPAD_RIGHT,
        N::KpUp => K::NUMPAD_UP,
        N::KpDown => K::NUMPAD_DOWN,
        N::KpPageUp => K::NUMPAD_PAGE_UP,
        N::KpPageDown => K::NUMPAD_PAGE_DOWN,
        N::KpHome => K::NUMPAD_HOME,
        N::KpEnd => K::NUMPAD_END,
        N::KpInsert => K::NUMPAD_INSERT,
        N::KpDelete => K::NUMPAD_DELETE,
        N::KpBegin => K::NUMPAD_BEGIN,
        N::MediaPlay | N::MediaPause | N::MediaPlayPause => K::MEDIA_PLAY_PAUSE,
        N::MediaStop => K::MEDIA_STOP,
        N::MediaNext => K::MEDIA_TRACK_NEXT,
        N::MediaPrev => K::MEDIA_TRACK_PREVIOUS,
        N::VolumeDown => K::AUDIO_VOLUME_DOWN,
        N::VolumeUp => K::AUDIO_VOLUME_UP,
        N::VolumeMute => K::AUDIO_VOLUME_MUTE,
        N::LeftShift => K::SHIFT_LEFT,
        N::LeftControl => K::CONTROL_LEFT,
        N::LeftAlt => K::ALT_LEFT,
        N::LeftSuper => K::META_LEFT,
        N::RightShift => K::SHIFT_RIGHT,
        N::RightControl => K::CONTROL_RIGHT,
        N::RightAlt => K::ALT_RIGHT,
        N::RightSuper => K::META_RIGHT,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_grid() -> Grid {
        Grid {
            cols: 80,
            rows: 24,
            cell_width: 10,
            cell_height: 20,
        }
    }

    #[test]
    fn wheel_clamps_extreme_lines_in_mouse_and_alt_scroll_modes() {
        let mut enc = Encoders::new();
        let grid = test_grid();

        // Mouse tracking mode (1000 + 1006 SGR).
        let mut vt = Vt::new(80, 24, 0);
        vt.write(b"\x1b[?1000;1006h");
        let up_128 = enc.wheel(&vt, 128, 0, 0, 0, grid, false).unwrap();
        let down_128 = enc.wheel(&vt, -128, 0, 0, 0, grid, false).unwrap();
        assert_eq!(
            enc.wheel(&vt, i32::MAX, 0, 0, 0, grid, false).unwrap(),
            up_128
        );
        assert_eq!(
            enc.wheel(&vt, i32::MIN, 0, 0, 0, grid, false).unwrap(),
            down_128
        );
        assert_eq!(up_128, b"\x1b[<64;1;1M".repeat(128));
        assert_eq!(down_128, b"\x1b[<65;1;1M".repeat(128));

        // Alternate screen + alternate scroll mode (1007).
        let mut vt = Vt::new(80, 24, 0);
        vt.write(b"\x1b[?1049h\x1b[?1007h");
        let up_128 = enc.wheel(&vt, 128, 0, 0, 0, grid, false).unwrap();
        let down_128 = enc.wheel(&vt, -128, 0, 0, 0, grid, false).unwrap();
        assert_eq!(
            enc.wheel(&vt, i32::MAX, 0, 0, 0, grid, false).unwrap(),
            up_128
        );
        assert_eq!(
            enc.wheel(&vt, i32::MIN, 0, 0, 0, grid, false).unwrap(),
            down_128
        );
        assert_eq!(up_128, b"\x1b[A".repeat(128));
        assert_eq!(down_128, b"\x1b[B".repeat(128));
    }
}
