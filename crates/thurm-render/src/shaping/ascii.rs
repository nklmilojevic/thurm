use super::{
    CTFont, CTFontSymbolicTraits, Cell, Glyph, HIDDEN, MAX_GLYPHS, WIDE, WIDE_SPACER, shape_row,
};
use objc2_core_foundation::Type;
use objc2_core_text::{CTFontStylisticClass, kCTFontFeatureSettingsAttribute};
use std::sync::OnceLock;

/// Cache either a validated glyph table or a rejection for each style.
#[derive(Default)]
pub(super) struct Ascii {
    tables: [OnceLock<Option<[u16; 128]>>; 4],
    #[cfg(test)]
    pub(super) hits: usize,
}

impl Ascii {
    fn table(font: &CTFont) -> Option<[u16; 128]> {
        // SAFETY: The cache borrows a live CTFont. Check both the resolved
        // font attribute and the settings normalized by Core Text.
        unsafe {
            let family = font.family_name().to_string();
            let traits = font.symbolic_traits();
            let class = traits & CTFontSymbolicTraits::TraitClassMask;
            if !matches!(family.as_str(), "Menlo" | "JetBrains Mono")
                || class.bits() == CTFontStylisticClass::ClassSymbolic.bits()
                || traits.contains(CTFontSymbolicTraits::TraitColorGlyphs)
                || font.attribute(kCTFontFeatureSettingsAttribute).is_some()
                || font.feature_settings().is_some()
            {
                return None;
            }
        }
        let mut ids = [0; 128];
        let isolated = (b'!'..=b'~').flat_map(|ch| [ch, b' ']);
        for (ch, glyph) in probe(font, isolated)? {
            ids[ch as usize] = glyph;
        }
        // FontShaper's context and f-ligature probes. Reject the entire
        // face if even one glyph differs from its isolated form.
        let contexts = "fi fl ff fb fh fk fj ft st ct Th Qu ae oe im mi il li rn wm mw av va \
                        To We 'a' \"a\" a+b A+B a-b a*b Hello world [TODO]";
        for (ch, glyph) in probe(font, contexts.bytes())? {
            if ids[ch as usize] != glyph {
                return None;
            }
        }
        Some(ids)
    }

    fn eligible_count(cells: &[Cell<'_>]) -> Option<usize> {
        // Reject unsupported rows before probing any face or retaining glyphs.
        let mut style = 0;
        let (mut before, mut prev) = (b' ', b' ');
        let mut count = 0;
        for cell in cells {
            if cell.flags & (HIDDEN | WIDE | WIDE_SPACER) != 0 || cell.cluster.is_some() {
                return None;
            }
            let ch = u8::try_from(cell.ch).ok()?;
            if ch == b' ' {
                (before, prev) = (b' ', b' ');
                continue;
            }
            if style != cell.flags & 3 {
                style = cell.flags & 3;
                (before, prev) = (b' ', b' ');
            }
            if !ch.is_ascii_graphic()
                || ch == b'`'
                || (prev.is_ascii_punctuation() && ch.is_ascii_punctuation())
                || (prev == b':' && before.is_ascii_alphanumeric() && ch.is_ascii_alphanumeric())
                || (matches!(prev, b'x' | b'X')
                    && before.is_ascii_digit()
                    && ch.is_ascii_hexdigit())
                || [before, prev, ch] == *b"www"
            {
                return None;
            }
            (before, prev) = (prev, ch);
            count += 1;
        }
        Some(count)
    }

    pub(super) fn append(
        &mut self,
        cells: &[Cell<'_>],
        start: usize,
        fonts: [&CTFont; 4],
        out: &mut Vec<Glyph>,
    ) -> bool {
        // Core Text checks the run count including spaces before filtering.
        let original = out.len();
        if cells.len() > MAX_GLYPHS - original {
            return false;
        }
        let Some(count) = Self::eligible_count(cells) else {
            return false;
        };
        out.reserve(count);
        for (col, cell) in cells.iter().enumerate() {
            if cell.ch != 32 {
                let style = usize::from(cell.flags & 3);
                let font = fonts[style];
                let Some(ids) = self.tables[style].get_or_init(|| Self::table(font)) else {
                    out.truncate(original);
                    return false;
                };
                out.push(Glyph {
                    col: start + col,
                    x: 0.,
                    y: 0.,
                    glyph: ids[cell.ch as usize],
                    color: false,
                    span: 0,
                    font: font.retain(),
                });
            }
        }
        #[cfg(test)]
        {
            self.hits += 1;
        }
        true
    }
}

/// Require one nonzero glyph at the cell origin for each visible character.
fn probe(font: &CTFont, text: impl Iterator<Item = u8>) -> Option<Vec<(u8, u16)>> {
    let cells: Vec<_> = text
        .map(|ch| Cell {
            ch: u32::from(ch),
            flags: 0,
            cluster: None,
        })
        .collect();
    let mut glyphs = shape_row(&cells, [font; 4]).ok()?.into_iter();
    let mut result = Vec::new();
    for (col, cell) in cells.iter().enumerate() {
        if cell.ch == 32 {
            continue;
        }
        let g = glyphs.next()?;
        if g.col != col
            || g.glyph == 0
            || g.x != 0.
            || g.y != 0.
            || g.color
            || g.span != 0
            || &*g.font != font
        {
            return None;
        }
        result.push((cell.ch as u8, g.glyph));
    }
    glyphs.next().is_none().then_some(result)
}
