//! Bounded image decoding. Visible geometry is supplied solely by PreparedPresentation.
use crate::atlas::Slot;
use crate::image_upload::Uploads;
use crate::renderer::{
    RenderError,
    raster_cache::{Cache, EntryId, fold, mix},
};
use bmux_decode_pool::{Cancel, DecodePool, Limits, Panicked, Refusal, Request};
use bmux_tui::{
    geometry::Rect,
    image::{ImageKey, ImagePayload, ImagePixelFormat, ImagePlacement},
    presentation::PreparedPresentation,
};
use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

pub(crate) const MAX_IMAGE_BYTES: usize = 64 * 1024 * 1024;
const MAX_IMAGE_EDGE: u32 = 4096;
/// Raw pixels of at most this many bytes (as RGBA) go to their texture within the frame that
/// first shows them, a view redrawn every frame among them: up to about 1.5 ms. More are written
/// on another thread, as a PNG's are.
const MAX_AT_HAND_BYTES: usize = 16 * 1024 * 1024;

/// Whether the frame that first shows `payload` also uploads it.
fn at_hand(payload: &ImagePayload) -> bool {
    let [width, height] = dimensions(payload);
    matches!(payload, ImagePayload::Pixels { .. })
        && width as usize * height as usize * 4 <= MAX_AT_HAND_BYTES
}

pub(crate) const fn dimensions(payload: &ImagePayload) -> [u32; 2] {
    let (ImagePayload::Png { width, height, .. } | ImagePayload::Pixels { width, height, .. }) =
        payload;
    [*width, *height]
}

pub(crate) fn validate(payload: &ImagePayload) -> Result<(u32, u32, usize), RenderError> {
    let [width, height] = dimensions(payload);
    if width == 0 || height == 0 || width > MAX_IMAGE_EDGE || height > MAX_IMAGE_EDGE {
        return Err(RenderError::Capacity(
            "image dimensions exceed upload limit",
        ));
    }
    let length = width as usize * height as usize * 4;
    if length > MAX_IMAGE_BYTES {
        return Err(RenderError::Capacity("image exceeds byte limit"));
    }
    match payload {
        ImagePayload::Pixels { bytes, format, .. } => {
            let expected = match format {
                ImagePixelFormat::Rgb8 => length / 4 * 3,
                ImagePixelFormat::Rgba8 | ImagePixelFormat::Rgba8Opaque => length,
            };
            if bytes.len() != expected {
                return Err(RenderError::Image(format!(
                    "invalid pixel payload length: expected {expected}, got {}",
                    bytes.len()
                )));
            }
        }
        ImagePayload::Png { bytes, .. } if bytes.len() > MAX_IMAGE_BYTES => {
            return Err(RenderError::Capacity("encoded image exceeds byte limit"));
        }
        ImagePayload::Png { .. } => {}
    }
    Ok((width, height, length))
}

/// Compare the fixed IHDR width and height before the decoder allocates metadata or pixels. It
/// still validates the full header.
pub(crate) fn check_png_size(bytes: &[u8], width: u32, height: u32) -> Result<(), RenderError> {
    if !bytes.starts_with(b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR")
        || bytes.get(16..20) != Some(width.to_be_bytes().as_slice())
        || bytes.get(20..24) != Some(height.to_be_bytes().as_slice())
    {
        return Err(RenderError::Image(
            "PNG declared dimensions differ from encoded dimensions".into(),
        ));
    }
    Ok(())
}

/// The payload's pixels as straight RGBA. A PNG is given up with an error once `cancelled`.
fn decode(payload: &ImagePayload, cancelled: impl FnMut() -> bool) -> Result<Vec<u8>, RenderError> {
    let (width, height, length) = validate(payload)?;
    Ok(match payload {
        ImagePayload::Pixels {
            bytes,
            format: ImagePixelFormat::Rgba8 | ImagePixelFormat::Rgba8Opaque,
            ..
        } => bytes.to_vec(),
        ImagePayload::Pixels {
            bytes,
            format: ImagePixelFormat::Rgb8,
            ..
        } => {
            let mut rgba = vec![0; length];
            widen(bytes, &mut rgba);
            rgba
        }
        ImagePayload::Png { bytes, .. } => {
            check_png_size(bytes, width, height)?;
            bmux_raster::decode_cancellable(bytes, width, height, MAX_IMAGE_BYTES as u64, cancelled)
                .map_err(RenderError::Image)?
                .rgba
        }
    })
}

/// Premultiply RGBA pixels by their alpha (the picture pipeline blends premultiplied colour).
/// In linear light, as the texture's sRGB texels are read and blended.
pub(crate) fn premultiply(rgba: &mut [u8]) {
    /// `TABLE[alpha << 8 | channel]`.
    static TABLE: std::sync::LazyLock<Vec<u8>> = std::sync::LazyLock::new(|| {
        (0..=u16::MAX)
            .map(|index| {
                let [alpha, channel] = index.to_be_bytes().map(|byte| f32::from(byte) / 255.0);
                let light = if channel <= 0.04045 {
                    channel / 12.92
                } else {
                    ((channel + 0.055) / 1.055).powf(2.4)
                } * alpha;
                let encoded = if light <= 0.003_130_8 {
                    light * 12.92
                } else {
                    1.055f32.mul_add(light.powf(1.0 / 2.4), -0.055)
                };
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // 0..=255.
                let byte = (encoded * 255.0 + 0.5) as u8;
                byte
            })
            .collect()
    });
    let table = &*TABLE;
    for pixel in rgba.as_chunks_mut::<4>().0 {
        if pixel[3] < 255 {
            let row = usize::from(pixel[3]) << 8;
            for channel in &mut pixel[..3] {
                *channel = table[row | usize::from(*channel)];
            }
        }
    }
}

/// Whether every RGBA pixel is opaque.
fn opaque(rgba: &[u8]) -> bool {
    // A block at a time without a branch per pixel, which the compiler can do many of at once.
    rgba.chunks(4096).all(|block| {
        block
            .as_chunks::<4>()
            .0
            .iter()
            .fold(255, |all, pixel| all & pixel[3])
            == 255
    })
}

/// Widen RGB pixels to opaque RGBA, as many as there are; the rest of `rgba` is left alone.
pub(crate) fn widen(rgb: &[u8], rgba: &mut [u8]) {
    for (from, to) in rgb
        .as_chunks::<3>()
        .0
        .iter()
        .zip(rgba.as_chunks_mut::<4>().0)
    {
        *to = [from[0], from[1], from[2], 255];
    }
}

/// An image's pixels as they go to a texture of its own.
pub(crate) enum Texels<'a> {
    /// RGBA, premultiplied (or opaque, which is the same).
    Rgba(Cow<'a, [u8]>),
    /// RGB, widened on the way.
    Rgb(&'a [u8]),
    /// In a texture already.
    Texture(wgpu::Texture),
}

impl Texels<'_> {
    pub(crate) fn count(&self) -> usize {
        match self {
            Self::Rgba(bytes) => bytes.len() / 4,
            Self::Rgb(bytes) => bytes.len() / 3,
            Self::Texture(texture) => texture.width() as usize * texture.height() as usize,
        }
    }
}

/// The texels of a payload that is not encoded, copied only to premultiply them; `None` for one
/// that is.
pub(crate) fn raw_texels(payload: &ImagePayload) -> Option<Result<Texels<'_>, RenderError>> {
    let ImagePayload::Pixels { bytes, format, .. } = payload else {
        return None;
    };
    Some(validate(payload).map(|_| match format {
        ImagePixelFormat::Rgb8 => Texels::Rgb(bytes),
        ImagePixelFormat::Rgba8Opaque => Texels::Rgba(Cow::Borrowed(&bytes[..])),
        ImagePixelFormat::Rgba8 if opaque(bytes) => Texels::Rgba(Cow::Borrowed(&bytes[..])),
        ImagePixelFormat::Rgba8 => {
            let mut rgba = bytes.to_vec();
            premultiply(&mut rgba);
            Texels::Rgba(Cow::Owned(rgba))
        }
    }))
}

