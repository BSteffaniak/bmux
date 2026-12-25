//! Derived raster retention, bounded by both payload bytes and entry count. Each cell keeps
//! where its glyphs lie in the renderer's atlas, so drawing it again hashes no pixels.

use std::sync::Arc;

use crate::{
    atlas::Slot,
    renderer::raster_cache::{Cache, EntryId, fold, fold_text, mix},
    text::{RasterizedCell, TextStyle},
};

/// What a cell's raster depends on, borrowing its text: a lookup allocates nothing.
#[derive(Clone, Copy)]
pub(crate) struct KeyRef<'a> {
    pub text: &'a str,
    pub columns: u16,
    pub style: TextStyle,
    pub size: u32,
    /// Where in a pixel the cell starts, in quarters.
    pub phase: u8,
}

impl KeyRef<'_> {
    fn attributes(self) -> u64 {
        u64::from(self.size)
            | u64::from(self.columns) << 32
            | u64::from(self.phase) << 48
            | u64::from(self.style.bold) << 56
            | u64::from(self.style.italic) << 57
    }

    fn fingerprint(self) -> u64 {
        mix(fold_text(fold(0, self.attributes()), self.text))
    }
}

/// The text of a retained key: nearly every cluster fits inline.
enum KeyText {
    Inline(u8, [u8; 15]),
    Heap(Box<[u8]>),
}

struct Key {
    attributes: u64,
    text: KeyText,
}

impl Key {
    fn new(key: KeyRef<'_>) -> Self {
        let bytes = key.text.as_bytes();
        let mut inline = [0; 15];
        let text = match (inline.get_mut(..bytes.len()), u8::try_from(bytes.len())) {
            (Some(target), Ok(length)) => {
                target.copy_from_slice(bytes);
                KeyText::Inline(length, inline)
            }
            _ => KeyText::Heap(bytes.into()),
        };
        Self {
            attributes: key.attributes(),
            text,
        }
    }

    fn matches(&self, key: KeyRef<'_>) -> bool {
        let text = match &self.text {
            KeyText::Inline(length, bytes) => &bytes[..usize::from(*length)],
            KeyText::Heap(bytes) => bytes,
        };
        self.attributes == key.attributes() && text == key.text.as_bytes()
    }

    const fn heap_bytes(&self) -> usize {
        match &self.text {
            KeyText::Inline(..) => 0,
            KeyText::Heap(bytes) => bytes.len(),
        }
    }
}

/// A rasterized cell and, for each of its glyphs, where the atlas holds it.
pub(crate) struct CachedCell {
    pub cell: Arc<RasterizedCell>,
    pub slots: Box<[Slot]>,
}

impl CachedCell {
    fn new(cell: Arc<RasterizedCell>) -> Self {
        Self {
            slots: vec![Slot::default(); cell.glyphs.len()].into(),
            cell,
        }
    }
}

pub(crate) struct TextCache {
    cells: Cache<Key, CachedCell>,
    /// The last cell too big to retain, held while it is drawn.
    loose: Option<CachedCell>,
}

/// Bounds for a small window's working set: the least a cache is given.
const MIN_ENTRIES: usize = 4096;
const MIN_BYTES: usize = 8 * 1024 * 1024;
const MAX_ENTRIES: usize = 65_536;
const MAX_BYTES: usize = 64 * 1024 * 1024;

impl TextCache {
    pub(crate) fn new() -> Self {
        Self {
            cells: Cache::new(MIN_BYTES, MIN_ENTRIES),
            loose: None,
        }
    }

    /// Size the bounds for a window of `cells` cells and `pixels` pixels: twice what a screen
    /// of entirely distinct cells takes, so its working set always fits.
    pub(crate) fn fit(&mut self, cells: usize, pixels: usize) {
        self.cells.set_bounds(
            pixels.saturating_mul(2).clamp(MIN_BYTES, MAX_BYTES),
            cells.saturating_mul(2).clamp(MIN_ENTRIES, MAX_ENTRIES),
        );
    }

    pub(crate) fn find(&mut self, key: KeyRef<'_>) -> Option<EntryId> {
        self.cells
            .find(key.fingerprint(), |candidate| candidate.matches(key))
    }

