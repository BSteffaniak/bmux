//! Resolved typography and reusable physical geometry. No output-commit authority lives here.

use super::{
    CellMetrics, MAX_LOGICAL_FONT_SIZE, MAX_RASTER_PIXEL_SIZE, TextError, TextRasterizer,
    face_metrics,
};
use crate::fonts::Face;
use bmux_frontend_runtime::geometry::PhysicalSize;

/// Window typography in logical pixels; DPI is applied separately by the renderer.
#[derive(Clone, Debug, PartialEq)]
pub struct RendererTypography {
    pub font_size: f32,
    pub family: Option<String>,
    pub fallback: Vec<String>,
    /// Multiplier of the face's natural ascent + descent + leading.
    pub line_height: f32,
    /// Additional logical pixels per terminal column (not per shaped glyph).
    pub letter_spacing: f32,
}

impl Default for RendererTypography {
    fn default() -> Self {
        Self {
            font_size: 16.0,
            family: None,
            fallback: Vec::new(),
            line_height: 1.0,
            letter_spacing: 0.0,
        }
    }
}

impl RendererTypography {
    pub(crate) fn validate(&self) -> Result<(), TextError> {
        let valid_name = |name: &str| !name.trim().is_empty() && name.len() <= 256;
        if !self.font_size.is_finite()
            || !(1.0..=MAX_LOGICAL_FONT_SIZE).contains(&self.font_size)
            || !self.line_height.is_finite()
            || !(0.25..=8.0).contains(&self.line_height)
            || !self.letter_spacing.is_finite()
            || !(-128.0..=128.0).contains(&self.letter_spacing)
            || self.family.as_deref().is_some_and(|name| !valid_name(name))
            || self.fallback.len() > 32
            || self.fallback.iter().any(|name| !valid_name(name))
        {
            return Err(TextError::InvalidTypography);
        }
        Ok(())
    }
}

/// Unrounded physical-pixel geometry shared by painting and pointer inversion.
/// Consumers must retain the geometry belonging to the last committed output,
/// rather than using a pending typography change after a failed presentation.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RendererGeometry {
    pub cell_size: [f32; 2],
    pub baseline: f32,
}

impl RendererGeometry {
    pub(crate) fn resolve(
        text: &TextRasterizer,
        typography: &RendererTypography,
        scale: f32,
    ) -> Result<Self, TextError> {
        Self::resolve_with(|size| text.metrics(size), typography, scale)
    }

    fn resolve_with(
        metrics: impl FnOnce(f32) -> Result<CellMetrics, TextError>,
        typography: &RendererTypography,
        scale: f32,
    ) -> Result<Self, TextError> {
        typography.validate()?;
        if !scale.is_finite() || scale <= 0.0 {
            return Err(TextError::InvalidPixelSize);
        }
        let metrics = metrics(typography.font_size * scale)?;
        let natural_height = metrics.ascent + metrics.descent + metrics.leading;
        let cell_size = [
            metrics.advance + typography.letter_spacing * scale,
            natural_height * typography.line_height,
        ];
        if cell_size
            .iter()
            .any(|size| !size.is_finite() || *size <= 0.0)
        {
            return Err(TextError::InvalidTypography);
        }
        Ok(Self {
            cell_size,
            // Distribute additional (or reduced) leading equally around the em box.
            baseline: metrics.ascent + (cell_size[1] - natural_height) * 0.5,
        })
    }

    pub fn cell_origin(self, column: f32, row: f32) -> [f32; 2] {
        [column * self.cell_size[0], row * self.cell_size[1]]
    }

    /// Physical bounds for accessibility/IME or other caller-owned projection.
    /// Uses the same promoted cell dimensions as f64 pointer inversion. Convert
    /// to logical window coordinates only once, using the committed frame's DPI.
    pub fn cell_rect_f64(self, column: u16, row: u16, columns: u16, rows: u16) -> [f64; 4] {
        let [width, height] = self.cell_size.map(f64::from);
        [
            f64::from(column) * width,
            f64::from(row) * height,
            f64::from(columns) * width,
            f64::from(rows) * height,
        ]
    }

