//! PNG decoding: the first frame (the IDAT image), with palettes, low bit depths and
//! transparency keys expanded to whole-byte samples (8 bits, or 16 kept as 16).

use std::borrow::Cow;

use switchy_deflate::checksum::crc32;
use switchy_deflate::{Format, Inflater, Status, inflate::HISTORY};

use super::filter::unfilter;
use super::{ColorType, SIGNATURE};

/// What decoding the metadata may allocate, and which metadata to read. Decoders that read
/// metadata keep it within `budget` along with one output row, as libpng-style readers do.
#[derive(Debug, Clone, Copy)]
pub struct Options {
    pub max_width: u32,
    pub max_height: u32,
    /// Bytes the decoder's metadata and its row buffer may use.
    pub budget: u64,
    /// Read textual metadata (`tEXt`, `zTXt`, `iTXt`), counting it against the budget.
    pub text: bool,
    /// Read the embedded color profile (`iCCP`), counting it against the budget.
    pub icc_profile: bool,
}

/// The image header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Header {
    pub width: u32,
    pub height: u32,
    pub bit_depth: u8,
    pub color: ColorType,
    pub interlaced: bool,
}

/// A rectangle of an image's pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Region {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

/// Decoded sample layout: channels per pixel and bytes per sample (1, or 2 in PNG's
/// big-endian order).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Layout {
    pub color: ColorType,
    pub sixteen_bit: bool,
}

impl Layout {
    #[must_use]
    pub const fn bytes_per_pixel(self) -> usize {
        self.color.channels() * if self.sixteen_bit { 2 } else { 1 }
    }
}

/// Why a PNG could not be decoded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// The data is not a well-formed PNG.
    Format(&'static str),
    /// The image exceeds the caller's dimension or allocation limits.
    Limits(&'static str),
    /// The caller cancelled decoding.
    Cancelled,
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Format(message) => write!(f, "invalid PNG: {message}"),
            Self::Limits(message) => write!(f, "PNG exceeds limits: {message}"),
            Self::Cancelled => f.write_str("PNG decoding cancelled"),
        }
    }
}

impl std::error::Error for Error {}

impl From<switchy_deflate::InflateError> for Error {
    fn from(_: switchy_deflate::InflateError) -> Self {
        Self::Format("corrupt compressed image data")
    }
}

/// The capacity a libpng-style reader's chunk buffer starts with (not counted as metadata).
const CHUNK_BUFFER: u64 = 128;

/// Metadata accounting: the chunk buffer grows by doubling (each growth counted), and some
/// chunks also count the copies they keep.
struct Budget {
    remaining: u64,
    chunk_capacity: u64,
}

impl Budget {
    fn reserve(&mut self, bytes: u64) -> Result<(), Error> {
        self.remaining = self
            .remaining
            .checked_sub(bytes)
            .ok_or(Error::Limits("metadata exceeds allocation limit"))?;
        Ok(())
    }

    fn buffer_chunk(&mut self, len: u64) -> Result<(), Error> {
        while self.chunk_capacity < len {
            if self.remaining == 0 {
                return Err(Error::Limits("metadata exceeds allocation limit"));
            }
            let grow = self.chunk_capacity.min(self.remaining);
            self.remaining -= grow;
            self.chunk_capacity += grow;
        }
        Ok(())
    }
}

/// Ancillary chunks a reader buffers whole, with the lengths it accepts.
fn buffered_length(kind: [u8; 4], options: &Options) -> Option<std::ops::RangeInclusive<u32>> {
    Some(match &kind {
        b"sBIT" => 1..=4,
        b"tRNS" => 1..=256,
        b"pHYs" => 9..=9,
        b"gAMA" | b"cICP" => 4..=4,
        b"acTL" | b"cLLI" => 8..=8,
        b"cHRM" => 32..=32,
        b"sRGB" => 1..=1,
        b"mDCV" => 24..=24,
        b"bKGD" => 1..=6,
        b"eXIf" => 0..=u32::MAX >> 1,
        b"iCCP" if options.icc_profile => 0..=u32::MAX >> 1,
        b"tEXt" | b"zTXt" | b"iTXt" if options.text => 0..=u32::MAX >> 1,
        _ => return None,
    })
}

struct Chunk<'a> {
    data: &'a [u8],
    crc_ok: bool,
}

