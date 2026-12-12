//! Pictures drawn by the presenter, carried beside the cells that hold their fallback.
//!
//! A producer that draws a picture through a projection (a scale, a rotation, a perspective)
//! paints its resampled *fallback* into cells as always, and may also publish a
//! [`PictureDraw`]: the picture's own cells (a [`ScenePicture`], carried once per content
//! identity), the projection and the cells where the draw shows. A presenter that draws pictures
//! itself (a GPU window) draws it over the cells; every other presenter shows the cells, which
//! are exactly what it would have shown without the draw. The design is "Pictures across process
//! boundaries" in `docs/development/plane-foundation-plan.md`.

use std::any::Any;
use std::collections::BTreeSet;
use std::sync::{Arc, OnceLock};

use serde::{Deserialize, Serialize};

use crate::paint::{ExtensionRect, RenderStyle};
use crate::scene::SceneSymbol;

/// The most cells one picture holds.
pub const MAX_PICTURE_CELLS: usize = 65_536;
/// The most picture draws one surface carries.
pub const MAX_SURFACE_PICTURE_DRAWS: usize = 64;
/// The most distinct pictures one publisher's surfaces draw together.
pub const MAX_PUBLISHED_PICTURES: usize = 128;
/// The most cells the distinct pictures of one publisher's surfaces hold together.
pub const MAX_PUBLISHED_PICTURE_CELLS: usize = 4 * MAX_PICTURE_CELLS;
/// The most row runs of shown cells one draw carries.
pub const MAX_SHOWN_RUNS: usize = 16_384;

/// A picture's content identity: the SHA-256 of its canonical encoding, computed by the
/// producer. Two draws with one identity draw the same cells.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct PictureId(pub [u8; 32]);

/// How one picture cell covers the cell under it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum PictureCover {
    /// Never written: the cell under it shows.
    Transparent,
    /// Replaced outright.
    Opaque,
    /// Its symbol drawn over the cell under it, whose style its own patches.
    DrawnOver,
    /// The symbol under it kept, restyled by its style.
    Restyled,
}

/// One cell of a [`ScenePicture`]. A cell without a symbol that is neither transparent nor
/// restyled continues the wide symbol to its left.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PictureCell {
    pub symbol: Option<SceneSymbol>,
    pub style: RenderStyle,
    pub cover: PictureCover,
}

impl PictureCell {
    /// A cell the picture never wrote.
    #[must_use]
    pub const fn transparent() -> Self {
        Self {
            symbol: None,
            style: RenderStyle::new(),
            cover: PictureCover::Transparent,
        }
    }
}

/// A picture's cells in its local coordinates: what a presenter draws through a
/// [`PictureDraw`]'s projection.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ScenePicture {
    /// The picture's bounds in its local cells.
    pub bounds: ExtensionRect,
    /// Row-major, `bounds.w * bounds.h` cells.
    pub cells: Vec<PictureCell>,
    /// What a receiver decoded from these cells, kept with them (never encoded).
    #[serde(skip)]
    pub decoded: DecodedPicture,
}

impl ScenePicture {
    /// `cells` (row-major) over `bounds`.
    #[must_use]
    pub fn new(bounds: ExtensionRect, cells: Vec<PictureCell>) -> Self {
        Self {
            bounds,
            cells,
            decoded: DecodedPicture::default(),
        }
    }

    /// The cell at local `(x, y)`.
    #[must_use]
    pub fn get(&self, x: u16, y: u16) -> Option<&PictureCell> {
        let column = x.checked_sub(self.bounds.x)?;
        let row = y.checked_sub(self.bounds.y)?;
        if column >= self.bounds.w || row >= self.bounds.h {
            return None;
        }
        self.cells
            .get(usize::from(row) * usize::from(self.bounds.w) + usize::from(column))
    }

    /// Whether it is within the bounds a receiver accepts and well formed.
    ///
    /// # Errors
    /// Why it is not.
    pub fn validate(&self) -> Result<(), PictureDrawError> {
        let cells = usize::from(self.bounds.w) * usize::from(self.bounds.h);
        if cells == 0 || cells > MAX_PICTURE_CELLS {
            return Err(PictureDrawError::PictureCells);
        }
        if self.cells.len() != cells {
            return Err(PictureDrawError::Malformed);
        }
        if self.bounds.x.checked_add(self.bounds.w).is_none()
            || self.bounds.y.checked_add(self.bounds.h).is_none()
        {
            return Err(PictureDrawError::Malformed);
        }
        Ok(())
    }
}

