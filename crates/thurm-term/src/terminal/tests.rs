use super::*;
use thurm_proto::{Key, KeyAction, NamedKey};

fn term(cols: u16, rows: u16) -> Terminal {
    Terminal::new(
        PaneSize {
            cols,
            rows,
            cell_width: 10,
            cell_height: 20,
        },
        EngineConfig::default(),
    )
}

fn row_text(f: &Frame, row: u16) -> String {
    f.lines
        .iter()
        .find(|l| l.row == row)
        .map(|l| {
            l.cells
                .iter()
                .filter(|c| c.flags & cf::WIDE_SPACER == 0)
                .map(|c| c.ch)
                .collect::<String>()
        })
        .unwrap_or_default()
        .trim_end()
        .to_owned()
}

#[test]
fn full_then_incremental_frames() {
    let mut t = term(20, 5);
    let mut view = ClientView::new();
    t.advance(b"hello\r\nworld");
    let s = t.snapshot(1, &mut view).expect("first frame");
    assert!(s.frame.full);
    assert_eq!(s.frame.lines.len(), 5);
    assert_eq!(row_text(&s.frame, 0), "hello");
    assert_eq!(row_text(&s.frame, 1), "world");
    assert_eq!(s.frame.cursor.row, 1);
    assert_eq!(s.frame.cursor.col, 5);

    // Nothing changed: no frame.
    assert!(t.snapshot(1, &mut view).is_none());

    t.advance(b"!");
    let s = t.snapshot(1, &mut view).expect("delta");
    assert!(!s.frame.full);
    assert_eq!(s.frame.lines.len(), 1);
    assert_eq!(s.frame.lines[0].row, 1);
    assert_eq!(row_text(&s.frame, 1), "world!");
}

#[test]
fn colors_and_attributes() {
    let mut t = term(20, 2);
    let mut view = ClientView::new();
    t.advance(b"\x1b[1;31mR\x1b[0m\x1b[38;2;1;2;3mT\x1b[7mI\x1b[0m\x1b[4:3;58;2;9;8;7mC\x1b[0m");
    let s = t.snapshot(1, &mut view).unwrap();
    let cells = &s.frame.lines[0].cells;
    let theme = thurm_config::builtin_theme("thurm").unwrap();
    assert_eq!(cells[0].fg, theme.palette[1]);
    assert!(cells[0].flags & cf::BOLD != 0);
    assert_eq!(cells[1].fg, 0x010203);
    assert!(cells[1].flags & cf::DEFAULT_BG != 0);
    // Inverse swaps fg and bg.
    assert_eq!(cells[2].bg, 0x010203);
    assert!(cells[2].flags & cf::DEFAULT_BG == 0);
    assert!(cells[3].flags & cf::UNDERCURL != 0);
    assert_eq!(cells[3].ul, 0x090807);
    assert_eq!(cells[4].ul, proto::NO_COLOR);
}

#[test]
fn osc_palette_override_and_query() {
    let mut t = term(10, 2);
    t.advance(b"\x1b]4;1;rgb:ff/00/00\x07\x1b[31mX");
    let mut view = ClientView::new();
    let s = t.snapshot(1, &mut view).unwrap();
    assert_eq!(s.frame.lines[0].cells[0].fg, 0xff0000);
    t.advance(b"\x1b]11;?\x07");
    let ev = t.drain_events();
    assert!(
        ev.iter()
            .any(|e| matches!(e, TermEvent::PtyWrite(b) if b.starts_with(b"\x1b]11;rgb:"))),
        "{ev:?}"
    );
}

#[test]
fn wide_chars_and_clusters() {
    let mut t = term(10, 2);
    t.advance("日e\u{301}".as_bytes());
    let mut view = ClientView::new();
    let s = t.snapshot(1, &mut view).unwrap();
    let row = &s.frame.lines[0];
    assert!(row.cells[0].flags & cf::WIDE != 0);
    assert!(row.cells[1].flags & cf::WIDE_SPACER != 0);
    assert_eq!(row.clusters, vec![(2, "e\u{301}".to_string())]);
}

#[test]
fn hyperlinks_get_stable_ids() {
    let mut t = term(20, 2);
    t.advance(b"\x1b]8;;https://a.example\x1b\\A\x1b]8;;\x1b\\ \x1b]8;;https://b.example\x1b\\B\x1b]8;;\x1b\\");
    let mut view = ClientView::new();
    let s = t.snapshot(1, &mut view).unwrap();
    assert_eq!(
        s.frame.links,
        vec!["https://a.example", "https://b.example"]
    );
    let cells = &s.frame.lines[0].cells;
    assert_eq!(cells[0].link, 1);
    assert_eq!(cells[1].link, 0);
    assert_eq!(cells[2].link, 2);
    t.advance(b"x");
    let s = t.snapshot(1, &mut view).unwrap();
    assert!(
        s.frame.links.is_empty(),
        "unchanged link table is not resent"
    );
}

#[test]
fn link_table_starts_over_when_full() {
    // Screens of distinct links, one after another: past MAX_LINKS the table holds only
    // what is on screen, and the client gets it again with the rows that use it.
    let (cols, rows) = (40u16, 25u16);
    let mut t = term(cols, rows);
    let screen = |t: &mut Terminal, tag: usize| {
        let mut out = String::from("\x1b[H\x1b[2J");
        for r in 0..rows {
            for c in 0..cols / 2 {
                out.push_str(&format!(
                    "\x1b]8;;https://{tag}/{r}/{c}\x1b\\x\x1b]8;;\x1b\\ "
                ));
            }
            if r + 1 < rows {
                out.push_str("\r\n");
            }
        }
        t.advance(out.as_bytes());
    };
    let per_screen = (cols / 2) as usize * rows as usize;
    let screens = MAX_LINKS / per_screen + 1;
    let mut view = ClientView::new();
    for tag in 0..screens {
        screen(&mut t, tag);
        let s = t.snapshot(1, &mut view).unwrap();
        assert_eq!(s.frame.links.len(), (tag + 1) * per_screen);
    }
    t.advance(b"\x1b[H");
    let s = t.snapshot(1, &mut view).unwrap();
    let last = screens - 1;
    assert_eq!(s.frame.links.len(), per_screen);
    assert!(
        s.frame
            .links
            .iter()
            .all(|l| l.starts_with(&format!("https://{last}/")))
    );
    assert_eq!(
        s.frame.lines.len(),
        rows as usize,
        "every row is sent with the new ids"
    );
    let first = s.frame.lines.iter().find(|l| l.row == 0).unwrap().cells[0].link;
    assert_eq!(
        s.frame.links[first as usize - 1],
        format!("https://{last}/0/0")
    );
}

#[test]
fn intercepted_osc_events() {
    let mut t = term(20, 2);
    t.advance(
        b"\x1b]7;file://host/tmp/x%20y\x07\x1b]133;A\x07$ \x1b]133;B\x07ls\r\n\x1b]133;C\x07",
    );
    t.advance(b"\x1b]9;done\x07\x1b]133;D;3\x07\x1b]0;my title\x07");
    let ev = t.drain_events();
    assert!(ev.contains(&TermEvent::Cwd("/tmp/x y".into())));
    assert!(ev.contains(&TermEvent::PromptStart));
    assert!(ev.contains(&TermEvent::CommandStart));
    assert!(ev.contains(&TermEvent::CommandFinished(Some(3))));
    assert!(ev.contains(&TermEvent::Notify {
        title: String::new(),
        body: "done".into()
    }));
    assert!(ev.contains(&TermEvent::Title(Some("my title".into()))));
    assert_eq!(t.title(), Some("my title"));
}

#[test]
fn prompt_jumping() {
    let mut t = term(20, 3);
    for i in 0..3 {
        t.advance(format!("\x1b]133;A\x07$ \x1b]133;B\x07cmd{i}\r\n").as_bytes());
        for j in 0..5 {
            t.advance(format!("out{i}.{j}\r\n").as_bytes());
        }
    }
    assert_eq!(t.prompt_lines().len(), 3);
    t.scroll(ScrollCmd::PrevPrompt);
    let mut view = ClientView::new();
    let s = t.snapshot(1, &mut view).unwrap();
    assert!(
        row_text(&s.frame, 0).starts_with("$ cmd2"),
        "{:?}",
        row_text(&s.frame, 0)
    );
    t.scroll(ScrollCmd::PrevPrompt);
    let s = t.snapshot(1, &mut view).unwrap();
    assert!(row_text(&s.frame, 0).starts_with("$ cmd1"));
    t.scroll(ScrollCmd::NextPrompt);
    let s = t.snapshot(1, &mut view).unwrap();
    assert!(row_text(&s.frame, 0).starts_with("$ cmd2"));
}

#[test]
fn last_command_output() {
    let mut t = term(20, 4);
    assert_eq!(t.last_command(50), None);
    for i in 0..2 {
        t.advance(format!("\x1b]133;A\x07$ \x1b]133;B\x07cmd{i}\r\n").as_bytes());
        for j in 0..5 {
            t.advance(format!("out{i}.{j}\r\n").as_bytes());
        }
    }
    t.advance(b"\x1b]133;A\x07$ \x1b]133;B\x07");
    assert_eq!(
        t.last_command(50).as_deref(),
        Some("$ cmd1\nout1.0\nout1.1\nout1.2\nout1.3\nout1.4")
    );
    assert_eq!(t.last_command(2).as_deref(), Some("out1.3\nout1.4"));
}

/// Concealed text (SGR 8, e.g. a password a program echoes hidden) is not shown, so it is not
/// copied either: its cells copy as blanks, wherever the selection reaches.
#[test]
fn concealed_text_is_not_copied() {
    let mut t = term(30, 3);
    t.advance(b"pw: \x1b[8mhunter2\x1b[28m ok\r\n\x1b[38;5;8mgray\x1b[0m \x1b[8msecret\x1b[m");
    t.selection(SelectionOp::Start {
        col: 0,
        row: 0,
        right_half: false,
        kind: SelectionKind::Line,
    });
    assert_eq!(t.selection_text(), "pw:         ok");
    // Color 8 is not concealment, and a concealed line end is trimmed like blanks.
    t.selection(SelectionOp::Start {
        col: 0,
        row: 1,
        right_half: false,
        kind: SelectionKind::Line,
    });
    assert_eq!(t.selection_text(), "gray");
    // Text with nothing concealed copies exactly as before.
    t.advance(b"\r\nplain  text");
    t.selection(SelectionOp::Start {
        col: 0,
        row: 2,
        right_half: false,
        kind: SelectionKind::Line,
    });
    assert_eq!(t.selection_text().trim_end(), "plain  text");
}

/// Concealed text copies as one blank per cell: wide characters and clusters included.
#[test]
fn concealed_text_copies_cell_wide_blanks() {
    let mut t = term(40, 3);
    t.advance("id: \x1b[8m秘密\x1b[28m | ok\r\n".as_bytes());
    t.advance("e: \x1b[8m👍🏽\x1b[m|\r\nm: \x1b[8me\u{301}x\x1b[m|".as_bytes());
    let line = |t: &mut Terminal, row| {
        t.selection(SelectionOp::Start {
            col: 0,
            row,
            right_half: false,
            kind: SelectionKind::Line,
        });
        t.selection_text()
    };
    assert_eq!(line(&mut t, 0), "id:      | ok");
    // Without grapheme clustering (the default) the emoji and its modifier take two cells
    // each.
    assert_eq!(line(&mut t, 1), "e:     |");
    assert_eq!(line(&mut t, 2), "m:   |");
    // Several lines copy with LF line ends, concealed text or not.
    t.selection(SelectionOp::SelectAll);
    assert_eq!(t.selection_text(), "id:      | ok\ne:     |\nm:   |");
    // With it, they are one cluster two cells wide.
    t.advance("\x1b[?2027h\r\n\x1b[8m👍🏽\x1b[m|".as_bytes());
    t.selection(SelectionOp::Start {
        col: 0,
        row: 2,
        right_half: false,
        kind: SelectionKind::Line,
    });
    assert_eq!(t.selection_text(), "  |");
    // Cells skipped by a tab copy as blanks there too.
    t.advance("\r\nt:\t\x1b[8mx\x1b[m|".as_bytes());
    t.selection(SelectionOp::Start {
        col: 0,
        row: 2,
        right_half: false,
        kind: SelectionKind::Line,
    });
    assert_eq!(t.selection_text(), format!("t:{}|", " ".repeat(7)));
}

/// Plain exports (the last command's output, the screen text agents read) blank concealed
/// text too.
#[test]
fn concealed_text_is_not_exported() {
    let mut t = term(30, 3);
    t.advance("pw: \x1b[8mhunter2 秘\x1b[28m ok\r\nx \x1b[8mtail\x1b[m".as_bytes());
    let screen = t.screen_text();
    assert!(!screen.contains("hunter2"), "{screen:?}");
    assert!(screen.starts_with("pw:            ok\nx\n"), "{screen:?}");
}

#[test]
fn has_concealed_cells_detects_visible_sgr8_only() {
    let mut t = term(30, 3);
    assert!(!t.has_concealed_cells());
    t.advance(b"\x1b[38;5;8mcolor8\x1b[m");
    assert!(!t.has_concealed_cells());
    t.advance(b"\x1b[8msecret\x1b[28m");
    assert!(t.has_concealed_cells());
    // Scroll concealed line off the visible screen into scrollback.
    t.advance(b"\r\n1\r\n2\r\n3\r\n");
    assert!(!t.has_concealed_cells());
}

/// Concealed text blanks as wide as its cells were laid out, whatever grapheme clustering
/// is when copying.
#[test]
fn concealed_blanks_keep_the_cells_laid_out() {
    let mut t = term(20, 2);
    t.advance("\x1b[8m👍🏽\x1b[m|".as_bytes());
    t.advance(b"\x1b[?2027h");
    t.selection(SelectionOp::SelectAll);
    assert_eq!(t.selection_text(), "    |");
    // The styled fallback too.
    crate::vt::FALLBACK.with(|f| f.set(true));
    let text = t.selection_text();
    crate::vt::FALLBACK.with(|f| f.set(false));
    assert_eq!(text, "    |");
}

/// A concealed wide character reflowed onto the next row, selected up to the spacer it left
/// at the row's end, is not copied.
#[test]
fn concealed_wide_character_past_the_selection_end() {
    let mut t = term(6, 3);
    t.advance("abcd\x1b[8m秘\x1b[m".as_bytes());
    t.resize(PaneSize {
        cols: 5,
        rows: 3,
        cell_width: 10,
        cell_height: 20,
    });
    // Row 0: "abcd" and the spacer; row 1: the concealed character.
    t.selection(SelectionOp::Start {
        col: 0,
        row: 0,
        right_half: false,
        kind: SelectionKind::Simple,
    });
    t.selection(SelectionOp::Update {
        col: 4,
        row: 0,
        right_half: true,
    });
    // The formatter copies the character past the spacer (the plain copy has it).
    assert!(t.vt.selection_copies().0.contains('秘'));
    let text = t.selection_text();
    assert!(!text.contains('秘'), "{text:?}");
    assert_eq!(text.trim_end(), "abcd");
}

/// A block beside concealed text copies as the plain text.
#[test]
fn block_beside_concealed_text_is_plain() {
    let mut t = term(20, 3);
    t.advance(b"left  \x1b[8msecret\x1b[m\r\nmore  \x1b[8mhidden\x1b[m");
    t.selection(SelectionOp::Start {
        col: 0,
        row: 0,
        right_half: false,
        kind: SelectionKind::Block,
    });
    t.selection(SelectionOp::Update {
        col: 3,
        row: 1,
        right_half: true,
    });
    assert_eq!(t.selection_text(), "left\nmore");
    assert_eq!(t.selection_text(), t.vt.selection_copies().0);
}

/// Rows erased with a background color after concealed text copy as nothing, like plain.
#[test]
fn concealed_copy_drops_trailing_background_rows() {
    let mut t = term(10, 5);
    t.advance(b"pw: \x1b[8mx\x1b[m ok\r\n\x1b[44m\x1b[K\r\n\x1b[K\x1b[m");
    t.selection(SelectionOp::SelectAll);
    let (plain, _) = t.vt.selection_copies();
    assert_eq!(t.selection_text(), plain.replace('x', " "));
    assert!(!t.selection_text().ends_with('\n'));
    // The styled fallback drops them all too.
    crate::vt::FALLBACK.with(|f| f.set(true));
    let text = t.selection_text();
    crate::vt::FALLBACK.with(|f| f.set(false));
    assert_eq!(text, "pw:   ok");
}

/// A concealed copy over scrollback spanning many pages finds every row's cells.
#[test]
fn concealed_copy_across_pages() {
    let mut t = term(20, 5);
    for i in 0..3000 {
        t.advance(format!("{i} \x1b[8ms{i}\x1b[m!\r\n").as_bytes());
    }
    let node = |y| t.vt.screen_ref(0, y).unwrap().node;
    assert_ne!(node(0), node(2999), "the rows should span pages");
    t.selection(SelectionOp::SelectAll);
    let text = t.selection_text();
    assert!(!text.contains('s'), "concealed text copied");
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 3000);
    for (i, line) in lines.iter().enumerate() {
        let n = i.to_string();
        assert_eq!(*line, format!("{n} {}!", " ".repeat(n.len() + 1)));
    }
}

/// A concealed space with a combining mark is a blank cell, as the formatter copies it: the
/// plain text and the cells still line up.
#[test]
fn concealed_cluster_starting_with_a_blank() {
    let mut t = term(20, 2);
    t.advance("a\x1b[8m \u{301}x\x1b[mb".as_bytes());
    t.selection(SelectionOp::SelectAll);
    assert!(
        t.vt.selection_copies().1.is_some(),
        "plain and cells line up"
    );
    assert_eq!(t.selection_text(), "a  b"); // The styled fallback too: the VT formatter writes the mark with the space.
    crate::vt::FALLBACK.with(|f| f.set(true));
    let text = t.selection_text();
    crate::vt::FALLBACK.with(|f| f.set(false));
    assert_eq!(text, "a  b");
}

/// Concealed spaces other than the ASCII one are text: blanked by their cells.
#[test]
fn concealed_unicode_spaces_are_blanked() {
    let mut t = term(20, 2);
    t.advance("a\x1b[8m\u{3000}\x1b[mb c\x1b[8m\u{a0}x\x1b[md".as_bytes());
    t.selection(SelectionOp::SelectAll);
    assert_eq!(t.selection_text(), "a  b c  d");
    // Only a concealed U+3000: still blanked.
    let mut t = term(20, 2);
    t.advance("a\x1b[8m\u{3000}\x1b[mb".as_bytes());
    t.selection(SelectionOp::SelectAll);
    assert_eq!(t.selection_text(), "a  b");
}

/// Should the styled pass fail, nothing says the plain text is safe: nothing is copied.
#[test]
fn copy_fails_closed_without_the_styled_pass() {
    use crate::vt::FAIL_FORMAT;
    let mut t = term(20, 2);
    t.advance(b"pw: \x1b[8mhunter2\x1b[m");
    t.selection(SelectionOp::SelectAll);
    FAIL_FORMAT.with(|f| f.set(Some(ghostty_vt_rs_sys::FormatterFormat::VT)));
    let text = t.selection_text();
    FAIL_FORMAT.with(|f| f.set(None));
    assert_eq!(text, "");
    assert_eq!(t.selection_text(), "pw:");
}

#[test]
fn styled_text_parses_escapes() {
    use crate::vt::styled_text;
    let s = |v: &str| styled_text(v, true, &[]);
    assert_eq!(s("a \x1b[1mb\x1b[0m"), "a b");
    assert_eq!(s("\x1b[38;5;8mx\x1b[48;2;8;8;8my"), "xy");
    assert_eq!(s("\x1b[38:2::8:8:8mx"), "x");
    assert_eq!(
        s("a\x1b[0m\x1b[8mbc\x1b[0md\r\n\x1b[8mzz\x1b[28m"),
        "a  d\n"
    );
    assert_eq!(s("\x1b]8;;https://e.x\x1b\\\x1b[8mpw\x1b[0m!"), "  !");
    // Other escapes are dropped whole: charsets, strings, private CSI.
    assert_eq!(s("\x1b(0q\x1b(B\x1b)A-"), "q-");
    assert_eq!(
        s("\x1bP1$r0m\x1b\\a\x1b_Gx=1\x1b\\b\x1b^pm\x1b\\c\x1bXs\x1b\\d"),
        "abcd"
    );
    assert_eq!(s("\x1b[>4;8mx\x1b[?8m y"), "x y");
    // Skipped cells are blanks, trimmed at a line end.
    assert_eq!(s("a\x1b[3Cb\x1b[Cc\x1b[4C\r\nd"), "a   b c\nd");
    // A cluster split by a color change still counts once.
    assert_eq!(s("\x1b[8m👍\x1b[31m🏽\x1b[28m|"), "  |");
    // Without grapheme clustering every codepoint counts on its own.
    assert_eq!(styled_text("\x1b[8m👍🏽\x1b[28m|", false, &[]), "    |");
    // The grid's widths win over clustering's.
    let grid = [(vec!['👍'], 2), (vec!['🏽'], 2)];
    assert_eq!(styled_text("\x1b[8m👍🏽\x1b[28m|", true, &grid), "    |");
    // A concealed ASCII blank is one cell of its own: the grid's cells still line up after it.
    let grid = [(vec!['a'], 1), (vec!['👍'], 2), (vec!['🏽'], 2)];
    assert_eq!(styled_text("\x1b[8ma 👍🏽\x1b[28m|", true, &grid), "      |");
    // Marks on a concealed blank are part of its one cell: the grid's cells still line up.
    let grid = [(vec!['👍'], 2), (vec!['🏽'], 2)];
    assert_eq!(
        styled_text("\x1b[8m \u{301}👍🏽\x1b[28m|", true, &grid),
        "     |"
    );
    // Every trailing row without written cells is dropped, its blanks too.
    assert_eq!(s("a\r\n\x1b[44m\x1b[K\r\n\x1b[K\r\n\x1b[5C\x1b[m"), "a");
    // Skipped cells before a written one stay; a row of written blanks keeps its line.
    assert_eq!(s("a\r\n\x1b[2Cb"), "a\n  b");
    assert_eq!(s("a\r\n  \r\n\x1b[K"), "a\n");
}

#[test]
fn selection_and_copy() {
    let mut t = term(20, 3);
    t.advance(b"foo bar baz\r\nline two");
    t.selection(SelectionOp::Start {
        col: 4,
        row: 0,
        right_half: false,
        kind: SelectionKind::Word,
    });
    assert_eq!(t.selection_text(), "bar");
    t.selection(SelectionOp::Start {
        col: 0,
        row: 1,
        right_half: false,
        kind: SelectionKind::Line,
    });
    assert_eq!(t.selection_text().trim_end(), "line two");
    let mut view = ClientView::new();
    let s = t.snapshot(1, &mut view).unwrap();
    assert!(s.frame.lines[1].cells[0].flags & cf::SELECTED != 0);
    t.selection(SelectionOp::Clear);
    assert_eq!(t.selection_text(), "");
}

#[test]
fn mouse_selection_vs_reporting() {
    let mut t = term(20, 3);
    t.advance(b"hello world");
    let ev = |kind, col, clicks, mods| MouseEvent {
        kind,
        button: MouseButton::Left,
        col,
        row: 0,
        right_half: false,
        mods,
        clicks,
        x: 0,
        y: 0,
    };
    assert_eq!(
        t.mouse(&ev(MouseKind::Press, 0, 1, 0)).0,
        MouseOutcome::SelectionChanged
    );
    let mut drag = ev(MouseKind::Move, 4, 1, 0);
    drag.right_half = true;
    t.mouse(&drag);
    assert_eq!(
        t.mouse(&ev(MouseKind::Release, 4, 1, 0)).0,
        MouseOutcome::SelectionDone
    );
    assert_eq!(t.selection_text(), "hello");

    // App grabs the mouse (SGR): clicks are reported unless Shift is held.
    t.advance(b"\x1b[?1000h\x1b[?1006h");
    let (o, bytes) = t.mouse(&ev(MouseKind::Press, 2, 1, 0));
    assert_eq!(o, MouseOutcome::Reported);
    assert_eq!(bytes, b"\x1b[<0;3;1M");
    assert_eq!(
        t.mouse(&ev(MouseKind::Press, 2, 1, mods::SHIFT)).0,
        MouseOutcome::SelectionChanged
    );
}

fn selected_all(text: &[u8]) -> Terminal {
    let mut t = term(20, 3);
    t.advance(text);
    t.selection(SelectionOp::SelectAll);
    assert!(t.has_selection());
    t
}

fn char_key(c: char, mods: u8, action: KeyAction) -> KeyEvent {
    KeyEvent {
        key: Key::Char(c),
        mods,
        action,
        text: c.to_string(),
        shifted: None,
        base_layout: None,
    }
}

#[test]
fn typing_clears_the_selection() {
    let mut t = selected_all(b"hello world");
    let generation = t.generation();
    assert_eq!(t.key(&char_key('a', 0, KeyAction::Press)), b"a");
    assert!(!t.has_selection());
    assert!(t.generation() > generation);
    assert_eq!(t.selection_text(), "");

    let mut t = selected_all(b"hello world");
    assert_eq!(t.key(&press(NamedKey::Escape)), b"\x1b");
    assert!(!t.has_selection());
}

#[test]
fn modifiers_and_releases_keep_the_selection() {
    let mut t = selected_all(b"hello world");
    t.advance(b"\x1b[>11u");
    for key in [
        NamedKey::LeftShift,
        NamedKey::RightControl,
        NamedKey::LeftAlt,
        NamedKey::LeftSuper,
        NamedKey::CapsLock,
    ] {
        assert!(!t.key(&press(key)).is_empty());
        assert!(t.has_selection(), "{key:?} cleared the selection");
    }
    let release = t.key(&char_key('a', 0, KeyAction::Release));
    assert!(!release.is_empty());
    assert!(t.has_selection());
}

#[test]
fn paste_clears_the_selection() {
    let mut t = selected_all(b"hello world");
    assert_eq!(t.paste("x"), b"x");
    assert!(!t.has_selection());
}

#[test]
fn mouse_reporting_click_clears_the_selection() {
    let click = |mods| MouseEvent {
        kind: MouseKind::Press,
        button: MouseButton::Left,
        col: 2,
        row: 0,
        right_half: false,
        mods,
        clicks: 1,
        x: 0,
        y: 0,
    };
    let mut t = selected_all(b"\x1b[?1000h\x1b[?1006hhello world");
    assert_eq!(
        t.mouse(&click(mods::SHIFT)).0,
        MouseOutcome::SelectionChanged
    );
    assert!(t.has_selection());

    let mut t = selected_all(b"\x1b[?1000h\x1b[?1006hhello world");
    let generation = t.generation();
    let (outcome, bytes) = t.mouse(&click(0));
    assert_eq!(outcome, MouseOutcome::Reported);
    assert_eq!(bytes, b"\x1b[<0;3;1M");
    assert!(!t.has_selection());
    assert!(t.generation() > generation);
}

#[test]
fn keys_scroll_to_bottom_and_paste() {
    let mut t = term(10, 3);
    for i in 0..20 {
        t.advance(format!("{i}\r\n").as_bytes());
    }
    t.scroll(ScrollCmd::PageUp);
    assert!(t.display_offset() > 0);
    let bytes = t.key(&KeyEvent {
        key: Key::Char('a'),
        mods: 0,
        action: KeyAction::Press,
        text: "a".into(),
        shifted: None,
        base_layout: None,
    });
    assert_eq!(bytes, b"a");
    assert_eq!(t.display_offset(), 0);
    assert_eq!(t.paste("a\nb"), b"a\rb");
    t.advance(b"\x1b[?2004h");
    // The ESC of an embedded end marker becomes a space (libghostty-vt's paste encoding).
    assert_eq!(t.paste("x\x1b[201~y"), b"\x1b[200~x [201~y\x1b[201~");
    let enter = t.key(&KeyEvent {
        key: Key::Named(NamedKey::Enter),
        mods: 0,
        action: KeyAction::Press,
        text: "\r".into(),
        shifted: None,
        base_layout: None,
    });
    assert_eq!(enter, b"\r");
}

#[test]
fn search_finds_and_highlights() {
    let mut t = term(20, 3);
    for i in 0..10 {
        t.advance(format!("line {i}\r\n").as_bytes());
    }
    t.advance(b"call needle(x)");
    assert!(t.search(Some("line 2"), SearchDirection::Backward));
    let mut view = ClientView::new();
    let s = t.snapshot(1, &mut view).unwrap();
    let hit = s
        .frame
        .lines
        .iter()
        .any(|l| l.cells.iter().any(|c| c.flags & cf::SEARCH_FOCUS != 0));
    assert!(hit);
    assert!(!t.search(Some("zzz"), SearchDirection::Backward));
    assert!(!t.search(None, SearchDirection::Backward));
    // Invalid regexes are searched literally.
    assert!(t.search(Some("needle("), SearchDirection::Backward));
}

#[test]
fn capture_includes_scrollback() {
    let mut t = term(12, 4);
    t.advance(b"\x1b[32mgreen\x1b[0m plain\r\n");
    for i in 0..6 {
        t.advance(format!("row {i}\r\n").as_bytes());
    }
    t.advance(b"a very long line that wraps");
    let plain = t.capture(&CaptureOpts {
        lines: None,
        scrollback: true,
        ansi: false,
    });
    assert!(plain.starts_with("green plain\n"), "{plain:?}");
    assert!(plain.contains("row 5"));

    let screen = t.capture(&CaptureOpts::default());
    assert!(!screen.contains("green"));
}

#[test]
fn resize_forces_full_frame() {
    let mut t = term(10, 3);
    let mut view = ClientView::new();
    t.snapshot(1, &mut view).unwrap();
    t.resize(PaneSize {
        cols: 20,
        rows: 5,
        cell_width: 10,
        cell_height: 20,
    });
    let deadline = t.sync_deadline().expect("resize redraw deadline");
    std::thread::sleep(deadline.saturating_duration_since(Instant::now()));
    let s = t.snapshot(1, &mut view).unwrap();
    assert!(s.frame.full);
    assert_eq!((s.frame.cols, s.frame.rows), (20, 5));
}

#[test]
fn resize_waits_for_redraw_on_both_screens() {
    for alternate in [false, true] {
        let mut t = term(40, 5);
        if alternate {
            t.advance(b"\x1b[?1049h");
        }
        t.advance(b"old 40-column layout");
        let mut view = ClientView::new();
        t.snapshot(1, &mut view).unwrap();
        let mut size = t.size();
        size.cols = 30;
        t.resize(size);
        assert!(t.snapshot(1, &mut view).is_none(), "old layout at new size");

        // SIGWINCH redraw, split across reads: neither the erase nor the partial line
        // should become a frame, including when the UI polls without a frame callback.
        t.advance(b"\x1b[H\x1b[2Jnew 30-");
        assert!(t.snapshot(1, &mut view).is_none(), "partial redraw");
        t.advance(b"column layout");
        assert!(t.snapshot(1, &mut view).is_none(), "still settling");
        let deadline = t.sync_deadline().unwrap();
        std::thread::sleep(deadline.saturating_duration_since(Instant::now()));
        let frame = t.snapshot(1, &mut view).unwrap().frame;
        assert_eq!(frame.cols, 30);
        assert_eq!(row_text(&frame, 0), "new 30-column layout");
        assert!(!t.in_sync());
    }
}

#[test]
fn resize_of_a_silent_program_expires_and_same_size_does_not_restart_it() {
    let mut t = term(40, 5);
    t.advance(b"unchanged output");
    let mut view = ClientView::new();
    t.snapshot(1, &mut view).unwrap();
    let mut size = t.size();
    size.cols = 50;
    t.resize(size);
    let deadline = t.sync_deadline().unwrap();
    assert!(deadline <= Instant::now() + RESIZE_HOLD);
    t.resize(size);
    assert_eq!(t.sync_deadline(), Some(deadline));
    assert!(t.snapshot(1, &mut view).is_none());
    std::thread::sleep(deadline.saturating_duration_since(Instant::now()));
    let frame = t.snapshot(1, &mut view).unwrap().frame;
    assert_eq!(frame.cols, 50);
    assert_eq!(row_text(&frame, 0), "unchanged output");
}

#[test]
fn polling_during_synchronized_redraw_never_exposes_a_partial_frame() {
    let mut t = term(40, 5);
    let mut view = ClientView::new();
    t.advance(b"old frame");
    t.snapshot(1, &mut view).unwrap();
    t.advance(b"\x1b[?2026h\x1b[H\x1b[2Jpartial");
    assert!(t.snapshot(1, &mut view).is_none());
    t.advance(b" frame\x1b[?2026l");
    assert_eq!(
        row_text(&t.snapshot(1, &mut view).unwrap().frame, 0),
        "partial frame"
    );
}

#[test]
fn synchronized_redraw_can_outlast_resize_settling() {
    let mut t = term(40, 5);
    let mut view = ClientView::new();
    t.snapshot(1, &mut view).unwrap();
    let mut size = t.size();
    size.cols = 30;
    t.resize(size);
    t.advance(b"\x1b[?2026h\x1b[H\x1b[2Jpartial");
    let settle = t.sync_deadline().unwrap();
    std::thread::sleep(settle.saturating_duration_since(Instant::now()));
    assert!(
        t.snapshot(1, &mut view).is_none(),
        "sync update is still open"
    );
    let sync = t
        .sync_deadline()
        .expect("sync timeout must remain scheduled");
    assert!(sync > settle);
    std::thread::sleep(sync.saturating_duration_since(Instant::now()));
    let frame = t
        .snapshot(1, &mut view)
        .expect("bounded wait if program stops responding")
        .frame;
    assert_eq!(frame.cols, 30);
    assert_eq!(row_text(&frame, 0), "partial");
    assert!(!t.in_sync());
}

#[test]
fn clipboard_osc52() {
    let mut t = term(10, 3);
    t.advance(b"\x1b]52;c;aGVsbG8=\x07");
    assert!(
        t.drain_events()
            .contains(&TermEvent::ClipboardStore("hello".into()))
    );
    // Copying can be turned off.
    t.set_config(EngineConfig {
        osc52: Osc52Mode::Disabled,
        ..EngineConfig::default()
    });
    t.drain_events();
    t.advance(b"\x1b]52;c;aGVsbG8=\x07");
    assert!(t.drain_events().is_empty());
    // A read is Thurm's (answered when the app has the clipboard), not answered empty.
    t.set_config(EngineConfig {
        osc52: Osc52Mode::CopyPaste,
        ..EngineConfig::default()
    });
    t.drain_events();
    t.advance(b"\x1b]52;c;?\x07");
    assert_eq!(t.drain_events(), vec![TermEvent::ClipboardLoad]);
}

#[test]
fn kitty_keyboard_mode_is_tracked() {
    let mut t = term(10, 3);
    t.advance(b"\x1b[>1u");
    assert!(t.mode().contains(TermMode::DISAMBIGUATE_ESC_CODES));
    let esc = t.key(&KeyEvent {
        key: Key::Named(NamedKey::Escape),
        mods: 0,
        action: KeyAction::Press,
        text: String::new(),
        shifted: None,
        base_layout: None,
    });
    assert_eq!(esc, b"\x1b[27u");
    // Query reports the flags.
    t.advance(b"\x1b[?u");
    assert!(
        t.drain_events()
            .iter()
            .any(|e| matches!(e, TermEvent::PtyWrite(b) if b == b"\x1b[?1u"))
    );
}

fn press(key: NamedKey) -> KeyEvent {
    KeyEvent {
        key: Key::Named(key),
        mods: 0,
        action: KeyAction::Press,
        text: String::new(),
        shifted: None,
        base_layout: None,
    }
}

#[test]
fn kitty_keyboard_off_keeps_keys_legacy() {
    let mut t = term(10, 3);
    t.set_config(EngineConfig {
        kitty_keyboard: false,
        ..EngineConfig::default()
    });
    t.advance(b"\x1b[>1u");
    assert!(!t.mode().contains(TermMode::DISAMBIGUATE_ESC_CODES));
    assert_eq!(t.key(&press(NamedKey::Escape)), b"\x1b");
    assert!(t.key(&press(NamedKey::F(30))).is_empty());
}

#[test]
fn f26_to_f35_use_kitty_codes() {
    let mut t = term(10, 3);
    // No legacy sequence exists for them.
    assert!(t.key(&press(NamedKey::F(26))).is_empty());
    t.advance(b"\x1b[>1u");
    assert_eq!(t.key(&press(NamedKey::F(26))), b"\x1b[57389u");
    assert_eq!(t.key(&press(NamedKey::F(35))), b"\x1b[57398u");
    let mut ev = press(NamedKey::F(30));
    ev.mods = mods::CTRL | mods::SHIFT;
    assert_eq!(t.key(&ev), b"\x1b[57393;6u");
    // Releases only when event types are reported.
    ev.action = KeyAction::Release;
    assert!(t.key(&ev).is_empty());
    t.advance(b"\x1b[=3u");
    assert_eq!(t.key(&ev), b"\x1b[57393;6:3u");
    // Event types alone (no disambiguation) still use the kitty codes.
    t.advance(b"\x1b[=2u");
    assert_eq!(t.key(&press(NamedKey::F(26))), b"\x1b[57389u");
    assert_eq!(t.key(&ev), b"\x1b[57393;6:3u");
}

// ---- kitty graphics ------------------------------------------------------------------------

fn rgba_payload(w: u32, h: u32) -> String {
    use base64::Engine;
    let data = vec![255u8; (w * h * 4) as usize];
    base64::engine::general_purpose::STANDARD.encode(data)
}

