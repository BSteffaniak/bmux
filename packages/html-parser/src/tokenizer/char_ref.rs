//! Named character reference matching (HTML §13.2.5.78).

use super::entities::{NAMED_ENTITIES, NAMES};

/// The number of entries in the named character reference table.
pub const NAMED_ENTITY_COUNT: usize = NAMED_ENTITIES.len();

/// The longest name that matched, and its replacement characters.
pub struct Found {
    /// Bytes matched (the name, including any `;`).
    pub len: usize,
    pub first: char,
    pub second: Option<char>,
}

pub enum Match {
    /// More input is needed to know the longest match.
    NeedMore,
    Found(Found),
    None,
}

/// Entry `i`'s name.
fn name(i: usize) -> &'static [u8] {
    let start = if i == 0 {
        0
    } else {
        usize::from(NAMED_ENTITIES[i - 1].1)
    };
    &NAMES[start..usize::from(NAMED_ENTITIES[i].1)]
}

/// The first index in `lo..hi` where `pred` turns false (`pred` holds on a prefix).
fn partition(mut lo: usize, mut hi: usize, pred: impl Fn(usize) -> bool) -> usize {
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if pred(mid) {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    lo
}

/// Find the longest entity name that prefixes `input`. Names are ASCII, so matching is
/// bytewise over the sorted table: the candidates sharing the first `i` bytes are a
/// contiguous range, narrowed one byte at a time.
pub fn match_named(input: &[u8], eof: bool) -> Match {
    let mut lo = 0;
    let mut hi = NAMED_ENTITIES.len();
    let mut best: Option<(usize, usize)> = None;
    let mut depth = 0;
    loop {
        // A name of exactly `depth` bytes sorts first among those sharing the prefix.
        if lo < hi && name(lo).len() == depth {
            best = Some((lo, depth));
            lo += 1;
        }
        if lo >= hi {
            break;
        }
        let Some(&byte) = input.get(depth) else {
            if eof {
                break;
            }
            return Match::NeedMore;
        };
        let start = partition(lo, hi, |i| name(i)[depth] < byte);
        let end = partition(start, hi, |i| name(i)[depth] <= byte);
        lo = start;
        hi = end;
        depth += 1;
    }
    match best {
        Some((index, len)) => {
            let (first, _, second) = NAMED_ENTITIES[index];
            let second = u32::from(second);
            Match::Found(Found {
                len,
                first: char::from_u32(first).unwrap_or('\u{FFFD}'),
                second: (second != 0).then(|| char::from_u32(second).unwrap_or('\u{FFFD}')),
            })
        }
        None => Match::None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(input: &str) -> Option<(usize, String)> {
        match match_named(input.as_bytes(), true) {
            Match::Found(found) => {
                let mut text = String::from(found.first);
                text.extend(found.second);
                Some((found.len, text))
            }
            _ => None,
        }
    }

    #[test]
    fn longest_match_wins() {
        assert_eq!(found("amp;"), Some((4, "&".into())));
        assert_eq!(found("amp"), Some((3, "&".into())));
        assert_eq!(found("notin;x"), Some((6, "\u{2209}".into())));
        assert_eq!(found("notit;"), Some((3, "\u{AC}".into())));
        assert_eq!(
            found("NotEqualTilde;"),
            Some((14, "\u{2242}\u{338}".into()))
        );
        assert_eq!(found("zzzz"), None);
        assert!(matches!(match_named(b"no", false), Match::NeedMore));
    }
}
