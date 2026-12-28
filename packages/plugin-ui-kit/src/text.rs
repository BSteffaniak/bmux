//! Text cut, wrapped and centered in cells.

use bmux_presentation_scene::render_text_width_u16;

#[must_use]
pub fn width(text: &str) -> u16 {
    render_text_width_u16(text)
}

#[must_use]
pub fn spaces(cells: u16) -> String {
    " ".repeat(usize::from(cells))
}

/// `text` in at most `cells`, ending in an ellipsis when something is cut.
#[must_use]
pub fn fit(text: &str, cells: u16) -> String {
    if width(text) <= cells {
        return text.to_owned();
    }
    let mut cut = String::new();
    let mut used = 1;
    for grapheme in bmux_unicode_segmentation::graphemes(text) {
        used += width(grapheme);
        if used > cells {
            break;
        }
        cut.push_str(grapheme);
    }
    cut.truncate(cut.trim_end().len());
    if cells > 0 {
        cut.push('\u{2026}');
    }
    cut
}

/// `text` in lines of at most `cells`, broken between words where possible.
#[must_use]
pub fn wrap(text: &str, cells: u16) -> Vec<String> {
    let cells = cells.max(1);
    let mut lines = Vec::new();
    for paragraph in text.lines() {
        let mut line = String::new();
        for word in paragraph.split_whitespace() {
            if !line.is_empty() && width(&line) + 1 + width(word) > cells {
                lines.push(std::mem::take(&mut line));
            }
            if !line.is_empty() {
                line.push(' ');
            }
            for grapheme in bmux_unicode_segmentation::graphemes(word) {
                if width(&line) + width(grapheme) > cells {
                    lines.push(std::mem::take(&mut line));
                }
                line.push_str(grapheme);
            }
        }
        lines.push(line);
    }
    lines
}

/// `text` in the middle of `cells`.
#[must_use]
pub fn centered(text: &str, cells: u16) -> String {
    let free = cells.saturating_sub(width(text));
    let left = free / 2;
    format!("{}{text}{}", spaces(left), spaces(free - left))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_is_cut_and_wrapped_by_cells() {
        assert_eq!(fit("Sidebar", 7), "Sidebar");
        assert_eq!(fit("Sidebar", 5), "Side\u{2026}");
        assert_eq!(fit("\u{4f60}\u{597d}\u{5417}", 4), "\u{4f60}\u{2026}");
        assert_eq!(fit("Sidebar", 0), "");
        assert_eq!(wrap("a few words here", 7), ["a few", "words", "here"]);
        assert_eq!(wrap("https://example", 6), ["https:", "//exam", "ple"]);
        assert_eq!(centered("ab", 5), " ab  ");
    }
}
