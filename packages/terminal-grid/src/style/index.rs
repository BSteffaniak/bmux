//! The palette's private style → first id index: derived from the palette's id-ordered styles,
//! which stay authoritative, and rebuilt from them whenever it does not cover them all.
//!
//! Every style packs losslessly into a 59-bit key. A palette's first [`SMALL`] keys sit inline,
//! found by comparing them all (no allocation, no hashing). Past that a shared open-addressing
//! table maps keys to ids. Its hash is fixed (no per-process seed, so simulations replay it
//! exactly), so programs choosing styles can choose colliding ones: a style is looked for at
//! most [`PROBES`] slots from its home, and one finding no room there goes to an ordered
//! overflow map. Colliding styles cost a bounded probe and a logarithmic lookup, never a scan of
//! the palette.
//!
//! Extended styles ([`Style::is_extended`]: an underline style other than single, an underline
//! color, a hyperlink) do not fit the key; they are rare, and keep their first ids in an ordered map of their
//! own, keyed losslessly by [`extended_key`].

use super::{Color, Style};
use std::collections::BTreeMap;
use std::sync::Arc;

/// Styles indexed inline before the first table: most palettes never need one.
const SMALL: usize = 8;
/// Inline key of no style (valid keys are below 2^59).
const NO_KEY: u64 = u64::MAX;
/// Slots a lookup or insertion examines before the overflow map.
const PROBES: usize = 64;
/// Most of a table's slots occupied, as a fraction: past it, the table doubles. Seven eighths,
/// as std's `HashMap`: with the first table's 32 slots, tables grow at the palette sizes that
/// map's did (28, 56, 112, ...), so no palette allocates where it used not to.
const LOAD_NUMERATOR: usize = 7;
const LOAD_DENOMINATOR: usize = 8;
/// Slots in a palette's first table.
const FIRST_SLOTS: usize = 32;
/// The fixed hash: `(key ^ SEED) * MULTIPLIER`, both halves of the 128-bit product folded.
const SEED: u64 = 0x243f_6a88_85a3_08d3;
const MULTIPLIER: u64 = 0x9e37_79b9_7f4a_7c15;

/// A style as one integer: two 26-bit colors (two tag bits, 24 payload bits) and seven flags.
///
/// The hot path's helpers are written as single expressions in few functions: the benchmarks'
/// units of work count every function entry and branch taken in this crate (see
/// `docs/development/render-performance.md`), as instructions count every one retired.
#[inline]
pub(super) fn key(style: &Style) -> u64 {
    let fg = match style.fg {
        None => 0,
        Some(Color::Indexed(index)) => 1 << 24 | u64::from(index),
        Some(Color::Rgb { r, g, b }) => {
            2 << 24 | u64::from(r) << 16 | u64::from(g) << 8 | u64::from(b)
        }
    };
    let bg = match style.bg {
        None => 0,
        Some(Color::Indexed(index)) => 1 << 24 | u64::from(index),
        Some(Color::Rgb { r, g, b }) => {
            2 << 24 | u64::from(r) << 16 | u64::from(g) << 8 | u64::from(b)
        }
    };
    let flags = u64::from(style.bold)
        | u64::from(style.italic) << 1
        | u64::from(style.underline) << 2
        | u64::from(style.inverse) << 3
        | u64::from(style.dim) << 4
        | u64::from(style.strike) << 5
        | u64::from(style.hidden) << 6;
    fg | bg << 26 | flags << 52
}

/// An extended style's lossless key: its [`key`] and the attributes past it.
#[inline]
pub(super) fn extended_key(style: &Style) -> ExtendedKey {
    let underline_color = match style.underline_color {
        None => 0,
        Some(Color::Indexed(index)) => 1 << 24 | u64::from(index),
        Some(Color::Rgb { r, g, b }) => {
            2 << 24 | u64::from(r) << 16 | u64::from(g) << 8 | u64::from(b)
        }
    };
    (
        key(style),
        style.underline_style as u64 | underline_color << 3,
        style.link.map_or(0, super::LinkId::get),
    )
}

pub(super) type ExtendedKey = (u64, u64, u64);

