//! Vertical text (CSS Writing Modes 4 §5.1, UAX #50): which characters of a vertical line
//! stand upright and which lie sideways.
//!
//! In a vertical line, upright text is shaped top to bottom with vertical metrics
//! ([`crate::shape::shape_upright`]); sideways text is shaped as horizontal text and turned
//! a quarter clockwise, so its advances are its horizontal ones.

use core::ops::Range;

use bmux_unicode_segmentation::grapheme_indices;

use crate::props::{VerticalOrientation, vertical_orientation};

/// The CSS `text-orientation` of a vertical line.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum TextOrientation {
    /// Upright where UAX #50 says so (`U`, `Tu`), sideways elsewhere.
    #[default]
    Mixed,
    /// Every character upright.
    Upright,
    /// Every character sideways (also the `sideways-*` writing modes).
    Sideways,
}

/// How one grapheme cluster of a vertical line is set.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum GlyphOrientation {
    /// Upright: shaped top to bottom, advancing by its vertical advance.
    Upright,
    /// Sideways: shaped horizontally and turned a quarter clockwise.
    Sideways,
}

/// How a cluster starting with `ch` is set in a vertical line of `orientation`.
///
/// In `mixed` lines, `U` and `Tu` characters stand upright and `R` and `Tr` lie sideways
/// (`Tr` characters stand upright only through a font's vertical alternates, which this
/// does not look for).
#[must_use]
pub fn glyph_orientation(ch: char, orientation: TextOrientation) -> GlyphOrientation {
    match orientation {
        TextOrientation::Upright => GlyphOrientation::Upright,
        TextOrientation::Sideways => GlyphOrientation::Sideways,
        TextOrientation::Mixed => match vertical_orientation(ch) {
            VerticalOrientation::U | VerticalOrientation::Tu => GlyphOrientation::Upright,
            VerticalOrientation::R | VerticalOrientation::Tr => GlyphOrientation::Sideways,
        },
    }
}

/// The runs of `text` (byte ranges, in order, covering it) set the same way in a vertical
/// line of `orientation`, each cluster going by its first character.
pub fn orientation_runs(
    text: &str,
    orientation: TextOrientation,
) -> impl Iterator<Item = (Range<usize>, GlyphOrientation)> + '_ {
    let mut clusters = grapheme_indices(text).peekable();
    core::iter::from_fn(move || {
        let (start, cluster) = clusters.next()?;
        let of = |cluster: &str| {
            cluster
                .chars()
                .next()
                .map_or(GlyphOrientation::Sideways, |ch| {
                    glyph_orientation(ch, orientation)
                })
        };
        let set = of(cluster);
        let mut end = start + cluster.len();
        while let Some(&(next, cluster)) = clusters.peek() {
            if of(cluster) != set {
                break;
            }
            end = next + cluster.len();
            clusters.next();
        }
        Some((start..end, set))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mixed_lines_set_cjk_upright_and_latin_sideways() {
        let text = "日本abc語";
        let runs: Vec<_> = orientation_runs(text, TextOrientation::Mixed).collect();
        assert_eq!(
            runs,
            [
                (0..6, GlyphOrientation::Upright),
                (6..9, GlyphOrientation::Sideways),
                (9..12, GlyphOrientation::Upright),
            ]
        );
    }

    #[test]
    fn upright_and_sideways_lines_set_everything_one_way() {
        let text = "ab日";
        let upright: Vec<_> = orientation_runs(text, TextOrientation::Upright).collect();
        assert_eq!(upright, [(0..5, GlyphOrientation::Upright)]);
        let sideways: Vec<_> = orientation_runs(text, TextOrientation::Sideways).collect();
        assert_eq!(sideways, [(0..5, GlyphOrientation::Sideways)]);
        assert_eq!(orientation_runs("", TextOrientation::Mixed).count(), 0);
    }

    #[test]
    fn a_cluster_goes_by_its_first_character() {
        // A combining mark (`R` itself) stays with its upright base.
        let text = "か\u{3099}a";
        let runs: Vec<_> = orientation_runs(text, TextOrientation::Mixed).collect();
        assert_eq!(
            runs,
            [
                (0..6, GlyphOrientation::Upright),
                (6..7, GlyphOrientation::Sideways),
            ]
        );
    }
}