#[test]
fn kitty_image_place_scroll_and_delete() {
    let mut t = term(20, 5);
    let mut view = ClientView::new();
    // 20x40 px image = 2x2 cells with 10x20 cells.
    let cmd = format!(
        "\x1b_Ga=T,f=32,s=20,v=40,i=7;{}\x1b\\",
        rgba_payload(20, 40)
    );
    t.advance(b"ab");
    t.advance(cmd.as_bytes());
    let ev = t.drain_events();
    assert!(
        ev.iter()
            .any(|e| matches!(e, TermEvent::PtyWrite(b) if b.windows(2).any(|w| w == b"OK"))),
        "{ev:?}"
    );
    let s = t.snapshot(1, &mut view).unwrap();
    assert_eq!(s.frame.images.len(), 1);
    let p = &s.frame.images[0];
    assert_eq!((p.image, p.row, p.col, p.cols, p.rows), (7, 0, 2, 2, 2));
    assert_eq!(s.new_images.len(), 1);
    assert_eq!(s.new_images[0].width, 20);
    // Cursor moved below/after the image.
    assert_eq!((s.frame.cursor.row, s.frame.cursor.col), (1, 4));

    // Scroll the image up by 1 line: it follows the text.
    t.advance(b"\r\n\r\n\r\n\r\n");
    let s = t.snapshot(1, &mut view).unwrap();
    assert_eq!(s.frame.images[0].row, -1);
    assert!(
        s.new_images.is_empty(),
        "image data is sent once per client"
    );

    // Delete by id.
    t.advance(b"\x1b_Ga=d,d=i,i=7\x1b\\");
    let s = t.snapshot(1, &mut view).unwrap();
    assert!(s.frame.images.is_empty());
}

#[test]
fn kitty_image_erased_with_screen() {
    let mut t = term(20, 5);
    let cmd = format!(
        "\x1b_Ga=T,f=32,s=10,v=20,i=3,q=2;{}\x1b\\",
        rgba_payload(10, 20)
    );
    t.advance(cmd.as_bytes());
    t.advance(b"\x1b[2J");
    let mut view = ClientView::new();
    let s = t.snapshot(1, &mut view).unwrap();
    assert!(s.frame.images.is_empty());
}

#[test]
fn kitty_anchor_links_are_hidden() {
    let mut t = term(20, 5);
    let cmd = format!(
        "\x1b_Ga=T,f=32,s=10,v=20,i=3,q=2;{}\x1b\\",
        rgba_payload(10, 20)
    );
    t.advance(cmd.as_bytes());
    let mut view = ClientView::new();
    let s = t.snapshot(1, &mut view).unwrap();
    assert!(s.frame.links.is_empty());
    assert!(
        s.frame
            .lines
            .iter()
            .all(|l| l.cells.iter().all(|c| c.link == 0))
    );
}

/// Client-side model of a pane: applies frames the way `thurm-ffi` does.
fn apply_rows(model: &mut Vec<String>, f: &Frame) {
    let rows = f.rows as usize;
    if f.full || model.len() != rows {
        *model = vec![String::new(); rows];
    }
    if f.shift != 0 && !f.full {
        let old = std::mem::take(model);
        *model = (0..rows as i64)
            .map(|r| {
                usize::try_from(r - f.shift as i64)
                    .ok()
                    .and_then(|s| old.get(s).cloned())
                    .unwrap_or_default()
            })
            .collect();
    }
    for l in &f.lines {
        model[l.row as usize] = row_text(f, l.row);
    }
}

#[test]
fn scrolling_shifts_rows_instead_of_resending() {
    let mut t = term(20, 5);
    for i in 0..30 {
        t.advance(format!("line {i}\r\n").as_bytes());
    }
    let mut view = ClientView::new();
    let mut model = Vec::new();
    apply_rows(&mut model, &t.snapshot(1, &mut view).unwrap().frame);

    t.scroll(ScrollCmd::Lines(2));
    let f = t.snapshot(1, &mut view).unwrap().frame;
    assert_eq!(f.shift, 2);
    assert_eq!(f.lines.len(), 2, "only the two exposed rows are sent");
    assert!(f.has_peek);
    let peek = f.peek.as_ref().expect("peek row");
    let peek_text: String = peek.cells.iter().map(|c| c.ch).collect();
    assert_eq!(peek_text.trim_end(), "line 23");
    apply_rows(&mut model, &f);

    // Mixed moves (and a jump larger than the screen) must match a fresh full frame.
    for cmd in [
        ScrollCmd::Lines(-1),
        ScrollCmd::Offset(20),
        ScrollCmd::Lines(3),
        ScrollCmd::Offset(4),
        ScrollCmd::Bottom,
    ] {
        t.scroll(cmd);
        if let Some(s) = t.snapshot(1, &mut view) {
            apply_rows(&mut model, &s.frame);
        }
        let mut fresh_model = Vec::new();
        apply_rows(
            &mut fresh_model,
            &t.snapshot(1, &mut ClientView::new()).unwrap().frame,
        );
        assert_eq!(model, fresh_model, "after {cmd:?}");
    }

    t.scroll(ScrollCmd::Offset(u32::MAX));
    let f = t.snapshot(1, &mut view).unwrap().frame;
    assert_eq!(f.display_offset, f.history_size);
    assert!(!f.has_peek, "nothing above the top of history");
}

fn responses(t: &mut Terminal) -> String {
    t.drain_events()
        .into_iter()
        .filter_map(|e| match e {
            TermEvent::PtyWrite(b) => Some(String::from_utf8_lossy(&b).into_owned()),
            _ => None,
        })
        .collect()
}

#[test]
fn kitty_unicode_placeholders() {
    let mut t = term(20, 5);
    let mut view = ClientView::new();
    // 40x40 px image in a virtual 4x2-cell placement (cells are 10x20): fitted to 40x40,
    // centered horizontally in the 40x40 box.
    let cmd = format!(
        "\x1b_Ga=T,U=1,f=32,s=40,v=40,i=42,c=4,r=2,q=2;{}\x1b\\",
        rgba_payload(40, 40)
    );
    t.advance(cmd.as_bytes());
    assert_eq!(responses(&mut t), "", "q=2 is silent");
    let s = t.snapshot(1, &mut view).unwrap();
    assert!(
        s.frame.images.is_empty(),
        "a virtual placement shows nothing by itself"
    );
    assert_eq!(
        (s.frame.cursor.row, s.frame.cursor.col),
        (0, 0),
        "and doesn't move the cursor"
    );

    // Two rows of placeholders: image 42 in the fg color, row diacritics, columns inherited.
    t.advance(
        "\x1b[38;5;42m\u{10EEEE}\u{0305}\u{10EEEE}\u{10EEEE}\u{10EEEE}\x1b[39m\r\n".as_bytes(),
    );
    t.advance("\x1b[38;5;42m\u{10EEEE}\u{030D}\u{10EEEE}\u{10EEEE}\u{10EEEE}\x1b[39m".as_bytes());
    let s = t.snapshot(1, &mut view).unwrap();
    assert_eq!(s.frame.images.len(), 2, "one slice per row");
    let top = &s.frame.images[0];
    assert_eq!((top.image, top.row, top.col), (42, 0, 0));
    assert_eq!((top.dst_w, top.dst_h), (40, 20));
    assert_eq!((top.src_y, top.src_h), (0, 20));
    let bottom = &s.frame.images[1];
    assert_eq!((bottom.row, bottom.src_y, bottom.src_h), (1, 20, 20));
    assert_eq!(s.new_images.len(), 1);
    // The placeholder characters themselves are not drawn.
    assert!(
        s.frame
            .lines
            .iter()
            .all(|l| l.cells.iter().all(|c| c.ch != '\u{10EEEE}'))
    );

    // "a" (delete all) must not remove virtual placements; "d=i" does.
    t.advance(b"\x1b_Ga=d,d=a\x1b\\");
    assert_eq!(
        t.snapshot(1, &mut ClientView::new())
            .unwrap()
            .frame
            .images
            .len(),
        2
    );
    t.advance(b"\x1b_Ga=d,d=i,i=42\x1b\\");
    assert!(
        t.snapshot(1, &mut ClientView::new())
            .unwrap()
            .frame
            .images
            .is_empty()
    );
}

#[test]
fn kitty_shared_memory_transmission() {
    use base64::Engine;
    let name = format!("/thurm-test-{}", std::process::id());
    let cname = std::ffi::CString::new(name.clone()).unwrap();
    let data = [200u8; 2 * 2 * 4];
    unsafe {
        let fd = libc::shm_open(cname.as_ptr(), libc::O_CREAT | libc::O_RDWR, 0o600);
        assert!(fd >= 0);
        assert_eq!(libc::ftruncate(fd, data.len() as libc::off_t), 0);
        let map = libc::mmap(
            std::ptr::null_mut(),
            data.len(),
            libc::PROT_WRITE,
            libc::MAP_SHARED,
            fd,
            0,
        );
        std::ptr::copy_nonoverlapping(data.as_ptr(), map as *mut u8, data.len());
        libc::munmap(map, data.len());
        libc::close(fd);
    }
    let mut t = term(20, 5);
    let b64 = base64::engine::general_purpose::STANDARD.encode(&name);
    t.advance(
        format!(
            "\x1b_Ga=t,t=s,f=32,s=2,v=2,i=5,S={};{b64}\x1b\\",
            data.len()
        )
        .as_bytes(),
    );
    assert!(responses(&mut t).contains("OK"));
    assert_eq!(t.image(5).map(|i| (i.width, i.height)), Some((2, 2)));
    // The terminal unlinks the object after reading it.
    assert!(unsafe { libc::shm_open(cname.as_ptr(), libc::O_RDONLY, 0) } < 0);
}

#[test]
fn input_line_after_prompt_mark() {
    let mut t = term(20, 5);
    assert_eq!(t.input_line(), None, "no prompt mark yet");
    t.advance(b"\x1b]133;A\x07~ \xe2\x9d\xaf \x1b]133;B\x07git ch");
    assert_eq!(t.input_line().as_deref(), Some("git ch"));
    // Input starting at column 0 (empty prompt).
    let mut t = term(20, 5);
    t.advance(b"\x1b]133;A\x07\x1b]133;B\x07ls -l");
    assert_eq!(t.input_line().as_deref(), Some("ls -l"));
    // Wrapped input keeps going on the next line.
    let mut t = term(10, 5);
    t.advance(b"\x1b]133;A\x07$ \x1b]133;B\x07echo 12345678");
    assert_eq!(t.input_line().as_deref(), Some("echo 12345678"));
}

fn all_text(t: &Terminal) -> String {
    t.capture(&CaptureOpts {
        lines: None,
        scrollback: true,
        ansi: false,
    })
}

#[test]
fn replayed_prompt_marks_stay_inside_the_text() {
    // zsh's prompt ends in a space, trimmed from the state: a mark where the input starts
    // would land right after the `%`.
    let mut a = term(40, 4);
    for _ in 0..3 {
        a.advance(b"\x1b]133;A\x07me qa % \x1b]133;B\x07\r\n\x1b]133;C\x07\x1b]133;D;0\x07");
    }
    a.advance(b"\x1b]133;A\x07me qa % \x1b]133;B\x07");
    let state = a.serialize_state();
    assert!(
        !String::from_utf8_lossy(&state).contains("%\x1b]133;"),
        "{:?}",
        String::from_utf8_lossy(&state)
    );
    let mut b = term(40, 4);
    b.replay(&state);
    assert_eq!(all_text(&b), all_text(&a));
    assert_eq!(b.prompt_lines(), a.prompt_lines());
}

#[test]
fn attach_state_round_trips() {
    let mut a = term(20, 5);
    for i in 0..12 {
        a.advance(format!("\x1b[3{}mline {i}\x1b[0m\r\n", i % 7).as_bytes());
    }
    a.advance(b"\x1b]133;A\x07$ \x1b]133;B\x07echo hi");
    let mut b = term(20, 5);
    b.replay(&a.serialize_state());
    assert_eq!(all_text(&b), all_text(&a));
    assert_eq!(
        b.input_line().as_deref(),
        Some("echo hi"),
        "prompt marks survive"
    );
    let (ca, cb) = (
        a.snapshot(1, &mut ClientView::new()).unwrap(),
        b.snapshot(1, &mut ClientView::new()).unwrap(),
    );
    assert_eq!(
        (cb.frame.cursor.row, cb.frame.cursor.col),
        (ca.frame.cursor.row, ca.frame.cursor.col)
    );
    assert_eq!(
        cb.frame.lines[0].cells[0].fg, ca.frame.lines[0].cells[0].fg,
        "colors survive"
    );

    // A full-screen app: alternate screen, mouse + bracketed paste, kitty keys, scroll region.
    a.advance(b"\x1b[?1049h\x1b[?1000h\x1b[?1006h\x1b[?2004h\x1b[>1u\x1b[2;4r\x1b[1;1HTUI top\x1b[3;2Hmiddle");
    let alt_before = a.screen_text();
    let state = a.serialize_state();
    assert_eq!(
        a.screen_text(),
        alt_before,
        "the daemon's own alternate screen is intact"
    );
    assert!(a.is_alt_screen());
    let mut c = term(20, 5);
    c.replay(&state);
    assert!(c.is_alt_screen());
    assert_eq!(c.screen_text(), alt_before);
    let bits = TermMode::MOUSE_REPORT_CLICK
        | TermMode::SGR_MOUSE
        | TermMode::BRACKETED_PASTE
        | TermMode::DISAMBIGUATE_ESC_CODES
        | TermMode::ALT_SCREEN;
    assert_eq!(c.mode() & bits, a.mode() & bits);
    // Scroll region: a line feed at its bottom scrolls only rows 2..4 in both copies.
    for t in [&mut a, &mut c] {
        t.advance(b"\x1b[4;1Hbottom\n");
    }
    assert_eq!(c.screen_text(), a.screen_text());
    // Leaving the alternate screen brings back the primary screen in the copy too.
    for t in [&mut a, &mut c] {
        t.advance(b"\x1b[?1049l");
    }
    assert_eq!(all_text(&c), all_text(&a));
}

#[test]
fn forwarded_stream_keeps_copies_in_sync() {
    // The copy sees only the forwarded stream, including a temp-file image the daemon consumed.
    let dir = std::env::temp_dir().join(format!(
        "tty-graphics-protocol-thurm-{}",
        std::process::id()
    ));
    std::fs::write(&dir, vec![9u8; 2 * 2 * 4]).unwrap();
    use base64::Engine;
    let path = base64::engine::general_purpose::STANDARD.encode(dir.to_str().unwrap());
    let mut a = term(20, 5);
    let mut b = term(20, 5);
    let input = format!(
        "hello\x1b]7;file://host/tmp\x07\x1b]133;A\x07$ \x1b]133;B\x07\x1b_Ga=T,t=t,f=32,s=2,v=2,i=3;{path}\x1b\\done"
    );
    // Split mid-escape to exercise chunk boundaries.
    let bytes = input.as_bytes();
    let (x, y) = bytes.split_at(9);
    for part in [x, y] {
        let fwd = a.advance_forward(part);
        b.advance(&fwd);
    }
    assert!(!dir.exists(), "the daemon's copy consumed the temp file");
    assert_eq!(b.screen_text(), a.screen_text());
    assert_eq!(
        b.image(3).map(|i| (i.width, i.height)),
        Some((2, 2)),
        "image arrived as a direct transmission"
    );
    let pa = a.snapshot(1, &mut ClientView::new()).unwrap().frame.images;
    let pb = b.snapshot(1, &mut ClientView::new()).unwrap().frame.images;
    assert_eq!(pa.len(), 1);
    assert_eq!(pb.len(), 1);
    assert_eq!((pb[0].row, pb[0].col), (pa[0].row, pa[0].col));
}

#[test]
fn resize_at_a_redrawing_prompt_clears_it_in_every_copy() {
    let resize = |t: &mut Terminal, cols: u16| {
        let mut s = t.size();
        s.cols = cols;
        t.resize(s);
    };
    // A prompt with a padded right prompt, as fish draws it; the shell redraws on resize.
    let prompt = "\x1b]133;A;click_events=1\x07~/dev ❯ \x1b]133;B\x07cd x          RIGHT";
    let mut a = term(40, 5);
    a.advance(b"old output\r\n");
    a.advance(prompt.as_bytes());
    // A copy attached before the resize must clear the same way.
    let mut b = term(40, 5);
    b.replay(&a.serialize_state());
    for t in [&mut a, &mut b] {
        resize(t, 20);
    }
    assert_eq!(
        a.screen_text().trim_end(),
        "old output",
        "prompt cleared, output kept"
    );
    assert_eq!(all_text(&b), all_text(&a));
    // No frame shows the erased prompt: they wait for the shell's redraw, which here doesn't
    // come, so until the hold runs out.
    for t in [&mut a, &mut b] {
        assert!(
            t.snapshot(1, &mut ClientView::new()).is_none(),
            "held for the redraw"
        );
    }
    for t in [&mut a, &mut b] {
        let deadline = t.sync_deadline().expect("a deadline to flush at");
        std::thread::sleep(deadline.saturating_duration_since(Instant::now()));
        t.flush_sync();
    }
    let (ca, cb) = (
        a.snapshot(1, &mut ClientView::new()).unwrap(),
        b.snapshot(1, &mut ClientView::new()).unwrap(),
    );
    // The cursor stays where it was (libghostty-vt, like Ghostty: the shell redraws from
    // there), in every copy.
    assert_eq!(
        (cb.frame.cursor.row, cb.frame.cursor.col),
        (ca.frame.cursor.row, ca.frame.cursor.col)
    );

    // A running command (133;C) and shells that don't redraw keep what is on screen.
    for marks in [
        "\x1b]133;A;redraw=1\x07$ \x1b]133;C\x07running",
        "\x1b]133;A;redraw=0\x07$ waiting",
    ] {
        let mut t = term(40, 5);
        t.advance(marks.as_bytes());
        let before = t.screen_text();
        resize(&mut t, 30);
        assert_eq!(t.screen_text().trim_end(), before.trim_end(), "{marks:?}");
        let mut copy = term(30, 5);
        copy.replay(&t.serialize_state());
        resize(&mut copy, 25);
        assert_eq!(
            copy.screen_text().trim_end(),
            before.trim_end(),
            "{marks:?}"
        );
    }
}

#[test]
fn clear_screen_keeps_the_prompt_at_the_top() {
    let mut t = term(20, 5);
    for i in 0..12 {
        t.advance(format!("line {i}\r\n").as_bytes());
    }
    t.advance(b"\x1b]133;A\x07~ \xe2\x9d\xaf \x1b]133;B\x07git ch");
    t.clear_screen();
    let screen = t.screen_text();
    let mut lines = screen.lines();
    assert_eq!(lines.next().map(str::trim_end), Some("~ \u{276f} git ch"));
    assert!(lines.all(|l| l.trim().is_empty()), "{screen:?}");
    assert!(!all_text(&t).contains("line"), "scrollback cleared");
    // What's typed is still recognized, now on the top row.
    assert_eq!(t.input_line().as_deref(), Some("git ch"));

    // Not at a prompt: the cursor's line moves up.
    let mut t = term(20, 5);
    t.advance(b"a\r\nb\r\nc\r\nprogress 50%");
    t.clear_screen();
    assert_eq!(
        t.screen_text().lines().next().map(str::trim_end),
        Some("progress 50%")
    );

    // A full-screen program keeps its screen.
    let mut t = term(20, 5);
    t.advance(b"old\r\n\x1b[?1049h\x1b[3;1Hvim");
    t.clear_screen();
    assert_eq!(
        t.screen_text().lines().nth(2).map(str::trim_end),
        Some("vim")
    );
}

#[test]
fn prompt_redraw_after_resize_shows_as_one_frame() {
    let mut t = term(40, 5);
    t.advance("\x1b]133;A;redraw=1\x07~/dev \u{276f} \x1b]133;B\x07ls".as_bytes());
    let mut view = ClientView::new();
    t.snapshot(1, &mut view).unwrap();
    let mut s = t.size();
    s.cols = 30;
    t.resize(s);
    let started = Instant::now();
    assert!(
        t.snapshot(1, &mut view).is_none(),
        "the erased prompt is never shown"
    );
    // Fish sends settings and a title before it draws the prompt.
    let cap = t.sync_deadline().unwrap();
    t.advance(b"\x1b[?2004l\x1b[?2031l\x1b[=0u");
    t.advance(b"\x1b]0;title\x07\x1b[m\x1b[?2004h\r");
    assert_eq!(
        t.sync_deadline(),
        Some(cap),
        "settings are not a prompt redraw"
    );
    assert!(t.snapshot(1, &mut view).is_none());
    // The shell redraws: shown as soon as its output settles, well before the cap.
    t.advance("\r\x1b]133;A\x07~/dev \u{276f} \x1b]133;B\x07ls".as_bytes());
    let deadline = t.sync_deadline().unwrap();
    assert!(
        deadline - started < Duration::from_millis(50),
        "settles, not the 100 ms cap"
    );
    std::thread::sleep(deadline.saturating_duration_since(Instant::now()));
    t.flush_sync();
    let f = t.snapshot(1, &mut view).unwrap();
    assert_eq!(t.sync_deadline(), None);
    assert!(f.frame.full);
    assert_eq!(
        t.screen_text().lines().next().map(str::trim_end),
        Some("~/dev \u{276f} ls")
    );
}

#[test]
fn device_queries_are_answered() {
    let mut t = term(20, 5);
    t.advance(b"ab\x1b[c");
    assert_eq!(responses(&mut t), "\x1b[?6c");
    t.advance(b"\x1b[>c");
    assert!(responses(&mut t).starts_with("\x1b[>0;"));
    t.advance(b"\x1b[6n");
    assert_eq!(responses(&mut t), "\x1b[1;3R");
    t.advance(b"\x1b[18t");
    assert_eq!(responses(&mut t), "\x1b[8;5;20t");
    t.advance(b"\x1b[14t");
    assert_eq!(responses(&mut t), "\x1b[4;100;200t");
    t.advance(b"\x1b[>q");
    assert_eq!(
        responses(&mut t),
        concat!("\x1bP>|Thurm ", env!("CARGO_PKG_VERSION"), "\x1b\\")
    );
}

#[test]
fn scrollback_keeps_the_configured_lines() {
    for cols in [80, 600] {
        let lines = 1_000;
        let size = PaneSize {
            cols,
            rows: 24,
            cell_width: 10,
            cell_height: 20,
        };
        let cfg = EngineConfig {
            scrollback: lines,
            ..EngineConfig::default()
        };
        let mut t = Terminal::new(size, cfg);
        let out: String = (0..lines + 2_000)
            .map(|i| format!("line {i}\r\n"))
            .collect();
        t.advance(out.as_bytes());
        assert!(
            t.vt.history() >= lines,
            "{cols} cols: {} of {lines} lines kept",
            t.vt.history()
        );
    }
}

#[test]
fn a_reloaded_scrollback_applies_to_a_running_terminal() {
    let cfg = EngineConfig {
        scrollback: 0,
        ..EngineConfig::default()
    };
    let mut t = Terminal::new(
        PaneSize {
            cols: 80,
            rows: 24,
            cell_width: 10,
            cell_height: 20,
        },
        cfg.clone(),
    );
    t.set_config(EngineConfig {
        scrollback: 1_000,
        ..cfg
    });
    let out: String = (0..3_000).map(|i| format!("line {i}\r\n")).collect();
    t.advance(out.as_bytes());
    assert!(t.vt.history() >= 1_000, "{} lines kept", t.vt.history());
}

#[test]
fn a_smaller_reloaded_scrollback_drops_history_now() {
    let cfg = EngineConfig {
        scrollback: 10_000,
        ..EngineConfig::default()
    };
    let mut t = Terminal::new(
        PaneSize {
            cols: 80,
            rows: 24,
            cell_width: 10,
            cell_height: 20,
        },
        cfg.clone(),
    );
    let out: String = (0..8_000).map(|i| format!("line {i}\r\n")).collect();
    t.advance(out.as_bytes());
    assert!(t.vt.history() >= 7_000, "{} lines kept", t.vt.history());
    t.set_config(EngineConfig {
        scrollback: 1_000,
        ..cfg
    });
    // Whole pages go, so a page past the limit (and its margin) may stay.
    let kept = t.vt.history();
    assert!((1_000..3_000).contains(&kept), "{kept} lines kept");
}

#[test]
fn kitty_png_images_are_decoded() {
    use base64::Engine;
    let mut png = Vec::new();
    {
        let mut enc = ::png::Encoder::new(&mut png, 3, 2);
        enc.set_color(::png::ColorType::Rgb);
        let mut w = enc.write_header().unwrap();
        w.write_image_data(&[9u8; 3 * 2 * 3]).unwrap();
    }
    let mut t = term(20, 5);
    let b64 = base64::engine::general_purpose::STANDARD.encode(&png);
    t.advance(format!("\x1b_Ga=T,f=100,i=4;{b64}\x1b\\").as_bytes());
    assert!(responses(&mut t).contains("OK"));
    let img = t.image(4).expect("stored");
    assert_eq!((img.width, img.height), (3, 2));
    assert_eq!(&img.rgba[..4], &[9, 9, 9, 255]);
}

