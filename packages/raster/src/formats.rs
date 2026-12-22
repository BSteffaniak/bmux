//! Signature-based still image decoding. Animated GIFs and WebPs contribute only their first frame.
use crate::Raster;

mod bmp;
#[cfg(test)]
mod tests;

#[derive(Clone, Copy)]
struct Limits {
    width: u32,
    height: u32,
    alloc: u64,
}

impl Limits {
    fn output_len(self, w: u32, h: u32, channels: u8) -> Result<usize, String> {
        if w == 0 || h == 0 || w > self.width || h > self.height {
            return Err("image dimensions out of bounds".into());
        }
        (u64::from(w) * u64::from(h))
            .checked_mul(u64::from(channels))
            .filter(|&n| n <= self.alloc)
            .and_then(|n| usize::try_from(n).ok())
            .ok_or_else(|| "image exceeds allocation limit".into())
    }
}

fn buffer(len: usize) -> Result<Vec<u8>, String> {
    let mut v = Vec::new();
    v.try_reserve_exact(len).map_err(|e| e.to_string())?;
    v.resize(len, 0);
    Ok(v)
}

#[derive(Clone, Copy)]
enum Layout {
    Rgba,
    Native,
}

struct Samples {
    width: u32,
    height: u32,
    channels: u8,
    bytes: Vec<u8>,
}

impl Layout {
    fn channels(self, native: u8) -> u8 {
        match self {
            Self::Rgba => 4,
            Self::Native => native,
        }
    }
}

pub(crate) fn decode_other(
    bytes: &[u8],
    max_width: u32,
    max_height: u32,
    max_alloc: u64,
) -> Result<Raster, String> {
    let samples = decode_samples(bytes, max_width, max_height, max_alloc, Layout::Rgba)?;
    Ok(Raster {
        width: samples.width,
        height: samples.height,
        rgba: samples.bytes,
    })
}

pub(crate) fn transcode_other(
    bytes: &[u8],
    max_width: u32,
    max_height: u32,
    max_alloc: u64,
) -> Result<Vec<u8>, crate::TranscodeError> {
    let samples = decode_samples(bytes, max_width, max_height, max_alloc, Layout::Native)?;
    crate::encode_png(
        samples.width,
        samples.height,
        samples.channels,
        &samples.bytes,
    )
    .map_err(crate::TranscodeError::Encode)
}

fn decode_samples(
    bytes: &[u8],
    width: u32,
    height: u32,
    alloc: u64,
    layout: Layout,
) -> Result<Samples, String> {
    let limits = Limits {
        width,
        height,
        alloc,
    };
    match bytes {
        [0xff, 0xd8, 0xff, ..] => jpeg(bytes, limits, layout),
        _ if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") => gif(bytes, limits),
        [b'B', b'M', ..] => bmp::decode(bytes, limits, layout),
        _ if crate::webp::is_webp(bytes) => webp(bytes, limits, layout),
        _ => Err("unsupported image format".into()),
    }
}

fn jpeg(bytes: &[u8], limits: Limits, layout: Layout) -> Result<Samples, String> {
    let decoder = crate::jpeg::Decoder::new(bytes, limits.width, limits.height)?;
    let (width, height) = (decoder.width(), decoder.height());
    let channels = usize::from(decoder.channels());
    let output_channels = layout.channels(decoder.channels());
    let len = limits.output_len(width, height, output_channels)?;
    let mut rgba = buffer(len)?;
    decoder.decode_into(&mut rgba[..len / usize::from(output_channels) * channels])?;
    // Expand in place, backwards so unread samples are never overwritten.
    if channels != usize::from(output_channels) {
        if channels == 1 {
            for i in (0..len / 4).rev() {
                let gray = rgba[i];
                rgba[i * 4..i * 4 + 4].copy_from_slice(&[gray, gray, gray, 255]);
            }
        } else {
            expand_rgb(&mut rgba);
        }
    }
    Ok(Samples {
        width,
        height,
        channels: output_channels,
        bytes: rgba,
    })
}

