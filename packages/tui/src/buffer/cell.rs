//! Compact cells: what a [`Buffer`](super::Buffer) stores for each terminal cell.
//!
//! A [`Cell`] is 16 bytes and `Copy`: eight bytes of text and eight of style. Text of up to
//! [`INLINE`] bytes (every ASCII character, CJK ideograph, accented letter and most emoji) is
//! stored in the cell itself, with the cell's width and wide-continuation flag in its last byte.
//! A style without an underline colour or a hyperlink (nearly every style) is packed into the
//! style word: both colours and the modifiers. Longer text and the remaining styles are kept
//! once in the buffer's [`Tables`] and the cell holds their index.
//!
//! Every value has exactly one encoding in a given buffer: text is inline exactly when it fits,
//! a style is packed exactly when it can be, and each table holds a value at most once. So two
//! cells of one buffer are equal exactly when their bits are, and copying, comparing and moving
//! cells is copying, comparing and moving memory. Cells of different buffers that name table
//! entries are compared by what they resolve to ([`CellRef`]), never by index, so nothing
//! anyone sees depends on the order values were interned in.

use std::fmt;
use std::sync::Arc;
// simulation-safe: a cache of what the cells say, right whenever it is read
use std::sync::atomic::{AtomicU64, Ordering};

use crate::style::{Color, Modifier, Style};

/// Longest text stored inside a cell, in bytes.
pub const INLINE: usize = 7;

/// The byte of a cell's text holding its length, width and flags.
const META: usize = 7;
/// Inline text length, `0..=INLINE`.
const LEN_MASK: u8 = 0b0000_0111;
/// The text is a symbol table index (the first four bytes, native order).
const TABLE: u8 = 0b0000_1000;
const WIDTH_SHIFT: u32 = 4;
const WIDTH_MASK: u8 = 0b0011_0000;
/// The cell continues the wide grapheme to its left.
const CONTINUATION: u8 = 0b0100_0000;

/// Bits of one packed colour: `0` none, `1` the default colour, `2..=17` the sixteen ANSI
/// colours, `0x100 | n` palette index `n`, `1 << 24 | rgb` a 24-bit colour.
const COLOR_BITS: u32 = 25;
const COLOR_MASK: u64 = (1 << COLOR_BITS) - 1;
const RGB: u64 = 1 << 24;
const INDEXED: u64 = 0x100;
const BG_SHIFT: u32 = COLOR_BITS;
const MODIFIER_SHIFT: u32 = 2 * COLOR_BITS;
/// The style word is a style table index (its low 32 bits).
const EXTENDED: u64 = 1 << 63;

/// One render-buffer cell: its text, width and style in 16 bytes.
///
/// A cell's text or style may be an index into its buffer's tables, so a `Cell` means something
/// only together with the buffer it came from: read cells through [`CellRef`]
/// ([`Buffer::get`](super::Buffer::get), [`Buffer::cells`](super::Buffer::cells)), which
/// resolves them. Equality on `Cell` compares bits, which is equality of content only between
/// cells of one buffer.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Cell {
    text: [u8; 8],
    style: u64,
}

const _: () = assert!(std::mem::size_of::<Cell>() == 16);

impl Default for Cell {
    fn default() -> Self {
        Self::BLANK
    }
}

impl Cell {
    /// A blank: one space, unstyled.
    pub const BLANK: Self = Self::ascii(b' ', 0);

    /// One ASCII byte, width one, with packed style `style`.
    pub(crate) const fn ascii(byte: u8, style: u64) -> Self {
        let mut text = [0; 8];
        text[0] = byte;
        text[META] = 1 | (1 << WIDTH_SHIFT);
        Self { text, style }
    }

    /// The continuation of a wide grapheme with packed style `style`.
    pub(crate) const fn continuation(style: u64) -> Self {
        let mut text = [0; 8];
        text[META] = CONTINUATION;
        Self { text, style }
    }

    /// `symbol` stored inline, if it fits.
    #[inline]
    pub(crate) fn inline(symbol: &str, width: u8, continuation: bool, style: u64) -> Option<Self> {
        let bytes = symbol.as_bytes();
        if bytes.len() > INLINE {
            return None;
        }
        let mut text = [0; 8];
        // One byte, most cells, without a copy call.
        if let [byte] = bytes {
            text[0] = *byte;
        } else {
            text[..bytes.len()].copy_from_slice(bytes);
        }
        let len = u8::try_from(bytes.len()).unwrap_or(0);
        text[META] = len | meta_flags(width, continuation);
        Some(Self { text, style })
    }

    /// A cell whose text is symbol table entry `id`.
    pub(crate) const fn in_table(id: u32, width: u8, continuation: bool, style: u64) -> Self {
        let id = id.to_ne_bytes();
        let mut text = [0; 8];
        text[0] = id[0];
        text[1] = id[1];
        text[2] = id[2];
        text[3] = id[3];
        text[META] = TABLE | meta_flags(width, continuation);
        Self { text, style }
    }

    /// This logical cell's terminal width: 1 or 2 for a leader, 0 for a continuation.
    #[must_use]
    pub const fn width(self) -> u8 {
        (self.text[META] & WIDTH_MASK) >> WIDTH_SHIFT
    }

    /// Whether this physical cell continues the wide leader to its left.
    #[must_use]
    pub const fn is_wide_continuation(self) -> bool {
        self.text[META] & CONTINUATION != 0
    }

    /// Whether this cell leads a width-two grapheme.
    #[must_use]
    pub const fn is_wide_leader(self) -> bool {
        self.width() == 2 && !self.is_wide_continuation()
    }

    /// Whether this is a narrow standalone cell: width one, not a continuation.
    pub(crate) const fn is_narrow(self) -> bool {
        self.text[META] & (WIDTH_MASK | CONTINUATION) == 1 << WIDTH_SHIFT
    }

    /// The symbol table entry the text is, if it is one.
    pub(crate) fn text_id(self) -> Option<u32> {
        (self.text[META] & TABLE != 0)
            .then(|| u32::from_ne_bytes([self.text[0], self.text[1], self.text[2], self.text[3]]))
    }

