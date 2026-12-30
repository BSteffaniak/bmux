//! Native picture draws: the CPU side of drawing each `NativePicture` of a prepared frame as
//! one perspective-correct textured quad.
//!
//! The renderer draws the cell grid as always (it holds every draw's resampled fallback), then
//! each native picture in paint order: the picture's cells rendered into a texture at the
//! window's cell metrics, sampled through the draw's projection. Geometry is the draw's shown
//! cells (`visible()` minus `hidden()`, as frame-pixel row runs, clipped exactly like every
//! other quad); the fragment shader maps each pixel centre back into the texture through the
//! inverse homography (`uv_map`), so texture coordinates are perspective correct per pixel and
//! pixels outside the picture or behind a projective horizon draw nothing: the cell under them
//! shows, which along the draw's edges is what lies under the picture (the frame's cell, or the
//! draw's underlay where its fallback replaced that cell), and the picture's edge is
//! antialiased over it. Textures are mipmapped (trilinear minification) and rendered at a
//! power of two over the window's cell size where the draw magnifies them, so text stays sharp
//! up close and unaliased far away. Everything here is pure and tested without a GPU.
use bmux_tui::{
    geometry::Rect,
    image::ImageKey,
    native_picture::{NativePicture, NativeProjections, PictureCapabilities, PicturePath},
    presentation::PreparedPresentation,
};

/// What bterm's renderer draws besides cells: every projected picture, perspective included,
/// through a homography on the GPU. No pixel fallback is needed.
pub const PICTURE_CAPABILITIES: PictureCapabilities =
    PictureCapabilities::native(NativeProjections::Projective);

/// The longest side of a picture texture, in pixels.
pub(crate) const MAX_TEXTURE_SIDE: u32 = 4096;
/// The largest single picture texture, in bytes (RGBA, its mip chain included).
pub(crate) const MAX_TEXTURE_BYTES: u64 = 32 * 1024 * 1024;
/// The most native draws one frame draws; later ones keep their fallback cells.
pub(crate) const MAX_DRAWS: usize = 256;
/// The most shown runs one frame draws over all native draws.
pub(crate) const MAX_RUNS: usize = 65_536;

/// One native draw as the GPU draws it.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct NativeQuad {
    /// Disjoint frame-pixel rectangles where the draw shows: its shown cells, row by row.
    pub runs: Vec<[f32; 4]>,
    /// Frame pixel (centre) to texture coordinate, homogeneous: `q = c0 * x + c1 * y + c2`,
    /// `uv = q.xy / q.z`, in front of the horizon where `q.z > 0`. Columns of a 3x3 matrix
    /// padded to `vec4`; the padding of the first two holds the picture's extent in texture
    /// coordinates (`c0.w`, `c1.w`), past which the texture holds no picture, and that of the
    /// last is 1 where the picture ends on cell borders ([`fills_cells`]).
    pub uv_map: [[f32; 4]; 3],
    /// The texture's size in pixels.
    pub texture: [u32; 2],
    /// Pixels per picture cell in the texture: the window's cell size times `scale`.
    pub texture_cell: [f32; 2],
    /// How many times the window's cell size the texture is rendered at (a power of two, at
    /// least one): more where the draw magnifies the picture, so it stays sharp.
    pub scale: f32,
}

/// The most a texture is rendered over the window's cell size, for a magnified draw.
pub(crate) const MAX_TEXTURE_SCALE: f32 = 4.0;
/// How far a draw magnifies its picture (on-screen pixels per texture pixel) before its
/// texture is rendered at the next power of two: a little magnification stays at the scale
/// below, so a draw breathing around one does not re-render.
pub(crate) const MAGNIFICATION_SLACK: f64 = 1.25;

/// How many on-screen cells one picture cell spans at most along either axis where `draw`
/// shows: the projection's Jacobian at the corners and centre of the visible part of the
/// picture's bounds (the largest column of each), at least zero.
pub(crate) fn magnification(draw: &NativePicture) -> f64 {
    let projection = draw.mapping().terminal_projection();
    let bounds = draw.picture().bounds();
    let visible = draw.visible();
    let (left, top) = (f64::from(bounds.x), f64::from(bounds.y));
    let (right, bottom) = (f64::from(bounds.right()), f64::from(bounds.bottom()));
    // The visible cells' corners mapped back, clamped into the bounds: the part of the picture
    // that can show. A perspective draw's near corner may lie far off screen.
    let mut samples = Vec::with_capacity(5);
    for [x, y] in [
        [visible.x, visible.y],
        [visible.right(), visible.y],
        [visible.x, visible.bottom()],
        [visible.right(), visible.bottom()],
    ] {
        if let Some([lx, ly]) = draw.mapping().local_point([f64::from(x), f64::from(y)]) {
            samples.push([lx.clamp(left, right), ly.clamp(top, bottom)]);
        }
    }
    samples.push([(left + right) / 2.0, (top + bottom) / 2.0]);
    let mut most: f64 = 0.0;
    for [x, y] in samples {
        let (Some(at), Some(across), Some(down)) = (
            projection.project([x, y]),
            projection.project([x + 1e-3, y]),
            projection.project([x, y + 1e-3]),
        ) else {
            continue;
        };
        let column = ((across[0] - at[0]).hypot(across[1] - at[1])) / 1e-3;
        let row = ((down[0] - at[0]).hypot(down[1] - at[1])) / 1e-3;
        if column.is_finite() && row.is_finite() {
            most = most.max(column).max(row);
        }
    }
    most
}