/// A key's hash: fixed, so the same in every process and on every platform.
#[inline]
#[allow(clippy::cast_possible_truncation)] // Folding the product's halves.
const fn hash(key: u64) -> u64 {
    let product = (key ^ SEED) as u128 * MULTIPLIER as u128;
    (product >> 64) as u64 ^ product as u64
}

/// A hash's home in a table of `slots`, a power of two: the hash's top bits.
#[inline]
#[allow(clippy::cast_possible_truncation)] // Below `slots`, a `usize`.
const fn home(hash: u64, slots: usize) -> usize {
    (hash >> (64 - slots.trailing_zeros())) as usize
}

/// A table slot: a style's key (plus one, so an empty slot is all zeros) and its first id.
/// Holding the key, a probe confirms a match without reading the palette's styles.
#[derive(Clone, Copy, Default)]
struct Slot {
    key: u64,
    id: u32,
}

/// A lookup's answer in one register: the id found, or [`MISSING`] with the slot where the
/// style's insertion would start (its probe's empty slot), or [`NO_VACANCY`] (no table, or
/// every slot within [`PROBES`] taken).
pub(super) const MISSING: u64 = 1 << 63;
pub(super) const NO_VACANCY: u64 = u32::MAX as u64;

/// The id a lookup found, or the vacancy it left.
#[allow(clippy::cast_possible_truncation)] // A found id was a u32.
const fn answer(lookup: u64) -> Result<u32, u64> {
    if lookup & MISSING == 0 {
        Ok(lookup as u32)
    } else {
        Err(lookup & !MISSING)
    }
}

/// The first empty slot within [`PROBES`] of `hash`'s home, for a key known absent.
fn vacancy(table: &[Slot], hash: u64) -> Option<usize> {
    let mask = table.len() - 1;
    let home = home(hash, table.len());
    (home..home + PROBES)
        .map(|at| at & mask)
        .find(|&at| table[at].key == 0)
}

/// Whether a table of `slots` holding `occupied` must grow before taking another.
#[inline]
const fn full(occupied: usize, slots: usize) -> bool {
    (occupied + 1) * LOAD_DENOMINATOR > slots * LOAD_NUMERATOR
}

/// Each style's first id, for the palette's first `covered` styles.
#[derive(Clone)]
pub(super) struct StyleIndex {
    /// Styles indexed: the palette's first `covered`.
    pub(super) covered: usize,
    /// Keys of styles `0..SMALL`, by id ([`NO_KEY`] past `covered`): duplicates are harmless,
    /// since the first match wins. Unused once there is a table.
    small: [u64; SMALL],
    /// Open-addressing slots (a power of two), shared by clones until one inserts.
    table: Option<Arc<[Slot]>>,
    /// Occupied slots in `table`.
    occupied: usize,
    /// Keys whose probe found no room, with their ids.
    overflow: Option<Arc<BTreeMap<u64, u32>>>,
    /// Extended styles' first ids.
    extended: Option<Arc<BTreeMap<ExtendedKey, u32>>>,
}

impl Default for StyleIndex {
    fn default() -> Self {
        Self {
            covered: 0,
            small: [NO_KEY; SMALL],
            table: None,
            occupied: 0,
            overflow: None,
            extended: None,
        }
    }
}

impl std::fmt::Debug for StyleIndex {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StyleIndex")
            .field("covered", &self.covered)
            .field("slots", &self.table.as_ref().map_or(0, |table| table.len()))
            .field("occupied", &self.occupied)
            .field(
                "overflow",
                &self.overflow.as_ref().map_or(0, |map| map.len()),
            )
            .finish_non_exhaustive()
    }
}