    /// Continuous f64 coordinates: floor only after checking the committed
    /// presentation's origin, allocation, and clip. Do not narrow pointer input
    /// to f32 before division; that can move a point across a cell boundary.
    pub fn physical_to_cell_f64(self, point: [f64; 2]) -> Option<[f64; 2]> {
        if point.iter().any(|value| !value.is_finite() || *value < 0.0)
            || self
                .cell_size
                .iter()
                .any(|size| !size.is_finite() || *size <= 0.0)
        {
            return None;
        }
        let position = [
            point[0] / f64::from(self.cell_size[0]),
            point[1] / f64::from(self.cell_size[1]),
        ];
        position
            .iter()
            .all(|value| value.is_finite())
            .then_some(position)
    }

    /// Continuous terminal coordinates, before caller-owned origin/clip checks.
    /// Negative, NaN and infinite physical points have no terminal target.
    pub fn physical_to_cell(self, point: [f32; 2]) -> Option<[f32; 2]> {
        if point.iter().any(|value| !value.is_finite() || *value < 0.0)
            || self
                .cell_size
                .iter()
                .any(|size| !size.is_finite() || *size <= 0.0)
        {
            return None;
        }
        let position = [point[0] / self.cell_size[0], point[1] / self.cell_size[1]];
        position
            .iter()
            .all(|value| value.is_finite())
            .then_some(position)
    }
}

/// How many whole cells of `cell` pixels `pixels` hold, at least one.
///
/// # Errors
/// [`TextError::InvalidTypography`] when `cell` is no size.
pub fn projected_cells(pixels: u32, cell: f32) -> Result<u16, TextError> {
    if !cell.is_finite() || cell <= 0.0 {
        return Err(TextError::InvalidTypography);
    }
    let count = (f64::from(pixels) / f64::from(cell))
        .floor()
        .clamp(1.0, f64::from(u16::MAX));
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Clamped above.
    Ok(count as u16)
}

/// The most columns, and the most rows, of a window.
pub const MAX_SIDE_CELLS: u16 = 4096;

/// Letters end being any at this many physical pixels.
const SMALLEST_LETTERS: f32 = 2.0;

/// A window's text gets no larger than this many columns allow.
const FEWEST_COLUMNS: f32 = 4.0;

/// The cell layout of a window: its typography and the geometry that resolves to, worked
/// out from the font alone. A window's own thread lays out with one of these, while the
/// renderer, which resolves the same typography to the same geometry, may be busy drawing.
pub struct CellLayout {
    /// The face cells are measured by.
    face: Face,
    typography: RendererTypography,
    geometry: RendererGeometry,
}

impl CellLayout {
    /// The layout of `typography` at `scale`.
    ///
    /// # Errors
    /// An invalid typography or scale, or no usable font.
    pub fn new(typography: RendererTypography, scale: f32) -> Result<Self, TextError> {
        let text = TextRasterizer::with_typography(&typography)?;
        let geometry = RendererGeometry::resolve(&text, &typography, scale)?;
        Ok(Self::of(&text, typography, geometry))
    }

    pub(crate) fn of(
        text: &TextRasterizer,
        typography: RendererTypography,
        geometry: RendererGeometry,
    ) -> Self {
        Self {
            face: text.cell_face().clone(),
            typography,
            geometry,
        }
    }

    /// Lay a window of `size` out with `typography` at `scale`, in a larger font than asked
    /// for if it would otherwise have more than `max_cells` cells.
    ///
    /// # Errors
    /// An invalid typography or scale, or a window no font size fits. The typography then
    /// stays as it was, at the new `scale` if it can be drawn at that.
    pub fn set(
        &mut self,
        typography: RendererTypography,
        scale: f32,
        size: PhysicalSize,
        max_cells: u32,
    ) -> Result<(), TextError> {
        let previous = self.typography.clone();
        let fitted = self.fit(typography, scale, size, max_cells);
        if fitted.is_err() {
            self.resolve(previous, scale)?;
        }
        fitted
    }