bmux_cpu_dispatch::dispatch! {
    tiers: [Avx2Fma, Ssse3];
    /// Give the RGB pixels at the start of `pixels` an opaque alpha, filling it.
    fn expand_rgb(pixels: &mut [u8]) {
        const BLOCK: usize = 16;
        let count = pixels.len() / 4;
        let blocks = count / BLOCK;
        for i in (blocks * BLOCK..count).rev() {
            let rgb = [pixels[i * 3], pixels[i * 3 + 1], pixels[i * 3 + 2]];
            pixels[i * 4..i * 4 + 4].copy_from_slice(&[rgb[0], rgb[1], rgb[2], 255]);
        }
        for block in (0..blocks).rev() {
            let from = block * BLOCK * 3;
            let mut rgb = [0; BLOCK * 3];
            rgb.copy_from_slice(&pixels[from..from + BLOCK * 3]);
            let mut rgba = [255; BLOCK * 4];
            for i in 0..BLOCK {
                rgba[i * 4] = rgb[i * 3];
                rgba[i * 4 + 1] = rgb[i * 3 + 1];
                rgba[i * 4 + 2] = rgb[i * 3 + 2];
            }
            let to = block * BLOCK * 4;
            pixels[to..to + BLOCK * 4].copy_from_slice(&rgba);
        }
    }
}

fn gif(bytes: &[u8], limits: Limits) -> Result<Samples, String> {
    // The customary 50 MB cap on decoder-owned allocations (e.g. metadata blocks), within
    // smaller caller budgets.
    let metadata_budget = limits.alloc.min(crate::gif::DEFAULT_MEMORY_LIMIT);
    if metadata_budget == 0 {
        return Err("image exceeds allocation limit".into());
    }
    let mut dec = crate::gif::Decoder::new(bytes, metadata_budget).map_err(|e| e.to_string())?;
    let (width, height) = (u32::from(dec.width()), u32::from(dec.height()));
    let len = limits.output_len(width, height, 4)?;
    let frame = dec
        .next_frame_info()
        .map_err(|e| e.to_string())?
        .ok_or("GIF has no frames")?;
    let (left, top, fw, fh) = (
        usize::from(frame.left),
        usize::from(frame.top),
        usize::from(frame.width),
        usize::from(frame.height),
    );
    let (w, h) = (width as usize, height as usize);
    // A zero-sized first frame leaves the whole logical screen transparent.
    let mut rgba = buffer(len)?;
    if left == 0 && fw == w && top + fh <= h {
        dec.read_into(&mut rgba[top * w * 4..(top + fh) * w * 4])
            .map_err(|e| e.to_string())?;
    } else {
        let frame_len = fw
            .checked_mul(fh)
            .and_then(|n| n.checked_mul(4))
            .ok_or("GIF frame too large")?;
        if frame_len as u64 > limits.alloc - len as u64 {
            return Err("GIF frame exceeds allocation limit".into());
        }
        let mut frame = buffer(frame_len)?;
        dec.read_into(&mut frame).map_err(|e| e.to_string())?;
        let n = fw.min(w.saturating_sub(left)) * 4;
        if n > 0 {
            for (y, row) in frame
                .chunks_exact(fw * 4)
                .take(h.saturating_sub(top))
                .enumerate()
            {
                let start = ((top + y) * w + left) * 4;
                rgba[start..start + n].copy_from_slice(&row[..n]);
            }
        }
    }
    Ok(Samples {
        width,
        height,
        channels: 4,
        bytes: rgba,
    })
}

fn webp(bytes: &[u8], limits: Limits, layout: Layout) -> Result<Samples, String> {
    let decoded = crate::webp::decode_image(bytes, limits.width, limits.height, limits.alloc)?;
    let crate::Raster {
        width,
        height,
        mut rgba,
    } = decoded.raster;
    let channels = layout.channels(if decoded.has_alpha { 4 } else { 3 });
    if channels == 3 {
        // Opaque: drop the alpha channel in place.
        let pixels = rgba.len() / 4;
        for i in 0..pixels {
            rgba.copy_within(i * 4..i * 4 + 3, i * 3);
        }
        rgba.truncate(pixels * 3);
    }
    Ok(Samples {
        width,
        height,
        channels,
        bytes: rgba,
    })
}