impl StyleIndex {
    /// The first id of the style with `key`, or where its insertion would start: see
    /// [`MISSING`].
    // Inlined into `intern` so its answer stays in registers: plain `#[inline]` left it a call
    // and cost about 12 instructions per lookup (measured with the palette benchmark).
    #[allow(clippy::inline_always)]
    #[inline(always)]
    pub(super) fn find(&self, key: u64) -> u64 {
        let Some(table) = &self.table else {
            // Compare every inline key at once; the first match is the first id.
            let small = &self.small;
            let matches = u32::from(small[0] == key)
                | u32::from(small[1] == key) << 1
                | u32::from(small[2] == key) << 2
                | u32::from(small[3] == key) << 3
                | u32::from(small[4] == key) << 4
                | u32::from(small[5] == key) << 5
                | u32::from(small[6] == key) << 6
                | u32::from(small[7] == key) << 7;
            return if matches == 0 {
                MISSING | NO_VACANCY
            } else {
                u64::from(matches.trailing_zeros())
            };
        };
        let stored = key + 1;
        let mask = table.len() - 1;
        let home = home(hash(key), table.len());
        for at in home..home + PROBES {
            let at = at & mask;
            let slot = table[at];
            if slot.key == stored {
                return u64::from(slot.id);
            }
            if slot.key == 0 {
                // Tables hold at most 2^32 slots: an index fits below the vacancy sentinel.
                return MISSING | at as u64;
            }
        }
        match self.overflow.as_ref().and_then(|map| map.get(&key)) {
            Some(&id) => u64::from(id),
            None => MISSING | NO_VACANCY,
        }
    }

    /// Index the styles the palette gained since the index last saw it (appended by a replica,
    /// or every style of a palette built from styles or deserialized). A duplicate keeps its
    /// first id.
    #[cold]
    pub(super) fn cover(&mut self, styles: &[Style]) {
        while self.covered < styles.len() {
            let id = self.covered;
            if styles[id].is_extended() {
                self.insert_extended(id, &styles[id]);
                continue;
            }
            let key = key(&styles[id]);
            if self.table.is_none()
                && let Some(small) = self.small.get_mut(id)
            {
                // Inline keys may repeat: the first match wins.
                *small = key;
                self.covered = id + 1;
                continue;
            }
            match answer(self.find(key)) {
                Ok(_) => self.covered = id + 1,
                Err(vacancy) => self.insert(id + 1, key, vacancy),
            }
        }
    }

    /// The first id of an extended style, if indexed.
    #[cold]
    pub(super) fn find_extended(&self, style: &Style) -> Option<u32> {
        self.extended
            .as_ref()
            .and_then(|map| map.get(&extended_key(style)).copied())
    }

    /// Index extended style `style` at `id`, the palette's next uncovered style, unless an
    /// earlier id holds it.
    #[cold]
    pub(super) fn insert_extended(&mut self, id: usize, style: &Style) {
        self.covered = id + 1;
        Arc::make_mut(self.extended.get_or_insert_default())
            .entry(extended_key(style))
            .or_insert_with(|| u32::try_from(id).unwrap_or(u32::MAX));
    }

    /// Index the palette's last style, with `key`, which no earlier style has, now that the
    /// palette holds `len` styles; `vacancy` is where [`Self::find`] left it.
    #[inline]
    pub(super) fn insert(&mut self, len: usize, key: u64, vacancy: u64) {
        let id = len - 1;
        self.covered = len;
        let id32 = u32::try_from(id).unwrap_or(u32::MAX);
        match &mut self.table {
            None => {
                if let Some(small) = self.small.get_mut(id) {
                    *small = key;
                } else {
                    self.promote();
                    self.place(key, id32);
                }
            }
            Some(table) => match usize::try_from(vacancy) {
                Ok(at) if vacancy != NO_VACANCY && !full(self.occupied, table.len()) => {
                    Arc::make_mut(table)[at] = Slot {
                        key: key + 1,
                        id: id32,
                    };
                    self.occupied += 1;
                }
                _ => self.place(key, id32),
            },
        }
    }

    /// Move the inline keys into a first table.
    #[cold]
    fn promote(&mut self) {
        self.table = Some(std::iter::repeat_n(Slot::default(), FIRST_SLOTS).collect());
        for (id, key) in self.small.into_iter().enumerate() {
            // A deserialized palette's inline keys may repeat: keep the first.
            if key != NO_KEY && answer(self.find(key)).is_err() {
                self.place(key, u32::try_from(id).unwrap_or(u32::MAX));
            }
        }
    }

