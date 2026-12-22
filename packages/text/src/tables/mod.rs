//! Generated Unicode tables and their lookup structure.

#[rustfmt::skip]
mod ucd;

pub use ucd::{
    BIDI_BRACKETS, BIDI_CLASS, BIDI_MIRRORING, EAST_ASIAN_WIDTH, EMOJI, FLAGS, FULL_WIDTH,
    GENERAL_CATEGORY, LINE_BREAK, SCRIPT, SCRIPT_EXTENSIONS, SCRIPT_SET_ENDS, SCRIPT_SET_ITEMS,
    SIMPLE_CASE, SPECIAL_CASE, SPECIAL_TEXT, UNICODE_VERSION, VERTICAL_ORIENTATION, WORD_BREAK,
};
pub use ucd::{
    BidiClass, EastAsianWidth, GeneralCategory, LineBreak, Script, VerticalOrientation, WordBreak,
};

/// A three-level lookup table: `top[cp >> 12]` selects a block of 64 `mid` entries, which select
/// 64-value leaf blocks. Identical blocks are shared at both levels.
pub struct Trie {
    pub top: &'static [u16],
    pub mid: &'static [u16],
    pub leaf: &'static [u8],
}

impl Trie {
    #[inline]
    pub fn get(&self, ch: char) -> u8 {
        let cp = ch as usize;
        let mid = usize::from(self.top[cp >> 12]) << 6 | (cp >> 6) & 63;
        let leaf = usize::from(self.mid[mid]) << 6 | cp & 63;
        self.leaf[leaf]
    }
}