fn payload_bytes(payload: &ImagePayload) -> &[u8] {
    match payload {
        ImagePayload::Png { bytes, .. } | ImagePayload::Pixels { bytes, .. } => bytes,
    }
}

/// Whether two payloads share their bytes' allocation and describe them the same: equal
/// without comparing them. Never wrong for a retained payload, which keeps its bytes alive.
fn same_allocation(a: &ImagePayload, b: &ImagePayload) -> bool {
    let describe = |payload: &ImagePayload| match payload {
        ImagePayload::Png { width, height, .. } => (*width, *height, None),
        ImagePayload::Pixels {
            width,
            height,
            format,
            ..
        } => (*width, *height, Some(*format)),
    };
    std::ptr::eq(payload_bytes(a), payload_bytes(b)) && describe(a) == describe(b)
}

/// A fingerprint of the payload's bytes and dimensions. Equality always checks the payload.
fn fingerprint(payload: &ImagePayload) -> u64 {
    let (width, height, format) = match payload {
        ImagePayload::Png { width, height, .. } => (*width, *height, 0),
        ImagePayload::Pixels {
            width,
            height,
            format,
            ..
        } => (
            *width,
            *height,
            match format {
                ImagePixelFormat::Rgb8 => 1,
                ImagePixelFormat::Rgba8 | ImagePixelFormat::Rgba8Opaque => 2,
            },
        ),
    };
    let seed = fold(u64::from(width) << 32 | u64::from(height), format);
    let (words, rest) = payload_bytes(payload).as_chunks::<8>();
    let hash = words
        .iter()
        .fold(seed, |hash, word| fold(hash, u64::from_le_bytes(*word)));
    let mut last = [0; 8];
    last[..rest.len()].copy_from_slice(rest);
    mix(fold(
        fold(hash, u64::from_le_bytes(last)),
        rest.len() as u64,
    ))
}

/// Decoded pixels and where the colour atlas holds them.
pub(crate) struct DecodedImage {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
    pub slot: Slot,
}

/// Decoded images kept to be drawn again, at most [`MAX_RETAINED_BYTES`] with their payloads.
pub(crate) struct ImageCache {
    images: Cache<ImagePayload, DecodedImage>,
    /// The last image too big to retain, held while placements of it are drawn.
    loose: Option<(ImagePayload, DecodedImage)>,
}

const MAX_RETAINED_BYTES: usize = 32 * 1024 * 1024;

impl Default for ImageCache {
    fn default() -> Self {
        Self::bounded(MAX_RETAINED_BYTES, 256)
    }
}

/// Where [`ImageCache`] holds an image, until the next insertion.
#[derive(Clone, Copy)]
enum Held {
    Retained(EntryId),
    Loose,
}

impl ImageCache {
    fn bounded(bytes: usize, entries: usize) -> Self {
        Self {
            images: Cache::new(bytes, entries),
            loose: None,
        }
    }

    /// The image held of a payload sharing `payload`'s allocation, found without reading its
    /// bytes.
    fn find_same(&mut self, payload: &ImagePayload) -> Option<Held> {
        if let Some(id) = self.images.scan(|held| same_allocation(held, payload)) {
            return Some(Held::Retained(id));
        }
        self.loose
            .as_ref()
            .is_some_and(|(held, _)| same_allocation(held, payload))
            .then_some(Held::Loose)
    }