    /// The smallest and largest font size, in logical pixels, that a window of `size` shows
    /// `typography` in at `scale`: no more than `max_cells` cells, and no fewer than
    /// [`FEWEST_COLUMNS`] and one line. Spacing grows and shrinks with the font.
    ///
    /// # Errors
    /// An invalid typography or scale, or a window no font size fits.
    pub fn drawable_sizes(
        &self,
        typography: &RendererTypography,
        scale: f32,
        size: PhysicalSize,
        max_cells: u32,
    ) -> Result<[f32; 2], TextError> {
        let mut layout = Self {
            face: self.face.clone(),
            typography: self.typography.clone(),
            geometry: self.geometry,
        };
        let at = |font_size: f32| RendererTypography {
            font_size,
            letter_spacing: (typography.letter_spacing / typography.font_size * font_size)
                .clamp(-128.0, 128.0),
            ..typography.clone()
        };
        let most = MAX_LOGICAL_FONT_SIZE.min(MAX_RASTER_PIXEL_SIZE / scale);
        layout.fit(
            at(1.0_f32.max(SMALLEST_LETTERS / scale)),
            scale,
            size,
            max_cells,
        )?;
        let smallest = layout.typography.font_size;
        // Cells grow with the font.
        layout.resolve(typography.clone(), scale)?;
        let [width, height] = layout.geometry.cell_size;
        #[allow(clippy::cast_precision_loss)] // Pixels of a window.
        let times = (size.width as f32 / (width * FEWEST_COLUMNS)).min(size.height as f32 / height);
        Ok([
            smallest,
            (typography.font_size * times).clamp(smallest, most.max(smallest)),
        ])
    }

    #[must_use]
    pub const fn geometry(&self) -> RendererGeometry {
        self.geometry
    }

    /// As laid out: the font may be larger than was asked for (see [`Self::set`]).
    #[must_use]
    pub const fn typography(&self) -> &RendererTypography {
        &self.typography
    }

    fn fit(
        &mut self,
        mut typography: RendererTypography,
        scale: f32,
        size: PhysicalSize,
        max_cells: u32,
    ) -> Result<(), TextError> {
        for _ in 0..8 {
            self.resolve(typography.clone(), scale)?;
            let [width, height] = self.geometry.cell_size;
            let columns = projected_cells(size.width, width)?;
            let rows = projected_cells(size.height, height)?;
            let count = u32::from(columns) * u32::from(rows);
            // How many times too small the font is.
            let over = (f64::from(count) / f64::from(max_cells))
                .sqrt()
                .max(f64::from(columns.max(rows)) / f64::from(MAX_SIDE_CELLS));
            if over <= 1.0 {
                return Ok(());
            }
            #[allow(clippy::cast_possible_truncation)] // At most 2^16 times 1.01, by either count.
            let factor = (over * 1.01) as f32;
            let next = (typography.font_size * factor)
                .min(MAX_LOGICAL_FONT_SIZE.min(MAX_RASTER_PIXEL_SIZE / scale));
            if next <= typography.font_size {
                break;
            }
            typography.letter_spacing =
                (typography.letter_spacing * (next / typography.font_size)).min(128.0);
            typography.font_size = next;
        }
        Err(TextError::TooManyCells)
    }