/// Chunks in file order, each checked against its CRC.
struct Chunks<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Chunks<'a> {
    /// The next chunk's length and type, if the input holds them.
    fn peek_header(&self) -> Option<(u32, [u8; 4])> {
        let header = self.bytes.get(self.pos..self.pos + 8)?;
        Some((
            u32::from_be_bytes([header[0], header[1], header[2], header[3]]),
            [header[4], header[5], header[6], header[7]],
        ))
    }

    fn next(&mut self) -> Result<Chunk<'a>, Error> {
        let (len, _) = self.peek_header().ok_or(Error::Format("truncated chunk"))?;
        if len > 0x7fff_ffff {
            return Err(Error::Format("chunk length out of range"));
        }
        let start = self.pos + 8;
        let end = start + len as usize;
        let stored = self
            .bytes
            .get(end..end + 4)
            .ok_or(Error::Format("truncated chunk"))?;
        let crc_ok = crc32(&self.bytes[self.pos + 4..end]).to_be_bytes() == stored;
        self.pos = end + 4;
        Ok(Chunk {
            data: &self.bytes[start..end],
            crc_ok,
        })
    }
}

const fn is_critical(kind: [u8; 4]) -> bool {
    kind[0] & 0x20 == 0
}

/// Transparency: a key sample (gray or RGB, at the image's sample size) or palette alphas.
#[derive(Debug, Clone)]
enum Transparency {
    None,
    Key(Vec<u8>),
    Palette,
}

/// A conversion from decoded samples to another layout.
type Convert<'a> = dyn Fn(&[u8], &mut [u8]) + 'a;

/// A PNG decoder for one image, set up by reading everything before the image data.
pub struct Decoder<'a> {
    header: Header,
    layout: Layout,
    /// RGBA for each palette index, or why the palette is unusable (which matters only
    /// when decoding an indexed image, as for a streaming reader).
    palette: Result<Box<[[u8; 4]; 256]>, Error>,
    transparency: Transparency,
    bytes: &'a [u8],
    /// Where the IDAT run starts.
    image_data_at: usize,
}

impl<'a> Decoder<'a> {
    /// Read the header and the metadata before the image data.
    ///
    /// # Errors
    /// Fails for malformed data, dimensions over the limits, or metadata over the budget.
    pub fn new(bytes: &'a [u8], options: &Options) -> Result<Self, Error> {
        let header = read_header(bytes)?;
        if header.width > options.max_width || header.height > options.max_height {
            return Err(Error::Limits("dimensions exceed limit"));
        }
        let mut chunks = Chunks {
            bytes,
            pos: SIGNATURE.len(),
        };
        let mut budget = Budget {
            remaining: options.budget,
            chunk_capacity: CHUNK_BUFFER,
        };
        let mut palette: Option<&[u8]> = None;
        let mut trns: Option<&[u8]> = None;
        let mut frame_controls = 0_u32;
        let mut icc_seen = false;
        loop {
            let Some((len, kind)) = chunks.peek_header() else {
                return Err(Error::Format("missing image data"));
            };
            if &kind == b"IDAT" {
                break;
            }
            if &kind == b"fdAT" {
                return Err(Error::Format("animation frame data before the image data"));
            }
            if &kind == b"IEND" && len == 0 {
                return Err(Error::Format("missing image data"));
            }
            let critical = is_critical(kind);
            let buffered = match &kind {
                b"IHDR" | b"PLTE" | b"IEND" => {
                    let allowed = match &kind {
                        b"IHDR" => 13..=13,
                        b"PLTE" => 3..=768,
                        _ => 0..=0,
                    };
                    if !allowed.contains(&len) {
                        return Err(Error::Format("critical chunk has the wrong length"));
                    }
                    true
                }
                b"fcTL" => {
                    if len != 26 {
                        return Err(Error::Format("critical chunk has the wrong length"));
                    }
                    true
                }
                _ if critical => return Err(Error::Format("unrecognized critical chunk")),
                _ => buffered_length(kind, options).is_some_and(|range| range.contains(&len)),
            };
            if buffered {
                budget.buffer_chunk(u64::from(len))?;
            }
            let chunk = chunks.next()?;
            if !chunk.crc_ok {
                if critical {
                    return Err(Error::Format("chunk CRC mismatch"));
                }
                continue;
            }
            if !buffered {
                continue;
            }
            match &kind {
                b"IHDR" if chunks.pos != SIGNATURE.len() + 25 => {
                    return Err(Error::Format("duplicate IHDR"));
                }
                b"PLTE" => {
                    if palette.replace(chunk.data).is_some() {
                        return Err(Error::Format("duplicate PLTE"));
                    }
                }
                b"tRNS" if trns.is_none() => {
                    trns = transparency_chunk(&header, chunk.data, palette)
                }
                b"fcTL" => {
                    frame_control(&header, chunk.data, frame_controls)?;
                    frame_controls += 1;
                }
                b"iCCP" if !std::mem::replace(&mut icc_seen, true) => {
                    icc_profile(chunk.data, &mut budget);
                }
                b"tEXt" | b"zTXt" | b"iTXt" => budget.reserve(u64::from(len))?,
                _ => {}
            }
        }
        let transparency = match trns {
            None => Transparency::None,
            Some(_) if header.color == ColorType::Indexed => Transparency::Palette,
            Some(key) => Transparency::Key(transparency_key(&header, key)),
        };
        let layout = output_layout(&header, !matches!(transparency, Transparency::None));
        let rgba_palette = palette
            .ok_or(Error::Format("indexed image without a palette"))
            .and_then(|palette| rgba_palette(palette, trns))
            .map(Box::new);
        budget.reserve(row_bytes(layout, header.width).ok_or(Error::Limits("row too large"))?)?;
        Ok(Self {
            header,
            layout,
            palette: rgba_palette,
            transparency,
            bytes,
            image_data_at: chunks.pos,
        })
    }