/// The scale a texture of `draw` is rendered at, over cells of `cell` pixels: the smallest
/// power of two (at most [`MAX_TEXTURE_SCALE`]) at which the draw magnifies the texture by no
/// more than [`MAGNIFICATION_SLACK`], halved while the texture would exceed the bounds of
/// [`texture_size`].
pub(crate) fn texture_scale(draw: &NativePicture, cell: [f32; 2]) -> f32 {
    let magnification = magnification(draw);
    let mut scale = 1.0_f32;
    while scale < MAX_TEXTURE_SCALE && magnification > f64::from(scale) * MAGNIFICATION_SLACK {
        scale *= 2.0;
    }
    let bounds = draw.picture().bounds();
    while scale > 1.0 && texture_size(bounds, [cell[0] * scale, cell[1] * scale]).is_none() {
        scale /= 2.0;
    }
    scale
}

/// How many mip levels a texture of `size` pixels has: down to one pixel along its longer
/// side.
pub(crate) fn mip_levels(size: [u32; 2]) -> u32 {
    32 - size[0].max(size[1]).max(1).leading_zeros()
}

/// The bytes a texture of `size` pixels holds (RGBA), with every level of its mip chain.
pub(crate) fn texture_bytes(size: [u32; 2]) -> u64 {
    let (mut width, mut height) = (u64::from(size[0].max(1)), u64::from(size[1].max(1)));
    let mut bytes = 0;
    for _ in 0..mip_levels(size) {
        bytes += width * height * 4;
        width = (width / 2).max(1);
        height = (height / 2).max(1);
    }
    bytes
}

/// The pixel size of a texture holding the cells of a picture with `bounds` at `cell` pixels
/// per cell, or `None` when it is empty or exceeds the bounds above.
pub(crate) fn texture_size(bounds: Rect, cell: [f32; 2]) -> Option<[u32; 2]> {
    let width = (f32::from(bounds.width) * cell[0]).ceil();
    let height = (f32::from(bounds.height) * cell[1]).ceil();
    let side = MAX_TEXTURE_SIDE as f32;
    if !(width >= 1.0 && height >= 1.0 && width <= side && height <= side) {
        return None;
    }
    let size = [width as u32, height as u32];
    (texture_bytes(size) <= MAX_TEXTURE_BYTES).then_some(size)
}

fn multiply(a: &[f64; 9], b: &[f64; 9]) -> [f64; 9] {
    let mut out = [0.0; 9];
    for row in 0..3 {
        for column in 0..3 {
            out[row * 3 + column] = (0..3).map(|k| a[row * 3 + k] * b[k * 3 + column]).sum();
        }
    }
    out
}

fn adjugate(m: &[f64; 9]) -> [f64; 9] {
    [
        m[4] * m[8] - m[5] * m[7],
        m[2] * m[7] - m[1] * m[8],
        m[1] * m[5] - m[2] * m[4],
        m[5] * m[6] - m[3] * m[8],
        m[0] * m[8] - m[2] * m[6],
        m[2] * m[3] - m[0] * m[5],
        m[3] * m[7] - m[4] * m[6],
        m[1] * m[6] - m[0] * m[7],
        m[0] * m[4] - m[1] * m[3],
    ]
}

/// The homography from frame pixels to texture coordinates for a draw whose projection
/// (local cells to frame cells, row-major) is `matrix`, of a picture with `bounds`, whose
/// texture is `texture` pixels at `cell` pixels per cell. `None` for a singular or non-finite
/// projection.
#[cfg(test)]
pub(crate) fn uv_map(
    matrix: [f64; 9],
    bounds: Rect,
    cell: [f32; 2],
    texture: [u32; 2],
) -> Option<[[f32; 4]; 3]> {
    uv_map_scaled(matrix, bounds, cell, cell, texture)
}

