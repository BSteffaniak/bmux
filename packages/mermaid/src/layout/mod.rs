//! Layout: owned algorithms that turn diagram ASTs into a [`crate::scene::Scene`].

pub mod graph;
pub mod sugiyama;

use crate::scene::Units;
use crate::text::{
    CellMeasurer, FontStyle, HeuristicFontMeasurer, Label, TextMeasurer, measure_label,
};

static CELL_MEASURER: CellMeasurer = CellMeasurer;
static FONT_MEASURER: HeuristicFontMeasurer = HeuristicFontMeasurer;

/// Text measurement plus spacing, in the units a scene is laid out in.
#[derive(Clone, Copy)]
pub struct Metrics<'a> {
    /// Text measurer.
    pub measurer: &'a dyn TextMeasurer,
    /// Units of every length here and in the resulting scene.
    pub units: Units,
    /// Font size passed to the measurer.
    pub font_size: f64,
    /// Horizontal padding between a label and its node outline.
    pub pad_x: f64,
    /// Vertical padding between a label and its node outline.
    pub pad_y: f64,
    /// Outline thickness counted into node sizes (1 in cells, 0 in pixels).
    pub border: f64,
    /// Space between nodes along the x axis.
    pub node_sep_x: f64,
    /// Space between nodes along the y axis.
    pub node_sep_y: f64,
    /// Space between ranks along the x axis (left-right layouts).
    pub rank_sep_x: f64,
    /// Space between ranks along the y axis (top-bottom layouts).
    pub rank_sep_y: f64,
    /// Space between parallel edges.
    pub edge_sep: f64,
    /// Padding inside clusters.
    pub cluster_pad: f64,
    /// Margin around the whole diagram.
    pub diagram_pad: f64,
    /// Reach of self loops.
    pub self_loop: f64,
}

impl std::fmt::Debug for Metrics<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Metrics")
            .field("units", &self.units)
            .field("font_size", &self.font_size)
            .finish_non_exhaustive()
    }
}

impl<'a> Metrics<'a> {
    /// Pixel metrics with Mermaid's default spacing and the given measurer.
    #[must_use]
    pub fn pixels_with(measurer: &'a dyn TextMeasurer, font_size: f64) -> Self {
        Self {
            measurer,
            units: Units::Pixels,
            font_size,
            pad_x: 15.0,
            pad_y: 9.0,
            border: 0.0,
            node_sep_x: 50.0,
            node_sep_y: 50.0,
            rank_sep_x: 50.0,
            rank_sep_y: 50.0,
            edge_sep: 20.0,
            cluster_pad: 10.0,
            diagram_pad: 8.0,
            self_loop: 24.0,
        }
    }

    /// Terminal cell metrics with the given measurer (normally [`CellMeasurer`]).
    #[must_use]
    pub const fn cells_with(measurer: &'a dyn TextMeasurer) -> Self {
        Self {
            measurer,
            units: Units::Cells,
            font_size: 1.0,
            pad_x: 1.0,
            pad_y: 0.0,
            border: 1.0,
            node_sep_x: 4.0,
            node_sep_y: 1.0,
            rank_sep_x: 6.0,
            rank_sep_y: 4.0,
            edge_sep: 2.0,
            cluster_pad: 2.0,
            diagram_pad: 0.0,
            self_loop: 3.0,
        }
    }

    /// Whether the layout is for terminal cells.
    #[must_use]
    pub fn is_cells(&self) -> bool {
        self.units == Units::Cells
    }

    /// Size of a label block.
    #[must_use]
    pub fn label_size(&self, label: &Label) -> (f64, f64) {
        if label.is_empty() {
            return (0.0, 0.0);
        }
        measure_label(label, self.measurer, self.font())
    }

    /// Width of a single line of plain text.
    #[must_use]
    pub fn text_width(&self, text: &str) -> f64 {
        self.measurer.width(text, self.font())
    }

    /// Height of one line.
    #[must_use]
    pub fn line_height(&self) -> f64 {
        self.measurer.line_height(self.font())
    }

    /// Pick a length by unit system.
    #[must_use]
    pub fn pick(&self, pixels: f64, cells: f64) -> f64 {
        if self.is_cells() { cells } else { pixels }
    }

    const fn font(&self) -> FontStyle {
        FontStyle {
            size: self.font_size,
            bold: false,
            italic: false,
        }
    }
}

impl Metrics<'static> {
    /// Default pixel metrics (16 px heuristic sans-serif font).
    #[must_use]
    pub fn pixels() -> Self {
        Self::pixels_with(&FONT_MEASURER, 16.0)
    }

    /// Default terminal cell metrics.
    #[must_use]
    pub const fn cells() -> Self {
        Self::cells_with(&CELL_MEASURER)
    }
}