    #[must_use]
    pub const fn header(&self) -> &Header {
        &self.header
    }

    /// The layout of decoded samples.
    #[must_use]
    pub const fn layout(&self) -> Layout {
        self.layout
    }

    /// Bytes of decoded samples, if addressable.
    #[must_use]
    pub fn output_len(&self) -> Option<usize> {
        usize::try_from(row_bytes(self.layout, self.header.width)?)
            .ok()?
            .checked_mul(usize::try_from(self.header.height).ok()?)
            .filter(|&n| n <= isize::MAX as usize)
    }

    /// Decode the image into `out` (exactly [`Decoder::output_len`] bytes), rows top to
    /// bottom, polling `cancelled` before each stored row.
    ///
    /// # Errors
    /// Fails for corrupt image data, or with [`Error::Cancelled`].
    pub fn decode_into(
        &self,
        out: &mut [u8],
        cancelled: impl FnMut() -> bool,
    ) -> Result<(), Error> {
        self.decode_rows(out, None, cancelled)
    }

    /// Decode an eight-bit image straight to RGBA8 (`width * height * 4` bytes).
    ///
    /// # Errors
    /// Fails for sixteen-bit images, corrupt image data, or with [`Error::Cancelled`].
    pub fn decode_rgba8_into(
        &self,
        out: &mut [u8],
        cancelled: impl FnMut() -> bool,
    ) -> Result<(), Error> {
        if self.layout.sixteen_bit {
            return Err(Error::Limits("sixteen-bit samples do not fit RGBA8"));
        }
        let color = self.layout.color;
        self.decode_rows(
            out,
            Some((4, &move |native: &[u8], rgba: &mut [u8]| {
                to_rgba8(color, native, rgba)
            })),
            cancelled,
        )
    }

    /// Decode an eight-bit, not interlaced image to RGBA8 a strip of rows at a time: `strip` is
    /// filled with as many as fit (at least one) and given to `each` with the number of its
    /// first row, the last strip with those left. Polls `cancelled` before each row.
    ///
    /// # Errors
    /// Fails for other images, a strip too small for a row, corrupt image data, or with
    /// [`Error::Cancelled`]. Strips before the failure have been given out by then.
    pub fn decode_rgba8_strips(
        &self,
        strip: &mut [u8],
        mut cancelled: impl FnMut() -> bool,
        mut each: impl FnMut(u32, &mut [u8]),
    ) -> Result<(), Error> {
        let h = &self.header;
        if h.interlaced || self.layout.sixteen_bit {
            return Err(Error::Limits("not an image of eight-bit rows in order"));
        }
        let width = h.width as usize;
        let stride = width * 4;
        let fit = strip.len() / stride;
        if fit == 0 {
            return Err(Error::Limits("no room for a row"));
        }
        let image_data = image_data(&mut Chunks {
            bytes: self.bytes,
            pos: self.image_data_at,
        })?;
        let raw_bits = usize::from(h.bit_depth) * h.color.channels();
        let raw_len = (width * raw_bits).div_ceil(8);
        let transform = self.transform()?;
        let mut rows = Rows::new(&image_data, self.filtered_len());
        let mut prev = vec![0_u8; raw_len];
        let mut current = vec![0_u8; raw_len];
        let mut native = vec![0_u8; width * self.layout.bytes_per_pixel()];
        let height = h.height as usize;
        for first in (0..height).step_by(fit) {
            let strip = &mut strip[..fit.min(height - first) * stride];
            for row in strip.chunks_exact_mut(stride) {
                if cancelled() {
                    return Err(Error::Cancelled);
                }
                let filtered = rows.next(raw_len + 1)?;
                unfilter(
                    filtered[0],
                    raw_bits.div_ceil(8),
                    &filtered[1..],
                    &prev,
                    &mut current,
                )
                .map_err(Error::Format)?;
                if matches!(transform, Transform::Copy) {
                    to_rgba8(self.layout.color, &current, row);
                } else {
                    transform.apply(&current, &mut native, width);
                    to_rgba8(self.layout.color, &native, row);
                }
                std::mem::swap(&mut prev, &mut current);
            }
            each(first as u32, strip);
        }
        Ok(())
    }

