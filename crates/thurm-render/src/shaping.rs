//! Shape a terminal row with Core Text. The caller resolves the four style
//! fonts, including their OpenType features and fallback cascades.

mod ascii;
mod cache;
pub use cache::RowCache;

use crate::box_drawing;
use objc2_core_foundation::{
    CFAttributedString, CFDictionary, CFRange, CFRetained, CFString, CFType, CGPoint, Type,
};
use objc2_core_text::{CTFont, CTFontSymbolicTraits, CTLine, CTRun, kCTFontAttributeName};
use std::ptr::NonNull;

// Match thurm_cell in thurm.h. Bold and italic select the low two bits.
const WIDE: u16 = 1 << 8;
const WIDE_SPACER: u16 = 1 << 9;
const HIDDEN: u16 = 1 << 10;
// Bound both Core Text input and expanded glyph buffers independently of
// the column count. A single terminal cell can contain an arbitrary string.
const MAX_UNITS: usize = 256 * 1024;
const MAX_GLYPHS: usize = 256 * 1024;

#[derive(Clone, Copy, Debug)]
pub struct Cell<'a> {
    pub ch: u32,
    pub flags: u16,
    /// The full grapheme, including its base scalar.
    pub cluster: Option<&'a str>,
}

impl Cell<'_> {
    fn text<'a>(&'a self, scratch: &'a mut [u8; 4]) -> &'a str {
        let Some(ch) = char::from_u32(self.ch) else {
            return " ";
        };
        // Suppress the cluster as well as its base when the cell is hidden.
        if self.flags & HIDDEN != 0
            || ch < ' '
            || ch == '\x7f'
            || box_drawing::is_procedural(self.ch)
        {
            return " ";
        }
        self.cluster.unwrap_or_else(|| ch.encode_utf8(scratch))
    }

    fn blank_after_icon(&self) -> bool {
        self.flags & WIDE_SPACER == 0 && self.cluster.is_none() && self.text(&mut [0; 4]) == " "
    }
}