    pub(crate) fn cell(&mut self, id: EntryId) -> Option<&mut CachedCell> {
        self.cells.value_mut(id)
    }

    /// Retain `value` where it fits, and give it back to draw either way.
    pub(crate) fn insert(&mut self, key: KeyRef<'_>, value: RasterizedCell) -> &mut CachedCell {
        let owned = Key::new(key);
        // Charge allocation capacities, not lengths: keys, glyph storage, slots and source
        // ranges are all part of the bound.
        let bytes = owned.heap_bytes()
            + std::mem::size_of::<RasterizedCell>()
            + 2 * std::mem::size_of::<usize>()
            + value.glyphs.capacity() * std::mem::size_of::<crate::text::GlyphBitmap>()
            + value.glyphs.len() * std::mem::size_of::<Slot>()
            + value
                .glyphs
                .iter()
                .map(|glyph| glyph.pixels.capacity())
                .sum::<usize>();
        let value = CachedCell::new(Arc::new(value));
        match self.cells.insert(key.fingerprint(), owned, value, bytes) {
            Ok(id) => self.cells.retained(id),
            Err(value) => self.loose.insert(value),
        }
    }

    pub(crate) fn usage(&self) -> (usize, usize) {
        self.cells.usage()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(text: &str) -> KeyRef<'_> {
        KeyRef {
            text,
            columns: 1,
            style: TextStyle::default(),
            size: 16.0_f32.to_bits(),
            phase: 0,
        }
    }

    fn value() -> RasterizedCell {
        RasterizedCell {
            columns: 1,
            source_bytes: 1,
            glyphs: Vec::new(),
        }
    }

    #[test]
    fn every_attribute_and_text_of_any_length_is_part_of_identity() {
        let mut cache = TextCache::new();
        let long = "a\u{301}".repeat(20);
        let base = key("a");
        let bold = TextStyle {
            bold: true,
            italic: false,
        };
        let italic = TextStyle {
            bold: false,
            italic: true,
        };
        let keys = [
            base,
            key(""),
            key("ab"),
            key("fifteen bytes.."),
            key("sixteen bytes..."),
            key(&long),
            KeyRef { columns: 2, ..base },
            KeyRef { phase: 1, ..base },
            KeyRef {
                size: 17.0_f32.to_bits(),
                ..base
            },
            KeyRef {
                style: bold,
                ..base
            },
            KeyRef {
                style: italic,
                ..base
            },
        ];
        for (index, key) in keys.into_iter().enumerate() {
            assert!(cache.find(key).is_none(), "{index}");
            let mut cell = value();
            cell.source_bytes = index;
            cache.insert(key, cell);
        }
        for (index, key) in keys.into_iter().enumerate() {
            let id = cache.find(key).unwrap();
            assert_eq!(cache.cell(id).unwrap().cell.source_bytes, index);
        }
    }

    #[test]
    fn bounds_follow_the_window_within_fixed_limits() {
        let mut cache = TextCache::new();
        let text: Vec<_> = (0..10_000).map(|index| index.to_string()).collect();
        for text in &text {
            cache.insert(key(text), value());
        }
        assert_eq!(cache.usage().0, MIN_ENTRIES);
        // 100x50 cells: twice as many entries.
        cache.fit(5000, 0);
        for text in &text {
            cache.insert(key(text), value());
        }
        assert_eq!(cache.usage().0, 10_000);
        cache.fit(1, 1);
        assert_eq!(cache.usage().0, MIN_ENTRIES);
        assert!(cache.usage().1 <= MIN_BYTES);
    }

    #[test]
    fn a_cell_over_the_budget_is_drawn_but_not_retained() {
        let mut cache = TextCache::new();
        cache.insert(key("a"), value());
        let mut huge = value();
        huge.source_bytes = 7;
        huge.glyphs.reserve_exact(MIN_BYTES / 8);
        assert_eq!(cache.insert(key("b"), huge).cell.source_bytes, 7);
        assert!(cache.find(key("b")).is_none());
        assert!(cache.find(key("a")).is_some(), "it displaced nothing");
    }
}
