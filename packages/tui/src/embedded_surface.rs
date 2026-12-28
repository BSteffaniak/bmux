//! Bounded inert raster embedding in the ordinary component/paint lifecycle.
//!
//! These snapshots are derived output, not a second scene authority. The caller
//! supplies retained native cells and reconciled images, and publishes the exact
//! layout used for painting only after successful presentation. No input routing,
//! focus policy, transport, or application state is owned here.

use std::hash::{Hash, Hasher};
use std::sync::{Arc, OnceLock};

use crate::buffer::Buffer;
use crate::component::{
    Component, ComponentRevision, Constraints, EventCx, LayoutCx, LayoutId, LayoutNode, LogicalSize,
};
use crate::event::{Event, EventOutcome};
use crate::geometry::Rect;
use crate::image::{ImageContribution, ImageLifecycle, ImagePayload};
use crate::image_scene::ImageScene;
use crate::paint::{LocalRect, PaintCx};
use crate::picture::{Picture, PictureBudget, PictureRecording};
use crate::style::Style;

/// Caller-owned authority and version of an immutable raster projection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SurfaceIdentity {
    pub owner: String,
    pub generation: u64,
    pub revision: u64,
}

/// Limits checked before accepting a retained projection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SurfaceLimits {
    pub max_cells: usize,
    pub max_bytes: usize,
}

/// Malformed raster data or an exceeded resource budget.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SurfaceError {
    Invalid,
    Limit,
}

/// Centered placement of a fixed raster, clipped rather than reflowed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SurfacePlacement {
    pub source_x: u16,
    pub source_y: u16,
    pub destination_x: u16,
    pub destination_y: u16,
    pub width: u16,
    pub height: u16,
}

impl SurfacePlacement {
    /// Center a source extent inside a viewport, clipping larger sources centrally.
    #[must_use]
    pub const fn centered(source_width: u16, source_height: u16, width: u16, height: u16) -> Self {
        Self {
            source_x: source_width.saturating_sub(width) / 2,
            source_y: source_height.saturating_sub(height) / 2,
            destination_x: width.saturating_sub(source_width) / 2,
            destination_y: height.saturating_sub(source_height) / 2,
            width: if source_width < width {
                source_width
            } else {
                width
            },
            height: if source_height < height {
                source_height
            } else {
                height
            },
        }
    }

    /// Map only visible local viewport cells to source cells.
    #[must_use]
    pub fn input_point(self, x: u16, y: u16) -> Option<(u16, u16)> {
        let x = x.checked_sub(self.destination_x)?;
        let y = y.checked_sub(self.destination_y)?;
        (x < self.width && y < self.height).then(|| (x + self.source_x, y + self.source_y))
    }
}

/// Source coordinates tagged with the snapshot the caller displayed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SurfaceInputPoint {
    pub identity: SurfaceIdentity,
    pub x: u16,
    pub y: u16,
}

/// Validated immutable output sharing native storage with its producer.
///
/// The first viewport paint that can use one records the surface's paint into a cells-only
/// [`Picture`] of its extent, charged to [`SurfaceLimits::max_bytes`] with the surface's own
/// bytes; later paints copy its cells where that is exact, and paint the surface otherwise.
#[derive(Clone, Debug)]
pub struct RetainedSurface {
    identity: SurfaceIdentity,
    cells: Arc<Buffer>,
    images: Arc<ImageScene>,
    /// What admission left of [`SurfaceLimits::max_bytes`] for the picture.
    picture_bytes: usize,
    /// The recording, once a paint asked for it: `None` when it did not fit `picture_bytes`.
    /// Shared by clones, like the cells.
    picture: Arc<OnceLock<Option<Picture>>>,
}

