//! WebP decoding: the RIFF container (simple and extended `VP8X` files),
//! lossy `VP8` keyframes (RFC 6386), lossless `VP8L` (RFC 9649), and `ALPH`
//! alpha chunks, to straight-alpha RGBA8.
//!
//! The output matches libwebp's default decoding (`dwebp`) exactly: lossy
//! frames use its "fancy" chroma upsampling and fixed-point YUV to RGB
//! conversion. Animated files decode to their first frame placed on a
//! transparent canvas (the `ANIM` background color is ignored, as libwebp's
//! animation decoder and browsers do).
//!
//! Untrusted input never panics. Dimensions are checked against the caller's
//! limits before any image-sized allocation; decoder-owned tables and
//! sub-images are charged to a working budget (see [`decode`]).

mod alpha;
mod lossless;
mod lossy;
#[cfg(test)]
mod tests;

use crate::Raster;

/// Allocations the decoder may make beyond the output, at least this many bytes.
const MIN_WORK_BUDGET: u64 = 4 << 20;

/// Largest RIFF payload libwebp accepts.
const MAX_CHUNK_PAYLOAD: u32 = u32::MAX - 8 - 1;

/// Whether `bytes` starts with a WebP (`RIFF....WEBP`) signature.
#[must_use]
pub fn is_webp(bytes: &[u8]) -> bool {
    bytes.len() >= 12 && bytes.starts_with(b"RIFF") && &bytes[8..12] == b"WEBP"
}

/// Decode a WebP file to straight-alpha RGBA8.
///
/// Images wider than `max_width`, taller than `max_height`, or whose RGBA
/// output exceeds `max_alloc` bytes are rejected before decoding. Huffman
/// tables and lossless sub-images are charged to a separate working budget
/// of `max(max_alloc, 4 MiB)` bytes.
///
/// # Errors
/// Returns an error for malformed or unsupported files and exceeded limits.
pub fn decode(
    bytes: &[u8],
    max_width: u32,
    max_height: u32,
    max_alloc: u64,
) -> Result<Raster, String> {
    decode_image(bytes, max_width, max_height, max_alloc).map(|d| d.raster)
}

/// A decoded WebP image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Image {
    pub raster: Raster,
    /// Whether the file can contain transparency: a lossless image with its
    /// alpha hint set, a lossy image with an `ALPH` chunk, or an animation.
    /// Otherwise every alpha sample is 255.
    pub has_alpha: bool,
}

/// Caller limits plus the decoder's working budget.
#[derive(Clone, Copy)]
pub(crate) struct Limits {
    width: u32,
    height: u32,
    alloc: u64,
}

impl Limits {
    /// Bytes of RGBA output for a `w` x `h` image, if within the limits.
    pub(crate) fn rgba_len(self, w: u32, h: u32) -> Result<usize, String> {
        if w == 0 || h == 0 || w > self.width || h > self.height {
            return Err("image dimensions out of bounds".into());
        }
        (u64::from(w) * u64::from(h))
            .checked_mul(4)
            .filter(|&n| n <= self.alloc)
            .and_then(|n| usize::try_from(n).ok())
            .ok_or_else(|| "image exceeds allocation limit".into())
    }

    pub(crate) fn work_budget(self) -> u64 {
        self.alloc.max(MIN_WORK_BUDGET)
    }
}

/// A zeroed buffer of `len` elements, failing instead of aborting on exhaustion.
pub(crate) fn zeroed<T: Copy + Default>(len: usize) -> Result<Vec<T>, String> {
    let mut v = Vec::new();
    v.try_reserve_exact(len).map_err(|e| e.to_string())?;
    v.resize(len, T::default());
    Ok(v)
}

/// Decode a WebP file like [`decode`], also reporting whether it can contain
/// transparency.
///
/// # Errors
/// Returns an error for malformed or unsupported files and exceeded limits.
pub fn decode_image(
    bytes: &[u8],
    max_width: u32,
    max_height: u32,
    max_alloc: u64,
) -> Result<Image, String> {
    let limits = Limits {
        width: max_width,
        height: max_height,
        alloc: max_alloc,
    };
    let body = riff_body(bytes)?;
    let first = Chunk::parse(body, 0)?.ok_or("WebP file has no chunks")?;
    match &first.tag {
        b"VP8 " => lossy_image(&first, None, limits, None),
        b"VP8L" => lossless_image(&first, limits, None),
        b"VP8X" => extended(body, &first, limits),
        _ => Err("WebP file does not start with an image chunk".into()),
    }
}