    /// The style table entry the style is, if it is one.
    pub(crate) fn style_id(self) -> Option<u32> {
        (self.style & EXTENDED != 0).then(|| u32::try_from(self.style & 0xffff_ffff).unwrap_or(0))
    }

    /// Whether the text or the style is a table entry.
    pub(crate) const fn uses_tables(self) -> bool {
        self.text[META] & TABLE != 0 || self.style & EXTENDED != 0
    }

    /// Whether two cells of the same buffer have the same style.
    #[must_use]
    pub const fn same_style(self, other: Self) -> bool {
        self.style == other.style
    }

    /// The packed style.
    pub(crate) const fn style_bits(self) -> u64 {
        self.style
    }

    /// This cell with packed style `style`.
    pub(crate) const fn with_style_bits(mut self, style: u64) -> Self {
        self.style = style;
        self
    }

    /// The inline text, if the text is inline.
    pub(crate) fn inline_text(&self) -> Option<&str> {
        if self.text[META] & TABLE != 0 {
            return None;
        }
        let bytes = &self.text[..usize::from(self.text[META] & LEN_MASK)];
        debug_assert!(std::str::from_utf8(bytes).is_ok());
        // Inline text is only written whole from a `&str` (`inline`) or as one ASCII byte, so
        // it is always valid UTF-8; an invalid sequence is impossible, but would read as empty.
        Some(std::str::from_utf8(bytes).unwrap_or_default())
    }

    /// The length of the text in bytes, if it is inline.
    pub(crate) const fn inline_len(self) -> Option<usize> {
        if self.text[META] & TABLE != 0 {
            None
        } else {
            Some((self.text[META] & LEN_MASK) as usize)
        }
    }

    /// The first byte of the text, if the text is one byte.
    pub(crate) const fn single_byte(self) -> Option<u8> {
        if self.text[META] & (LEN_MASK | TABLE) == 1 {
            Some(self.text[0])
        } else {
            None
        }
    }
}

/// The run of cells the ANSI encoder writes at once from the start of `cells`: each exactly one
/// byte of inline text, not continuing a wide grapheme, in style word `style`. Their bytes go
/// into `run` (control bytes, which cells installed verbatim may hold, as spaces) up to its
/// length; returns how many. One call per run, so the work gate counts no call per cell.
pub fn ascii_run(cells: &[Cell], style: u64, run: &mut [u8]) -> usize {
    let mut len = 0;
    for (cell, slot) in cells.iter().zip(run.iter_mut()) {
        // Both tests as one integer test: one branch per cell.
        let meta = u64::from(cell.text[META] & (LEN_MASK | TABLE | CONTINUATION));
        if (meta ^ 1) | (cell.style ^ style) != 0 {
            break;
        }
        let byte = cell.text[0];
        *slot = if byte.is_ascii_control() { b' ' } else { byte };
        len += 1;
    }
    len
}

const fn meta_flags(width: u8, continuation: bool) -> u8 {
    let width = if width > 3 { 3 } else { width };
    (width << WIDTH_SHIFT) | if continuation { CONTINUATION } else { 0 }
}

impl fmt::Debug for Cell {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut debug = formatter.debug_struct("Cell");
        match (self.inline_text(), self.text_id()) {
            (Some(text), _) => debug.field("symbol", &text),
            (None, id) => debug.field("symbol_id", &id),
        };
        match self.style_id() {
            Some(id) => debug.field("style_id", &id),
            None => debug.field("style", &unpack_style(self.style)),
        };
        debug
            .field("width", &self.width())
            .field("wide_continuation", &self.is_wide_continuation())
            .finish_non_exhaustive()
    }
}

/// The packed code of an optional colour.
#[inline]
const fn color_code(color: Option<Color>) -> u64 {
    let Some(color) = color else {
        return 0;
    };
    match color {
        Color::Default => 1,
        Color::Black => 2,
        Color::Red => 3,
        Color::Green => 4,
        Color::Yellow => 5,
        Color::Blue => 6,
        Color::Magenta => 7,
        Color::Cyan => 8,
        Color::White => 9,
        Color::BrightBlack => 10,
        Color::BrightRed => 11,
        Color::BrightGreen => 12,
        Color::BrightYellow => 13,
        Color::BrightBlue => 14,
        Color::BrightMagenta => 15,
        Color::BrightCyan => 16,
        Color::BrightWhite => 17,
        Color::Indexed(index) => INDEXED | index as u64,
        Color::Rgb(red, green, blue) => {
            RGB | (red as u64) << 16 | (green as u64) << 8 | blue as u64
        }
    }
}

/// The colour a packed code stands for.
fn code_color(code: u64) -> Option<Color> {
    let [blue, green, red, ..] = code.to_le_bytes();
    if code & RGB != 0 {
        return Some(Color::Rgb(red, green, blue));
    }
    if code & INDEXED != 0 {
        return Some(Color::Indexed(blue));
    }
    // Codes `0..=17`: an index, not a match, as the work gate counts each arm taken.
    NAMED_COLORS
        .get(usize::from(blue))
        .copied()
        .unwrap_or_default()
}

/// The colours of codes `0..=17`: none, the default colour, then the sixteen ANSI colours.
const NAMED_COLORS: [Option<Color>; 18] = {
    let mut colors = [None; 18];
    colors[1] = Some(Color::Default);
    let mut index = 0;
    while index < 16 {
        colors[index + 2] = Some(Color::ANSI_16[index]);
        index += 1;
    }
    colors
};

/// `style` packed into a style word, when it has no underline colour, no link and only defined
/// modifiers; otherwise it is a style table entry.
#[must_use]
#[inline]
pub const fn pack_style(style: Style) -> Option<u64> {
    let modifiers = style.modifiers.bits();
    // Without short-circuits: one branch for the rare case.
    if style.underline_color.is_some()
        | style.link.is_some()
        | (modifiers & !Modifier::ALL.bits() != 0)
    {
        return None;
    }
    Some(
        color_code(style.fg)
            | color_code(style.bg) << BG_SHIFT
            | (modifiers as u64) << MODIFIER_SHIFT,
    )
}