impl RetainedSurface {
    /// Retain an origin-zero raster and its complete reconciled image scene.
    ///
    /// PNG decode is bounded and performed at ingestion, never during painting.
    /// The buffers remain immutable behind shared handles; cloning a snapshot
    /// does not clone cell strings or image payloads.
    ///
    /// # Errors
    /// Returns [`SurfaceError::Invalid`] for malformed identity, cells, images,
    /// or PNG contents, and [`SurfaceError::Limit`] for resource admission failure.
    pub fn new(
        identity: SurfaceIdentity,
        cells: Arc<Buffer>,
        images: Arc<ImageScene>,
        limits: SurfaceLimits,
    ) -> Result<Self, SurfaceError> {
        if identity.owner.is_empty()
            || identity.owner.len() > 128
            || identity.owner.chars().any(char::is_control)
        {
            return Err(SurfaceError::Invalid);
        }
        validate_cells(&cells, limits)?;
        validate_images(&images, cells.area(), limits)?;
        let cell_bytes = cells.symbol_bytes();
        let bytes = images.placements().try_fold(cell_bytes, |total, image| {
            let payload = match &image.payload {
                ImagePayload::Png { bytes, .. } | ImagePayload::Pixels { bytes, .. } => bytes.len(),
            };
            total
                .checked_add(payload)
                .and_then(|value| value.checked_add(image.key.as_str().len()))
                .ok_or(SurfaceError::Limit)
        })?;
        if bytes > limits.max_bytes {
            return Err(SurfaceError::Limit);
        }
        Ok(Self {
            identity,
            cells,
            images,
            picture_bytes: limits.max_bytes - bytes,
            picture: Arc::new(OnceLock::new()),
        })
    }

    /// The recording viewport paints draw, recorded by the first call; `None` when it does not
    /// fit what admission left of the byte limit.
    fn picture(&self) -> Option<&Picture> {
        self.picture
            .get_or_init(|| {
                record(
                    &self.identity,
                    &self.cells,
                    &self.images,
                    self.picture_bytes,
                )
            })
            .as_ref()
    }

    #[must_use]
    pub const fn identity(&self) -> &SurfaceIdentity {
        &self.identity
    }

    #[must_use]
    pub const fn buffer(&self) -> &Arc<Buffer> {
        &self.cells
    }

    #[must_use]
    pub const fn images(&self) -> &Arc<ImageScene> {
        &self.images
    }

    /// Derive fixed-canvas placement for an already resolved viewport.
    #[must_use]
    pub fn placement(&self, width: u16, height: u16) -> SurfacePlacement {
        let area = self.cells.area();
        SurfacePlacement::centered(area.width, area.height, width, height)
    }

    /// Paint with the same scoped transform used by every other component.
    /// This does not publish interaction geometry or commit presentation.
    pub fn paint_viewport(
        &self,
        cx: &mut PaintCx<'_, '_>,
        width: u16,
        height: u16,
    ) -> SurfacePlacement {
        let placement = self.placement(width, height);
        self.paint_placement(cx, width, height, placement)
    }

    /// Paint an explicitly selected, bounded source viewport (for local panning).
    pub fn paint_placement(
        &self,
        cx: &mut PaintCx<'_, '_>,
        width: u16,
        height: u16,
        mut placement: SurfacePlacement,
    ) -> SurfacePlacement {
        let area = self.cells.area();
        placement.width = placement.width.min(width).min(area.width);
        placement.height = placement.height.min(height).min(area.height);
        placement.source_x = placement
            .source_x
            .min(area.width.saturating_sub(placement.width));
        placement.source_y = placement
            .source_y
            .min(area.height.saturating_sub(placement.height));
        placement.destination_x = placement
            .destination_x
            .min(width.saturating_sub(placement.width));
        placement.destination_y = placement
            .destination_y
            .min(height.saturating_sub(placement.height));
        // The viewport scope also bounds images when an ancestor has a larger clip.
        cx.with_child(0, 0, LocalRect::new(0, 0, width, height), |viewport| {
            viewport.declare_metadata_availability(
                LocalRect::new(0, 0, width, height),
                false,
                false,
            );
            viewport.fill(LocalRect::new(0, 0, width, height), " ", Style::new());
            let dx = i32::from(placement.destination_x) - i32::from(placement.source_x);
            let dy = i64::from(placement.destination_y) - i64::from(placement.source_y);
            // The recording inherited no style: under another, the surface paints itself.
            let drawn = viewport.inherited_style() == Style::new()
                && self
                    .picture()
                    .and_then(|picture| viewport.draw_picture_cells(picture, dx, dy))
                    .is_some();
            if !drawn {
                viewport.with_child(
                    dx,
                    dy,
                    LocalRect::new(0, 0, area.width, area.height),
                    |child| paint_surface(child, &self.identity, &self.cells, &self.images),
                );
            }
        });
        placement
    }
}