    /// Decode the pixels of `region` to RGBA8 (`region.width * region.height * 4` bytes of `out`),
    /// polling `cancelled` before each stored row. Only rows are in memory besides, never the
    /// whole image; what an image that is not interlaced stores below the region is not read.
    ///
    /// # Errors
    /// Fails for a region outside the image, corrupt image data, or with [`Error::Cancelled`].
    pub fn decode_rgba8_region(
        &self,
        region: Region,
        out: &mut [u8],
        mut cancelled: impl FnMut() -> bool,
    ) -> Result<(), Error> {
        let h = &self.header;
        let inside = |start: u32, len: u32, size: u32| {
            len > 0 && start.checked_add(len).is_some_and(|end| end <= size)
        };
        if !inside(region.x, region.width, h.width) || !inside(region.y, region.height, h.height) {
            return Err(Error::Limits("region outside the image"));
        }
        if self.output_len().is_none() {
            return Err(Error::Limits("image too large"));
        }
        let (left, top) = (region.x as usize, region.y as usize);
        let right = left + region.width as usize;
        let bottom = top + region.height as usize;
        let stride = region.width as usize * 4;
        if Some(out.len()) != stride.checked_mul(region.height as usize) {
            return Err(Error::Limits("output buffer size mismatch"));
        }
        let image_data = image_data(&mut Chunks {
            bytes: self.bytes,
            pos: self.image_data_at,
        })?;
        let raw_bits = usize::from(h.bit_depth) * h.color.channels();
        let transform = self.transform()?;
        let samples = self.layout.color.channels();
        let mut rows = Rows::new(&image_data, self.filtered_len());
        for pass in passes(h.interlaced) {
            let width = pass.count(h.width as usize, pass.x0, pass.dx);
            let height = pass.count(h.height as usize, pass.y0, pass.dy);
            if width == 0 || height == 0 {
                continue;
            }
            let raw_len = (width * raw_bits).div_ceil(8);
            let mut prev = vec![0_u8; raw_len];
            let mut current = vec![0_u8; raw_len];
            let mut native = vec![0_u8; width * self.layout.bytes_per_pixel()];
            let mut rgba = vec![0_u8; width * 4];
            for row in 0..height {
                let y = pass.y0 + row * pass.dy;
                if y >= bottom && !h.interlaced {
                    break;
                }
                if cancelled() {
                    return Err(Error::Cancelled);
                }
                let filtered = rows.next(raw_len + 1)?;
                if y >= bottom {
                    // The next pass comes after it.
                    continue;
                }
                unfilter(
                    filtered[0],
                    raw_bits.div_ceil(8),
                    &filtered[1..],
                    &prev,
                    &mut current,
                )
                .map_err(Error::Format)?;
                if y >= top {
                    transform.apply(&current, &mut native, width);
                    if self.layout.sixteen_bit {
                        for sample in 0..width * samples {
                            native[sample] =
                                nearest_8_bit([native[2 * sample], native[2 * sample + 1]]);
                        }
                    }
                    to_rgba8(self.layout.color, &native[..width * samples], &mut rgba);
                    let shown = &mut out[(y - top) * stride..][..stride];
                    if pass.dx == 1 {
                        shown.copy_from_slice(&rgba[left * 4..right * 4]);
                    } else {
                        for (column, pixel) in rgba.as_chunks::<4>().0.iter().enumerate() {
                            let x = pass.x0 + column * pass.dx;
                            if (left..right).contains(&x) {
                                shown[(x - left) * 4..][..4].copy_from_slice(pixel);
                            }
                        }
                    }
                }
                std::mem::swap(&mut prev, &mut current);
            }
        }
        Ok(())
    }

    /// Bytes of the image's filtered rows, all passes together.
    fn filtered_len(&self) -> usize {
        let h = &self.header;
        let raw_bits = usize::from(h.bit_depth) * h.color.channels();
        passes(h.interlaced)
            .iter()
            .map(|pass| {
                let width = pass.count(h.width as usize, pass.x0, pass.dx);
                let height = pass.count(h.height as usize, pass.y0, pass.dy);
                if width == 0 {
                    0
                } else {
                    ((width * raw_bits).div_ceil(8) + 1) * height
                }
            })
            .sum()
    }