/// The style a packed style word (not a table entry) stands for.
pub fn unpack_style(bits: u64) -> Style {
    Style {
        fg: code_color(bits & COLOR_MASK),
        bg: code_color((bits >> BG_SHIFT) & COLOR_MASK),
        modifiers: Modifier::from_bits(
            u16::try_from((bits >> MODIFIER_SHIFT) & 0xfff).unwrap_or(0),
        ),
        underline_color: None,
        link: None,
    }
}

/// A style table entry's style word.
pub const fn extended_style(id: u32) -> u64 {
    EXTENDED | id as u64
}

/// Every field of a style, in three words (what the style table hashes).
type StyleKey = (u64, u64, u32);

const fn style_key(style: &Style) -> StyleKey {
    (
        color_code(style.fg) | color_code(style.bg) << BG_SHIFT,
        color_code(style.underline_color) | (style.modifiers.bits() as u64) << COLOR_BITS,
        match style.link {
            Some(link) => link.get(),
            None => 0,
        },
    )
}

/// A style's words folded into one; [`EntryIndex`] spreads the bits.
const fn style_hash(key: StyleKey) -> u64 {
    key.0 ^ key.1.rotate_left(21) ^ (key.2 as u64).rotate_left(42)
}

/// FNV-1a over the bytes.
fn symbol_hash(symbol: &str) -> u64 {
    symbol
        .bytes()
        .fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
            (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
        })
}

/// The index of a table's entries by hash: an open-addressed slot array of entry indexes,
/// probed linearly and kept at most half full. Entries are only ever appended (ids `0..len`)
/// or all cleared, so it needs no removal. It only answers whether a value is present and
/// where, so nothing depends on the hash beyond lookup speed.
#[derive(Debug, Clone)]
struct EntryIndex {
    /// A power of two in length (or empty); [`Self::FREE`] marks an unused slot.
    slots: Vec<u32>,
    /// `64 - log2(slots.len())`: a hash's top bits, after multiplying, pick its first slot.
    shift: u32,
}

impl EntryIndex {
    const FREE: u32 = u32::MAX;
    const MIN_SLOTS: usize = 64;

    const fn new() -> Self {
        Self {
            slots: Vec::new(),
            shift: 64,
        }
    }

    /// Forget every entry, keeping the slot storage.
    fn clear(&mut self) {
        self.slots.clear();
    }

    // Fibonacci hashing: the product's top `64 - shift` bits (fewer than 32) pick the slot, so
    // the cast never truncates.
    #[allow(clippy::cast_possible_truncation)]
    const fn slot(&self, hash: u64) -> usize {
        (hash.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> self.shift) as usize
    }

    /// The entry with `hash` that `is` accepts, if any.
    #[inline]
    fn find(&self, hash: u64, mut is: impl FnMut(usize) -> bool) -> Option<u32> {
        if self.slots.is_empty() {
            return None;
        }
        let mut slot = self.slot(hash);
        loop {
            let id = self.slots[slot];
            if id == Self::FREE {
                return None;
            }
            if usize::try_from(id).is_ok_and(&mut is) {
                return Some(id);
            }
            slot = (slot + 1) & (self.slots.len() - 1);
        }
    }

    /// Index entry `id` (the newest, so entries `0..id` are already indexed) with `hash`;
    /// `hash_of` gives the hash of an older entry, for when the slots grow.
    fn insert(&mut self, id: u32, hash: u64, hash_of: impl Fn(usize) -> u64) {
        let len = usize::try_from(id).unwrap_or(usize::MAX).saturating_add(1);
        if len.saturating_mul(2) > self.slots.len() {
            let slots = len
                .saturating_mul(2)
                .next_power_of_two()
                .max(Self::MIN_SLOTS);
            self.slots.clear();
            self.slots.resize(slots, Self::FREE);
            self.shift = 64 - slots.trailing_zeros();
            for (older, entry) in (0..id).enumerate() {
                self.place(entry, hash_of(older));
            }
        }
        self.place(id, hash);
    }

    fn place(&mut self, id: u32, hash: u64) {
        let mut slot = self.slot(hash);
        while self.slots[slot] != Self::FREE {
            slot = (slot + 1) & (self.slots.len() - 1);
        }
        self.slots[slot] = id;
    }
}

/// A style word kept as a lookup hint (`0` for none; every style table entry's word has
/// [`EXTENDED`] set). Atomic only so tables shared between threads can be hinted through `&`:
/// it is never read for anything but a hint the reader checks.
#[derive(Debug, Default)]
struct StyleHint(AtomicU64);

impl StyleHint {
    const fn new() -> Self {
        Self(AtomicU64::new(0))
    }

    fn get(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }

    fn set(&self, bits: u64) {
        self.0.store(bits, Ordering::Relaxed);
    }
}

impl Clone for StyleHint {
    fn clone(&self) -> Self {
        Self(AtomicU64::new(self.get()))
    }
}

/// Tables are compacted once they hold more than this many entries and twice what was live at
/// the last compaction.
const COMPACT_FLOOR: usize = 256;

/// The values a buffer's cells name by index: graphemes too long to store inline and styles too
/// rich to pack. Each value is held once.
#[derive(Debug, Clone)]
pub struct Tables {
    symbols: Vec<Box<str>>,
    symbol_index: EntryIndex,
    styles: Vec<Style>,
    /// `style_key` of each of `styles`, which lookups compare.
    style_keys: Vec<StyleKey>,
    style_index: EntryIndex,
    /// The style word last looked up or added (see [`Self::hinted_style`]).
    last_style: StyleHint,
    /// Entries beyond which the next write compacts the tables.
    compact_at: usize,
}

impl Default for Tables {
    fn default() -> Self {
        Self::new()
    }
}

/// The tables of a buffer that has none.
// simulation-safe: nothing changes it
pub static EMPTY_TABLES: Tables = Tables::new();

impl Tables {
    const fn new() -> Self {
        Self {
            symbols: Vec::new(),
            symbol_index: EntryIndex::new(),
            styles: Vec::new(),
            style_keys: Vec::new(),
            style_index: EntryIndex::new(),
            last_style: StyleHint::new(),
            compact_at: COMPACT_FLOOR,
        }
    }

    /// Entries held.
    pub(crate) const fn len(&self) -> usize {
        self.symbols.len() + self.styles.len()
    }