/// [`uv_map`] for a texture rendered at `texture_cell` pixels per cell, drawn into a frame of
/// `cell` pixels per cell.
pub(crate) fn uv_map_scaled(
    matrix: [f64; 9],
    bounds: Rect,
    cell: [f32; 2],
    texture_cell: [f32; 2],
    texture: [u32; 2],
) -> Option<[[f32; 4]; 3]> {
    let det = matrix[0] * (matrix[4] * matrix[8] - matrix[5] * matrix[7])
        - matrix[1] * (matrix[3] * matrix[8] - matrix[5] * matrix[6])
        + matrix[2] * (matrix[3] * matrix[7] - matrix[4] * matrix[6]);
    if !det.is_finite() || det == 0.0 {
        return None;
    }
    // The adjugate maps frame cells back to local cells up to scale; its sign is chosen so
    // that `w > 0` exactly in front of the horizon (where `Projection::unproject` succeeds).
    let sign = det.signum();
    let inverse = adjugate(&matrix).map(|value| value * sign);
    let (cw, ch) = (f64::from(cell[0]), f64::from(cell[1]));
    let (tcw, tch) = (f64::from(texture_cell[0]), f64::from(texture_cell[1]));
    let (tw, th) = (f64::from(texture[0]), f64::from(texture[1]));
    let pixels_to_cells = [1.0 / cw, 0.0, 0.0, 0.0, 1.0 / ch, 0.0, 0.0, 0.0, 1.0];
    let local_to_uv = [
        tcw / tw,
        0.0,
        -f64::from(bounds.x) * tcw / tw,
        0.0,
        tch / th,
        -f64::from(bounds.y) * tch / th,
        0.0,
        0.0,
        1.0,
    ];
    let extent = [
        (f64::from(bounds.width) * tcw / tw).min(1.0) as f32,
        (f64::from(bounds.height) * tch / th).min(1.0) as f32,
    ];
    let map = multiply(&local_to_uv, &multiply(&inverse, &pixels_to_cells));
    // A positive scale keeps the horizon's side and brings `w` near one for f32.
    let scale = map[6].abs().max(map[7].abs()).max(map[8].abs());
    if !scale.is_finite() || scale == 0.0 || !map.iter().all(|value| value.is_finite()) {
        return None;
    }
    let map = map.map(|value| (value / scale) as f32);
    Some([
        [map[0], map[3], map[6], extent[0]],
        [map[1], map[4], map[7], extent[1]],
        [
            map[2],
            map[5],
            map[8],
            f32::from(u8::from(fills_cells(&matrix, bounds))),
        ],
    ])
}

/// Whether every edge of a picture with `bounds` lies on a border of the frame's cells. Its
/// edges are where theirs are then: blended, they would show the cells it replaces.
fn fills_cells(matrix: &[f64; 9], bounds: Rect) -> bool {
    let whole = |value: f64| (value - value.round()).abs() < 1e-6;
    let edges = |scale: f64, offset: f64, from: u16, to: u16| {
        [from, to]
            .into_iter()
            .all(|at| whole(f64::from(at).mul_add(scale, offset)))
    };
    [matrix[1], matrix[3], matrix[6], matrix[7]] == [0.0; 4]
        && matrix[8] == 1.0
        && edges(matrix[0], matrix[2], bounds.x, bounds.right())
        && edges(matrix[4], matrix[5], bounds.y, bounds.bottom())
}

/// Where `uv_map` sends the frame pixel `point` (a pixel centre): the texture coordinate, or
/// `None` behind the horizon. The fragment shader's arithmetic, for tests.
#[cfg(test)]
pub(crate) fn apply_uv_map(map: &[[f32; 4]; 3], point: [f32; 2]) -> Option<[f32; 2]> {
    let q = [0, 1, 2].map(|row| map[0][row] * point[0] + map[1][row] * point[1] + map[2][row]);
    (q[2] > 0.0).then(|| [q[0] / q[2], q[1] / q[2]])
}