    /// Decode rows into `out`: native samples, or converted to `(bytes per pixel,
    /// conversion)`.
    fn decode_rows(
        &self,
        out: &mut [u8],
        convert: Option<(usize, &Convert<'_>)>,
        mut cancelled: impl FnMut() -> bool,
    ) -> Result<(), Error> {
        let h = &self.header;
        let native_pixel = self.layout.bytes_per_pixel();
        let pixel = convert.map_or(native_pixel, |(pixel, _)| pixel);
        let stride = pixel * h.width as usize;
        if Some(out.len()) != stride.checked_mul(h.height as usize) {
            return Err(Error::Limits("output buffer size mismatch"));
        }
        let image_data = image_data(&mut Chunks {
            bytes: self.bytes,
            pos: self.image_data_at,
        })?;
        let raw_bits = usize::from(h.bit_depth) * h.color.channels();
        let mut rows = Rows::new(&image_data, self.filtered_len());
        let bpp = raw_bits.div_ceil(8);
        let transform = self.transform()?;
        // Rows already in the output layout unfilter straight into place, against the
        // row above them.
        let in_place = !h.interlaced
            && matches!(transform, Transform::Copy)
            && (convert.is_none() || self.layout.color == ColorType::Rgba);
        if in_place {
            for y in 0..h.height as usize {
                if cancelled() {
                    return Err(Error::Cancelled);
                }
                let filtered = rows.next(stride + 1)?;
                let (above, rest) = out.split_at_mut(y * stride);
                let row = &mut rest[..stride];
                let prev = if y == 0 {
                    None
                } else {
                    Some(&above[(y - 1) * stride..])
                };
                match prev {
                    Some(prev) => unfilter(filtered[0], bpp, &filtered[1..], prev, row),
                    None => unfilter(filtered[0], bpp, &filtered[1..], &vec![0; stride], row),
                }
                .map_err(Error::Format)?;
            }
            return Ok(());
        }
        for pass in passes(h.interlaced) {
            let width = pass.count(h.width as usize, pass.x0, pass.dx);
            let height = pass.count(h.height as usize, pass.y0, pass.dy);
            if width == 0 || height == 0 {
                continue;
            }
            let raw_len = (width * raw_bits).div_ceil(8);
            let mut prev = vec![0_u8; raw_len];
            let mut current = vec![0_u8; raw_len];
            let mut native = vec![0_u8; width * native_pixel];
            let mut converted = vec![0_u8; if pass.dx == 1 { 0 } else { width * pixel }];
            for y in 0..height {
                if cancelled() {
                    return Err(Error::Cancelled);
                }
                let filtered = rows.next(raw_len + 1)?;
                unfilter(filtered[0], bpp, &filtered[1..], &prev, &mut current)
                    .map_err(Error::Format)?;
                let out_y = pass.y0 + y * pass.dy;
                let row = &mut out[out_y * stride..(out_y + 1) * stride];
                let whole_row = pass.dx == 1;
                match (convert, whole_row) {
                    (None, true) => transform.apply(&current, row, width),
                    (None, false) => transform.apply(&current, &mut native, width),
                    (Some((_, convert)), true) => {
                        transform.apply(&current, &mut native, width);
                        convert(&native, row);
                    }
                    (Some((_, convert)), false) => {
                        transform.apply(&current, &mut native, width);
                        convert(&native, &mut converted);
                    }
                }
                if !whole_row {
                    let pixels = if convert.is_some() {
                        &converted
                    } else {
                        &native
                    };
                    for (x, sample) in pixels.chunks_exact(pixel).enumerate() {
                        let at = (pass.x0 + x * pass.dx) * pixel;
                        row[at..at + pixel].copy_from_slice(sample);
                    }
                }
                std::mem::swap(&mut prev, &mut current);
            }
        }
        Ok(())
    }

    fn transform(&self) -> Result<Transform<'_>, Error> {
        let h = &self.header;
        Ok(match (&h.color, &self.transparency) {
            (ColorType::Indexed, transparency) => Transform::Palette {
                depth: h.bit_depth,
                palette: self.palette.as_ref().map_err(Clone::clone)?,
                alpha: !matches!(transparency, Transparency::None),
            },
            (ColorType::Gray | ColorType::GrayAlpha, transparency) if h.bit_depth < 8 => {
                Transform::LowGray {
                    depth: h.bit_depth,
                    key: match transparency {
                        Transparency::Key(key) => Some(key[0]),
                        _ => None,
                    },
                }
            }
            (ColorType::Gray | ColorType::Rgb, Transparency::Key(key)) => Transform::Key {
                alpha_bytes: if h.bit_depth == 16 { 2 } else { 1 },
                key,
            },
            _ => Transform::Copy,
        })
    }
}