    pub(crate) const fn is_empty(&self) -> bool {
        self.symbols.is_empty() && self.styles.is_empty()
    }

    fn clear(&mut self) {
        self.symbols.clear();
        self.symbol_index.clear();
        self.styles.clear();
        self.style_keys.clear();
        self.style_index.clear();
        self.last_style.set(0);
        self.compact_at = COMPACT_FLOOR;
    }

    /// The index of `symbol` in the symbol table, if it is there.
    fn symbol_id(&self, symbol: &str, hash: u64) -> Option<u32> {
        self.symbol_index.find(hash, |id| {
            self.symbols.get(id).is_some_and(|entry| **entry == *symbol)
        })
    }

    /// The index of the style with `key` in the style table, if it is there.
    #[inline]
    fn style_id(&self, key: StyleKey) -> Option<u32> {
        self.style_index
            .find(style_hash(key), |id| self.style_keys.get(id) == Some(&key))
    }

    fn intern_symbol(&mut self, symbol: &str) -> u32 {
        let hash = symbol_hash(symbol);
        if let Some(id) = self.symbol_id(symbol, hash) {
            return id;
        }
        // Tables hold at most about two entries per cell, and a buffer has under 2^32 cells.
        let id = u32::try_from(self.symbols.len()).unwrap_or(u32::MAX);
        self.symbols.push(symbol.into());
        let symbols = &self.symbols;
        self.symbol_index.insert(id, hash, |older| {
            symbol_hash(symbols.get(older).map_or("", |symbol| symbol))
        });
        id
    }

    fn intern_style(&mut self, style: Style, key: StyleKey) -> u32 {
        if let Some(id) = self.style_id(key) {
            return id;
        }
        let id = u32::try_from(self.styles.len()).unwrap_or(u32::MAX);
        self.styles.push(style);
        self.style_keys.push(key);
        let keys = &self.style_keys;
        self.style_index.insert(id, style_hash(key), |older| {
            keys.get(older).copied().map_or(0, style_hash)
        });
        id
    }

    /// The style word of the style with `key` when it is the one last looked up or added.
    ///
    /// Rich styles come in runs (a line of links or of underline-coloured diagnostics), so this
    /// answers most lookups with one comparison instead of a search. The hint is checked
    /// against the entry it names, so a stale or raced one only misses: nothing depends on it.
    #[inline]
    fn hinted_style(&self, key: StyleKey) -> Option<u64> {
        let bits = self.last_style.get();
        let id = usize::try_from(bits & 0xffff_ffff).ok()?;
        (bits != 0 && self.style_keys.get(id) == Some(&key)).then_some(bits)
    }

    /// The text of a cell of these tables.
    pub(crate) fn text<'a>(&'a self, cell: &'a Cell) -> &'a str {
        cell.inline_text().map_or_else(
            || {
                cell.text_id()
                    .and_then(|id| self.symbols.get(usize::try_from(id).ok()?))
                    .map_or("", |symbol| symbol)
            },
            |text| text,
        )
    }

    /// The style of a cell of these tables.
    pub(crate) fn style(&self, cell: Cell) -> Style {
        self.style_of_bits(cell.style)
    }

    /// The style a style word of these tables stands for.
    pub(crate) fn style_of_bits(&self, bits: u64) -> Style {
        if bits & EXTENDED == 0 {
            return unpack_style(bits);
        }
        usize::try_from(bits & 0xffff_ffff)
            .ok()
            .and_then(|id| self.styles.get(id))
            .copied()
            .unwrap_or_default()
    }

    /// The style word `style` has in these tables, if it can be told without adding to them.
    fn known_style_bits(&self, style: &Style) -> Option<u64> {
        pack_style(*style).or_else(|| self.style_id(style_key(style)).map(extended_style))
    }
}

/// A buffer's tables, shared between clones until one of them adds a value.
#[derive(Debug, Clone, Default)]
pub struct SharedTables(Option<Arc<Tables>>);

impl SharedTables {
    pub(crate) fn get(&self) -> &Tables {
        self.0.as_deref().unwrap_or(&EMPTY_TABLES)
    }

    /// Whether no cell can name an entry.
    pub(crate) fn is_empty(&self) -> bool {
        self.0.as_deref().is_none_or(Tables::is_empty)
    }

    /// Whether both are the same tables, so cell bits mean the same in both.
    pub(crate) fn same(&self, other: &Self) -> bool {
        match (&self.0, &other.0) {
            (Some(this), Some(other)) => Arc::ptr_eq(this, other),
            _ => self.is_empty() && other.is_empty(),
        }
    }

    fn make_mut(&mut self) -> &mut Tables {
        Arc::make_mut(self.0.get_or_insert_with(Arc::default))
    }

    /// Empty the tables, keeping their storage when no clone shares it.
    pub(crate) fn clear(&mut self) {
        if let Some(tables) = self.0.as_mut() {
            match Arc::get_mut(tables) {
                Some(tables) => tables.clear(),
                None => self.0 = None,
            }
        }
    }

    /// The style word for `style`, adding it to the tables when it cannot be packed.
    #[inline]
    pub(crate) fn style_bits(&mut self, style: Style) -> u64 {
        if let Some(bits) = pack_style(style) {
            return bits;
        }
        let key = style_key(&style);
        self.get()
            .hinted_style(key)
            .unwrap_or_else(|| self.extended_style_bits(style, key))
    }

    /// [`Self::style_bits`] for a style that cannot be packed and is not the last one.
    #[cold]
    #[inline(never)]
    fn extended_style_bits(&mut self, style: Style, key: StyleKey) -> u64 {
        let id = self
            .get()
            .style_id(key)
            .unwrap_or_else(|| self.make_mut().intern_style(style, key));
        let bits = extended_style(id);
        self.get().last_style.set(bits);
        bits
    }

    /// The style word `style` has, if it can be told without adding to the tables.
    pub(crate) fn known_style_bits(&self, style: &Style) -> Option<u64> {
        self.get().known_style_bits(style)
    }

    /// A cell of `symbol` (already sanitized) with packed style `style`, adding the text to the
    /// tables when it is too long to store inline.
    #[inline]
    pub(crate) fn cell(&mut self, symbol: &str, width: u8, continuation: bool, style: u64) -> Cell {
        Cell::inline(symbol, width, continuation, style)
            .unwrap_or_else(|| self.table_cell(symbol, width, continuation, style))
    }

