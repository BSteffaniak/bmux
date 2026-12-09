//! A card raised off the surface: a frame with a title tab on its top edge and a drop shadow.
//!
//! Retained row producers (diff viewers, logs, transcripts) lay out their own rows; a
//! [`RaisedCard`] supplies the rows and cells that turn a run of them into a card lifted off
//! the page, without painting over any of their content:
//!
//! * [`CardRow::Top`]: the top edge, with the title placed after its left corner and clipped
//!   cell-aware (a wide grapheme that does not fit is left out and its cells continue the edge).
//! * [`CardRow::Content`]: the producer's row between the left edge and the right edge, which
//!   [`RaisedCard::sides`] returns as two short lines for cells the producer reserved.
//! * [`CardRow::Bottom`] and [`CardRow::Shadow`]: the bottom edge and the shadow row under it.
//!
//! The shadow falls to the lower right, drawn with half and quarter blocks in the shadow style
//! (its foreground is the shadow tone, its background what lies under the card), so it reads as
//! offset by part of a cell:
//!
//! ```text
//! ┌Title───────┐
//! │content     │▖
//! │content     │▌
//! └────────────┘▌
//!  ▝▀▀▀▀▀▀▀▀▀▀▀▀▘
//! ```
//!
//! One [`RaisedCardGeometry`] decides every cell count from the width, so the cells a producer
//! reserves ([`RaisedCardGeometry::content_column`], [`RaisedCardGeometry::trailing_width`]) and
//! the rows painted around them agree. Narrow widths degrade explicitly: the shadow goes first,
//! then the edges; a card never paints wider than its width.

use crate::chrome::BorderSet;
use crate::style::Style;
use crate::text::{Line, Span, truncate_line_to_display_width};

/// Cells a card keeps for content before it drops its shadow, then its edges.
pub const RAISED_CARD_MIN_CONTENT: usize = 1;

/// One row of a raised card.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CardRow {
    /// The top edge with the title.
    Top,
    /// A content row; `first` is the card's first content row, where the shadow begins.
    Content {
        /// Whether this is the first content row.
        first: bool,
    },
    /// The bottom edge.
    Bottom,
    /// The shadow under the bottom edge.
    Shadow,
}

/// A raised card's look.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RaisedCard {
    /// Edge glyphs.
    pub set: BorderSet,
    /// Edge style.
    pub edge: Style,
    /// Title on the top edge, after the left corner.
    pub title: Option<Line>,
    /// Shadow style (foreground: the shadow tone; background: what lies under the card), or no
    /// shadow.
    pub shadow: Option<Style>,
}

/// Horizontal geometry of a raised card at one width.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct RaisedCardGeometry {
    /// Total width in cells.
    pub width: usize,
    /// Left edge cells (0 or 1).
    pub left_edge: usize,
    /// Content cells.
    pub content_width: usize,
    /// Right edge cells (0 or 1).
    pub right_edge: usize,
    /// Shadow cells right of the right edge (0 or 1).
    pub shadow: usize,
}

impl RaisedCardGeometry {
    /// Column where content starts.
    #[must_use]
    pub const fn content_column(&self) -> usize {
        self.left_edge
    }

    /// Cells after the content: the right edge and the shadow.
    #[must_use]
    pub const fn trailing_width(&self) -> usize {
        self.right_edge + self.shadow
    }

    /// Whether the card has its edges.
    #[must_use]
    pub const fn framed(&self) -> bool {
        self.left_edge > 0
    }

    /// Rows above the content.
    #[must_use]
    pub const fn top_rows(&self) -> usize {
        if self.framed() { 1 } else { 0 }
    }

    /// Rows below the content: the bottom edge and the shadow row.
    #[must_use]
    pub const fn bottom_rows(&self) -> usize {
        if self.framed() { 1 + self.shadow } else { 0 }
    }
}

impl RaisedCard {
    /// A card with `set` edges in `edge` style, without a title or shadow.
    #[must_use]
    pub const fn new(set: BorderSet, edge: Style) -> Self {
        Self {
            set,
            edge,
            title: None,
            shadow: None,
        }
    }

    /// Set the title.
    #[must_use]
    pub fn title(mut self, title: Line) -> Self {
        self.title = Some(title);
        self
    }

    /// Cast a shadow in `style`.
    #[must_use]
    pub const fn shadow(mut self, style: Style) -> Self {
        self.shadow = Some(style);
        self
    }

    /// Cells left of the content when the card has room for everything.
    #[must_use]
    pub const fn leading_width(&self) -> usize {
        1
    }

