//! World surfaces drawn into the depth buffer: each surface's picture as a textured quad, so
//! components and solid geometry hide each other per pixel, with pointer input routed through
//! the depth buffer.

use std::collections::BTreeMap;

use bmux_tui::event::Event;
use bmux_tui::geometry::{Point, Rect};
use bmux_tui::paint::{LocalRect, PaintCx};
use bmux_tui::picture::Picture;

use super::frame::{FrameBuffer, PaintOptions};
use super::mesh::Shading;
use super::raster::Rasterizer;
use super::texture::{Texture, TextureMaterial, TextureOptions, TexturedQuad};
use super::view::{Environment, View};
use crate::world::{PlacedSurface, SurfaceId, World, WorldInput, WorldLayout, WorldRouting};

/// When a surface's cells are drawn as cells (text) instead of as pixels.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub enum TextMode {
    /// Always as pixels: two texels per cell, glyphs approximated by their ink.
    #[default]
    Off,
    /// As cells wherever the surface is seen nearly cell for cell: its front faces the camera,
    /// it crosses no clip plane and, at its corners, a local column and a local row each land
    /// within `tolerance` cells of one terminal column and one terminal row. Its picture is
    /// then drawn through its projection (the cell resampler, as the world draws it) into the
    /// cells whose two pixels both show it in the depth buffer, so whatever hides any part of
    /// a cell keeps that cell as pixels. Cells drawn this way are not fogged.
    Legible {
        /// How far from one cell per cell a local column or row may land, in cells.
        tolerance: f64,
    },
}

impl TextMode {
    /// [`Self::Legible`] within a fifth of a cell.
    pub const LEGIBLE: Self = Self::Legible { tolerance: 0.2 };
}

/// How one surface is drawn into the depth buffer.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SurfaceStyle {
    /// How its cells become texels.
    pub texture: TextureOptions,
    /// How its quad is lit and tested (its `two_sided` is the surface's own).
    pub material: TextureMaterial,
    /// When its cells are drawn as text.
    pub text: TextMode,
}

impl SurfaceStyle {
    /// Opaque, unlit, as pixels.
    pub const DEFAULT: Self = Self {
        texture: TextureOptions::DEFAULT,
        material: TextureMaterial::DEFAULT,
        text: TextMode::Off,
    };

    /// Return this style lit by the scene's light (`Flat`) or not (`Unlit`).
    #[must_use]
    pub const fn shading(mut self, shading: Shading) -> Self {
        self.material.shading = shading;
        self
    }

    /// Return this style glowing by `emissive` when lit.
    #[must_use]
    pub const fn emissive(mut self, emissive: f64) -> Self {
        self.material.emissive = emissive;
        self
    }

    /// Return this style with cells on the default background see-through (or not).
    #[must_use]
    pub const fn transparent_background(mut self, transparent: bool) -> Self {
        self.texture.transparent_background = transparent;
        self
    }

    /// Return this style drawing cells as text by `text`.
    #[must_use]
    pub const fn text(mut self, text: TextMode) -> Self {
        self.text = text;
        self
    }
}

impl Default for SurfaceStyle {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// What [`SurfaceRaster`] did in its last [`SurfaceRaster::draw`] and
/// [`SurfaceRaster::paint`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SurfaceRasterStats {
    /// Surfaces drawn as textured quads.
    pub surfaces: u64,
    /// Textures rasterized from a new picture.
    pub textures_built: u64,
    /// Textures reused because their surface's picture was the same recording.
    pub textures_reused: u64,
    /// Cells drawn as text.
    pub text_cells: u64,
}

/// A surface's texture and the picture it was made from.
#[derive(Debug, Clone)]
struct Entry {
    picture: Picture,
    options: TextureOptions,
    texture: Texture,
    /// The surface's tag in the last draw (its position in the layout's painter's order, plus
    /// one), or `0` when it was not drawn.
    tag: u32,
}

/// Caller-owned state that draws a [`World`]'s surfaces into a [`FrameBuffer`].
///
/// Instead of over the terminal, each surface's picture becomes a texture on its quad,
/// depth-tested against the meshes drawn with it, so a building hides a billboard and a
/// billboard hides a car, per pixel.
///
/// A frame, in a paint whose coordinates are those the layout's viewport is in:
///
/// 1. [`World::layout`] with the camera, and [`View::new`] with the same camera, the
///    viewport's size and the world's cell aspect;
/// 2. [`Rasterizer::begin`], then the meshes ([`Rasterizer::draw`]);
/// 3. [`Self::draw`]: each drawn surface's picture is recorded through the frame's picture
///    cache exactly as [`World::paint`] records it (under the same identity, so once per
///    content revision when the surface declares one), rasterized into a texture only when the
///    recording is not the one its texture was made from, and drawn as a textured quad tagged
///    with its position in the layout;
/// 4. [`Rasterizer::finish`] (fog), then [`Self::paint`]: the buffer as cells at the viewport,
///    then, for surfaces in [`TextMode::Legible`], their cells as text where they show
///    unhidden.
///
/// Input goes through [`Self::route`] (a [`WorldInput`] picking with [`Self::surface_at`]):
/// the surface a cell's pixels show in the depth buffer takes the event, localized through its
/// mapping exactly as [`WorldInput::route`] localizes it; a cell where a mesh hides the surface
/// routes nothing.
///
/// A picture cache that verifies (the default in debug builds) records every surface every
/// frame, so every texture is rebuilt every frame there; without a cache lent to the frame,
/// too.
///
/// Painter's layers ([`crate::world::Surface::layer`]) do not apply: the depth buffer orders
/// everything.
#[derive(Debug, Clone, Default)]
pub struct SurfaceRaster {
    entries: BTreeMap<SurfaceId, Entry>,
    style: SurfaceStyle,
    styles: BTreeMap<SurfaceId, SurfaceStyle>,
    stats: SurfaceRasterStats,
}