    /// [`Self::cell`] for text too long to store inline.
    #[cold]
    #[inline(never)]
    fn table_cell(&mut self, symbol: &str, width: u8, continuation: bool, style: u64) -> Cell {
        let known = self.get().symbol_id(symbol, symbol_hash(symbol));
        let id = known.unwrap_or_else(|| self.make_mut().intern_symbol(symbol));
        Cell::in_table(id, width, continuation, style)
    }

    /// `cell` of `from`, as a cell of these tables. For runs of cells: `last` remembers the last style word imported and
    /// what it became, as neighbouring cells mostly share a style. Start each run with `None`.
    #[inline]
    pub(crate) fn import_with(
        &mut self,
        cell: Cell,
        from: &Tables,
        last: &mut Option<(u64, u64)>,
    ) -> Cell {
        let style = match (cell.style_id(), *last) {
            (None, _) => cell.style,
            (Some(_), Some((source, into))) if source == cell.style => into,
            (Some(id), _) => {
                // The source's entry carries its key: no resolving or re-keying.
                let entry = usize::try_from(id).ok();
                let into = match entry.and_then(|id| from.style_keys.get(id)) {
                    Some(&key) => self
                        .get()
                        .hinted_style(key)
                        .unwrap_or_else(|| self.extended_style_bits(from.style(cell), key)),
                    None => self.style_bits(Style::default()),
                };
                *last = Some((cell.style, into));
                into
            }
        };
        if cell.text_id().is_none() {
            return cell.with_style_bits(style);
        }
        self.cell(
            from.text(&cell),
            cell.width(),
            cell.is_wide_continuation(),
            style,
        )
    }

    /// Whether the tables have grown enough since they were last compacted to compact them.
    #[inline]
    pub(crate) fn bloated(&self) -> bool {
        self.0
            .as_deref()
            .is_some_and(|tables| tables.len() > tables.compact_at)
    }

    /// Rebuild the tables from the entries `cells` name, rewriting the cells' indexes.
    #[cold]
    pub(crate) fn compact(&mut self, cells: &mut [Cell]) {
        let Some(old) = self.0.take() else {
            return;
        };
        let mut tables = Tables::new();
        let mut symbols = vec![u32::MAX; old.symbols.len()];
        let mut styles = vec![u32::MAX; old.styles.len()];
        for cell in cells.iter_mut().filter(|cell| cell.uses_tables()) {
            if let Some(id) = cell.style_id().and_then(|id| usize::try_from(id).ok())
                && let Some(slot) = styles.get_mut(id)
            {
                if *slot == u32::MAX {
                    let style = old.styles.get(id).copied().unwrap_or_default();
                    *slot = tables.intern_style(style, style_key(&style));
                }
                cell.style = extended_style(*slot);
            }
            if let Some(id) = cell.text_id().and_then(|id| usize::try_from(id).ok())
                && let Some(slot) = symbols.get_mut(id)
            {
                if *slot == u32::MAX {
                    *slot = tables.intern_symbol(old.symbols.get(id).map_or("", |symbol| symbol));
                }
                let id = slot.to_ne_bytes();
                cell.text[..4].copy_from_slice(&id);
            }
        }
        tables.compact_at = COMPACT_FLOOR.max(2 * tables.len());
        if !tables.is_empty() {
            self.0 = Some(Arc::new(tables));
        }
    }
}

/// Whether cell `a` of tables `a_tables` shows what cell `b` of `b_tables` does.
pub fn same_cell(a: Cell, a_tables: &Tables, b: Cell, b_tables: &Tables) -> bool {
    CellMatcher::new(a_tables, b_tables).same(a, b)
}

/// Compares runs of cells of one set of tables with cells of another, as [`same_cell`] does.
///
/// Neighbouring cells mostly share a style, so the last pair of style entries found
/// equal is remembered and not resolved again.
pub struct CellMatcher<'tables> {
    a_tables: &'tables Tables,
    b_tables: &'tables Tables,
    shared: bool,
    styles: Option<(u64, u64)>,
}

impl<'tables> CellMatcher<'tables> {
    /// A matcher of cells of `a_tables` (left) against cells of `b_tables` (right).
    pub fn new(a_tables: &'tables Tables, b_tables: &'tables Tables) -> Self {
        Self {
            a_tables,
            b_tables,
            shared: std::ptr::eq(a_tables, b_tables),
            styles: None,
        }
    }

    /// Whether cell `a` (of the left tables) shows what `b` (of the right) does.
    #[inline]
    pub fn same(&mut self, a: Cell, b: Cell) -> bool {
        if a == b && (!a.uses_tables() || self.shared) {
            return true;
        }
        if !a.uses_tables() && !b.uses_tables() {
            return false;
        }
        self.same_resolved(a, b)
    }

    /// [`Self::same`] for cells at least one of which names a table entry.
    fn same_resolved(&mut self, a: Cell, b: Cell) -> bool {
        // Width and flags, then text, then style.
        if a.text[META] & !LEN_MASK != b.text[META] & !LEN_MASK {
            return false;
        }
        let same_text = match (a.text_id(), b.text_id()) {
            (None, None) => a.text == b.text,
            (Some(_), Some(_)) => self.a_tables.text(&a) == self.b_tables.text(&b),
            _ => false,
        };
        same_text
            && match (a.style_id(), b.style_id()) {
                (None, None) => a.style == b.style,
                (Some(_), Some(_)) => self.same_styles(a.style, b.style),
                _ => false,
            }
    }

    fn same_styles(&mut self, a: u64, b: u64) -> bool {
        if self.styles == Some((a, b)) {
            return true;
        }
        let same = self.a_tables.style_of_bits(a) == self.b_tables.style_of_bits(b);
        if same {
            self.styles = Some((a, b));
        }
        same
    }
}

/// The grapheme a cell shows, borrowed from its buffer.
///
/// It reads like a `&str` (it dereferences to one) and like the symbols cells used to own, so
/// `cell.symbol.as_str()`, `&cell.symbol` and comparisons with strings keep working.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct CellSymbol<'buffer>(&'buffer str);