/// The eight-bit sample nearest to a sixteen-bit one, as PNG stores it.
pub(super) const fn nearest_8_bit(sample: [u8; 2]) -> u8 {
    ((u16::from_be_bytes(sample) as u32 + 128) / 257) as u8
}

fn read_header(bytes: &[u8]) -> Result<Header, Error> {
    if !bytes.starts_with(&SIGNATURE) {
        return Err(Error::Format("invalid signature"));
    }
    let mut chunks = Chunks {
        bytes,
        pos: SIGNATURE.len(),
    };
    let (len, kind) = chunks
        .peek_header()
        .ok_or(Error::Format("truncated header"))?;
    if &kind != b"IHDR" {
        return Err(Error::Format("first chunk is not IHDR"));
    }
    if len != 13 {
        return Err(Error::Format("critical chunk has the wrong length"));
    }
    let chunk = chunks.next()?;
    if !chunk.crc_ok {
        return Err(Error::Format("chunk CRC mismatch"));
    }
    let d = chunk.data;
    let width = u32::from_be_bytes([d[0], d[1], d[2], d[3]]);
    let height = u32::from_be_bytes([d[4], d[5], d[6], d[7]]);
    if width == 0 || height == 0 {
        return Err(Error::Format("zero dimensions"));
    }
    let bit_depth = d[8];
    let color = ColorType::from_code(d[9]).ok_or(Error::Format("invalid color type"))?;
    if !color.allows_depth(bit_depth) {
        return Err(Error::Format("invalid bit depth for color type"));
    }
    if d[10] != 0 || d[11] != 0 {
        return Err(Error::Format("unknown compression or filter method"));
    }
    let interlaced = match d[12] {
        0 => false,
        1 => true,
        _ => return Err(Error::Format("unknown interlace method")),
    };
    Ok(Header {
        width,
        height,
        bit_depth,
        color,
        interlaced,
    })
}

/// A usable tRNS chunk (others are ignored, as for any malformed ancillary chunk).
fn transparency_chunk<'a>(
    header: &Header,
    data: &'a [u8],
    palette: Option<&[u8]>,
) -> Option<&'a [u8]> {
    let usable = match header.color {
        ColorType::Gray => data.len() >= 2,
        ColorType::Rgb => data.len() >= 6,
        ColorType::Indexed => palette.is_some(),
        ColorType::GrayAlpha | ColorType::Rgba => false,
    };
    usable.then_some(data)
}

/// The transparency key as decoded samples: each 16-bit sample whole, or its low byte.
fn transparency_key(header: &Header, data: &[u8]) -> Vec<u8> {
    let samples = header.color.channels();
    if header.bit_depth == 16 {
        data[..2 * samples].to_vec()
    } else {
        (0..samples).map(|i| data[2 * i + 1]).collect()
    }
}

/// Check an fcTL chunk before the image data: it must describe the whole image, first.
fn frame_control(header: &Header, data: &[u8], expected_sequence: u32) -> Result<(), Error> {
    let word = |i: usize| u32::from_be_bytes([data[i], data[i + 1], data[i + 2], data[i + 3]]);
    if word(0) != expected_sequence {
        return Err(Error::Format("animation chunks out of order"));
    }
    let (width, height, x, y) = (word(4), word(8), word(12), word(16));
    if data[24] > 2 || data[25] > 1 {
        return Err(Error::Format("invalid animation frame operation"));
    }
    if width == 0
        || height == 0
        || x != 0
        || y != 0
        || width != header.width
        || height != header.height
    {
        return Err(Error::Format(
            "default image frame bounds differ from the image",
        ));
    }
    Ok(())
}

/// Count a well-formed embedded color profile's decompressed size against the budget, when
/// it fits (a profile that does not fit, or is malformed, is ignored).
fn icc_profile(data: &[u8], budget: &mut Budget) {
    let Some(name_end) = data.iter().take(81).position(|&b| b == 0) else {
        return;
    };
    if name_end == 0 || data.get(name_end + 1) != Some(&0) {
        return;
    }
    let limit = usize::try_from(budget.remaining).unwrap_or(usize::MAX);
    if let Ok(profile) = switchy_deflate::decompress(Format::Zlib, &data[name_end + 2..], limit) {
        let _ = budget.reserve(profile.len() as u64);
    }
}

