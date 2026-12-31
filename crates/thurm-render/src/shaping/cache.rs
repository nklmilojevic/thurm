use super::{Cell, Glyph, HIDDEN, MAX_UNITS, ShapeError, WIDE_SPACER, shape_row};
use objc2_core_foundation::{CFRetained, Type};
use objc2_core_text::CTFont;
use std::collections::HashMap;
use std::mem;

const MAX_ROWS: usize = 4096;
const MAX_BYTES: usize = 6 << 20;

/// A cache belongs to one fixed set of font faces, feature settings and size.
/// Build a new cache when any of those change. Hits borrow the glyphs directly.
pub struct RowCache {
    fonts: [CFRetained<CTFont>; 4],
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
#[derive(Clone, Default, Hash, PartialEq, Eq)]
struct Key {
    cells: Vec<u64>,
    clusters: Vec<u8>,
}

impl Key {
    fn fill(&mut self, cells: &[Cell<'_>]) -> bool {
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
            fonts: fonts.map(Type::retain),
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
        let cacheable = self.scratch.fill(cells);
        if cacheable && let Some(&idx) = self.current.index.get(&self.scratch) {
            return Ok(&self.current.rows[idx]);
        }

        let (key, glyphs) = if cacheable
            && let Some((key, idx)) = self.previous.index.remove_entry(&self.scratch)
        {
            (key, mem::take(&mut self.previous.rows[idx]))
        } else {
            let glyphs = shape_row(cells, self.fonts.each_ref().map(|f| &**f))?;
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
    use objc2_core_foundation::CFString;

    fn cache() -> RowCache {
        // SAFETY: The name lives through the call and null selects the identity matrix.
        let font = unsafe {
            CTFont::with_name(&CFString::from_str("Menlo-Regular"), 15.0, std::ptr::null())
        };
        RowCache::new([&font; 4])
    }

    fn cell(ch: char) -> Cell<'static> {
        Cell {
            ch: ch as u32,
            flags: 0,
            cluster: None,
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
    fn generation_promotes_hot_rows_and_evicts_cold_rows() {
        let mut cache = cache();
        let hot = [cell('h')];
        let cold = [cell('c')];
        let ptr = cache.shape(&hot).unwrap().as_ptr();
        cache.shape(&cold).unwrap();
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
        let mut key = Key::default();
        key.fill(&cold);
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