impl<'buffer> CellSymbol<'buffer> {
    /// The text.
    #[must_use]
    pub const fn as_str(self) -> &'buffer str {
        self.0
    }

    /// Whether the text is `text`.
    #[must_use]
    pub fn is(self, text: &str) -> bool {
        self.0 == text
    }
}

impl std::ops::Deref for CellSymbol<'_> {
    type Target = str;

    fn deref(&self) -> &str {
        self.0
    }
}

impl AsRef<str> for CellSymbol<'_> {
    fn as_ref(&self) -> &str {
        self.0
    }
}

impl std::borrow::Borrow<str> for CellSymbol<'_> {
    fn borrow(&self) -> &str {
        self.0
    }
}

impl fmt::Debug for CellSymbol<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self.0, formatter)
    }
}

impl fmt::Display for CellSymbol<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.0)
    }
}

impl PartialEq<str> for CellSymbol<'_> {
    fn eq(&self, other: &str) -> bool {
        self.0 == other
    }
}

impl PartialEq<&str> for CellSymbol<'_> {
    fn eq(&self, other: &&str) -> bool {
        self.0 == *other
    }
}

impl PartialEq<String> for CellSymbol<'_> {
    fn eq(&self, other: &String) -> bool {
        self.0 == other.as_str()
    }
}

impl PartialEq<crate::symbol::Symbol> for CellSymbol<'_> {
    fn eq(&self, other: &crate::symbol::Symbol) -> bool {
        self.0 == other.as_str()
    }
}

impl PartialEq<CellSymbol<'_>> for str {
    fn eq(&self, other: &CellSymbol<'_>) -> bool {
        self == other.0
    }
}

impl PartialEq<CellSymbol<'_>> for &str {
    fn eq(&self, other: &CellSymbol<'_>) -> bool {
        *self == other.0
    }
}

impl PartialEq<CellSymbol<'_>> for String {
    fn eq(&self, other: &CellSymbol<'_>) -> bool {
        self.as_str() == other.0
    }
}

impl From<CellSymbol<'_>> for String {
    fn from(symbol: CellSymbol<'_>) -> Self {
        symbol.0.to_owned()
    }
}

impl From<&CellSymbol<'_>> for String {
    fn from(symbol: &CellSymbol<'_>) -> Self {
        symbol.0.to_owned()
    }
}

impl<'buffer> From<CellSymbol<'buffer>> for &'buffer str {
    fn from(symbol: CellSymbol<'buffer>) -> Self {
        symbol.0
    }
}

impl From<CellSymbol<'_>> for crate::symbol::Symbol {
    fn from(symbol: CellSymbol<'_>) -> Self {
        Self::new(symbol.0)
    }
}

impl<'buffer> FromIterator<CellSymbol<'buffer>> for String {
    fn from_iter<I: IntoIterator<Item = CellSymbol<'buffer>>>(symbols: I) -> Self {
        let mut text = Self::new();
        text.extend(symbols);
        text
    }
}

impl<'buffer> Extend<CellSymbol<'buffer>> for String {
    fn extend<I: IntoIterator<Item = CellSymbol<'buffer>>>(&mut self, symbols: I) {
        for symbol in symbols {
            self.push_str(symbol.0);
        }
    }
}

#[cfg(feature = "serde")]
impl serde::Serialize for CellSymbol<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.0)
    }
}

/// A cell of a buffer, readable: its symbol and style resolved.
#[derive(Clone, Copy)]
pub struct CellRef<'buffer> {
    /// The grapheme the cell shows; empty for a wide grapheme's continuation.
    pub symbol: CellSymbol<'buffer>,
    /// The cell's style.
    pub style: Style,
    cell: Cell,
    tables: &'buffer Tables,
}

impl<'buffer> CellRef<'buffer> {
    pub(crate) fn new(cell: &'buffer Cell, tables: &'buffer Tables) -> Self {
        Self {
            symbol: CellSymbol(tables.text(cell)),
            style: tables.style(*cell),
            cell: *cell,
            tables,
        }
    }

    /// This logical cell's terminal width.
    #[must_use]
    pub const fn width(self) -> u8 {
        self.cell.width()
    }

    /// Whether this physical cell continues the wide leader to its left.
    #[must_use]
    pub const fn is_wide_continuation(self) -> bool {
        self.cell.is_wide_continuation()
    }

    /// Whether this cell leads a width-two grapheme.
    #[must_use]
    pub const fn is_wide_leader(self) -> bool {
        self.cell.is_wide_leader()
    }

    /// The compact cell, meaningful with the buffer it came from.
    #[must_use]
    pub const fn cell(self) -> Cell {
        self.cell
    }
}

impl PartialEq for CellRef<'_> {
    fn eq(&self, other: &Self) -> bool {
        same_cell(self.cell, self.tables, other.cell, other.tables)
    }
}

impl Eq for CellRef<'_> {}

impl fmt::Debug for CellRef<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Cell")
            .field("symbol", &self.symbol)
            .field("style", &self.style)
            .field("width", &self.width())
            .field("wide_continuation", &self.is_wide_continuation())
            .finish_non_exhaustive()
    }
}

/// A run of a buffer's cells in row-major order, readable like a slice of [`CellRef`]s.
#[derive(Clone, Copy)]
pub struct Cells<'buffer> {
    cells: &'buffer [Cell],
    tables: &'buffer Tables,
}

impl<'buffer> Cells<'buffer> {
    pub(crate) const fn new(cells: &'buffer [Cell], tables: &'buffer Tables) -> Self {
        Self { cells, tables }
    }

    /// The number of cells.
    #[must_use]
    pub const fn len(self) -> usize {
        self.cells.len()
    }