/// The frame-pixel rectangles where `draw` shows: each row of `visible()` minus its `hidden()`
/// runs, minus the `excluded` pixel rectangles (cells something drawn later covers, such as a
/// retained local grid), at `cell` pixels per cell.
pub(crate) fn shown_runs(
    draw: &NativePicture,
    cell: [f32; 2],
    excluded: &[[f32; 4]],
) -> Vec<[f32; 4]> {
    let visible = draw.visible();
    let hidden = draw.hidden();
    let mut runs = Vec::new();
    let mut next_hidden = 0;
    for y in visible.y..visible.bottom() {
        let mut x = visible.x;
        while next_hidden < hidden.len() && hidden[next_hidden].y < y {
            next_hidden += 1;
        }
        while x < visible.right() {
            let blocking = hidden[next_hidden..]
                .iter()
                .take_while(|run| run.y == y)
                .find(|run| run.right() > x);
            let end = blocking.map_or(visible.right(), |run| run.x.max(x));
            if end > x {
                runs.push([
                    f32::from(x) * cell[0],
                    f32::from(y) * cell[1],
                    f32::from(end - x) * cell[0],
                    cell[1],
                ]);
            }
            x = blocking.map_or(visible.right(), |run| run.right());
        }
    }
    if excluded.is_empty() {
        return runs;
    }
    let mut kept = Vec::with_capacity(runs.len());
    for run in runs {
        let mut pieces = vec![run];
        for cut in excluded {
            pieces = pieces
                .into_iter()
                .flat_map(|piece| subtract(piece, *cut))
                .collect();
        }
        kept.extend(pieces);
    }
    kept
}

/// `rect` minus `cut`: up to four disjoint pieces.
fn subtract(rect: [f32; 4], cut: [f32; 4]) -> Vec<[f32; 4]> {
    let left = rect[0].max(cut[0]);
    let top = rect[1].max(cut[1]);
    let right = (rect[0] + rect[2]).min(cut[0] + cut[2]);
    let bottom = (rect[1] + rect[3]).min(cut[1] + cut[3]);
    if right <= left || bottom <= top {
        return vec![rect];
    }
    [
        [rect[0], rect[1], rect[2], top - rect[1]],
        [rect[0], bottom, rect[2], rect[1] + rect[3] - bottom],
        [rect[0], top, left - rect[0], bottom - top],
        [right, top, rect[0] + rect[2] - right, bottom - top],
    ]
    .into_iter()
    .filter(|piece| piece[2] > 0.0 && piece[3] > 0.0)
    .collect()
}

/// How the renderer draws `draw`: `None` when its path is not one this renderer declared
/// (a draw staged for other capabilities keeps its fallback cells), when its texture would
/// exceed the bounds, when its projection is singular, or when it shows nowhere.
pub(crate) fn quad(
    draw: &NativePicture,
    cell: [f32; 2],
    excluded: &[[f32; 4]],
) -> Option<NativeQuad> {
    let class = draw.mapping().terminal_projection().class();
    let declared = match draw.path() {
        PicturePath::Native => PICTURE_CAPABILITIES.native.covers(class),
        PicturePath::Pixels => PICTURE_CAPABILITIES.pixel_fallback,
        PicturePath::Cells => false,
    };
    if !declared {
        return None;
    }
    let bounds = draw.picture().bounds();
    let scale = texture_scale(draw, cell);
    let texture_cell = [cell[0] * scale, cell[1] * scale];
    let texture = texture_size(bounds, texture_cell)?;
    let uv_map = uv_map_scaled(
        draw.mapping().terminal_projection().matrix(),
        bounds,
        cell,
        texture_cell,
        texture,
    )?;
    let runs = shown_runs(draw, cell, excluded);
    (!runs.is_empty()).then_some(NativeQuad {
        runs,
        uv_map,
        texture,
        texture_cell,
        scale,
    })
}

/// Whether the root image placed under `key` lies below a native draw whose image boundary is
/// `boundary`: its contribution came before the draw. Placements no contribution names (none
/// in practice) count as below.
pub(crate) fn image_below(
    prepared: &PreparedPresentation,
    key: &ImageKey,
    boundary: usize,
) -> bool {
    let source = prepared.image_source(key).unwrap_or(key);
    prepared
        .images()
        .iter()
        .rposition(|contribution| match contribution {
            bmux_tui::image::ImageContribution::Present(placement) => {
                &placement.key == source || &placement.key == key
            }
            bmux_tui::image::ImageContribution::Remove(_) => false,
        })
        .is_none_or(|index| index < boundary)
}

/// Frame pixels whose native drawing changed between the committed frame's draws `old` and
/// the next frame's `next`: both draws' visible cells wherever they are not the same draw
/// (`NativePicture::same_draw`), every visible cell when the counts differ.
pub(crate) fn damage(
    old: &[NativePicture],
    next: &[NativePicture],
    cell: [f32; 2],
) -> Vec<[f32; 4]> {
    let pixels = |rect: Rect| {
        [
            f32::from(rect.x) * cell[0],
            f32::from(rect.y) * cell[1],
            f32::from(rect.width) * cell[0],
            f32::from(rect.height) * cell[1],
        ]
    };
    let mut regions = Vec::new();
    if old.len() == next.len() {
        for (a, b) in old.iter().zip(next) {
            if !a.same_draw(b) {
                regions.extend([pixels(a.visible()), pixels(b.visible())]);
            }
        }
    } else {
        regions.extend(old.iter().chain(next).map(|draw| pixels(draw.visible())));
    }
    regions.retain(|rect| rect[2] > 0.0 && rect[3] > 0.0);
    regions
}