impl SurfaceRaster {
    /// No textures yet; every surface in [`SurfaceStyle::DEFAULT`].
    #[must_use]
    pub const fn new() -> Self {
        Self {
            entries: BTreeMap::new(),
            style: SurfaceStyle::DEFAULT,
            styles: BTreeMap::new(),
            stats: SurfaceRasterStats {
                surfaces: 0,
                textures_built: 0,
                textures_reused: 0,
                text_cells: 0,
            },
        }
    }

    /// Return this raster drawing every surface without a style of its own in `style`.
    #[must_use]
    pub const fn with_style(mut self, style: SurfaceStyle) -> Self {
        self.style = style;
        self
    }

    /// Draw surface `id` in `style` (`None`: the default style again).
    pub fn set_style(&mut self, id: SurfaceId, style: Option<SurfaceStyle>) {
        match style {
            Some(style) => {
                self.styles.insert(id, style);
            }
            None => {
                self.styles.remove(&id);
            }
        }
    }

    /// The style surface `id` is drawn in.
    #[must_use]
    pub fn style(&self, id: SurfaceId) -> SurfaceStyle {
        self.styles.get(&id).copied().unwrap_or(self.style)
    }

    /// What the last draw and paint did.
    #[must_use]
    pub const fn stats(&self) -> SurfaceRasterStats {
        self.stats
    }

    /// Draw every surface `layout` places (this world's [`World::layout`], made with the
    /// camera `view` was) into `frame`, as textured quads tagged with their position in the
    /// layout plus one; see the [type docs](Self). Textures of surfaces no longer drawn are
    /// dropped.
    #[allow(clippy::too_many_arguments)] // A frame's paint, scene and world.
    pub fn draw(
        &mut self,
        cx: &mut PaintCx<'_, '_>,
        raster: &mut Rasterizer,
        frame: &mut FrameBuffer,
        view: &View,
        environment: &Environment,
        world: &World<'_>,
        layout: &WorldLayout,
    ) {
        self.stats = SurfaceRasterStats::default();
        for entry in self.entries.values_mut() {
            entry.tag = 0;
        }
        for (index, placed) in layout.placed().iter().enumerate() {
            let Ok(tag) = u32::try_from(index + 1) else {
                break;
            };
            let Ok(Some(picture)) = world.record_surface(cx, placed) else {
                continue;
            };
            let Some(surface) = world.placed_surface(placed) else {
                continue;
            };
            let style = self.style(placed.id);
            let entry = match self.entries.get_mut(&placed.id) {
                Some(entry) if entry.picture.same(&picture) && entry.options == style.texture => {
                    self.stats.textures_reused += 1;
                    entry
                }
                Some(entry) => {
                    entry.texture.rasterize_picture(&picture, &style.texture);
                    entry.picture = picture;
                    entry.options = style.texture;
                    self.stats.textures_built += 1;
                    entry
                }
                None => {
                    self.stats.textures_built += 1;
                    self.entries.entry(placed.id).or_insert(Entry {
                        texture: Texture::from_picture(&picture, &style.texture),
                        picture,
                        options: style.texture,
                        tag: 0,
                    })
                }
            };
            entry.tag = tag;
            let quad = TexturedQuad::placed(surface.placement(), surface.size(), world.aspect());
            let material = style.material.two_sided(surface.two_sided);
            raster.draw_textured(
                frame,
                view,
                environment,
                &quad,
                &entry.texture,
                &material,
                tag,
            );
            self.stats.surfaces += 1;
        }
        self.entries.retain(|_, entry| entry.tag != 0);
    }