#[test]
fn kitty_file_transmission_reaches_every_copy() {
    use base64::Engine;
    let dir = std::env::temp_dir().join(format!("thurm-tt-dir-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("tty-graphics-protocol-img");
    std::fs::write(&path, [50u8; 2 * 2 * 4]).unwrap();
    let name = base64::engine::general_purpose::STANDARD.encode(path.to_str().unwrap());
    let mut daemon = term(20, 5);
    let forwarded =
        daemon.advance_forward(format!("\x1b_Ga=T,t=t,f=32,s=2,v=2,i=6;{name}\x1b\\").as_bytes());
    assert!(responses(&mut daemon).contains("OK"));
    assert!(!path.exists(), "temporary files are deleted after reading");
    // The app's copy gets the image from the forwarded stream alone.
    let mut app = term(20, 5);
    app.advance(&forwarded);
    for t in [&mut daemon, &mut app] {
        let s = t.snapshot(1, &mut ClientView::new()).unwrap();
        assert_eq!(s.frame.images.len(), 1);
        assert_eq!(s.new_images[0].rgba.len(), 16);
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn kitty_deleted_images_are_reported() {
    let mut t = term(20, 5);
    let mut view = ClientView::new();
    t.advance(
        format!(
            "\x1b_Ga=T,f=32,s=10,v=20,i=8,q=2;{}\x1b\\",
            rgba_payload(10, 20)
        )
        .as_bytes(),
    );
    let s = t.snapshot(1, &mut view).unwrap();
    assert_eq!(s.new_images.len(), 1);
    t.drain_events();
    t.advance(b"\x1b_Ga=d,d=I,i=8\x1b\\");
    assert!(
        t.drain_events()
            .iter()
            .any(|e| matches!(e, TermEvent::ImageFreed(8)))
    );
    // Sent again after a retransmission with the same id.
    t.advance(
        format!(
            "\x1b_Ga=T,f=32,s=10,v=20,i=8,q=2;{}\x1b\\",
            rgba_payload(10, 20)
        )
        .as_bytes(),
    );
    assert_eq!(t.snapshot(1, &mut view).unwrap().new_images.len(), 1);
}

#[test]
fn progress_reports_keep_their_state() {
    use thurm_proto::{Progress, ProgressState as S};
    let mut t = term(20, 5);
    t.advance(b"\x1b]9;4;3\x07\x1b]9;4;1;42\x1b\\\x1b]9;4;2\x07\x1b]9;4;0\x07");
    let progress: Vec<_> = t
        .drain_events()
        .into_iter()
        .filter_map(|e| match e {
            TermEvent::Progress(p) => Some(p),
            _ => None,
        })
        .collect();
    let p = |state, percent| Some(Progress { state, percent });
    assert_eq!(
        progress,
        [
            p(S::Indeterminate, None),
            p(S::Normal, Some(42)),
            p(S::Error, None),
            None
        ]
    );
}

#[test]
fn cwd_and_clipboard_come_from_libghostty() {
    let mut t = term(20, 5);
    t.advance(b"\x1b]9;9;/Users/me/src\x1b\\\x1b]1337;CurrentDir=/tmp\x07");
    let ev = t.drain_events();
    assert!(
        ev.contains(&TermEvent::Cwd("/Users/me/src".into())),
        "{ev:?}"
    );
    assert!(ev.contains(&TermEvent::Cwd("/tmp".into())), "{ev:?}");
    // OSC 9;9 is not a notification.
    assert!(
        !ev.iter().any(|e| matches!(e, TermEvent::Notify { .. })),
        "{ev:?}"
    );
    // OSC 52 writes (base64 "hi") and iTerm2 copies.
    t.advance(b"\x1b]52;c;aGk=\x07");
    assert!(
        t.drain_events()
            .contains(&TermEvent::ClipboardStore("hi".into()))
    );
}

#[test]
fn prompt_mark_columns_use_the_terminals_widths() {
    assert_eq!(byte_offset_of_column("日x", 2, true), "日".len());
    assert_eq!(
        byte_offset_of_column("\x1b[1m日\x1b[0mx", 2, true),
        "\x1b[1m日\x1b[0m".len()
    );
    assert_eq!(
        byte_offset_of_column("e\u{301}x", 1, true),
        "e\u{301}".len()
    );
    // An emoji presentation selector makes a wide cluster with grapheme clustering (2027),
    // and changes nothing without it.
    let heart = "\u{2764}\u{fe0f}x";
    assert_eq!(byte_offset_of_column(heart, 2, true), heart.len() - 1);
    assert_eq!(byte_offset_of_column(heart, 1, false), heart.len() - 1);
    assert_eq!(byte_offset_of_column("ab", 5, true), 2);
}

#[test]
fn prompt_marks_are_libghosttys() {
    // VS Code's marks work like OSC 133 ones.
    let mut t = term(20, 5);
    t.advance(b"\x1b]633;A\x07$ \x1b]633;B\x07hi");
    assert_eq!(t.input_line().as_deref(), Some("hi"));
    assert_eq!(t.prompt_lines(), vec![0]);

    // History with three prompts, replayed into a copy: prompt jumping works there, and only
    // the current prompt is an event.
    let mut a = term(20, 10);
    for cmd in ["ls", "pwd"] {
        a.advance(
            format!("\x1b]133;A\x07$ \x1b]133;B\x07{cmd}\r\n\x1b]133;C\x07out\r\n").as_bytes(),
        );
    }
    a.advance(b"\x1b]133;A\x07$ \x1b]133;B\x07ec");
    let mut b = term(20, 10);
    b.replay(&a.serialize_state());
    assert_eq!(b.prompt_lines(), a.prompt_lines());
    assert_eq!(a.prompt_lines().len(), 3);
    let prompts = b
        .drain_events()
        .iter()
        .filter(|e| matches!(e, TermEvent::PromptStart))
        .count();
    assert_eq!(prompts, 1);
    assert_eq!(b.input_line().as_deref(), Some("ec"));
}

mod encoding {
    //! Key, mouse, wheel and focus encoding through libghostty-vt's encoders, with modes set
    //! by the program's escape sequences.
    use super::*;
    use thurm_proto::{Key, MouseButton, MouseKind, NamedKey};

    fn key(k: Key, m: u8, text: &str) -> KeyEvent {
        KeyEvent {
            key: k,
            mods: m,
            action: KeyAction::Press,
            text: text.into(),
            shifted: None,
            base_layout: None,
        }
    }
    fn ch(c: char, m: u8, text: &str) -> KeyEvent {
        key(Key::Char(c), m, text)
    }
    fn named(k: NamedKey, m: u8) -> KeyEvent {
        key(Key::Named(k), m, "")
    }
    /// A terminal after `setup` (mode escapes).
    fn with(setup: &str) -> Terminal {
        let mut t = term(80, 24);
        t.advance(setup.as_bytes());
        t.drain_events();
        t
    }
    fn enc(setup: &str, ev: &KeyEvent) -> Vec<u8> {
        with(setup).key(ev)
    }
    fn legacy(ev: &KeyEvent) -> Vec<u8> {
        enc("", ev)
    }
    fn kitty(ev: &KeyEvent, flags: u8) -> String {
        String::from_utf8(enc(&format!("\x1b[>{flags}u"), ev)).unwrap()
    }
    const D: u8 = 1;
    const EVENTS: u8 = 2;
    const ALTERNATES: u8 = 4;
    const ALL: u8 = 8;
    const TEXT: u8 = 16;

    #[test]
    fn legacy_text_and_ctrl() {
        assert_eq!(legacy(&ch('a', 0, "a")), b"a");
        assert_eq!(legacy(&ch('a', mods::SHIFT, "A")), b"A");
        assert_eq!(legacy(&ch('c', mods::CTRL, "")), b"\x03");
        assert_eq!(legacy(&ch('c', mods::CTRL | mods::SHIFT, "")), b"\x03");
        assert_eq!(legacy(&ch(' ', mods::CTRL, "")), b"\x00");
        // Ctrl+[ / Ctrl+i / Ctrl+m are CSI u (fixterms), as in Ghostty.
        assert_eq!(legacy(&ch('[', mods::CTRL, "")), b"\x1b[91;5u");
        assert_eq!(legacy(&ch('/', mods::CTRL, "")), b"\x1f");
        assert_eq!(legacy(&ch('b', mods::ALT, "")), b"\x1bb");
        assert_eq!(legacy(&ch('b', mods::ALT, "b")), b"\x1bb");
        assert_eq!(legacy(&ch('x', mods::CTRL | mods::ALT, "")), b"\x1b\x18");
        assert_eq!(legacy(&ch('ł', 0, "ł")), "ł".as_bytes());
        assert_eq!(legacy(&ch('a', mods::CAPS_LOCK, "A")), b"A");
    }

    #[test]
    fn legacy_named() {
        assert_eq!(legacy(&named(NamedKey::Enter, 0)), b"\r");
        assert_eq!(legacy(&named(NamedKey::Enter, mods::ALT)), b"\x1b\r");
        assert_eq!(legacy(&named(NamedKey::Tab, 0)), b"\t");
        assert_eq!(legacy(&named(NamedKey::Tab, mods::SHIFT)), b"\x1b[Z");
        assert_eq!(legacy(&named(NamedKey::Backspace, 0)), b"\x7f");
        assert_eq!(legacy(&named(NamedKey::Backspace, mods::CTRL)), b"\x08");
        assert_eq!(legacy(&named(NamedKey::Backspace, mods::ALT)), b"\x1b\x7f");
        assert_eq!(legacy(&named(NamedKey::Escape, 0)), b"\x1b");
        assert_eq!(legacy(&named(NamedKey::Up, 0)), b"\x1b[A");
        assert_eq!(enc("\x1b[?1h", &named(NamedKey::Up, 0)), b"\x1bOA");
        assert_eq!(legacy(&named(NamedKey::Left, mods::CTRL)), b"\x1b[1;5D");
        assert_eq!(
            legacy(&named(NamedKey::Right, mods::SHIFT | mods::ALT)),
            b"\x1b[1;4C"
        );
        assert_eq!(legacy(&named(NamedKey::Delete, 0)), b"\x1b[3~");
        assert_eq!(legacy(&named(NamedKey::PageUp, mods::SHIFT)), b"\x1b[5;2~");
        assert_eq!(legacy(&named(NamedKey::F(1), 0)), b"\x1bOP");
        assert_eq!(legacy(&named(NamedKey::F(4), mods::CTRL)), b"\x1b[1;5S");
        assert_eq!(legacy(&named(NamedKey::F(5), 0)), b"\x1b[15~");
        assert_eq!(legacy(&named(NamedKey::F(12), mods::SHIFT)), b"\x1b[24;2~");
        assert_eq!(legacy(&named(NamedKey::F(20), 0)), b"\x1b[34~");
        assert_eq!(legacy(&named(NamedKey::LeftShift, 0)), b"");
        assert_eq!(legacy(&named(NamedKey::CapsLock, 0)), b"");
        assert_eq!(enc("\x1b[20h", &named(NamedKey::Enter, 0)), b"\r\n");
    }

    #[test]
    fn legacy_keypad_and_release() {
        assert_eq!(legacy(&key(Key::Named(NamedKey::Kp5), 0, "5")), b"5");
        // Application keypad applies once the program turns off "ignore it with num lock"
        // (mode 1035, on by default as in xterm).
        let app = "\x1b=\x1b[?1035l";
        assert_eq!(enc("\x1b=", &key(Key::Named(NamedKey::Kp5), 0, "5")), b"5");
        assert_eq!(enc(app, &key(Key::Named(NamedKey::Kp5), 0, "5")), b"\x1bOu");
        assert_eq!(
            enc(app, &key(Key::Named(NamedKey::KpEnter), 0, "\r")),
            b"\x1bOM"
        );
        assert_eq!(legacy(&named(NamedKey::KpEnter, 0)), b"\r");
        let mut r = ch('a', 0, "a");
        r.action = KeyAction::Release;
        assert!(legacy(&r).is_empty());
        let mut rep = ch('a', 0, "a");
        rep.action = KeyAction::Repeat;
        assert_eq!(legacy(&rep), b"a");
    }

    #[test]
    fn kitty_disambiguate() {
        assert_eq!(kitty(&ch('a', 0, "a"), D), "a");
        assert_eq!(kitty(&ch('a', mods::SHIFT, "A"), D), "A");
        assert_eq!(kitty(&named(NamedKey::Escape, 0), D), "\x1b[27u");
        assert_eq!(kitty(&ch('a', mods::CTRL, ""), D), "\x1b[97;5u");
        assert_eq!(kitty(&ch('a', mods::ALT, "a"), D), "\x1b[97;3u");
        assert_eq!(
            kitty(&ch('a', mods::CTRL | mods::SHIFT, ""), D),
            "\x1b[97;6u"
        );
        assert_eq!(kitty(&named(NamedKey::Enter, 0), D), "\r");
        assert_eq!(kitty(&named(NamedKey::Tab, 0), D), "\t");
        assert_eq!(kitty(&named(NamedKey::Tab, mods::SHIFT), D), "\x1b[9;2u");
        assert_eq!(kitty(&named(NamedKey::Backspace, 0), D), "\x7f");
        assert_eq!(kitty(&named(NamedKey::Enter, mods::CTRL), D), "\x1b[13;5u");
        assert_eq!(
            kitty(&named(NamedKey::Backspace, mods::ALT), D),
            "\x1b[127;3u"
        );
        assert_eq!(kitty(&named(NamedKey::Up, 0), D), "\x1b[A");
        assert_eq!(kitty(&named(NamedKey::Up, mods::SHIFT), D), "\x1b[1;2A");
        assert_eq!(kitty(&named(NamedKey::Delete, 0), D), "\x1b[3~");
        assert_eq!(kitty(&named(NamedKey::F(1), 0), D), "\x1b[P");
        assert_eq!(kitty(&named(NamedKey::F(1), mods::CTRL), D), "\x1b[1;5P");
        assert_eq!(kitty(&named(NamedKey::F(3), 0), D), "\x1b[13~");
        assert_eq!(kitty(&named(NamedKey::F(13), 0), D), "\x1b[57376u");
        assert_eq!(kitty(&named(NamedKey::Kp1, 0), D), "\x1b[57400u");
        // Keypad keys that make text send it under "disambiguate" (only keypad keys without
        // text are reported as keypad keys there); ones that make none are reported, even
        // when the client sends Enter's "\r" along.
        assert_eq!(kitty(&key(Key::Named(NamedKey::Kp5), 0, "5"), D), "5");
        assert_eq!(kitty(&key(Key::Named(NamedKey::KpAdd), 0, "+"), D), "+");
        assert_eq!(kitty(&key(Key::Named(NamedKey::KpDecimal), 0, "."), D), ".");
        assert_eq!(
            kitty(&key(Key::Named(NamedKey::KpEnter), 0, "\r"), D),
            "\x1b[57414u"
        );
        // Reporting all keys with their text keeps the text as associated text.
        assert_eq!(
            kitty(&key(Key::Named(NamedKey::Kp5), 0, "5"), ALL | TEXT),
            "\x1b[57404;;53u"
        );
        assert_eq!(kitty(&named(NamedKey::LeftShift, mods::SHIFT), D), "");
        assert_eq!(kitty(&ch('a', mods::CAPS_LOCK, "A"), D), "A");
        assert_eq!(
            kitty(&named(NamedKey::Escape, mods::NUM_LOCK), D),
            "\x1b[27;129u"
        );
        // iOS UIKey / latched Shift can pass the already-shifted punctuation or letter as `code`
        // alongside SHIFT, or pass `shifted = Some('!')` with `code = '1'` and empty `text`.
        assert_eq!(kitty(&ch('!', mods::SHIFT, "!"), D), "!");
        assert_eq!(kitty(&ch('?', mods::SHIFT, "?"), D), "?");
        assert_eq!(kitty(&ch('A', mods::SHIFT, "A"), D), "A");
        assert_eq!(legacy(&ch('!', mods::SHIFT, "!")), b"!");
        let mut shifted_only = ch('1', mods::SHIFT, "");
        shifted_only.shifted = Some('!');
        assert_eq!(kitty(&shifted_only, D), "!");
        assert_eq!(legacy(&shifted_only), b"!");
        assert_eq!(kitty(&shifted_only, D | ALL | ALTERNATES), "\x1b[49:33;2u");
        // Shift+Space is not shifted punctuation; Ctrl+Shift preserves Shift.
        assert_eq!(kitty(&ch(' ', mods::SHIFT, " "), D), "\x1b[32;2u");
        assert_eq!(
            kitty(&ch('/', mods::CTRL | mods::SHIFT, ""), D),
            "\x1b[47;6u"
        );
        let mut super_c = ch('c', mods::SUPER, "");
        super_c.shifted = Some('C');
        assert_eq!(legacy(&super_c), b"");
        assert_eq!(kitty(&super_c, D), "\x1b[99;9u");
        assert_eq!(kitty(&super_c, D | ALTERNATES), "\x1b[99;9u");
        assert_eq!(kitty(&super_c, ALL | TEXT), "\x1b[99;9u");
        assert_eq!(legacy(&named(NamedKey::Left, mods::SUPER)), b"\x1b[1;9D");
        assert_eq!(kitty(&named(NamedKey::Left, mods::SUPER), D), "\x1b[1;9D");
    }

    #[test]
    fn kitty_event_types() {
        let f = D | EVENTS;
        let mut ev = ch('a', 0, "a");
        assert_eq!(kitty(&ev, f), "a");
        ev.action = KeyAction::Repeat;
        assert_eq!(kitty(&ev, f), "a");
        ev.action = KeyAction::Release;
        assert_eq!(kitty(&ev, f), "\x1b[97;1:3u");
        let mut esc = named(NamedKey::Escape, 0);
        esc.action = KeyAction::Repeat;
        assert_eq!(kitty(&esc, f), "\x1b[27;1:2u");
        let mut up = named(NamedKey::Up, mods::CTRL);
        up.action = KeyAction::Release;
        assert_eq!(kitty(&up, f), "\x1b[1;5:3A");
        let mut enter = named(NamedKey::Enter, 0);
        enter.action = KeyAction::Release;
        assert_eq!(kitty(&enter, f), "");
        assert_eq!(kitty(&ev, D), "");
    }

    #[test]
    fn kitty_report_all() {
        let f = D | ALL;
        assert_eq!(kitty(&ch('a', 0, "a"), f), "\x1b[97u");
        assert_eq!(kitty(&ch('a', mods::SHIFT, "A"), f), "\x1b[97;2u");
        assert_eq!(kitty(&named(NamedKey::Enter, 0), f), "\x1b[13u");
        assert_eq!(kitty(&named(NamedKey::Tab, 0), f), "\x1b[9u");
        assert_eq!(kitty(&named(NamedKey::Backspace, 0), f), "\x1b[127u");
        assert_eq!(
            kitty(&named(NamedKey::LeftShift, mods::SHIFT), f),
            "\x1b[57441;2u"
        );
        assert_eq!(kitty(&named(NamedKey::CapsLock, 0), f), "\x1b[57358u");
        assert_eq!(kitty(&ch('a', mods::CAPS_LOCK, "A"), f), "\x1b[97;65u");
        let mut rel = named(NamedKey::Enter, 0);
        rel.action = KeyAction::Release;
        assert_eq!(kitty(&rel, f | EVENTS), "\x1b[13;1:3u");
    }

    #[test]
    fn kitty_alternates_and_text() {
        let f = D | ALL | ALTERNATES;
        let ev = ch('a', mods::SHIFT, "A");
        assert_eq!(kitty(&ev, f), "\x1b[97:65;2u");
        let ev2 = ch('a', 0, "a");
        assert_eq!(kitty(&ev2, f), "\x1b[97u");
        // Base layout key (Cyrillic с on the C key).
        let mut cy = ch('с', mods::CTRL, "");
        cy.base_layout = Some('c');
        assert_eq!(kitty(&cy, f), "\x1b[1089::99;5u");
        let both = ch('1', mods::SHIFT, "!");
        assert_eq!(kitty(&both, f), "\x1b[49:33;2u");

        let t = D | ALL | TEXT;
        assert_eq!(kitty(&ch('a', 0, "a"), t), "\x1b[97;;97u");
        assert_eq!(kitty(&ch('a', mods::SHIFT, "A"), t), "\x1b[97;2;65u");
        assert_eq!(kitty(&ch('c', mods::CTRL, "\x03"), t), "\x1b[99;5u");
        assert_eq!(kitty(&ch('a', 0, "a"), D | TEXT), "a");
        let mut rel = ch('a', 0, "a");
        rel.action = KeyAction::Release;
        assert_eq!(kitty(&rel, t | EVENTS), "\x1b[97;1:3u");
    }

    #[test]
    fn kitty_app_cursor_unmodified() {
        assert_eq!(
            enc("\x1b[>1u\x1b[?1h", &named(NamedKey::Down, 0)),
            b"\x1b[B"
        );
        assert_eq!(
            enc("\x1b[>1u\x1b[?1h", &named(NamedKey::Down, mods::ALT)),
            b"\x1b[1;3B"
        );
    }

    fn mouse(kind: MouseKind, button: MouseButton, col: u16, row: u16, m: u8) -> MouseEvent {
        MouseEvent {
            kind,
            button,
            col,
            row,
            right_half: false,
            mods: m,
            clicks: 1,
            x: 0,
            y: 0,
        }
    }
    fn report(setup: &str, ev: &MouseEvent) -> Option<Vec<u8>> {
        let mut t = with(setup);
        match t.mouse(ev) {
            (MouseOutcome::Reported, b) => Some(b),
            _ => None,
        }
    }

    #[test]
    fn mouse_sgr() {
        let mode = "\x1b[?1000h\x1b[?1006h";
        let p = mouse(MouseKind::Press, MouseButton::Left, 4, 9, 0);
        assert_eq!(report(mode, &p).unwrap(), b"\x1b[<0;5;10M");
        let r = mouse(MouseKind::Release, MouseButton::Right, 4, 9, mods::CTRL);
        assert_eq!(report(mode, &r).unwrap(), b"\x1b[<18;5;10m");
        let back = mouse(MouseKind::Press, MouseButton::Back, 0, 0, 0);
        assert_eq!(report(mode, &back).unwrap(), b"\x1b[<128;1;1M");
        assert!(report(mode, &mouse(MouseKind::Move, MouseButton::Left, 1, 1, 0)).is_none());
        let drag = "\x1b[?1002h\x1b[?1006h";
        assert_eq!(
            report(drag, &mouse(MouseKind::Move, MouseButton::Left, 1, 1, 0)).unwrap(),
            b"\x1b[<32;2;2M"
        );
        assert!(report(drag, &mouse(MouseKind::Move, MouseButton::None, 1, 1, 0)).is_none());
        let any = "\x1b[?1003h\x1b[?1006h";
        assert_eq!(
            report(
                any,
                &mouse(
                    MouseKind::Move,
                    MouseButton::None,
                    1,
                    1,
                    mods::CTRL | mods::ALT
                )
            )
            .unwrap(),
            b"\x1b[<59;2;2M"
        );
        // SGR pixel coordinates (1016), new with libghostty-vt.
        let mut px = mouse(MouseKind::Press, MouseButton::Left, 1, 0, 0);
        px.x = 14;
        px.y = 5;
        assert_eq!(
            report("\x1b[?1000h\x1b[?1016h", &px).unwrap(),
            b"\x1b[<0;14;5M"
        );
    }

    #[test]
    fn attach_keeps_mouse_format() {
        let mut px = mouse(MouseKind::Press, MouseButton::Left, 70, 3, 0);
        px.x = 705;
        px.y = 65;
        let sgr = &b"\x1b[<0;71;4M"[..];
        let pixels = &b"\x1b[<0;705;65M"[..];
        let x10 = &b"\x1b[M g$"[..];
        // Textual's order: SGR first, pixels once the terminal reports pixel sizes.
        for (setup, want) in [
            (
                "\x1b[?1000h\x1b[?1003h\x1b[?1015h\x1b[?1006h\x1b[?1016h",
                pixels,
            ),
            ("\x1b[?1000h\x1b[?1015h\x1b[?1006h", sgr),
            ("\x1b[?1000h\x1b[?1015h", b"\x1b[32;71;4M"),
            // The last format set counts, whatever it is.
            ("\x1b[?1000h\x1b[?1016h\x1b[?1006h", sgr),
            ("\x1b[?1000h\x1b[?1006;1015h", b"\x1b[32;71;4M"),
            // Resetting a format mode selects X10, though another stays set.
            ("\x1b[?1000h\x1b[?1006h\x1b[?1016h\x1b[?1016l", x10),
            ("\x1b[?1000h\x1b[?1015h\x1b[?1006h\x1b[?1006l", x10),
            (
                "\x1b[?1000h\x1b[?1006h\x1b[?1005l\x1b[?1015h\x1b[?1016h\x1b[?1005h\x1b[?1015l",
                x10,
            ),
            // Restoring a mode selects its format, or X10.
            (
                "\x1b[?1000h\x1b[?1006h\x1b[?1006s\x1b[?1016h\x1b[?1006r",
                sgr,
            ),
            (
                "\x1b[?1000h\x1b[?1006s\x1b[?1006h\x1b[?1016h\x1b[?1006r",
                x10,
            ),
            ("\x1b[?1000h\x1b[?1006h\x1bc\x1b[?1000h", x10),
        ] {
            let mut a = with(setup);
            let mut copy = term(80, 24);
            copy.replay(&a.serialize_state());
            assert_eq!(a.mouse(&px).1, want, "{setup:?}");
            assert_eq!(copy.mouse(&px).1, want, "copy of {setup:?}");
        }
    }

    #[test]
    fn mouse_legacy_and_utf8() {
        let mode = "\x1b[?1000h";
        assert_eq!(
            report(mode, &mouse(MouseKind::Press, MouseButton::Left, 0, 0, 0)).unwrap(),
            b"\x1b[M !!"
        );
        assert_eq!(
            report(mode, &mouse(MouseKind::Release, MouseButton::Left, 0, 0, 0)).unwrap(),
            b"\x1b[M#!!"
        );
        assert_eq!(
            report(
                mode,
                &mouse(MouseKind::Release, MouseButton::Middle, 0, 0, mods::CTRL)
            )
            .unwrap(),
            b"\x1b[M3!!"
        );
        let mut wide = with(mode);
        let mut size = wide.size();
        size.cols = 400;
        wide.resize(size);
        let far = mouse(MouseKind::Press, MouseButton::Left, 300, 0, 0);
        assert!(
            !matches!(wide.mouse(&far).0, MouseOutcome::Reported) || wide.mouse(&far).1.is_empty()
        );
        wide.advance(b"\x1b[?1005h");
        let (_, b) = wide.mouse(&far);
        assert_eq!(b, "\x1b[M \u{14d}!".as_bytes());
        assert!(report("", &mouse(MouseKind::Press, MouseButton::Left, 0, 0, 0)).is_none());
    }

    #[test]
    fn wheel_and_focus() {
        let sgr = "\x1b[?1000h\x1b[?1006h";
        assert_eq!(with(sgr).wheel(2, 0, 0, 0), b"\x1b[<64;1;1M\x1b[<64;1;1M");
        assert_eq!(with(sgr).wheel(-1, 2, 3, mods::CTRL), b"\x1b[<81;3;4M");
        let alt = "\x1b[?1049h\x1b[?1007h";
        assert_eq!(with(alt).wheel(2, 0, 0, 0), b"\x1b[A\x1b[A");
        assert_eq!(
            with(&format!("{alt}\x1b[?1h")).wheel(-1, 0, 0, 0),
            b"\x1bOB"
        );
        assert!(with("").wheel(3, 0, 0, 0).is_empty());
        // Alternate scroll is on by default (libghostty-vt, like Ghostty); off when the
        // program turns it off.
        assert_eq!(with("\x1b[?1049h").wheel(1, 0, 0, 0), b"\x1b[A");
        assert!(with("\x1b[?1049h\x1b[?1007l").wheel(3, 0, 0, 0).is_empty());
        let mut f = with("\x1b[?1004h");
        assert_eq!(f.focus(true).unwrap(), b"\x1b[I");
        assert_eq!(f.focus(false).unwrap(), b"\x1b[O");
        assert!(with("").focus(true).is_none());
    }

    #[test]
    fn paste() {
        assert_eq!(with("").paste("a\nb"), b"a\rb");
        assert_eq!(
            with("\x1b[?2004h").paste("a\x1bb"),
            b"\x1b[200~a b\x1b[201~"
        );
        assert!(keys::paste_is_safe("ls"));
        assert!(!keys::paste_is_safe("rm -rf x\n"));
    }
}

#[test]
fn selections_are_libghosttys() {
    let mut t = term(20, 5);
    t.advance(b"abcd\r\nefgh\r\nijkl");
    // A rectangle: columns 1..=2 of the first two lines.
    t.selection(SelectionOp::Start {
        col: 1,
        row: 0,
        right_half: false,
        kind: SelectionKind::Block,
    });
    t.selection(SelectionOp::Update {
        col: 2,
        row: 1,
        right_half: true,
    });
    assert_eq!(t.selection_text(), "bc\nfg");

    // Shift-click moves the end of the selection.
    let click = |col, row, mods, kind| MouseEvent {
        kind,
        button: MouseButton::Left,
        col,
        row,
        right_half: true,
        mods,
        clicks: 1,
        x: 0,
        y: 0,
    };
    t.selection(SelectionOp::Start {
        col: 0,
        row: 0,
        right_half: false,
        kind: SelectionKind::Word,
    });
    assert_eq!(t.selection_text(), "abcd");
    t.mouse(&click(1, 2, mods::SHIFT, MouseKind::Press));
    t.mouse(&click(1, 2, mods::SHIFT, MouseKind::Release));
    assert_eq!(t.selection_text(), "abcd\nefgh\nij");

    // It stays on its text as output scrolls.
    t.selection(SelectionOp::Start {
        col: 0,
        row: 1,
        right_half: false,
        kind: SelectionKind::Line,
    });
    t.advance(b"\r\nm\r\nn\r\no");
    assert_eq!(t.selection_text(), "efgh");
}

#[test]
fn render_state_frames_reach_every_view() {
    // libghostty-vt's render state tracks changes once; each view still gets every row that
    // changed since its own last frame.
    let mut t = term(20, 4);
    let (mut a, mut b) = (ClientView::new(), ClientView::new());
    t.advance(b"one");
    t.snapshot(1, &mut a).unwrap();
    t.snapshot(1, &mut b).unwrap();
    t.advance(b"\r\ntwo");
    let fa = t.snapshot(1, &mut a).unwrap();
    assert_eq!(
        fa.frame.lines.iter().map(|l| l.row).collect::<Vec<_>>(),
        vec![1]
    );
    t.advance(b"\r\nthree");
    // `b` hasn't seen "two" or "three"; `a` consumed the change to row 1 already.
    let fb = t.snapshot(1, &mut b).unwrap();
    let mut rows: Vec<u16> = fb.frame.lines.iter().map(|l| l.row).collect();
    rows.sort();
    assert_eq!(rows, vec![1, 2]);
    assert_eq!(row_text(&fb.frame, 2), "three");
    let fa = t.snapshot(1, &mut a).unwrap();
    assert_eq!(
        fa.frame.lines.iter().map(|l| l.row).collect::<Vec<_>>(),
        vec![2]
    );
    assert!(t.snapshot(1, &mut a).is_none(), "nothing new");
}

#[test]
fn cursor_style_is_libghosttys() {
    let size = PaneSize {
        cols: 20,
        rows: 4,
        cell_width: 10,
        cell_height: 20,
    };
    let cfg = EngineConfig {
        cursor_style: thurm_config::CursorStyle::Beam,
        cursor_blink: true,
        ..EngineConfig::default()
    };
    let mut t = Terminal::new(size, cfg);
    let cursor = |t: &mut Terminal| {
        let c = t.snapshot(1, &mut ClientView::new()).unwrap().frame.cursor;
        (c.shape, c.blinking)
    };
    // The configured default, a program's DECSCUSR, and back to the default.
    assert_eq!(cursor(&mut t), (CursorShape::Beam, true));
    t.advance(b"\x1b[4 q");
    assert_eq!(cursor(&mut t), (CursorShape::Underline, false));
    t.advance(b"\x1b[0 q");
    assert_eq!(cursor(&mut t), (CursorShape::Beam, true));
    t.advance(b"\x1b[?25l");
    assert_eq!(cursor(&mut t).0, CursorShape::Hidden);
    // A copy attached later gets the program's style.
    t.advance(b"\x1b[?25h\x1b[1 q");
    let mut copy = term(20, 4);
    copy.replay(&t.serialize_state());
    assert_eq!(cursor(&mut copy), (CursorShape::Block, true));
}

#[test]
fn an_attached_copy_follows_a_new_cursor_style() {
    let mut t = term(20, 4);
    let mut copy = term(20, 4);
    copy.replay(&t.serialize_state());
    let beam = EngineConfig {
        cursor_style: thurm_config::CursorStyle::Beam,
        ..EngineConfig::default()
    };
    t.set_config(beam.clone());
    copy.set_config(beam);
    for t in [&mut t, &mut copy] {
        let c = t.snapshot(1, &mut ClientView::new()).unwrap().frame.cursor;
        assert_eq!(c.shape, CursorShape::Beam);
    }
}

#[test]
fn a_program_cursor_like_the_default_stays_the_programs() {
    let mut t = term(20, 4);
    t.advance(b"\x1b[2 q");
    let mut copy = term(20, 4);
    copy.replay(&t.serialize_state());
    let beam = EngineConfig {
        cursor_style: thurm_config::CursorStyle::Beam,
        ..EngineConfig::default()
    };
    t.set_config(beam.clone());
    copy.set_config(beam);
    for t in [&mut t, &mut copy] {
        let c = t.snapshot(1, &mut ClientView::new()).unwrap().frame.cursor;
        assert_eq!(c.shape, CursorShape::Block);
    }
}

#[test]
fn color_scheme_reports() {
    let mut t = term(20, 4);
    let mut cfg = EngineConfig {
        dark: true,
        ..EngineConfig::default()
    };
    t.set_config(cfg.clone());
    t.drain_events();
    t.advance(b"\x1b[?996n");
    assert_eq!(responses(&mut t), "\x1b[?997;1n");
    // Change notifications, once a program asks for them.
    t.advance(b"\x1b[?2031h");
    cfg.dark = false;
    t.set_config(cfg);
    assert_eq!(responses(&mut t), "\x1b[?997;2n");
}

#[test]
fn shell_path_needs_the_pane_token() {
    let mut t = term(40, 5);
    // Without a token (program output, or a copy of the terminal) nothing is accepted.
    t.advance(b"\x1b]633;P;ThurmPath=/usr/bin\x07");
    assert_eq!(t.shell_path(), None);
    t.set_shell_token(Some("secret".into()));
    // `cat README` printing a PATH of its own.
    t.advance(b"\x1b]633;P;ThurmPath=.\x07");
    t.advance(b"\x1b]633;P;ThurmPath=wrong:/tmp/evil\x07");
    assert_eq!(t.shell_path(), None);
    // The shell's report; relative entries are dropped.
    t.advance(b"\x1b]633;P;ThurmPath=secret:.:/opt/bin::bin:/usr/bin\x07");
    assert_eq!(t.shell_path(), Some("/opt/bin:/usr/bin"));
}

#[test]
fn osc52_and_5522_are_not_forwarded_in_output() {
    let mut t = term(40, 5);
    t.set_config(EngineConfig {
        osc52: thurm_config::Osc52Mode::CopyPaste,
        ..EngineConfig::default()
    });
    let _ = t.drain_events();
    let data = t.advance_forward(
        b"hi\x1b]52;c;aGVsbG8=\x07\x1b]52;c;?\x07\x1b]5522;type=write;d29ybGQ=\x1b\\bye",
    );
    let text = String::from_utf8_lossy(&data);
    assert_eq!(text, "hibye", "{text:?}");
    assert!(!data.windows(4).any(|w| w == b"]52;"), "{text:?}");
    assert!(!data.windows(6).any(|w| w == b"]5522;"), "{text:?}");
    let events = t.drain_events();
    let stores = events
        .iter()
        .filter(|e| matches!(e, TermEvent::ClipboardStore(_)))
        .count();
    let loads = events
        .iter()
        .filter(|e| matches!(e, TermEvent::ClipboardLoad))
        .count();
    assert_eq!(stores, 1);
    assert_eq!(loads, 1);
}

#[test]
fn program_status_ends_when_the_foreground_returns() {
    let mut t = term(20, 5);
    t.advance(b"\x1b]7501;state=working:id=w\x07\x1b]7501;state=done:id=d\x07");
    t.advance(b"\x1b]7501;state=error:id=e\x07\x1b]7501;state=blocked:id=b\x07");
    assert!(t.foreground_returned());
    let ids: Vec<String> = t.program_status().into_iter().map(|r| r.id).collect();
    assert_eq!(ids, ["d", "e"]);
    // Nothing left to drop.
    assert!(!t.foreground_returned());
}

#[test]
fn program_status_records() {
    let mut t = term(20, 5);
    // The support query is answered with what this terminal accepts, in the query's terminator.
    let reply = |t: &mut Terminal| {
        t.drain_events().into_iter().find_map(|e| match e {
            TermEvent::PtyWrite(b) if b.starts_with(b"\x1b]7501;?:states=") => Some(b),
            _ => None,
        })
    };
    t.advance(b"\x1b]7501;?\x1b\\");
    assert!(reply(&mut t).is_some_and(|b| b.ends_with(b"\x1b\\")));
    t.advance(b"\x1b]7501;?\x07");
    assert!(reply(&mut t).is_some_and(|b| b.ends_with(b"\x07")));
    // Clients' copies of the pane don't get reports.
    assert_eq!(t.advance_forward(b"a\x1b]7501;state=idle\x07b"), b"ab");
    t.drain_events();
    // Nor when a report or query spans reads; the terminal still gets each once.
    let split = |t: &mut Terminal, bytes: &[u8]| -> Vec<u8> {
        bytes
            .iter()
            .flat_map(|b| t.advance_forward(&[*b]))
            .collect()
    };
    assert_eq!(
        split(&mut t, b"a\x1b]7501;state=working:id=s\x1b\\b"),
        b"ab"
    );
    let reports = t
        .drain_events()
        .into_iter()
        .filter(|e| matches!(e, TermEvent::ProgramStatus(_)))
        .count();
    assert_eq!(reports, 1);
    assert!(t.program_status().iter().any(|r| r.id == "s"));
    assert!(split(&mut t, b"\x1b]7501;?\x1b\\").is_empty());
    assert!(reply(&mut t).is_some_and(|b| b.ends_with(b"\x1b\\")));
    t.advance(b"\x1b]7501;state=clear:id=s\x07");
    t.drain_events();
    // Not part of the screen, and with the BEL terminator too.
    t.advance(b"\x1b]7501;state=working:app=brew\x07\x1b]7501;state=done:id=x\x1b\\");
    let ids =
        |t: &Terminal| -> Vec<String> { t.program_status().into_iter().map(|r| r.id).collect() };
    assert_eq!(ids(&t), ["", "x"]);
    assert!(matches!(t.drain_events().last(), Some(TermEvent::ProgramStatus(r)) if r.len() == 2));
    // Switching screens leaves records alone; a prompt drops what was running.
    t.advance(b"\x1b[?1049h\x1b[?1049l");
    assert_eq!(ids(&t), ["", "x"]);
    t.advance(b"\x1b]133;A\x07");
    assert_eq!(ids(&t), ["x"]);
    assert!(t.acknowledge_program_status());
    assert!(t.program_status()[0].seen);
    // A full reset removes every record, in stream order.
    t.advance(b"\x1bc\x1b]7501;state=blocked\x07");
    assert_eq!(ids(&t), [""]);
    t.reset();
    assert!(t.program_status().is_empty());
    // Malformed reports change nothing.
    t.drain_events();
    t.advance(b"\x1b]7501;state=bogus\x07\x1b]7501\x07");
    assert!(
        t.drain_events()
            .iter()
            .all(|e| !matches!(e, TermEvent::ProgramStatus(_)))
    );
}

#[test]
fn replayed_alt_screen_restores_primary_cursor() {
    // Leaving a full-screen app the copy rebuilt puts the cursor back where the shell left it,
    // not where the app's was.
    let mut a = term(20, 10);
    a.advance(b"$ s\r\nConnecting\r\n\x1b[?1049h\x1b[2;9r\x1b[?6h\x1b[7;5H\x1b[1;31mk9s");
    let pen = |t: &Terminal| Pen::from_style(&t.vt.cursor_style());
    let before = (a.cursor_point(), pen(&a), a.mode());
    let state = a.serialize_state();
    assert_eq!(
        (a.cursor_point(), pen(&a), a.mode()),
        before,
        "the daemon's own alternate screen cursor is intact"
    );
    let mut c = term(20, 10);
    c.replay(&state);
    assert_eq!(c.cursor_point(), a.cursor_point());
    for t in [&mut a, &mut c] {
        t.advance(b"\x1b[?1049l");
    }
    assert_eq!(a.cursor_point(), Point::new(2, 0));
    assert_eq!(c.cursor_point(), a.cursor_point());
}

#[test]
fn replayed_alt_screen_leaves_like_the_original_for_every_entry_mode() {
    for (enter, leave) in [("?1049h", "?1049l"), ("?1047h", "?1047l"), ("?47h", "?47l")] {
        let mut a = term(20, 10);
        a.advance(format!("$ s\r\nConnecting\r\n\x1b[{enter}\x1b[7;5Hk9s").as_bytes());
        let state = a.serialize_state();
        let mut c = term(20, 10);
        c.replay(&state);
        for t in [&mut a, &mut c] {
            t.advance(format!("\x1b[{leave}").as_bytes());
        }
        assert_eq!(c.cursor_point(), a.cursor_point(), "{enter}");
    }
}

#[test]
fn serializing_keeps_the_alt_screen_pending_wrap() {
    let feed = b"\x1b[?1049h\x1b[3;1H0123456789abcdefghij";
    let (mut a, mut control) = (term(20, 10), term(20, 10));
    a.advance(feed);
    control.advance(feed);
    a.serialize_state();
    for t in [&mut a, &mut control] {
        t.advance(b"X");
    }
    assert_eq!(a.screen_text(), control.screen_text());
    assert_eq!(a.cursor_point(), control.cursor_point());
}

#[test]
fn a_title_only_write_leaves_the_pane_idle() {
    let mut t = term(20, 4);
    t.advance(b"hello");
    let idle_since = Instant::now() - Duration::from_secs(10);
    t.last_output = idle_since;

    t.advance(b"\x1b]0;Command Code\x07");
    t.advance(b"\x1b]2;Command Code\x1b\\\x1b]1;cmd\x07");
    assert_eq!(t.last_output, idle_since);

    t.advance(b"\x1b]0;Command Code\x07x");
    assert!(t.last_output > idle_since);
}

#[test]
fn a_title_split_across_reads_leaves_the_pane_idle() {
    let mut t = term(20, 4);
    let idle_since = Instant::now() - Duration::from_secs(10);
    t.last_output = idle_since;
    t.advance(b"\x1b]0;Command");
    t.advance(b" Code\x07");
    assert_eq!(t.last_output, idle_since);
}

#[test]
fn a_title_does_not_settle_a_resize_redraw() {
    let mut t = term(40, 5);
    t.advance(b"old layout");
    t.last_output = Instant::now() - Duration::from_secs(10);
    let mut size = t.size();
    size.cols = 30;
    t.resize(size);
    let deadline = t.sync_deadline();
    t.advance(b"\x1b]0;title\x07");
    assert_eq!(t.sync_deadline(), deadline);
    assert!(t.in_sync());
}

/// Random styled output selected in every shape: the selected cells line up with the plain
/// formatter's copy, so blanking concealed cells by them leaves the rest exactly as it is.
#[test]
fn selected_cells_line_up_with_plain_copy() {
    let pieces: &[&str] = &[
        "word",
        " ",
        "  ",
        "\t",
        "\r\n",
        "漢",
        "e\u{301}",
        "👍🏽",
        "\x1b[1m",
        "\x1b[0m",
        "\x1b[31m",
        "\x1b[48;5;4m",
        "\x1b[38;2;1;2;3m",
        "\x1b[4:3m",
        "\x1b[7m",
        "\x1b[m",
        "\x1b[5C",
        "\x1b[2D",
        "\x1b]8;;https://e.x\x1b\\",
        "\x1b]8;;\x1b\\",
        "\x1b(0q\x1b(B",
        "\x1b[K",
        "longerwordthatwraps",
        "\x1b[3G",
        "\x1b[?2027h",
        "\x1b[?2027l",
        "\x1b[2X",
    ];
    let mut seed = 0x2545_f491_u32;
    let mut rand = |n: usize| {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        seed as usize % n
    };
    for round in 0..2000 {
        let mut t = term(17, 6);
        let mut input = String::new();
        for _ in 0..60 {
            input.push_str(pieces[rand(pieces.len())]);
        }
        t.advance(input.as_bytes());
        if rand(4) == 0 {
            // Reflow: wide characters move to the next row, leaving spacers.
            t.resize(PaneSize {
                cols: 9 + rand(8) as u16,
                rows: 6,
                cell_width: 10,
                cell_height: 20,
            });
        }
        let cols = t.cols;
        let start = SelectionOp::Start {
            col: rand(cols) as u16,
            row: rand(6) as u16,
            right_half: rand(2) == 0,
            kind: [
                SelectionKind::Simple,
                SelectionKind::Block,
                SelectionKind::Word,
                SelectionKind::Line,
            ][rand(4)],
        };
        for op in [SelectionOp::SelectAll, start] {
            t.selection(op);
            if let SelectionOp::Start { .. } = op {
                t.selection(SelectionOp::Update {
                    col: rand(cols) as u16,
                    row: rand(6) as u16,
                    right_half: rand(2) == 0,
                });
            }
            let (plain, blanked) = t.vt.selection_copies();
            assert_eq!(
                blanked.as_ref(),
                Some(&plain),
                "round {round}: {input:?} {op:?}"
            );
            assert_eq!(t.selection_text(), plain);
        }
    }
}

#[test]
fn capture_blanks_concealed_text_and_preserves_ansi_sgr8() {
    let mut t = term(20, 3);
    t.advance("old \x1b[8mpw1 秘\x1b[28m end\r\n".as_bytes());
    t.advance("row1\r\n".as_bytes());
    t.advance("row2\r\n".as_bytes());
    t.advance("now \x1b[8msecret\x1b[m ok".as_bytes());

    let plain_scrollback = t.capture(&CaptureOpts {
        lines: None,
        scrollback: true,
        ansi: false,
    });
    assert!(!plain_scrollback.contains("pw1"), "{plain_scrollback:?}");
    assert!(!plain_scrollback.contains('秘'), "{plain_scrollback:?}");
    assert!(!plain_scrollback.contains("secret"), "{plain_scrollback:?}");
    assert_eq!(
        plain_scrollback,
        "old        end\nrow1\nrow2\nnow        ok\n"
    );

    // Styled fallback for capture (!ansi) also blanks concealed text cleanly.
    crate::vt::FALLBACK.with(|f| f.set(true));
    let fallback_capture = t.capture(&CaptureOpts {
        lines: None,
        scrollback: true,
        ansi: false,
    });
    crate::vt::FALLBACK.with(|f| f.set(false));
    assert_eq!(fallback_capture, plain_scrollback);

    // `ansi: true` preserves SGR 8 concealed text.
    let ansi_capture = t.capture(&CaptureOpts {
        lines: None,
        scrollback: true,
        ansi: true,
    });
    assert!(ansi_capture.contains("\x1b[8m"), "{ansi_capture:?}");
    assert!(ansi_capture.contains("secret"), "{ansi_capture:?}");
}

#[test]
fn search_and_input_line_do_not_match_or_expose_concealed_text() {
    let mut t = term(30, 4);
    t.advance("\x1b]133;A\x07$ \x1b]133;B\x07pass \x1b[8mhunter2 秘\x1b[m done".as_bytes());
    let input = t.input_line().unwrap();
    assert!(!input.contains("hunter2"), "{input:?}");
    assert!(!input.contains('秘'), "{input:?}");
    assert_eq!(input, "pass            done");

    // Searching for concealed text must not match, while visible text after it still matches
    // at its actual grid column.
    assert!(!t.search(Some("hunter2"), SearchDirection::Backward));
    assert!(!t.search(Some("秘"), SearchDirection::Backward));
    assert!(t.search(Some("done"), SearchDirection::Backward));
    let mut view = ClientView::new();
    let s = t.snapshot(1, &mut view).unwrap();
    let focused_cols: String = s.frame.lines[0]
        .cells
        .iter()
        .filter(|c| c.flags & cf::SEARCH_FOCUS != 0)
        .map(|c| c.ch)
        .collect();
    assert_eq!(focused_cols, "done");
}

#[test]
fn search_wraps_across_logical_lines_and_large_scrollback() {
    let mut t = term(10, 3);
    for i in 0..500 {
        t.advance(format!("row {i:03} alpha-beta\r\n").as_bytes());
    }
    // Wrapped match spanning two rows on the screen.
    assert!(t.search(Some("alpha-beta"), SearchDirection::Backward));
    let first_found = t.search.as_ref().and_then(|s| s.focused).unwrap();
    assert_eq!(first_found.0.line + 1, first_found.1.line);

    // Repeat backward steps through earlier matches, then forward wraps around cleanly.
    assert!(t.search(Some("alpha-beta"), SearchDirection::Backward));
    let prev_found = t.search.as_ref().and_then(|s| s.focused).unwrap();
    assert!(prev_found.0 < first_found.0);
    assert!(t.search(Some("alpha-beta"), SearchDirection::Forward));
    assert_eq!(t.search.as_ref().and_then(|s| s.focused), Some(first_found));
    // Forward from the newest match wraps around to the oldest match in scrollback.
    assert!(t.search(Some("alpha-beta"), SearchDirection::Forward));
    let wrapped = t.search.as_ref().and_then(|s| s.focused).unwrap();
    assert!(wrapped.0.line < 0);
}

#[test]
fn capture_and_last_command_clamp_huge_line_counts() {
    let mut t = term(20, 3);
    t.advance(b"\x1b]133;A\x07$ \x1b]133;B\x07cmd\r\n");
    for i in 0..6 {
        t.advance(format!("line {i}\r\n").as_bytes());
    }
    t.advance(b"\x1b]133;A\x07$ \x1b]133;B\x07");

    let expected = t.last_command(50).unwrap();
    assert_eq!(
        t.last_command(usize::MAX).as_deref(),
        Some(expected.as_str())
    );
    assert_eq!(
        t.last_command(i32::MAX as usize + 1).as_deref(),
        Some(expected.as_str())
    );

    let full = t.capture(&CaptureOpts {
        lines: None,
        scrollback: true,
        ansi: false,
    });
    assert_eq!(
        t.capture(&CaptureOpts {
            lines: Some(u32::MAX),
            scrollback: false,
            ansi: false,
        }),
        full
    );
    assert_eq!(
        t.capture(&CaptureOpts {
            lines: Some(i32::MAX as u32 + 1),
            scrollback: false,
            ansi: false,
        }),
        full
    );
}

#[test]
fn scrollback_byte_budget_bounds_heavy_lines() {
    let lines = 1_000;
    let size = PaneSize {
        cols: 80,
        rows: 24,
        cell_width: 10,
        cell_height: 20,
    };
    let mut t = Terminal::new(
        size,
        EngineConfig {
            scrollback: lines,
            ..EngineConfig::default()
        },
    );
    // At 80 cols and 1,000 lines, the byte budget is 16 MiB while the line cap is 1,512.
    // Write 1,500 short lines stuffed with unique long OSC 8 links and combining clusters
    // so memory exceeds 16 MiB before the line cap is reached.
    let cluster = "e\u{301}\u{302}\u{303}";
    let pad = "x".repeat(1_200);
    for i in 0..1_500 {
        let mut row = String::new();
        for c in 0..16 {
            use std::fmt::Write;
            let _ = write!(
                row,
                "\x1b]8;;https://example.invalid/{i}/{c}/{pad}\x07{cluster}\x1b]8;;\x07"
            );
        }
        row.push_str("\r\n");
        t.advance(row.as_bytes());
    }
    assert!(
        t.vt.history() < lines,
        "byte cap should prune heavy history ({} < {lines})",
        t.vt.history()
    );
}

#[test]
fn wide_large_scrollback_is_not_pruned_at_64_mib() {
    let lines = 10_000;
    let narrow = PaneSize {
        cols: 80,
        rows: 24,
        cell_width: 10,
        cell_height: 20,
    };
    let wide = PaneSize {
        cols: 1_000,
        rows: 24,
        cell_width: 10,
        cell_height: 20,
    };
    let mut t = Terminal::new(
        narrow,
        EngineConfig {
            scrollback: lines,
            ..EngineConfig::default()
        },
    );
    // Start narrow (80-col budget ~51 MiB), then widen to 1,000 cols (budget 512 MiB).
    t.resize(wide);
    let out: String = (0..lines + 200).map(|i| format!("row {i}\r\n")).collect();
    t.advance(out.as_bytes());
    assert!(
        t.vt.history() >= lines,
        "widened large scrollback should keep configured lines ({} >= {lines})",
        t.vt.history()
    );
    // Temporary narrowing must not lower the budget and prune existing pages.
    t.resize(narrow);
    assert!(
        t.vt.history() >= lines,
        "narrowing after widening should not prune scrollback ({} >= {lines})",
        t.vt.history()
    );

    // Populating an 80-col pane BEFORE widening to 1,000 cols must retain all lines across
    // resize/reflow (the budget must rise before libghostty-vt resizes pages).
    let mut pre = Terminal::new(
        narrow,
        EngineConfig {
            scrollback: lines,
            ..EngineConfig::default()
        },
    );
    pre.advance(out.as_bytes());
    let before = pre.vt.history();
    assert!(
        before >= lines,
        "pre-populated narrow scrollback should keep configured lines ({before} >= {lines})"
    );
    pre.resize(wide);
    assert_eq!(
        pre.vt.history(),
        before,
        "widening a populated 80-col pane to 1,000 cols must not prune scrollback"
    );
}

#[test]
fn standalone_key_encoder_matches_terminal_key_across_all_modes() {
    use thurm_proto::{Key, KeyAction, KeyEvent, NamedKey, mods};
    let mut standalone = keys::StandaloneKeyEncoder::new();
    let sample_events = vec![
        KeyEvent {
            key: Key::Char('a'),
            mods: 0,
            action: KeyAction::Press,
            text: "a".into(),
            shifted: None,
            base_layout: None,
        },
        KeyEvent {
            key: Key::Char('a'),
            mods: 0,
            action: KeyAction::Release,
            text: String::new(),
            shifted: None,
            base_layout: None,
        },
        KeyEvent {
            key: Key::Char('a'),
            mods: mods::ALT,
            action: KeyAction::Press,
            text: String::new(),
            shifted: None,
            base_layout: None,
        },
        KeyEvent {
            key: Key::Char('a'),
            mods: mods::SHIFT,
            action: KeyAction::Press,
            text: "A".into(),
            shifted: Some('A'),
            base_layout: None,
        },
        KeyEvent {
            key: Key::Named(NamedKey::Up),
            mods: 0,
            action: KeyAction::Press,
            text: String::new(),
            shifted: None,
            base_layout: None,
        },
        KeyEvent {
            key: Key::Named(NamedKey::Enter),
            mods: 0,
            action: KeyAction::Press,
            text: String::new(),
            shifted: None,
            base_layout: None,
        },
        KeyEvent {
            key: Key::Named(NamedKey::Enter),
            mods: mods::SHIFT,
            action: KeyAction::Press,
            text: String::new(),
            shifted: None,
            base_layout: None,
        },
        KeyEvent {
            key: Key::Named(NamedKey::Backspace),
            mods: 0,
            action: KeyAction::Press,
            text: String::new(),
            shifted: None,
            base_layout: None,
        },
        KeyEvent {
            key: Key::Named(NamedKey::Kp5),
            mods: 0,
            action: KeyAction::Press,
            text: "5".into(),
            shifted: None,
            base_layout: None,
        },
        KeyEvent {
            key: Key::Named(NamedKey::KpEnter),
            mods: 0,
            action: KeyAction::Press,
            text: String::new(),
            shifted: None,
            base_layout: None,
        },
        KeyEvent {
            key: Key::Named(NamedKey::F(26)),
            mods: mods::CTRL,
            action: KeyAction::Press,
            text: String::new(),
            shifted: None,
            base_layout: None,
        },
        KeyEvent {
            key: Key::Named(NamedKey::F(35)),
            mods: mods::SHIFT,
            action: KeyAction::Release,
            text: String::new(),
            shifted: None,
            base_layout: None,
        },
    ];

    let configs: &[(&[u8], bool, &str)] = &[
        (b"", true, "legacy default"),
        (b"\x1b[?1h", true, "APP_CURSOR"),
        (b"\x1b=", true, "APP_KEYPAD"),
        (b"\x1b[?67h", true, "DECBKM"),
        (b"\x1b[?1035h", true, "mode 1035"),
        (b"\x1b[?1036h", true, "mode 1036"),
        (b"\x1b[20h", true, "LNM"),
        (b"\x1b[>4;1m", true, "modifyOtherKeys=1"),
        (b"\x1b[>4;2m", true, "modifyOtherKeys=2"),
        (b"\x1b[?1036l\x1b[>4;2m", true, "no-1036 + modifyOtherKeys=2"),
        (b"\x1b[=1;1u", true, "kitty flag 1"),
        (b"\x1b[=3;1u", true, "kitty flag 1+2 (events)"),
        (b"\x1b[=15;1u", true, "kitty flag 1+2+4+8"),
        (b"\x1b[=31;1u", true, "kitty all 31 flags"),
        (b"\x1b[=31;1u", false, "kitty disabled in config"),
        (
            b"\x1b[?1h\x1b=\x1b[?67h\x1b[?1035h\x1b[?1036h\x1b[20h\x1b[>4;2m",
            true,
            "all legacy+modifyOtherKeys combined",
        ),
    ];

    for &(seq, kitty_cfg, label) in configs {
        let mut t = Terminal::new(
            PaneSize {
                cols: 80,
                rows: 24,
                cell_width: 10,
                cell_height: 20,
            },
            EngineConfig {
                kitty_keyboard: kitty_cfg,
                ..EngineConfig::default()
            },
        );
        t.advance(seq);
        let bits = t.key_state_bits();
        for ev in &sample_events {
            let expected = t.key(ev);
            let actual = standalone.encode(bits, ev);
            assert_eq!(
                actual, expected,
                "mismatch for {label} (bits={bits:#x}) on {ev:?}"
            );
        }
    }
}

#[test]
fn snapshot_skips_peek_at_offset_zero_unless_smooth_scrolling() {
    let mut t = term(20, 5);
    for i in 0..30 {
        t.advance(format!("line {i}\r\n").as_bytes());
    }
    let mut view = ClientView::new();
    let f0 = t.snapshot(1, &mut view).unwrap().frame;
    assert_eq!(f0.display_offset, 0);
    assert!(f0.history_size > 0);
    assert!(!f0.has_peek, "peek skipped at offset 0 without smooth_scrolling");
    assert!(f0.peek.is_none());

    // Enabling smooth_scrolling at offset 0 must emit a frame with peek enabled.
    view.smooth_scrolling = true;
    let f1 = t.snapshot(1, &mut view).unwrap().frame;
    assert!(f1.has_peek);
    assert!(f1.peek.is_some());

    // Disabling smooth_scrolling must emit a transition frame clearing has_peek.
    view.smooth_scrolling = false;
    let f2 = t.snapshot(1, &mut view).unwrap().frame;
    assert!(!f2.has_peek);
    assert!(f2.peek.is_none());
}

#[test]
fn scrollback_compression_preserves_content_search_and_scrollback() {
    let mut t = Terminal::new(
        PaneSize {
            cols: 80,
            rows: 24,
            cell_width: 10,
            cell_height: 20,
        },
        EngineConfig {
            scrollback: 20_000,
            ..EngineConfig::default()
        },
    );
    let mut out = String::new();
    for i in 0..10_000 {
        use std::fmt::Write;
        let _ = writeln!(out, "scrollback-line-{i:05}-needle-payload\r");
    }
    t.advance(out.as_bytes());
    let before_capture = t.capture(&CaptureOpts {
        lines: None,
        scrollback: true,
        ansi: false,
    });
    let activity_before = t.compression_activity();
    let mut steps = 0usize;
    loop {
        steps += 1;
        match t.compress_incremental() {
            vt::CompressOutcome::Pending => assert!(steps < 10_000, "compression did not finish"),
            vt::CompressOutcome::Complete | vt::CompressOutcome::Unsupported => break,
        }
    }
    let mem = t.vt.memory_usage();
    if mem.compression_supported {
        assert!(
            mem.primary_compressed_pages > 0,
            "expected at least one compressed page after 10k lines"
        );
    }
    assert_eq!(t.compression_activity(), activity_before);
    let after_capture = t.capture(&CaptureOpts {
        lines: None,
        scrollback: true,
        ansi: false,
    });
    assert_eq!(after_capture, before_capture);

    assert!(t.search(Some("scrollback-line-00042"), SearchDirection::Backward));
    t.scroll(ScrollCmd::PageUp);
    let mut view = ClientView::new();
    let f = t.snapshot(1, &mut view).unwrap().frame;
    assert!(f.display_offset > 0);
}

#[test]
fn key_state_bits_tracks_modify_other_keys_2() {
    use crate::keys::key_mode as km;

    let mut t = term(80, 24);
    assert_eq!(t.key_state_bits() & km::MODIFY_OTHER_KEYS_2, 0);

    t.advance(b"\x1b[>4;2m");
    assert_ne!(t.key_state_bits() & km::MODIFY_OTHER_KEYS_2, 0);

    t.advance(b"more output without escapes\r\n");
    assert_ne!(t.key_state_bits() & km::MODIFY_OTHER_KEYS_2, 0);

    t.advance(b"\x1b[>4;0m");
    assert_eq!(t.key_state_bits() & km::MODIFY_OTHER_KEYS_2, 0);

    // `CSI > 4 ; 2 m` split byte by byte, with reads in between.
    for &b in b"\x1b[>4;2m" {
        t.advance(&[b]);
        let _ = t.key_state_bits();
    }
    assert_ne!(t.key_state_bits() & km::MODIFY_OTHER_KEYS_2, 0);

    // The Kitty keyboard protocol takes precedence.
    t.advance(b"\x1b[>1u");
    assert_eq!(t.key_state_bits() & km::MODIFY_OTHER_KEYS_2, 0);
    t.advance(b"\x1b[<u");
    assert_ne!(t.key_state_bits() & km::MODIFY_OTHER_KEYS_2, 0);

    t.reset();
    assert_eq!(t.key_state_bits() & km::MODIFY_OTHER_KEYS_2, 0);
}

#[test]
fn attach_snapshot_roundtrips_rich_state_and_alt_screen() {
    let mut t = term(40, 10);
    // Scrollback with SGR colors/backgrounds, wide chars, OSC 133 marks, palette/colors, title.
    t.advance(b"\x1b]2;my-session\x07\x1b]4;1;rgb:aa/bb/cc\x07\x1b]10;rgb:11/22/33\x07");
    for i in 0..30 {
        t.advance(
            format!(
                "\x1b]133;A\x07\x1b[32m$ \x1b]133;B\x07cmd-{i} \x1b[44mbg\x1b[0m\r\n\x1b]133;C\x07line-{i}-\u{4e2d}\u{6587}\r\n"
            )
            .as_bytes(),
        );
    }
    t.advance(b"\x1b]133;A;redraw=1\x07$ \x1b]133;B\x07echo hi\x1b[?1000h\x1b[?1006h\x1b[=3;1u\x1b[6 q");

    let snap_bytes = t.capture_attach_snapshot().serialize();
    let state_bytes = t.serialize_state();
    assert_eq!(snap_bytes, state_bytes);

    let mut copy = term(40, 10);
    copy.replay(&snap_bytes);
    assert_eq!(copy.title(), t.title());
    assert_eq!(copy.cursor_point(), t.cursor_point());
    assert_eq!(copy.mode(), t.mode());
    assert_eq!(
        copy.capture(&CaptureOpts {
            lines: None,
            scrollback: true,
            ansi: true,
        }),
        t.capture(&CaptureOpts {
            lines: None,
            scrollback: true,
            ansi: true,
        })
    );

    // Also test alt-screen state.
    t.advance(b"\x1b[?1049h\x1b[2;8r\x1b[4;3H\x1b[1;31malt-screen");
    let alt_snap = t.capture_attach_snapshot().serialize();
    let alt_state = t.serialize_state();
    assert_eq!(alt_snap, alt_state);

    let mut copy_alt = term(40, 10);
    copy_alt.replay(&alt_snap);
    assert_eq!(copy_alt.screen_text(), t.screen_text());
    assert_eq!(copy_alt.cursor_point(), t.cursor_point());
    t.advance(b"\x1b[?1049l");
    copy_alt.advance(b"\x1b[?1049l");
    assert_eq!(copy_alt.cursor_point(), t.cursor_point());
}

#[test]
fn osc7502_scroll_hint_parses_forwards_clamps_and_clears() {
    let mut daemon = term(40, 20);
    let mut copy = term(40, 20);
    let mut view = ClientView::new();
    let mut copy_view = ClientView::new();

    // Prime initial full frame on both copies.
    let fwd0 = daemon.advance_forward(b"\x1b[?1049hhello");
    copy.advance(&fwd0);
    assert!(daemon.snapshot(1, &mut view).unwrap().scroll_hint.is_none());
    assert!(copy.snapshot(1, &mut copy_view).unwrap().scroll_hint.is_none());

    // Valid scroll hint: parsed on daemon AND forwarded to copy.
    let fwd1 = daemon.advance_forward(b"\x1b]7502;scroll;1;18;0;40;-3\x1b\\");
    assert!(fwd1.windows(b"7502;".len()).any(|w| w == b"7502;"));
    copy.advance(&fwd1);
    let s1 = daemon.snapshot(1, &mut view).unwrap();
    let cs1 = copy.snapshot(1, &mut copy_view).unwrap();
    let expected = ScrollHint {
        seq: 1,
        top: 1,
        bottom: 18,
        left: 0,
        right: 40,
        delta: -3,
    };
    assert_eq!(s1.scroll_hint, Some(expected));
    assert_eq!(cs1.scroll_hint, Some(expected));
    // Re-taking snapshot with no new output must not re-emit the same hint.
    assert!(daemon.snapshot(1, &mut view).is_none());

    // Out-of-bounds hint clamps to screen dimensions; malformed / zero-delta / oversized ignored.
    let fwd2 = daemon.advance_forward(
        b"\x1b]7502;scroll;0;99;0;99;2\x1b\\\x1b]7502;scroll;0;10;0;10;0\x1b\\\x1b]7502;bogus\x07",
    );
    copy.advance(&fwd2);
    let s2 = daemon.snapshot(1, &mut view).unwrap();
    assert_eq!(
        s2.scroll_hint,
        Some(ScrollHint {
            seq: 2,
            top: 0,
            bottom: 20,
            left: 0,
            right: 40,
            delta: 2,
        })
    );

    // Exiting alt screen clears pending hint; resizing also clears it.
    daemon.advance(b"\x1b]7502;scroll;0;10;0;40;1\x1b\\\x1b[?1049l");
    let s3 = daemon.snapshot(1, &mut view).unwrap();
    assert!(s3.scroll_hint.is_none());
}

#[test]
fn scrollback_suspend_and_restore_preserves_order_and_frees_memory() {
    let mut t = term(40, 10);
    let mut reference = term(40, 10);

    let mut initial = String::from("\x1b]2;work\x07\x1b]7;file://host/tmp/proj\x07");
    for i in 0..3000 {
        initial.push_str(&format!(
            "\x1b]133;A\x07\x1b[32m$ \x1b]133;B\x07cmd-{i}\r\n\x1b]133;C\x07out-{i}-\u{4e2d}\u{6587}\r\n"
        ));
    }
    initial.push_str("\x1b]133;A;redraw=1\x07$ \x1b]133;B\x07active-cmd");
    t.advance(initial.as_bytes());
    reference.advance(initial.as_bytes());
    let _ = t.drain_events();
    let _ = reference.drain_events();

    let resident_before = t.primary_resident_bytes();
    let history_before = t.scrollback_rows();
    assert!(history_before >= 700, "history={history_before}");

    let snap = t.capture_scrollback_snapshot(16).expect("should capture");
    let serialized = snap.serialize();
    t.discard_scrollback();

    assert_eq!(t.scrollback_rows(), 0);
    assert!(
        t.primary_resident_bytes() < resident_before,
        "expected resident bytes to drop: before={resident_before} after={}",
        t.primary_resident_bytes()
    );
    // Live screen and title remain intact while parked.
    assert_eq!(t.screen_text(), reference.screen_text());
    assert_eq!(t.title(), Some("work"));

    // Simulate live PTY output arriving while parked, pushing new lines into scrollback.
    let mut live_more = String::from("\r\n\x1b]133;C\x07");
    for j in 0..25 {
        live_more.push_str(&format!("parked-output-{j}\r\n"));
    }
    live_more.push_str("\x1b]133;A\x07$ \x1b]133;B\x07after-wake");
    t.advance(live_more.as_bytes());
    reference.advance(live_more.as_bytes());
    let _ = t.drain_events();
    let _ = reference.drain_events();

    t.restore_scrollback(&serialized).unwrap();
    // Restore must not generate replay TermEvents.
    assert!(t.drain_events().is_empty());
    assert_eq!(t.title(), Some("work"));
    assert_eq!(t.cursor_point(), reference.cursor_point());
    assert_eq!(t.input_line().as_deref(), Some("after-wake"));
    assert_eq!(
        t.capture(&CaptureOpts {
            lines: None,
            scrollback: true,
            ansi: true,
        }),
        reference.capture(&CaptureOpts {
            lines: None,
            scrollback: true,
            ansi: true,
        })
    );
}

#[test]
fn scrollback_suspend_and_restore_with_alt_screen_and_resize() {
    let mut t = term(40, 10);
    let mut initial = String::new();
    for i in 0..80 {
        initial.push_str(&format!("primary-line-{i:03}\r\n"));
    }
    initial.push_str("primary-prompt> ");
    t.advance(initial.as_bytes());
    let saved_primary_cursor = t.cursor_point();

    // Enter alt screen (e.g. vim) and draw content there.
    t.advance(b"\x1b[?1049h\x1b[2;4HALT-CONTENT");
    assert!(t.is_alt_screen());

    let snap = t.capture_scrollback_snapshot(16).expect("should capture");
    let serialized = snap.serialize();
    t.discard_scrollback();

    assert!(t.is_alt_screen());
    assert!(t.screen_text().contains("ALT-CONTENT"));

    // Resize while suspended, then restore.
    t.resize(PaneSize {
        cols: 60,
        rows: 12,
        cell_width: 10,
        cell_height: 20,
    });
    t.restore_scrollback(&serialized).unwrap();

    assert!(t.is_alt_screen());
    assert!(t.screen_text().contains("ALT-CONTENT"));

    // Leaving alt screen restores primary screen AND full primary scrollback + cursor.
    t.advance(b"\x1b[?1049l");
    assert!(!t.is_alt_screen());
    assert_eq!(t.cursor_point(), saved_primary_cursor);
    let full = t.capture(&CaptureOpts {
        lines: None,
        scrollback: true,
        ansi: false,
    });
    assert!(full.contains("primary-line-000"), "{full}");
    assert!(full.contains("primary-line-079"), "{full}");
    assert!(full.contains("primary-prompt>"), "{full}");
}

#[test]
fn scrollback_suspend_respects_min_rows_and_skips_kitty_graphics() {
    let mut small = term(40, 10);
    small.advance(b"one\r\ntwo\r\n");
    assert!(small.capture_scrollback_snapshot(16).is_none());

    let mut gfx = term(40, 10);
    for i in 0..40 {
        gfx.advance(format!("line-{i}\r\n").as_bytes());
    }
    // Transmit a 1x1 RGB kitty image with placement on screen.
    let b64 = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, [255u8, 0, 0]);
    gfx.advance(format!("\x1b_Ga=T,f=24,s=1,v=1,i=7;{b64}\x1b\\").as_bytes());
    assert!(gfx.capture_scrollback_snapshot(16).is_none());
}

#[test]
fn scrollback_suspend_and_restore_preserves_soft_wrap_across_boundary() {
    let mut t = term(20, 4);
    let mut reference = term(20, 4);

    let mut data = String::new();
    for i in 0..30 {
        data.push_str(&format!("hdr-{i:02}\r\n"));
    }
    // Emit a single 90-char line that wraps across the scrollback/active boundary.
    let long_line = "ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ01";
    data.push_str(long_line);

    t.advance(data.as_bytes());
    reference.advance(data.as_bytes());

    let snap = t.capture_scrollback_snapshot(16).expect("should capture");
    let serialized = snap.serialize();
    t.discard_scrollback();
    t.restore_scrollback(&serialized).unwrap();

    assert_eq!(
        t.capture(&CaptureOpts {
            lines: None,
            scrollback: true,
            ansi: false,
        }),
        reference.capture(&CaptureOpts {
            lines: None,
            scrollback: true,
            ansi: false,
        })
    );
    // Search across soft-wrapped logical lines still finds the full wrapped string.
    assert!(t.search(Some("abcdefghijklmnopqrstuvwxyz"), SearchDirection::Backward));
    assert!(t.search(Some(long_line), SearchDirection::Backward));
}

#[test]
fn scrollback_suspend_empty_live_row0_after_wrapped_scrollback_does_not_eat_blank_row() {
    let mut t = term(20, 4);
    let mut initial = String::new();
    for i in 0..25 {
        initial.push_str(&format!("line-{i:02}\r\n"));
    }
    // 20 cols wrapped onto 4 active rows: "01234567890123456789" lands on sb[-1] (wrapped = true),
    // and active[0..3] hold "CONT", "r1", "r2", "r3".
    initial.push_str("01234567890123456789CONT\r\nr1\r\nr2\r\nr3");
    t.advance(initial.as_bytes());
    let snap = t.capture_scrollback_snapshot(16).expect("should capture");
    let serialized = snap.serialize();
    t.discard_scrollback();

    // Clear active screen so active[0] is blank and active[1] has "AFTER".
    t.advance(b"\x1b[2J\x1b[2;1HAFTER");
    let expected_screen = t.capture(&CaptureOpts {
        lines: None,
        scrollback: false,
        ansi: false,
    });
    t.restore_scrollback(&serialized).unwrap();
    let full = t.capture(&CaptureOpts {
        lines: None,
        scrollback: true,
        ansi: false,
    });
    let screen_now = t.capture(&CaptureOpts {
        lines: None,
        scrollback: false,
        ansi: false,
    });
    assert_eq!(screen_now, expected_screen, "full={full:?}");
    assert!(
        !full.contains("01234567890123456789AFTER"),
        "must not glue: {full:?}"
    );
    assert!(
        full.contains("01234567890123456789\n\nAFTER"),
        "must preserve blank active row 0: {full:?}"
    );
}

#[test]
fn scrollback_suspend_leading_spacer_followed_by_narrow_text_does_not_corrupt_history() {
    // 5 columns: "aaa" (3) + wide "中" (2) fits on one line, wait: 4 columns -> "aaa" (3) + LeadingSpacer at col 3!
    let mut t = term(4, 3);
    let mut data = String::new();
    for i in 0..20 {
        data.push_str(&format!("{i:02}\r\n"));
    }
    // Ends sb[-1] with "aaa" + LeadingSpacer (wrapped = true), and wide "中" lands on active row 0.
    data.push_str("aaa\u{4e2d}\r\nbottom");
    t.advance(data.as_bytes());

    let snap = t.capture_scrollback_snapshot(16).expect("should capture");
    let serialized = snap.serialize();
    t.discard_scrollback();

    // First verify intact restore keeps "aaa中" glued cleanly when wide char stays on row 0.
    let mut intact = term(4, 3);
    intact.advance(data.as_bytes());
    let expected_intact = intact.capture(&CaptureOpts {
        lines: None,
        scrollback: true,
        ansi: false,
    });
    let mut t_intact = term(4, 3);
    t_intact.advance(data.as_bytes());
    let snap_i = t_intact.capture_scrollback_snapshot(16).unwrap().serialize();
    t_intact.discard_scrollback();
    t_intact.restore_scrollback(&snap_i).unwrap();
    assert_eq!(
        t_intact.capture(&CaptureOpts {
            lines: None,
            scrollback: true,
            ansi: false,
        }),
        expected_intact
    );

    // Now overwrite active row 0 while parked with narrow text starting at col 0 ('X'):
    // must NOT put 'X' into col 3 of historical sb[-1] ("aaaX")!
    t.advance(b"\x1b[H\x1b[KX");
    t.restore_scrollback(&serialized).unwrap();
    let full = t.capture(&CaptureOpts {
        lines: None,
        scrollback: true,
        ansi: false,
    });
    assert!(!full.contains("aaaX"), "historical row mutated with 'X': {full:?}");
    assert!(full.contains("aaa\nX"), "expected clean separation: {full:?}");
}

#[test]
fn scrollback_suspend_clear_screen_after_wrapped_row_does_not_glue_new_row0() {
    let mut t = term(20, 4);
    let mut data = String::new();
    for i in 0..25 {
        data.push_str(&format!("hdr-{i:02}\r\n"));
    }
    // 20 cols wrapped across sb[-1] -> active[0], plus 3 more lines so sb[-1] IS in scrollback.
    data.push_str("01234567890123456789TAIL\r\nr1\r\nr2\r\nr3");
    t.advance(data.as_bytes());
    let snap = t.capture_scrollback_snapshot(16).expect("should capture");
    let serialized = snap.serialize();
    t.discard_scrollback();

    // Full-screen clear + cursor home + NEW text while parked breaks the soft-wrap boundary.
    t.advance(b"\x1b[2J\x1b[HNEW");
    t.restore_scrollback(&serialized).unwrap();
    let full = t.capture(&CaptureOpts {
        lines: None,
        scrollback: true,
        ansi: false,
    });
    assert!(!full.contains("01234567890123456789NEW"), "falsely glued NEW onto sb[-1]: {full:?}");
    assert!(full.contains("01234567890123456789\nNEW"), "expected separate rows: {full:?}");
}

#[test]
fn scrollback_suspend_osc133_prompt_does_not_bleed_into_live_output() {
    let mut t = term(40, 5);
    let mut data = String::new();
    for i in 0..25 {
        data.push_str(&format!("\x1b]133;A\x07$ \x1b]133;B\x07cmd-{i}\r\n\x1b]133;C\x07out-{i}\r\n"));
    }
    // A long 133;B input command fills all 40 cols of sb[-1] and wraps onto active[0..4],
    // leaving sb[-1] ending in INPUT semantic.
    data.push_str("\x1b]133;A\x07$ \x1b]133;B\x07");
    data.push_str(&"X".repeat(38)); // 2 + 38 = 40 -> fills sb[-1]
    data.push_str("wrapped-input\r\nl1\r\nl2\r\nl3\r\nl4");
    t.advance(data.as_bytes());
    let snap = t.capture_scrollback_snapshot(16).expect("should capture");
    assert!(snap.ended_non_output, "expected scrollback to end in non-OUTPUT semantic");
    let serialized = snap.serialize();
    t.discard_scrollback();

    // Clear active screen while parked and run command output starting with 133;C.
    t.advance(b"\x1b[2J\x1b[H\x1b]133;C\x07LIVE-OUTPUT");
    t.restore_scrollback(&serialized).unwrap();

    // Verify LIVE-OUTPUT row has Semantic::OUTPUT (not PROMPT/INPUT leaked from sb[-1]).
    let history = t.scrollback_rows() as i32;
    let mut found = false;
    for line in -history..t.rows as i32 {
        let row = t.read_row(line);
        let text: String = row.cells.iter().map(|c| c.ch).collect();
        if text.contains("LIVE-OUTPUT") {
            let r0 = t.row_ref(line).unwrap();
            assert_eq!(vt::cell_semantic(&r0), vt::Semantic::OUTPUT, "{text:?}");
            found = true;
        }
    }
    assert!(found);
}

#[test]
fn scrollback_suspend_preserves_osc8_links_modes_2031_2027_and_skips_copy_mode() {
    let mut t = term(40, 6);
    t.set_config(EngineConfig {
        dark: true,
        ..EngineConfig::default()
    });
    let mut data = String::new();
    for i in 0..25 {
        data.push_str(&format!(
            "item-{i} \x1b]8;;https://example.com/{i}\x07link-{i}\x1b]8;;\x07\r\n"
        ));
    }
    data.push_str("\x1b[?2031h\x1b[?2027hready");
    t.advance(data.as_bytes());

    // Copy Mode active -> capture_scrollback_snapshot refuses to park.
    t.enter_copy_mode();
    assert!(t.capture_scrollback_snapshot(16).is_none());
    t.exit_copy_mode();

    let snap = t.capture_scrollback_snapshot(16).expect("should capture");
    let serialized = snap.serialize();
    t.discard_scrollback();
    t.restore_scrollback(&serialized).unwrap();

    // DEC modes 2031 & 2027 survived restore cleanly.
    assert!(t.vt.mode(vt::mode(2031, false)));
    assert!(t.vt.mode(vt::mode(2027, false)));
    t.drain_events();
    t.set_config(EngineConfig {
        dark: false,
        ..EngineConfig::default()
    });
    assert_eq!(responses(&mut t), "\x1b[?997;2n");

    // OSC 8 hyperlink in scrollback survived suspend & restore.
    let history = t.scrollback_rows() as i32;
    let mut found_link = false;
    for line in -history..0 {
        let row = t.read_row(line);
        if row
            .cells
            .iter()
            .any(|c| c.link.as_deref() == Some("https://example.com/0"))
        {
            found_link = true;
            break;
        }
    }
    assert!(found_link, "expected OSC 8 hyperlink in restored scrollback");
}

#[test]
fn stream_filter_detects_ed3_ris_and_split_kitty_apc() {
    let mut t = term(40, 5);
    assert!(!t.take_scrollback_cleared());

    // Split ESC [ 3 J across advance calls.
    t.advance(b"hi\x1b[3");
    assert!(!t.take_scrollback_cleared());
    t.advance(b"J");
    assert!(t.take_scrollback_cleared());
    assert!(!t.take_scrollback_cleared());

    // Split ESC c (RIS) across advance calls.
    t.advance(b"\x1b");
    assert!(!t.take_scrollback_cleared());
    t.advance(b"c");
    assert!(t.take_scrollback_cleared());

    // Split Kitty graphics APC ESC _ G across advance calls.
    assert!(!t.may_receive_kitty_apc(b"plain text"));
    assert!(t.may_receive_kitty_apc(b"abc\x1b_Ga=T"));
    t.advance(b"\x1b");
    assert!(!t.may_receive_kitty_apc(b"[31mred"));
    assert!(t.may_receive_kitty_apc(b"[0m\x1b_Ga=T"));
    assert!(t.may_receive_kitty_apc(b"_Ga=T"));
    t.advance(b"_");
    assert!(t.may_receive_kitty_apc(b"Ga=T,f=24;"));
    assert!(!t.may_receive_kitty_apc(b"other"));

    let mut t2 = term(40, 5);
    t2.advance(b"\x1b]2;title");
    assert!(t2.may_receive_kitty_apc(b"\x07\x1b_Ga=T"));
}

#[test]
fn osc133_and_osc8_hyperlinks_coexist_across_attach_and_scrollback_suspend() {
    let mut t = term(80, 6);
    let mut reference = term(80, 6);

    let mut data = String::new();
    for i in 0..25 {
        // Row with BOTH OSC 8 hyperlink at col 0 AND mid-row OSC 8 hyperlink mixed with OSC 133 A/B/C.
        data.push_str(&format!(
            "\x1b]133;A\x07\x1b]8;;https://prompt.example/{i}\x07$ \x1b]8;;\x07\x1b]133;B\x07open \x1b]8;;file:///tmp/path-{i}\x07link-{i}\x1b]8;;\x07\r\n\x1b]133;C\x07out-{i}\r\n"
        ));
    }
    data.push_str(
        "\x1b]133;A\x07\x1b]8;;https://prompt.example/cur\x07$ \x1b]8;;\x07\x1b]133;B\x07cur \x1b]8;;file:///tmp/cur\x07curlink\x1b]8;;\x07",
    );

    t.advance(data.as_bytes());
    reference.advance(data.as_bytes());

    // 1. AttachSnapshot replay preserves screen text (no leaked URL fragments) and links.
    let attach_bytes = t.capture_attach_snapshot().serialize();
    let mut attach_copy = term(80, 6);
    attach_copy.replay(&attach_bytes);
    assert_eq!(
        attach_copy.capture(&CaptureOpts {
            lines: None,
            scrollback: true,
            ansi: false,
        }),
        reference.capture(&CaptureOpts {
            lines: None,
            scrollback: true,
            ansi: false,
        })
    );

    // 2. ScrollbackSnapshot suspend & restore preserves text, OSC 8 links, and OSC 133 marks cleanly.
    let snap = t.capture_scrollback_snapshot(16).expect("should capture");
    let serialized = snap.serialize();
    t.discard_scrollback();
    t.restore_scrollback(&serialized).unwrap();

    let restored_plain = t.capture(&CaptureOpts {
        lines: None,
        scrollback: true,
        ansi: false,
    });
    let expected_plain = reference.capture(&CaptureOpts {
        lines: None,
        scrollback: true,
        ansi: false,
    });
    assert_eq!(restored_plain, expected_plain);
    assert!(!restored_plain.contains("thurm=replay"));
    assert!(!restored_plain.contains("https://"));
    assert!(!restored_plain.contains("file:///tmp/"));

    // Verify restored scrollback retains both OSC 8 links AND OSC 133 prompt/input/output semantics.
    let history = t.scrollback_rows() as i32;
    let mut saw_prompt_link = false;
    let mut saw_mid_link = false;
    let mut saw_input_sem = false;
    for line in -history..0 {
        let row = t.read_row(line);
        for (col, c) in row.cells.iter().enumerate() {
            if c.link.as_deref() == Some("https://prompt.example/0") {
                saw_prompt_link = true;
            }
            if c.link.as_deref() == Some("file:///tmp/path-0") {
                saw_mid_link = true;
                if let Some(r0) = t.row_ref(line) {
                    let s = vt::cell_semantic(&GridRef { x: col as u16, ..r0 });
                    if s == vt::Semantic::INPUT {
                        saw_input_sem = true;
                    }
                }
            }
        }
    }
    assert!(saw_prompt_link, "col-0 prompt OSC 8 link missing");
    assert!(saw_mid_link, "mid-row OSC 8 link missing");
    assert!(saw_input_sem, "OSC 133 INPUT semantic on mid-row link missing");
}

// -------------------------------------------------------------------------------------------------
// Semantic Command Blocks & Fold Engine Tests (THURM-123 M1)
// -------------------------------------------------------------------------------------------------

fn run_shell_cmd(t: &mut Terminal, cmd: &str, output: &str, exit: i32, dt_ms: u64) {
    t.advance(format!("\x1b]133;A\x07$ \x1b]133;B\x07{cmd}\r\n").as_bytes());
    t.advance(format!("\x1b]633;E;{cmd}\x07\x1b]133;C\x07").as_bytes());
    if !output.is_empty() {
        t.advance(output.as_bytes());
    }
    t.test_advance_time(Duration::from_millis(dt_ms));
    t.advance(format!("\x1b]133;D;{exit}\x07").as_bytes());
}

#[test]
fn command_blocks_full_lifecycle_durations_and_exit_codes() {
    let mut t = term(40, 10);
    t.test_freeze_time();

    run_shell_cmd(&mut t, "echo ok", "ok\r\n", 0, 125);
    run_shell_cmd(&mut t, "ls /missing", "no such file\r\n", 2, 340);

    // Running command with 633;E arriving immediately after 133;C.
    t.advance(b"\x1b]133;A\x07$ \x1b]133;B\x07sleep 5\r\n\x1b]133;C\x07\x1b]633;E;sleep 5\x07");
    t.advance(b"waiting...\r\n");
    t.test_advance_time(Duration::from_millis(55));

    let blocks = t.command_blocks();
    assert_eq!(blocks.len(), 3);

    assert_eq!(blocks[0].phase, BlockPhase::Finished);
    assert_eq!(blocks[0].command, "echo ok");
    assert_eq!(blocks[0].exit_code, Some(0));
    assert_eq!(blocks[0].duration_ms, Some(125));
    assert_eq!(blocks[0].total_output_lines, 1);

    assert_eq!(blocks[1].phase, BlockPhase::Finished);
    assert_eq!(blocks[1].command, "ls /missing");
    assert_eq!(blocks[1].exit_code, Some(2));
    assert_eq!(blocks[1].duration_ms, Some(340));
    assert_eq!(blocks[1].total_output_lines, 1);

    assert_eq!(blocks[2].phase, BlockPhase::Running);
    assert_eq!(blocks[2].command, "sleep 5");
    assert_eq!(blocks[2].exit_code, None);
    assert_eq!(blocks[2].duration_ms, Some(55));
    assert_eq!(blocks[2].total_output_lines, 1);

    // CommandStart without prior PromptStart (133;A) still creates a valid block.
    let mut t2 = term(40, 8);
    t2.test_freeze_time();
    t2.advance(b"$ pwd\r\n\x1b]633;E;pwd\x07\x1b]133;C\x07/tmp\r\n");
    t2.test_advance_time(Duration::from_millis(12));
    t2.advance(b"\x1b]133;D;0\x07");
    let b2 = t2.command_blocks();
    assert_eq!(b2.len(), 1);
    assert_eq!(b2[0].command, "pwd");
    assert_eq!(b2[0].exit_code, Some(0));
    assert_eq!(b2[0].duration_ms, Some(12));
    assert_eq!(t2.block_output_text(b2[0].id, 0).as_deref(), Some("/tmp"));
}

#[test]
fn command_blocks_replay_redraw_and_interrupted() {
    let mut t = term(40, 8);
    t.test_freeze_time();

    // Stray 133;D on initial state does not manufacture a broken block.
    t.advance(b"\x1b]133;D;1\x07");
    assert!(t.command_blocks().is_empty());

    // thurm=replay marks must be ignored by the block engine.
    t.advance(b"\x1b]133;A;thurm=replay\x07$ \x1b]133;B;thurm=replay\x07old\r\n\x1b]133;C;thurm=replay\x07out\r\n\x1b]133;D;0;thurm=replay\x07");
    assert!(t.command_blocks().is_empty());

    // Repeated 133;A (redraw=1 / empty Enter) updates prompt in place without duplicating blocks.
    t.advance(b"\x1b]133;A;redraw=1\x07$ ");
    t.advance(b"\r\n\x1b]133;A;redraw=1\x07$ ");
    t.advance(b"\r\n\x1b]133;A\x07$ ");
    let blocks = t.command_blocks();
    assert_eq!(blocks.len(), 1);
    assert_eq!(blocks[0].phase, BlockPhase::Prompt);

    // Interrupted Running -> PromptStart finalizes with exit_code: None and captures output.
    t.advance(b"\x1b]133;B\x07cat\r\n\x1b]633;E;cat\x07\x1b]133;C\x07line1\r\nline2\r\n");
    t.test_advance_time(Duration::from_millis(80));
    t.advance(b"\x1b]133;A\x07$ ");
    let blocks = t.command_blocks();
    assert_eq!(blocks.len(), 2);
    assert_eq!(blocks[0].phase, BlockPhase::Finished);
    assert_eq!(blocks[0].exit_code, None);
    assert_eq!(blocks[0].duration_ms, Some(80));
    assert_eq!(blocks[0].total_output_lines, 2);
    assert_eq!(
        t.block_output_text(blocks[0].id, 0).as_deref(),
        Some("line1\nline2")
    );
    assert_eq!(blocks[1].phase, BlockPhase::Prompt);
}

#[test]
fn command_blocks_zero_vs_one_line_and_same_line_c() {
    let mut t = term(30, 10);
    t.test_freeze_time();

    // 1. 0-output command (`true`) -> has_output == false, non-foldable.
    run_shell_cmd(&mut t, "true", "", 0, 10);
    // 2. 1-line command with `\r\n` (`echo hi`).
    run_shell_cmd(&mut t, "echo hi", "hi\r\n", 0, 15);
    // 3. 1-line command without `\n` (`printf hi`) followed by `133;D;0` then `133;A`.
    t.advance(b"\x1b]133;A\x07$ \x1b]133;B\x07printf hi\r\n\x1b]633;E;printf hi\x07\x1b]133;C\x07hi");
    t.test_advance_time(Duration::from_millis(20));
    t.advance(b"\x1b]133;D;0\x07");

    let blocks = t.command_blocks();
    assert_eq!(blocks.len(), 3);
    assert_eq!(blocks[0].total_output_lines, 0);
    assert_eq!(t.toggle_block_fold(blocks[0].id), None);
    assert!(!t.set_block_folded(blocks[0].id, true));
    assert_eq!(t.block_output_text(blocks[0].id, 0).as_deref(), Some(""));

    assert_eq!(blocks[1].total_output_lines, 1);
    assert_eq!(t.block_output_text(blocks[1].id, 0).as_deref(), Some("hi"));
    assert_eq!(t.toggle_block_fold(blocks[1].id), Some(true));

    assert_eq!(blocks[2].total_output_lines, 1);
    assert_eq!(t.block_output_text(blocks[2].id, 0).as_deref(), Some("hi"));
    assert_eq!(t.toggle_block_fold(blocks[2].id), Some(true));

    // 4. Same-line 133;C before `\r\n` never hides prompt row; fallback text_between trims padding.
    let mut t2 = term(30, 8);
    t2.advance(b"\x1b]133;A\x07$ \x1b]133;B\x07echo abc\x1b]133;C\x07\r\nabc\r\ndef\r\n\x1b]133;D;0\x07");
    let b2 = t2.command_blocks();
    assert_eq!(b2.len(), 1);
    assert_eq!(b2[0].command, "echo abc");
    assert_eq!(b2[0].total_output_lines, 2);
    assert_eq!(
        t2.block_output_text(b2[0].id, 0).as_deref(),
        Some("abc\ndef")
    );
    assert_eq!(t2.toggle_block_fold(b2[0].id), Some(true));
    let mut view = ClientView::new();
    let s = t2.snapshot(1, &mut view).unwrap();
    assert_eq!(row_text(&s.frame, 0), "$ echo abc");
    assert_eq!(row_text(&s.frame, 1), ""); // summary row placeholder

    // 5. Fallback text_between across \r\n (133;C after \r\n without 633;E) trims line padding.
    let mut t3 = term(30, 6);
    t3.advance(b"\x1b]133;A\x07$ \x1b]133;B\x07ls -la\r\n\x1b]133;C\x07file\r\n\x1b]133;D;0\x07");
    let b3 = t3.command_blocks();
    assert_eq!(b3[0].command, "ls -la");
}

#[test]
fn command_blocks_alt_screen_suppresses_and_restores() {
    let mut t = term(30, 6);
    t.test_freeze_time();
    run_shell_cmd(
        &mut t,
        "seq 3",
        "one\r\ntwo\r\nthree\r\n",
        0,
        100,
    );
    let primary_id = t.command_blocks()[0].id;
    assert_eq!(t.toggle_block_fold(primary_id), Some(true));

    let mut view = ClientView::new();
    let s1 = t.snapshot(1, &mut view).unwrap();
    assert_eq!(row_text(&s1.frame, 0), "$ seq 3");
    assert_eq!(row_text(&s1.frame, 1), ""); // folded summary row

    // Enter alt screen: OSC 133 inside alt-screen must not touch primary blocks, and
    // FoldProjection suspends so alt-screen rows are 1:1 physical.
    t.advance(b"\x1b[?1049h\x1b[H\x1b]133;A\x07ALT_ROW_0\r\nALT_ROW_1\x1b]133;C\x07\x1b]133;D;1\x07");
    assert!(t.is_alt_screen());
    assert!(t.command_blocks().is_empty());
    assert_eq!(t.toggle_block_fold(primary_id), None);
    assert_eq!(t.block_output_text(primary_id, 0), None);
    assert_eq!(t.block_failure_context(primary_id), None);

    let s_alt = t.snapshot(1, &mut view).unwrap();
    assert!(s_alt.frame.full);
    assert_eq!(row_text(&s_alt.frame, 0), "ALT_ROW_0");
    assert_eq!(row_text(&s_alt.frame, 1), "ALT_ROW_1");

    // Leave alt screen: primary blocks & fold state are restored cleanly.
    t.advance(b"\x1b[?1049l");
    assert!(!t.is_alt_screen());
    let restored = t.command_blocks();
    assert_eq!(restored.len(), 1);
    assert_eq!(restored[0].id, primary_id);
    assert!(restored[0].folded);
    let s_back = t.snapshot(1, &mut view).unwrap();
    assert!(s_back.frame.full);
    assert_eq!(row_text(&s_back.frame, 0), "$ seq 3");
    assert_eq!(row_text(&s_back.frame, 1), "");
}

#[test]
fn command_blocks_fold_projection_snapshot_scroll_selection_search_copymode_reflow() {
    let mut t = term(30, 6);
    t.test_freeze_time();
    run_shell_cmd(
        &mut t,
        "seq 8",
        "out-1\r\nout-2\r\nout-3\r\nout-4\r\nout-5\r\nout-6\r\nout-7\r\nout-8\r\n",
        0,
        200,
    );
    t.advance(b"\x1b]133;A\x07$ \x1b]133;B\x07after");
    let blocks = t.command_blocks();
    let b0 = blocks[0].id;
    assert_eq!(blocks[0].total_output_lines, 8);

    let mut view = ClientView::new();
    let _ = t.snapshot(1, &mut view).unwrap();

    // Fold b0: collapses 8 output rows into 1 summary row; view.fold_gen mismatch triggers full frame.
    let gen_before = view.fold_gen;
    assert_eq!(t.toggle_block_fold(b0), Some(true));
    let s = t.snapshot(1, &mut view).unwrap();
    assert!(s.frame.full);
    assert_ne!(view.fold_gen, gen_before);
    // Viewport rows (history = 0 after collapse of 7 rows: total 10 - 7 = 3 < 6):
    // row 0: "$ seq 8", row 1: summary placeholder (blank), row 2: "$ after", rows 3..6: blank.
    assert_eq!(row_text(&s.frame, 0), "$ seq 8");
    assert_eq!(row_text(&s.frame, 1), "");
    assert_eq!(row_text(&s.frame, 2), "$ after");
    assert_eq!(row_text(&s.frame, 3), "");
    assert_eq!(s.frame.cursor.row, 2);
    assert_eq!(s.frame.cursor.col, 7);

    let bv = t.command_blocks();
    assert!(bv[0].folded);
    assert_eq!(bv[0].total_output_lines, 8);
    assert_eq!(bv[0].hidden_output_lines, 8);
    assert_eq!(bv[0].viewport_prompt_row, Some(0));
    assert_eq!(bv[0].viewport_end_row, Some(1));

    // Clicking/selecting on fold summary row (row 1) does NOT start a bogus VT selection.
    let (outcome, _) = t.mouse(&MouseEvent {
        kind: MouseKind::Press,
        button: MouseButton::Left,
        col: 1,
        row: 1,
        x: 15,
        y: 30,
        right_half: false,
        mods: 0,
        clicks: 2,
    });
    assert_eq!(outcome, MouseOutcome::None);
    assert!(!t.has_selection());

    // Word selection on physical row 2 ("$ after") selects "after" via projected->physical translation!
    let (outcome, _) = t.mouse(&MouseEvent {
        kind: MouseKind::Press,
        button: MouseButton::Left,
        col: 3,
        row: 2,
        x: 35,
        y: 50,
        right_half: false,
        mods: 0,
        clicks: 2,
    });
    assert_eq!(outcome, MouseOutcome::SelectionChanged);
    let _ = t.mouse(&MouseEvent {
        kind: MouseKind::Release,
        button: MouseButton::Left,
        col: 1,
        row: 1, // released over summary row: must still clear selecting state
        x: 15,
        y: 30,
        right_half: false,
        mods: 0,
        clicks: 1,
    });
    assert_eq!(t.selection_text(), "after");
    t.clear_selection();

    // Enter Copy Mode: FoldProjection suspends (1:1 physical VT rows), then resumes on exit!
    let cm = t.enter_copy_mode();
    assert!(cm.total_rows >= 10);
    let s_cm = t.snapshot(1, &mut view).unwrap();
    assert!(s_cm.frame.full);
    assert!(t.exit_copy_mode());
    let s_resumed = t.snapshot(1, &mut view).unwrap();
    assert!(s_resumed.frame.full);
    assert_eq!(row_text(&s_resumed.frame, 0), "$ seq 8");
    assert_eq!(row_text(&s_resumed.frame, 1), "");
    assert_eq!(row_text(&s_resumed.frame, 2), "$ after");

    // Search for "out-5" inside folded block: auto-unfolds b0 BEFORE scrolling to it!
    assert!(t.search(Some("out-5"), SearchDirection::Backward));
    assert!(!t.command_blocks()[0].folded);
    let s_search = t.snapshot(1, &mut view).unwrap();
    assert!(s_search.frame.full);
    assert!(!t.visible_matches().is_empty());

    // Now test search highlights when another folded block stays folded while a match below is visible,
    // plus scroll offset / prompt jumping / resize reflow.
    assert_eq!(t.toggle_block_fold(b0), Some(true));
    assert!(t.search(Some("after"), SearchDirection::Backward));
    assert!(t.command_blocks()[0].folded); // still folded!
    let s_hl = t.snapshot(1, &mut view).unwrap();
    // "after" is at projected viewport row 2, cols 2..7!
    assert!(
        s_hl.frame.lines.iter().find(|l| l.row == 2).unwrap().cells[2..7]
            .iter()
            .all(|c| c.flags & cf::SEARCH_MATCH != 0)
    );

    // Add more commands so projected history > 0, test ScrollCmd::Offset, PrevPrompt, NextPrompt & resize.
    t.search(None, SearchDirection::Backward);
    t.advance(b"\r\n");
    run_shell_cmd(&mut t, "echo two", "two-a\r\ntwo-b\r\ntwo-c\r\n", 0, 50);
    run_shell_cmd(&mut t, "echo three", "three-a\r\nthree-b\r\n", 0, 50);
    t.advance(b"\x1b]133;A\x07$ ");
    assert!(t.display_offset() == 0); // pinned at bottom

    t.scroll(ScrollCmd::Top);
    assert!(t.display_offset() > 0);
    let s_top = t.snapshot(1, &mut view).unwrap();
    assert_eq!(row_text(&s_top.frame, 0), "$ seq 8");
    assert_eq!(row_text(&s_top.frame, 1), "");
    assert_eq!(s_top.frame.history_size as usize, t.display_offset());

    // Resize narrower (reflow) and back while folded.
    t.resize(PaneSize {
        cols: 20,
        rows: 6,
        cell_width: 10,
        cell_height: 20,
    });
    t.resize_hold = None;
    assert!(t.command_blocks()[0].folded);
    let _ = t.snapshot(1, &mut view).unwrap();
}

#[test]
fn command_blocks_sgr8_hidden_and_bounded_extraction() {
    let mut t = term(50, 8);
    t.test_freeze_time();

    // SGR 8 concealed text in BOTH command line (fallback via 133;B) AND output (including wide char).
    t.advance(b"\x1b]7;file://host/work/dir\x07");
    t.advance(b"\x1b]133;A\x07$ \x1b]133;B\x07login \x1b[8mtopsecret\x1b[28m ok\r\n\x1b]133;C\x07");
    t.advance(b"token=\x1b[8mhunter2\x1b[28m!\r\nwide:\x1b[8m\xe6\x97\xa5\x1b[28m.\r\n");
    t.test_advance_time(Duration::from_millis(77));
    t.advance(b"\x1b]133;D;1\x07");

    let blocks = t.command_blocks();
    assert_eq!(blocks.len(), 1);
    assert!(!blocks[0].command.contains("topsecret"));
    assert_eq!(blocks[0].command, "login           ok");

    let out = t.block_output_text(blocks[0].id, 0).unwrap();
    assert!(!out.contains("hunter2"));
    assert!(!out.contains('日'));
    assert_eq!(out, "token=       !\nwide:  .");

    let fail = t.block_failure_context(blocks[0].id).unwrap();
    assert_eq!(fail.id, blocks[0].id);
    assert!(!fail.command.contains("topsecret"));
    assert!(!fail.output_tail.contains("hunter2"));
    assert_eq!(fail.exit_code, Some(1));
    assert_eq!(fail.duration_ms, Some(77));
    assert_eq!(fail.cwd.as_deref(), Some("/work/dir"));
    assert!(!fail.truncated);

    // Soft-wrapped output rows rejoin intact, and max_bytes stops early on UTF-8 boundary.
    let mut t2 = term(10, 6);
    t2.advance(b"\x1b]133;A\x07$ \x1b]633;E;wrap\x07\r\n\x1b]133;C\x07");
    t2.advance(b"abcdefghij12345\r\n\xe2\x82\xac\xe2\x82\xac\xe2\x82\xac\r\n\x1b]133;D;0\x07");
    let b2 = t2.command_blocks()[0].id;
    assert_eq!(
        t2.block_output_text(b2, 0).as_deref(),
        Some("abcdefghij12345\n€€€")
    );
    // Cap at 19 bytes: "abcdefghij12345\n" is 16 bytes + one 3-byte '€' = 19 bytes.
    assert_eq!(
        t2.block_output_text(b2, 20).as_deref(),
        Some("abcdefghij12345\n€")
    );

    // Large log > MAX_FAILURE_CONTEXT_LINES and > MAX_FAILURE_CONTEXT_BYTES + bidi stripping.
    let cfg = EngineConfig {
        scrollback: 500,
        ..Default::default()
    };
    let mut t3 = Terminal::new(
        PaneSize {
            cols: 200,
            rows: 10,
            cell_width: 10,
            cell_height: 20,
        },
        cfg,
    );
    t3.advance(b"\x1b]133;A\x07$ \x1b]633;E;cmd \x1b[31mred\x1b[0m \xe2\x80\xaebidi\x07\r\n\x1b]133;C\x07");
    for i in 0..200 {
        t3.advance(format!("line-{i:03} {}\r\n", "x".repeat(160)).as_bytes());
    }
    t3.advance(b"\x1b]133;D;2\x07");
    let b3 = t3.command_blocks()[0].id;
    let ctx3 = t3.block_failure_context(b3).unwrap();
    assert!(!ctx3.command.contains('\x1b'));
    assert!(!ctx3.command.contains('\u{202E}'));
    assert!(ctx3.truncated);
    assert!(ctx3.output_tail.len() <= MAX_FAILURE_CONTEXT_BYTES);
    assert!(ctx3.output_tail.contains("line-199"));
    assert!(!ctx3.output_tail.contains("line-000"));
}

#[test]
fn command_blocks_eviction_reset_clear_and_restore_scrollback() {
    // 1. Cap at MAX_COMMAND_BLOCKS (512).
    let mut t = term(20, 4);
    for i in 0..(MAX_COMMAND_BLOCKS + 10) {
        run_shell_cmd(&mut t, &format!("c{i}"), "", 0, 1);
    }
    let blocks = t.command_blocks();
    assert_eq!(blocks.len(), MAX_COMMAND_BLOCKS);
    assert_eq!(blocks.first().unwrap().command, "c10");
    assert_eq!(blocks.last().unwrap().command, format!("c{}", MAX_COMMAND_BLOCKS + 9));

    // 2. Partial prompt eviction auto-unfolds & clamps prompt_abs_row to 0 until end evicted.
    let cfg = EngineConfig {
        scrollback: 200,
        ..Default::default()
    };
    let mut t2 = Terminal::new(
        PaneSize {
            cols: 200,
            rows: 6,
            cell_width: 10,
            cell_height: 20,
        },
        cfg,
    );
    t2.advance(b"\x1b]133;A\x07$ \x1b]633;E;big\x07\r\n\x1b]133;C\x07");
    let fill = "x".repeat(180);
    for i in 0..500 {
        t2.advance(
            format!(
                "\x1b[38;2;{};{};{}mrow-{i:04} {fill}\r\n",
                i % 255,
                (i * 3) % 255,
                (i * 7) % 255,
            )
            .as_bytes(),
        );
    }
    t2.advance(b"\x1b[0m\x1b]133;D;0\x07");
    let big_id = t2.command_blocks()[0].id;
    assert_eq!(t2.toggle_block_fold(big_id), Some(true));
    let mut view = ClientView::new();
    let _ = t2.snapshot(1, &mut view).unwrap();

    // Push enough wide styled rows so prompt_anchor's Ghostty page is pruned while end_anchor
    // stays alive on a later page.
    let mut saw_partial = false;
    for i in 0..1500 {
        t2.advance(
            format!(
                "\x1b[38;2;{};{};{}mpad-{i:04} {fill}\r\n",
                (i * 5) % 255,
                (i * 11) % 255,
                (i * 13) % 255,
            )
            .as_bytes(),
        );
        let cur = t2.command_blocks();
        if let Some(b) = cur.iter().find(|b| b.id == big_id)
            && !b.folded
            && b.prompt_abs_row == 0
        {
            saw_partial = true;
            assert_eq!(t2.toggle_block_fold(big_id), None);
            break;
        }
    }
    assert!(saw_partial, "expected partial prompt eviction auto-unfold while end_anchor survived");
    let s = t2.snapshot(1, &mut view).unwrap();
    assert!(s.frame.full);

    // 3. scrollback: 0 (0, 0) clamping cleanup prunes displaced older blocks.
    let cfg0 = EngineConfig {
        scrollback: 0,
        ..Default::default()
    };
    let mut t0 = Terminal::new(
        PaneSize {
            cols: 20,
            rows: 4,
            cell_width: 10,
            cell_height: 20,
        },
        cfg0,
    );
    for i in 0..10 {
        run_shell_cmd(&mut t0, &format!("z{i}"), &format!("out{i}\r\n"), 0, 1);
    }
    let b0 = t0.command_blocks();
    assert!(b0.len() <= 4, "displaced blocks at (0,0) must be pruned: {}", b0.len());
    assert_eq!(b0.last().unwrap().command, "z9");

    // 4. clear_scrollback & reset.
    let mut t_clr = term(20, 4);
    run_shell_cmd(&mut t_clr, "old", "a\r\nb\r\nc\r\nd\r\ne\r\nf\r\n", 0, 5);
    run_shell_cmd(&mut t_clr, "cur", "ok1\r\nok2\r\n", 0, 5);
    assert_eq!(t_clr.command_blocks().len(), 2);
    t_clr.clear_scrollback();
    let after_clr = t_clr.command_blocks();
    assert_eq!(after_clr.len(), 1);
    assert_eq!(after_clr[0].command, "cur");
    t_clr.reset();
    assert!(t_clr.command_blocks().is_empty());

    // 5. restore_scrollback drops Tracked anchors strictly before replacing Vt (zero UAF).
    let mut t_res = term(30, 6);
    for i in 0..20 {
        run_shell_cmd(&mut t_res, &format!("s{i}"), &format!("line-{i}\r\n"), 0, 2);
    }
    let id_to_fold = t_res.command_blocks().last().unwrap().id;
    let _ = t_res.toggle_block_fold(id_to_fold);
    let snap = t_res.capture_scrollback_snapshot(4).expect("scrollback snap");
    let bytes = snap.serialize();
    t_res.discard_scrollback();
    t_res.restore_scrollback(&bytes).unwrap();
    assert!(t_res.command_blocks().is_empty());
}

#[test]
fn command_block_partial_eviction_preserves_row_zero_and_col_zero() {
    // 1. Multi-row surviving output after prompt_anchor & command_end_anchor are evicted:
    // row 0 of surviving output must NOT be skipped.
    let mut t = Terminal::new(
        PaneSize {
            cols: 40,
            rows: 6,
            cell_width: 10,
            cell_height: 20,
        },
        EngineConfig {
            scrollback: 20,
            ..Default::default()
        },
    );
    let mut big = String::new();
    for i in 0..400 {
        big.push_str(&format!("line-{i:03} {}\r\n", "a".repeat(25)));
    }
    run_shell_cmd(&mut t, "big", &big, 1, 1);
    let id = t.command_blocks()[0].id;
    // Simulate partial eviction directly if Ghostty evicted in page granularity, or verify
    // anchor resolution when prompt_anchor & command_end_anchor are None while end_anchor survives:
    if t.blocks[0]
        .prompt_anchor
        .as_ref()
        .and_then(|a| a.screen_point())
        .is_some()
    {
        // Force the exact partial-eviction anchor state (prompt & cmd_end evicted, output & end alive).
        t.blocks[0].prompt_anchor = None;
        t.blocks[0].command_end_anchor = None;
        t.blocks[0].output_anchor = t.vt.track(0, 0);
    }
    let blocks = t.command_blocks();
    assert_eq!(blocks.len(), 1);
    let expected_row0 = t.extract_row_plain(-(t.vt.history() as i32), 0).0;
    let extracted = t.block_output_text(id, 0).unwrap();
    assert!(
        extracted.starts_with(&expected_row0),
        "row 0 missing from extracted output: {extracted:?} vs {expected_row0:?}"
    );
    assert!(blocks[0].total_output_lines >= 1);

    // 2. Single surviving row at row 0 (output_anchor evicted, end_anchor survives at row 0):
    // column 0 must NOT be sliced off!
    let mut t2 = term(40, 6);
    t2.advance(b"Z_FIRST_COL\r\n");
    t2.advance(b"\x1b]133;A\x07$ \x1b]133;B\x07one\r\n\x1b]633;E;one\x07\x1b]133;C\x07out\r\n\x1b]133;D;0\x07");
    let id2 = t2.command_blocks()[0].id;
    t2.blocks[0].prompt_anchor = None;
    t2.blocks[0].command_end_anchor = None;
    t2.blocks[0].output_anchor = None;
    t2.blocks[0].end_anchor = t2.vt.track(10, 0);
    let b2 = &t2.command_blocks()[0];
    assert_eq!(b2.total_output_lines, 1);
    assert_eq!(t2.block_output_text(id2, 0).as_deref(), Some("Z_FIRST_COL"));
}

#[test]
fn command_block_narrowing_resize_preserves_wrapped_output_tail() {
    let mut t = term(80, 10);
    let line60 = format!("{}{}", "A".repeat(40), "B".repeat(20));
    run_shell_cmd(&mut t, "long", &format!("{line60}\r\n"), 1, 1);
    let id = t.command_blocks()[0].id;
    assert_eq!(t.block_output_text(id, 0).as_deref(), Some(line60.as_str()));

    t.resize(PaneSize {
        cols: 40,
        rows: 10,
        cell_width: 10,
        cell_height: 20,
    });
    t.resize_hold = None;
    let blocks = t.command_blocks();
    assert_eq!(blocks[0].total_output_lines, 2);
    assert_eq!(t.block_output_text(id, 0).as_deref(), Some(line60.as_str()));
    assert_eq!(t.block_failure_context(id).unwrap().output_tail, line60);
    assert_eq!(t.toggle_block_fold(id), Some(true));
    let mut view = ClientView::new();
    let s = t.snapshot(1, &mut view).unwrap();
    assert_eq!(row_text(&s.frame, 0), "$ long");
    assert_eq!(row_text(&s.frame, 1), "");
    assert_eq!(row_text(&s.frame, 2), "");
}

#[test]
fn copy_mode_suspends_folded_ui_metadata_and_blocks_fold_mutation() {
    let mut t = term(30, 8);
    let out: String = (0..10).map(|i| format!("line-{i}\r\n")).collect();
    run_shell_cmd(&mut t, "seq", &out, 0, 1);
    let id = t.command_blocks()[0].id;
    assert_eq!(t.toggle_block_fold(id), Some(true));

    let _ = t.enter_copy_mode();
    let cm_blocks = t.command_blocks();
    assert!(!cm_blocks[0].folded);
    assert_eq!(cm_blocks[0].hidden_output_lines, 0);
    assert_eq!(t.toggle_block_fold(id), None);
    assert!(!t.set_block_folded(id, false));

    assert!(t.exit_copy_mode());
    let resumed = t.command_blocks();
    assert!(resumed[0].folded);
    assert_eq!(resumed[0].hidden_output_lines, 10);
}

#[test]
fn scrollback_zero_single_block_scrolled_off_screen_is_evicted() {
    let mut t = Terminal::new(
        PaneSize {
            cols: 30,
            rows: 4,
            cell_width: 10,
            cell_height: 20,
        },
        EngineConfig {
            scrollback: 0,
            ..Default::default()
        },
    );
    run_shell_cmd(&mut t, "failcmd", "SECRET_ERR\r\n", 1, 1);
    for i in 0..10 {
        t.advance(format!("unrelated-{i}\r\n").as_bytes());
    }
    assert!(t.command_blocks().is_empty());

    // Also verify single-advance bulk scroll off screen with scrollback: 0.
    let mut t2 = Terminal::new(
        PaneSize {
            cols: 30,
            rows: 4,
            cell_width: 10,
            cell_height: 20,
        },
        EngineConfig {
            scrollback: 0,
            ..Default::default()
        },
    );
    t2.advance(
        b"\x1b]133;A\x07$ \x1b]133;B\x07fail2\r\n\x1b]633;E;fail2\x07\x1b]133;C\x07SECRET2\r\n\x1b]133;D;1\x07u0\r\nu1\r\nu2\r\nu3\r\nu4\r\nu5\r\n",
    );
    assert!(t2.command_blocks().is_empty());
}

#[test]
fn command_start_at_col_zero_or_before_newline_does_not_corrupt_output() {
    let mut t = term(40, 6);
    t.advance(b"\x1b]133;A\x07$ \x1b]133;B\x07true        RPROMPT\x1b[1;7H\x1b]633;E;true\x07\x1b]133;C\x07\r\n\x1b]133;D;0\x07");
    let b0 = &t.command_blocks()[0];
    assert_eq!(b0.total_output_lines, 0);
    assert_eq!(t.block_output_text(b0.id, 0).as_deref(), Some(""));

    let mut t2 = term(40, 6);
    t2.advance(b"\x1b]133;A\x07\x1b]133;C\x07hello\r\n\x1b]133;D;0\x07");
    let id2 = t2.command_blocks()[0].id;
    assert_eq!(t2.command_blocks()[0].total_output_lines, 1);
    assert_eq!(t2.block_output_text(id2, 0).as_deref(), Some("hello"));
}

#[test]
fn evicting_folded_block_while_scrolled_up_preserves_viewport_offset() {
    let mut t = Terminal::new(
        PaneSize {
            cols: 80,
            rows: 6,
            cell_width: 10,
            cell_height: 20,
        },
        EngineConfig {
            scrollback: 200,
            ..Default::default()
        },
    );
    let big: String = (0..400)
        .map(|i| format!("row-{i:03} {}\r\n", "x".repeat(60)))
        .collect();
    run_shell_cmd(&mut t, "big", &big, 0, 1);
    let big_id = t.command_blocks()[0].id;
    assert_eq!(t.toggle_block_fold(big_id), Some(true));
    let after: String = (0..20).map(|i| format!("after-{i}\r\n")).collect();
    run_shell_cmd(&mut t, "b2", &after, 0, 1);
    t.scroll(ScrollCmd::Offset(10));

    let mut view = ClientView::new();
    let _ = t.snapshot(1, &mut view).unwrap();
    let mut checked = false;
    for i in 0..500 {
        t.advance(format!("pad-{i:04}\r\n").as_bytes());
        if t.command_blocks().iter().all(|b| b.id != big_id) {
            let s = t.snapshot(1, &mut view).unwrap();
            assert!(s.frame.display_offset > 0, "viewport snapped to bottom");
            checked = true;
            break;
        }
    }
    assert!(checked, "folded block should have evicted");
}

#[test]
fn visible_matches_does_not_starve_past_folded_matches() {
    let mut t = term(80, 10);
    let spam = "foo foo foo foo foo foo foo foo foo foo\r\n".repeat(120);
    run_shell_cmd(&mut t, "spam", &spam, 0, 1);
    let b1 = t.command_blocks()[0].id;
    run_shell_cmd(&mut t, "after", "foo visible\r\n", 0, 1);
    assert_eq!(t.toggle_block_fold(b1), Some(true));
    t.scroll(ScrollCmd::Top);
    assert!(t.search(Some("foo"), SearchDirection::Backward));
    assert!(t.command_blocks()[0].folded);
    let mut view = ClientView::new();
    let snap = t.snapshot(1, &mut view).unwrap();
    let has_match = snap
        .frame
        .lines
        .iter()
        .any(|l| l.cells.iter().any(|c| c.flags & cf::SEARCH_MATCH != 0));
    assert!(has_match);
}

#[test]
fn command_blocks_strip_8bit_c1_escape_sequences() {
    let mut t = term(60, 6);
    // 8-bit C1 CSI (\u{009B}31m ... \u{009B}0m) and 8-bit C1 OSC (\u{009D}0;evil\u{009C})
    // encoded via 633;E \xAB unescape.
    t.advance(b"\x1b]133;A\x07$ \x1b]633;E;\\x9b31mls\\x9b0m \\x9d0;evil\\x9c\x07\r\n\x1b]133;C\x07out\r\n\x1b]133;D;1\x07");
    let b = &t.command_blocks()[0];
    assert_eq!(b.command, "ls");
    let fail = t.block_failure_context(b.id).unwrap();
    assert_eq!(fail.command, "ls");
}

#[test]
fn persistent_scrollback_snapshot_captures_trimmed_screen_copy_mode_kitty_alt_and_preserves_sgr8() {
    // 1. Completely empty terminal returns None.
    let mut empty = term(40, 6);
    assert!(empty.capture_persistent_scrollback_snapshot().is_none());

    // 2. Primary screen with zero scrollback history still captures trimmed non-empty rows.
    let mut short = term(40, 6);
    short.advance(b"line-a\r\nline-b");
    let snap = short
        .capture_persistent_scrollback_snapshot()
        .expect("non-empty primary screen should capture");
    assert_eq!(snap.row_count(), 2);
    let serialized = snap.serialize();
    let mut restored_short = term(40, 6);
    restored_short.restore_scrollback(&serialized).unwrap();
    let captured = restored_short.capture(&CaptureOpts {
        lines: None,
        scrollback: true,
        ansi: false,
    });
    assert!(captured.contains("line-a\nline-b"), "{captured:?}");

    // 3. Captures even with Copy Mode, Kitty graphics, and alt-screen active, and preserves SGR 8.
    let mut t = term(40, 5);
    for i in 0..10 {
        t.advance(format!("hist-{i:02}\r\n").as_bytes());
    }
    t.advance(b"pw: \x1b[8mhunter2\x1b[28m ok\r\nprompt> ");
    let b64 = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, [255u8, 0, 0]);
    t.advance(format!("\x1b_Ga=T,f=24,s=1,v=1,i=7;{b64}\x1b\\").as_bytes());
    t.enter_copy_mode();
    assert!(t.is_copy_mode());
    assert!(t.capture_scrollback_snapshot(1).is_none());
    let snap_cm = t
        .capture_persistent_scrollback_snapshot()
        .expect("persistent capture must succeed during Copy Mode and Kitty graphics");
    assert!(snap_cm.row_count() >= 12);
    t.exit_copy_mode();

    // Alt-screen active does not lose primary scrollback or disturb alt-screen content.
    t.advance(b"\x1b[?1049h\x1b[2;2HALT-SCREEN");
    let snap_alt = t
        .capture_persistent_scrollback_snapshot()
        .expect("persistent capture must succeed while on alt screen");
    assert!(t.is_alt_screen());
    assert!(t.screen_text().contains("ALT-SCREEN"));
    let serialized_alt = snap_alt.serialize();

    // Restore into a fresh post-reboot terminal and verify SGR 8 (A_HIDDEN) stays concealed across
    // capture(), selection_text(), and CopyMode!
    let mut rebooted = term(40, 5);
    rebooted.restore_scrollback(&serialized_alt).unwrap();
    let plain = rebooted.capture(&CaptureOpts {
        lines: None,
        scrollback: true,
        ansi: false,
    });
    assert!(plain.contains("hist-00"), "{plain:?}");
    assert!(plain.contains("prompt>"), "{plain:?}");
    assert!(!plain.contains("hunter2"), "SGR 8 leaked into capture: {plain:?}");
    assert!(plain.contains("pw:         ok"), "{plain:?}");

    // Also verify selection_text() and CopyMode on the restored scrollback blank SGR 8.
    let history = rebooted.scrollback_rows();
    let pw_abs_row = (0..history)
        .find(|&r| {
            let row = rebooted.read_row(r as i32 - history as i32);
            let s: String = row.cells.iter().map(|c| c.ch).collect();
            s.contains("pw:") && s.contains("ok")
        })
        .expect("restored pw row");
    rebooted.selection(SelectionOp::Start {
        col: 0,
        row: 0,
        right_half: false,
        kind: SelectionKind::Simple,
    });
    rebooted.selection(SelectionOp::SelectAll);
    let sel = rebooted.selection_text();
    assert!(!sel.contains("hunter2"), "SGR 8 leaked into selection_text: {sel:?}");
    assert!(sel.contains("pw:         ok"), "{sel:?}");

    let cm_snap = rebooted.enter_copy_mode();
    assert!(pw_abs_row < cm_snap.total_rows);
    let cm_row = rebooted.copy_row(pw_abs_row);
    let cm_text: String = cm_row.cells.iter().map(|c| c.ch).collect();
    assert!(!cm_text.contains("hunter2"), "SGR 8 leaked into CopyMode: {cm_text:?}");
    assert!(cm_text.contains("pw:         ok"), "{cm_text:?}");
}

#[test]
fn blocks_generation_tracks_mutations_and_ignores_in_place_updates() {
    let mut t = term(60, 8);
    let g0 = t.blocks_generation();

    // Without blocks, ordinary output does not bump blocks_generation.
    t.advance(b"hello world\r\n");
    assert_eq!(t.blocks_generation(), g0);

    // OSC 133 A/B/C/D transitions each bump blocks_generation.
    t.advance(b"\x1b]133;A\x07$ ");
    let g_a = t.blocks_generation();
    assert!(g_a > g0);

    t.advance(b"\x1b]133;B\x07");
    let g_b = t.blocks_generation();
    assert!(g_b > g_a);

    // Typing on the prompt line without scrolling does not bump blocks_generation.
    t.advance(b"echo hi");
    assert_eq!(t.blocks_generation(), g_b);

    t.advance(b"\r\n\x1b]133;C\x07");
    let g_c = t.blocks_generation();
    assert!(g_c > g_b);

    // First output on the running line bumps blocks_generation (col 0 -> >0).
    t.advance(b"frame 1");
    let g_out = t.blocks_generation();
    assert!(g_out > g_c);

    // In-place spinner updates on the same row (no scroll, col > 0) do NOT bump blocks_generation.
    t.advance(b"\rframe 22");
    assert_eq!(t.blocks_generation(), g_out);
    t.advance(b"\rframe 333");
    assert_eq!(t.blocks_generation(), g_out);

    // Advancing to a new output line DOES bump blocks_generation.
    t.advance(b"\r\nline 2\r\n");
    let g_nl = t.blocks_generation();
    assert!(g_nl > g_out);

    // Finishing the command bumps blocks_generation.
    t.advance(b"\x1b]133;D;0\x07");
    let g_d = t.blocks_generation();
    assert!(g_d > g_nl);

    let block_id = t.command_blocks()[0].id;

    // Folding / unfolding bumps blocks_generation.
    assert_eq!(t.toggle_block_fold(block_id), Some(true));
    let g_fold = t.blocks_generation();
    assert!(g_fold > g_d);
    assert_eq!(t.toggle_block_fold(block_id), Some(false));
    let g_unfold = t.blocks_generation();
    assert!(g_unfold > g_fold);

    // Scrolling history while blocks exist bumps blocks_generation.
    for i in 0..10 {
        t.advance(format!("scroll-{i}\r\n").as_bytes());
    }
    let g_scroll = t.blocks_generation();
    assert!(g_scroll > g_unfold);

    // Entering and exiting alt-screen while blocks exist bumps blocks_generation.
    t.advance(b"\x1b[?1049h");
    let g_alt_in = t.blocks_generation();
    assert!(g_alt_in > g_scroll);
    t.advance(b"\x1b[?1049l");
    let g_alt_out = t.blocks_generation();
    assert!(g_alt_out > g_alt_in);

    // Resizing while blocks exist bumps blocks_generation.
    t.resize(PaneSize {
        cols: 50,
        rows: 8,
        cell_width: 8,
        cell_height: 16,
    });
    let g_resize = t.blocks_generation();
    assert!(g_resize > g_alt_out);

    // Reset bumps blocks_generation.
    t.reset();
    assert!(t.blocks_generation() > g_resize);
}

#[test]
fn reconcile_blocks_scrollback_top_pin_and_zero_scrollback_stacking() {
    // 1. scrollback > 0: fast path stays intact on non-pruning writes, and ED 3 / RIS / shrink
    // still evict and unfold accurately.
    let mut t = Terminal::new(
        PaneSize {
            cols: 60,
            rows: 5,
            cell_width: 8,
            cell_height: 16,
        },
        EngineConfig {
            scrollback: 200,
            ..Default::default()
        },
    );
    t.advance(b"\x1b]133;A\x07$ \x1b]133;B\x07cmd1\r\n\x1b]133;C\x07out1\r\nout2\r\n\x1b]133;D;0\x07");
    let b1 = t.command_blocks()[0].id;
    assert_eq!(t.toggle_block_fold(b1), Some(true));
    // Push block 1 into scrollback and add block 2 on active screen.
    for i in 0..8 {
        t.advance(format!("pad-{i}\r\n").as_bytes());
    }
    t.advance(b"\x1b]133;A\x07$ \x1b]133;B\x07cmd2\r\n\x1b]133;C\x07live\r\n\x1b]133;D;0\x07");
    assert_eq!(t.command_blocks().len(), 2);
    assert!(t.command_blocks()[0].folded);

    // ED 3 clears scrollback: block 1 (in scrollback) must be evicted, block 2 stays.
    t.advance(b"\x1b[3J");
    let remaining = t.command_blocks();
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].command, "cmd2");

    // 1b. set_config shrinking scrollback invalidates scrollback_top_pin, evicts/unfolds,
    // and bumps blocks_generation.
    let mut shrink_t = Terminal::new(
        PaneSize {
            cols: 60,
            rows: 5,
            cell_width: 8,
            cell_height: 16,
        },
        EngineConfig {
            scrollback: 1_000,
            ..Default::default()
        },
    );
    // Block 1: fully pushed past the post-shrink scrollback window (will be evicted).
    shrink_t.advance(
        b"\x1b]133;A\x07$ \x1b]133;B\x07old_cmd\r\n\x1b]133;C\x07old_out\r\n\x1b]133;D;0\x07",
    );
    let old_id = shrink_t.command_blocks()[0].id;
    assert_eq!(shrink_t.toggle_block_fold(old_id), Some(true));
    // Block 2: prompt starts near top of scrollback, output spans > 700 lines so shrinking
    // scrollback prunes its prompt while keeping its tail (auto-unfolds).
    shrink_t.advance(b"\x1b]133;A\x07$ \x1b]133;B\x07span_cmd\r\n\x1b]133;C\x07");
    for i in 0..800 {
        shrink_t.advance(format!("span-line-{i}\r\n").as_bytes());
    }
    shrink_t.advance(b"\x1b]133;D;0\x07");
    let span_id = shrink_t.command_blocks()[1].id;
    assert_eq!(shrink_t.toggle_block_fold(span_id), Some(true));
    assert!(shrink_t.scrollback_top_pin.as_ref().is_some_and(vt::Tracked::has_value));

    let g_before_shrink = shrink_t.blocks_generation();
    shrink_t.set_config(EngineConfig {
        scrollback: 10,
        ..Default::default()
    });
    assert!(
        shrink_t.blocks_generation() > g_before_shrink,
        "shrinking scrollback must bump blocks_generation"
    );
    let after_shrink = shrink_t.command_blocks();
    assert!(
        !after_shrink.iter().any(|b| b.id == old_id),
        "old block must be evicted on scrollback shrink: {after_shrink:?}"
    );
    let span_block = after_shrink
        .iter()
        .find(|b| b.id == span_id)
        .expect("spanning block tail must survive");
    assert!(
        !span_block.folded,
        "spanning block whose prompt was pruned must auto-unfold"
    );

    // 1c. RIS (\x1bc) evicts blocks and bumps blocks_generation.
    let g_before_ris = shrink_t.blocks_generation();
    shrink_t.advance(b"\x1bc");
    assert!(
        shrink_t.blocks_generation() > g_before_ris,
        "RIS must bump blocks_generation"
    );
    assert!(
        shrink_t.command_blocks().is_empty(),
        "RIS must evict prior blocks: {:?}",
        shrink_t.command_blocks()
    );

    // 2. scrollback == 0: O(B) stacked clamping evicts older finished blocks clamped to row 0
    // while keeping the newest block at row 0.
    let mut z = Terminal::new(
        PaneSize {
            cols: 60,
            rows: 4,
            cell_width: 8,
            cell_height: 16,
        },
        EngineConfig {
            scrollback: 0,
            ..Default::default()
        },
    );
    for i in 0..8 {
        z.advance(
            format!("\x1b]133;A\x07$ \x1b]133;B\x07zcmd{i}\r\n\x1b]133;C\x07zout{i}\r\n\x1b]133;D;0\x07")
                .as_bytes(),
        );
    }
    let zblocks = z.command_blocks();
    assert!(!zblocks.is_empty());
    assert!(
        zblocks.len() <= 3,
        "older clamped row-0 blocks must be evicted: {zblocks:?}"
    );
    assert_eq!(zblocks.last().unwrap().command, "zcmd7");

    // 2b. Zero-scrollback Pass 2 clamping: two finished blocks with no output (end_col == 0)
    // placed on the bottom row survive Pass 1 when bulk-scrolled in one advance(), then Pass 2
    // evicts the older row-0 block, keeps the newest row-0 block, and bumps blocks_generation.
    let mut z2 = Terminal::new(
        PaneSize {
            cols: 60,
            rows: 4,
            cell_width: 8,
            cell_height: 16,
        },
        EngineConfig {
            scrollback: 0,
            ..Default::default()
        },
    );
    // Move to the bottom row (row 3) and create two finished no-output blocks on row 3.
    z2.advance(
        b"\r\n\r\n\r\n\x1b]133;A\x07$ \x1b]133;B\x07empty1\x1b]133;C\x07\x1b]133;D;0\x07\x1b]133;A\x07$ \x1b]133;B\x07empty2\x1b]133;C\x07\x1b]133;D;0\x07",
    );
    assert_eq!(z2.command_blocks().len(), 2);
    let g_before_bulk = z2.blocks_generation();
    // Bulk-scroll 3 lines in one advance(): delta == 3 == last_end_row, so both blocks pass
    // Pass 1 while both clamped at row 0; Pass 2 must evict empty1 and keep empty2.
    z2.advance(b"\r\n\r\n\r\n");
    assert!(
        z2.blocks_generation() > g_before_bulk,
        "Pass 2 row-0 eviction must bump blocks_generation"
    );
    let z2_blocks = z2.command_blocks();
    assert_eq!(z2_blocks.len(), 1, "Pass 2 must evict older row-0 block: {z2_blocks:?}");
    assert_eq!(z2_blocks[0].command, "empty2");
}