/// The chunks after `WEBP`: limited to the declared RIFF size, and the rest of
/// the input (which libwebp lets an image bitstream run into).
fn riff_body(bytes: &[u8]) -> Result<Body<'_>, String> {
    if !is_webp(bytes) {
        return Err("not a WebP file".into());
    }
    let size = le32(&bytes[4..8]);
    if !(12..=MAX_CHUNK_PAYLOAD).contains(&size) {
        return Err("invalid RIFF size".into());
    }
    let end = usize::try_from(size)
        .ok()
        .and_then(|s| s.checked_add(8))
        .filter(|&end| end <= bytes.len())
        .ok_or("truncated WebP file")?;
    Ok(Body {
        riff: &bytes[12..end],
        all: &bytes[12..],
    })
}

/// A sequence of chunks, `riff`, within the input data `all` (`riff` is a prefix).
#[derive(Clone, Copy)]
struct Body<'a> {
    riff: &'a [u8],
    all: &'a [u8],
}

fn le32(b: &[u8]) -> u32 {
    u32::from_le_bytes([b[0], b[1], b[2], b[3]])
}

fn le24(b: &[u8]) -> u32 {
    u32::from(b[0]) | u32::from(b[1]) << 8 | u32::from(b[2]) << 16
}

/// One RIFF chunk: its tag, payload, the data from its payload to the end of
/// the input, and the offset of the chunk after it.
struct Chunk<'a> {
    tag: [u8; 4],
    payload: &'a [u8],
    tail: &'a [u8],
    next: usize,
}

impl<'a> Chunk<'a> {
    /// The chunk at `offset` in `data`, or `None` at the end of the data.
    fn parse(body: Body<'a>, offset: usize) -> Result<Option<Self>, String> {
        let data = body.riff;
        if offset >= data.len() {
            return Ok(None);
        }
        let header = data
            .get(offset..offset + 8)
            .ok_or("truncated WebP chunk header")?;
        let size = le32(&header[4..8]);
        if size > MAX_CHUNK_PAYLOAD {
            return Err("invalid WebP chunk size".into());
        }
        let start = offset + 8;
        let payload = usize::try_from(size)
            .ok()
            .and_then(|s| data.get(start..start.checked_add(s)?))
            .ok_or("truncated WebP chunk")?;
        // Chunks are padded to even sizes; a missing final pad byte is tolerated.
        let next = (start + payload.len() + (payload.len() & 1)).min(data.len());
        Ok(Some(Self {
            tag: [header[0], header[1], header[2], header[3]],
            payload,
            tail: &body.all[start..],
            next,
        }))
    }
}

const ANIMATION_FLAG: u8 = 0x02;

/// A `VP8X` file: a still image with optional `ALPH`, or an animation.
fn extended(body: Body<'_>, vp8x: &Chunk<'_>, limits: Limits) -> Result<Image, String> {
    let header = vp8x.payload;
    if header.len() != 10 {
        return Err("invalid VP8X chunk size".into());
    }
    let canvas_w = le24(&header[4..7]) + 1;
    let canvas_h = le24(&header[7..10]) + 1;
    if u64::from(canvas_w) * u64::from(canvas_h) >= 1 << 32 {
        return Err("WebP canvas is too large".into());
    }
    limits.rgba_len(canvas_w, canvas_h)?;
    let canvas = (canvas_w, canvas_h);
    if header[0] & ANIMATION_FLAG != 0 {
        return first_frame(body, vp8x.next, canvas, limits);
    }
    let (alph, image) = image_chunks(body, vp8x.next)?;
    match &image.tag {
        b"VP8 " => lossy_image(&image, alph, limits, Some(canvas)),
        _ => lossless_image(&image, limits, Some(canvas)),
    }
}

/// The last `ALPH` chunk before the first `VP8 ` / `VP8L` chunk, and that chunk.
fn image_chunks(body: Body<'_>, mut offset: usize) -> Result<(Option<&[u8]>, Chunk<'_>), String> {
    let mut alph = None;
    while let Some(chunk) = Chunk::parse(body, offset)? {
        match &chunk.tag {
            b"VP8 " | b"VP8L" => return Ok((alph, chunk)),
            b"ALPH" => alph = Some(chunk.payload),
            _ => {}
        }
        offset = chunk.next;
    }
    Err("WebP file has no image data".into())
}

