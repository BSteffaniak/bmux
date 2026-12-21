//! Snapping the fragment tree to a terminal cell grid.
//!
//! Every edge is mapped to the nearest cell boundary with one monotonic function, so
//! containment (a child inside its parent stays inside) and ordering (a box left of / above
//! another stays so) are preserved exactly. Text fragments additionally get one row, chosen
//! from their vertical center and kept inside their parent's rows when possible.

use crate::fragment::FragmentKind;
use crate::geom::Rect;
use crate::tree::FragmentTree;

/// The size of one terminal cell in CSS px.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CellSize {
    /// Cell width.
    pub width: f32,
    /// Cell height.
    pub height: f32,
}

impl Default for CellSize {
    fn default() -> Self {
        Self {
            width: 8.0,
            height: 16.0,
        }
    }
}

/// A rectangle in cells.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CellRect {
    /// First column.
    pub col: i32,
    /// First row.
    pub row: i32,
    /// Number of columns.
    pub cols: i32,
    /// Number of rows.
    pub rows: i32,
}

impl CellRect {
    /// One past the last column.
    #[must_use]
    pub const fn col_end(&self) -> i32 {
        self.col + self.cols
    }

    /// One past the last row.
    #[must_use]
    pub const fn row_end(&self) -> i32 {
        self.row + self.rows
    }

    /// Whether `other` lies inside.
    #[must_use]
    pub const fn contains(&self, other: &Self) -> bool {
        other.col >= self.col
            && other.row >= self.row
            && other.col_end() <= self.col_end()
            && other.row_end() <= self.row_end()
    }
}

/// A snapped fragment (same index as in the [`FragmentTree`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SnappedFragment {
    /// The fragment index.
    pub index: usize,
    /// The border box in cells.
    pub rect: CellRect,
    /// The clip in cells, if clipped.
    pub clip: Option<CellRect>,
    /// For text fragments: the row the glyphs are painted on.
    pub text_row: Option<i32>,
}

#[allow(clippy::cast_possible_truncation)]
// Cell coordinates are bounded by document size / cell size.
fn snap_edge(value: f32, cell: f32) -> i32 {
    (value / cell).round() as i32
}

/// Snaps a rectangle to cells.
#[must_use]
pub fn snap_rect(rect: Rect, cell: CellSize) -> CellRect {
    let col = snap_edge(rect.x, cell.width);
    let row = snap_edge(rect.y, cell.height);
    let col_end = snap_edge(rect.right(), cell.width).max(col);
    let row_end = snap_edge(rect.bottom(), cell.height).max(row);
    CellRect {
        col,
        row,
        cols: col_end - col,
        rows: row_end - row,
    }
}

/// Snaps every fragment of a tree (indices matching the tree's; free slots stay empty).
#[must_use]
pub fn snap_to_cells(tree: &FragmentTree, cell: CellSize) -> Vec<SnappedFragment> {
    let mut out: Vec<SnappedFragment> = (0..tree.capacity())
        .map(|index| SnappedFragment {
            index,
            rect: CellRect::default(),
            clip: None,
            text_row: None,
        })
        .collect();
    for (index, f) in tree.fragments() {
        let placed = tree.rect(index);
        let rect = snap_rect(placed, cell);
        let clip = tree.clip_rect(index).map(|c| snap_rect(c, cell));
        let text_row = if matches!(f.fragment.kind, FragmentKind::Text(_)) {
            #[allow(clippy::cast_possible_truncation)]
            // Bounded by document size / cell size.
            let center = ((placed.y + placed.height / 2.0) / cell.height).floor() as i32;
            let parent_rows = f.parent.map(|p| snap_rect(tree.rect(p), cell));
            Some(match parent_rows {
                Some(p) if p.rows > 0 => center.clamp(p.row, p.row_end() - 1),
                _ => center,
            })
        } else {
            None
        };
        out[index] = SnappedFragment {
            index,
            rect,
            clip,
            text_row,
        };
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapping_is_monotonic_and_preserves_containment() {
        let cell = CellSize::default();
        let parent = snap_rect(Rect::new(3.0, 5.0, 100.0, 40.0), cell);
        let child = snap_rect(Rect::new(3.0, 5.0, 50.0, 20.0), cell);
        let sibling = snap_rect(Rect::new(53.0, 5.0, 50.0, 20.0), cell);
        assert!(parent.contains(&child));
        assert!(parent.contains(&sibling));
        assert!(child.col_end() <= sibling.col);
        assert_eq!(
            parent,
            CellRect {
                col: 0,
                row: 0,
                cols: 13,
                rows: 3
            }
        );
    }

    #[test]
    fn empty_rects_stay_empty() {
        let r = snap_rect(Rect::new(10.0, 10.0, 0.0, 0.0), CellSize::default());
        assert_eq!((r.cols, r.rows), (0, 0));
    }
}