#[test]
fn folded_snapshot_cache_reuses_unchanged_frame_and_invalidates_on_change() {
    let mut t = term(60, 8);
    t.advance(
        b"\x1b]133;A\x07$ \x1b]133;B\x07mycmd\r\n\x1b]133;C\x07line1\r\nline2\r\nline3\r\nline4\r\n\x1b]133;D;0\x07$ ",
    );
    let id = t.command_blocks()[0].id;
    assert_eq!(t.toggle_block_fold(id), Some(true));

    let mut v1 = ClientView::default();
    let snap1 = t.snapshot(1, &mut v1).expect("initial folded snapshot");
    assert_eq!(snap1.frame.lines.len(), 8);
    let rebuilds_after_snap1 = t.folded_row_rebuilds;
    assert_eq!(rebuilds_after_snap1, 1);
    // Repeated snapshot on unchanged state returns None (zero dirty rows) without rebuilding.
    assert!(t.snapshot(1, &mut v1).is_none());
    assert_eq!(t.folded_row_rebuilds, rebuilds_after_snap1);

    // A second client attaching while unchanged hits the folded row cache and receives the exact
    // same rows without rebuilding.
    let mut v2 = ClientView::default();
    let snap2 = t.snapshot(1, &mut v2).expect("second client snapshot");
    assert_eq!(t.folded_row_rebuilds, rebuilds_after_snap1);
    assert_eq!(snap2.frame.lines.len(), snap1.frame.lines.len());
    for (a, b) in snap1.frame.lines.iter().zip(snap2.frame.lines.iter()) {
        assert_eq!(a.cells, b.cells);
        assert_eq!(a.clusters, b.clusters);
    }

    // New output invalidates the folded cache and updates the frame.
    t.advance(b"typed");
    let snap3 = t.snapshot(1, &mut v1).expect("post-output snapshot");
    assert!(t.folded_row_rebuilds > rebuilds_after_snap1);
    assert!(!snap3.frame.lines.is_empty());
    let has_typed = snap3
        .frame
        .lines
        .iter()
        .any(|r| r.cells.iter().map(|c| c.ch).collect::<String>().contains("typed"));
    assert!(has_typed);

    // Unfolding transitions cleanly back to unprojected vt::Render caching.
    assert_eq!(t.toggle_block_fold(id), Some(false));
    let snap4 = t.snapshot(1, &mut v1).expect("post-unfold snapshot");
    let all_text: String = snap4
        .frame
        .lines
        .iter()
        .map(|r| r.cells.iter().map(|c| c.ch).collect::<String>())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(all_text.contains("line1"), "{all_text:?}");
    assert!(all_text.contains("line4"), "{all_text:?}");
}