fn output_layout(header: &Header, transparency: bool) -> Layout {
    let color = match header.color {
        ColorType::Indexed if transparency => ColorType::Rgba,
        ColorType::Indexed => ColorType::Rgb,
        ColorType::Gray if transparency => ColorType::GrayAlpha,
        ColorType::Rgb if transparency => ColorType::Rgba,
        other => other,
    };
    Layout {
        color,
        sixteen_bit: header.bit_depth == 16 && header.color != ColorType::Indexed,
    }
}

fn row_bytes(layout: Layout, width: u32) -> Option<u64> {
    u64::from(width).checked_mul(layout.bytes_per_pixel() as u64)
}

/// Palette entries as RGBA: transparency applies when it covers no more entries than the
/// palette has; unused indices are opaque black.
fn rgba_palette(palette: &[u8], trns: Option<&[u8]>) -> Result<[[u8; 4]; 256], Error> {
    if !palette.len().is_multiple_of(3) {
        return Err(Error::Format(
            "palette length is not a whole number of entries",
        ));
    }
    let entries = palette.len() / 3;
    let alphas = trns.filter(|t| t.len() <= entries).unwrap_or(&[]);
    let mut rgba = [[0, 0, 0, 0xff]; 256];
    for (i, rgb) in palette.as_chunks::<3>().0.iter().enumerate() {
        rgba[i] = [
            rgb[0],
            rgb[1],
            rgb[2],
            alphas.get(i).copied().unwrap_or(0xff),
        ];
    }
    Ok(rgba)
}

/// The image data of the IDAT run: every chunk must be whole and intact, and the next
/// chunk's header present (a reader finds the run's end there).
fn image_data<'a>(chunks: &mut Chunks<'a>) -> Result<Cow<'a, [u8]>, Error> {
    let mut parts = Vec::new();
    loop {
        match chunks.peek_header() {
            Some((_, kind)) if &kind == b"IDAT" => {
                let chunk = chunks.next()?;
                if !chunk.crc_ok {
                    return Err(Error::Format("chunk CRC mismatch"));
                }
                parts.push(chunk.data);
            }
            Some(_) => break,
            None => return Err(Error::Format("truncated chunk")),
        }
    }
    Ok(match parts.as_slice() {
        [single] => Cow::Borrowed(*single),
        _ => Cow::Owned(parts.concat()),
    })
}

/// Filtered rows, inflated on demand through a recycled window.
struct Rows<'d> {
    data: &'d [u8],
    total: usize,
    inflater: Inflater,
    window: Vec<u8>,
    filled: usize,
    consumed: usize,
    /// Why no more data will come: the stream ended, or broke. Rows already inflated are
    /// still served (as a streaming reader would have them by then).
    ended: Option<Error>,
}

/// Inflate this much beyond the history at a time.
const STEP: usize = 256 * 1024;

impl<'d> Rows<'d> {
    /// Rows of `data`, `total` filtered bytes in all.
    fn new(data: &'d [u8], total: usize) -> Self {
        Self {
            data,
            total,
            inflater: Inflater::new(Format::Zlib).ignoring_checksum(),
            window: Vec::new(),
            filled: 0,
            consumed: 0,
            ended: None,
        }
    }

    fn next(&mut self, len: usize) -> Result<&[u8], Error> {
        while self.filled - self.consumed < len {
            if let Some(error) = &self.ended {
                return Err(error.clone());
            }
            // No more room than the whole image needs (with slack for the inflater's
            // whole-word writes).
            let wanted = (HISTORY + STEP.max(2 * len)).min(self.total.saturating_add(512));
            if self.window.len() < wanted {
                self.window.resize(wanted, 0);
            }
            if self.filled == self.window.len() {
                // Keep the inflater's history and the unread part of the current row.
                let keep = self.consumed.min(self.filled.saturating_sub(HISTORY));
                self.window.copy_within(keep..self.filled, 0);
                self.filled -= keep;
                self.consumed -= keep;
            }
            match self
                .inflater
                .inflate(self.data, &mut self.window, &mut self.filled)
            {
                Ok(Status::OutputFull) => {}
                Ok(Status::Done) => self.ended = Some(Error::Format("image data ends early")),
                Err(error) => self.ended = Some(error.into()),
            }
        }
        let row = &self.window[self.consumed..self.consumed + len];
        self.consumed += len;
        Ok(row)
    }
}

/// One Adam7 pass (or the whole image): first pixel and step on each axis.
#[derive(Clone, Copy)]
struct Pass {
    x0: usize,
    y0: usize,
    dx: usize,
    dy: usize,
}

impl Pass {
    const fn count(self, size: usize, start: usize, step: usize) -> usize {
        if size > start {
            (size - start).div_ceil(step)
        } else {
            0
        }
    }
}