    /// Whether there are no cells.
    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.cells.is_empty()
    }

    /// Cell `index`, if there is one.
    #[must_use]
    pub fn get(self, index: usize) -> Option<CellRef<'buffer>> {
        self.cells
            .get(index)
            .map(|cell| CellRef::new(cell, self.tables))
    }

    /// Cell `index`.
    ///
    /// # Panics
    /// Panics if `index` is out of range, as indexing a slice does.
    #[must_use]
    pub fn at(self, index: usize) -> CellRef<'buffer> {
        CellRef::new(&self.cells[index], self.tables)
    }

    /// The first cell, if there is one.
    #[must_use]
    pub fn first(self) -> Option<CellRef<'buffer>> {
        self.get(0)
    }

    /// The last cell, if there is one.
    #[must_use]
    pub fn last(self) -> Option<CellRef<'buffer>> {
        self.cells
            .len()
            .checked_sub(1)
            .and_then(|index| self.get(index))
    }

    /// Cells `range`, if they are all present.
    #[must_use]
    pub fn slice(self, range: std::ops::Range<usize>) -> Option<Self> {
        self.cells
            .get(range)
            .map(|cells| Self::new(cells, self.tables))
    }

    /// The cells, front to back.
    #[must_use]
    pub fn iter(self) -> CellIter<'buffer> {
        CellIter {
            cells: self.cells.iter(),
            tables: self.tables,
        }
    }

    /// Consecutive runs of `size` cells (rows, for the buffer's width), dropping any remainder.
    ///
    /// # Panics
    /// Panics if `size` is zero.
    pub fn chunks_exact(self, size: usize) -> impl ExactSizeIterator<Item = Self> + 'buffer {
        let tables = self.tables;
        self.cells
            .chunks_exact(size)
            .map(move |cells| Self::new(cells, tables))
    }

    /// Cell `index`'s symbol alone, for a caller that needs no style.
    ///
    /// # Panics
    /// Panics if `index` is out of range, as indexing a slice does.
    #[must_use]
    pub fn symbol(self, index: usize) -> &'buffer str {
        self.tables.text(&self.cells[index])
    }

    /// Compares these cells' compact form ([`Self::raw`]) with `other`'s, resolving only what
    /// must be: the fast way to find where two frames differ.
    #[must_use]
    pub fn matcher<'tables>(self, other: Cells<'tables>) -> CellMatcher<'tables>
    where
        'buffer: 'tables,
    {
        CellMatcher::new(self.tables, other.tables)
    }

    /// The compact cells, meaningful with the buffer they came from.
    #[must_use]
    pub const fn raw(self) -> &'buffer [Cell] {
        self.cells
    }
}

impl PartialEq for Cells<'_> {
    fn eq(&self, other: &Self) -> bool {
        if self.cells.len() != other.cells.len() {
            return false;
        }
        if std::ptr::eq(self.tables, other.tables)
            || (self.tables.is_empty() && other.tables.is_empty())
        {
            return self.cells == other.cells;
        }
        let mut matcher = CellMatcher::new(self.tables, other.tables);
        self.cells
            .iter()
            .zip(other.cells)
            .all(|(a, b)| matcher.same(*a, *b))
    }
}

impl Eq for Cells<'_> {}

impl fmt::Debug for Cells<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_list().entries(self.iter()).finish()
    }
}

impl<'buffer> IntoIterator for Cells<'buffer> {
    type Item = CellRef<'buffer>;
    type IntoIter = CellIter<'buffer>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

/// An iterator over a buffer's cells.
#[derive(Clone)]
pub struct CellIter<'buffer> {
    cells: std::slice::Iter<'buffer, Cell>,
    tables: &'buffer Tables,
}

impl<'buffer> Iterator for CellIter<'buffer> {
    type Item = CellRef<'buffer>;

    fn next(&mut self) -> Option<Self::Item> {
        let tables = self.tables;
        self.cells.next().map(|cell| CellRef::new(cell, tables))
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.cells.size_hint()
    }

    fn nth(&mut self, n: usize) -> Option<Self::Item> {
        let tables = self.tables;
        self.cells.nth(n).map(|cell| CellRef::new(cell, tables))
    }
}

impl DoubleEndedIterator for CellIter<'_> {
    fn next_back(&mut self) -> Option<Self::Item> {
        let tables = self.tables;
        self.cells
            .next_back()
            .map(|cell| CellRef::new(cell, tables))
    }
}

impl ExactSizeIterator for CellIter<'_> {}

impl std::iter::FusedIterator for CellIter<'_> {}

#[cfg(test)]
mod tests {
    use super::{Cell, SharedTables, pack_style, same_cell, unpack_style};
    use crate::link::LinkKey;
    use crate::style::{Color, Modifier, Style};

    fn colors() -> Vec<Option<Color>> {
        let mut colors = vec![None, Some(Color::Default)];
        colors.extend(Color::ANSI_16.iter().copied().map(Some));
        colors.extend([0, 1, 16, 128, 255].map(|index| Some(Color::Indexed(index))));
        colors.extend(
            [(0, 0, 0), (255, 255, 255), (1, 2, 3), (255, 0, 128)]
                .map(|(red, green, blue)| Some(Color::Rgb(red, green, blue))),
        );
        colors
    }

    #[test]
    fn every_packable_style_round_trips_and_packs_uniquely() {
        let mut seen = std::collections::BTreeMap::new();
        for fg in colors() {
            for bg in colors() {
                for modifiers in [
                    Modifier::EMPTY,
                    Modifier::BOLD | Modifier::ITALIC,
                    Modifier::ALL,
                    Modifier::UNDERLINE | Modifier::UNDERLINE_CURLY,
                ] {
                    let style = Style {
                        fg,
                        bg,
                        modifiers,
                        underline_color: None,
                        link: None,
                    };
                    let bits = pack_style(style).expect("packable");
                    assert_eq!(bits >> 62, 0);
                    assert_eq!(unpack_style(bits), style);
                    assert_eq!(seen.insert(bits, style), None, "{style:?}");
                }
            }
        }
        assert_eq!(pack_style(Style::new()), Some(0));
    }

    #[test]
    fn styles_with_underline_colours_or_links_are_table_entries() {
        for style in [
            Style::new().underline_color(Color::Red),
            Style::new().link(LinkKey::of("https://example.com", None)),
        ] {
            assert_eq!(pack_style(style), None);
            let mut tables = SharedTables::default();
            let bits = tables.style_bits(style);
            assert_eq!(tables.get().style_of_bits(bits), style);
            assert_eq!(tables.style_bits(style), bits, "interned once");
        }
    }