/// The first `ANMF` frame of an animation, placed on a transparent canvas.
fn first_frame(
    body: Body<'_>,
    mut offset: usize,
    (canvas_w, canvas_h): (u32, u32),
    limits: Limits,
) -> Result<Image, String> {
    let frame = loop {
        let chunk = Chunk::parse(body, offset)?.ok_or("animated WebP has no frames")?;
        if &chunk.tag == b"ANMF" {
            break chunk.payload;
        }
        offset = chunk.next;
    };
    if frame.len() < 16 {
        return Err("truncated ANMF chunk".into());
    }
    let x = le24(&frame[0..3]) * 2;
    let y = le24(&frame[3..6]) * 2;
    let w = le24(&frame[6..9]) + 1;
    let h = le24(&frame[9..12]) + 1;
    if x + w > canvas_w || y + h > canvas_h {
        return Err("animation frame lies outside the canvas".into());
    }
    // A frame's bitstreams end with the frame.
    let frame = Body {
        riff: frame,
        all: frame,
    };
    let (alph, image) = image_chunks(frame, 16)?;
    let decoded = match &image.tag {
        b"VP8 " => lossy_image(&image, alph, limits, Some((w, h)))?,
        _ => lossless_image(&image, limits, Some((w, h)))?,
    };
    let len = limits.rgba_len(canvas_w, canvas_h)?;
    let mut rgba = zeroed::<u8>(len)?;
    let (cw, fw) = (canvas_w as usize * 4, w as usize * 4);
    for (row, src) in decoded.raster.rgba.chunks_exact(fw).enumerate() {
        let start = (y as usize + row) * cw + x as usize * 4;
        rgba[start..start + fw].copy_from_slice(src);
    }
    Ok(Image {
        raster: Raster {
            width: canvas_w,
            height: canvas_h,
            rgba,
        },
        has_alpha: true,
    })
}

fn check_size(w: u32, h: u32, expected: Option<(u32, u32)>) -> Result<(), String> {
    match expected {
        Some(size) if size != (w, h) => {
            Err("WebP bitstream size does not match its container".into())
        }
        _ => Ok(()),
    }
}

/// Decode a `VP8L` chunk. Like libwebp, the bitstream may read past the chunk
/// into the rest of the input.
fn lossless_image(
    chunk: &Chunk<'_>,
    limits: Limits,
    expected: Option<(u32, u32)>,
) -> Result<Image, String> {
    let (w, h, has_alpha) = lossless::header(chunk.payload)?;
    check_size(w, h, expected)?;
    let len = limits.rgba_len(w, h)?;
    let argb = lossless::decode(chunk.tail, limits)?;
    let mut rgba = zeroed::<u8>(len)?;
    for (out, &p) in rgba.as_chunks_mut::<4>().0.iter_mut().zip(&argb) {
        let [b, g, r, a] = p.to_le_bytes();
        *out = [r, g, b, a];
    }
    Ok(Image {
        raster: Raster {
            width: w,
            height: h,
            rgba,
        },
        has_alpha,
    })
}

/// Decode a `VP8 ` chunk and its `ALPH` chunk. Like libwebp, the last token
/// partition extends to the end of the input.
fn lossy_image(
    chunk: &Chunk<'_>,
    alph: Option<&[u8]>,
    limits: Limits,
    expected: Option<(u32, u32)>,
) -> Result<Image, String> {
    let (w, h) = lossy::dimensions(chunk.payload)?;
    check_size(w, h, expected)?;
    let len = limits.rgba_len(w, h)?;
    let mut rgba = zeroed::<u8>(len)?;
    lossy::decode(chunk.tail, &mut rgba)?;
    if let Some(alph) = alph {
        let alpha = alpha::decode(alph, w, h, limits)?;
        for (px, a) in rgba.as_chunks_mut::<4>().0.iter_mut().zip(alpha) {
            px[3] = a;
        }
    }
    Ok(Image {
        raster: Raster {
            width: w,
            height: h,
            rgba,
        },
        has_alpha: alph.is_some(),
    })
}