    /// The image held of an equal payload.
    fn find_equal(&mut self, payload: &ImagePayload, fingerprint: u64) -> Option<Held> {
        self.images
            .find(fingerprint, |held| held == payload)
            .map(Held::Retained)
    }

    fn insert(&mut self, payload: &ImagePayload, fingerprint: u64, rgba: Vec<u8>) -> Held {
        let [width, height] = dimensions(payload);
        let bytes = payload_bytes(payload).len() + rgba.capacity();
        let image = DecodedImage {
            width,
            height,
            rgba,
            slot: Slot::default(),
        };
        match self
            .images
            .insert(fingerprint, payload.clone(), image, bytes)
        {
            Ok(id) => {
                self.loose = None;
                Held::Retained(id)
            }
            Err(image) => {
                self.loose = Some((payload.clone(), image));
                Held::Loose
            }
        }
    }

    fn image(&mut self, held: Held) -> Option<&mut DecodedImage> {
        match held {
            Held::Retained(id) => Some(self.images.retained(id)),
            Held::Loose => self.loose.as_mut().map(|(_, image)| image),
        }
    }
}

/// An image of a frame, whatever it shows: the retained local grid it is in (empty for the
/// window itself) and its key there.
pub(crate) type Place = (String, ImageKey);

/// How pixels carry their alpha.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Alpha {
    /// As encoded: what the colour atlas takes.
    Straight,
    /// Multiplied into the colours: what an image's own texture takes.
    Premultiplied,
}

/// Decoded RGBA pixels.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Decoded {
    pub rgba: Vec<u8>,
    pub alpha: Alpha,
    /// Whether every pixel is opaque.
    pub opaque: bool,
}

/// What there is of an image.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Pixels<T> {
    Ready(T),
    /// Being decoded: the wake callback runs when it is there.
    Pending,
    /// Malformed or beyond the limits.
    Failed,
}

/// An image to decode, and for what.
#[derive(Clone)]
pub(crate) struct Source {
    pub payload: ImagePayload,
    pub alpha: Alpha,
    /// Whether it is shown smaller than it is: its texture gets smaller levels then.
    pub mips: bool,
}

/// A decoded image.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Loaded {
    Pixels(Decoded),
    /// Premultiplied, in the texture the frame draws it from.
    Texture(wgpu::Texture),
}

/// What a decode ends with: its source again, and the image unless it cannot be had.
type Landed = (Source, Option<Loaded>);

fn decode_source(source: &Source, cancelled: impl FnMut() -> bool) -> Result<Decoded, RenderError> {
    let mut rgba = decode(&source.payload, cancelled)?;
    let opaque = opaque(&rgba);
    if source.alpha == Alpha::Premultiplied && !opaque {
        premultiply(&mut rgba);
    }
    Ok(Decoded {
        rgba,
        alpha: source.alpha,
        opaque,
    })
}

/// Load `source` on another thread than the window's: into a texture, if that is what it is for.
pub(crate) fn load(
    source: &Source,
    uploads: &Uploads,
    cancelled: impl FnMut() -> bool,
) -> Result<Loaded, RenderError> {
    match source.alpha {
        Alpha::Straight => decode_source(source, cancelled).map(Loaded::Pixels),
        Alpha::Premultiplied => uploads.texture(source, cancelled).map(Loaded::Texture),
    }
}

/// PNG pixels decoded within a frame, all of its images together: about a millisecond. More
/// is decoded in the background, if the renderer may.
const INLINE_PIXELS: u64 = 256 * 256;
/// Decodes asked for at once; the rest of a frame's follow as these finish.
const MAX_WANTED: usize = 64;
/// How often content is decoded in the background while the frame keeps showing it. Content
/// needed again and again does not fit the caches with the rest of the frame: repainting for
/// one image would lose another without end, so then the frame waits for it.
const MAX_LANDINGS: u8 = 3;

enum Progress {
    Wanted,
    /// Decoded, and not drawn yet.
    Ready(Loaded),
    /// Drawn: a texture or the cache has it, as long as there is room.
    Drawn,
    Failed,
}

/// A PNG of the current frame that was not at hand when it was drawn.
struct Missed {
    id: u64,
    spot: u64,
    source: Source,
    progress: Progress,
    landings: u8,
}

struct Background {
    pool: DecodePool<(u64, bool), u64, Source, Landed>,
    wake: Arc<dyn Fn() + Send + Sync>,
    /// Whether the pool was last asked for something.
    asked: bool,
}

/// The images of a frame that came in since the last one.
#[derive(Default)]
pub(crate) struct Arrivals {
    /// Cells of the window to repaint.
    pub cells: Vec<Rect>,
    /// Whether a retained local grid shows one.
    pub in_grid: bool,
}

/// Decodes images, in the background if it may, and knows what to show until they are there.
#[derive(Default)]
pub(crate) struct ImageStore {
    cache: ImageCache,
    background: Option<Background>,
    missed: Vec<Missed>,
    next_id: u64,
    inline_left: u64,
    spots: BTreeMap<Place, Spot>,
    next_spot: u64,
    /// What each spot last showed, by its id: drawn until its new content is decoded.
    shown: BTreeMap<u64, ImagePayload>,
    on_screen: OnScreen,
    /// The contents the frame shows but there is no room to draw.
    left_out: BTreeSet<(usize, [u32; 2])>,
    room: Room,
}

/// An image of the frame. One that replaces another in the same cells, under whatever key, has
/// the id of the one it replaces, and so shows that one's content until its own is decoded.
#[derive(Clone, Copy)]
struct Spot {
    id: u64,
    destination: Rect,
    /// Its place among the frame's images, the lowest first.
    order: usize,
}