    #[test]
    fn the_last_rich_style_is_remembered_only_while_its_index_holds() {
        let red = Style::new().underline_color(Color::Red);
        let blue = Style::new().underline_color(Color::Blue);
        let mut tables = SharedTables::default();
        let red_bits = tables.style_bits(red);
        let blue_bits = tables.style_bits(blue);
        assert_ne!(red_bits, blue_bits);
        // Alternating between remembered and looked-up styles gives the same words.
        for _ in 0..3 {
            assert_eq!(tables.style_bits(red), red_bits);
            assert_eq!(tables.style_bits(red), red_bits);
            assert_eq!(tables.style_bits(blue), blue_bits);
        }
        // A clone shares the words until it adds; adding to it keeps both consistent.
        let mut clone = tables.clone();
        let green = Style::new().underline_color(Color::Green);
        let green_bits = clone.style_bits(green);
        assert_eq!(clone.style_bits(blue), blue_bits);
        assert_eq!(clone.get().style_of_bits(green_bits), green);
        assert_eq!(tables.get().style_of_bits(blue_bits), blue);
        assert_eq!(tables.known_style_bits(&green), None);

        // Clearing renumbers: blue, remembered last, is now the first entry.
        tables.clear();
        let after_clear = tables.style_bits(blue);
        assert_eq!(tables.get().style_of_bits(after_clear), blue);
        assert_eq!(
            after_clear, red_bits,
            "blue takes the first index, not its old one"
        );
        assert_eq!(tables.style_bits(red), blue_bits);
        assert_eq!(tables.get().style_of_bits(blue_bits), red);

        // Compacting renumbers: only the style a cell names survives, at index 0.
        let mut tables = SharedTables::default();
        for index in 0..300 {
            tables.style_bits(
                Style::new().link(LinkKey::of(&format!("https://example.com/{index}"), None)),
            );
        }
        let red_bits = tables.style_bits(red);
        let mut cells = [tables.cell(" ", 1, false, red_bits)];
        assert!(tables.bloated());
        tables.compact(&mut cells);
        assert_eq!(tables.get().style(cells[0]), red);
        assert_eq!(tables.style_bits(red), cells[0].style_bits());
        assert_ne!(cells[0].style_bits(), red_bits, "compaction moved red");
        let blue_bits = tables.style_bits(blue);
        assert_eq!(tables.get().style_of_bits(blue_bits), blue);
    }

    #[test]
    fn text_is_inline_exactly_when_it_fits() {
        let mut tables = SharedTables::default();
        for (text, inline) in [
            ("", true),
            (" ", true),
            ("\u{754c}", true),
            ("e\u{301}", true),
            ("1234567", true),
            ("12345678", false),
            ("\u{1f44d}\u{1f3fd}", false),
            (
                "\u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467}\u{200d}\u{1f466}",
                false,
            ),
        ] {
            let cell = tables.cell(text, 2, false, 0);
            assert_eq!(cell.text_id().is_none(), inline, "{text:?}");
            assert_eq!(tables.get().text(&cell), text);
            assert_eq!(cell.width(), 2);
            assert!(cell.is_wide_leader());
            assert_eq!(tables.cell(text, 2, false, 0), cell, "interned once");
        }
    }

    #[test]
    fn cells_of_different_tables_compare_by_content() {
        let long = "\u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467}";
        let linked = Style::new().link(LinkKey::of("https://example.com", None));
        let mut first = SharedTables::default();
        let mut second = SharedTables::default();
        // Different interning orders give different indexes for the same values.
        second.cell("another long grapheme", 1, false, 0);
        second.style_bits(Style::new().underline_color(Color::Blue));
        let first_linked = first.style_bits(linked);
        let second_linked = second.style_bits(linked);
        let a = first.cell(long, 2, false, first_linked);
        let b = second.cell(long, 2, false, second_linked);
        assert_ne!(a, b);
        assert!(same_cell(a, first.get(), b, second.get()));
        let c = second.cell(long, 2, true, second_linked);
        assert!(!same_cell(a, first.get(), c, second.get()));
        let d = second.cell(long, 2, false, 0);
        assert!(!same_cell(a, first.get(), d, second.get()));
        assert!(same_cell(
            Cell::BLANK,
            first.get(),
            Cell::BLANK,
            second.get()
        ));
    }

    #[test]
    fn importing_keeps_width_and_continuation() {
        let long = "a grapheme far too long to be inline";
        let mut from = SharedTables::default();
        let mut into = SharedTables::default();
        into.cell("something else entirely long", 1, false, 0);
        let style = from.style_bits(Style::new().underline_color(Color::Green));
        for (width, continuation) in [(1, false), (2, false), (0, true)] {
            let cell = from.cell(long, width, continuation, style);
            let imported = into.import_with(cell, from.get(), &mut None);
            assert!(same_cell(cell, from.get(), imported, into.get()));
            assert_eq!(imported.width(), width);
            assert_eq!(imported.is_wide_continuation(), continuation);
        }
    }

    #[test]
    fn compaction_keeps_what_cells_name_and_drops_the_rest() {
        let mut tables = SharedTables::default();
        let mut cells: Vec<Cell> = (0..300)
            .map(|index| tables.cell(&format!("long grapheme {index:04}"), 1, false, 0))
            .collect();
        let styled = Style::new().underline_color(Color::Red);
        let bits = tables.style_bits(styled);
        cells.push(tables.cell("kept long grapheme", 1, false, bits));
        let texts: Vec<String> = cells
            .iter()
            .map(|cell| tables.get().text(cell).to_owned())
            .collect();
        // Overwrite all but every tenth cell: their entries become garbage.
        for (index, cell) in cells.iter_mut().enumerate() {
            if index % 10 != 0 && index != 300 {
                *cell = Cell::BLANK;
            }
        }
        assert!(tables.bloated());
        tables.compact(&mut cells);
        assert!(!tables.bloated());
        assert_eq!(tables.get().len(), 30 + 1 + 1);
        for (index, cell) in cells.iter().enumerate() {
            let expected = if index % 10 == 0 || index == 300 {
                texts[index].as_str()
            } else {
                " "
            };
            assert_eq!(tables.get().text(cell), expected);
        }
        assert_eq!(tables.get().style(cells[300]), styled);
    }
}
