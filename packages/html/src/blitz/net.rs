//! Resource loading for Blitz through the page's [`AssetLoader`].

#[cfg(feature = "resvg")]
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
#[cfg(feature = "resvg")]
use std::sync::{Arc, Mutex, PoisonError};

use blitz_traits::net::{Bytes, NetHandler, NetProvider, Request};

use crate::assets::AssetLoader;

/// Answers Blitz's resource requests synchronously from the host resolver,
/// under the page policy.
///
/// With the `resvg` feature, raster images (PNG, JPEG, GIF, BMP) are decoded
/// here by BMUX's own decoders; Blitz receives an empty SVG of the same pixel
/// size, so it sizes the element from the image while the pixels stay with
/// the provider. Delivered SVG bytes are kept so islands can be drawn from
/// their source.
pub struct PolicyNetProvider {
    assets: AssetLoader,
    #[cfg(feature = "resvg")]
    delivered: Mutex<BTreeMap<String, Arc<[u8]>>>,
    #[cfg(feature = "resvg")]
    decoded: Mutex<BTreeMap<String, crate::models::RasterImage>>,
    completions: AtomicU64,
}

impl PolicyNetProvider {
    pub const fn new(assets: AssetLoader) -> Self {
        Self {
            assets,
            #[cfg(feature = "resvg")]
            delivered: Mutex::new(BTreeMap::new()),
            #[cfg(feature = "resvg")]
            decoded: Mutex::new(BTreeMap::new()),
            completions: AtomicU64::new(0),
        }
    }

    /// The bytes delivered for `url`.
    #[cfg(feature = "resvg")]
    pub fn bytes(&self, url: &str) -> Option<Arc<[u8]>> {
        self.delivered
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(url)
            .cloned()
    }

    /// The decoded pixels of the raster image delivered for `url`.
    #[cfg(feature = "resvg")]
    pub fn decoded(&self, url: &str) -> Option<crate::models::RasterImage> {
        self.decoded
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(url)
            .cloned()
    }

    /// Decode a raster image, returning the stand-in Blitz sizes from.
    #[cfg(feature = "resvg")]
    fn decode_raster(&self, url: &str, bytes: &[u8]) -> Option<Vec<u8>> {
        const SIGNATURES: [&[u8]; 5] = [b"\x89PNG", b"\xff\xd8\xff", b"GIF87a", b"GIF89a", b"BM"];
        // Decoding is bounded on its own; drawing scales down to the island
        // pixel bound later.
        const MAX_SIDE: u32 = 16_384;
        const MAX_DECODED_BYTES: u64 = 256 * 1024 * 1024;
        if !SIGNATURES
            .iter()
            .any(|signature| bytes.starts_with(signature))
        {
            return None;
        }
        let raster = bmux_raster::decode(bytes, MAX_SIDE, MAX_SIDE, MAX_DECODED_BYTES).ok()?;
        let (width, height) = (raster.width, raster.height);
        self.decoded
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(
                url.to_string(),
                crate::models::RasterImage {
                    size: crate::models::PixelSize::new(width, height),
                    rgba: raster.rgba.into(),
                },
            );
        Some(
            format!(
                "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"{width}\" height=\"{height}\" viewBox=\"0 0 {width} {height}\"/>"
            )
            .into_bytes(),
        )
    }

    /// How many requests have completed (successfully or not).
    pub fn completions(&self) -> u64 {
        self.completions.load(Ordering::Acquire)
    }
}

impl NetProvider for PolicyNetProvider {
    fn fetch(&self, _doc_id: usize, request: Request, handler: Box<dyn NetHandler>) {
        let url = request.url.to_string();
        match self.assets.fetch(&url) {
            Ok(bytes) => {
                #[cfg(feature = "resvg")]
                let bytes = self.decode_raster(&url, &bytes).unwrap_or_else(|| {
                    self.delivered
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .insert(url.clone(), bytes.clone().into());
                    bytes
                });
                handler.bytes(url, Bytes::from(bytes));
            }
            Err(error) => handler.error(url, error.message),
        }
        self.completions.fetch_add(1, Ordering::AcqRel);
    }
}
