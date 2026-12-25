//! Untrusted text made safe to print.

/// `text` without characters that could deceive, at most `limit` characters.
///
/// Those are ones that control a terminal or reorder what a person reads (C0,
/// C1, DEL, bidirectional controls, line separators and invisible marks). Line
/// breaks and tabs become spaces.
#[must_use]
pub fn clean(text: &str, limit: usize) -> String {
    let cleaned: String = text
        .chars()
        .filter_map(|character| match character {
            '\n' | '\r' | '\t' | '\u{2028}' | '\u{2029}' => Some(' '),
            '\u{061c}'
            | '\u{200b}'
            | '\u{200e}'
            | '\u{200f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2060}'..='\u{2069}'
            | '\u{feff}' => None,
            character if character.is_control() => None,
            character => Some(character),
        })
        .take(limit)
        .collect();
    cleaned.trim().to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn control_and_reordering_characters_are_removed() {
        assert_eq!(
            clean(
                "\u{1b}[31mred\u{7}\u{9b}2J\u{7f} a\nb\t\u{202e}c\u{2066}d\u{200f}",
                100
            ),
            "[31mred2J a b cd"
        );
        assert_eq!(clean("  caf\u{e9} \u{1f980}  ", 100), "caf\u{e9} \u{1f980}");
        assert_eq!(clean(&"x".repeat(50), 10).len(), 10);
    }
}
