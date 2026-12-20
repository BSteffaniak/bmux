//! Regular expressions: an owned backtracking engine.
//!
//! Supports the flags `dgimsuyv`, named groups, lookahead and lookbehind, back references,
//! Unicode property escapes (general categories, scripts, script extensions and binary
//! properties) and `v`-mode set operations, with Annex B syntax in non-Unicode mode.

pub mod exec;
pub mod parse;

use std::rc::Rc;

pub use exec::{Captures, MatchError, MatchFlags, match_at};
pub use parse::{Flags, Pattern, parse_pattern};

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
    /// Parser flags.
    #[must_use]
    pub const fn parse_flags(&self) -> Flags {
        Flags {
            unicode: self.unicode,
            sets: self.unicode_sets,
            ignore_case: self.ignore_case,
            multiline: self.multiline,
            dot_all: self.dot_all,
        }
    }

    /// Matcher flags.
    #[must_use]
    pub const fn match_flags(&self) -> MatchFlags {
        MatchFlags {
            unicode: self.unicode || self.unicode_sets,
            ignore_case: self.ignore_case,
            multiline: self.multiline,
            dot_all: self.dot_all,
        }
    }
}

/// Validates a pattern and flags (early errors for regular expression literals).
///
/// # Errors
///
/// * The flags are invalid or the pattern does not match the grammar.
pub fn validate(pattern: &str, flags: &str) -> Result<(), String> {
    let f = parse_flags(flags)?;
    let units: Vec<u16> = pattern.encode_utf16().collect();
    parse_pattern(&units, f.parse_flags()).map(|_| ())
}

/// A compiled regular expression object's internal slots.
#[derive(Debug, Clone)]
pub struct RegExpObject {
    /// The source pattern (`[[OriginalSource]]`).
    pub source: crate::string::JsStr,
    /// The flags string (`[[OriginalFlags]]`).
    pub flags: crate::string::JsStr,
    /// The compiled matcher.
    pub pattern: Rc<Pattern>,
    /// Parsed flags.
    pub flag_set: FlagSet,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn find(p: &str, flags: &str, input: &str) -> Option<(usize, usize)> {
        let f = parse_flags(flags).unwrap();
        let pat = parse_pattern(&p.encode_utf16().collect::<Vec<_>>(), f.parse_flags()).unwrap();
        let s: Vec<u16> = input.encode_utf16().collect();
        (0..=s.len()).find_map(|i| {
            match_at(&pat, &s, i, f.match_flags())
                .unwrap()
                .map(|c| c[0].unwrap())
        })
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
        assert_eq!(find("K", "iu", "\u{212A}"), Some((0, 1)));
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
        assert!(validate("\\k<x>", "u").is_err());
        assert!(validate("{", "u").is_err());
        assert!(validate("{", "").is_ok());
        assert!(validate("\\1(a)", "u").is_ok());
        assert!(validate("a", "gg").is_err());
    }
}
