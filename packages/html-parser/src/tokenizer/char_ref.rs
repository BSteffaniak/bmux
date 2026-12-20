//! Named character reference matching (HTML §13.2.5.78).

use super::entities::NAMED_ENTITIES;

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
        if lo < hi && NAMED_ENTITIES[lo].0.len() == depth {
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
        let range = &NAMED_ENTITIES[lo..hi];
        let start = range.partition_point(|(name, _, _)| name.as_bytes()[depth] < byte);
        let end = range.partition_point(|(name, _, _)| name.as_bytes()[depth] <= byte);
        hi = lo + end;
        lo += start;
        depth += 1;
    }
    match best {
        Some((index, len)) => {
            let (_, first, second) = NAMED_ENTITIES[index];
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
