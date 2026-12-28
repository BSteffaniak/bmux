//! Cards in a grid, the one with the focus in a ring.
//!
//! A card takes its content's cells and one more around them for the ring, which is always
//! there: moving the focus moves nothing else. The ring is made of blocks that reach half-way
//! into those cells, so it hugs the card and its corners look round.

use bmux_color::Rgb;
use bmux_plugin::ExtensionRect as Rect;

use crate::paint::{Paint, on};

/// Paint the ring around a card filling `rect` (ring included), over `under`.
pub fn ring(out: &mut Paint, rect: Rect, color: Rgb, under: Rgb) {
    if rect.w < 3 || rect.h < 3 {
        return;
    }
    let style = on(color, under);
    let across = usize::from(rect.w - 2);
    out.text(rect.x + 1, rect.y, "▄".repeat(across), style);
    out.text(rect.x + 1, rect.y + rect.h - 1, "▀".repeat(across), style);
    for y in rect.y + 1..rect.y + rect.h - 1 {
        out.text(rect.x, y, "▐", style);
        out.text(rect.x + rect.w - 1, y, "▌", style);
    }
    for (x, y, corner) in [
        (rect.x, rect.y, "▗"),
        (rect.x + rect.w - 1, rect.y, "▖"),
        (rect.x, rect.y + rect.h - 1, "▝"),
        (rect.x + rect.w - 1, rect.y + rect.h - 1, "▘"),
    ] {
        out.text(x, y, corner, style);
    }
}

/// Where the cards of a grid are, in cells of its area.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Grid {
    area: Rect,
    /// A card, with everything that belongs to it.
    card: (u16, u16),
    columns: u16,
    count: usize,
}

impl Grid {
    /// `count` cards of `card` cells in `area`, as many beside each other as fit.
    #[must_use]
    pub const fn new(area: Rect, card: (u16, u16), count: usize) -> Self {
        let card = (
            if card.0 == 0 { 1 } else { card.0 },
            if card.1 == 0 { 1 } else { card.1 },
        );
        let fit = area.w / card.0;
        Self {
            area,
            card,
            columns: if fit == 0 { 1 } else { fit },
            count,
        }
    }

    #[must_use]
    pub const fn columns(&self) -> usize {
        self.columns as usize
    }

    #[must_use]
    pub const fn rows(&self) -> usize {
        self.count.div_ceil(self.columns as usize)
    }

    /// The whole rows in sight.
    #[must_use]
    pub const fn shown_rows(&self) -> usize {
        let shown = self.area.h / self.card.1;
        if shown == 0 { 1 } else { shown as usize }
    }

    /// The furthest row the grid scrolls to.
    #[must_use]
    pub const fn last_top(&self) -> usize {
        self.rows().saturating_sub(self.shown_rows())
    }

    /// `top` changed as little as needed to show the card `index`.
    #[must_use]
    pub fn follow(&self, top: usize, index: usize) -> usize {
        let row = index / self.columns();
        top.clamp(
            (row + 1).saturating_sub(self.shown_rows()),
            row.max((row + 1).saturating_sub(self.shown_rows())),
        )
        .min(self.last_top())
    }

    /// The cards in sight when the row `top` is the first, and their cells. The width that is
    /// left goes between them. A row cut off at the end is shown as far as it fits: it says
    /// that there is more.
    pub fn visible(&self, top: usize) -> impl Iterator<Item = (usize, Rect)> + use<> {
        let grid = *self;
        let free = grid.area.w.saturating_sub(grid.card.0 * grid.columns);
        let gap = free / grid.columns;
        let first = top.min(grid.last_top()) * grid.columns();
        (first..grid.count).map_while(move |index| {
            let place = index - first;
            let column = u16::try_from(place % grid.columns()).ok()?;
            let row = u16::try_from(place / grid.columns()).ok()?;
            let y = row.checked_mul(grid.card.1)?;
            let left = grid.area.h.checked_sub(y).filter(|left| *left > 0)?;
            Some((
                index,
                Rect::new(
                    grid.area.x + column * (grid.card.0 + gap),
                    grid.area.y + y,
                    grid.card.0.min(grid.area.w),
                    grid.card.1.min(left),
                ),
            ))
        })
    }

    /// The card reached from `index` by going `across` and `down`; the nearest one when that
    /// leaves the grid.
    #[must_use]
    pub fn step(&self, index: usize, across: isize, down: isize) -> usize {
        let last = self.count.saturating_sub(1);
        if across != 0 {
            return index.saturating_add_signed(across).min(last);
        }
        let columns = self.columns();
        let (row, column) = (index / columns, index % columns);
        let row = row
            .saturating_add_signed(down)
            .min(self.rows().saturating_sub(1));
        (row * columns + column).min(last)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_grid_shows_moves_and_scrolls_by_rows() {
        let grid = Grid::new(Rect::new(2, 3, 65, 25), (20, 10), 8);
        assert_eq!((grid.columns(), grid.rows(), grid.shown_rows()), (3, 3, 2));
        let shown = grid.visible(0).collect::<Vec<_>>();
        assert_eq!(shown.len(), 8);
        assert_eq!(shown[1], (1, Rect::new(23, 3, 20, 10)));
        // The third row is cut off.
        assert_eq!(shown[6].1, Rect::new(2, 23, 20, 5));
        assert_eq!(grid.visible(9).next().map(|(index, _)| index), Some(3));
        assert_eq!(grid.step(1, 0, 1), 4);
        assert_eq!(grid.step(5, 0, 1), 7);
        assert_eq!(grid.step(1, 0, -4), 1);
        assert_eq!(grid.step(7, 1, 0), 7);
        assert_eq!(grid.follow(0, 7), 1);
        assert_eq!(grid.follow(1, 0), 0);
        assert_eq!(grid.follow(1, 4), 1);
    }

    #[test]
    fn a_grid_without_room_or_cards_is_harmless() {
        let none = Grid::new(Rect::new(0, 0, 5, 2), (20, 10), 0);
        assert_eq!(none.visible(0).count(), 0);
        assert_eq!(none.step(0, 0, 1), 0);
        assert_eq!(none.follow(3, 0), 0);
        let narrow = Grid::new(Rect::new(0, 0, 5, 2), (20, 10), 2);
        assert_eq!(
            narrow.visible(0).collect::<Vec<_>>(),
            [(0, Rect::new(0, 0, 5, 2))]
        );
        assert_eq!(narrow.follow(0, 1), 1);
    }
}