    /// Paint `frame` (drawn by [`Self::draw`] with `layout`) as cells at the layout's
    /// viewport, in coordinates those of the viewport, then the cells of every surface in
    /// [`TextMode::Legible`] seen nearly cell for cell, as text, where both of a cell's pixels
    /// show that surface.
    pub fn paint(
        &mut self,
        cx: &mut PaintCx<'_, '_>,
        frame: &FrameBuffer,
        layout: &WorldLayout,
        options: &PaintOptions,
    ) {
        let viewport = layout.viewport();
        frame.paint(cx, i32::from(viewport.x), i64::from(viewport.y), options);
        let mut text_cells = 0;
        for placed in layout.placed() {
            let Some(entry) = self.entries.get(&placed.id) else {
                continue;
            };
            let TextMode::Legible { tolerance } = self.style(placed.id).text else {
                continue;
            };
            if entry.tag == 0 || !legible(placed, tolerance) {
                continue;
            }
            let viewport_area =
                LocalRect::terminal(Rect::new(0, 0, viewport.width, viewport.height));
            let projection = *placed.view.projection();
            let options = bmux_tui::resample::ResampleOptions::DEFAULT;
            let visible = placed.draws.first().map_or(
                Rect::new(0, 0, 0, 0),
                bmux_tui::resample::PictureMapping::visible,
            );
            cx.with_child(
                i32::from(viewport.x),
                i64::from(viewport.y),
                viewport_area,
                |cx| {
                    for y in visible.y..visible.bottom() {
                        let row = y - viewport.y;
                        let mut x = visible.x;
                        while x < visible.right() {
                            let shows = |x: u16| owns(frame, entry.tag, x - viewport.x, row);
                            if !shows(x) {
                                x += 1;
                                continue;
                            }
                            let start = x;
                            while x < visible.right() && shows(x) {
                                x += 1;
                            }
                            text_cells += u64::from(x - start);
                            let run = Rect::new(start - viewport.x, row, x - start, 1);
                            cx.with_child(0, 0, LocalRect::terminal(run), |cx| {
                                // In range by construction: the projection lands in the viewport.
                                let _ =
                                    cx.draw_picture_resampled(&entry.picture, &projection, options);
                            });
                        }
                    }
                },
            );
        }
        self.stats.text_cells = text_cells;
    }

    /// The drawn surface terminal cell `point` shows in `frame` (drawn by [`Self::draw`] with
    /// `layout`, painted at its viewport), with the local cell it shows there: the surface
    /// whose quad wrote the cell's upper pixel, else its lower one, when that surface's mapping
    /// takes the cell ([`PlacedSurface::to_local`]). `None` where a mesh or the sky shows.
    #[must_use]
    pub fn surface_at<'l>(
        layout: &'l WorldLayout,
        frame: &FrameBuffer,
        point: Point,
    ) -> Option<(&'l PlacedSurface, Point)> {
        let viewport = layout.viewport();
        if !viewport.contains(point) {
            return None;
        }
        let (x, row) = (point.x - viewport.x, point.y - viewport.y);
        let upper = row.checked_mul(2)?;
        let mut tags = [frame.tag(x, upper)?, frame.tag(x, upper + 1)?];
        if tags[0] == tags[1] {
            tags[1] = 0;
        }
        tags.into_iter().filter(|tag| *tag != 0).find_map(|tag| {
            let index = usize::try_from(tag - 1).ok()?;
            let placed = layout.placed().get(index)?;
            placed.to_local(point).map(|local| (placed, local))
        })
    }

    /// Route `event` through `input` to the surface it is for, picking with
    /// [`Self::surface_at`] in `frame` (drawn with `layout`) instead of the painter's order:
    /// presses, moves and the wheel reach the surface shown in the depth buffer; drags and
    /// releases follow a capture; keys go to the focused surface (see [`WorldInput`]).
    pub fn route(
        input: &mut WorldInput,
        event: &Event,
        world: &World<'_>,
        layout: &WorldLayout,
        frame: &FrameBuffer,
    ) -> WorldRouting {
        input.route_with(event, world, layout, |point| {
            Self::surface_at(layout, frame, point)
        })
    }
}

/// Whether both pixels of viewport-local cell `(x, row)` were written by the quad tagged `tag`.
fn owns(frame: &FrameBuffer, tag: u32, x: u16, row: u16) -> bool {
    let Some(upper) = row.checked_mul(2) else {
        return false;
    };
    frame.tag(x, upper) == Some(tag) && frame.tag(x, upper + 1) == Some(tag)
}

/// Whether `placed` is seen nearly cell for cell (see [`TextMode::Legible`]).
fn legible(placed: &PlacedSurface, tolerance: f64) -> bool {
    let view = &placed.view;
    if !view.front_facing() || view.crosses_clip_planes() || tolerance.is_nan() || tolerance < 0.0 {
        return false;
    }
    let projection = view.projection();
    let size = view.size();
    let (w, h) = (f64::from(size.width), f64::from(size.height));
    [
        [0.0, 0.0],
        [w - 1.0, 0.0],
        [w - 1.0, h - 1.0],
        [0.0, h - 1.0],
    ]
    .into_iter()
    .all(|[u, v]| {
        let (Some(origin), Some(across), Some(down)) = (
            projection.project([u, v]),
            projection.project([u + 1.0, v]),
            projection.project([u, v + 1.0]),
        ) else {
            return false;
        };
        let near = |value: f64, expected: f64| (value - expected).abs() <= tolerance;
        near(across[0] - origin[0], 1.0)
            && near(across[1] - origin[1], 0.0)
            && near(down[0] - origin[0], 0.0)
            && near(down[1] - origin[1], 1.0)
    })
}