#[test]
fn render_style_cache_preserves_mixed_styles_resets_and_graphemes() {
    let mut t = term(60, 4);
    // Consecutive identical styles, alternating bold/italic/underline/256/RGB, resets, and
    // grapheme clusters (combining mark + wide CJK).
    t.advance(
        b"\x1b[1;31mAAA\x1b[22;3;38;5;200mBBB\x1b[4;38;2;10;20;30mCCC\x1b[0mDDD\x1b[1;31mEEE\r\ne\xcc\x81 \xe4\xb8\xad\r\n",
    );
    let mut view = ClientView::default();
    let snap = t.snapshot(1, &mut view).expect("styled snapshot");
    let row0 = &snap.frame.lines[0];
    // AAA: bold red
    assert_eq!(row0.cells[0].ch, 'A');
    assert_ne!(row0.cells[0].flags & cf::BOLD, 0);
    assert_eq!(row0.cells[0].fg, row0.cells[2].fg);
    assert_eq!(row0.cells[0].flags, row0.cells[2].flags);
    // BBB: italic 256-color (not bold)
    assert_eq!(row0.cells[3].ch, 'B');
    assert_eq!(row0.cells[3].flags & cf::BOLD, 0);
    assert_ne!(row0.cells[3].flags & cf::ITALIC, 0);
    assert_eq!(row0.cells[3].fg, row0.cells[5].fg);
    assert_eq!(row0.cells[3].fg, t.colors().palette[200]);
    // CCC: underline RGB(10,20,30)
    assert_eq!(row0.cells[6].ch, 'C');
    assert_ne!(row0.cells[6].flags & cf::UNDERLINE, 0);
    assert_eq!(row0.cells[6].fg, 0x0A141E);
    // DDD: reset (default flags)
    assert_eq!(row0.cells[9].ch, 'D');
    assert_eq!(row0.cells[9].flags & (cf::BOLD | cf::ITALIC | cf::UNDERLINE), 0);
    // EEE: reuses bold red style_id cleanly after reset
    assert_eq!(row0.cells[12].ch, 'E');
    assert_eq!(row0.cells[12].fg, row0.cells[0].fg);
    assert_eq!(row0.cells[12].flags, row0.cells[0].flags);

    // Row 1: combining grapheme cluster `e\u{0301}` and wide CJK `中`.
    let row1 = &snap.frame.lines[1];
    assert!(row1.clusters.iter().any(|&(col, ref s)| col == 0 && s == "e\u{0301}"));
    assert_eq!(row1.cells[2].ch, '中');
    assert_ne!(row1.cells[2].flags & cf::WIDE, 0);
}