/// Record what a surface paints over its own extent ([`paint_surface`]) into a cells-only
/// picture (its cells, coverage and image contributions; the per-cell operations are not
/// kept), within `max_bytes`, or `None` when it does not fit.
///
/// The recording first refills the extent with the blank the viewport was just filled with: no
/// cell changes and no reported span grows, but every cell becomes opaque, so the picture
/// replays as a copy of its cells.
fn record(
    identity: &SurfaceIdentity,
    cells: &Buffer,
    images: &ImageScene,
    max_bytes: usize,
) -> Option<Picture> {
    let area = cells.area();
    let count = cells.cells().len();
    // Admission already bounded the cells and images; this budget is exactly what they record.
    let budget = PictureBudget {
        max_cells: count,
        max_operations: count + images.placements().len() + 1,
        max_bytes,
    };
    let extent = LocalRect::new(0, 0, area.width, area.height);
    PictureRecording::new(Rect::new(0, 0, area.width, area.height))
        .budget(budget)
        .cells_only()
        .record(|child| {
            child.fill(extent, " ", Style::new());
            paint_surface(child, identity, cells, images);
        })
        .ok()
}

/// Paint a surface over its own extent: its cells drawn over what is there, and its images as
/// frame-scoped contributions under keys namespaced by its owner and generation.
fn paint_surface(
    child: &mut PaintCx<'_, '_>,
    identity: &SurfaceIdentity,
    cells: &Buffer,
    images: &ImageScene,
) {
    let area = cells.area();
    for (index, cell) in cells.cells().iter().enumerate() {
        if cell.is_wide_continuation() {
            continue;
        }
        let x = u16::try_from(index % usize::from(area.width)).unwrap_or(0);
        let y = u16::try_from(index / usize::from(area.width)).unwrap_or(0);
        // PaintCx owns atomic wide-glyph clipping.
        child.set_cell(i32::from(x), i64::from(y), cell.symbol.as_str(), cell.style);
    }
    for image in images.placements() {
        let mut image = image.clone();
        // Length-prefix the owner so namespace boundaries cannot collide.
        image.key = image.key.renamed(format!(
            "{}:{}:{}:{}",
            identity.owner.len(),
            identity.owner,
            identity.generation,
            image.key.as_str(),
        ));
        // The snapshot contains the complete reconciled scene. Its host
        // contribution is frame-scoped so removing the embedding removes it.
        image.lifecycle = ImageLifecycle::Frame;
        // They come in the order they are drawn: a layer above the text is not to lift them over
        // images of the surface around this one.
        image.z = image.z.min(0);
        child.push_image(ImageContribution::Present(image));
    }
}

/// A borrowed inert raster component; application input transport stays outside.
pub struct EmbeddedSurface<'a> {
    surface: &'a RetainedSurface,
}

impl<'a> EmbeddedSurface<'a> {
    #[must_use]
    pub const fn new(surface: &'a RetainedSurface) -> Self {
        Self { surface }
    }

    fn id(&self) -> LayoutId {
        let identity = self.surface.identity();
        // Version-tagging rejects layout from a different retained snapshot.
        LayoutId::new(format!(
            "embedded/{}:{}/{}/{}",
            identity.owner.len(),
            identity.owner,
            identity.generation,
            identity.revision
        ))
    }

    /// The caller must pass its last successfully displayed layout, not a pending resize.
    #[must_use]
    pub fn placement(&self, committed: &LayoutNode) -> Option<SurfacePlacement> {
        if committed.id != self.id() {
            return None;
        }
        Some(self.surface.placement(
            u16::try_from(committed.size.width).ok()?,
            u16::try_from(committed.size.height).ok()?,
        ))
    }

    /// Translate local coordinates without creating a parallel hit/focus map.
    #[must_use]
    pub fn input_point(&self, committed: &LayoutNode, x: u16, y: u16) -> Option<SurfaceInputPoint> {
        let (x, y) = self.placement(committed)?.input_point(x, y)?;
        Some(SurfaceInputPoint {
            identity: self.surface.identity.clone(),
            x,
            y,
        })
    }
}