    /// Resolve the pair; nothing changes on an error.
    fn resolve(&mut self, typography: RendererTypography, scale: f32) -> Result<(), TextError> {
        typography.validate()?;
        let face = if typography.family != self.typography.family
            || typography.fallback != self.typography.fallback
        {
            Some(
                TextRasterizer::with_typography(&typography)?
                    .cell_face()
                    .clone(),
            )
        } else {
            None
        };
        self.geometry = RendererGeometry::resolve_with(
            |size| face_metrics(face.as_ref().unwrap_or(&self.face), size),
            &typography,
            scale,
        )?;
        if let Some(face) = face {
            self.face = face;
        }
        self.typography = typography;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn size(width: u32, height: u32) -> PhysicalSize {
        PhysicalSize { width, height }
    }

    #[test]
    fn a_window_says_which_sizes_it_can_draw() {
        const CELLS: u32 = 750_000;
        let typography = RendererTypography::default();
        let layout = CellLayout::new(typography.clone(), 1.0).unwrap();
        for (screen, scale, least) in [
            (size(3840, 2160), 1.0, 6.0),
            (size(3840, 2160), 2.0, 3.0),
            (size(1920, 1080), 1.0, 3.0),
            (size(400, 300), 1.0, 2.0),
            // Wide and flat: its columns are the limit.
            (size(7680, 200), 1.0, 3.5),
        ] {
            let [smallest, largest] = layout
                .drawable_sizes(&typography, scale, screen, CELLS)
                .unwrap();
            assert!(smallest <= least, "{screen:?} {scale}: {smallest}");
            // Both are drawn as asked, and nearly nothing is left beyond them.
            let mut at = CellLayout::new(typography.clone(), scale).unwrap();
            for font_size in [smallest, largest] {
                let asked = RendererTypography {
                    font_size,
                    ..typography.clone()
                };
                at.set(asked.clone(), scale, screen, CELLS).unwrap();
                assert_eq!(*at.typography(), asked);
            }
            let [width, height] = at.geometry().cell_size;
            let columns = projected_cells(screen.width, width).unwrap();
            let rows = projected_cells(screen.height, height).unwrap();
            assert!(columns >= 3 && rows >= 1, "{columns}x{rows}");
            assert!(columns <= 5 || rows == 1, "{columns}x{rows}");
        }
    }

    #[test]
    fn a_layout_gives_a_window_too_large_for_its_cells_a_larger_font() {
        let asked = RendererTypography {
            font_size: 2.0,
            letter_spacing: 0.5,
            ..Default::default()
        };
        let mut layout = CellLayout::new(asked.clone(), 1.0).unwrap();
        let screen = size(3840, 2160);
        layout.set(asked.clone(), 1.0, screen, u32::MAX).unwrap();
        assert_eq!(*layout.typography(), asked, "no limit in the way");
        layout.set(asked.clone(), 1.0, screen, 100_000).unwrap();
        let fitted = layout.typography().clone();
        assert!(fitted.font_size > asked.font_size);
        // Spacing grows with the font.
        assert!(
            (fitted.letter_spacing / fitted.font_size - asked.letter_spacing / asked.font_size)
                .abs()
                < 0.0001
        );
        let [width, height] = layout.geometry().cell_size;
        let cells = u32::from(projected_cells(screen.width, width).unwrap())
            * u32::from(projected_cells(screen.height, height).unwrap());
        assert!((50_000..=100_000).contains(&cells), "{cells}");
        // The size laid out is resolved like any other.
        let text = TextRasterizer::with_typography(&fitted).unwrap();
        assert_eq!(
            layout.geometry(),
            RendererGeometry::resolve(&text, &fitted, 1.0).unwrap()
        );
    }

    #[test]
    fn a_refused_layout_keeps_the_font_and_follows_the_scale() {
        let kept = RendererTypography::default();
        let mut layout = CellLayout::new(kept.clone(), 1.0).unwrap();
        let largest = RendererTypography {
            font_size: MAX_LOGICAL_FONT_SIZE,
            ..Default::default()
        };
        assert_eq!(
            layout.set(largest.clone(), 1.0, size(16_384, 16_384), 1),
            Err(TextError::TooManyCells)
        );
        let text = TextRasterizer::bundled().unwrap();
        let at = |scale| RendererGeometry::resolve(&text, &kept, scale).unwrap();
        assert_eq!((layout.typography(), layout.geometry()), (&kept, at(1.0)));
        // Too large at this scale: the font kept is laid out at it.
        assert_eq!(
            layout.set(largest, 2.0, size(800, 600), 100_000),
            Err(TextError::InvalidPixelSize)
        );
        assert_eq!((layout.typography(), layout.geometry()), (&kept, at(2.0)));
        // No scale at all: nothing changes.
        assert!(
            layout
                .set(kept.clone(), f32::NAN, size(800, 600), 100_000)
                .is_err()
        );
        assert_eq!((layout.typography(), layout.geometry()), (&kept, at(2.0)));
    }

    #[test]
    fn projection_is_bounded_and_does_not_confuse_pixels_with_cells() {
        assert_eq!(projected_cells(960, 10.0), Ok(96));
        assert_eq!(projected_cells(0, 10.0), Ok(1));
        assert_eq!(projected_cells(u32::MAX, 1.0), Ok(u16::MAX));
        assert!(projected_cells(100, f32::NAN).is_err());
        assert!(projected_cells(100, 0.0).is_err());
    }

    #[test]
    fn display_transition_resolves_requested_pair_not_intermediate_dpi() {
        let text = TextRasterizer::bundled().unwrap();
        let old = RendererTypography {
            font_size: 1024.0,
            ..Default::default()
        };
        let new = RendererTypography {
            font_size: 2048.0,
            ..Default::default()
        };
        let before = RendererGeometry::resolve(&text, &old, 2.0).unwrap();
        assert!(RendererGeometry::resolve(&text, &new, 2.0).is_err());
        let after = RendererGeometry::resolve(&text, &new, 1.0).unwrap();
        assert_eq!(before, after);
        // The reverse display transition must resolve its new clamped size
        // with the new DPI too, instead of scaling the old 2048-logical size.
        assert!(RendererGeometry::resolve(&text, &new, 2.0).is_err());
        assert_eq!(RendererGeometry::resolve(&text, &old, 2.0).unwrap(), after);
    }

    #[test]
    fn f64_pointer_floor_and_accessibility_bounds_use_identical_cells() {
        let geometry = RendererGeometry {
            cell_size: [9.73125, 18.3125],
            baseline: 14.25,
        };
        for column in [1, 37, 1024, u16::MAX - 1] {
            let rect = geometry.cell_rect_f64(column, 7, 1, 1);
            for (offset, expected) in [(-0.000001, column - 1), (0.000001, column)] {
                let hit = geometry
                    .physical_to_cell_f64([rect[0] + offset, rect[1] + rect[3] * 0.5])
                    .unwrap();
                assert_eq!(hit[0].floor(), f64::from(expected));
                assert_eq!(hit[1].floor(), 7.0);
            }
        }
        assert!(
            geometry
                .physical_to_cell_f64([f64::INFINITY, 0.0])
                .is_none()
        );
        assert!(geometry.physical_to_cell_f64([-0.01, 0.0]).is_none());
    }

    #[test]
    fn fractional_geometry_is_smooth_and_invertible() {
        let text = TextRasterizer::bundled().unwrap();
        let mut typography = RendererTypography::default();
        let a = RendererGeometry::resolve(&text, &typography, 1.0).unwrap();
        typography.font_size = 16.01;
        let b = RendererGeometry::resolve(&text, &typography, 1.0).unwrap();
        for axis in 0..2 {
            assert!(b.cell_size[axis] > a.cell_size[axis]);
            assert!(b.cell_size[axis] - a.cell_size[axis] < 0.1);
        }
        let point = b.cell_origin(37.25, 12.5);
        let inverse = b.physical_to_cell(point).unwrap();
        assert!((inverse[0] - 37.25).abs() < 0.0001);
        assert!((inverse[1] - 12.5).abs() < 0.0001);
        assert!(b.physical_to_cell([-1.0, 0.0]).is_none());
        assert!(b.physical_to_cell([f32::NAN, 0.0]).is_none());
    }

    #[test]
    fn line_height_spacing_and_dpi_share_one_geometry() {
        let text = TextRasterizer::bundled().unwrap();
        let base = RendererTypography::default();
        let a = RendererGeometry::resolve(&text, &base, 1.0).unwrap();
        let typography = RendererTypography {
            line_height: 1.5,
            letter_spacing: 0.75,
            ..base
        };
        let b = RendererGeometry::resolve(&text, &typography, 2.0).unwrap();
        assert!((b.cell_size[0] - (a.cell_size[0] + 0.75) * 2.0).abs() < 0.001);
        assert!((b.cell_size[1] - a.cell_size[1] * 3.0).abs() < 0.001);
        assert!((b.baseline - (a.baseline * 2.0 + a.cell_size[1] * 0.5)).abs() < 0.001);
    }

    #[test]
    fn invalid_typography_is_rejected_before_resolution() {
        let text = TextRasterizer::bundled().unwrap();
        for typography in [
            RendererTypography {
                font_size: f32::NAN,
                ..Default::default()
            },
            RendererTypography {
                line_height: 0.0,
                ..Default::default()
            },
            RendererTypography {
                letter_spacing: -128.0,
                ..Default::default()
            },
            RendererTypography {
                family: Some(String::new()),
                ..Default::default()
            },
            RendererTypography {
                fallback: vec!["x".into(); 33],
                ..Default::default()
            },
        ] {
            assert!(RendererGeometry::resolve(&text, &typography, 1.0).is_err());
        }
    }
}
