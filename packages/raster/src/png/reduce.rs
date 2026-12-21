//! Lossless reduction of RGBA8 images to the smallest PNG color type and bit depth that
//! holds them exactly: a palette (with tRNS alpha) of at most 256 colors, gray at one to
//! eight bits, or RGB, gray-alpha and RGBA without the channels they do not need.

use super::ColorType;
use super::encode::{Compression, EncodeError, ImageSpec, encode_image};

/// Slots in the color table: a power of two, at least twice the 256 colors it holds.
const SLOTS: usize = 1024;

/// The distinct colors of an image, in first-seen order, while there are at most 256.
struct Colors {
    /// Packed RGBA of each slot's color, `EMPTY` when free.
    keys: Box<[u32; SLOTS]>,
    /// Each slot's index into `order`.
    index: Box<[u8; SLOTS]>,
    /// Whether the empty-key sentinel itself has been seen, and its index.
    sentinel: Option<u8>,
    order: Vec<u32>,
}

/// A key no color takes but one: `sentinel` tracks that color separately.
const EMPTY: u32 = 0x0000_0001;

impl Colors {
    fn new() -> Self {
        Self {
            keys: Box::new([EMPTY; SLOTS]),
            index: Box::new([0; SLOTS]),
            sentinel: None,
            order: Vec::with_capacity(256),
        }
    }

    /// The palette index of `color`, adding it; `None` once a 257th color appears.
    fn insert(&mut self, color: u32) -> Option<u8> {
        if color == EMPTY {
            return match self.sentinel {
                Some(index) => Some(index),
                None => {
                    let index = self.push(color)?;
                    self.sentinel = Some(index);
                    Some(index)
                }
            };
        }
        let mut slot = (color.wrapping_mul(0x9e37_79b1) >> 22) as usize;
        loop {
            match self.keys[slot] {
                key if key == color => return Some(self.index[slot]),
                EMPTY => {
                    let index = self.push(color)?;
                    self.keys[slot] = color;
                    self.index[slot] = index;
                    return Some(index);
                }
                _ => slot = (slot + 1) % SLOTS,
            }
        }
    }

    fn push(&mut self, color: u32) -> Option<u8> {
        let index = u8::try_from(self.order.len()).ok()?;
        self.order.push(color);
        Some(index)
    }
}

/// What a scan of the image found.
struct Analysis {
    opaque: bool,
    gray: bool,
    /// Each pixel's index into `colors`, while the image has at most 256 colors.
    indices: Option<Vec<u8>>,
    colors: Vec<u32>,
}

fn analyze(rgba: &[u8]) -> Analysis {
    let pixels = rgba.as_chunks::<4>().0;
    let mut table = Colors::new();
    let mut indices = Vec::with_capacity(pixels.len());
    let mut palette = true;
    let (mut opaque, mut gray) = (true, true);
    // The previous pixel and its index: neighbors repeat in most images worth reducing.
    let mut last = None;
    for &[r, g, b, a] in pixels {
        opaque &= a == 255;
        gray &= r == g && g == b;
        if palette {
            let color = u32::from_be_bytes([r, g, b, a]);
            match last {
                Some((previous, index)) if previous == color => indices.push(index),
                _ => match table.insert(color) {
                    Some(index) => {
                        indices.push(index);
                        last = Some((color, index));
                    }
                    None => palette = false,
                },
            }
        } else if !opaque && !gray {
            break;
        }
    }
    Analysis {
        opaque,
        gray,
        indices: palette.then_some(indices),
        colors: table.order,
    }
}

/// The smallest gray bit depth (1, 2, 4 or 8) at which every level in `levels` is exact
/// (PNG scales a `d`-bit sample `v` to eight bits as `v * 255 / (2^d - 1)`).
fn gray_depth(levels: impl Iterator<Item = u8> + Clone) -> u8 {
    [1_u8, 2, 4]
        .into_iter()
        .find(|&depth| {
            let step = 255 / ((1_u16 << depth) - 1);
            levels.clone().all(|v| u16::from(v) % step == 0)
        })
        .unwrap_or(8)
}

/// The smallest index depth (1, 2, 4 or 8) addressing `count` palette entries.
const fn index_depth(count: usize) -> u8 {
    match count {
        0..=2 => 1,
        3..=4 => 2,
        5..=16 => 4,
        _ => 8,
    }
}