/// What a receiver decoded from a [`ScenePicture`], kept with it.
///
/// Decoding is done once per payload, for as long as the picture is kept. Not part of the
/// picture's value: it compares equal, hashes to nothing and is never encoded.
#[derive(Default)]
pub struct DecodedPicture(OnceLock<Arc<dyn Any + Send + Sync>>);

impl DecodedPicture {
    /// Whether anything was decoded yet.
    #[must_use]
    pub fn is_decoded(&self) -> bool {
        self.0.get().is_some()
    }

    /// What was decoded, as `T`, decoding it with `decode` the first time.
    pub fn get_or_init<T: Any + Send + Sync>(&self, decode: impl FnOnce() -> T) -> Option<&T> {
        self.0
            .get_or_init(|| Arc::new(decode()) as Arc<dyn Any + Send + Sync>)
            .downcast_ref()
    }
}

impl Clone for DecodedPicture {
    fn clone(&self) -> Self {
        let slot = OnceLock::new();
        if let Some(decoded) = self.0.get() {
            let _ = slot.set(Arc::clone(decoded));
        }
        Self(slot)
    }
}

impl std::fmt::Debug for DecodedPicture {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_tuple("DecodedPicture")
            .field(&self.0.get().is_some())
            .finish()
    }
}

impl PartialEq for DecodedPicture {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl Eq for DecodedPicture {}

impl std::hash::Hash for DecodedPicture {
    fn hash<H: std::hash::Hasher>(&self, _: &mut H) {}
}

/// A picture the presenter draws through a projection, over the surface's cells, which already
/// hold its fallback: a native presenter shows it at [`Self::shown`], every other presenter
/// shows the cells.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PictureDraw {
    /// The picture's content identity.
    pub id: PictureId,
    /// The picture's cells: carried with the first draw of [`Self::id`] in a stream (and in
    /// snapshots), absent from later ones, which name it by identity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub picture: Option<Arc<ScenePicture>>,
    /// The 3x3 projection (row-major) from the picture's local cells to surface cells, as the
    /// bits of each `f64`, exactly.
    pub matrix: [u64; 9],
    /// Surface cells where the draw shows, as row runs (height 1) sorted by row and column: the
    /// cells its fallback replaced outright and nothing painted over afterwards.
    pub shown: Vec<ExtensionRect>,
}

impl PictureDraw {
    /// The projection matrix as `f64`s.
    #[must_use]
    pub fn matrix(&self) -> [f64; 9] {
        self.matrix.map(f64::from_bits)
    }

    /// The bits of `matrix`, as [`Self::matrix`] carries them.
    #[must_use]
    pub fn matrix_bits(matrix: [f64; 9]) -> [u64; 9] {
        matrix.map(f64::to_bits)
    }

    /// This draw moved by `(dx, dy)` cells: its projection followed by the translation, and
    /// its shown cells moved. `None` when a shown cell leaves the cell coordinates.
    #[must_use]
    pub fn offset(&self, dx: i32, dy: i32) -> Option<Self> {
        let mut matrix = self.matrix();
        // Row by row: the x row gains dx times the w row, the y row dy times it.
        for column in 0..3 {
            let w = matrix[6 + column];
            matrix[column] = f64::from(dx).mul_add(w, matrix[column]);
            matrix[3 + column] = f64::from(dy).mul_add(w, matrix[3 + column]);
        }
        let moved = |value: u16, by: i32| u16::try_from(i32::from(value) + by).ok();
        let shown = self
            .shown
            .iter()
            .map(|run| {
                Some(ExtensionRect::new(
                    moved(run.x, dx)?,
                    moved(run.y, dy)?,
                    run.w,
                    run.h,
                ))
                .filter(|run| run.x.checked_add(run.w).is_some())
            })
            .collect::<Option<Vec<_>>>()?;
        Some(Self {
            id: self.id,
            picture: self.picture.clone(),
            matrix: Self::matrix_bits(matrix),
            shown,
        })
    }