    /// Cells right of the content (edge and shadow) when the card has room for everything.
    #[must_use]
    pub const fn trailing_width(&self) -> usize {
        1 + self.shadow.is_some() as usize
    }

    /// Geometry at `width` cells: everything when it leaves [`RAISED_CARD_MIN_CONTENT`]
    /// content cells, else without the shadow, else without edges (content only).
    #[must_use]
    pub const fn geometry(&self, width: usize) -> RaisedCardGeometry {
        let shadow = self.shadow.is_some() as usize;
        let (left_edge, right_edge, shadow) = if width >= 2 + shadow + RAISED_CARD_MIN_CONTENT {
            (1, 1, shadow)
        } else if width >= 2 + RAISED_CARD_MIN_CONTENT {
            (1, 1, 0)
        } else {
            (0, 0, 0)
        };
        RaisedCardGeometry {
            width,
            left_edge,
            content_width: width - left_edge - right_edge - shadow,
            right_edge,
            shadow,
        }
    }

    /// The whole row `row` at `width` cells: an edge or shadow row, or for a content row its
    /// edges around blank content cells. Every row is exactly `width` cells (none when the
    /// card has no edges at this width).
    #[must_use]
    pub fn row(&self, row: CardRow, width: usize) -> Line {
        let geometry = self.geometry(width);
        if !geometry.framed() {
            return Line::new();
        }
        let inner = geometry.content_width;
        let mut spans = Vec::new();
        match row {
            CardRow::Top => {
                spans.push(self.edge_span(self.set.top_left, 1));
                let title = self
                    .title
                    .as_ref()
                    .map(|title| truncate_line_to_display_width(title, inner))
                    .unwrap_or_default();
                let used = title.width().min(inner);
                spans.extend(
                    title
                        .spans
                        .into_iter()
                        .filter(|span| !span.content.is_empty()),
                );
                spans.push(self.edge_span(self.set.horizontal, inner - used));
                spans.push(self.edge_span(self.set.top_right, 1));
                spans.extend(self.shadow_span(None, geometry.shadow));
            }
            CardRow::Content { .. } => {
                let (left, right) = self.sides(row, width);
                spans.extend(left.spans);
                spans.push(Span::raw(" ".repeat(inner)));
                spans.extend(right.spans);
            }
            CardRow::Bottom => {
                spans.push(self.edge_span(self.set.bottom_left, 1));
                spans.push(self.edge_span(self.set.horizontal, inner));
                spans.push(self.edge_span(self.set.bottom_right, 1));
                spans.extend(self.shadow_span(Some('▌'), geometry.shadow));
            }
            CardRow::Shadow => {
                if geometry.shadow == 0 {
                    return Line::new();
                }
                spans.extend(self.shadow_span(None, 1));
                spans.extend(self.shadow_span(Some('▝'), 1));
                // From under the second content cell to under the right edge; the corner glyph
                // sits under the shadow column.
                let run = inner;
                if let Some(style) = self.shadow
                    && run > 0
                {
                    spans.push(Span::styled("▀".repeat(run), style));
                }
                spans.extend(self.shadow_span(Some('▘'), 1));
                return trimmed(Line::from_spans(spans), width);
            }
        }
        Line::from_spans(spans)
    }

    /// The cells left and right of a content row's content at `width` cells: the left edge,
    /// and the right edge with the shadow column. Empty lines for edge rows and for widths
    /// without edges.
    #[must_use]
    pub fn sides(&self, row: CardRow, width: usize) -> (Line, Line) {
        let geometry = self.geometry(width);
        let CardRow::Content { first } = row else {
            return (Line::new(), Line::new());
        };
        if !geometry.framed() {
            return (Line::new(), Line::new());
        }
        let left = Line::from_spans([self.edge_span(self.set.vertical, 1)]);
        let mut right = vec![self.edge_span(self.set.vertical, 1)];
        right.extend(self.shadow_span(Some(if first { '▖' } else { '▌' }), geometry.shadow));
        (left, Line::from_spans(right))
    }

    fn edge_span(&self, glyph: char, count: usize) -> Span {
        Span::styled(glyph.to_string().repeat(count), self.edge)
    }

    /// `count` (0 or 1) shadow cells showing `glyph`, or blank under the shadow style.
    fn shadow_span(&self, glyph: Option<char>, count: usize) -> Option<Span> {
        let style = self.shadow?;
        (count > 0).then(|| Span::styled(glyph.unwrap_or(' ').to_string(), style))
    }
}

