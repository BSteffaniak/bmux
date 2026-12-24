//! Regular expressions: `switchy_regex`'s ECMAScript engine with this crate's Unicode data.
//!
//! Patterns without back references or lookaround run in linear time, on `switchy_regex`'s
//! automata (lazy DFA, one-pass DFA, bounded backtracker, Pike VM) once a pattern is used enough
//! to be worth building them; the rest run on its backtracking matcher, under a step limit.
//! Property escapes, case folding and group name characters come from [`crate::unicode`] (see
//! [`data`]), so `RegExp` sees the same Unicode version as the rest of the engine.

mod data;

use std::cell::OnceCell;
use std::rc::Rc;

use crate::string::ConstStr;

pub use data::JsUnicode;
pub use switchy_regex::ecma::{Captures, Flags, MatchError, Regex};

/// Parsed flag bits.
#[derive(Debug, Clone, Copy, Default)]
#[allow(clippy::struct_excessive_bools)] // One field per flag letter.
pub struct FlagSet {
    /// `d`
    pub has_indices: bool,
    /// `g`
    pub global: bool,
    /// `i`
    pub ignore_case: bool,
    /// `m`
    pub multiline: bool,
    /// `s`
    pub dot_all: bool,
    /// `u`
    pub unicode: bool,
    /// `v`
    pub unicode_sets: bool,
    /// `y`
    pub sticky: bool,
}

/// Parses a flags string.
///
/// # Errors
///
/// * An unknown or repeated flag, or both `u` and `v`.
pub fn parse_flags(flags: &str) -> Result<FlagSet, String> {
    let mut f = FlagSet::default();
    for c in flags.chars() {
        let slot = match c {
            'd' => &mut f.has_indices,
            'g' => &mut f.global,
            'i' => &mut f.ignore_case,
            'm' => &mut f.multiline,
            's' => &mut f.dot_all,
            'u' => &mut f.unicode,
            'v' => &mut f.unicode_sets,
            'y' => &mut f.sticky,
            _ => return Err(format!("invalid flag `{c}`")),
        };
        if *slot {
            return Err(format!("duplicate flag `{c}`"));
        }
        *slot = true;
    }
    if f.unicode && f.unicode_sets {
        return Err("flags `u` and `v` are exclusive".into());
    }
    Ok(f)
}

impl FlagSet {
    /// The flags that change what the pattern means.
    #[must_use]
    pub const fn pattern_flags(&self) -> Flags {
        Flags {
            ignore_case: self.ignore_case,
            multiline: self.multiline,
            dot_all: self.dot_all,
            unicode: self.unicode,
            unicode_sets: self.unicode_sets,
        }
    }

    /// `u` or `v`: the pattern matches code points.
    #[must_use]
    pub const fn unicode_mode(&self) -> bool {
        self.unicode || self.unicode_sets
    }
}

/// A `RegExp`'s pattern and flags, compiled when it is first searched with.
#[derive(Debug)]
pub struct Pattern {
    source: ConstStr,
    flags: FlagSet,
    /// The source's length in code units, or that of plain text that compiles to as much.
    weight: usize,
    regex: OnceCell<Rc<Regex>>,
}

impl Pattern {
    /// The pattern `source` with `flags`, not compiled (nor checked) yet.
    #[must_use]
    pub fn new(source: ConstStr, flags: FlagSet) -> Self {
        // Property escapes compile to much more than other text (see `pattern_bytes`).
        let weight = if flags.unicode_mode() {
            pattern_bytes(crate::heap::StrUnits::Utf16(source.units())) / 64
        } else {
            source.units().len()
        };
        Self {
            source,
            flags,
            weight,
            regex: OnceCell::new(),
        }
    }

    /// The source's code units.
    #[must_use]
    pub fn units(&self) -> &[u16] {
        self.source.units()
    }

    /// The flags.
    #[must_use]
    pub const fn flags(&self) -> FlagSet {
        self.flags
    }

    /// The compiled pattern, once [`Pattern::set_compiled`] set it.
    #[must_use]
    pub fn compiled(&self) -> Option<&Rc<Regex>> {
        self.regex.get()
    }

    /// Keeps the compiled pattern (the first one set stays).
    pub fn set_compiled(&self, regex: Rc<Regex>) {
        let _ = self.regex.set(regex);
    }

    /// One holder's share of the memory of the pattern, compiled or not.
    #[must_use]
    pub fn shared_bytes(self: &Rc<Self>) -> usize {
        let compiled = self
            .regex
            .get()
            .map_or(0, |regex| shared_bytes(regex, self.weight));
        (size_of::<Self>() + 2 * self.units().len() + compiled) / Rc::strong_count(self).max(1)
    }

    /// Compiles the pattern.
    ///
    /// # Errors
    ///
    /// * The pattern does not match the grammar for the flags.
    pub fn compile(&self) -> Result<Regex, String> {
        compile(self.units(), &self.flags)
    }
}

/// The deepest a pattern's groups and `v`-mode classes may nest: the matcher's parser and
/// compiler recurse once per level.
const MAX_NESTING: usize = 1000;

/// Fails for a pattern nested deeper than [`MAX_NESTING`].
fn check_nesting(pattern: impl Iterator<Item = u16>, f: FlagSet) -> Result<(), String> {
    let (mut groups, mut classes) = (0_usize, 0_usize);
    let mut escaped = false;
    for unit in pattern {
        if std::mem::take(&mut escaped) {
            continue;
        }
        match u8::try_from(unit) {
            Ok(b'\\') => escaped = true,
            Ok(b'[') if classes == 0 || f.unicode_sets => classes += 1,
            Ok(b']') => classes = classes.saturating_sub(1),
            Ok(b'(') if classes == 0 => groups += 1,
            Ok(b')') if classes == 0 => groups = groups.saturating_sub(1),
            _ => {}
        }
        if groups + classes > MAX_NESTING {
            return Err("nested too deep".into());
        }
    }
    Ok(())
}