    /// Whether it is within the bounds a receiver accepts and well formed (its picture
    /// included, when carried).
    ///
    /// # Errors
    /// Why it is not.
    pub fn validate(&self) -> Result<(), PictureDrawError> {
        if self.shown.len() > MAX_SHOWN_RUNS {
            return Err(PictureDrawError::ShownRuns);
        }
        if self.shown.iter().any(|run| run.h != 1 || run.w == 0)
            || self.shown.windows(2).any(|pair| {
                (pair[0].y, pair[0].x.saturating_add(pair[0].w)) > (pair[1].y, pair[1].x)
            })
            || self.matrix().iter().any(|value| !value.is_finite())
        {
            return Err(PictureDrawError::Malformed);
        }
        self.picture
            .as_deref()
            .map_or(Ok(()), ScenePicture::validate)
    }
}

// The picture is determined by its identity: draws compare (and hash) without it, so a draw
// that names its picture by identity equals the one that carried it.
impl PartialEq for PictureDraw {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id && self.matrix == other.matrix && self.shown == other.shown
    }
}

impl Eq for PictureDraw {}

impl std::hash::Hash for PictureDraw {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.id.hash(state);
        self.matrix.hash(state);
        self.shown.hash(state);
    }
}

/// The distinct pictures a publisher's draws hold.
///
/// It admits them within [`MAX_PUBLISHED_PICTURES`] and [`MAX_PUBLISHED_PICTURE_CELLS`]: a
/// producer leaves the rest to their fallback cells; a receiver refuses a publication whose
/// draws it cannot all admit.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct PictureBudget {
    pictures: BTreeSet<PictureId>,
    cells: usize,
}

impl PictureBudget {
    /// Admit `draw`: whether its picture is admitted already or still fits. A draw that names
    /// its picture without carrying it counts no cells.
    pub fn admit(&mut self, draw: &PictureDraw) -> bool {
        if self.pictures.contains(&draw.id) {
            return true;
        }
        let cells = draw
            .picture
            .as_ref()
            .map_or(0, |picture| picture.cells.len());
        let total = self.cells.saturating_add(cells);
        if self.pictures.len() >= MAX_PUBLISHED_PICTURES || total > MAX_PUBLISHED_PICTURE_CELLS {
            return false;
        }
        self.pictures.insert(draw.id);
        self.cells = total;
        true
    }

    /// The distinct pictures admitted.
    #[must_use]
    pub fn pictures(&self) -> usize {
        self.pictures.len()
    }

    /// Their cells together.
    #[must_use]
    pub const fn cells(&self) -> usize {
        self.cells
    }
}

/// Why a [`PictureDraw`] or [`ScenePicture`] is refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PictureDrawError {
    /// More than [`MAX_PICTURE_CELLS`] cells, or none.
    PictureCells,
    /// More than [`MAX_SHOWN_RUNS`] shown runs.
    ShownRuns,
    /// Cells that do not fill the bounds, bounds out of range, shown runs that are not sorted
    /// row runs, or a matrix that is not finite.
    Malformed,
}

impl std::fmt::Display for PictureDrawError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::PictureCells => "picture has too many cells",
            Self::ShownRuns => "picture draw has too many shown runs",
            Self::Malformed => "malformed picture draw",
        })
    }
}

impl std::error::Error for PictureDrawError {}

#[cfg(test)]
mod tests {
    use super::*;

    fn picture() -> ScenePicture {
        ScenePicture::new(
            ExtensionRect::new(0, 0, 2, 1),
            vec![
                PictureCell {
                    symbol: Some(SceneSymbol::Char('a')),
                    style: RenderStyle::new(),
                    cover: PictureCover::Opaque,
                },
                PictureCell::transparent(),
            ],
        )
    }

    fn draw(picture: Option<Arc<ScenePicture>>) -> PictureDraw {
        PictureDraw {
            id: PictureId([7; 32]),
            picture,
            matrix: PictureDraw::matrix_bits([2.0, 0.0, 1.5, 0.0, 2.0, 0.25, 0.0, 0.0, 1.0]),
            shown: vec![
                ExtensionRect::new(1, 0, 3, 1),
                ExtensionRect::new(1, 1, 3, 1),
            ],
        }
    }

