//! Unicode character properties used by the lexer, `String` methods and regular expressions.
//!
//! The tables in [`tables`] are generated from the Unicode Character Database by
//! `tools/generate_unicode.rs`.

// Generated data: literal formatting and table shapes follow the generator.
#[allow(clippy::unreadable_literal, clippy::type_complexity)]
pub mod tables;

pub use tables::UNICODE_VERSION;

use core::cmp::Ordering;

const fn range_cmp(lo: u32, hi: u32, c: u32) -> Ordering {
    if hi < c {
        Ordering::Less
    } else if lo > c {
        Ordering::Greater
    } else {
        Ordering::Equal
    }
}

fn in_ranges(ranges: &[(u32, u32)], c: u32) -> bool {
    ranges
        .binary_search_by(|&(lo, hi)| range_cmp(lo, hi, c))
        .is_ok()
}

fn lookup3(ranges: &[(u32, u32, u8)], c: u32) -> Option<u8> {
    ranges
        .binary_search_by(|&(lo, hi, _)| range_cmp(lo, hi, c))
        .ok()
        .map(|i| ranges[i].2)
}

/// Whether `c` has the `ID_Start` property.
#[must_use]
pub fn is_id_start(c: u32) -> bool {
    if c < 0x80 {
        return u8::try_from(c).is_ok_and(|b| b.is_ascii_alphabetic());
    }
    in_ranges(tables::ID_START, c)
}

/// Whether `c` has the `ID_Continue` property.
#[must_use]
pub fn is_id_continue(c: u32) -> bool {
    if c < 0x80 {
        return u8::try_from(c).is_ok_and(|b| b.is_ascii_alphanumeric() || b == b'_');
    }
    in_ranges(tables::ID_CONTINUE, c)
}

/// ECMAScript `WhiteSpace` (TAB, VT, FF, ZWNBSP, and `Zs`), excluding line terminators.
#[must_use]
pub fn is_js_whitespace(c: u32) -> bool {
    matches!(c, 0x09 | 0x0B | 0x0C | 0x20 | 0xA0 | 0xFEFF)
        || (c > 0x7F && in_ranges(tables::SPACE_SEPARATOR, c))
}

/// ECMAScript `LineTerminator`.
#[must_use]
pub const fn is_line_terminator(c: u32) -> bool {
    matches!(c, 0x0A | 0x0D | 0x2028 | 0x2029)
}

/// The two-letter general category of `c` (`Cn` when unassigned).
#[must_use]
pub fn general_category(c: u32) -> &'static str {
    lookup3(tables::GC_RANGES, c).map_or("Cn", |i| tables::GC_SHORT[usize::from(i)])
}

/// Name `i` of a names table: `text` split at `ends`.
fn table_name(text: &'static [u8], ends: &[u16], i: usize) -> &'static str {
    let start = if i == 0 { 0 } else { usize::from(ends[i - 1]) };
    ends.get(i)
        .and_then(|&end| std::str::from_utf8(&text[start..usize::from(end)]).ok())
        .unwrap_or("")
}

/// The long name of script index `sc` (empty past the last).
#[must_use]
pub fn script_name(sc: u8) -> &'static str {
    table_name(&tables::SCRIPT_TEXT, &tables::SCRIPT_ENDS, usize::from(sc))
}

/// The script lists of `SCX_RANGES` entry `i`.
#[must_use]
pub fn scx_list(i: usize) -> &'static [u8] {
    let start = if i == 0 {
        0
    } else {
        usize::from(tables::SCX_RANGES[i - 1].2)
    };
    &tables::SCX_LISTS[start..usize::from(tables::SCX_RANGES[i].2)]
}

fn unknown_script() -> u8 {
    (0..tables::SCRIPT_ENDS.len())
        .position(|i| table_name(&tables::SCRIPT_TEXT, &tables::SCRIPT_ENDS, i) == "Unknown")
        .and_then(|i| u8::try_from(i).ok())
        .unwrap_or(0)
}

/// The Script value index of `c` (see [`script_name`]).
#[must_use]
pub fn script(c: u32) -> u8 {
    lookup3(tables::SCRIPT_RANGES, c).unwrap_or_else(unknown_script)
}

/// Whether `c`'s `Script_Extensions` contains script index `sc`.
#[must_use]
pub fn has_script_extension(c: u32, sc: u8) -> bool {
    tables::SCX_RANGES
        .binary_search_by(|&(lo, hi, _)| range_cmp(lo, hi, c))
        .map_or_else(|_| script(c) == sc, |i| scx_list(i).contains(&sc))
}

/// Resolves a script name or alias to its index.
#[must_use]
pub fn script_by_name(name: &str) -> Option<u8> {
    (0..tables::SCRIPT_ALIAS_ENDS.len())
        .find(|&i| table_name(&tables::SCRIPT_ALIAS_TEXT, &tables::SCRIPT_ALIAS_ENDS, i) == name)
        .map(|i| tables::SCRIPT_ALIAS_SCRIPTS[i])
}

/// Resolves a general category name or alias to the leaf two-letter categories it covers.
#[must_use]
pub fn general_category_by_name(name: &str) -> Option<Vec<&'static str>> {
    let alias = tables::GC_ALIASES.iter().find(|a| a.contains(&name))?;
    let short = alias[0];
    if short.len() == 2 && short != "LC" {
        return tables::GC_SHORT
            .iter()
            .copied()
            .find(|s| *s == short)
            .map(|s| vec![s]);
    }
    if short == "LC" {
        return Some(vec!["Ll", "Lt", "Lu"]);
    }
    let first = short.chars().next()?;
    Some(
        tables::GC_SHORT
            .iter()
            .copied()
            .filter(|s| s.starts_with(first) && *s != "LC")
            .collect(),
    )
}