    /// Put `key`, absent from the index, in the table (grown first when it would pass the load
    /// limit) or the overflow.
    #[cold]
    fn place(&mut self, key: u64, id: u32) {
        if self
            .table
            .as_ref()
            .is_some_and(|table| full(self.occupied, table.len()))
        {
            self.grow();
        }
        let hash = hash(key);
        loop {
            let Some(table) = &mut self.table else {
                return;
            };
            if let Some(at) = vacancy(table, hash) {
                Arc::make_mut(table)[at] = Slot { key: key + 1, id };
                self.occupied += 1;
                return;
            }
            // A long run of taken slots in a table at least half full is chance: grow it.
            // In an emptier one the styles were chosen to collide: they take the overflow map.
            if self.occupied * 2 < table.len() {
                Arc::make_mut(self.overflow.get_or_insert_default()).insert(key, id);
                return;
            }
            self.grow();
        }
    }

    /// Double the table, re-homing every slot by its key's hash, and give overflowed keys
    /// another chance at a slot.
    #[cold]
    fn grow(&mut self) {
        let Some(old) = self.table.take() else {
            return;
        };
        let mut table: Arc<[Slot]> = std::iter::repeat_n(Slot::default(), old.len() * 2).collect();
        let slots = Arc::get_mut(&mut table).expect("a new table is unshared");
        let mut overflow = BTreeMap::new();
        let mut occupied = 0;
        let held = old
            .iter()
            .filter(|slot| slot.key != 0)
            .map(|slot| (slot.key - 1, slot.id));
        for (key, id) in held.chain(
            self.overflow
                .take()
                .iter()
                .flat_map(|map| map.iter().map(|(&key, &id)| (key, id))),
        ) {
            if let Some(at) = vacancy(slots, hash(key)) {
                slots[at] = Slot { key: key + 1, id };
                occupied += 1;
            } else {
                overflow.insert(key, id);
            }
        }
        self.table = Some(table);
        self.occupied = occupied;
        self.overflow = (!overflow.is_empty()).then(|| Arc::new(overflow));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[allow(clippy::unnecessary_wraps)] // Styles hold optional colors.
    fn rgb(r: u8, g: u8, b: u8) -> Option<Color> {
        Some(Color::Rgb { r, g, b })
    }

    /// Every distinct style packs to a distinct key below 2^59, the default to zero.
    #[test]
    fn keys_are_lossless() {
        let colors = [
            None,
            Some(Color::Indexed(0)),
            Some(Color::Indexed(1)),
            Some(Color::Indexed(255)),
            rgb(0, 0, 0),
            rgb(0, 0, 1),
            rgb(0, 1, 0),
            rgb(1, 0, 0),
            rgb(255, 255, 255),
        ];
        let mut seen = std::collections::HashMap::new();
        for fg in colors {
            for bg in colors {
                for flags in 0..128_u8 {
                    let style = Style {
                        fg,
                        bg,
                        bold: flags & 1 != 0,
                        italic: flags & 2 != 0,
                        underline: flags & 4 != 0,
                        inverse: flags & 8 != 0,
                        dim: flags & 16 != 0,
                        strike: flags & 32 != 0,
                        hidden: flags & 64 != 0,
                        ..Style::default()
                    };
                    let key = key(&style);
                    assert!(key < 1 << 59);
                    assert_eq!(seen.insert(key, style), None, "{style:?}");
                }
            }
        }
        assert_eq!(key(&Style::default()), 0);
        assert_eq!(seen.len(), colors.len() * colors.len() * 128);
    }

    /// Extended keys tell apart every underline style and color, and the style they extend.
    #[test]
    fn extended_keys_are_lossless() {
        use super::super::UnderlineStyle;
        let colors = [None, Some(Color::Indexed(0)), rgb(0, 0, 0), rgb(1, 2, 3)];
        let kinds = [
            UnderlineStyle::Single,
            UnderlineStyle::Double,
            UnderlineStyle::Curly,
            UnderlineStyle::Dotted,
            UnderlineStyle::Dashed,
        ];
        let mut seen = std::collections::HashMap::new();
        for fg in colors {
            for underline_color in colors {
                for underline_style in kinds {
                    let style = Style {
                        fg,
                        underline: true,
                        underline_style,
                        underline_color,
                        ..Style::default()
                    };
                    assert_eq!(seen.insert(extended_key(&style), style), None, "{style:?}");
                }
            }
        }
        assert_eq!(seen.len(), colors.len() * colors.len() * kinds.len());
    }

    /// The hash is fixed: the same in every process and on every platform.
    #[test]
    fn hashes_are_fixed() {
        let samples: Vec<u64> = [0, 1, 1 << 24, 2 << 24 | 0x00ff_00ff, (1 << 59) - 1]
            .into_iter()
            .map(hash)
            .collect();
        assert_eq!(
            samples,
            [
                0xe184_8576_4ba0_3644,
                0x4fcd_fcac_ca5a_aa31,
                0x2805_cff2_71c6_4edd,
                0x6458_a5ab_bb2d_93a9,
                0x47fe_91c3_90d8_8145,
            ]
        );
    }

    /// A deserialized palette repeating a style among its first inline keys keeps one table
    /// entry for it when the table is first built, holding the first id: a second entry
    /// would take a slot and could be found first once growth re-homes a wrapped run.
    #[test]
    fn first_table_holds_each_inline_key_once() {
        let style = |n: u8| Style {
            fg: Some(Color::Indexed(n)),
            ..Style::default()
        };
        let mut styles = vec![Style::default(), style(1), style(2), style(1), style(1)];
        styles.extend((3..=6).map(style));
        let mut index = StyleIndex::default();
        index.cover(&styles);
        assert!(index.table.is_some(), "{index:?}");
        // Nine styles, two repeats: seven distinct entries.
        assert_eq!(index.occupied, 7, "{index:?}");
        assert_eq!(answer(index.find(key(&style(1)))), Ok(1));
        // So through growth too.
        for n in 7..=200 {
            styles.push(style(n));
            index.cover(&styles);
        }
        assert_eq!(index.occupied, styles.len() - 2, "{index:?}");
        assert_eq!(answer(index.find(key(&style(1)))), Ok(1));
    }

    /// Styles whose hashes share their top 12 bits: one home in any table of up to 4096 slots.
    fn colliding(count: usize) -> Vec<Style> {
        let target = hash(key(&Style {
            fg: rgb(0, 0, 0),
            ..Style::default()
        })) >> 52;
        (0..1_u32 << 24)
            .map(|rgb24| {
                let [_, r, g, b] = rgb24.to_be_bytes();
                Style {
                    fg: rgb(r, g, b),
                    ..Style::default()
                }
            })
            .filter(|style| hash(key(style)) >> 52 == target)
            .take(count)
            .collect()
    }

    /// The first id of `style` among `styles`, by scanning: the index's reference.
    fn first(styles: &[Style], style: &Style) -> Option<u32> {
        styles
            .iter()
            .position(|held| held == style)
            .map(|id| u32::try_from(id).unwrap())
    }

    /// Programs can choose styles that collide under the fixed hash: past [`PROBES`] they go to
    /// the overflow map, stay findable as the table grows, and keep their first ids.
    #[test]
    fn colliding_styles_overflow_and_stay_findable() {
        let all = colliding(400);
        let (colliding, absent) = all.split_at(300);
        let mut styles = vec![Style::default()];
        let mut index = StyleIndex::default();
        index.cover(&styles);
        let filler = |n: u32| Style {
            bg: Some(Color::Indexed(u8::try_from(n % 256).unwrap())),
            fg: rgb(1, u8::try_from(n / 256).unwrap(), 7),
            ..Style::default()
        };
        // Interleave colliding styles with others, so the table grows past them.
        for (n, style) in colliding.iter().enumerate() {
            for style in [*style, filler(u32::try_from(n).unwrap())] {
                let key = key(&style);
                let found = answer(index.find(key));
                assert_eq!(found.ok(), first(&styles, &style));
                styles.push(style);
                if let Err(vacancy) = found {
                    index.insert(styles.len(), key, vacancy);
                }
                assert_eq!(answer(index.find(key)).ok(), first(&styles, &style));
            }
        }
        assert!(
            index.overflow.as_ref().is_some_and(|map| map.len() > 100),
            "{index:?}"
        );
        for style in &styles {
            assert_eq!(answer(index.find(key(style))).ok(), first(&styles, style));
        }
        // Rebuilt from the styles alone, as for a deserialized palette.
        let mut rebuilt = StyleIndex::default();
        rebuilt.cover(&styles);
        for style in &styles {
            assert_eq!(answer(rebuilt.find(key(style))).ok(), first(&styles, style));
        }
        // Absent colliding styles are misses, not wrong ids.
        for style in absent {
            assert_eq!(answer(index.find(key(style))).ok(), None);
        }
    }
}