    #[test]
    fn a_draw_equals_itself_with_or_without_its_cells() {
        let carried = draw(Some(Arc::new(picture())));
        let named = draw(None);
        assert_eq!(carried, named);
        let hash = |draw: &PictureDraw| {
            use std::hash::{Hash, Hasher};
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            draw.hash(&mut hasher);
            hasher.finish()
        };
        assert_eq!(hash(&carried), hash(&named));
    }

    #[test]
    fn the_matrix_round_trips_exactly_and_offsets_translate() {
        let draw = draw(None);
        let matrix = [2.0, 0.0, 1.5, 0.0, 2.0, 0.25, 0.0, 0.0, 1.0];
        assert_eq!(draw.matrix(), matrix);
        let moved = draw.offset(3, 4).unwrap();
        assert_eq!(
            moved.matrix(),
            [2.0, 0.0, 4.5, 0.0, 2.0, 4.25, 0.0, 0.0, 1.0]
        );
        assert_eq!(moved.shown[0], ExtensionRect::new(4, 4, 3, 1));
        assert!(draw.offset(i32::from(u16::MAX), 0).is_none());
        assert_eq!(moved.offset(-3, -4).unwrap().matrix(), draw.matrix());
        assert!(draw.offset(-2, 0).is_none());
    }

    #[test]
    fn validation_bounds_cells_runs_and_matrix() {
        assert_eq!(draw(Some(Arc::new(picture()))).validate(), Ok(()));
        let mut big = picture();
        big.bounds = ExtensionRect::new(0, 0, 257, 256);
        assert_eq!(big.validate(), Err(PictureDrawError::PictureCells));
        let mut short = picture();
        short.cells.pop();
        assert_eq!(short.validate(), Err(PictureDrawError::Malformed));
        let mut unsorted = draw(None);
        unsorted.shown.reverse();
        assert_eq!(unsorted.validate(), Err(PictureDrawError::Malformed));
        let mut infinite = draw(None);
        infinite.matrix[0] = f64::INFINITY.to_bits();
        assert_eq!(infinite.validate(), Err(PictureDrawError::Malformed));
        let mut many = draw(None);
        many.shown = (0..=u16::try_from(MAX_SHOWN_RUNS).unwrap())
            .map(|y| ExtensionRect::new(0, y, 1, 1))
            .collect();
        assert_eq!(many.validate(), Err(PictureDrawError::ShownRuns));
    }

    #[test]
    fn the_budget_admits_distinct_pictures_within_their_bounds() {
        let sized = |id: u16, w: u16, h: u16| {
            let mut bytes = [0; 32];
            bytes[..2].copy_from_slice(&id.to_le_bytes());
            PictureDraw {
                id: PictureId(bytes),
                picture: Some(Arc::new(ScenePicture::new(
                    ExtensionRect::new(0, 0, w, h),
                    vec![PictureCell::transparent(); usize::from(w) * usize::from(h)],
                ))),
                ..draw(None)
            }
        };
        let mut budget = PictureBudget::default();
        // A picture admitted already is admitted again for free.
        assert!(budget.admit(&sized(0, 256, 256)));
        assert!(budget.admit(&sized(0, 256, 256)));
        for id in 1..4 {
            assert!(budget.admit(&sized(id, 256, 256)));
        }
        assert_eq!(budget.cells(), MAX_PUBLISHED_PICTURE_CELLS);
        assert!(!budget.admit(&sized(4, 1, 1)), "past the cells");
        assert!(budget.admit(&sized(2, 256, 256)));
        let mut budget = PictureBudget::default();
        for id in 0..u16::try_from(MAX_PUBLISHED_PICTURES).unwrap() {
            assert!(budget.admit(&sized(id, 1, 1)));
        }
        assert!(!budget.admit(&sized(999, 1, 1)), "past the pictures");
        assert_eq!(budget.pictures(), MAX_PUBLISHED_PICTURES);
    }

    #[test]
    fn decoded_values_are_kept_with_the_picture_and_not_encoded() {
        let picture = picture();
        assert_eq!(picture.decoded.get_or_init(|| 5_u32), Some(&5));
        assert_eq!(picture.decoded.get_or_init(|| 6_u32), Some(&5));
        let json = serde_json::to_string(&picture).unwrap();
        assert!(!json.contains("decoded"));
        let back: ScenePicture = serde_json::from_str(&json).unwrap();
        assert_eq!(back, picture);
    }
}