/// The ranges of a binary property by canonical name or alias.
#[must_use]
pub fn binary_property(name: &str) -> Option<&'static [(u32, u32)]> {
    // `space` is a UCD alias of White_Space alongside `WSpace`.
    let name = if name == "space" { "White_Space" } else { name };
    tables::BINARY_PROPERTIES
        .iter()
        .find(|(n, a, _)| *n == name || *a == name)
        .map(|(_, _, r)| *r)
}

/// A property of strings' members: single code point ranges and longer sequences.
pub type StringProperty = (Vec<(u32, u32)>, Vec<&'static [u32]>);

/// A property of strings (`v`-mode RegExp): its single code points and longer sequences.
/// `RGI_Emoji` is the union of the others.
#[must_use]
pub fn string_property(name: &str) -> Option<StringProperty> {
    let parts: Vec<_> = match name {
        "RGI_Emoji" => tables::STRING_PROPERTIES.iter().collect(),
        "Basic_Emoji"
        | "Emoji_Keycap_Sequence"
        | "RGI_Emoji_Flag_Sequence"
        | "RGI_Emoji_Modifier_Sequence"
        | "RGI_Emoji_Tag_Sequence"
        | "RGI_Emoji_ZWJ_Sequence" => tables::STRING_PROPERTIES
            .iter()
            .filter(|(n, _, _)| *n == name)
            .collect(),
        _ => return None,
    };
    let mut singles = Vec::new();
    let mut seqs = Vec::new();
    for &(_, s, q) in parts {
        let mut q = q;
        singles.extend_from_slice(s);
        // Each sequence: its length, then its code points.
        while let Some((&n, rest)) = q.split_first() {
            let (seq, more) = rest.split_at(n as usize);
            seqs.push(seq);
            q = more;
        }
    }
    Some((singles, seqs))
}

/// Whether `c` is in `ranges` (sorted, disjoint).
#[must_use]
pub fn ranges_contain(ranges: &[(u32, u32)], c: u32) -> bool {
    in_ranges(ranges, c)
}

fn map_lookup(map: &[(u32, u32)], c: u32) -> Option<u32> {
    map.binary_search_by_key(&c, |p| p.0).ok().map(|i| map[i].1)
}

/// The simple (one-to-one) uppercase mapping.
#[must_use]
pub fn simple_upper(c: u32) -> u32 {
    if let Ok(b) = u8::try_from(c)
        && b < 0x80
    {
        return u32::from(b.to_ascii_uppercase());
    }
    map_lookup(tables::SIMPLE_UPPER, c).unwrap_or(c)
}

/// The simple (one-to-one) lowercase mapping.
#[must_use]
pub fn simple_lower(c: u32) -> u32 {
    if let Ok(b) = u8::try_from(c)
        && b < 0x80
    {
        return u32::from(b.to_ascii_lowercase());
    }
    map_lookup(tables::SIMPLE_LOWER, c).unwrap_or(c)
}

/// Simple case folding (statuses C and S).
#[must_use]
pub fn simple_fold(c: u32) -> u32 {
    if let Ok(b) = u8::try_from(c)
        && b < 0x80
    {
        return u32::from(b.to_ascii_lowercase());
    }
    map_lookup(tables::SIMPLE_FOLD, c).unwrap_or(c)
}

/// Full uppercase mapping, appended to `out`.
pub fn full_upper(c: u32, out: &mut Vec<u32>) {
    if let Ok(i) = tables::SPECIAL_UPPER.binary_search_by_key(&c, |p| p.0) {
        out.extend_from_slice(tables::SPECIAL_UPPER[i].1);
    } else {
        out.push(simple_upper(c));
    }
}

/// Full lowercase mapping (unconditional entries), appended to `out`.
pub fn full_lower(c: u32, out: &mut Vec<u32>) {
    if let Ok(i) = tables::SPECIAL_LOWER.binary_search_by_key(&c, |p| p.0) {
        out.extend_from_slice(tables::SPECIAL_LOWER[i].1);
    } else {
        out.push(simple_lower(c));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identifiers() {
        assert!(is_id_start(u32::from('a')));
        assert!(is_id_start(0x00E9));
        assert!(is_id_start(0x4E00));
        assert!(!is_id_start(u32::from('1')));
        assert!(is_id_continue(u32::from('1')));
        assert!(is_id_continue(0x0301));
        assert!(!is_id_start(0x0301));
    }

    #[test]
    fn whitespace_and_categories() {
        assert!(is_js_whitespace(0x3000));
        assert!(is_js_whitespace(0xFEFF));
        assert!(!is_js_whitespace(0x180E));
        assert_eq!(general_category(u32::from('A')), "Lu");
        assert_eq!(general_category(0x0378), "Cn");
        assert_eq!(general_category_by_name("Letter").map(|v| v.len()), Some(5));
        assert_eq!(general_category_by_name("LC").map(|v| v.len()), Some(3));
        assert!(script_by_name("Greek").is_some());
        assert_eq!(script_by_name("Grek"), script_by_name("Greek"));
        assert!(binary_property("Alpha").is_some());
        assert!(has_script_extension(
            0x0951,
            script_by_name("Deva").unwrap()
        ));
    }

    #[test]
    fn case_mapping() {
        assert_eq!(simple_upper(0x00E9), 0x00C9);
        let mut v = Vec::new();
        full_upper(0x00DF, &mut v);
        assert_eq!(v, vec![0x53, 0x53]);
        assert_eq!(simple_fold(0x212A), u32::from('k'));
    }
}