/// What the images of a frame may take together, decoded. One that goes over it would be decoded
/// again for every frame, so it is left out: the lowest first.
#[derive(Clone, Copy)]
struct Room {
    /// Bytes of textures of their own.
    textures: u64,
    /// Bytes held for the atlas, for those that find no texture.
    atlas: usize,
}

impl Default for Room {
    fn default() -> Self {
        Self {
            textures: crate::gpu::MAX_IMAGE_TEXTURE_BYTES,
            atlas: MAX_RETAINED_BYTES,
        }
    }
}

impl Room {
    /// Take room for an image, if there is any.
    fn take(&mut self, payload: &ImagePayload) -> bool {
        let Ok((_, _, bytes)) = validate(payload) else {
            // Shown as missing, which takes none.
            return true;
        };
        // Shown smaller it has smaller levels too.
        let texture = bytes as u64 + bytes as u64 / 3;
        if let Some(left) = self.textures.checked_sub(texture) {
            self.textures = left;
            return true;
        }
        let kept = bytes + payload_bytes(payload).len();
        self.atlas
            .checked_sub(kept)
            .map(|left| self.atlas = left)
            .is_some()
    }
}

/// The contents the current frame shows, or shows until their successors are decoded.
#[derive(Default)]
struct OnScreen {
    payloads: Vec<ImagePayload>,
    /// Where their bytes are, to find most without comparing any.
    allocations: BTreeSet<(usize, [u32; 2])>,
}

fn allocation(payload: &ImagePayload) -> (usize, [u32; 2]) {
    (payload_bytes(payload).as_ptr().addr(), dimensions(payload))
}

/// The images of `frame`, each with its place.
fn placements(frame: &PreparedPresentation) -> impl Iterator<Item = (&str, &ImagePlacement)> {
    let window = frame.image_scene().placements().map(|image| ("", image));
    window.chain(frame.grid_fragments().iter().flat_map(|fragment| {
        fragment
            .images()
            .iter()
            .map(move |image| (fragment.id(), &**image))
    }))
}

fn is_in(frame: &PreparedPresentation, missed: &Missed) -> bool {
    let payload = &missed.source.payload;
    frame
        .image_scene()
        .placements()
        .any(|image| image.payload == *payload)
        || frame
            .grid_fragments()
            .iter()
            .flat_map(|fragment| fragment.images())
            .any(|image| image.payload == *payload)
}

impl ImageStore {
    /// Decode in the background from now on, calling `wake` when a frame would show more.
    pub(crate) fn decode_in_background(
        &mut self,
        uploads: Arc<Uploads>,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) {
        self.decode_in_background_with(wake, move |source, cancel| {
            load(source, &uploads, || cancel.is_cancelled()).ok()
        });
    }

    pub(crate) fn decode_in_background_with(
        &mut self,
        wake: Arc<dyn Fn() + Send + Sync>,
        decode: impl Fn(&Source, &Cancel) -> Option<Loaded> + Send + Sync + 'static,
    ) {
        let limits = Limits {
            queue: MAX_WANTED,
            ..Limits::default()
        };
        let on_ready = Arc::clone(&wake);
        self.background = Some(Background {
            pool: DecodePool::new(
                limits,
                move |source, cancel: &Cancel| {
                    let pixels = decode(&source, cancel);
                    (source, pixels)
                },
                move || on_ready(),
            ),
            wake,
            asked: false,
        });
    }

    /// Whether decoded images wait for a frame.
    pub(crate) fn is_ready(&self) -> bool {
        self.background
            .as_ref()
            .is_some_and(|background| background.pool.is_ready())
    }

    /// Before anything of `frame` is drawn: forget the images it no longer has, and take in
    /// those that were decoded. Returns what to repaint for them.
    pub(crate) fn begin(&mut self, frame: &PreparedPresentation) -> Arrivals {
        let mut arrivals = self.take_in(frame);
        let mut payloads: Vec<ImagePayload> = Vec::new();
        let mut allocations = BTreeSet::new();
        let mut left_out = BTreeSet::new();
        let mut room = self.room;
        let images: Vec<_> = placements(frame).collect();
        for (_, image) in images.iter().rev() {
            let content = allocation(&image.payload);
            if allocations.contains(&content) || left_out.contains(&content) {
                continue;
            }
            if room.take(&image.payload) {
                allocations.insert(content);
                payloads.push(image.payload.clone());
            } else {
                left_out.insert(content);
            }
        }
        for (grid, image) in &images {
            // What pixels at hand replace is not shown again. Of the others, what leaves the
            // frame's own images no room is not kept for the time they take.
            if !at_hand(&image.payload)
                && !self.shown.is_empty()
                && let Some(last) = self
                    .spot(&((*grid).to_owned(), image.key.clone()))
                    .and_then(|spot| self.shown.get(&spot))
                && *last != image.payload
                && !allocations.contains(&allocation(last))
                && room.take(last)
            {
                allocations.insert(allocation(last));
                payloads.push(last.clone());
            }
        }
        if left_out != self.left_out {
            // One that comes or goes changes more than what made or took its room.
            for (grid, image) in &images {
                let content = allocation(&image.payload);
                if left_out.contains(&content) == self.left_out.contains(&content) {
                    continue;
                }
                if grid.is_empty() {
                    let cells = image.clip.intersection(image.destination);
                    arrivals.cells.push(cells);
                } else {
                    arrivals.in_grid = true;
                }
            }
            self.missed
                .retain(|missed| !left_out.contains(&allocation(&missed.source.payload)));
            self.left_out = left_out;
        }
        self.on_screen = OnScreen {
            payloads,
            allocations,
        };
        arrivals
    }