impl Component for EmbeddedSurface<'_> {
    fn layout(&self, constraints: Constraints, _cx: &mut LayoutCx) -> LayoutNode {
        let area = self.surface.cells.area();
        LayoutNode::leaf(
            self.id(),
            constraints.constrain(LogicalSize::new(
                u64::from(area.width),
                u64::from(area.height),
            )),
        )
    }

    fn paint(&self, layout: &LayoutNode, cx: &mut PaintCx<'_, '_>) {
        if self.placement(layout).is_none() {
            return;
        }
        let (Ok(width), Ok(height)) = (
            u16::try_from(layout.size.width),
            u16::try_from(layout.size.height),
        ) else {
            return;
        };
        self.surface.paint_viewport(cx, width, height);
    }

    fn event(&self, _event: &Event, _layout: &LayoutNode, _cx: &mut EventCx<'_>) -> EventOutcome {
        EventOutcome::Ignored
    }

    fn revision(&self) -> ComponentRevision {
        let area = self.surface.cells.area();
        // Match native components' deterministic per-process revision hashing.
        // Equal dimensions/revisions from a replacement owner or generation must
        // invalidate both layout retention and paint retention.
        let mut layout = std::collections::hash_map::DefaultHasher::new();
        self.surface.identity.owner.hash(&mut layout);
        self.surface.identity.generation.hash(&mut layout);
        area.width.hash(&mut layout);
        area.height.hash(&mut layout);
        let layout_revision = layout.finish();
        let mut paint = std::collections::hash_map::DefaultHasher::new();
        layout_revision.hash(&mut paint);
        self.surface.identity.revision.hash(&mut paint);
        ComponentRevision::new(layout_revision, paint.finish())
    }
}

/// Validate a zero-origin cell projection before consuming decoded transport data.
///
/// # Errors
/// Rejects malformed graphemes, wide-cell topology, geometry, or cell budgets.
pub fn validate_cells(buffer: &Buffer, limits: SurfaceLimits) -> Result<(), SurfaceError> {
    let area = buffer.area();
    let count = usize::from(area.width) * usize::from(area.height);
    if area.x != 0
        || area.y != 0
        || count == 0
        || count > limits.max_cells
        || buffer.cells().len() != count
    {
        return Err(SurfaceError::Limit);
    }
    for row in buffer.cells().chunks_exact(usize::from(area.width)) {
        for (index, cell) in row.iter().enumerate() {
            if cell.symbol.len() > 64 || cell.symbol.chars().any(char::is_control) {
                return Err(SurfaceError::Invalid);
            }
            if cell.is_wide_continuation() {
                if cell.width() != 0
                    || !cell.symbol.is_empty()
                    || index == 0
                    || !row.at(index - 1).is_wide_leader()
                    || cell.style != row.at(index - 1).style
                {
                    return Err(SurfaceError::Invalid);
                }
            } else if bmux_unicode_segmentation::graphemes(cell.symbol.as_str()).count() != 1
                || bmux_cell_geometry::grapheme_width(cell.symbol.as_str())
                    != usize::from(cell.width())
                || !(1..=2).contains(&cell.width())
                || (cell.width() == 2
                    && row
                        .get(index + 1)
                        .is_none_or(|next| !next.is_wide_continuation()))
            {
                return Err(SurfaceError::Invalid);
            }
        }
    }
    Ok(())
}