#[test]
fn scrollback_scans_strictly_blank_sgr8_concealed_text() {
    // Use > 64 rows so Terminal::search exercises the formatter prefilter path, plus a short
    // terminal (< 32 rows) to exercise the direct cell-scan path.
    let mut t = Terminal::new(
        PaneSize {
            cols: 60,
            rows: 6,
            cell_width: 8,
            cell_height: 16,
        },
        EngineConfig {
            scrollback: 500,
            ..Default::default()
        },
    );
    t.advance(b"\x1b]133;A\x07$ \x1b]133;B\x07run-secret\r\n\x1b]133;C\x07");
    for i in 0..80 {
        if i == 20 {
            t.advance(b"prefix \x1b[8mTOP_SECRET_TOKEN\x1b[28m suffix VISIBLE_MARKER\r\n");
        } else if i == 40 {
            // Soft-wrapped visible needle across 60-col boundary.
            t.advance(b"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaWRAP_NEEDLE_SPLIT\r\n");
        } else {
            t.advance(format!("\x1b[32mline-{i:03} ordinary log entry\x1b[0m\r\n").as_bytes());
        }
    }
    t.advance(b"\x1b]133;D;0\x07\x1b]133;A\x07$ \x1b]133;B\x07");

    // 1. Terminal::search (Backward + Forward) must NEVER match concealed SGR 8 text,
    // MUST match blanked spaces, visible text on the same line, and soft-wrapped matches.
    assert!(!t.search(Some("TOP_SECRET_TOKEN"), SearchDirection::Backward));
    assert!(!t.search(Some("TOP_SECRET_TOKEN"), SearchDirection::Forward));
    assert!(t.search(Some("VISIBLE_MARKER"), SearchDirection::Backward));
    assert!(t.search(Some("WRAP_NEEDLE_SPLIT"), SearchDirection::Forward));
    assert!(t.search(Some("prefix                  suffix"), SearchDirection::Backward));

    // 2. Copy Mode search must NEVER match concealed SGR 8 text and MUST find visible needles.
    t.enter_copy_mode();
    t.copy_mode_key(CopyKey::Char('/'));
    for ch in "TOP_SECRET_TOKEN".chars() {
        t.copy_mode_key(CopyKey::Char(ch));
    }
    t.copy_mode_key(CopyKey::Enter);
    assert_eq!(t.copy_mode_snapshot().unwrap().match_count, 0);

    t.copy_mode_key(CopyKey::Char('/'));
    for ch in "VISIBLE_MARKER".chars() {
        t.copy_mode_key(CopyKey::Char(ch));
    }
    t.copy_mode_key(CopyKey::Enter);
    assert_eq!(t.copy_mode_snapshot().unwrap().match_count, 1);
    t.exit_copy_mode();

    // 3. block_output_text and block_failure_context must blank SGR 8.
    let block_id = t.command_blocks()[0].id;
    let block_text = t.block_output_text(block_id, 0).expect("block output");
    assert!(!block_text.contains("TOP_SECRET_TOKEN"), "{block_text:?}");
    assert!(block_text.contains("VISIBLE_MARKER"), "{block_text:?}");
    let fail = t.block_failure_context(block_id).expect("failure context");
    assert!(!fail.output_tail.contains("TOP_SECRET_TOKEN"), "{:?}", fail.output_tail);
    assert!(fail.output_tail.contains("VISIBLE_MARKER"), "{:?}", fail.output_tail);

    // 4. last_command (prompt_lines + export_lines(..., false)) must blank SGR 8.
    let last_cmd = t.last_command(120).expect("last command");
    assert!(!last_cmd.contains("TOP_SECRET_TOKEN"), "{last_cmd:?}");
    assert!(last_cmd.contains("VISIBLE_MARKER"), "{last_cmd:?}");

    // 5. Direct small-terminal (< 32 rows) search also blanks SGR 8.
    let mut small = term(40, 4);
    small.advance(b"open \x1b[8mSMALL_SECRET\x1b[28m end\r\n");
    assert!(!small.search(Some("SMALL_SECRET"), SearchDirection::Backward));
    assert!(small.search(Some("open              end"), SearchDirection::Backward));

    // 6. Multi-page SGR 8 fixture: style_id values are per-page in libghostty-vt, so page 0's
    // visible `\x1b[32m` style_id collides numerically with page 1's first `\x1b[8m` style_id.
    // All five extraction/search paths must reset their per-page style cache and blank page 1.
    let mut mp = Terminal::new(
        PaneSize {
            cols: 200,
            rows: 10,
            cell_width: 8,
            cell_height: 16,
        },
        EngineConfig {
            scrollback: 2_000,
            ..Default::default()
        },
    );
    mp.advance(b"\x1b]133;A\x07$ \x1b]133;B\x07mp-secret\r\n\x1b]133;C\x07");
    let page0_node = mp.vt.screen_ref(0, 0).expect("page 0 ref").node;
    let mut page1_y = None;
    for i in 0..500 {
        let cur_y = mp.vt.history() + mp.vt.cursor().1 as usize;
        if let Some(r) = mp.vt.screen_ref(0, cur_y as u32)
            && r.node != page0_node
        {
            page1_y = Some((cur_y, r.node));
            break;
        }
        mp.advance(format!("\x1b[32mpage0-visible-line-{i:04}\x1b[0m\r\n").as_bytes());
    }
    let (p1_y, page1_node) = page1_y.expect("expected output to spill onto a second Ghostty page");
    assert_ne!(page0_node, page1_node);
    // Write SGR 8 as the very first styled content on page 1.
    mp.advance(b"p1pre \x1b[8mPAGE1_SECRET_VALUE\x1b[28m p1post PAGE1_VISIBLE\r\n");
    mp.advance(b"\x1b]133;D;1\x07\x1b]133;A\x07$ \x1b]133;B\x07");
    assert_eq!(
        mp.vt.screen_ref(0, p1_y as u32).expect("page 1 line ref").node,
        page1_node
    );
    let p0_styled_ref = mp.vt.screen_ref(0, 1).expect("page 0 styled cell ref");
    let p1_hidden_ref = mp
        .vt
        .screen_ref(6, p1_y as u32)
        .expect("page 1 concealed cell ref");
    let p0_cell = vt::decode_plain_cell(vt::raw_cell(&p0_styled_ref).expect("page 0 raw cell"));
    let p1_cell = vt::decode_plain_cell(vt::raw_cell(&p1_hidden_ref).expect("page 1 raw cell"));
    assert!(p0_cell.has_styling && p1_cell.has_styling);
    assert_ne!(p0_cell.style_id, 0);
    assert_eq!(
        p0_cell.style_id, p1_cell.style_id,
        "fixture must exercise colliding nonzero per-page style_ids across pages 0 and 1"
    );

    assert!(!mp.search(Some("PAGE1_SECRET_VALUE"), SearchDirection::Backward));
    assert!(!mp.search(Some("PAGE1_SECRET_VALUE"), SearchDirection::Forward));
    // Query matching both a styled page-0 row and the concealed page-1 secret ensures
    // for_each_match visits page 0 first (populating its style cache) and still blanks page 1
    // instead of reusing page 0's colliding style_id.
    for dir in [SearchDirection::Backward, SearchDirection::Forward] {
        mp.search(None, dir);
        assert!(mp.search(Some("page0-visible-line-0000|PAGE1_SECRET_VALUE"), dir));
        let focused = mp
            .search
            .as_ref()
            .and_then(|s| s.focused)
            .expect("focused match on page 0");
        let focused_abs_y =
            usize::try_from(focused.0.line + mp.vt.history() as i32).expect("focused abs row");
        assert_ne!(focused_abs_y, p1_y);
        assert_eq!(
            mp.vt
                .screen_ref(0, focused_abs_y as u32)
                .expect("focused row ref")
                .node,
            page0_node
        );
        if dir == SearchDirection::Forward {
            // Advance past the page-0 match so forward search scans through page 1 and wraps
            // back to the same page-0 match without ever focusing the concealed page-1 secret.
            assert!(mp.search(Some("page0-visible-line-0000|PAGE1_SECRET_VALUE"), dir));
            let wrapped_focus = mp
                .search
                .as_ref()
                .and_then(|s| s.focused)
                .expect("wrapped focus on page 0");
            assert_eq!(wrapped_focus, focused);
        }
    }
    assert!(mp.search(Some("PAGE1_VISIBLE"), SearchDirection::Backward));

    mp.enter_copy_mode();
    mp.copy_mode_key(CopyKey::Char('/'));
    for ch in "PAGE1_SECRET_VALUE".chars() {
        mp.copy_mode_key(CopyKey::Char(ch));
    }
    mp.copy_mode_key(CopyKey::Enter);
    assert_eq!(mp.copy_mode_snapshot().unwrap().match_count, 0);
    mp.copy_mode_key(CopyKey::Char('/'));
    for ch in "PAGE1_VISIBLE".chars() {
        mp.copy_mode_key(CopyKey::Char(ch));
    }
    mp.copy_mode_key(CopyKey::Enter);
    assert_eq!(mp.copy_mode_snapshot().unwrap().match_count, 1);
    mp.exit_copy_mode();

    let mp_block_id = mp.command_blocks()[0].id;
    let mp_out = mp.block_output_text(mp_block_id, 0).expect("mp block output");
    assert!(!mp_out.contains("PAGE1_SECRET_VALUE"), "{mp_out:?}");
    assert!(mp_out.contains("PAGE1_VISIBLE"), "{mp_out:?}");

    let mp_fail = mp.block_failure_context(mp_block_id).expect("mp failure context");
    assert!(!mp_fail.output_tail.contains("PAGE1_SECRET_VALUE"), "{:?}", mp_fail.output_tail);
    assert!(mp_fail.output_tail.contains("PAGE1_VISIBLE"), "{:?}", mp_fail.output_tail);

    let mp_last = mp.last_command(120).expect("mp last command");
    assert!(!mp_last.contains("PAGE1_SECRET_VALUE"), "{mp_last:?}");
    assert!(mp_last.contains("PAGE1_VISIBLE"), "{mp_last:?}");
}

#[test]
fn blocks_generation_bumps_on_full_scrollback_prune_clear_screen_and_viewport_scroll() {
    // 1. Full-scrollback page prune invalidates scrollback_top_pin and bumps blocks_generation
    // even when a single advance() writes `page0_rows` lines so `vt.history()` is unchanged while
    // surviving active-screen blocks shift up.
    let make_prune_term = || {
        Terminal::new(
            PaneSize {
                cols: 200,
                rows: 4,
                cell_width: 8,
                cell_height: 16,
            },
            EngineConfig {
                scrollback: 1,
                ..Default::default()
            },
        )
    };
    let walk_to_page1 = |term: &mut Terminal| -> usize {
        let page0_node = term.vt.screen_ref(0, 0).expect("page 0 ref").node;
        for i in 0..500 {
            let cur_y = term.vt.history() + term.vt.cursor().1 as usize;
            if term
                .vt
                .screen_ref(0, cur_y as u32)
                .is_some_and(|r| r.node != page0_node)
            {
                return cur_y;
            }
            term.advance(format!("warm-{i}\r\n").as_bytes());
        }
        panic!("expected output to spill onto a second Ghostty page");
    };
    let keep_block_seq = b"\x1b]133;A\x07$ \x1b]133;B\x07keep\r\n\x1b]133;C\x07ok\r\n\x1b]133;D;0\x07";

    // Probe an identical terminal line-by-line to find the exact step right before page 0 prunes.
    let mut probe = make_prune_term();
    let page0_rows = walk_to_page1(&mut probe);
    probe.advance(keep_block_seq);
    let mut steps_before_prune = None;
    for i in 0..1_200 {
        let prev_hist = probe.vt.history();
        probe.advance(format!("tick-{i}\r\n").as_bytes());
        if probe.vt.history() <= prev_hist {
            steps_before_prune = Some(i);
            break;
        }
    }
    let steps_before_prune =
        steps_before_prune.expect("expected probe to trigger page 0 scrollback prune");

    let mut t = make_prune_term();
    assert_eq!(walk_to_page1(&mut t), page0_rows);
    t.advance(keep_block_seq);
    let keep_id = t.command_blocks()[0].id;
    assert!(t.scrollback_top_pin.as_ref().is_some_and(vt::Tracked::has_value));

    for i in 0..steps_before_prune {
        t.advance(format!("tick-{i}\r\n").as_bytes());
    }
    assert!(
        t.scrollback_top_pin.as_ref().is_some_and(vt::Tracked::has_value),
        "scrollback_top_pin should still be live right before the prune step"
    );

    let prev_hist = t.vt.history();
    let prev_gen = t.blocks_generation();
    let prev_blocks = t.command_blocks();
    let mut batch = String::new();
    for i in 0..page0_rows {
        batch.push_str(&format!("batch-{i}\r\n"));
    }
    t.advance(batch.as_bytes());

    let now_blocks = t.command_blocks();
    assert_eq!(
        t.vt.history(),
        prev_hist,
        "writing page0_rows lines across page 0 prune must yield zero net vt.history() change"
    );
    assert!(
        now_blocks.iter().any(|b| b.id == keep_id),
        "surviving block on page 1 must remain alive after page 0 prunes"
    );
    assert_ne!(
        now_blocks[0].prompt_abs_row, prev_blocks[0].prompt_abs_row,
        "surviving block prompt_abs_row must shift on prune"
    );
    assert!(
        t.blocks_generation() > prev_gen,
        "page prune with zero net history change and surviving blocks must bump blocks_generation"
    );

    // 2. clear_screen() with top > 0 and history == 0 shifts active blocks up to row 0 and
    // bumps blocks_generation.
    let mut cs = term(40, 6);
    cs.advance(b"above0\r\nabove1\r\n\x1b]133;A\x07$ \x1b]133;B\x07");
    assert_eq!(cs.vt.history(), 0);
    assert_eq!(cs.command_blocks()[0].prompt_abs_row, 2);
    let g_before_cs = cs.blocks_generation();
    cs.clear_screen();
    assert!(
        cs.blocks_generation() > g_before_cs,
        "clear_screen with top > 0 and live blocks must bump blocks_generation"
    );
    assert_eq!(cs.command_blocks()[0].prompt_abs_row, 0);

    // 3. Viewport scroll stays flat on blocks_generation when blocks are empty, and bumps
    // blocks_generation across all scroll paths when blocks exist.
    let mut empty = Terminal::new(
        PaneSize {
            cols: 40,
            rows: 4,
            cell_width: 8,
            cell_height: 16,
        },
        EngineConfig {
            scrollback: 100,
            ..Default::default()
        },
    );
    for i in 0..20 {
        empty.advance(format!("plain-{i}\r\n").as_bytes());
    }
    let g_empty = empty.blocks_generation();
    empty.scroll(ScrollCmd::PageUp);
    empty.scroll(ScrollCmd::Top);
    empty.scroll(ScrollCmd::Bottom);
    empty.wheel(3, 0, 0, 0);
    empty.scroll_to_bottom_if_needed();
    assert_eq!(
        empty.blocks_generation(),
        g_empty,
        "viewport scroll without blocks must not bump blocks_generation"
    );

    let mut sb = Terminal::new(
        PaneSize {
            cols: 40,
            rows: 4,
            cell_width: 8,
            cell_height: 16,
        },
        EngineConfig {
            scrollback: 100,
            ..Default::default()
        },
    );
    sb.advance(b"\x1b]133;A\x07$ \x1b]133;B\x07first\r\n\x1b]133;C\x07FIND_TOP\r\n\x1b]133;D;0\x07");
    for i in 0..15 {
        sb.advance(format!("pad-{i}\r\n").as_bytes());
    }
    sb.advance(b"\x1b]133;A\x07$ \x1b]133;B\x07second\r\n\x1b]133;C\x07out2\r\n\x1b]133;D;0\x07");

    let g0 = sb.blocks_generation();
    sb.scroll(ScrollCmd::Lines(3));
    let g1 = sb.blocks_generation();
    assert!(g1 > g0);

    sb.scroll(ScrollCmd::Top);
    let g2 = sb.blocks_generation();
    assert!(g2 > g1);

    sb.scroll(ScrollCmd::Bottom);
    let g3 = sb.blocks_generation();
    assert!(g3 > g2);

    sb.wheel(2, 0, 0, 0);
    let g4 = sb.blocks_generation();
    assert!(g4 > g3);

    assert!(sb.scroll_to_bottom_if_needed());
    let g5 = sb.blocks_generation();
    assert!(g5 > g4);

    // No-op scroll_to_bottom_if_needed at bottom does not bump.
    assert!(!sb.scroll_to_bottom_if_needed());
    assert_eq!(sb.blocks_generation(), g5);

    // PrevPrompt / NextPrompt (jump_prompt) bump blocks_generation.
    sb.scroll(ScrollCmd::PrevPrompt);
    let g6 = sb.blocks_generation();
    assert!(g6 > g5);
    sb.scroll(ScrollCmd::NextPrompt);
    let g7 = sb.blocks_generation();
    assert!(g7 > g6);

    // search -> scroll_to_point bumps blocks_generation when scrolling to a match off-screen.
    assert!(sb.search(Some("FIND_TOP"), SearchDirection::Backward));
    let g8 = sb.blocks_generation();
    assert!(g8 > g7);
}

#[test]
fn extract_row_plain_preserves_styled_trailing_spaces_before_concealed_blanks() {
    let mut t = term(30, 4);
    t.advance(b"\x1b]133;A\x07$ \x1b]133;B\x07cmd\r\n\x1b]133;C\x07");
    // Line 0: "foo" + two green-bg trailing spaces + three concealed blank cells.
    // The concealed blanks are past `last_non_blank_len` and must NOT strip the styled spaces.
    t.advance(b"foo\x1b[42m  \x1b[0m\x1b[8m   \x1b[28m\r\n");
    // Line 1: "bar" + concealed non-space secret at end -> must be blanked and trimmed to "bar".
    t.advance(b"bar\x1b[8mSECRET\x1b[28m\r\n");
    t.advance(b"\x1b]133;D;0\x07");

    let block_id = t.command_blocks()[0].id;
    let out = t.block_output_text(block_id, 0).expect("block output");
    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(lines[0], "foo  ", "styled trailing spaces must be preserved: {lines:?}");
    assert_eq!(lines[1], "bar", "trailing concealed secret must be blanked and trimmed: {lines:?}");
}

#[test]
fn scrollback_search_finds_soft_wrapped_non_ascii_ech_and_space_combining_marks() {
    // 1. Soft-wrapped non-ASCII row with trailing blank cells on >= 32-row scrollback must not
    // be skipped by search_candidate_lines (PLAIN trims trailing spaces, yet the remaining
    // multi-byte UTF-8 byte length is still >= cols).
    let mut t = Terminal::new(
        PaneSize {
            cols: 20,
            rows: 6,
            cell_width: 8,
            cell_height: 16,
        },
        EngineConfig {
            scrollback: 200,
            ..Default::default()
        },
    );
    for i in 0..40 {
        t.advance(format!("pad-{i:02}\r\n").as_bytes());
    }
    // 18 columns of 2-byte UTF-8 (`é` x 18 = 36 UTF-8 bytes >= 20 cols) + 2 spaces + "NEXT"
    // soft-wraps onto the next row while ending in 2 trailing spaces that PLAIN trims.
    let mut seq = String::new();
    for _ in 0..18 {
        seq.push('é');
    }
    seq.push_str("  NEXT\r\n");
    t.advance(seq.as_bytes());
    // Also verify overwriting a non-blank cell near the right margin with space on a wrapped
    // non-ASCII row preserves the wrap and matches across the resulting 3 spaces.
    let mut ov_seq = String::new();
    for _ in 0..17 {
        ov_seq.push('é');
    }
    ov_seq.push_str("X  CONT");
    t.advance(ov_seq.as_bytes());
    t.advance(b"\x1b[1A\x1b[18G \x1b[1B\r\n");
    for i in 0..10 {
        t.advance(format!("after-{i:02}\r\n").as_bytes());
    }
    let total1 = t.vt.history() + t.rows;
    let refs1 = t
        .vt
        .row_refs(0, (total1 - 1) as u32)
        .expect("row refs for wrapped non-ASCII test");
    let re1 = regex::Regex::new("é  NEXT").unwrap();
    assert!(
        t.vt.search_candidate_lines(&refs1, &re1, t.cols).is_some(),
        "formatter prefilter must stay active (not fall back) for wrapped non-ASCII test"
    );
    assert!(
        t.search(Some("é  NEXT"), SearchDirection::Backward),
        "search must find match spanning trailing spaces on soft-wrapped non-ASCII row"
    );
    assert!(
        t.search(Some("é   CONT"), SearchDirection::Backward),
        "search must find match spanning space-erased trailing cells on soft-wrapped non-ASCII row"
    );

    // 2. Combining mark attached to a space-base cell (`' '` + U+0301) on >= 32-row scrollback
    // must be found by Terminal::search even when PLAIN formatting strips it.
    let mut t2 = Terminal::new(
        PaneSize {
            cols: 30,
            rows: 6,
            cell_width: 8,
            cell_height: 16,
        },
        EngineConfig {
            scrollback: 200,
            ..Default::default()
        },
    );
    t2.advance(b"\x1b[?2027h");
    for i in 0..40 {
        if i == 15 {
            // Trailing space + combining acute accent (U+0301) after ASCII prefix.
            t2.advance("prefix \u{0301}\r\n".as_bytes());
        } else if i == 25 {
            // Trailing space + combining acute accent (U+0301) after non-ASCII prefix.
            t2.advance("café \u{0301}\r\n".as_bytes());
        } else {
            t2.advance(format!("row-{i:02} ordinary ascii\r\n").as_bytes());
        }
    }
    let total2 = t2.vt.history() + t2.rows;
    let refs2 = t2
        .vt
        .row_refs(0, (total2 - 1) as u32)
        .expect("row refs for combining-mark test");
    let re2 = regex::Regex::new(" \u{0301}").unwrap();
    let cands2 = t2
        .vt
        .search_candidate_lines(&refs2, &re2, t2.cols)
        .expect("formatter prefilter must stay active for combining-mark test");
    assert!(
        cands2.contains(&15),
        "row 15 with space + combining mark must be a candidate: {cands2:?}"
    );
    assert!(
        cands2.contains(&25),
        "row 25 with non-ASCII prefix + space + combining mark must be a candidate: {cands2:?}"
    );
    let re_cafe = regex::Regex::new("café \u{0301}").unwrap();
    let cands_cafe = t2
        .vt
        .search_candidate_lines(&refs2, &re_cafe, t2.cols)
        .expect("formatter prefilter must stay active for non-ASCII prefix combining-mark test");
    assert!(
        cands_cafe.contains(&25),
        "row 25 must be a candidate for non-ASCII prefix query: {cands_cafe:?}"
    );
    assert!(
        t2.search(Some(" \u{0301}"), SearchDirection::Backward),
        "search must find combining mark attached to space-base cell on >= 32-row scrollback"
    );
    assert!(
        t2.search(Some(" \u{0301}"), SearchDirection::Forward),
        "forward search must also find space + combining mark"
    );
    assert!(
        t2.search(Some("café \u{0301}"), SearchDirection::Backward),
        "backward search must find non-ASCII prefix + space + combining mark"
    );
    assert!(
        t2.search(Some("café \u{0301}"), SearchDirection::Forward),
        "forward search must find non-ASCII prefix + space + combining mark"
    );
}

#[test]
fn blocks_generation_bumps_on_scroll_and_ed3_in_single_advance_with_zero_net_history_change() {
    let mut t = term(40, 6);
    t.advance(
        b"above0\r\nabove1\r\n\x1b]133;A\x07$ \x1b]133;B\x07keep\r\n\x1b]133;C\x07ok\r\n\x1b]133;D;0\x07",
    );
    assert_eq!(t.vt.history(), 0);
    let prev_blocks = t.command_blocks();
    assert_eq!(prev_blocks.len(), 1);
    assert_eq!(prev_blocks[0].prompt_abs_row, 2);
    let prev_hist = t.vt.history();
    let prev_gen = t.blocks_generation();

    // Scroll 2 rows into scrollback and immediately erase scrollback in one advance():
    // net vt.history() stays 0 while the surviving active-screen block shifts up to row 0.
    t.advance(b"\x1b[2S\x1b[3J");

    let now_blocks = t.command_blocks();
    assert_eq!(t.vt.history(), prev_hist);
    assert_eq!(now_blocks.len(), 1);
    assert_eq!(now_blocks[0].id, prev_blocks[0].id);
    assert_eq!(now_blocks[0].prompt_abs_row, 0);
    assert_ne!(now_blocks[0].prompt_abs_row, prev_blocks[0].prompt_abs_row);
    assert!(
        t.blocks_generation() > prev_gen,
        "combined scroll + ED3 with zero net history change must bump blocks_generation"
    );
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn discard_scrollback_in_copy_mode_with_folded_block_bumps_fold_and_blocks_generations() {
    let mut t = term(40, 10);
    run_shell_cmd(&mut t, "foldme", "out1\r\nout2\r\nout3\r\nout4\r\n", 0, 5);
    assert_eq!(t.vt.history(), 0);
    let block_id = t.command_blocks()[0].id;
    assert_eq!(t.toggle_block_fold(block_id), Some(true));
    assert!(t.fold_projection_active());

    let mut view = ClientView::default();
    let _ = t.snapshot(1, &mut view).expect("folded snapshot");

    t.enter_copy_mode();
    assert!(t.copy_mode_snapshot().is_some());
    assert!(!t.fold_projection_active());
    let _ = t.snapshot(1, &mut view).expect("copy-mode snapshot");

    let prev_fold_gen = t.fold_generation;
    let prev_blocks_gen = t.blocks_generation();

    t.discard_scrollback();

    assert!(t.copy_mode_snapshot().is_none());
    assert!(t.fold_projection_active());
    assert!(
        t.fold_generation > prev_fold_gen,
        "discard_scrollback exiting copy mode with a folded block must bump fold_generation"
    );
    assert!(
        t.blocks_generation() > prev_blocks_gen,
        "discard_scrollback exiting copy mode with a folded block must bump blocks_generation"
    );
    let blocks = t.command_blocks();
    assert_eq!(blocks.len(), 1);
    assert!(blocks[0].folded);
    let after = t.snapshot(1, &mut view).expect("post-discard snapshot");
    let after_text: String = after
        .frame
        .lines
        .iter()
        .map(|r| r.cells.iter().map(|c| c.ch).collect::<String>())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        !after_text.contains("out2"),
        "post-discard folded frame must hide folded output lines: {after_text:?}"
    );
}

