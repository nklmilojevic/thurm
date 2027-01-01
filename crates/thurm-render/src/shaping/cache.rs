use super::{Cell, Glyph, HIDDEN, MAX_UNITS, ShapeError, WIDE_SPACER, ascii::Ascii, shape_runs};
use objc2_core_foundation::{CFRetained, Type};
use objc2_core_text::CTFont;
use std::collections::HashMap;
use std::hash::{BuildHasher, Hash, Hasher, RandomState};
use std::mem;

const MAX_ROWS: usize = 4096;
const MAX_BYTES: usize = 6 << 20;

/// A cache belongs to one fixed set of font faces, feature settings and size.
/// Build a new cache when any of those change. Hits borrow the glyphs directly.
pub struct RowCache {
    fonts: [CFRetained<CTFont>; 4],
    ascii: Ascii,
    key_hasher: RandomState,
    current: Generation,
    previous: Generation,
    scratch: Key,
    uncached: Vec<Glyph>,
}

#[derive(Default)]
struct Generation {
    index: HashMap<Key, usize>,
    rows: Vec<Box<[Glyph]>>,
    bytes: usize,
}

// HashMap checks the entire key on collisions. Each packed cell includes its
// own cluster length, so identical bytes split across cells remain distinct.
#[derive(Clone, Default, PartialEq, Eq)]
struct Key {
    row_hash: u64,
    cells: Vec<u64>,
    clusters: Vec<u8>,
}

impl Hash for Key {
    fn hash<H: Hasher>(&self, state: &mut H) {
        state.write_u64(self.row_hash);
    }
}

impl Key {
    fn fill(&mut self, cells: &[Cell<'_>], hasher: &RandomState) -> bool {
        self.cells.clear();
        self.clusters.clear();
        self.cells.reserve(cells.len());
        for cell in cells {
            let mut word = u64::from(cell.flags) << 32;
            if cell.flags & (HIDDEN | WIDE_SPACER) == 0 {
                word |= u64::from(cell.ch);
                if let Some(text) = cell.cluster {
                    // Length zero means absent. Leave room for Some("").
                    if text.len() >= u16::MAX as usize
                        || self.clusters.len() + text.len() > MAX_UNITS * 3
                    {
                        return false;
                    }
                    word |= (text.len() as u64 + 1) << 48;
                    self.clusters.extend_from_slice(text.as_bytes());
                }
            } else if cell.cluster.is_some() {
                // Icon fitting can depend on cluster presence. Never retain
                // the concealed scalar or its cluster contents.
                word |= 1 << 48;
            }
            self.cells.push(word);
        }
        // Both generations share this seed so promotion and table growth
        // can reuse the hash without reading the whole normalized row again.
        self.row_hash = hasher.hash_one((&self.cells, &self.clusters));
        true
    }

    fn bytes(&self, glyphs: &[Glyph]) -> usize {
        size_of::<Self>()
            + size_of::<usize>()
            + size_of::<Box<[Glyph]>>()
            + size_of_val(self.cells.as_slice())
            + self.clusters.len()
            + size_of_val(glyphs)
    }
}

impl RowCache {
    /// Supply regular, bold, italic and bold italic fonts in that order.
    pub fn new(fonts: [&CTFont; 4]) -> Self {
        Self {
            ascii: Ascii::default(),
            fonts: fonts.map(Type::retain),
            key_hasher: RandomState::new(),
            current: Generation::default(),
            previous: Generation::default(),
            scratch: Key::default(),
            uncached: Vec::new(),
        }
    }

    /// Release cached rows, scratch buffers and fallback fonts.
    pub fn clear(&mut self) {
        self.current = Generation::default();
        self.previous = Generation::default();
        self.scratch = Key::default();
        self.uncached = Vec::new();
    }