fn validate_images(
    scene: &ImageScene,
    area: Rect,
    limits: SurfaceLimits,
) -> Result<(), SurfaceError> {
    if scene.placements().len() > limits.max_cells {
        return Err(SurfaceError::Limit);
    }
    let mut decoded_total = 0_usize;
    let mut encoded_total = 0_usize;
    for placement in scene.placements() {
        let key = placement.key.as_str();
        let within = |rect: Rect| {
            !rect.is_empty()
                && u32::from(rect.x) + u32::from(rect.width) <= u32::from(area.width)
                && u32::from(rect.y) + u32::from(rect.height) <= u32::from(area.height)
        };
        if key.is_empty()
            || key.len() > 128
            || key.chars().any(char::is_control)
            || !within(placement.destination)
            || !within(placement.clip)
            || placement
                .allocation
                .is_some_and(|bounds| !bounds.covers(placement.destination))
        {
            return Err(SurfaceError::Invalid);
        }
        let (bytes, width, height, channels) = match &placement.payload {
            ImagePayload::Png {
                bytes,
                width,
                height,
            } => (bytes, *width, *height, 4_usize),
            ImagePayload::Pixels {
                bytes,
                width,
                height,
                format,
            } => (bytes, *width, *height, format.bytes_per_pixel()),
        };
        if width == 0 || height == 0 || width > 4096 || height > 4096 {
            return Err(SurfaceError::Limit);
        }
        let decoded = usize::try_from(width)
            .map_err(|_| SurfaceError::Limit)?
            .checked_mul(usize::try_from(height).map_err(|_| SurfaceError::Limit)?)
            .and_then(|pixels| pixels.checked_mul(channels))
            .ok_or(SurfaceError::Limit)?;
        decoded_total = decoded_total
            .checked_add(decoded)
            .ok_or(SurfaceError::Limit)?;
        encoded_total = encoded_total
            .checked_add(bytes.len())
            .ok_or(SurfaceError::Limit)?;
        if decoded > 16 * 1024 * 1024
            || decoded_total > 32 * 1024 * 1024
            || encoded_total > limits.max_bytes
        {
            return Err(SurfaceError::Limit);
        }
        match &placement.payload {
            ImagePayload::Pixels { .. } if bytes.len() != decoded => {
                return Err(SurfaceError::Invalid);
            }
            ImagePayload::Png { .. } => {
                bmux_raster::validate_png(bytes, width, height, 32 * 1024 * 1024)
                    .map_err(|_| SurfaceError::Invalid)?;
            }
            ImagePayload::Pixels { .. } => {}
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::{RetainedSurface, SurfaceIdentity, SurfaceLimits, SurfacePlacement};
    use crate::buffer::Buffer;
    use crate::frame::Frame;
    use crate::geometry::{Point, Rect};
    use crate::image::{
        ImageContribution, ImageFit, ImageKey, ImageLifecycle, ImagePayload, ImagePixelFormat,
        ImagePlacement,
    };
    use crate::image_scene::ImageScene;
    use crate::paint::{LocalRect, PaintCx};
    use crate::picture::Picture;
    use crate::snapshot::{frame_snapshot, track_paint_over, track_writes};
    use crate::style::{Color, Modifier, Style};

    /// The viewport paint before surfaces were recorded into pictures, kept verbatim as the
    /// reference the picture must reproduce.
    fn legacy_paint_placement(
        surface: &RetainedSurface,
        cx: &mut PaintCx<'_, '_>,
        width: u16,
        height: u16,
        mut placement: SurfacePlacement,
    ) {
        let area = surface.cells.area();
        placement.width = placement.width.min(width).min(area.width);
        placement.height = placement.height.min(height).min(area.height);
        placement.source_x = placement
            .source_x
            .min(area.width.saturating_sub(placement.width));
        placement.source_y = placement
            .source_y
            .min(area.height.saturating_sub(placement.height));
        placement.destination_x = placement
            .destination_x
            .min(width.saturating_sub(placement.width));
        placement.destination_y = placement
            .destination_y
            .min(height.saturating_sub(placement.height));
        cx.with_child(0, 0, LocalRect::new(0, 0, width, height), |viewport| {
            viewport.declare_metadata_availability(
                LocalRect::new(0, 0, width, height),
                false,
                false,
            );
            viewport.fill(LocalRect::new(0, 0, width, height), " ", Style::new());
            let dx = i32::from(placement.destination_x) - i32::from(placement.source_x);
            let dy = i64::from(placement.destination_y) - i64::from(placement.source_y);
            viewport.with_child(
                dx,
                dy,
                LocalRect::new(0, 0, area.width, area.height),
                |child| {
                    for (index, cell) in surface.cells.cells().iter().enumerate() {
                        if cell.is_wide_continuation() {
                            continue;
                        }
                        let x = u16::try_from(index % usize::from(area.width)).unwrap_or(0);
                        let y = u16::try_from(index / usize::from(area.width)).unwrap_or(0);
                        child.set_cell(
                            i32::from(x),
                            i64::from(y),
                            cell.symbol.as_str(),
                            cell.style,
                        );
                    }
                    for image in surface.images.placements() {
                        let mut image = image.clone();
                        image.key = image.key.renamed(format!(
                            "{}:{}:{}:{}",
                            surface.identity.owner.len(),
                            surface.identity.owner,
                            surface.identity.generation,
                            image.key.as_str(),
                        ));
                        image.lifecycle = ImageLifecycle::Frame;
                        image.z = image.z.min(0);
                        child.push_image(ImageContribution::Present(image));
                    }
                },
            );
        });
    }

    fn surface(wide: bool) -> RetainedSurface {
        let mut cells = Buffer::empty(Rect::new(0, 0, 9, 4));
        for y in 0..4 {
            for x in 0..9 {
                let style = Style::new()
                    .fg(Color::Indexed(u8::try_from(16 + x * 4 + y).unwrap_or(0)))
                    .add_modifier(if x % 3 == 0 {
                        Modifier::BOLD
                    } else {
                        Modifier::EMPTY
                    });
                let symbol = char::from(b'a' + u8::try_from(x + y).unwrap_or(0)).to_string();
                cells.set_cell(Point::new(x, y), symbol, style);
            }
        }
        if wide {
            cells.set_cell(Point::new(3, 1), "界", Style::new().bg(Color::Red));
            cells.set_cell(Point::new(7, 2), "語", Style::new());
        }
        let mut images = ImageScene::default();
        images.reconcile(&[ImageContribution::Present(ImagePlacement {
            key: ImageKey::new("chart"),
            payload: ImagePayload::Pixels {
                bytes: vec![0; 4 * 2 * 4].into(),
                width: 4,
                height: 2,
                format: ImagePixelFormat::Rgba8,
            },
            destination: Rect::new(1, 1, 4, 2),
            fit: ImageFit::Stretch,
            allocation: None,
            clip: Rect::new(1, 1, 4, 2),
            lifecycle: ImageLifecycle::Persistent,
            z: 0,
        })]);
        RetainedSurface::new(
            SurfaceIdentity {
                owner: "sensor/front-room".into(),
                generation: 2,
                revision: 5,
            },
            Arc::new(cells),
            Arc::new(images),
            SurfaceLimits {
                max_cells: 100,
                max_bytes: 8192,
            },
        )
        .unwrap()
    }

    #[test]
    fn viewport_paints_from_the_picture_exactly_as_before() {
        let placements = |width: u16, height: u16| {
            [
                SurfacePlacement::centered(9, 4, width, height),
                SurfacePlacement {
                    source_x: 2,
                    source_y: 1,
                    destination_x: 0,
                    destination_y: 0,
                    width: 5,
                    height: 2,
                },
            ]
        };
        for wide in [false, true] {
            let surface = surface(wide);
            for (width, height) in [(12, 6), (6, 3), (9, 4)] {
                for placement in placements(width, height) {
                    for inherited in [Style::new(), Style::new().bg(Color::Blue)] {
                        for (offset, clip) in [
                            ((1, 1), Rect::new(0, 0, 16, 10)),
                            ((-2, -1), Rect::new(0, 0, 16, 10)),
                            ((2, 2), Rect::new(3, 0, 4, 10)),
                        ] {
                            for over in [false, true] {
                                let snapshot = |legacy: bool| {
                                    let mut buffer = Buffer::empty(Rect::new(0, 0, 16, 10));
                                    buffer.fill(
                                        Rect::new(0, 0, 16, 10),
                                        "·",
                                        Style::new().fg(Color::Green),
                                    );
                                    let mut frame = Frame::new(&mut buffer);
                                    if over {
                                        track_paint_over(&mut frame);
                                    } else {
                                        track_writes(&mut frame);
                                    }
                                    let mut cx = PaintCx::new(&mut frame);
                                    cx.with_style(inherited, |cx| {
                                        cx.with_child(
                                            offset.0,
                                            offset.1,
                                            LocalRect::terminal(clip),
                                            |cx| {
                                                if legacy {
                                                    legacy_paint_placement(
                                                        &surface, cx, width, height, placement,
                                                    );
                                                } else {
                                                    surface.paint_placement(
                                                        cx, width, height, placement,
                                                    );
                                                }
                                            },
                                        );
                                    });
                                    frame_snapshot(&frame)
                                };
                                assert_eq!(
                                    snapshot(false),
                                    snapshot(true),
                                    "wide={wide} {width}x{height} {placement:?} \
                                     {inherited:?} {offset:?} {clip:?} over={over}"
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn narrow_surfaces_replay_as_a_copy_of_their_cells() {
        let narrow = surface(false);
        let picture = narrow.picture().expect("fits its limits");
        assert_eq!(picture.cell_replay_blocker(), None);
        assert_eq!(
            surface(true).picture().map(Picture::cell_replay_blocker),
            Some(Some(crate::picture::CellReplayBlocker::WideGrapheme))
        );
        // The paint is drawn from that picture: clones share it, and it was recorded once.
        let clone = narrow.clone();
        assert!(clone.picture().is_some_and(|other| other.same(picture)));
    }

    #[test]
    fn the_picture_keeps_cells_and_metadata_but_no_cell_operations() {
        let surface = surface(false);
        let picture = surface.picture().expect("fits its limits");
        // One image contribution; the fill and the 36 cells are in the copied raster only.
        assert_eq!(picture.operations(), 1);
        let cells = surface.cells.cells().len();
        assert!(
            picture.bytes() < cells * 24 + 1024,
            "{} bytes for {cells} cells",
            picture.bytes()
        );
        // A 100x100 surface: about 19 bytes per cell as charged (16 of them the cells), where a
        // full recording held about 84.
        let mut cells = Buffer::empty(Rect::new(0, 0, 100, 100));
        cells.fill(Rect::new(0, 0, 100, 100), "x", Style::new().fg(Color::Red));
        let large = RetainedSurface::new(
            SurfaceIdentity {
                owner: "sensor/large".into(),
                generation: 1,
                revision: 1,
            },
            Arc::new(cells),
            Arc::new(ImageScene::default()),
            SurfaceLimits {
                max_cells: 10_000,
                max_bytes: 1 << 20,
            },
        )
        .unwrap();
        let bytes = large.picture().map_or(usize::MAX, Picture::bytes);
        assert!(bytes <= 10_000 * 20, "{bytes} bytes for 10,000 cells");
    }

    #[test]
    fn a_picture_over_the_byte_limit_is_not_kept_and_the_surface_paints_itself() {
        // Admission charges the image payload and key (32 + 5 bytes); the 36-cell picture needs
        // more than the rest of this limit (about 650 bytes for its cells alone).
        let roomy = surface(false);
        let tight = RetainedSurface::new(
            roomy.identity,
            roomy.cells,
            roomy.images,
            SurfaceLimits {
                max_cells: 100,
                max_bytes: 256,
            },
        )
        .unwrap();
        assert!(tight.picture().is_none());
        let paint = |surface: &RetainedSurface, legacy: bool| {
            let mut buffer = Buffer::empty(Rect::new(0, 0, 12, 6));
            let mut frame = Frame::new(&mut buffer);
            track_writes(&mut frame);
            let mut cx = PaintCx::new(&mut frame);
            if legacy {
                legacy_paint_placement(
                    surface,
                    &mut cx,
                    12,
                    6,
                    SurfacePlacement::centered(9, 4, 12, 6),
                );
            } else {
                surface.paint_viewport(&mut cx, 12, 6);
            }
            frame_snapshot(&frame)
        };
        assert_eq!(paint(&tight, false), paint(&tight, true));
    }

    #[test]
    fn a_recording_frame_records_the_surface_paint_not_its_picture() {
        // A surface painted inside a picture being recorded paints itself, so the outer picture
        // replays through its operations like any paint.
        let surface = surface(false);
        let outer = crate::picture::PictureRecording::new(Rect::new(0, 0, 12, 6))
            .record(|cx| {
                surface.paint_viewport(cx, 12, 6);
            })
            .unwrap();
        assert!(outer.operations() > 36);
        crate::snapshot::check_picture_replay(
            "surface_in_picture",
            crate::geometry::Size::new(12, 6),
            |cx| {
                surface.paint_viewport(cx, 12, 6);
            },
        );
    }
}