/// The bytes `pattern` may compile to (estimated high): some 50 per code unit, and the ranges
/// of each Unicode property escape (`\p{..}`), up to 700 and as many again for `i`.
#[must_use]
pub fn pattern_bytes(pattern: crate::heap::StrUnits<'_>) -> usize {
    let (mut properties, mut escaped) = (0, false);
    for unit in pattern.iter() {
        properties += usize::from(escaped && matches!(unit, 0x50 | 0x70));
        escaped = !escaped && unit == 0x5C;
    }
    50 * pattern.len() + (12 << 10) * properties
}

/// Compiles `pattern` (UTF-16 code units) with `flags`.
///
/// # Errors
///
/// * The pattern does not match the grammar for the flags, or nests too deep.
pub fn compile(pattern: &[u16], flags: &FlagSet) -> Result<Regex, String> {
    if pattern.len() > MAX_NESTING {
        check_nesting(pattern.iter().copied(), *flags)?;
    }
    Regex::new(pattern, flags.pattern_flags(), &JsUnicode)
}

/// Validates a pattern and flags (early errors for regular expression literals).
///
/// # Errors
///
/// * The flags are invalid, or the pattern does not match the grammar or nests too deep.
pub fn validate(pattern: &str, flags: &str) -> Result<(), String> {
    let f = parse_flags(flags)?;
    // Most literals are short: their units go in a stack buffer.
    let mut buf = [0_u16; 256];
    if pattern.len() <= buf.len() {
        let mut n = 0;
        for u in pattern.encode_utf16() {
            buf[n] = u;
            n += 1;
        }
        return Regex::validate(&buf[..n], f.pattern_flags(), &JsUnicode);
    }
    let units: Vec<u16> = pattern.encode_utf16().collect();
    check_nesting(units.iter().copied(), f)?;
    Regex::validate(&units, f.pattern_flags(), &JsUnicode)
}

/// A compiled regular expression object's internal slots.
#[derive(Debug, Clone)]
pub struct RegExpObject {
    /// The source pattern (`[[OriginalSource]]`).
    pub source: crate::string::JsStr,
    /// The flags string (`[[OriginalFlags]]`).
    pub flags: crate::string::JsStr,
    /// The pattern, shared by the objects a literal makes.
    pub pattern: Rc<Pattern>,
    /// Parsed flags.
    pub flag_set: FlagSet,
}

impl RegExpObject {
    /// This object's share of the `malloc` memory of it and its matcher, which objects made
    /// from one pattern share.
    pub(crate) fn heap_bytes(&self) -> usize {
        size_of::<Self>() + self.pattern.shared_bytes()
    }
}

/// One holder's share of the memory of `pattern`, compiled from `units` code units: its syntax
/// tree, about this much for each, and the matchers built so far.
pub fn shared_bytes(pattern: &Rc<Regex>, units: usize) -> usize {
    (256 + 64 * units + pattern.memory_usage()) / Rc::strong_count(pattern).max(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn find(p: &str, flags: &str, input: &str) -> Option<(usize, usize)> {
        let f = parse_flags(flags).unwrap();
        let re = compile(&p.encode_utf16().collect::<Vec<_>>(), &f).unwrap();
        let s: Vec<u16> = input.encode_utf16().collect();
        re.exec_utf16(&s, 0, false).unwrap().map(|c| c[0].unwrap())
    }

    #[test]
    fn basics() {
        assert_eq!(find("a+b", "", "xaaab"), Some((1, 5)));
        assert_eq!(find("(a|ab)(c|bcd)(d*)", "", "abcd"), Some((0, 4)));
        assert_eq!(find("^abc$", "m", "x\nabc\ny"), Some((2, 5)));
        assert_eq!(find("(?<=\\$)\\d+", "", "cost $42"), Some((6, 8)));
        assert_eq!(find("(?<!\\$)\\b\\d+", "", "$4 5"), Some((3, 4)));
        assert_eq!(find("(a)\\1", "", "aa"), Some((0, 2)));
        assert_eq!(find("(?<x>b)\\k<x>", "", "abb"), Some((1, 3)));
        assert_eq!(find("\\p{Lu}+", "u", "abCDe"), Some((2, 4)));
        assert_eq!(find("\\p{Script=Greek}", "u", "aβ"), Some((1, 2)));
        assert_eq!(find("[\\p{L}--[a-z]]", "v", "abC"), Some((2, 3)));
        assert_eq!(find("\\p{RGI_Emoji}", "v", "a\u{1F600}"), Some((1, 3)));
        assert_eq!(find("K", "iu", "\u{212A}"), Some((0, 1)));
        assert_eq!(find("\u{e9}", "i", "\u{c9}"), Some((0, 1)));
        assert_eq!(find("a{2,3}?", "", "aaaa"), Some((0, 2)));
        assert_eq!(find("(a*)*b", "", "aaab"), Some((0, 4)));
        assert_eq!(find(".", "u", "\u{1F600}"), Some((0, 2)));
    }

    #[test]
    fn syntax_errors() {
        assert!(validate("(", "").is_err());
        assert!(validate("a**", "").is_err());
        assert!(validate("\\p{Foo}", "u").is_err());
        assert!(validate("(?<a>.)(?<a>.)", "").is_err());
        assert!(validate("(?<a>.)|(?<a>.)", "").is_ok());
        assert!(validate("\\k<x>", "u").is_err());
        assert!(validate("{", "u").is_err());
        assert!(validate("{", "").is_ok());
        assert!(validate("\\1(a)", "u").is_ok());
        assert!(validate("a", "gg").is_err());
    }
}