    /// Reuse a row by content, promoting a previous-generation hit without
    /// cloning its fonts. Oversized rows survive only until the next call.
    pub fn shape(&mut self, cells: &[Cell<'_>]) -> Result<&[Glyph], ShapeError> {
        self.uncached = Vec::new();
        if cells.len() > u16::MAX as usize {
            return Err(ShapeError::RowTooLong);
        }
        let cacheable = self.scratch.fill(cells, &self.key_hasher);
        if cacheable && let Some(&idx) = self.current.index.get(&self.scratch) {
            return Ok(&self.current.rows[idx]);
        }

        let (key, glyphs) = if cacheable
            && let Some((key, idx)) = self.previous.index.remove_entry(&self.scratch)
        {
            (key, mem::take(&mut self.previous.rows[idx]))
        } else {
            let glyphs = shape_runs(
                cells,
                self.fonts.each_ref().map(|f| &**f),
                Some(&mut self.ascii),
            )?;
            if !cacheable || self.scratch.bytes(&glyphs) > MAX_BYTES {
                self.uncached = glyphs;
                return Ok(&self.uncached);
            }
            (self.scratch.clone(), glyphs.into_boxed_slice())
        };
        let bytes = key.bytes(&glyphs);
        if self.current.rows.len() >= MAX_ROWS || self.current.bytes + bytes > MAX_BYTES {
            self.previous = mem::take(&mut self.current);
        }
        let idx = self.current.rows.len();
        self.current.index.insert(key, idx);
        self.current.rows.push(glyphs);
        self.current.bytes += bytes;
        Ok(&self.current.rows[idx])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shaping::{WIDE, shape_row};
    use objc2_core_foundation::CFString;

    fn cache() -> RowCache {
        let fonts = [
            "Menlo-Regular",
            "Menlo-Bold",
            "Menlo-Italic",
            "Menlo-BoldItalic",
        ]
        .map(|name| {
            // SAFETY: The name lives through the call and null selects the identity matrix.
            unsafe { CTFont::with_name(&CFString::from_str(name), 15.0, std::ptr::null()) }
        });
        RowCache::new(fonts.each_ref().map(|f| &**f))
    }

    fn cell(ch: char) -> Cell<'static> {
        Cell {
            ch: ch as u32,
            flags: 0,
            cluster: None,
        }
    }

    #[track_caller]
    fn check_row(cache: &mut RowCache, cells: &[Cell<'_>], hits: usize) {
        let expected = shape_row(cells, cache.fonts.each_ref().map(|f| &**f)).unwrap();
        let before = cache.ascii.hits;
        let actual = cache.shape(cells).unwrap();
        assert_eq!(actual.len(), expected.len());
        for (a, b) in actual.iter().zip(expected) {
            assert_eq!(
                (a.col, a.x, a.y, a.glyph, a.color, a.span, &a.font),
                (b.col, b.x, b.y, b.glyph, b.color, b.span, &b.font)
            );
        }
        assert_eq!(cache.ascii.hits - before, hits);
    }

    #[test]
    fn typed_ascii_misses_use_table_and_match_core_text() {
        let mut cache = cache();
        let mut row = [Cell {
            flags: 1 << 13,
            ..cell(' ')
        }; 50];
        for i in 0..row.len() {
            row[i].ch = u32::from(b'a' + (i % 26) as u8);
            check_row(&mut cache, &row, 1);
        }
        check_row(&mut cache, &row, 0); // Cached row.
        for text in ["  Hello, world!   ", "a+b /usr/bin 42", "a b c"] {
            let row = text.chars().map(cell).collect::<Vec<_>>();
            check_row(&mut cache, &row, 1);
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn bundled_jetbrains_mono_uses_verified_glyphs_for_typing() {
        use objc2_core_foundation::CFData;
        use objc2_core_text::CTFontManagerCreateFontDescriptorFromData;

        // Use the shipped faces without requiring the fonts to be installed.
        let dir =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../macos/Resources/fonts");
        let fonts = ["Regular", "Bold", "Italic", "BoldItalic"].map(|face| {
            let bytes = std::fs::read(dir.join(format!("JetBrainsMono-{face}.ttf"))).unwrap();
            let data = CFData::from_bytes(&bytes);
            // SAFETY: Core Text borrows the data and descriptor for each call.
            // A null transform selects the identity matrix.
            unsafe {
                let descriptor = CTFontManagerCreateFontDescriptorFromData(&data).unwrap();
                let font = CTFont::with_font_descriptor(&descriptor, 15.0, std::ptr::null());
                assert_eq!(font.family_name().to_string(), "JetBrains Mono");
                font
            }
        });
        let mut cache = RowCache::new(fonts.each_ref().map(|font| &**font));
        let plain = "cargo test".chars().map(cell).collect::<Vec<_>>();
        check_row(&mut cache, &plain, 1);
        let mut row = [cell(' '); 50];
        for (i, ch) in "dev main$ ".chars().enumerate() {
            row[i] = cell(ch);
            row[i].flags = match i {
                0..=3 => 1,
                4..=7 => 2,
                _ => 3,
            };
        }
        for i in 10..row.len() {
            row[i].ch = u32::from(b'a' + ((i - 10) % 26) as u8);
            // One table lookup pass for all four faces. With a fallback
            // symbol, only that style run should need Core Text.
            row[8].ch = '$' as u32;
            check_row(&mut cache, &row, 1);
            row[8].ch = '❯' as u32;
            check_row(&mut cache, &row, 3);
        }
    }

    #[test]
    fn typing_after_a_styled_prompt_uses_each_run_font() {
        let mut cache = cache();
        let mut row = [Cell {
            flags: 1 << 13,
            ..cell(' ')
        }; 50];
        for (col, ch) in "dev main$ ".bytes().enumerate() {
            row[col].ch = u32::from(ch);
            row[col].flags |= match col {
                0..=3 => 1,
                4..=7 => 2,
                _ => 0,
            };
        }
        for i in 10..row.len() {
            row[i].ch = u32::from(b'a' + ((i - 10) % 26) as u8);
            check_row(&mut cache, &row, 1);
            // The bold and italic prompt runs and regular keys stay on their
            // tables. Only the bold italic symbol needs Core Text.
            row[8].ch = '❯' as u32;
            row[8].flags |= 3;
            check_row(&mut cache, &row, 3);
            row[8].ch = '$' as u32;
            row[8].flags &= !3;
        }
        row[4].flags |= 3 | (1 << 2) | (1 << 11) | (1 << 14);
        check_row(&mut cache, &row, 1);
        // Adjacent punctuation can only form a ligature within one run.
        let mut arrow = [
            cell('-'),
            Cell {
                flags: 1,
                ..cell('>')
            },
        ];
        check_row(&mut cache, &arrow, 1);
        arrow[0].flags = 1 | (1 << 11);
        check_row(&mut cache, &arrow, 0);
    }

    #[test]
    fn mixed_runs_preserve_cell_origins_and_never_split_unsafe_runs() {
        let mut cache = cache();
        let mut row = " A xaby Z".chars().map(cell).collect::<Vec<_>>();
        // Leading blanks have no run. Other blanks follow the preceding
        // visible style, even when they carry different style bits.
        for (cell, flags) in row.iter_mut().zip([3, 1, 0, 2, 2, 2, 2, 3, 0]) {
            cell.flags = flags;
        }
        for (ch, flags, cluster) in [
            ('🦀' as u32, WIDE, None),
            ('─' as u32, 0, None),
            (0xd800, 0, Some("invalid")),
            ('a' as u32, HIDDEN, Some("hidden")),
            ('a' as u32, 0, Some("a\u{301}")),
            ('a' as u32, 0, Some("ae")),
            ('a' as u32, 0, Some("")),
            ('-' as u32, 0, None),
        ] {
            row[4] = Cell {
                ch,
                flags: flags | 2,
                cluster,
            };
            row[5] = Cell {
                flags: if flags == WIDE { WIDE_SPACER } else { 2 },
                ..cell('>')
            };
            check_row(&mut cache, &row, 2);
        }
        row[4] = Cell {
            flags: 2,
            ..cell('a')
        };
        row[5] = Cell {
            flags: WIDE_SPACER,
            ..cell(' ')
        };
        check_row(&mut cache, &row, 2);
    }

    #[test]
    fn unsupported_rows_use_core_text() {
        let mut cache = cache();
        for text in [
            "a->b", "!=", "www", "0xF", "1X2", "a:b", "A`", "x中", "a\x7f",
        ] {
            let row = text.chars().map(cell).collect::<Vec<_>>();
            check_row(&mut cache, &row, 0);
        }
        for flags in [1 << 8, WIDE_SPACER, HIDDEN] {
            check_row(&mut cache, &[cell('a'), Cell { flags, ..cell('b') }], 0);
        }
        check_row(
            &mut cache,
            &[Cell {
                cluster: Some("a\u{301}"),
                ..cell('a')
            }],
            0,
        );
    }

    #[test]
    fn unverified_face_and_custom_features_use_core_text() {
        use objc2_core_foundation::CFNumber;
        let cache = cache();
        // SAFETY: The descriptor and feature numbers live through each copy.
        // Type 1, selector 2 explicitly enables common ligatures on Menlo.
        let (other, configured) = unsafe {
            let other = CTFont::with_name(&CFString::from_str("Helvetica"), 15.0, std::ptr::null());
            let descriptor = cache.fonts[0]
                .font_descriptor()
                .copy_with_feature(&CFNumber::new_i32(1), &CFNumber::new_i32(2));
            (
                other,
                CTFont::with_font_descriptor(&descriptor, 15.0, std::ptr::null()),
            )
        };
        for font in [other, configured] {
            let regular = &cache.fonts[0];
            let mut mixed = RowCache::new([regular, &font, regular, regular]);
            check_row(&mut mixed, &[cell('a')], 1);
            let bold = |ch| Cell {
                flags: 1,
                ..cell(ch)
            };
            check_row(&mut mixed, &[bold('f'), bold('i')], 0);
            check_row(&mut mixed, &[cell('a'), bold('f'), bold('i'), cell('z')], 2);
        }
    }

    #[test]
    fn hits_reuse_glyphs_and_mutated_rows_miss() {
        let mut cache = cache();
        let mut row = [cell('a'), cell('b')];
        let first = cache.shape(&row).unwrap().as_ptr();
        assert_eq!(first, cache.shape(&row).unwrap().as_ptr());
        row[0].flags = 1;
        assert_ne!(first, cache.shape(&row).unwrap().as_ptr());
        row[0].flags = 0;
        row[0].cluster = Some("a\u{301}");
        let accent = cache.shape(&row).unwrap()[0].glyph;
        row[0].cluster = Some("a\u{302}");
        assert_ne!(accent, cache.shape(&row).unwrap()[0].glyph);
        row[0].cluster = None;
        assert_eq!(first, cache.shape(&row).unwrap().as_ptr());
        assert_eq!(cache.current.index.len(), 4);
    }

    #[test]
    fn cluster_boundaries_and_presence_are_part_of_the_key() {
        let mut cache = cache();
        let mut row = [cell('a'), cell('a')];
        row[0].cluster = Some("aa");
        row[1].cluster = Some("a");
        assert_eq!(cache.shape(&row).unwrap()[1].col, 0);
        row[0].cluster = Some("a");
        row[1].cluster = Some("aa");
        assert_eq!(cache.shape(&row).unwrap()[1].col, 1);
        row[1].cluster = Some("");
        assert_eq!(cache.shape(&row).unwrap().len(), 1);
        row[1].cluster = None;
        assert_eq!(cache.shape(&row).unwrap().len(), 2);
    }

    #[test]
    fn concealed_text_never_enters_the_key() {
        let mut cache = cache();
        let mut row = [Cell {
            flags: HIDDEN,
            cluster: Some("secret"),
            ..cell('x')
        }];
        assert!(cache.shape(&row).unwrap().is_empty());
        row[0].ch = 'y' as u32;
        row[0].cluster = Some("other");
        assert!(cache.shape(&row).unwrap().is_empty());
        assert_eq!(cache.current.index.len(), 1);
        let key = cache.current.index.keys().next().unwrap();
        assert!(key.clusters.is_empty());
        assert_eq!(key.cells[0] as u32, 0);
        row[0].cluster = None;
        cache.shape(&row).unwrap();
        assert_eq!(cache.current.index.len(), 2);
    }

    #[test]
    fn rehashing_a_wide_row_writes_one_u64() {
        use std::hash::{Hash, Hasher};

        struct ByteCount(usize);
        impl Hasher for ByteCount {
            fn write(&mut self, bytes: &[u8]) {
                self.0 += bytes.len();
            }

            fn finish(&self) -> u64 {
                self.0 as u64
            }
        }

        let mut cache = cache();
        let mut row = [cell(' '); 1024];
        row[0].cluster = Some(" ");
        cache.shape(&row).unwrap();
        let key = cache.current.index.keys().next().unwrap();
        let mut count = ByteCount(0);
        key.hash(&mut count);
        assert_eq!(count.0, size_of::<u64>());
    }

    #[test]
    fn matching_hash_still_compares_cells_and_clusters() {
        let mut cache = cache();
        let row = [Cell {
            cluster: Some("aa"),
            ..cell('a')
        }];
        cache.shape(&row).unwrap();
        let index = &cache.current.index;
        // Change one field at a time while keeping the stored hash.
        let mut key = index.keys().next().unwrap().clone();
        key.clusters[1] = b'b';
        assert!(!index.contains_key(&key));
        key.clusters[1] = b'a';
        key.cells[0] ^= 1;
        assert!(!index.contains_key(&key));
    }

    #[test]
    fn generation_promotes_hot_rows_and_evicts_cold_rows() {
        let mut cache = cache();
        let hot = [cell('h')];
        let cold = [cell('c')];
        let ptr = cache.shape(&hot).unwrap().as_ptr();
        cache.shape(&cold).unwrap();
        let mut key = Key::default();
        assert!(key.fill(&cold, &cache.key_hasher));
        assert!(cache.current.index.contains_key(&key));
        for flags in 0..MAX_ROWS - 1 {
            cache
                .shape(&[Cell {
                    flags: flags as u16,
                    ..cell(' ')
                }])
                .unwrap();
        }
        assert_eq!(cache.previous.index.len(), MAX_ROWS);
        assert_eq!(cache.current.index.len(), 1);
        assert_eq!(cache.shape(&hot).unwrap().as_ptr(), ptr);
        assert_eq!(cache.previous.index.len(), MAX_ROWS - 1);
        for flags in 0..MAX_ROWS - 1 {
            cache
                .shape(&[Cell {
                    flags: flags as u16 | 0x8000,
                    ..cell(' ')
                }])
                .unwrap();
        }
        assert!(!cache.previous.index.contains_key(&key));
        assert!(!cache.current.index.contains_key(&key));
        assert_eq!(cache.shape(&hot).unwrap().as_ptr(), ptr);
        cache.clear();
        assert!(cache.previous.rows.is_empty() && cache.current.rows.is_empty());
        assert_eq!(cache.current.bytes, 0);
    }

    #[test]
    fn wide_rows_rotate_at_the_byte_budget() {
        let mut cache = cache();
        let mut row = vec![cell(' '); u16::MAX as usize];
        for n in 0..14 {
            row[0].flags = n;
            cache.shape(&row).unwrap();
            assert!(cache.current.bytes <= MAX_BYTES);
            assert!(cache.previous.bytes <= MAX_BYTES);
        }
        assert!(!cache.previous.rows.is_empty());
    }

    #[test]
    fn oversized_cluster_bypasses_cache_and_errors_never_insert() {
        let mut cache = cache();
        let text = "x".repeat(u16::MAX as usize);
        let big = Cell {
            cluster: Some(&text),
            ..cell('x')
        };
        assert_eq!(cache.shape(&[big]).unwrap().len(), text.len());
        assert!(cache.current.rows.is_empty());
        assert_eq!(cache.shape(&[big; 5]).unwrap_err(), ShapeError::RowTooLong);
        assert!(cache.uncached.is_empty());
        assert!(cache.current.rows.is_empty());
    }
}
