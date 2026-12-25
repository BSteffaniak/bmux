//! Where cells lie in whole pixels.

/// The first pixel whose centre is at or past `value`: where a shape's edge at `value` starts
/// or stops covering pixels. Shapes sharing an edge neither overlap nor leave a gap.
pub(crate) fn snap(value: f32) -> f32 {
    (value - 0.5).ceil()
}

/// A grid of cells of a possibly fractional size, each covering whole pixels: neighbours may
/// differ by one pixel in size, and the grid as a whole is never off by more than half of one.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Grid {
    pub origin: [f32; 2],
    pub cell: [f32; 2],
}

impl Grid {
    /// The window's own grid.
    pub(crate) const fn window(cell: [f32; 2]) -> Self {
        Self {
            origin: [0.0; 2],
            cell,
        }
    }

    /// Where column `column` starts, unrounded.
    pub(crate) fn x(self, column: f32) -> f32 {
        self.origin[0] + column * self.cell[0]
    }

    /// The first pixel column of column `column`.
    pub(crate) fn left(self, column: f32) -> f32 {
        snap(self.x(column))
    }

    /// The first pixel row of row `row`.
    pub(crate) fn top(self, row: f32) -> f32 {
        snap(self.origin[1] + row * self.cell[1])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cells_tile_whole_pixels_without_gaps() {
        let grid = Grid::window([9.6, 21.12]);
        let mut heights = std::collections::BTreeSet::new();
        for row in 0..200_u8 {
            let top = grid.top(f32::from(row));
            let bottom = grid.top(f32::from(row) + 1.0);
            assert!(top.fract() == 0.0);
            assert!((top - f32::from(row) * 21.12).abs() <= 0.5);
            heights.insert((bottom - top) as u32);
        }
        assert_eq!(heights.into_iter().collect::<Vec<_>>(), [21, 22]);
        assert_eq!([0.4, 0.5, 0.6, 1.5].map(snap), [0.0, 0.0, 1.0, 1.0]);
    }
}