const ADAM7: [Pass; 7] = [
    Pass {
        x0: 0,
        y0: 0,
        dx: 8,
        dy: 8,
    },
    Pass {
        x0: 4,
        y0: 0,
        dx: 8,
        dy: 8,
    },
    Pass {
        x0: 0,
        y0: 4,
        dx: 4,
        dy: 8,
    },
    Pass {
        x0: 2,
        y0: 0,
        dx: 4,
        dy: 4,
    },
    Pass {
        x0: 0,
        y0: 2,
        dx: 2,
        dy: 4,
    },
    Pass {
        x0: 1,
        y0: 0,
        dx: 2,
        dy: 2,
    },
    Pass {
        x0: 0,
        y0: 1,
        dx: 1,
        dy: 2,
    },
];

fn passes(interlaced: bool) -> &'static [Pass] {
    if interlaced {
        &ADAM7
    } else {
        &[Pass {
            x0: 0,
            y0: 0,
            dx: 1,
            dy: 1,
        }]
    }
}

/// From raw samples of one row to the decoded layout.
enum Transform<'p> {
    Copy,
    /// Palette indices of `depth` bits to RGB or RGBA.
    Palette {
        depth: u8,
        palette: &'p [[u8; 4]; 256],
        alpha: bool,
    },
    /// Gray of fewer than 8 bits scaled to 8, with alpha if a key is given.
    LowGray {
        depth: u8,
        key: Option<u8>,
    },
    /// Gray or RGB with an alpha channel (of the sample size) from a transparency key.
    Key {
        alpha_bytes: usize,
        key: &'p [u8],
    },
}

/// The `width` samples of `depth` bits packed in `row`, most significant first.
fn unpacked(row: &[u8], depth: u8, width: usize) -> impl Iterator<Item = u8> + '_ {
    let per_byte = 8 / usize::from(depth);
    let mask = ((1_u16 << depth) - 1) as u8;
    (0..width).map(move |i| {
        let shift = 8 - usize::from(depth) * (i % per_byte + 1);
        (row[i / per_byte] >> shift) & mask
    })
}

impl Transform<'_> {
    fn apply(&self, row: &[u8], out: &mut [u8], width: usize) {
        match *self {
            Self::Copy => out.copy_from_slice(row),
            Self::Palette {
                depth,
                palette,
                alpha,
            } => {
                let channels = if alpha { 4 } else { 3 };
                if depth == 8 {
                    for (&index, pixel) in row.iter().zip(out.chunks_exact_mut(channels)) {
                        pixel.copy_from_slice(&palette[usize::from(index)][..channels]);
                    }
                } else {
                    for (index, pixel) in
                        unpacked(row, depth, width).zip(out.chunks_exact_mut(channels))
                    {
                        pixel.copy_from_slice(&palette[usize::from(index)][..channels]);
                    }
                }
            }
            Self::LowGray { depth, key } => {
                let scale = 255 / ((1_u16 << depth) - 1) as u8;
                match key {
                    None => {
                        for (value, sample) in unpacked(row, depth, width).zip(out.iter_mut()) {
                            *sample = value * scale;
                        }
                    }
                    Some(key) => {
                        for (value, pixel) in
                            unpacked(row, depth, width).zip(out.as_chunks_mut::<2>().0)
                        {
                            pixel[0] = value * scale;
                            pixel[1] = if value == key { 0 } else { 0xff };
                        }
                    }
                }
            }
            Self::Key { alpha_bytes, key } => {
                let sample = key.len();
                for (pixel, out) in row
                    .chunks_exact(sample)
                    .zip(out.chunks_exact_mut(sample + alpha_bytes))
                {
                    out[..sample].copy_from_slice(pixel);
                    out[sample..].fill(if pixel == key { 0 } else { 0xff });
                }
            }
        }
    }
}

/// Eight-bit samples of `color` to RGBA8.
fn to_rgba8(color: ColorType, native: &[u8], rgba: &mut [u8]) {
    match color {
        ColorType::Rgba => rgba.copy_from_slice(native),
        ColorType::Rgb => {
            for (from, to) in native
                .as_chunks::<3>()
                .0
                .iter()
                .zip(rgba.as_chunks_mut::<4>().0)
            {
                *to = [from[0], from[1], from[2], 0xff];
            }
        }
        ColorType::GrayAlpha => {
            for (from, to) in native
                .as_chunks::<2>()
                .0
                .iter()
                .zip(rgba.as_chunks_mut::<4>().0)
            {
                *to = [from[0], from[0], from[0], from[1]];
            }
        }
        ColorType::Gray | ColorType::Indexed => {
            for (&gray, to) in native.iter().zip(rgba.as_chunks_mut::<4>().0) {
                *to = [gray, gray, gray, 0xff];
            }
        }
    }
}