/// The most picture textures kept.
pub(crate) const MAX_TEXTURES: usize = 32;
/// The most picture texture bytes kept (RGBA, mip chains included), over all textures.
pub(crate) const MAX_TEXTURE_CACHE_BYTES: u64 = 64 * 1024 * 1024;

struct TextureEntry<T> {
    id: u64,
    /// A draw of the picture the texture holds: textures are reused while
    /// `NativePicture::same_picture` holds (the same recording, or one of the same paint).
    draw: NativePicture,
    cell: [u32; 2],
    bytes: u64,
    last_used: u64,
    /// Rendered by a frame that was presented; a failed frame's textures are dropped.
    ready: bool,
    value: T,
}

/// The picture textures, least recently used first, bounded by count and bytes. A texture
/// used by the current frame is never evicted during it.
pub(crate) struct TextureLru<T> {
    entries: Vec<TextureEntry<T>>,
    bytes: u64,
    frame: u64,
    next_id: u64,
}

impl<T> Default for TextureLru<T> {
    fn default() -> Self {
        Self {
            entries: Vec::new(),
            bytes: 0,
            frame: 0,
            next_id: 0,
        }
    }
}

/// A texture a frame draws: its identity, and whether the frame must render it first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TextureUse {
    pub id: u64,
    pub fresh: bool,
}

impl<T> TextureLru<T> {
    /// Start a frame: textures admitted by a frame that was not presented are dropped.
    pub(crate) fn begin_frame(&mut self) {
        self.frame = self.frame.wrapping_add(1);
        let mut freed = 0;
        self.entries.retain(|entry| {
            if !entry.ready {
                freed += entry.bytes;
            }
            entry.ready
        });
        self.bytes -= freed;
    }

    /// The frame was presented: every texture it rendered holds its picture.
    pub(crate) fn commit(&mut self) {
        for entry in &mut self.entries {
            entry.ready = true;
        }
    }

    /// Drop every texture (cell metrics or the device changed).
    pub(crate) fn clear(&mut self) {
        self.entries.clear();
        self.bytes = 0;
    }

    /// The texture of `draw`'s picture at `cell` pixels per cell, reusing a kept one, or a new
    /// one `make` creates (`fresh`: the frame renders it), evicting textures no draw of this
    /// frame uses. `None` when it cannot fit: the draw keeps its fallback cells.
    pub(crate) fn texture(
        &mut self,
        draw: &NativePicture,
        cell: [f32; 2],
        size: [u32; 2],
        make: impl FnOnce() -> T,
    ) -> Option<TextureUse> {
        let cell = cell.map(f32::to_bits);
        let frame = self.frame;
        if let Some(entry) = self
            .entries
            .iter_mut()
            .find(|entry| entry.cell == cell && entry.draw.same_picture(draw))
        {
            entry.last_used = frame;
            return Some(TextureUse {
                id: entry.id,
                fresh: false,
            });
        }
        let bytes = texture_bytes(size);
        if bytes > MAX_TEXTURE_CACHE_BYTES {
            return None;
        }
        while self.entries.len() >= MAX_TEXTURES || self.bytes + bytes > MAX_TEXTURE_CACHE_BYTES {
            let oldest = self
                .entries
                .iter()
                .enumerate()
                .filter(|(_, entry)| entry.last_used != frame)
                .min_by_key(|(_, entry)| entry.last_used)
                .map(|(index, _)| index)?;
            let evicted = self.entries.remove(oldest);
            self.bytes -= evicted.bytes;
        }
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1);
        self.entries.push(TextureEntry {
            id,
            draw: draw.clone(),
            cell,
            bytes,
            last_used: frame,
            ready: false,
            value: make(),
        });
        self.bytes += bytes;
        Some(TextureUse { id, fresh: true })
    }

    /// The texture with identity `id`.
    pub(crate) fn get(&self, id: u64) -> Option<&T> {
        self.entries
            .iter()
            .find(|entry| entry.id == id)
            .map(|entry| &entry.value)
    }

    /// How many textures and bytes are kept.
    #[cfg(test)]
    pub(crate) fn usage(&self) -> (usize, u64) {
        (self.entries.len(), self.bytes)
    }
}

#[cfg(test)]
#[path = "native_tests.rs"]
mod tests;