    /// Whether the current frame has no room for `payload` and does without it.
    pub(crate) fn left_out(&self, payload: &ImagePayload) -> bool {
        !self.left_out.is_empty() && self.left_out.contains(&allocation(payload))
    }

    #[cfg(test)]
    pub(crate) const fn limit_room(&mut self, textures: u64, atlas: usize) {
        self.room = Room { textures, atlas };
    }

    #[cfg(test)]
    pub(crate) fn kept_for_successors(&self) -> usize {
        self.shown.len()
    }

    /// Whether the current frame shows `payload`, be it only until its successor is decoded.
    pub(crate) fn on_screen(&self, payload: &ImagePayload) -> bool {
        self.on_screen.allocations.contains(&allocation(payload))
            || self.on_screen.payloads.contains(payload)
    }

    /// Find the spots of `frame`'s images: those they had, or those of the images they replace.
    fn find_spots(&mut self, frame: &PreparedPresentation) {
        let mut before = std::mem::take(&mut self.spots);
        let mut new = Vec::new();
        for (order, (grid, image)) in placements(frame).enumerate() {
            let place = (grid.to_owned(), image.key.clone());
            let destination = image.destination;
            if let Some(Spot { id, .. }) = before.remove(&place) {
                let spot = Spot {
                    id,
                    destination,
                    order,
                };
                self.spots.insert(place, spot);
            } else {
                new.push((place, destination, order));
            }
        }
        // Of several in the same cells the topmost was seen, and is replaced first.
        let mut gone: Vec<_> = before.into_iter().collect();
        gone.sort_unstable_by_key(|(_, spot)| spot.order);
        for (place, destination, order) in new.into_iter().rev() {
            let replaced = gone
                .iter()
                .rposition(|((grid, _), spot)| *grid == place.0 && spot.destination == destination);
            let id = if let Some(replaced) = replaced {
                gone.remove(replaced).1.id
            } else {
                self.next_spot += 1;
                self.next_spot
            };
            let spot = Spot {
                id,
                destination,
                order,
            };
            self.spots.insert(place, spot);
        }
        let used: BTreeSet<_> = self.spots.values().map(|spot| spot.id).collect();
        self.shown.retain(|id, _| used.contains(id));
    }

    fn spot(&self, place: &Place) -> Option<u64> {
        self.spots.get(place).map(|spot| spot.id)
    }

    fn take_in(&mut self, frame: &PreparedPresentation) -> Arrivals {
        self.inline_left = INLINE_PIXELS;
        let mut arrivals = Arrivals::default();
        if self.background.is_some() {
            self.find_spots(frame);
        }
        let Some(background) = &self.background else {
            return arrivals;
        };
        self.missed.retain(|missed| is_in(frame, missed));
        let mut arrived: Vec<(u64, Option<ImagePayload>)> = Vec::new();
        for done in background.pool.take() {
            let ((spot, _), id) = (done.key, done.content);
            let known = self.missed.iter_mut().find(|missed| missed.id == id);
            match (known, done.result) {
                (Some(known), result) => {
                    known.progress = match result {
                        Ok((_, Some(pixels))) => Progress::Ready(pixels),
                        Ok((_, None)) | Err(Panicked) => Progress::Failed,
                    };
                    arrived.push((spot, Some(known.source.payload.clone())));
                }
                // Replaced meanwhile: still newer than what the image shows.
                (None, Ok((source, Some(pixels))))
                    if self.spots.values().any(|it| it.id == spot) =>
                {
                    self.shown.insert(spot, source.payload.clone());
                    self.missed.push(Missed {
                        id,
                        spot,
                        source,
                        progress: Progress::Ready(pixels),
                        landings: 0,
                    });
                    arrived.push((spot, None));
                }
                _ => {}
            }
        }
        if arrived.is_empty() {
            return arrivals;
        }
        let shows = |grid: &str, image: &ImagePlacement| {
            let spot = self.spot(&(grid.to_owned(), image.key.clone()));
            arrived
                .iter()
                .any(|(of, payload)| spot == Some(*of) || payload.as_ref() == Some(&image.payload))
        };
        arrivals.cells = frame
            .image_scene()
            .placements()
            .filter(|image| shows("", image))
            .map(|image| image.clip.intersection(image.destination))
            .collect();
        arrivals.in_grid = frame.grid_fragments().iter().any(|fragment| {
            fragment
                .images()
                .iter()
                .any(|image| shows(fragment.id(), image))
        });
        arrivals
    }

    /// After a frame, drawn (`complete`) or not: ask for what it lacked, and cancel the rest.
    /// Returns `false` when no thread can be had: every image is to be drawn again, decoded
    /// within the frame.
    #[must_use]
    pub(crate) fn finish(&mut self, complete: bool) -> bool {
        let Some(background) = &mut self.background else {
            return true;
        };
        if complete {
            // Not visible after all; asked for again when it is.
            for missed in &mut self.missed {
                if matches!(missed.progress, Progress::Ready(_)) {
                    missed.progress = Progress::Drawn;
                }
            }
        }
        let wanted: Vec<_> = self
            .missed
            .iter()
            .filter(|missed| matches!(missed.progress, Progress::Wanted))
            .take(MAX_WANTED)
            .map(|missed| {
                let [width, height] = dimensions(&missed.source.payload);
                Request {
                    key: (missed.spot, missed.source.alpha == Alpha::Premultiplied),
                    content: missed.id,
                    source: missed.source.clone(),
                    bytes: width as usize * height as usize * 4,
                }
            })
            .collect();
        if wanted.is_empty() && !background.asked {
            return true;
        }
        background.asked = !wanted.is_empty();
        let refused = background.pool.want(wanted);
        if refused
            .iter()
            .any(|(_, refusal)| *refusal == Refusal::NoThread)
        {
            (background.wake)();
            self.background = None;
            self.missed.clear();
            return false;
        }
        true
    }