/// `line` clipped to `width` cells.
fn trimmed(line: Line, width: usize) -> Line {
    if line.width() <= width {
        line
    } else {
        line.viewport(0, width)
    }
}

#[cfg(test)]
mod tests {
    use super::{CardRow, RaisedCard};
    use crate::chrome::BorderSet;
    use crate::style::{Color, Style};
    use crate::text::{Line, Span};

    fn card() -> RaisedCard {
        RaisedCard::new(BorderSet::SINGLE, Style::new().fg(Color::Cyan))
            .title(Line::from_spans([Span::raw("[2] Retry")]))
            .shadow(Style::new().fg(Color::Black))
    }

    fn text(line: &Line) -> String {
        line.plain_text()
    }

    #[test]
    fn a_card_frames_rows_with_a_titled_top_edge_and_a_lower_right_shadow() {
        let card = card();
        let width = 16;
        assert_eq!(text(&card.row(CardRow::Top, width)), "┌[2] Retry────┐ ");
        assert_eq!(
            text(&card.row(CardRow::Content { first: true }, width)),
            "│             │▖"
        );
        assert_eq!(
            text(&card.row(CardRow::Content { first: false }, width)),
            "│             │▌"
        );
        assert_eq!(text(&card.row(CardRow::Bottom, width)), "└─────────────┘▌");
        assert_eq!(text(&card.row(CardRow::Shadow, width)), " ▝▀▀▀▀▀▀▀▀▀▀▀▀▀▘");
        for row in [
            CardRow::Top,
            CardRow::Content { first: true },
            CardRow::Bottom,
            CardRow::Shadow,
        ] {
            assert_eq!(card.row(row, width).width(), width, "{row:?}");
        }
        let geometry = card.geometry(width);
        assert_eq!(geometry.content_column(), 1);
        assert_eq!(geometry.trailing_width(), 2);
        assert_eq!(geometry.content_width, 13);
        assert_eq!((geometry.top_rows(), geometry.bottom_rows()), (1, 2));
    }

    #[test]
    fn sides_match_the_cells_the_geometry_reserves() {
        let card = card();
        for width in 0..20 {
            let geometry = card.geometry(width);
            let (left, right) = card.sides(CardRow::Content { first: false }, width);
            assert_eq!(left.width(), geometry.content_column(), "{width}");
            assert_eq!(right.width(), geometry.trailing_width(), "{width}");
            assert_eq!(
                geometry.content_column() + geometry.content_width + geometry.trailing_width(),
                width
            );
            for row in [
                CardRow::Top,
                CardRow::Bottom,
                CardRow::Content { first: true },
            ] {
                let painted = card.row(row, width).width();
                assert!(painted == width || (painted == 0 && !geometry.framed()));
            }
        }
    }

    #[test]
    fn narrow_cards_drop_the_shadow_then_the_edges() {
        let card = card();
        let geometry = card.geometry(3);
        assert_eq!((geometry.left_edge, geometry.shadow), (1, 0));
        assert_eq!(text(&card.row(CardRow::Top, 3)), "┌…┐");
        assert_eq!(card.row(CardRow::Shadow, 3), Line::new());
        let geometry = card.geometry(2);
        assert!(!geometry.framed());
        assert_eq!(geometry.content_width, 2);
        assert_eq!((geometry.top_rows(), geometry.bottom_rows()), (0, 0));
        assert_eq!(card.row(CardRow::Top, 0), Line::new());
    }

    #[test]
    fn wide_titles_are_clipped_by_cells_and_the_edge_fills_the_rest() {
        let card = RaisedCard::new(BorderSet::ROUNDED, Style::new())
            .title(Line::from_spans([Span::raw("[1] 再試行🙂é")]));
        for width in 2..24 {
            let top = card.row(CardRow::Top, width);
            if card.geometry(width).framed() {
                assert_eq!(top.width(), width, "{width}: {}", text(&top));
                assert!(text(&top).starts_with('╭') && text(&top).ends_with('╮'));
            }
        }
        // Combining marks stay with their base.
        assert!(text(&card.row(CardRow::Top, 24)).contains("é"));
    }

    #[test]
    fn a_card_without_a_shadow_has_no_shadow_cells_or_row() {
        let card = RaisedCard::new(BorderSet::ASCII, Style::new());
        assert_eq!(card.trailing_width(), 1);
        assert_eq!(text(&card.row(CardRow::Bottom, 6)), "+----+");
        assert_eq!(card.row(CardRow::Shadow, 6), Line::new());
        assert_eq!(card.geometry(6).bottom_rows(), 1);
    }
}