#[test]
fn search_preserves_soft_wrap_across_2048_row_chunk_boundary() {
    let mut t = Terminal::new(
        PaneSize {
            cols: 20,
            rows: 10,
            cell_width: 8,
            cell_height: 16,
        },
        EngineConfig {
            scrollback: 3_000,
            ..Default::default()
        },
    );
    let mut seed = Vec::with_capacity(2_100 * 16);
    for i in 0..2_047usize {
        seed.extend_from_slice(format!("r{i:04}\r\n").as_bytes());
    }
    // Row 2047 fills all 20 columns and soft-wraps onto row 2048 with "NEXT".
    seed.extend_from_slice(b"0123456789abcdefghijNEXT\r\n");
    for i in 0..10usize {
        seed.extend_from_slice(format!("tail-{i}\r\n").as_bytes());
    }
    t.advance(&seed);

    let r2047 = t.vt.screen_ref(0, 2_047).expect("row 2047 ref");
    let r2048 = t.vt.screen_ref(0, 2_048).expect("row 2048 ref");
    assert!(
        vt::row_wrapped(&r2047),
        "row 2047 must soft-wrap across the 2048-row chunk boundary"
    );
    assert!(!vt::row_wrapped(&r2048), "row 2048 must end the wrapped line");

    assert!(
        t.search(Some("ghijNEXT"), SearchDirection::Forward),
        "match spanning the 2047->2048 chunk boundary wrap must be found"
    );
    assert!(
        !t.search(Some("^NEXT"), SearchDirection::Forward),
        "start-anchored query must not match a soft-wrap continuation at row 2048"
    );
}

#[test]
fn search_skips_prefilter_when_deccolm_widens_vt_beyond_pane_cols() {
    let mut t = Terminal::new(
        PaneSize {
            cols: 80,
            rows: 10,
            cell_width: 8,
            cell_height: 16,
        },
        EngineConfig {
            scrollback: 200,
            ..Default::default()
        },
    );
    // Enable DEC mode 40 (allow 80/132 column switching) and DEC mode 3 (DECCOLM -> 132 cols).
    t.advance(b"\x1b[?40h\x1b[?3h");
    assert_eq!(t.cols, 80);
    assert_eq!(t.vt.cols(), 132);
    for i in 0..40usize {
        if i == 10 {
            t.advance(b"hit\r\n");
        } else {
            t.advance(format!("row-{i:02}\r\n").as_bytes());
        }
    }
    let total = t.vt.history() + t.rows;
    let refs = t.vt.row_refs(0, (total - 1) as u32).expect("refs");
    let re = regex::Regex::new("^hit {77}$").unwrap();
    assert!(
        t.vt.search_candidate_lines(&refs, &re, t.cols).is_none(),
        "prefilter must bail out when VT width differs from scanner width"
    );
    assert!(
        t.search(Some("^hit {77}$"), SearchDirection::Forward),
        "exact scanner must find 80-column anchored match when DECCOLM widened VT to 132"
    );
}

#[test]
fn search_finds_match_across_concealed_del_end_to_end() {
    let mut t = Terminal::new(
        PaneSize {
            cols: 40,
            rows: 10,
            cell_width: 8,
            cell_height: 16,
        },
        EngineConfig {
            scrollback: 200,
            ..Default::default()
        },
    );
    for i in 0..40usize {
        if i == 12 {
            t.advance(b"left\x1b[8m\x7f\x1b[28mright\r\n");
        } else {
            t.advance(format!("line-{i:02}\r\n").as_bytes());
        }
    }
    assert!(
        t.search(Some("left right"), SearchDirection::Forward),
        "search must match space-blanked SGR 8 DEL cell on >= 32-row scrollback"
    );
}

#[test]
fn blocks_generation_bumps_when_inline_output_tail_changes_at_fixed_cursor() {
    let mut t = term(60, 10);
    // Inline OSC 133;C (no newline before C), followed by newline leaving cursor at col 0 on
    // output_abs + 1 while the output row's tail is still unchanged.
    t.advance(b"\x1b]133;A\x07$ \x1b]133;B\x07echo\x1b]133;C\x07\r\n");
    let before = t.command_blocks();
    assert_eq!(before.len(), 1);
    assert_eq!(before[0].phase, BlockPhase::Running);
    assert_eq!(before[0].total_output_lines, 0);
    let gen_before = t.blocks_generation();
    let cursor_before = t.vt.cursor();
    assert_eq!(cursor_before.0, 0);

    // Move up to the output row tail, write text, and restore the exact cursor position in one
    // advance(): history, rows, and cursor coordinates are all unchanged, yet the block gained
    // output.
    t.advance(b"\x1b7\x1b[1A\x1b[7Gout\x1b8");
    assert_eq!(t.vt.cursor(), cursor_before);
    let after = t.command_blocks();
    assert_eq!(after[0].total_output_lines, 1);
    assert!(
        t.blocks_generation() > gen_before,
        "editing inline output tail at fixed cursor must bump blocks_generation"
    );
}

#[test]
fn blocks_generation_bumps_after_in_place_scroll_region_shift() {
    let mut t = Terminal::new(
        PaneSize {
            cols: 40,
            rows: 8,
            cell_width: 8,
            cell_height: 16,
        },
        EngineConfig {
            scrollback: 200,
            ..Default::default()
        },
    );
    // Row 0 header, rows 1..=5 hold a completed block inside a scroll region starting at row 2
    // (1-based: top=2, bottom=6).
    t.advance(b"header\r\n\r\n\x1b]133;A\x07$ \x1b]133;B\x07cmd\r\n\x1b]133;C\x07ok\r\n\x1b]133;D;0\x07");
    // Set DECSTBM rows 2..=6 and place cursor at the bottom margin (row 6, col 1).
    t.advance(b"\x1b[2;6r\x1b[6;1H");
    let before = t.command_blocks();
    assert_eq!(before.len(), 1);
    let hist_before = t.vt.history();
    let cursor_before = t.vt.cursor();
    let gen_before = t.blocks_generation();

    // Line feed at bottom margin scrolls rows 2..=6 up in-place without changing history or cursor.
    t.advance(b"\n");
    assert_eq!(t.vt.history(), hist_before);
    assert_eq!(t.vt.cursor(), cursor_before);
    let after = t.command_blocks();
    assert_eq!(after.len(), 1);
    assert_eq!(after[0].prompt_abs_row + 1, before[0].prompt_abs_row);
    assert!(
        t.blocks_generation() > gen_before,
        "in-place DECSTBM scroll region shift must bump blocks_generation"
    );
}

#[test]
fn blocks_generation_bumps_when_finished_block_final_row_soft_wraps() {
    let mut t = term(20, 8);
    // Finish a block with a short output line (no newline before D so cursor remains on its final
    // row, or move back to that row and soft-wrap it without scrolling).
    t.advance(b"\x1b]133;A\x07$ \x1b]133;B\x07cmd\r\n\x1b]133;C\x07short\x1b]133;D;0\x07");
    let before = t.command_blocks();
    assert_eq!(before.len(), 1);
    assert_eq!(before[0].phase, BlockPhase::Finished);
    assert_eq!(before[0].total_output_lines, 1);
    let end_before = before[0].end_abs_row;
    let hist_before = t.vt.history();
    let gen_before = t.blocks_generation();

    // Write enough characters on the finished block's final row to soft-wrap it onto the next row
    // without scrolling history.
    t.advance(b"0123456789abcdefWRAP");
    assert_eq!(t.vt.history(), hist_before);
    let after = t.command_blocks();
    assert_eq!(after[0].end_abs_row, end_before + 1);
    assert_eq!(after[0].total_output_lines, 2);
    assert!(
        t.blocks_generation() > gen_before,
        "soft-wrapping a finished block's final row must bump blocks_generation"
    );
}

#[test]
fn block_output_text_small_cap_on_large_block_preserves_prefix() {
    let mut t = Terminal::new(
        PaneSize {
            cols: 40,
            rows: 10,
            cell_width: 8,
            cell_height: 16,
        },
        EngineConfig {
            scrollback: 2_000,
            ..Default::default()
        },
    );
    t.advance(b"\x1b]133;A\x07$ \x1b]133;B\x07big\r\n\x1b]133;C\x07");
    let mut body = Vec::with_capacity(1_000 * 16);
    for i in 0..1_000usize {
        body.extend_from_slice(format!("line-{i:04}\r\n").as_bytes());
    }
    body.extend_from_slice(b"\x1b]133;D;0\x07");
    t.advance(&body);

    let id = t.command_blocks()[0].id;
    assert_eq!(t.block_output_text(id, 1).as_deref(), Some("l"));
    assert_eq!(
        t.block_output_text(id, 15).as_deref(),
        Some("line-0000\nline-")
    );
}

#[test]
fn active_top_continues_wrap_matches_extend_end_abs_across_active_mutations() {
    let cases: &[(&str, &[u8])] = &[
        ("ed2", b"\x1b[2J"),
        ("ed1", b"\x1b[1J"),
        ("el0_row0", b"\x1b[H\x1b[K"),
        ("el2_row0", b"\x1b[H\x1b[2K"),
        ("il_row0", b"\x1b[H\x1b[L"),
        ("dl_row0", b"\x1b[H\x1b[M"),
        ("scroll_down", b"\x1b[T"),
        ("scroll_up", b"\x1b[S"),
        ("newline_scroll", b"\r\n\r\n\r\n\r\n\r\n\r\n\r\n\r\n"),
    ];
    for &(name, seq) in cases {
        let mut t = Terminal::new(
            PaneSize {
                cols: 20,
                rows: 6,
                cell_width: 8,
                cell_height: 16,
            },
            EngineConfig {
                scrollback: 200,
                ..Default::default()
            },
        );
        // Finish a block mid-row and wrap its final line across history into active row 0.
        t.advance(b"\x1b]133;A\x07$ \x1b]133;B\x07cmd\r\n\x1b]133;C\x07seed\x1b]133;D;0\x07");
        t.advance(&[b'x'; 20 * 10 + 5]);
        assert!(t.vt.history() > 0, "{name}: expected scrollback history");
        assert!(
            t.active_top_continues_wrap(),
            "{name}: expected active row 0 to continue wrap"
        );
        let gen_before = t.blocks_generation();
        let end_before = t.command_blocks()[0].end_abs_row;

        t.advance(seq);
        let history = t.vt.history();
        let end_after = t.command_blocks()[0].end_abs_row;
        if !t.active_top_continues_wrap() {
            assert!(
                end_after < history,
                "{name}: extend_end_abs_across_wraps crossed into active screen (end={end_after}, history={history}) despite !active_top_continues_wrap()"
            );
            if end_before >= history {
                assert!(
                    t.blocks_generation() > gen_before,
                    "{name}: breaking active wrap continuation must bump blocks_generation"
                );
            }
        }
    }
}

#[test]
fn finished_unfolded_block_streaming_wrap_skips_historical_walk_on_writes() {
    let mut t = Terminal::new(
        PaneSize {
            cols: 20,
            rows: 8,
            cell_width: 8,
            cell_height: 16,
        },
        EngineConfig {
            scrollback: 2_000,
            ..Default::default()
        },
    );
    // Finish an unfolded block mid-row with no trailing newline.
    t.advance(b"\x1b]133;A\x07$ \x1b]133;B\x07cmd\r\n\x1b]133;C\x07seed\x1b]133;D;0\x07");
    assert_eq!(t.blocks.len(), 1);
    assert!(!t.blocks[0].folded);

    // Push the finished block's anchors deep into scrollback while continuously wrapping its final
    // logical line across 400 rows.
    t.advance(&vec![b'a'; 20 * 400]);
    assert!(
        t.blocks[0]
            .end_anchor
            .as_ref()
            .is_some_and(|a| a.has_value() && a.active_point().is_none()),
        "end_anchor must live in scrollback history"
    );
    assert!(
        !t.blocks[0].fully_in_scrollback,
        "block whose wrap chain still crosses into active screen must stay active"
    );

    // Subsequent writes extending the same wrapped line must not walk historical rows via
    // screen_ref, while still bumping blocks_generation and preserving exact reader metadata.
    let gen_before = t.blocks_generation();
    let hist_before = t.vt.history();
    vt::reset_test_screen_ref_probes();
    for _ in 0..25 {
        t.advance(&[b'b'; 20]);
    }
    assert_eq!(
        vt::test_screen_ref_probes().0,
        0,
        "advance() must not walk historical scrollback rows for a finished block's wrap chain"
    );
    assert_eq!(t.vt.history(), hist_before + 25);
    assert!(
        t.blocks_generation() > gen_before,
        "blocks_generation must bump as the active wrap tail grows"
    );
    let views = t.command_blocks();
    assert_eq!(views.len(), 1);
    let expected_end = t.vt.history() + usize::from(t.vt.cursor().1);
    assert_eq!(views[0].end_abs_row, expected_end);

    // Ending the wrapped line and scrolling it past active row 0 seals the block in scrollback
    // without walking history.
    vt::reset_test_screen_ref_probes();
    t.advance(b"\r\n1\r\n2\r\n3\r\n4\r\n5\r\n6\r\n7\r\n8\r\n9\r\n");
    assert_eq!(
        vt::test_screen_ref_probes().0,
        0,
        "archiving a finished block once active wrap continuation breaks must not walk history"
    );
    assert!(
        t.blocks[0].fully_in_scrollback,
        "finished block must archive once active row 0 is no longer a wrap continuation"
    );
    let sealed_end = t.command_blocks()[0].end_abs_row;
    assert_eq!(sealed_end, expected_end);
}

#[test]
fn forward_search_early_match_does_not_extend_trailing_wrapped_line_at_chunk_boundary() {
    let mut t = Terminal::new(
        PaneSize {
            cols: 20,
            rows: 10,
            cell_width: 8,
            cell_height: 16,
        },
        EngineConfig {
            scrollback: 4_000,
            ..Default::default()
        },
    );
    let mut seed = Vec::with_capacity(2_600 * 24);
    // Line 0 (screen row 0) matches the forward query immediately.
    seed.extend_from_slice(b"NEEDLE_HIT\r\n");
    // Rows 1..2047 are complete non-matching lines.
    for i in 1..2_047usize {
        seed.extend_from_slice(format!("r{i:04}\r\n").as_bytes());
    }
    // Row 2047 begins a 500-row soft-wrapped logical line spanning rows 2047..=2546, containing
    // a match across the 2047->2048 boundary and another match on its final row.
    seed.extend_from_slice(b"0123456789abcdefNEED");
    seed.extend_from_slice(b"LE_HIT");
    seed.extend_from_slice(&vec![b'z'; 20 * 498 - 6]);
    seed.extend_from_slice(b"TAIL_NEEDLE_HIT\r\n");
    for i in 0..10usize {
        seed.extend_from_slice(format!("after-{i}\r\n").as_bytes());
    }
    t.advance(&seed);

    let r2047 = t.vt.screen_ref(0, 2_047).expect("row 2047");
    let r2546 = t.vt.screen_ref(0, 2_546).expect("row 2546");
    assert!(vt::row_wrapped(&r2047), "row 2047 must soft-wrap");
    assert!(!vt::row_wrapped(&r2546), "row 2546 must terminate the 500-row wrapped line");

    let top = -(t.vt.history() as i32);
    let bottom = t.rows as i32 - 1;
    let re = regex::Regex::new("NEEDLE_HIT").unwrap();

    // Stopping on the first match must not fetch any rows past the initial 2048-row chunk
    // (row index 2047).
    vt::reset_test_screen_ref_probes();
    let first_only = find_matches(&t, &re, top, bottom, 1);
    let (_, max_probed_y) = vt::test_screen_ref_probes();
    assert_eq!(first_only.len(), 1);
    assert_eq!(first_only[0].0, Point::new(top, 0));
    assert!(
        max_probed_y.is_some_and(|y| y <= 2_047),
        "early-exit forward search must not extend across row 2047 (max_probed_y={max_probed_y:?})"
    );

    // Continuing past line 0 lazily extends the trailing 500-row wrapped line and finds both
    // the boundary-spanning match (2047->2048) and the tail match on row 2546.
    let all = find_matches(&t, &re, top, bottom, 10);
    assert_eq!(all.len(), 3, "expected line 0, boundary-spanning, and tail matches: {all:?}");
    assert_eq!(all[0].0.line, top);
    assert_eq!(all[1].0.line, top + 2_047);
    assert_eq!(all[1].1.line, top + 2_048);
    assert_eq!(all[2].0.line, top + 2_546);
}

#[test]
fn grid_fallback_preserves_escaped_trailing_space_and_allows_late_633e() {
    // 1. No 633;E: grid fallback keeps escaped trailing space in lens_command_line.
    let mut t = term(80, 10);
    t.set_lens_capture_enabled(true);
    t.advance(b"\x1b]133;A\x07$ \x1b]133;B\x07rg foo\\ \x1b]133;C\x07\r\nout\r\n\x1b]133;D;0\x07");
    let snap = t
        .drain_events()
        .into_iter()
        .find_map(|e| match e {
            TermEvent::CommandLensReady(s) => Some(*s),
            _ => None,
        })
        .expect("lens snapshot");
    assert_eq!(snap.command_line.as_deref(), Some("rg foo\\ "));
    let blocks = t.command_blocks();
    assert_eq!(blocks[0].command, "rg foo\\");

    // 2. Late 633;E after 133;C overrides grid-derived lens_command_line.
    let mut t2 = term(80, 10);
    t2.set_lens_capture_enabled(true);
    t2.advance(
        b"\x1b]133;A\x07$ \x1b]133;B\x07rg bar\\\x1b]133;C\x07\x1b]633;E;rg bar\\ \x07\r\nout\r\n\x1b]133;D;0\x07",
    );
    let snap2 = t2
        .drain_events()
        .into_iter()
        .find_map(|e| match e {
            TermEvent::CommandLensReady(s) => Some(*s),
            _ => None,
        })
        .expect("lens snapshot with late 633;E");
    assert_eq!(snap2.command_line.as_deref(), Some("rg bar\\ "));
}

#[test]
fn tab_boundaries_stay_aligned_across_wrap_and_rejoin_resize() {
    let mut t = term(26, 12);
    t.set_lens_capture_enabled(true);
    t.advance(b"\x1b]133;A\x07$ \x1b]133;B\x07\x1b]633;E;gh pr list\x07\r\n\x1b]133;C\x07");
    // Wraps across two rows at width 26 with tabs on both physical rows.
    t.advance(b"#42\tAdd lenses\tfeat/cmd\tOPEN\r\n");
    // Widen so the wrapped logical line rejoins onto a single row before OSC 133;D.
    t.resize(PaneSize {
        cols: 80,
        rows: 12,
        cell_width: 8,
        cell_height: 16,
    });
    t.advance(b"\x1b]133;D;0\x07");
    let snap = t
        .drain_events()
        .into_iter()
        .find_map(|e| match e {
            TermEvent::CommandLensReady(s) => Some(*s),
            _ => None,
        })
        .expect("lens snapshot");
    let line = snap.lines.first().expect("gh pr list line");
    assert_eq!(
        line.tab_fields,
        vec!["#42", "Add lenses", "feat/cmd", "OPEN"],
        "text={:?}",
        line.text
    );

    // Overwriting one tab cell suppresses partial tab_fields for that logical line.
    let mut t2 = term(80, 10);
    t2.set_lens_capture_enabled(true);
    t2.advance(b"\x1b]133;A\x07$ \x1b]133;B\x07\x1b]633;E;gh pr list\x07\r\n\x1b]133;C\x07");
    t2.advance(b"1\t2\t3\rXXXX\r\n\x1b]133;D;0\x07");
    let snap2 = t2
        .drain_events()
        .into_iter()
        .find_map(|e| match e {
            TermEvent::CommandLensReady(s) => Some(*s),
            _ => None,
        })
        .expect("lens snapshot 2");
    assert!(
        snap2.lines[0].tab_fields.is_empty(),
        "overwritten tab must drop partial tab_fields: {:?}",
        snap2.lines[0]
    );
}

#[test]
fn tab_span_crossing_soft_wrap_after_narrowing_stays_valid() {
    let mut t = term(80, 12);
    t.set_lens_capture_enabled(true);
    t.advance(b"\x1b]133;A\x07$ \x1b]133;B\x07\x1b]633;E;gh pr list\x07\r\n\x1b]133;C\x07");
    // "#42" occupies cols 0..3; tab expands to cols 3..8 (width 5).
    t.advance(b"#42\tAdd lenses\tfeat/cmd\tOPEN\r\n");
    // Narrow to width 6 so the first tab splits across rows: cols 3..6 on row 0, cols 0..2 on row 1.
    t.resize(PaneSize {
        cols: 6,
        rows: 24,
        cell_width: 8,
        cell_height: 16,
    });
    let blocks = t.command_blocks();
    let running_id = blocks[0].id;
    let narrowed_lines = t
        .block_lens_lines(running_id, 4096)
        .expect("narrowed lens lines");
    let narrowed_line = narrowed_lines.first().expect("narrowed gh pr list line");
    assert_eq!(
        narrowed_line.tab_fields,
        vec!["#42", "Add lenses", "feat/cmd", "OPEN"],
        "narrowed text={:?}",
        narrowed_line.text
    );

    // Widen back to 80 and finish: tab_fields must remain intact and pins must be released after.
    t.resize(PaneSize {
        cols: 80,
        rows: 12,
        cell_width: 8,
        cell_height: 16,
    });
    t.advance(b"\x1b]133;D;0\x07");
    let snap = t
        .drain_events()
        .into_iter()
        .find_map(|e| match e {
            TermEvent::CommandLensReady(s) => Some(*s),
            _ => None,
        })
        .expect("lens snapshot after widen");
    assert_eq!(
        snap.lines[0].tab_fields,
        vec!["#42", "Add lenses", "feat/cmd", "OPEN"],
        "widened text={:?}",
        snap.lines[0].text
    );
    assert_eq!(t.block_tab_span_count(running_id), 0);
}

#[test]
fn tab_boundaries_suppress_overwritten_wrapped_tab_cells() {
    let mut t = term(80, 12);
    t.set_lens_capture_enabled(true);
    t.advance(b"\x1b]133;A\x07$ \x1b]133;B\x07\x1b]633;E;gh pr list\x07\r\n\x1b]133;C\x07");
    t.advance(b"#42\tAdd lenses\tfeat/cmd\tOPEN\r\n");
    // Narrow so the first tab crosses rows (cols 3..6 on row 0, cols 0..2 on row 1).
    t.resize(PaneSize {
        cols: 6,
        rows: 24,
        cell_width: 8,
        cell_height: 16,
    });
    let running_id = t.command_blocks()[0].id;
    let cont_row = t
        .screen_text()
        .lines()
        .position(|l| l.starts_with("#42"))
        .expect("wrapped row")
        + 1;
    t.advance(format!("\x1b[{};1HX", cont_row + 1).as_bytes());
    let lines = t.block_lens_lines(running_id, 4096).expect("lens lines");
    assert!(
        lines[0].tab_fields.is_empty(),
        "overwritten wrapped tab must suppress tab_fields: {:?}",
        lines[0].tab_fields
    );
}

#[test]
fn finished_blocks_release_tab_span_pins_across_all_paths() {
    // 1. With lens capture enabled, OSC 133;D extracts snapshot then drops pins.
    let mut t1 = term(80, 12);
    t1.set_lens_capture_enabled(true);
    t1.advance(b"\x1b]133;A\x07$ \x1b]133;B\x07\x1b]633;E;gh pr list\x07\r\n\x1b]133;C\x07");
    t1.advance(b"a\tb\tc\r\n");
    let id1 = t1.command_blocks()[0].id;
    assert!(t1.block_tab_span_count(id1) > 0, "running block tracks tabs");
    t1.advance(b"\x1b]133;D;0\x07");
    assert_eq!(t1.block_tab_span_count(id1), 0, "finished block releases pins");

    // 2. Implicit finalization at OSC 133;A (prompt start) drops pins.
    let mut t2 = term(80, 12);
    t2.set_lens_capture_enabled(true);
    t2.advance(b"\x1b]133;A\x07$ \x1b]133;B\x07\x1b]633;E;gh pr list\x07\r\n\x1b]133;C\x07");
    t2.advance(b"a\tb\tc\r\n");
    let id2 = t2.command_blocks()[0].id;
    assert!(t2.block_tab_span_count(id2) > 0);
    t2.advance(b"\x1b]133;A\x07$ ");
    assert_eq!(t2.block_tab_span_count(id2), 0, "prompt-start finalize releases pins");

    // 3. Implicit finalization at OSC 133;C (command start) drops pins.
    let mut t3 = term(80, 12);
    t3.set_lens_capture_enabled(true);
    t3.advance(b"\x1b]133;A\x07$ \x1b]133;B\x07\x1b]633;E;gh pr list\x07\r\n\x1b]133;C\x07");
    t3.advance(b"a\tb\tc\r\n");
    let id3 = t3.command_blocks()[0].id;
    assert!(t3.block_tab_span_count(id3) > 0);
    t3.advance(b"\x1b]133;C\x07");
    assert_eq!(t3.block_tab_span_count(id3), 0, "command-start finalize releases pins");

    // 4. Entering alt-screen clears pins on the running block immediately.
    let mut t4 = term(80, 12);
    t4.set_lens_capture_enabled(true);
    t4.advance(b"\x1b]133;A\x07$ \x1b]133;B\x07\x1b]633;E;gh pr list\x07\r\n\x1b]133;C\x07");
    t4.advance(b"a\tb\tc\r\n");
    let id4 = t4.command_blocks()[0].id;
    assert!(t4.block_tab_span_count(id4) > 0);
    t4.advance(b"\x1b[?1049h");
    assert_eq!(t4.block_tab_span_count(id4), 0, "alt-screen entry releases pins");
}

#[test]
fn share_attach_snapshot_redacts_active_command_label() {
    use base64::Engine;
    let secret = "SECRET_TOKEN_XYZ_987";
    let cmd = format!("curl --token {secret}");
    let encoded = base64::engine::general_purpose::STANDARD.encode(&cmd);

    let mut src = term(80, 12);
    src.advance(
        format!("\x1b]133;A\x07$ \x1b]133;B\x07\x1b]633;E;{cmd}\x07\r\n\x1b]133;C\x07running\r\n")
            .as_bytes(),
    );
    let src_id = src.command_blocks()[0].id;

    let (owner_bytes, share_bytes) = src
        .capture_attach_snapshot()
        .serialize_for_targets(proto::codec::MAX_ATTACH_BYTES, true, true);
    let owner_bytes = owner_bytes.expect("owner snapshot");
    let share_bytes = share_bytes.expect("share snapshot");

    let owner_str = String::from_utf8_lossy(&owner_bytes);
    let share_str = String::from_utf8_lossy(&share_bytes);
    assert!(owner_str.contains(&encoded), "owner retains encoded command line");
    assert!(!share_str.contains(&encoded), "share must omit encoded command line");
    assert!(!share_str.contains(secret), "share must omit raw secret");

    let mut owner_dst = term(80, 12);
    owner_dst.replay(&owner_bytes);
    let owner_blk = &owner_dst.command_blocks()[0];
    assert_eq!(owner_blk.id, src_id);
    assert_eq!(owner_blk.command, cmd);

    let mut share_dst = term(80, 12);
    share_dst.replay(&share_bytes);
    let share_blk = &share_dst.command_blocks()[0];
    assert_eq!(share_blk.id, src_id, "share preserves block identity");
    assert!(share_blk.command.is_empty(), "share has no command label");
}

#[cfg(feature = "flow-cards")]
#[test]
fn share_attach_snapshot_with_flow_card_redacts_active_command_label() {
    use base64::Engine;
    let secret = "FLOW_CARD_SECRET_771";
    let cmd = format!("curl --token {secret}");
    let encoded = base64::engine::general_purpose::STANDARD.encode(&cmd);
    let card_json =
        br#"{"v":1,"id":"c1","title":"Build","icon":"hammer.fill","nodes":[{"kind":"text","text":"passed"}]}"#;

    let mut src = term(80, 12);
    let mut stream = b"before\r\n".to_vec();
    stream.extend_from_slice(&crate::flow::encode_flow_apc_frame(card_json));
    stream.extend_from_slice(
        format!("\x1b]133;A\x07$ \x1b]133;B\x07\x1b]633;E;{cmd}\x07\r\n\x1b]133;C\x07running\r\n")
            .as_bytes(),
    );
    src.advance(&stream);
    assert_eq!(src.flow_cards().len(), 1, "source pane retains flow card");
    let src_id = src.command_blocks()[0].id;

    let (owner_bytes, share_bytes) = src
        .capture_attach_snapshot()
        .serialize_for_targets(proto::codec::MAX_ATTACH_BYTES, true, true);
    let owner_bytes = owner_bytes.expect("owner snapshot");
    let share_bytes = share_bytes.expect("share snapshot");

    let owner_str = String::from_utf8_lossy(&owner_bytes);
    let share_str = String::from_utf8_lossy(&share_bytes);
    assert!(owner_str.contains(&encoded), "owner retains encoded command line");
    assert!(owner_str.contains("thurm;flow"), "owner retains flow card frame");
    assert!(!share_str.contains(&encoded), "share must omit encoded command line");
    assert!(!share_str.contains(secret), "share must omit raw secret");
    assert!(share_str.contains("thurm;flow"), "share retains flow card frame");

    let mut share_dst = term(80, 12);
    share_dst.replay(&share_bytes);
    assert_eq!(share_dst.flow_cards().len(), 1, "replayed share preserves flow card");
    let share_blk = &share_dst.command_blocks()[0];
    assert_eq!(share_blk.id, src_id, "share preserves block identity");
    assert!(share_blk.command.is_empty(), "share has no command label");
}

#[test]
fn attach_mid_command_after_output_start_evicted_retains_surviving_output() {
    let mut src = Terminal::new(
        PaneSize {
            cols: 40,
            rows: 6,
            cell_width: 8,
            cell_height: 16,
        },
        EngineConfig {
            scrollback: 100,
            ..Default::default()
        },
    );
    src.advance(b"\x1b]133;A\x07$ \x1b]133;B\x07\x1b]633;E;seq 1 20\x07\r\n\x1b]133;C\x07");
    for i in 1..=20 {
        src.advance(format!("line-{i:02}\r\n").as_bytes());
    }
    let replay = src.capture_attach_snapshot().serialize();

    // Smaller-scrollback client only retains the tail of the running command's output.
    let mut dst = Terminal::new(
        PaneSize {
            cols: 40,
            rows: 6,
            cell_width: 8,
            cell_height: 16,
        },
        EngineConfig {
            scrollback: 4,
            ..Default::default()
        },
    );
    dst.replay(&replay);
    // Finish at column 0 after a newline.
    dst.advance(b"\x1b]133;D;0\x07");
    let blocks = dst.command_blocks();
    assert_eq!(blocks.len(), 1);
    let out = dst.block_output_text(blocks[0].id, 4096).unwrap_or_default();
    assert!(out.contains("line-20"), "surviving output lost: {out:?}");
}

#[test]
fn attach_mid_command_preserves_display_command_label_and_safe_encoding() {
    let mut src = term(80, 12);
    // Include `;` (escaped as `\x3b` per OSC 633;E) and trailing escaped space: display command
    // strips trailing space, and lens_command_line must NOT leak through block_active.
    src.advance(
        b"\x1b]133;A\x07$ \x1b]133;B\x07\x1b]633;E;echo a\\x3b printf x\\\\ \x07\r\n\x1b]133;C\x07running\r\n",
    );
    let replay = src.capture_attach_snapshot().serialize();

    let mut dst = term(80, 12);
    dst.replay(&replay);
    assert!(
        dst.blocks.back().unwrap().lens_command_line.is_none(),
        "block_active must not transmit lens_command_line"
    );
    dst.advance(b"\x1b]133;D;0\x07");
    let blocks = dst.command_blocks();
    assert_eq!(blocks.len(), 1);
    assert_eq!(blocks[0].command, "echo a; printf x\\");
}

#[test]
fn attach_inline_command_preserves_pre_c_tail_hash_for_right_prompt() {
    let mut src = term(40, 8);
    src.advance(b"\x1b]133;A\x07$ \x1b]133;B\x07true");
    // Draw a right prompt on the same row past the cursor, then return cursor to after `true`.
    src.advance(b"\x1b[1;35HRIGHT\x1b[1;7H\x1b]133;C\x07");
    // Snapshot mid-command while inline command is still running on the prompt row.
    let replay = src.capture_attach_snapshot().serialize();

    let mut dst = term(40, 8);
    dst.replay(&replay);
    // Move to next row col 0 without modifying the right prompt tail, then finish.
    dst.advance(b"\r\n\x1b]133;D;0\x07");
    let blocks = dst.command_blocks();
    assert_eq!(blocks.len(), 1);
    let out = dst.block_output_text(blocks[0].id, 4096).unwrap_or_default();
    assert!(
        out.is_empty(),
        "untouched right prompt must not be treated as output after attach: {out:?}"
    );
}