    /// `payload` was drawn for the image at `place`.
    pub(crate) fn drawn(&mut self, place: &Place, payload: &ImagePayload) {
        if self.background.is_some()
            && let Some(spot) = self.spot(place)
        {
            self.shown.insert(spot, payload.clone());
        }
    }

    /// What the image at `place` last showed, or the one it replaced.
    pub(crate) fn last_shown(&self, place: &Place) -> Option<ImagePayload> {
        self.shown.get(&self.spot(place)?).cloned()
    }

    fn known(&mut self, payload: &ImagePayload, alpha: Alpha) -> Option<&mut Missed> {
        self.missed
            .iter_mut()
            .find(|missed| missed.source.alpha == alpha && missed.source.payload == *payload)
    }

    /// Whether `payload` is loaded on another thread, not by the frame that first shows it.
    pub(crate) fn waits_for(&self, payload: &ImagePayload) -> bool {
        self.background.is_some() && !at_hand(payload)
    }

    /// The image `payload`, decoded now if that is quick, or else asked for. Without a
    /// `place` only what is already decoded is given. `mips` as in [`Source`].
    pub(crate) fn pixels(
        &mut self,
        place: Option<&Place>,
        payload: &ImagePayload,
        alpha: Alpha,
        mips: bool,
    ) -> Pixels<Loaded> {
        let Ok((width, height, _)) = validate(payload) else {
            return Pixels::Failed;
        };
        let mut landings = 0;
        if let Some(known) = self.known(payload, alpha) {
            match std::mem::replace(&mut known.progress, Progress::Drawn) {
                Progress::Ready(pixels) => {
                    known.landings += 1;
                    return Pixels::Ready(pixels);
                }
                Progress::Failed => {
                    known.progress = Progress::Failed;
                    return Pixels::Failed;
                }
                Progress::Wanted => {
                    known.progress = Progress::Wanted;
                    return Pixels::Pending;
                }
                Progress::Drawn => landings = known.landings,
            }
        }
        let Some(place) = place else {
            return Pixels::Pending;
        };
        let source = Source {
            payload: payload.clone(),
            alpha,
            mips,
        };
        let waits = self.waits_for(payload);
        let size = u64::from(width) * u64::from(height);
        if waits && landings < MAX_LANDINGS {
            if size > self.inline_left {
                self.miss(place, source, Progress::Wanted);
                return Pixels::Pending;
            }
            self.inline_left -= size;
        }
        if let Ok(pixels) = decode_source(&source, || false) {
            return Pixels::Ready(Loaded::Pixels(pixels));
        }
        if waits {
            self.miss(place, source, Progress::Failed);
        }
        Pixels::Failed
    }

    fn miss(&mut self, place: &Place, source: Source, progress: Progress) {
        if let Some(known) = self.known(&source.payload, source.alpha) {
            known.progress = progress;
            return;
        }
        let spot = self.spot(place).unwrap_or_default();
        self.next_id += 1;
        self.missed.push(Missed {
            id: self.next_id,
            spot,
            source,
            progress,
            landings: 0,
        });
    }