/// Pack `values` (each below `2^depth`) into rows of `width`, most significant bits first.
fn pack(values: &[u8], width: usize, depth: u8) -> Vec<u8> {
    if depth == 8 {
        return values.to_vec();
    }
    let per_byte = usize::from(8 / depth);
    let row_bytes = width.div_ceil(per_byte);
    let mut out = vec![0_u8; row_bytes * (values.len() / width.max(1))];
    for (row, packed) in values
        .chunks_exact(width)
        .zip(out.chunks_exact_mut(row_bytes))
    {
        for (byte, group) in packed.iter_mut().zip(row.chunks(per_byte)) {
            let mut value = 0_u8;
            for (i, &v) in group.iter().enumerate() {
                value |= v << (8 - usize::from(depth) * (i + 1));
            }
            *byte = value;
        }
    }
    out
}

/// Encode tightly packed RGBA8 pixels losslessly in the smallest PNG form that holds them:
/// an indexed image (translucent entries first, so tRNS stays short) for at most 256
/// colors unless low-depth gray is as small, otherwise gray, gray-alpha, RGB or RGBA as
/// the pixels need. The choice depends only on the pixels.
///
/// # Errors
/// Fails for zero dimensions or pixel data of the wrong length.
pub fn encode_rgba8_reduced(
    width: u32,
    height: u32,
    rgba: &[u8],
    compression: Compression,
) -> Result<Vec<u8>, EncodeError> {
    let pixels = (width as usize)
        .checked_mul(height as usize)
        .ok_or(EncodeError::Dimensions)?;
    if pixels.checked_mul(4) != Some(rgba.len()) {
        return Err(EncodeError::Length);
    }
    if pixels == 0 {
        return Err(EncodeError::Dimensions);
    }
    let analysis = analyze(rgba);
    let w = width as usize;
    if let Some(indices) = &analysis.indices {
        let levels = analysis.colors.iter().map(|&c| (c >> 24) as u8);
        let gray_bits = gray_depth(levels.clone());
        let index_bits = index_depth(analysis.colors.len());
        if analysis.gray && analysis.opaque && gray_bits <= index_bits {
            let shift = 8 - gray_bits;
            let values: Vec<u8> = rgba
                .as_chunks::<4>()
                .0
                .iter()
                .map(|p| p[0] >> shift)
                .collect();
            let spec = ImageSpec::new(ColorType::Gray, gray_bits);
            return encode_image(
                width,
                height,
                &spec,
                &pack(&values, w, gray_bits),
                compression,
            );
        }
        // Translucent entries first, each group in first-seen order.
        let mut order: Vec<usize> = (0..analysis.colors.len()).collect();
        order.sort_by_key(|&i| (analysis.colors[i] & 0xff) == 0xff);
        let mut remap = [0_u8; 256];
        for (new, &old) in order.iter().enumerate() {
            remap[old] = new as u8;
        }
        let palette: Vec<[u8; 3]> = order
            .iter()
            .map(|&i| {
                let [r, g, b, _] = analysis.colors[i].to_be_bytes();
                [r, g, b]
            })
            .collect();
        let alpha: Vec<u8> = order
            .iter()
            .map(|&i| analysis.colors[i] as u8)
            .take_while(|&a| a != 255)
            .collect();
        let values: Vec<u8> = indices.iter().map(|&i| remap[usize::from(i)]).collect();
        let spec = ImageSpec {
            palette: &palette,
            palette_alpha: &alpha,
            ..ImageSpec::new(ColorType::Indexed, index_bits)
        };
        return encode_image(
            width,
            height,
            &spec,
            &pack(&values, w, index_bits),
            compression,
        );
    }
    let pixels = rgba.as_chunks::<4>().0;
    let (color, samples): (ColorType, Vec<u8>) = match (analysis.gray, analysis.opaque) {
        (true, true) => (ColorType::Gray, pixels.iter().map(|p| p[0]).collect()),
        (true, false) => (
            ColorType::GrayAlpha,
            pixels.iter().flat_map(|p| [p[0], p[3]]).collect(),
        ),
        (false, true) => (
            ColorType::Rgb,
            pixels.iter().flat_map(|p| [p[0], p[1], p[2]]).collect(),
        ),
        (false, false) => {
            return encode_image(
                width,
                height,
                &ImageSpec::new(ColorType::Rgba, 8),
                rgba,
                compression,
            );
        }
    };
    encode_image(
        width,
        height,
        &ImageSpec::new(color, 8),
        &samples,
        compression,
    )
}