#[cfg(feature = "flow-cards")]
#[test]
fn flow_cards_anchor_forward_alt_screen_eviction_and_validation() {
    let cfg = EngineConfig {
        kitty_graphics: false, // Flow cards must work even with kitty graphics off.
        scrollback: 20,
        ..EngineConfig::default()
    };
    let mut t = Terminal::new(
        PaneSize {
            cols: 80,
            rows: 5,
            cell_width: 10,
            cell_height: 20,
        },
        cfg,
    );

    let card_spec = thurm_proto::ext::FlowCardSpec {
        v: thurm_proto::ext::FLOW_APC_VERSION,
        id: Some("c1".into()),
        title: Some("Build".into()),
        icon: Some("hammer.fill".into()),
        nodes: vec![thurm_proto::ext::WidgetNode::Text {
            text: "passed".into(),
            tone: thurm_proto::ext::BadgeTone::Neutral,
            style: thurm_proto::ext::TextStyle::Body,
            multiline: false,
        }],
    };
    let card_json =
        br#"{"v":1,"id":"c1","title":"Build","icon":"hammer.fill","nodes":[{"kind":"text","text":"passed"}]}"#;
    let (_, _, canonical_bytes) =
        thurm_proto::ext::parse_and_validate_flow_card(card_json).unwrap();
    let canonical_frame = crate::flow::encode_flow_apc_frame(&canonical_bytes);
    let mut expected_fwd = b"line0\r\n".to_vec();
    expected_fwd.extend_from_slice(&canonical_frame);
    expected_fwd.extend_from_slice(b"line1\r\n");

    let mut stream = b"line0\r\n".to_vec();
    stream.extend_from_slice(&crate::flow::encode_flow_apc_frame(card_json));
    stream.extend_from_slice(b"line1\r\n");
    let fwd = t.advance_forward(&stream);

    // No PTY echo, no VT grid pollution.
    let evs = t.drain_events();
    assert!(!evs.iter().any(|e| matches!(e, TermEvent::PtyWrite(_))));
    let screen = t.screen_text();
    assert!(screen.contains("line0"));
    assert!(screen.contains("line1"));
    assert!(!screen.contains("thurm;flow"));
    assert!(!screen.contains("passed"));

    let cards = t.flow_cards();
    assert_eq!(cards.len(), 1);
    assert_eq!(cards[0].seq, 1);
    assert_eq!(cards[0].id.as_deref(), Some(card_spec.id.as_deref().unwrap()));
    assert_eq!(cards[0].title.as_deref(), Some("Build"));
    assert_eq!(cards[0].icon.as_deref(), Some("hammer.fill"));
    assert_eq!(cards[0].abs_row, 1);
    assert_eq!(cards[0].viewport_row, Some(1));
    assert_eq!(t.flow_cards_dropped(), 0);

    // Forwarded stream includes the complete canonical flow APC for thurmd -> client replay.
    assert_eq!(fwd, expected_fwd);

    // Invalid JSON, bad URL, bidi scalar, and oversized payload are silently dropped & counted.
    let bad_frames: &[&[u8]] = &[
        b"{not json",
        br#"{"v":2,"nodes":[{"kind":"text","text":"bad ver"}]}"#,
        br#"{"v":1,"nodes":[{"kind":"markdown","text":"[x](javascript:alert(1))"}]}"#,
        "{\"v\":1,\"title\":\"bad\\u202E\",\"nodes\":[{\"kind\":\"text\",\"text\":\"x\"}]}".as_bytes(),
    ];
    let mut dropped_fwd = Vec::new();
    for bad in bad_frames {
        dropped_fwd.extend_from_slice(&t.advance_forward(&encode_flow_apc_frame(bad)));
    }
    let mut huge = b"\x1b_thurm;flow;".to_vec();
    huge.extend(std::iter::repeat_n(b'a', crate::flow::FLOW_MAX_APC_BYTES + 128));
    huge.extend_from_slice(b"\x1b\\");
    dropped_fwd.extend_from_slice(&t.advance_forward(&huge));
    assert_eq!(t.flow_cards().len(), 1);
    assert_eq!(t.flow_cards_dropped(), 5);
    assert!(!dropped_fwd.windows(b"\x1b_thurm;flow;".len()).any(|w| w == b"\x1b_thurm;flow;"));

    // Alternate screen ignores incoming flow cards and hides primary ones until exit.
    let gen_before_alt = t.flow_generation();
    t.advance(b"\x1b[?1049h");
    assert!(t.flow_cards().is_empty());
    assert!(t.flow_generation() > gen_before_alt);
    t.advance(&encode_flow_apc_frame(card_json));
    assert_eq!(t.flow_cards_dropped(), 6);
    t.advance(b"\x1b[?1049l");
    assert_eq!(t.flow_cards().len(), 1);

    // Clear scrollback (ED 3) clears flow cards.
    t.advance(b"\x1b[3J");
    assert!(t.flow_cards().is_empty());

    // RIS (ESC c) clears flow cards.
    t.advance(&encode_flow_apc_frame(card_json));
    assert_eq!(t.flow_cards().len(), 1);
    t.advance(b"\x1bc");
    assert!(t.flow_cards().is_empty());

    // Per-pane cap evicts oldest cards past FLOW_MAX_CARDS.
    for i in 0..(FLOW_MAX_CARDS + 5) {
        let j = format!(r#"{{"v":1,"id":"c{i}","nodes":[{{"kind":"text","text":"n{i}"}}]}}"#);
        t.advance(&encode_flow_apc_frame(j.as_bytes()));
    }
    let capped = t.flow_cards();
    assert_eq!(capped.len(), FLOW_MAX_CARDS);
    assert_eq!(capped.first().unwrap().id.as_deref(), Some("c5"));
    assert_eq!(capped.last().unwrap().id.as_deref(), Some("c68"));

    // Scrolling past scrollback limit evicts old anchored cards.
    t.clear_scrollback();
    assert!(t.flow_cards().is_empty());
    t.advance(&encode_flow_apc_frame(card_json));
    assert_eq!(t.flow_cards().len(), 1);
    let filler = "x".repeat(70);
    for i in 0..1000 {
        t.advance(format!("scroll-{i}-{filler}\r\n").as_bytes());
    }
    assert!(t.flow_cards().is_empty());
}

#[cfg(feature = "flow-cards")]
#[test]
fn flow_cards_round_trip_unicode_escape_and_track_layout_generation() {
    let make_term = || {
        Terminal::new(
            PaneSize {
                cols: 60,
                rows: 6,
                cell_width: 10,
                cell_height: 20,
            },
            EngineConfig {
                kitty_graphics: false,
                scrollback: 100,
                ..EngineConfig::default()
            },
        )
    };
    let mut daemon = make_term();
    let mut client = make_term();

    // Emit a flow card using \u2713 (UTF-8 ✓ contains byte 0x9c!).
    let card_json = br#"{"v":1,"id":"u1","title":"Check \u2713","nodes":[{"kind":"text","text":"done \u2713"}]}"#;
    let mut stream = b"\x1b]133;A\x07$ \x1b]133;B\x07cmd\r\n\x1b]133;C\x07".to_vec();
    stream.extend_from_slice(&crate::flow::encode_flow_apc_frame(card_json));
    stream.extend_from_slice(b"out1\r\nout2\r\nout3\r\n\x1b]133;D;0\x07");

    let fwd = daemon.advance_forward(&stream);
    client.advance(&fwd);

    // Client grid must remain empty of APC JSON / checkmark leak, and card arrives intact.
    let client_screen = client.screen_text();
    assert!(!client_screen.contains("thurm;flow"));
    assert!(!client_screen.contains("done"));
    assert!(!client_screen.contains('✓'));
    let client_cards = client.flow_cards();
    assert_eq!(client_cards.len(), 1);
    assert_eq!(client_cards[0].id.as_deref(), Some("u1"));
    assert_eq!(client_cards[0].title.as_deref(), Some("Check ✓"));
    assert!(client_cards[0].nodes_json.contains('✓'));

    // Output scrolling bumps flow_generation without bumping blocks_generation for flow-only changes.
    let fg0 = client.flow_generation();
    let bg0 = client.blocks_generation();
    let pure_flow = encode_flow_apc_frame(
        br#"{"v":1,"id":"u2","nodes":[{"kind":"text","text":"second"}]}"#,
    );
    client.advance(&pure_flow);
    assert!(client.flow_generation() > fg0);
    assert_eq!(client.blocks_generation(), bg0);

    let fg1 = client.flow_generation();
    client.advance(b"line\r\nline\r\nline\r\nline\r\n");
    assert!(client.flow_generation() > fg1, "output scroll must bump flow_generation");

    // resize() bumps flow_generation.
    let fg2 = client.flow_generation();
    client.resize(PaneSize {
        cols: 40,
        rows: 4,
        cell_width: 10,
        cell_height: 20,
    });
    assert!(client.flow_generation() > fg2, "resize must bump flow_generation");

    // scroll(Top/Bottom) bumps flow_generation.
    let fg3 = client.flow_generation();
    client.scroll(ScrollCmd::Top);
    assert!(client.flow_generation() > fg3, "scroll Top must bump flow_generation");
    let fg4 = client.flow_generation();
    client.scroll(ScrollCmd::Bottom);
    assert!(client.flow_generation() > fg4, "scroll Bottom must bump flow_generation");

    // apply_block_fold() hides anchored cards inside folded span and restores them on unfold.
    let block_id = client.command_blocks()[0].id;
    let fg5 = client.flow_generation();
    assert_eq!(client.apply_block_fold(block_id, true), Some(true));
    assert!(client.flow_generation() > fg5, "apply_block_fold must bump flow_generation");
    let folded_cards = client.flow_cards();
    let u1_folded = folded_cards.iter().find(|c| c.id.as_deref() == Some("u1")).unwrap();
    assert_eq!(u1_folded.viewport_row, None, "card inside folded output must be hidden");
    assert_eq!(client.apply_block_fold(block_id, false), Some(false));
    let unfolded_cards = client.flow_cards();
    let u1_unfolded = unfolded_cards.iter().find(|c| c.id.as_deref() == Some("u1")).unwrap();
    assert!(u1_unfolded.viewport_row.is_some(), "card must reappear after unfolding");
}

#[cfg(feature = "flow-cards")]
#[test]
fn flow_cards_ordered_clear_alt_ed3_scroll_isolation_reflow_attach_and_parking() {
    let make_term = |cols: u16, rows: u16, scrollback: usize| {
        Terminal::new(
            PaneSize {
                cols,
                rows,
                cell_width: 10,
                cell_height: 20,
            },
            EngineConfig {
                kitty_graphics: false,
                scrollback,
                ..EngineConfig::default()
            },
        )
    };
    let card_frame = |id: &str, text: &str| {
        let j = format!(r#"{{"v":1,"id":"{id}","nodes":[{{"kind":"text","text":"{text}"}}]}}"#);
        encode_flow_apc_frame(j.as_bytes())
    };

    // 1. ED 3 / RIS followed by a card produces identical results in one read vs split reads.
    for seq in [&b"\x1b[3J"[..], &b"\x1bc"[..]] {
        let mut one = make_term(60, 8, 100);
        let mut split = make_term(60, 8, 100);
        one.advance(&card_frame("old", "old"));
        split.advance(&card_frame("old", "old"));
        let mut combined = seq.to_vec();
        combined.extend_from_slice(&card_frame("new", "new"));
        one.advance(&combined);
        split.advance(seq);
        split.advance(&card_frame("new", "new"));
        assert_eq!(one.flow_cards().len(), 1);
        assert_eq!(one.flow_cards()[0].id.as_deref(), Some("new"));
        assert_eq!(split.flow_cards().len(), 1);
        assert_eq!(split.flow_cards()[0].id.as_deref(), Some("new"));
    }

    // 2. ED 3 on the alternate screen preserves primary flow cards.
    let mut alt = make_term(60, 8, 100);
    alt.advance(&card_frame("p1", "primary"));
    alt.advance(b"\x1b[?1049h\x1b[3J\x1b[?1049l");
    assert_eq!(alt.flow_cards().len(), 1);
    assert_eq!(alt.flow_cards()[0].id.as_deref(), Some("p1"));

    // 3. Scrolling a flow-only pane bumps flow_generation without bumping blocks_generation.
    let mut flow_only = make_term(60, 4, 100);
    flow_only.advance(&card_frame("f1", "hello"));
    for i in 0..8 {
        flow_only.advance(format!("line {i}\r\n").as_bytes());
    }
    let fg_before = flow_only.flow_generation();
    let bg_before = flow_only.blocks_generation();
    flow_only.scroll(ScrollCmd::Top);
    assert!(flow_only.flow_generation() > fg_before);
    assert_eq!(flow_only.blocks_generation(), bg_before);
    flow_only.scroll(ScrollCmd::Bottom);
    assert_eq!(flow_only.blocks_generation(), bg_before);

    // 4. Width-only reflow keeps the same card seq attached to its text marker at the new row.
    let mut reflow = make_term(40, 8, 100);
    reflow.advance(b"123456789012345678901234567890\r\n"); // wraps when narrowed to 20 cols
    reflow.advance(b"ANCHOR");
    reflow.advance(&card_frame("r1", "reflowed"));
    let before = reflow.flow_cards();
    assert_eq!(before.len(), 1);
    let seq_id = before[0].seq;
    let find_marker_row = |term: &Terminal, marker: &str| {
        let total = term.total_rows();
        let hist = term.vt.history() as i32;
        (0..total).find(|&abs| {
            let line = abs as i32 - hist;
            let row = term.read_row(line);
            row.cells.iter().map(|c| c.ch).collect::<String>().contains(marker)
        })
    };
    assert_eq!(before[0].abs_row, find_marker_row(&reflow, "ANCHOR").unwrap());
    reflow.resize(PaneSize {
        cols: 20,
        rows: 8,
        cell_width: 10,
        cell_height: 20,
    });
    let after = reflow.flow_cards();
    assert_eq!(after.len(), 1);
    assert_eq!(after[0].seq, seq_id);
    assert_eq!(after[0].abs_row, find_marker_row(&reflow, "ANCHOR").unwrap());
    assert!(after[0].abs_row > before[0].abs_row);

    // 5. Full attach snapshot preserves primary flow cards (even when captured on alt screen).
    let mut src = make_term(60, 6, 100);
    src.advance(b"row0\r\nrow1");
    src.advance(&card_frame("a1", "attached"));
    src.advance(b"\r\nrow2\r\n\x1b[?1049halt");
    let snap = src.capture_attach_snapshot().serialize();
    let mut dst = make_term(60, 6, 100);
    dst.replay(&snap);
    assert!(dst.is_alt_screen());
    dst.advance(b"\x1b[?1049l");
    let dst_cards = dst.flow_cards();
    assert_eq!(dst_cards.len(), 1);
    assert_eq!(dst_cards[0].id.as_deref(), Some("a1"));
    assert_eq!(dst_cards[0].abs_row, 1);

    // 6. Parking preserves both parked-history cards and cards emitted while parked.
    let mut park = make_term(60, 4, 100);
    park.advance(b"hist0\r\nhist1");
    park.advance(&card_frame("parked", "in-history"));
    for i in 0..8 {
        park.advance(format!("\r\nscroll{i}").as_bytes());
    }
    let saved = park
        .capture_scrollback_snapshot(1)
        .expect("should capture")
        .serialize();
    park.discard_scrollback();
    park.advance(&card_frame("live", "while-parked"));
    assert_eq!(park.flow_cards().len(), 1);
    assert_eq!(park.flow_cards()[0].id.as_deref(), Some("live"));
    park.restore_scrollback(&saved).unwrap();
    let parked_cards = park.flow_cards();
    let ids: Vec<Option<&str>> = parked_cards.iter().map(|c| c.id.as_deref()).collect();
    assert!(ids.contains(&Some("parked")), "missing parked card in {ids:?}");
    assert!(ids.contains(&Some("live")), "missing while-parked card in {ids:?}");

    // 7. Alt-screen ED 3 preserves flow cards AND does not set scrollback_cleared (protecting
    // parked primary scrollback/cards in the daemon).
    let mut alt_clear = make_term(60, 8, 100);
    alt_clear.advance(&card_frame("keep-park", "primary"));
    let _ = alt_clear.take_scrollback_cleared();
    alt_clear.advance(b"\x1b[?1049h\x1b[3J");
    assert!(!alt_clear.take_scrollback_cleared());
    alt_clear.advance(b"\x1b[?1049l");
    assert_eq!(alt_clear.flow_cards().len(), 1);
    assert_eq!(alt_clear.flow_cards()[0].id.as_deref(), Some("keep-park"));

    // 8. AttachSnapshot::serialize_with_max_bytes drops whole excess cards while keeping text
    // snapshot intact, and fits at the exact boundary (preferring newest cards).
    let mut budget_t = make_term(60, 8, 100);
    budget_t.advance(b"hello\r\n");
    budget_t.advance(&card_frame("old", "first"));
    budget_t.advance(b"\r\n");
    budget_t.advance(&card_frame("new", "second"));
    let base_len = budget_t.capture_attach_snapshot().serialize_with_max_bytes(0).len();
    let one_card_len = {
        let mut s = make_term(60, 8, 100);
        s.advance(b"hello\r\n");
        s.advance(&card_frame("new", "second"));
        s.capture_attach_snapshot().serialize().len()
    };
    let tight = budget_t
        .capture_attach_snapshot()
        .serialize_with_max_bytes(base_len);
    assert_eq!(tight.len(), base_len);
    let mut tight_dst = make_term(60, 8, 100);
    tight_dst.replay(&tight);
    assert!(tight_dst.screen_text().contains("hello"));
    assert!(tight_dst.flow_cards().is_empty());

    let fits_one = budget_t
        .capture_attach_snapshot()
        .serialize_with_max_bytes(one_card_len + 64);
    assert!(fits_one.len() <= one_card_len + 64);
    let mut one_dst = make_term(60, 8, 100);
    one_dst.replay(&fits_one);
    assert_eq!(one_dst.flow_cards().len(), 1);
    assert_eq!(one_dst.flow_cards()[0].id.as_deref(), Some("new"));

    // 9. Wide-character wrap boundary round-trip keeps exact anchor rows across AttachSnapshot
    // and ScrollbackSnapshot.
    let mut wide = make_term(3, 6, 100);
    wide.advance(b"ab");
    wide.advance(&card_frame("w0", "row0"));
    wide.advance("界".as_bytes());
    wide.advance(&card_frame("w1", "row1"));
    wide.advance("界".as_bytes());
    wide.advance(&card_frame("w2", "row2"));
    let wide_expected: Vec<(Option<String>, usize)> = wide
        .flow_cards()
        .into_iter()
        .map(|c| (c.id, c.abs_row))
        .collect();
    assert_eq!(wide_expected.len(), 3);
    let wide_snap = wide.capture_attach_snapshot().serialize();
    let mut wide_dst = make_term(3, 6, 100);
    wide_dst.replay(&wide_snap);
    let wide_actual: Vec<(Option<String>, usize)> = wide_dst
        .flow_cards()
        .into_iter()
        .map(|c| (c.id, c.abs_row))
        .collect();
    assert_eq!(wide_actual, wide_expected);

    // Push into scrollback and verify ScrollbackSnapshot wide wrap round-trip too.
    for i in 0..8 {
        wide.advance(format!("\r\n{i}").as_bytes());
    }
    let wide_sb = wide
        .capture_scrollback_snapshot(1)
        .expect("should capture wide scrollback")
        .serialize();
    wide.discard_scrollback();
    wide.restore_scrollback(&wide_sb).unwrap();
    let restored_ids: Vec<(Option<String>, usize)> = wide
        .flow_cards()
        .into_iter()
        .map(|c| (c.id, c.abs_row))
        .collect();
    assert_eq!(restored_ids, wide_expected);

    // 10. Reverse-row emission order is preserved across AttachSnapshot and cap eviction.
    let mut rev = make_term(60, 8, 100);
    rev.advance(b"\x1b[5;1H");
    rev.advance(&card_frame("first-emitted", "older"));
    rev.advance(b"\x1b[2;1H");
    rev.advance(&card_frame("second-emitted", "newer"));
    let rev_snap = rev.capture_attach_snapshot().serialize();
    let mut rev_dst = make_term(60, 8, 100);
    rev_dst.replay(&rev_snap);
    let rev_cards = rev_dst.flow_cards();
    assert_eq!(rev_cards.len(), 2);
    assert_eq!(rev_cards[0].id.as_deref(), Some("first-emitted"));
    assert_eq!(rev_cards[0].abs_row, 4);
    assert_eq!(rev_cards[1].id.as_deref(), Some("second-emitted"));
    assert_eq!(rev_cards[1].abs_row, 1);
    assert!(rev_cards[0].seq < rev_cards[1].seq);

    // 11. Zero-net-history page prune invalidates surviving history card positions and bumps
    // flow_generation.
    let make_prune_flow_term = || {
        Terminal::new(
            PaneSize {
                cols: 200,
                rows: 4,
                cell_width: 8,
                cell_height: 16,
            },
            EngineConfig {
                scrollback: 1,
                ..Default::default()
            },
        )
    };
    let walk_to_page1 = |term: &mut Terminal| -> usize {
        let page0_node = term.vt.screen_ref(0, 0).expect("page 0 ref").node;
        for i in 0..500 {
            let cur_y = term.vt.history() + term.vt.cursor().1 as usize;
            if term
                .vt
                .screen_ref(0, cur_y as u32)
                .is_some_and(|r| r.node != page0_node)
            {
                return cur_y;
            }
            term.advance(format!("warm-{i}\r\n").as_bytes());
        }
        panic!("expected output to spill onto a second Ghostty page");
    };
    let mut probe = make_prune_flow_term();
    let page0_rows = walk_to_page1(&mut probe);
    probe.advance(&card_frame("keep", "survivor"));
    let mut steps_before_prune = None;
    for i in 0..1_200 {
        let prev_hist = probe.vt.history();
        probe.advance(format!("tick-{i}\r\n").as_bytes());
        if probe.vt.history() <= prev_hist {
            steps_before_prune = Some(i);
            break;
        }
    }
    let steps_before_prune = steps_before_prune.expect("expected page 0 prune");
    let mut pt = make_prune_flow_term();
    assert_eq!(walk_to_page1(&mut pt), page0_rows);
    pt.advance(&card_frame("keep", "survivor"));
    for i in 0..steps_before_prune {
        pt.advance(format!("tick-{i}\r\n").as_bytes());
    }
    let prev_hist = pt.vt.history();
    let prev_fg = pt.flow_generation();
    let prev_row = pt.flow_cards()[0].abs_row;
    let mut batch = String::new();
    for i in 0..page0_rows {
        batch.push_str(&format!("batch-{i}\r\n"));
    }
    pt.advance(batch.as_bytes());
    assert_eq!(pt.vt.history(), prev_hist);
    let now_cards = pt.flow_cards();
    assert_eq!(now_cards.len(), 1);
    assert_eq!(now_cards[0].id.as_deref(), Some("keep"));
    assert!(now_cards[0].abs_row < prev_row, "surviving card must shift up on page prune");
    assert_ne!(pt.flow_generation(), prev_fg, "flow_generation must bump on page prune");

    // 12. Persistent scrollback keeps a card-only pane and a card on a blank row below text.
    let mut card_only = make_term(60, 6, 100);
    card_only.advance(&card_frame("only", "card-only"));
    let only_sb = card_only
        .capture_persistent_scrollback_snapshot()
        .expect("card-only pane must persist")
        .serialize();
    let mut only_dst = make_term(60, 6, 100);
    only_dst.restore_scrollback(&only_sb).unwrap();
    assert_eq!(only_dst.flow_cards().len(), 1);
    assert_eq!(only_dst.flow_cards()[0].id.as_deref(), Some("only"));

    let mut blank_row_card = make_term(60, 6, 100);
    blank_row_card.advance(b"top\r\n\r\n\r\n");
    blank_row_card.advance(&card_frame("below", "blank-row"));
    let blank_sb = blank_row_card
        .capture_persistent_scrollback_snapshot()
        .expect("blank-row card must persist")
        .serialize();
    let mut blank_dst = make_term(60, 6, 100);
    blank_dst.restore_scrollback(&blank_sb).unwrap();
    assert_eq!(blank_dst.flow_cards().len(), 1);
    assert_eq!(blank_dst.flow_cards()[0].id.as_deref(), Some("below"));
    assert_eq!(blank_dst.flow_cards()[0].abs_row, 3);
}

#[cfg(feature = "flow-cards")]
#[test]
fn flow_cards_round3_ed3_wrap_join_split_sgr_prune_ordinals_and_alt_head_pin() {
    let make_term = |cols: u16, rows: u16, scrollback: usize| {
        Terminal::new(
            PaneSize {
                cols,
                rows,
                cell_width: 10,
                cell_height: 20,
            },
            EngineConfig {
                kitty_graphics: false,
                scrollback,
                ..EngineConfig::default()
            },
        )
    };
    let card_frame = |id: &str, text: &str| {
        let json = format!(r#"{{"v":1,"id":"{id}","nodes":[{{"kind":"text","text":"{text}"}}]}}"#);
        crate::flow::encode_flow_apc_frame(json.as_bytes())
    };

    // 1. ED 3 with trailing semicolon (`CSI 3;J`) erases Ghostty history AND clears cards.
    let mut ed3 = make_term(40, 4, 50);
    for i in 0..8 {
        ed3.advance(format!("hist-{i}\r\n").as_bytes());
    }
    ed3.advance(&card_frame("c-ed3", "gone"));
    assert!(ed3.vt.history() > 0);
    assert_eq!(ed3.flow_cards().len(), 1);
    let _ = ed3.take_scrollback_cleared();
    ed3.advance(b"\x1b[3;J");
    assert_eq!(ed3.vt.history(), 0, "CSI 3;J must erase Ghostty history");
    assert!(ed3.take_scrollback_cleared(), "CSI 3;J must report scrollback cleared");
    assert!(ed3.flow_cards().is_empty(), "CSI 3;J must clear primary flow cards");

    // 2. Truncated ED parameter before `;0` does NOT erase history or clear cards.
    let mut ed_trunc = make_term(40, 4, 50);
    for i in 0..8 {
        ed_trunc.advance(format!("hist-{i}\r\n").as_bytes());
    }
    ed_trunc.advance(&card_frame("c-trunc", "keep"));
    let hist_before = ed_trunc.vt.history();
    let _ = ed_trunc.take_scrollback_cleared();
    ed_trunc.advance(b"\x1b[0000000000000003;0J");
    assert_eq!(ed_trunc.vt.history(), hist_before);
    assert!(!ed_trunc.take_scrollback_cleared());
    assert_eq!(ed_trunc.flow_cards().len(), 1);

    // 3. Intact soft-wrap join (full-width row) and wide-char leading-spacer join anchor a
    //    live-row-0 card on the continuation row where live text actually materializes.
    let mut wrap_full = make_term(10, 4, 50);
    wrap_full.advance(b"0123456789abcdefghij");
    wrap_full.advance(b"\r\nnext1\r\nnext2\r\nnext3\r\nnext4");
    // Construct parked (row 0 = "0123456789" wrapped) + live (row 0 = "abcdefghij" with card).
    let mut parked_src = make_term(10, 4, 50);
    parked_src.advance(b"0123456789");
    parked_src.advance(b"abcdefghij\r\nl2\r\nl3\r\nl4\r\nl5");
    let parked_snap = parked_src.capture_scrollback_snapshot(1).unwrap().serialize();
    let mut live_full = make_term(10, 4, 50);
    live_full.advance(b"abcdefghij");
    live_full.advance(&card_frame("wrap-live", "after-wrap"));
    live_full.advance(b"\r\nl2\r\nl3");
    live_full.scrollback_join_intact = true;
    live_full.restore_scrollback(&parked_snap).unwrap();
    let wf_cards = live_full.flow_cards();
    assert_eq!(wf_cards.len(), 1);
    let wf_text = live_full.export_lines(-(live_full.vt.history() as i32), live_full.rows as i32 - 1, false);
    assert!(
        wf_text[wf_cards[0].abs_row].0.contains("abcdefghij"),
        "expected card row {} to contain continuation text; rows={wf_text:?}",
        wf_cards[0].abs_row
    );

    // Wide-char leading-spacer join: 9 ASCII + wide char at col 9 wraps to next row.
    let mut wide_src = make_term(10, 4, 50);
    wide_src.advance("012345678漢字\r\nw2\r\nw3\r\nw4\r\nw5".as_bytes());
    let wide_parked = wide_src.capture_scrollback_snapshot(1).unwrap().serialize();
    let mut wide_live = make_term(10, 4, 50);
    wide_live.advance("漢字".as_bytes());
    wide_live.advance(&card_frame("wide-live", "after-spacer"));
    wide_live.advance(b"\r\nw2\r\nw3");
    wide_live.scrollback_join_intact = true;
    wide_live.restore_scrollback(&wide_parked).unwrap();
    let wl_cards = wide_live.flow_cards();
    assert_eq!(wl_cards.len(), 1);
    let wl_text = wide_live.export_lines(-(wide_live.vt.history() as i32), wide_live.rows as i32 - 1, false);
    assert!(
        wl_text[wl_cards[0].abs_row].0.contains('漢'),
        "expected card row {} to contain wide continuation; rows={wl_text:?}",
        wl_cards[0].abs_row
    );

    // 4. Split SGR across alternate-screen attach carry + live output stays intact when snapshot
    //    contains a retained primary card.
    let mut alt_src = make_term(40, 6, 50);
    alt_src.advance(b"prim-row\r\n");
    alt_src.advance(&card_frame("prim-card", "kept"));
    alt_src.advance(b"\x1b[?1049halt-top");
    let mut attach_bytes = alt_src.capture_attach_snapshot().serialize();
    attach_bytes.extend_from_slice(b"\x1b[38;2;255;0;");
    let mut alt_dst = make_term(40, 6, 50);
    alt_dst.replay(&attach_bytes);
    alt_dst.advance(b"128mRED");
    let screen = alt_dst.screen_text();
    assert!(screen.contains("RED"), "expected RED on screen, got {screen:?}");
    assert!(
        !screen.contains("128m"),
        "split SGR must not leak literal 128m onto screen: {screen:?}"
    );
    alt_dst.advance(b"\x1b[?1049l");
    assert_eq!(alt_dst.flow_cards().len(), 1);
    assert_eq!(alt_dst.flow_cards()[0].id.as_deref(), Some("prim-card"));

    // 5. Smaller receiver scrollback prunes evicted cards and maps surviving cards to exact rows
    //    rather than clamping to the last row.
    let mut big_src = make_term(200, 4, 10_000);
    for i in 0..800 {
        big_src.advance(format!("L{i:03}").as_bytes());
        if i == 2 {
            big_src.advance(&card_frame("evicted", "old"));
        } else if i == 785 {
            big_src.advance(&card_frame("kept785", "mid"));
        }
        if i + 1 < 800 {
            big_src.advance(b"\r\n");
        }
    }
    let big_snap = big_src.capture_attach_snapshot().serialize();
    let mut small_dst = make_term(200, 4, 1);
    small_dst.replay(&big_snap);
    assert!(
        small_dst.vt.history() < big_src.vt.history(),
        "test setup must trigger Ghostty page pruning ({} vs {})",
        small_dst.vt.history(),
        big_src.vt.history()
    );
    let kept = small_dst.flow_cards();
    assert!(
        kept.iter().all(|c| c.id.as_deref() != Some("evicted")),
        "evicted card must be dropped, got {kept:?}"
    );
    let kept785 = kept
        .iter()
        .find(|c| c.id.as_deref() == Some("kept785"))
        .expect("surviving card must remain");
    let small_lines = small_dst.export_lines(-(small_dst.vt.history() as i32), small_dst.rows as i32 - 1, false);
    assert!(
        small_lines[kept785.abs_row].0.contains("L785"),
        "kept785 row {} should contain L785; got {:?}",
        kept785.abs_row,
        small_lines[kept785.abs_row].0
    );

    // 6. Autosave merge at FLOW_MAX_CARDS using replay_preserving_flow_seq keeps the newest live
    //    card when all parked ordinals are > 1.
    let mut cap_src = make_term(40, 4, 200);
    // Emit 2 throwaway cards so surviving parked cards start at seq >= 3.
    cap_src.advance(&card_frame("drop1", "d1"));
    cap_src.advance(&card_frame("drop2", "d2"));
    for i in 0..FLOW_MAX_CARDS {
        cap_src.advance(format!("p{i}\r\n").as_bytes());
        cap_src.advance(&card_frame(&format!("parked-{i}"), "p"));
    }
    cap_src.advance(b"live0\r\n");
    cap_src.advance(&card_frame("newest-live", "nl"));
    cap_src.advance(b"\r\nlive1\r\nlive2");
    let parked_cap = cap_src.capture_scrollback_snapshot(1).unwrap().serialize();
    let live_cap_snap = {
        // Capture only the live portion (last 4 rows) with the newest card's original ordinal.
        let mut t = make_term(40, 4, 200);
        let mut live_snap = cap_src.capture_attach_snapshot();
        let h = cap_src.vt.history();
        live_snap.primary_rows.drain(..h);
        live_snap.flow_cards.retain(|c| c.row >= h);
        for c in &mut live_snap.flow_cards {
            c.row -= h;
        }
        let bytes = live_snap.serialize();
        t.replay_preserving_flow_seq(&bytes);
        t
    };
    let mut merged = live_cap_snap;
    merged.restore_scrollback(&parked_cap).unwrap();
    let merged_cards = merged.flow_cards();
    assert_eq!(merged_cards.len(), FLOW_MAX_CARDS);
    assert!(
        merged_cards.iter().any(|c| c.id.as_deref() == Some("newest-live")),
        "newest live card must survive autosave merge at cap"
    );

    // 7. Replay ending on alternate screen still captures the primary scrollback head pin so
    //    returning to primary and pruning a page at equal net history bumps flow_generation.
    let mut prune_src = make_term(200, 4, 1);
    let page0_node = prune_src.vt.screen_ref(0, 0).expect("page 0 ref").node;
    let mut page0_rows = 0usize;
    for i in 0..500 {
        let cur_y = prune_src.vt.history() + prune_src.vt.cursor().1 as usize;
        if prune_src
            .vt
            .screen_ref(0, cur_y as u32)
            .is_some_and(|r| r.node != page0_node)
        {
            page0_rows = cur_y;
            break;
        }
        prune_src.advance(format!("warm-{i}\r\n").as_bytes());
    }
    assert!(page0_rows > 0, "expected page 1 spill");
    prune_src.advance(&card_frame("alt-pin", "pinned"));
    prune_src.advance(b"\x1b[?1049halt");
    let alt_prune_snap = prune_src.capture_attach_snapshot().serialize();
    let mut prune_dst = make_term(200, 4, 1);
    prune_dst.replay(&alt_prune_snap);
    assert!(
        prune_dst.flow_scrollback_top_pin.is_some(),
        "primary head pin must be captured before returning to alternate screen"
    );
    prune_dst.advance(b"\x1b[?1049l");
    // Step right up to the page-0 prune boundary, then trigger a zero-net-history batch prune.
    let mut saw_prune_bump = false;
    for i in 0..1_500 {
        let prev_hist = prune_dst.vt.history();
        let prev_fg = prune_dst.flow_generation();
        prune_dst.advance(format!("tick-{i}\r\n").as_bytes());
        if prune_dst.vt.history() <= prev_hist {
            assert_ne!(
                prune_dst.flow_generation(),
                prev_fg,
                "flow_generation must bump when page prunes after exiting alt screen"
            );
            saw_prune_bump = true;
            break;
        }
    }
    assert!(saw_prune_bump, "expected page prune after exiting alt screen");
}

#[cfg(feature = "flow-cards")]
#[test]
fn flow_cards_round4_blank_wrap_and_prune_before_cap() {
    let make_term = |cols: u16, rows: u16, scrollback: usize| {
        Terminal::new(
            PaneSize {
                cols,
                rows,
                cell_width: 10,
                cell_height: 20,
            },
            EngineConfig {
                kitty_graphics: false,
                scrollback,
                ..EngineConfig::default()
            },
        )
    };
    let card_frame = |id: &str, text: &str| {
        let json = format!(r#"{{"v":1,"id":"{id}","nodes":[{{"kind":"text","text":"{text}"}}]}}"#);
        crate::flow::encode_flow_apc_frame(json.as_bytes())
    };

    // 1. Blank soft-wrap continuation row preserves row-0 and row-1 card anchors across attach.
    let mut wrap_src = make_term(4, 2, 10);
    wrap_src.advance(b"ABCD");
    wrap_src.advance(&card_frame("row0", "on-abcd"));
    wrap_src.advance(b" ");
    wrap_src.advance(&card_frame("row1", "on-blank-cont"));
    assert_eq!(wrap_src.vt.history(), 0);
    let src_cards = wrap_src.flow_cards();
    assert_eq!(src_cards.len(), 2);
    assert_eq!(src_cards[0].abs_row, 0);
    assert_eq!(src_cards[1].abs_row, 1);

    let snap = wrap_src.capture_attach_snapshot().serialize();
    let mut wrap_dst = make_term(4, 2, 10);
    wrap_dst.replay(&snap);
    let dst_cards = wrap_dst.flow_cards();
    assert_eq!(dst_cards.len(), 2, "both cards must survive blank soft-wrap continuation");
    let row0 = dst_cards.iter().find(|c| c.id.as_deref() == Some("row0")).unwrap();
    let row1 = dst_cards.iter().find(|c| c.id.as_deref() == Some("row1")).unwrap();
    assert_eq!(row0.abs_row, 0, "row0 card must stay on row 0");
    assert_eq!(row1.abs_row, 1, "row1 card must stay on blank continuation row 1");

    // Build a parked snapshot with `surv` (seq 1) on page 1, `newer-pruned` (seq 2) on page 0,
    // and the remaining FLOW_MAX_CARDS - 2 cards on page 1.
    let mut parked = make_term(200, 4, 1);
    let page0_node = parked.vt.screen_ref(0, 0).expect("page 0 ref").node;
    let mut boundary_row = 0usize;
    for i in 0..500 {
        let cur_y = parked.vt.history() + parked.vt.cursor().1 as usize;
        if parked
            .vt
            .screen_ref(0, cur_y as u32)
            .is_some_and(|r| r.node != page0_node)
        {
            boundary_row = cur_y;
            break;
        }
        parked.advance(format!("p{i}\r\n").as_bytes());
    }
    assert!(boundary_row > 0, "expected page 0 -> page 1 boundary");
    let cur_y = parked.vt.history() + parked.vt.cursor().1 as usize;
    assert_eq!(cur_y, boundary_row);
    // Emit `surv` (seq 1) on page 1 first, then move up to page 0 and emit `newer-pruned` (seq 2).
    parked.advance(b"surv-marker");
    parked.advance(&card_frame("surv", "keep-me"));
    parked.advance(b"\x1b[A");
    assert_eq!(
        parked
            .vt
            .screen_ref(0, (parked.vt.history() + parked.vt.cursor().1 as usize) as u32)
            .unwrap()
            .node,
        page0_node,
        "cursor after CUU must sit on page 0"
    );
    parked.advance(&card_frame("newer-pruned", "will-be-pruned"));
    // Return to page 1 and emit the remaining FLOW_MAX_CARDS - 2 parked cards (seq 3..=64).
    parked.advance(b"\x1b[B\r\n");
    for i in 2..FLOW_MAX_CARDS {
        parked.advance(&card_frame(&format!("pk-{i}"), "pk"));
    }
    parked.advance(b"after-park\r\n");
    // Advance enough lines so all 64 cards live inside `capture_scrollback_snapshot` (above the
    // active 4-row screen) without pruning page 0 yet.
    for i in 0..4 {
        parked.advance(format!("pad-{i}\r\n").as_bytes());
    }
    assert_eq!(parked.flow_cards().len(), FLOW_MAX_CARDS);
    assert!(
        parked.flow_cards().iter().any(|c| c.id.as_deref() == Some("newer-pruned")),
        "newer-pruned must still be present before live restore prunes page 0"
    );
    let parked_bytes = parked.capture_scrollback_snapshot(1).unwrap().serialize();

    // Probe the exact line count after `parked_bytes` that prunes page 0 (`newer-pruned`) while
    // keeping page 1 (`surv` and `pk-2..pk-63`).
    let mut probe = make_term(200, 4, 1);
    probe.restore_scrollback(&parked_bytes).unwrap();
    let mut live_lines = None;
    for i in 1..1_500 {
        probe.advance(format!("probe-{i}\r\n").as_bytes());
        let cards = probe.flow_cards();
        if cards.iter().all(|c| c.id.as_deref() != Some("newer-pruned")) {
            live_lines = Some(i + 2);
            break;
        }
    }
    let live_lines = live_lines.expect("expected live growth to prune page 0");

    // Build a live terminal of exactly that length plus 1 live card (`live-new`), so total
    // pre-reconciliation cards = FLOW_MAX_CARDS + 1 and only `newer-pruned` is invalid.
    let mut live = make_term(200, 4, 1);
    for i in 0..live_lines {
        live.advance(format!("live-{i}\r\n").as_bytes());
    }
    live.advance(&card_frame("live-new", "newest"));
    live.advance(b"\r\nlive-end");
    live.restore_scrollback(&parked_bytes).unwrap();

    let merged = live.flow_cards();
    assert!(
        merged.iter().all(|c| c.id.as_deref() != Some("newer-pruned")),
        "newer-pruned must be pruned after restore"
    );
    assert!(
        merged.iter().any(|c| c.id.as_deref() == Some("surv")),
        "surv (older seq on surviving page 1) must not be evicted by pruned seq 2; got {} cards",
        merged.len()
    );
    assert!(
        merged.iter().any(|c| c.id.as_deref() == Some("live-new")),
        "live-new must survive restore merge"
    );
    assert_eq!(merged.len(), FLOW_MAX_CARDS);
}

#[cfg(not(feature = "flow-cards"))]
#[test]
fn flow_cards_disabled_strips_apc_without_leaking_or_forwarding() {
    let mut t = Terminal::new(
        PaneSize {
            cols: 80,
            rows: 5,
            cell_width: 10,
            cell_height: 20,
        },
        EngineConfig {
            kitty_graphics: false,
            scrollback: 20,
            ..EngineConfig::default()
        },
    );
    let card_json = br#"{"v":1,"nodes":[{"kind":"text","text":"secret"}]}"#;
    let mut stream = b"before\r\n".to_vec();
    stream.extend_from_slice(&crate::flow::encode_flow_apc_frame(card_json));
    stream.extend_from_slice(b"after\r\n");
    let fwd = t.advance_forward(&stream);
    let screen = t.screen_text();
    assert!(screen.contains("before"));
    assert!(screen.contains("after"));
    assert!(!screen.contains("thurm;flow"));
    assert!(!screen.contains("secret"));
    assert!(!fwd.windows(b"\x1b_thurm;flow;".len()).any(|w| w == b"\x1b_thurm;flow;"));
    assert!(t.flow_cards().is_empty());
    assert_eq!(t.flow_generation(), 0);
    assert_eq!(t.flow_cards_dropped(), 1);
}