#[derive(Debug)]
pub struct Glyph {
    pub col: usize,
    /// Pixel offsets from the cell origin and baseline, positive upwards.
    pub x: f32,
    pub y: f32,
    pub glyph: u16,
    pub color: bool,
    /// Cells to fit a Symbols Nerd Font Mono icon into, or zero for ordinary text.
    pub span: u8,
    /// The actual run font, which can differ from the requested style font.
    pub font: CFRetained<CTFont>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum ShapeError {
    RowTooLong,
    TooManyGlyphs,
    CoreText,
}

/// Shape one row using regular, bold, italic and bold italic fonts, in that order.
/// A wide character occupies its leading cell. Its spacer contributes no text.
pub fn shape_row(cells: &[Cell<'_>], fonts: [&CTFont; 4]) -> Result<Vec<Glyph>, ShapeError> {
    shape_runs(cells, fonts, None)
}

fn shape_runs(
    cells: &[Cell<'_>],
    fonts: [&CTFont; 4],
    mut ascii: Option<&mut ascii::Ascii>,
) -> Result<Vec<Glyph>, ShapeError> {
    if cells.len() > u16::MAX as usize {
        return Err(ShapeError::RowTooLong);
    }
    let mut out = Vec::new();
    if let Some(tables) = ascii.as_deref_mut()
        && tables.append(cells, 0, fonts, &mut out)
    {
        return Ok(out);
    }
    let mut units = Vec::with_capacity(cells.len());
    let mut columns = Vec::with_capacity(cells.len());
    let mut starts = vec![None; cells.len()];
    let mut begin = 0;
    let mut flush = |style: usize, end: usize, units: &[u16], columns: &[usize]| {
        // Retry only complete, independent style runs. Include skipped cells
        // in the slice so a spacer or empty cluster cannot bypass validation.
        let start = std::mem::replace(&mut begin, end);
        if end - start < cells.len()
            && let Some(tables) = ascii.as_deref_mut()
            && tables.append(&cells[start..end], start, fonts, &mut out)
        {
            return Ok(());
        }
        shape_run(units, columns, fonts[style], cells, &mut starts, &mut out)
    };
    let mut style = None;
    let mut remaining = MAX_UNITS;
    for (col, cell) in cells.iter().enumerate() {
        if cell.flags & WIDE_SPACER != 0 {
            continue;
        }
        let mut scratch = [0; 4];
        let text = cell.text(&mut scratch);
        if text == " " {
            // Leading blanks have no run. Later blanks inherit the last style.
            if style.is_none() {
                continue;
            }
        } else {
            let next = usize::from(cell.flags & 3);
            if let Some(prev) = style
                && prev != next
            {
                flush(prev, col, &units, &columns)?;
                units.clear();
                columns.clear();
            }
            style = Some(next);
        }
        for unit in text.encode_utf16() {
            remaining = remaining.checked_sub(1).ok_or(ShapeError::RowTooLong)?;
            units.push(unit);
            columns.push(col);
        }
    }
    if let Some(style) = style {
        flush(style, cells.len(), &units, &columns)?;
    }
    Ok(out)
}

fn shape_run(
    units: &[u16],
    columns: &[usize],
    base: &CTFont,
    cells: &[Cell<'_>],
    starts: &mut [Option<f64>],
    out: &mut Vec<Glyph>,
) -> Result<(), ShapeError> {
    if units.is_empty() {
        return Ok(());
    }
    // SAFETY: Core Foundation copies the bounded UTF-16 slice. The font key is
    // a framework constant and the dictionary retains the matching CTFont.
    let line = unsafe {
        let text = CFString::with_characters(None, units.as_ptr(), units.len() as _)
            .ok_or(ShapeError::CoreText)?;
        let attributes = CFDictionary::from_slices(&[kCTFontAttributeName], &[base]);
        let attributed = CFAttributedString::new(None, Some(&text), Some(attributes.as_opaque()))
            .ok_or(ShapeError::CoreText)?;
        CTLine::with_attributed_string(&attributed)
    };
    // SAFETY: CTLineGetGlyphRuns returns an array of CTRun objects. Keep the
    // immutable line and the retained array alive throughout iteration.
    let runs = unsafe { line.glyph_runs() };
    let runs = unsafe { runs.cast_unchecked::<CTRun>() };
    for run in runs.iter() {
        // SAFETY: The run is retained and its glyph count is immutable.
        let count =
            usize::try_from(unsafe { run.glyph_count() }).map_err(|_| ShapeError::CoreText)?;
        if count == 0 {
            continue;
        }
        if count > MAX_GLYPHS - out.len() {
            return Err(ShapeError::TooManyGlyphs);
        }
        let font = run_font(&run, base)?;
        // SAFETY: Both properties belong to the retained font for this run.
        let color =
            unsafe { font.symbolic_traits() }.contains(CTFontSymbolicTraits::TraitColorGlyphs);
        let symbol = unsafe { font.family_name() }.to_string() == "Symbols Nerd Font Mono";
        let mut ids = vec![0; count];
        let mut positions = vec![CGPoint::default(); count];
        let mut indices = vec![0; count];
        // SAFETY: Each nonempty buffer holds exactly the requested glyph range.
        // The copy APIs work even when Core Text has no contiguous backing array.
        unsafe {
            let range = CFRange::new(0, count as _);
            run.glyphs(range, NonNull::from(&mut ids[0]));
            run.positions(range, NonNull::from(&mut positions[0]));
            run.string_indices(range, NonNull::from(&mut indices[0]));
        }
        for ((glyph, p), index) in ids.into_iter().zip(positions).zip(indices) {
            let Some(&col) = columns.get(index as usize) else {
                continue;
            };
            if units[index as usize] == 32 {
                continue;
            }
            // Several fallback runs can contribute to one grapheme. Anchor
            // all pieces to its first pen position, even across font changes.
            let start = *starts[col].get_or_insert(p.x);
            let span = if symbol {
                if cells.get(col + 1).is_some_and(Cell::blank_after_icon) {
                    2
                } else {
                    1
                }
            } else {
                0
            };
            out.push(Glyph {
                col,
                x: if symbol { 0. } else { (p.x - start) as f32 },
                y: if symbol { 0. } else { p.y as f32 },
                glyph,
                color,
                span,
                font: font.clone(),
            });
        }
    }
    Ok(())
}

fn run_font(run: &CTRun, base: &CTFont) -> Result<CFRetained<CTFont>, ShapeError> {
    // SAFETY: Core Text run attributes use string keys and CF object values.
    // Lookup retains the value and downcast verifies its concrete type.
    let font = unsafe {
        run.attributes()
            .cast_unchecked::<CFString, CFType>()
            .get(kCTFontAttributeName)
    };
    match font {
        Some(font) => font.downcast::<CTFont>().map_err(|_| ShapeError::CoreText),
        None => Ok(base.retain()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn font(name: &str) -> CFRetained<CTFont> {
        // SAFETY: The name lives through the call and null selects the identity matrix.
        unsafe { CTFont::with_name(&CFString::from_str(name), 15.0, std::ptr::null()) }
    }

    fn cell(ch: char) -> Cell<'static> {
        Cell {
            ch: ch as u32,
            flags: 0,
            cluster: None,
        }
    }

    #[test]
    fn concealed_invalid_and_procedural_cells_cannot_leak_clusters() {
        let font = font("Menlo-Regular");
        let mut cells = [
            cell('A'),
            cell('x'),
            cell('x'),
            cell('─'),
            cell(' '),
            cell('\0'),
            cell('B'),
        ];
        cells[1].flags = HIDDEN;
        cells[2].ch = 0xd800;
        cells[4].flags = WIDE_SPACER;
        for cell in &mut cells[1..6] {
            cell.cluster = Some("secret");
        }
        let glyphs = shape_row(&cells, [&font; 4]).unwrap();
        assert_eq!(glyphs.iter().map(|g| g.col).collect::<Vec<_>>(), [0, 6]);
        assert!(shape_row(&cells[1..6], [&font; 4]).unwrap().is_empty());
    }

    #[test]
    fn utf16_clusters_and_fallback_runs_keep_their_cell_origins() {
        let font = font("Menlo-Regular");
        let mut cells = [
            cell(' '),
            cell('a'),
            cell('🦀'),
            cell(' '),
            cell('中'),
            cell(' '),
            cell('Z'),
        ];
        cells[1].cluster = Some("a\u{301}\u{327}");
        cells[2].flags = 1 << 8;
        cells[3].flags = WIDE_SPACER;
        cells[4].flags = 1 << 8;
        cells[5].flags = WIDE_SPACER;
        let glyphs = shape_row(&cells, [&font; 4]).unwrap();
        for col in [1, 2, 4, 6] {
            let first = glyphs.iter().find(|g| g.col == col).unwrap();
            assert_eq!(first.x, 0.);
            assert_ne!(first.glyph, 0);
            assert_eq!(first.span, 0);
        }
        assert!(glyphs.iter().all(|g| matches!(g.col, 1 | 2 | 4 | 6)));
        assert!(
            glyphs
                .iter()
                .any(|g| g.col == 2 && g.color && g.font != font)
        );
        assert!(
            glyphs
                .iter()
                .any(|g| g.col == 4 && !g.color && g.font != font)
        );
        assert_eq!(glyphs.last().unwrap().font, font);
    }

    #[test]
    fn style_changes_select_the_correct_retained_font() {
        let fonts = [
            "Menlo-Regular",
            "Menlo-Bold",
            "Menlo-Italic",
            "Menlo-BoldItalic",
        ]
        .map(font);
        let mut cells = [cell('A'), cell(' '), cell('B'), cell('C'), cell('D')];
        for (cell, flags) in cells.iter_mut().zip([0, 2, 1, 2, 3]) {
            cell.flags = flags;
        }
        let glyphs = shape_row(&cells, fonts.each_ref().map(|f| &**f)).unwrap();
        assert_eq!(glyphs.len(), 4);
        for (glyph, font) in glyphs.iter().zip(fonts) {
            assert_eq!(glyph.font, font);
        }
    }

    #[test]
    fn row_and_cluster_limits_apply_before_calling_core_text() {
        let font = font("Menlo-Regular");
        let cells = vec![cell(' '); u16::MAX as usize + 1];
        assert_eq!(
            shape_row(&cells, [&font; 4]).unwrap_err(),
            ShapeError::RowTooLong
        );
        let text = "🦀".repeat(MAX_UNITS / 2 + 1);
        let huge = Cell {
            cluster: Some(&text),
            ..cell('🦀')
        };
        assert_eq!(
            shape_row(&[huge], [&font; 4]).unwrap_err(),
            ShapeError::RowTooLong
        );
    }
}
