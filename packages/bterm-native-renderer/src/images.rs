//! Bounded image decoding. Visible geometry is supplied solely by PreparedPresentation.
use crate::atlas::Slot;
use crate::renderer::{
    RenderError,
    raster_cache::{Cache, fold, mix},
};
use bmux_tui::image::{ImagePayload, ImagePixelFormat};

const MAX_IMAGE_BYTES: usize = 64 * 1024 * 1024;
const MAX_IMAGE_EDGE: u32 = 4096;

fn validate(payload: &ImagePayload) -> Result<(u32, u32, usize), RenderError> {
    let (width, height) = match payload {
        ImagePayload::Png { width, height, .. } | ImagePayload::Pixels { width, height, .. } => {
            (*width, *height)
        }
    };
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

pub(crate) fn decode(payload: &ImagePayload) -> Result<(u32, u32, Vec<u8>), RenderError> {
    let (width, height, length) = validate(payload)?;
    let rgba = match payload {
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
            let mut rgba = Vec::with_capacity(length);
            for pixel in bytes.as_chunks::<3>().0 {
                rgba.extend_from_slice(&[pixel[0], pixel[1], pixel[2], 255]);
            }
            rgba
        }
        ImagePayload::Png { bytes, .. } => {
            // Compare the fixed IHDR width/height before the decoder allocates
            // metadata or pixels. The decoder still validates the full header.
            if !bytes.starts_with(b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR")
                || bytes.get(16..20) != Some(width.to_be_bytes().as_slice())
                || bytes.get(20..24) != Some(height.to_be_bytes().as_slice())
            {
                return Err(RenderError::Image(
                    "PNG declared dimensions differ from encoded dimensions".into(),
                ));
            }
            bmux_raster::decode(bytes, width, height, MAX_IMAGE_BYTES as u64)
                .map_err(RenderError::Image)?
                .rgba
        }
    };
    Ok((width, height, rgba))
}

/// Premultiply RGBA pixels by their alpha (the picture pipeline blends premultiplied colour).
pub(crate) fn premultiply(rgba: &mut [u8]) {
    for pixel in rgba.as_chunks_mut::<4>().0 {
        let alpha = u16::from(pixel[3]);
        if alpha < 255 {
            for channel in &mut pixel[..3] {
                *channel = u8::try_from((u16::from(*channel) * alpha + 127) / 255).unwrap_or(255);
            }
        }
    }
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

impl ImageCache {
    fn bounded(bytes: usize, entries: usize) -> Self {
        Self {
            images: Cache::new(bytes, entries),
            loose: None,
        }
    }

    /// The decoded image, and whether it was held already. One of a payload held under the
    /// same allocation is found without reading its bytes. Validated before anything is
    /// hashed, copied or decoded; a failure is not held and displaces nothing.
    pub(crate) fn get(
        &mut self,
        payload: &ImagePayload,
    ) -> Result<(&mut DecodedImage, bool), RenderError> {
        validate(payload)?;
        if let Some(id) = self.images.scan(|held| same_allocation(held, payload)) {
            return Ok((self.images.retained(id), true));
        }
        let loose = self.loose.as_ref();
        if loose.is_some_and(|(held, _)| same_allocation(held, payload)) {
            return self
                .loose
                .as_mut()
                .map(|(_, image)| (image, true))
                .ok_or_else(|| RenderError::Image("held image missing".into()));
        }
        self.get_hashed(payload, fingerprint(payload))
    }

    fn get_hashed(
        &mut self,
        payload: &ImagePayload,
        fingerprint: u64,
    ) -> Result<(&mut DecodedImage, bool), RenderError> {
        if let Some(id) = self.images.find(fingerprint, |held| held == payload) {
            return Ok((self.images.retained(id), true));
        }
        let (width, height, rgba) = decode(payload)?;
        let image = DecodedImage {
            width,
            height,
            rgba,
            slot: Slot::default(),
        };
        let bytes = payload_bytes(payload).len() + image.rgba.capacity();
        let image = match self
            .images
            .insert(fingerprint, payload.clone(), image, bytes)
        {
            Ok(id) => {
                self.loose = None;
                self.images.retained(id)
            }
            Err(image) => &mut self.loose.insert((payload.clone(), image)).1,
        };
        Ok((image, false))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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
        assert_eq!(decode(&payload).unwrap().2, [10, 20, 30, 255]);
        assert!(
            decode(&ImagePayload::Pixels {
                bytes: vec![].into(),
                width: 1,
                height: 1,
                format: ImagePixelFormat::Rgba8
            })
            .is_err()
        );
    }
    #[test]
    fn huge_declared_images_rejected_before_decode() {
        assert!(
            decode(&ImagePayload::Png {
                bytes: vec![].into(),
                width: u32::MAX,
                height: 1
            })
            .is_err()
        );
    }
}