    /// The decoded image for the atlas, and whether it was held already. As [`Self::pixels`],
    /// keeping what was decoded. Validated before anything is hashed, copied or decoded.
    pub(crate) fn atlas_image(
        &mut self,
        place: Option<&Place>,
        payload: &ImagePayload,
    ) -> Pixels<(&mut DecodedImage, bool)> {
        if validate(payload).is_err() {
            return Pixels::Failed;
        }
        let (held, hit) = if let Some(held) = self.cache.find_same(payload) {
            (held, true)
        } else {
            // Waiting, or failed: do not read a large payload every frame to hash it.
            match self
                .known(payload, Alpha::Straight)
                .map(|missed| &missed.progress)
            {
                Some(Progress::Wanted) => return Pixels::Pending,
                Some(Progress::Failed) => return Pixels::Failed,
                _ => {}
            }
            let fingerprint = fingerprint(payload);
            if let Some(held) = self.cache.find_equal(payload, fingerprint) {
                (held, true)
            } else {
                match self.pixels(place, payload, Alpha::Straight, false) {
                    Pixels::Ready(Loaded::Pixels(pixels)) => {
                        let held = self.cache.insert(payload, fingerprint, pixels.rgba);
                        (held, false)
                    }
                    Pixels::Pending => return Pixels::Pending,
                    // Straight pixels are not loaded into a texture.
                    Pixels::Ready(Loaded::Texture(_)) | Pixels::Failed => return Pixels::Failed,
                }
            }
        };
        self.cache
            .image(held)
            .map_or(Pixels::Failed, |image| Pixels::Ready((image, hit)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    impl ImageCache {
        /// The decoded image, decoded now if it is not held, and whether it was.
        fn get(
            &mut self,
            payload: &ImagePayload,
        ) -> Result<(&mut DecodedImage, bool), RenderError> {
            validate(payload)?;
            self.get_hashed(payload, fingerprint(payload))
        }

        fn get_hashed(
            &mut self,
            payload: &ImagePayload,
            fingerprint: u64,
        ) -> Result<(&mut DecodedImage, bool), RenderError> {
            let held = self
                .find_same(payload)
                .or_else(|| self.find_equal(payload, fingerprint));
            let hit = held.is_some();
            let held = match held {
                Some(held) => held,
                None => self.insert(payload, fingerprint, decode(payload, || false)?),
            };
            Ok((self.image(held).unwrap(), hit))
        }
    }

    fn pixel_payload(bytes: &[u8], width: u32, height: u32) -> ImagePayload {
        ImagePayload::Pixels {
            bytes: bytes.to_vec().into(),
            width,
            height,
            format: ImagePixelFormat::Rgba8,
        }
    }

    fn rgba(cache: &mut ImageCache, payload: &ImagePayload) -> (Vec<u8>, bool) {
        let (image, hit) = cache.get(payload).unwrap();
        (image.rgba.clone(), hit)
    }

    #[test]
    fn colliding_fingerprints_keep_exact_equality() {
        let a = pixel_payload(&[1, 2, 3, 255], 1, 1);
        let b = pixel_payload(&[4, 5, 6, 255], 1, 1);
        let mut cache = ImageCache::default();
        let mut get = |payload| {
            let (image, hit) = cache.get_hashed(payload, 7).unwrap();
            (image.rgba[0], hit)
        };
        assert_eq!(get(&a), (1, false));
        assert_eq!(get(&b), (4, false));
        assert_eq!(get(&a), (1, true));
        assert_eq!(get(&b), (4, true));
    }

    #[test]
    fn an_image_over_the_budget_is_held_only_while_it_is_drawn() {
        let payload = pixel_payload(&[1, 2, 3, 4], 1, 1);
        let mut cache = ImageCache::bounded(0, 0);
        assert_eq!(rgba(&mut cache, &payload), (vec![1, 2, 3, 4], false));
        // Its other placements in the frame.
        assert!(rgba(&mut cache, &payload.clone()).1);
        assert!(!rgba(&mut cache, &pixel_payload(&[5; 4], 1, 1)).1);
        assert!(!rgba(&mut cache, &payload).1);
        assert_eq!(cache.images.usage(), (0, 0));
    }

    #[test]
    fn identical_content_reuses_decode_but_replacement_changes_output() {
        let mut cache = ImageCache::default();
        let original = pixel_payload(&[10, 20, 30, 255], 1, 1);
        assert!(!rgba(&mut cache, &original).1);
        // The same allocation, and equal bytes in another.
        assert!(rgba(&mut cache, &original.clone()).1);
        assert!(rgba(&mut cache, &pixel_payload(&[10, 20, 30, 255], 1, 1)).1);
        // Placement/ImageKey never participates: replacing a key's content must miss.
        let replaced = pixel_payload(&[40, 50, 60, 255], 1, 1);
        assert_eq!(rgba(&mut cache, &replaced), (vec![40, 50, 60, 255], false));
        assert_eq!(rgba(&mut cache, &original), (vec![10, 20, 30, 255], true));
    }

    #[test]
    fn colours_are_premultiplied_in_linear_light() {
        // Half the light of (200, 100, 50) is (147, 72, 34), not (100, 50, 25).
        let mut pixels = [200, 100, 50, 128, 9, 8, 7, 0, 1, 2, 3, 255];
        premultiply(&mut pixels);
        for (shown, expected) in pixels[..4].iter().zip([147_u8, 72, 35, 128]) {
            assert!(shown.abs_diff(expected) <= 1, "{pixels:?}");
        }
        assert_eq!(pixels[4..], [0, 0, 0, 0, 1, 2, 3, 255]);
    }

    #[test]
    fn one_translucent_pixel_anywhere_is_found() {
        let mut pixels = vec![255; 4 * 3000];
        assert!(opaque(&pixels));
        for at in [0, 1023, 1024, 2999] {
            pixels[at * 4 + 3] = 254;
            assert!(!opaque(&pixels), "{at}");
            pixels[at * 4 + 3] = 255;
        }
        pixels[8] = 0;
        assert!(opaque(&pixels), "a colour is not an alpha");
    }

    /// Opaque raw pixels go to the texture from where they are.
    #[test]
    fn opaque_pixels_are_not_copied() {
        let opaque = pixel_payload(&[1, 2, 3, 255], 1, 1);
        assert!(matches!(
            raw_texels(&opaque),
            Some(Ok(Texels::Rgba(Cow::Borrowed(_))))
        ));
        let translucent = pixel_payload(&[1, 2, 3, 0], 1, 1);
        assert!(matches!(
            raw_texels(&translucent),
            Some(Ok(Texels::Rgba(Cow::Owned(rgba)))) if rgba == [0; 4]
        ));
        assert!(matches!(
            raw_texels(&pixel_payload(&[1], 1, 1)),
            Some(Err(_))
        ));
    }

    #[test]
    fn dimensions_and_format_are_part_of_identity() {
        let mut cache = ImageCache::default();
        let bytes: std::sync::Arc<[u8]> = vec![1; 48].into();
        let pixels = |width, height, format| ImagePayload::Pixels {
            bytes: bytes.clone(),
            width,
            height,
            format,
        };
        // One allocation described three ways.
        for payload in [
            pixels(4, 3, ImagePixelFormat::Rgba8),
            pixels(3, 4, ImagePixelFormat::Rgba8),
            pixels(4, 4, ImagePixelFormat::Rgb8),
        ] {
            let (image, hit) = cache.get(&payload).unwrap();
            assert!(!hit);
            assert_eq!(
                image.rgba.len(),
                image.width as usize * image.height as usize * 4
            );
        }
    }

    #[test]
    fn thirty_two_megabytes_are_retained_at_most() {
        let mut cache = ImageCache::default();
        for shade in 0..40_u8 {
            let payload = pixel_payload(&vec![shade; 512 * 512 * 4], 512, 512);
            cache.get(&payload).unwrap();
        }
        let (entries, bytes) = cache.images.usage();
        assert!(
            bytes <= 32 * 1024 * 1024 && entries == 15,
            "{entries} {bytes}"
        );
    }

    #[test]
    fn invalid_input_is_not_cached_or_allowed_to_displace_valid_output() {
        let mut cache = ImageCache::default();
        let original = pixel_payload(&[1, 2, 3, 4], 1, 1);
        cache.get(&original).unwrap();
        for payload in [
            pixel_payload(&[], 0, 1),
            pixel_payload(&[], u32::MAX, 1),
            pixel_payload(&[], 1, 1),
            ImagePayload::Png {
                bytes: vec![1, 2, 3].into(),
                width: 1,
                height: 1,
            },
        ] {
            assert!(cache.get(&payload).is_err());
        }
        assert!(rgba(&mut cache, &original).1);
    }

    #[test]
    fn retention_budget_includes_encoded_key_copy() {
        let payload = pixel_payload(&[1, 2, 3, 4], 1, 1);
        let entry = Cache::<ImagePayload, DecodedImage>::ENTRY_BYTES;
        for (budget, retained) in [(entry + 7, 0), (entry + 8, 1)] {
            let mut cache = ImageCache::bounded(budget, 1);
            cache.get(&payload).unwrap();
            assert_eq!(cache.images.usage().0, retained);
        }
    }

    fn png_fixture() -> Vec<u8> {
        bmux_raster::encode_png(1, 1, 4, &[1, 2, 3, 255]).unwrap()
    }

    // Build ancillary metadata without another dependency; PNG CRC covers type+data.
    fn png_chunk(kind: &[u8; 4], data: &[u8]) -> Vec<u8> {
        let mut chunk = Vec::new();
        chunk.extend_from_slice(&u32::try_from(data.len()).unwrap().to_be_bytes());
        chunk.extend_from_slice(kind);
        chunk.extend_from_slice(data);
        let mut crc = u32::MAX;
        for byte in &chunk[4..] {
            crc ^= u32::from(*byte);
            for _ in 0..8 {
                crc = (crc >> 1) ^ (0xedb8_8320 & 0_u32.wrapping_sub(crc & 1));
            }
        }
        chunk.extend_from_slice(&(!crc).to_be_bytes());
        chunk
    }

    #[test]
    fn png_metadata_obeys_limits_during_decoder_construction() {
        let mut bytes = png_fixture();
        let mut text = b"Description\0".to_vec();
        text.extend_from_slice(&[b'x'; 4096]);
        // Signature (8 bytes) + complete IHDR (25 bytes), before IDAT.
        bytes.splice(33..33, png_chunk(b"tEXt", &text));
        assert!(
            bmux_raster::decode(
                &bytes,
                MAX_IMAGE_EDGE,
                MAX_IMAGE_EDGE,
                MAX_IMAGE_BYTES as u64
            )
            .is_ok()
        );
        assert!(bmux_raster::decode(&bytes, MAX_IMAGE_EDGE, MAX_IMAGE_EDGE, 1024).is_err());
    }

    #[test]
    fn damaged_png_after_valid_ihdr_does_not_admit_or_evict_warm_entry() {
        let bytes = png_fixture();
        let payload = ImagePayload::Png {
            bytes: bytes.clone().into(),
            width: 1,
            height: 1,
        };
        // One slot means admitting any damaged payload would evict the valid entry.
        let mut cache = ImageCache::bounded(4096, 1);
        cache.get(&payload).unwrap();
        let mut corrupt = bytes.clone();
        let idat = corrupt
            .windows(4)
            .position(|chunk| chunk == b"IDAT")
            .unwrap();
        corrupt[idat + 4] ^= 0xff;
        // Keep IHDR and the IDAT header but remove compressed data/trailer.
        let truncated = bytes[..idat + 4].to_vec();
        for damaged in [truncated, corrupt] {
            assert_eq!(&damaged[..33], &bytes[..33]);
            let bad = ImagePayload::Png {
                bytes: damaged.into(),
                width: 1,
                height: 1,
            };
            // Repeating the failed request must not find an admitted bad entry.
            for _ in 0..2 {
                assert!(cache.get(&bad).is_err());
                assert_eq!(rgba(&mut cache, &payload), (vec![1, 2, 3, 255], true));
            }
        }
    }

    #[test]
    fn png_header_dimensions_must_match_before_decode() {
        let bytes = png_fixture();
        let mut cache = ImageCache::default();
        assert!(
            cache
                .get(&ImagePayload::Png {
                    bytes: bytes.clone().into(),
                    width: 2,
                    height: 1,
                })
                .is_err()
        );
        let payload = ImagePayload::Png {
            bytes: bytes.into(),
            width: 1,
            height: 1,
        };
        assert_eq!(rgba(&mut cache, &payload), (vec![1, 2, 3, 255], false));
        assert_eq!(rgba(&mut cache, &payload), (vec![1, 2, 3, 255], true));
    }

    #[test]
    fn rgb_is_opaque_and_bad_lengths_rejected() {
        let payload = ImagePayload::Pixels {
            bytes: vec![10, 20, 30].into(),
            width: 1,
            height: 1,
            format: ImagePixelFormat::Rgb8,
        };
        assert_eq!(decode(&payload, || false).unwrap(), [10, 20, 30, 255]);
        assert!(
            decode(
                &ImagePayload::Pixels {
                    bytes: vec![].into(),
                    width: 1,
                    height: 1,
                    format: ImagePixelFormat::Rgba8
                },
                || false
            )
            .is_err()
        );
    }
    #[test]
    fn huge_declared_images_rejected_before_decode() {
        assert!(
            decode(
                &ImagePayload::Png {
                    bytes: vec![].into(),
                    width: u32::MAX,
                    height: 1
                },
                || false
            )
            .is_err()
        );
    }
}
