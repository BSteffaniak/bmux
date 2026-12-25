//! Protocol-neutral terminal image contributions.

use crate::geometry::Rect;

/// Stable caller-owned identity for an image contribution.
///
/// A key identifies the same logical image across frames. Reusing a key with
/// different content or placement updates that image rather than adding a
/// second image.
///
/// Keys are shared, not copied: scenes, placements and compositors clone them every frame.
///
/// A key also says how many colours its image may take, where that is a choice
/// ([`Self::with_colors`]). That is part of the identity: the image with another number of
/// colours is another image, which is removed by its own key. It is a hint for presenters in this
/// process: a serialized key is its text only.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(from = "String", into = "String"))]
pub struct ImageKey {
    text: std::sync::Arc<str>,
    colors: Option<u16>,
}

impl ImageKey {
    /// Create an image key from caller-owned text.
    #[must_use]
    pub fn new(value: impl Into<String>) -> Self {
        Self {
            text: value.into().into(),
            colors: None,
        }
    }

    /// This key for an image of at most `colors` colours, on hosts whose images have a palette
    /// (sixel) and if it has more than fit there. `None` leaves it to the presenter's settings.
    #[must_use]
    pub const fn with_colors(mut self, colors: Option<u16>) -> Self {
        self.colors = colors;
        self
    }

    /// The most colours asked for, if any were.
    #[must_use]
    pub const fn colors(&self) -> Option<u16> {
        self.colors
    }

    /// A key of other text for the same image, as for one shown inside another surface.
    #[must_use]
    pub fn renamed(&self, value: impl Into<String>) -> Self {
        Self::new(value).with_colors(self.colors)
    }

    /// Return the key text.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.text
    }
}

impl std::fmt::Debug for ImageKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut key = f.debug_tuple("ImageKey");
        key.field(&self.text);
        if let Some(colors) = self.colors {
            key.field(&colors);
        }
        key.finish()
    }
}

impl From<String> for ImageKey {
    fn from(value: String) -> Self {
        Self::new(value)
    }
}

impl From<&str> for ImageKey {
    fn from(value: &str) -> Self {
        Self::new(value)
    }
}

impl From<ImageKey> for String {
    fn from(key: ImageKey) -> Self {
        key.text.as_ref().to_owned()
    }
}

/// Pixel encoding supplied by a TUI image producer.
///
/// Serialized, [`Self::Rgba8Opaque`] is written as [`Self::Rgba8`]: other versions of bmux read
/// surfaces and browser frames that hold images, and one that does not know the format would
/// reject all of what it received, not only the picture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Deserialize))]
pub enum ImagePixelFormat {
    /// Three bytes per pixel in red, green, blue order.
    Rgb8,
    /// Four bytes per pixel in red, green, blue, alpha order.
    Rgba8,
    /// [`Self::Rgba8`] in which every pixel is opaque: every alpha byte is 255. Showing it
    /// needs no blending and no look at the alpha, and its bytes go to a GPU as they are.
    /// Treating it as [`Self::Rgba8`] is always right. A hint within one process: it is never
    /// written or read as this.
    #[cfg_attr(feature = "serde", serde(skip_deserializing))]
    Rgba8Opaque,
}

#[cfg(feature = "serde")]
impl serde::Serialize for ImagePixelFormat {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        // Name and position both stay as they are: some encodings write one, some the other.
        let (index, name) = match self {
            Self::Rgb8 => (0, "Rgb8"),
            Self::Rgba8 | Self::Rgba8Opaque => (1, "Rgba8"),
        };
        serializer.serialize_unit_variant("ImagePixelFormat", index, name)
    }
}

impl ImagePixelFormat {
    /// Bytes per pixel.
    #[must_use]
    pub const fn bytes_per_pixel(self) -> usize {
        match self {
            Self::Rgb8 => 3,
            Self::Rgba8 | Self::Rgba8Opaque => 4,
        }
    }

    /// Whether the format says that every pixel is opaque.
    #[must_use]
    pub const fn is_opaque(self) -> bool {
        match self {
            Self::Rgb8 | Self::Rgba8Opaque => true,
            Self::Rgba8 => false,
        }
    }
}

/// Protocol-neutral image payload.
///
/// The bytes are shared: a producer that contributes the same image every frame (and the scene
/// that keeps it, and an observer's copy of that scene) holds one allocation, and comparing two
/// placements of it compares pointers before bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum ImagePayload {
    /// PNG-encoded image bytes and their decoded dimensions.
    Png {
        /// Encoded PNG bytes.
        bytes: std::sync::Arc<[u8]>,
        /// Decoded pixel width.
        width: u32,
        /// Decoded pixel height.
        height: u32,
    },
    /// Uncompressed pixels and their dimensions.
    Pixels {
        /// Pixel bytes in `format` order.
        bytes: std::sync::Arc<[u8]>,
        /// Pixel width.
        width: u32,
        /// Pixel height.
        height: u32,
        /// Pixel byte format.
        format: ImagePixelFormat,
    },
}

/// Lifetime requested for a presented image.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum ImageLifecycle {
    /// Keep the image only while its key is contributed in each frame.
    Frame,
    /// Keep the image across frames until it is updated or explicitly removed.
    Persistent,
}

/// How an image uses its allocated rectangle.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum ImageFit {
    /// Fill the allocation, permitting a change in aspect ratio. Explicit opt-in.
    Stretch,
    /// Preserve aspect ratio and center inside the allocation (default).
    #[default]
    Contain,
}

/// Unclipped cell-space allocation. Signed origins retain offscreen geometry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct ImageBounds {
    pub x: i32,
    pub y: i32,
    pub width: u16,
    pub height: u16,
}

impl ImageBounds {
    /// Check that retained allocation is nonempty and intersects its visible destination.
    #[must_use]
    pub fn covers(&self, visible: Rect) -> bool {
        self.width != 0
            && self.height != 0
            && i64::from(self.x) <= i64::from(visible.x)
            && i64::from(self.y) <= i64::from(visible.y)
            && i64::from(self.x) + i64::from(self.width) >= i64::from(visible.right())
            && i64::from(self.y) + i64::from(self.height) >= i64::from(visible.bottom())
    }
}

impl From<Rect> for ImageBounds {
    fn from(rect: Rect) -> Self {
        Self {
            x: i32::from(rect.x),
            y: i32::from(rect.y),
            width: rect.width,
            height: rect.height,
        }
    }
}

/// A pixel-space rectangle fitted before applying visibility clipping.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ImagePixelRect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl ImagePlacement {
    /// Fit using this output's cell metrics, never the visible clip's dimensions.
    #[must_use]
    pub fn pixel_rect(&self, cell_width: f64, cell_height: f64) -> ImagePixelRect {
        let bounds = self.allocation.unwrap_or_else(|| self.destination.into());
        let mut rect = ImagePixelRect {
            x: f64::from(bounds.x) * cell_width,
            y: f64::from(bounds.y) * cell_height,
            width: f64::from(bounds.width) * cell_width,
            height: f64::from(bounds.height) * cell_height,
        };
        if self.fit == ImageFit::Contain {
            let (width, height) = match self.payload {
                ImagePayload::Png { width, height, .. }
                | ImagePayload::Pixels { width, height, .. } => (width, height),
            };
            if width == 0 || height == 0 {
                return ImagePixelRect {
                    width: 0.0,
                    height: 0.0,
                    ..rect
                };
            }
            let scale = (rect.width / f64::from(width)).min(rect.height / f64::from(height));
            let fitted_width = f64::from(width) * scale;
            let fitted_height = f64::from(height) * scale;
            rect.x += (rect.width - fitted_width) / 2.0;
            rect.y += (rect.height - fitted_height) / 2.0;
            rect.width = fitted_width;
            rect.height = fitted_height;
        }
        rect
    }
}

/// A protocol-neutral image and its cell-space placement.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct ImagePlacement {
    /// Stable caller-owned identity.
    pub key: ImageKey,
    /// Encoded or decoded image content.
    pub payload: ImagePayload,
    /// Destination rectangle in terminal cell coordinates.
    pub destination: Rect,
    /// Output-specific fitting policy. Missing wire fields default to containment.
    #[cfg_attr(feature = "serde", serde(default))]
    pub fit: ImageFit,
    /// Original allocation before paint clipping; absent for legacy placements.
    #[cfg_attr(feature = "serde", serde(default))]
    pub allocation: Option<ImageBounds>,
    /// Rectangle to which image output must be clipped.
    pub clip: Rect,
    /// Requested frame-to-frame lifetime.
    pub lifecycle: ImageLifecycle,
    /// Layer relative to the cells' text: negative draws below the text where the host layers
    /// images (Kitty graphics), zero and above draw over it. Missing wire fields are zero.
    #[cfg_attr(feature = "serde", serde(default))]
    pub z: i16,
}

/// One image lifecycle contribution emitted while rendering a frame.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum ImageContribution {
    /// Add or update an image and its placement.
    Present(ImagePlacement),
    /// Remove the image identified by this stable key.
    Remove(ImageKey),
}

#[cfg(test)]
mod tests {
    use super::{ImageContribution, ImageKey, ImageLifecycle, ImagePayload, ImagePlacement};
    use crate::geometry::Rect;

    /// A key is shared, not copied, and serializes as the plain string it always did.
    #[test]
    fn keys_share_their_text_and_serialize_as_strings() {
        let key = ImageKey::new("pane:1:image");
        let copy = key.clone();
        assert!(std::ptr::eq(key.as_str(), copy.as_str()));
        #[cfg(feature = "serde")]
        {
            let json = serde_json::to_string(&key).unwrap();
            assert_eq!(json, "\"pane:1:image\"");
            assert_eq!(serde_json::from_str::<ImageKey>(&json).unwrap(), key);
        }
    }

    #[test]
    fn colors_are_part_of_the_identity_and_survive_renaming() {
        let key = ImageKey::new("view");
        let few = key.clone().with_colors(Some(16));
        assert_ne!(key, few);
        assert_eq!(few.renamed("host:view").colors(), Some(16));
        assert_eq!(few.renamed("view"), few);
        assert_eq!(
            format!("{key:?} {few:?}"),
            "ImageKey(\"view\") ImageKey(\"view\", 16)"
        );
        assert_eq!(String::from(few), "view");
    }

    #[test]
    fn default_fit_preserves_aspect_ratio_and_stretch_is_explicit() {
        assert_eq!(super::ImageFit::default(), super::ImageFit::Contain);
        let mut placement = ImagePlacement {
            fit: super::ImageFit::default(),
            allocation: None,
            key: ImageKey::new("default-fit"),
            payload: ImagePayload::Png {
                bytes: vec![].into(),
                width: 100,
                height: 100,
            },
            destination: Rect::new(0, 0, 40, 12),
            clip: Rect::new(0, 0, 40, 12),
            lifecycle: ImageLifecycle::Frame,
            z: 0,
        };
        let contained = placement.pixel_rect(8.0, 16.0);
        assert!((contained.width - contained.height).abs() < 1e-10);
        placement.fit = super::ImageFit::Stretch;
        let stretched = placement.pixel_rect(8.0, 16.0);
        assert!((stretched.width - 320.0).abs() < 1e-10);
        assert!((stretched.height - 192.0).abs() < 1e-10);
    }

    #[test]
    fn contain_uses_pixel_metrics_and_ignores_clip() {
        let mut placement = ImagePlacement {
            fit: super::ImageFit::Contain,
            allocation: None,
            key: ImageKey::new("fit"),
            payload: ImagePayload::Pixels {
                bytes: vec![].into(),
                width: 100,
                height: 100,
                format: super::ImagePixelFormat::Rgba8,
            },
            destination: Rect::new(0, 0, 40, 12),
            clip: Rect::new(0, 0, 40, 12),
            lifecycle: ImageLifecycle::Frame,
            z: 0,
        };
        for (width, height) in [(100, 100), (1100, 350), (100, 800)] {
            placement.payload = ImagePayload::Png {
                bytes: vec![].into(),
                width,
                height,
            };
            for (cw, ch) in [(8.0, 16.0), (10.0, 22.0), (16.0, 16.0)] {
                let fit = placement.pixel_rect(cw, ch);
                assert!(
                    (fit.width / fit.height - f64::from(width) / f64::from(height)).abs() < 1e-10
                );
                assert!(fit.width <= 40.0 * cw && fit.height <= 12.0 * ch);
                placement.clip = Rect::new(0, 4, 40, 3);
                assert_eq!(fit, placement.pixel_rect(cw, ch));
            }
        }
        placement.payload = ImagePayload::Png {
            bytes: vec![].into(),
            width: 100,
            height: 100,
        };
        let before = placement.pixel_rect(8.0, 16.0);
        placement.allocation = Some(super::ImageBounds {
            x: 0,
            y: -4,
            width: 40,
            height: 12,
        });
        placement.destination = Rect::new(0, 0, 40, 8);
        let scrolled = placement.pixel_rect(8.0, 16.0);
        assert!((before.width - scrolled.width).abs() < 1e-10);
        assert!((before.height - scrolled.height).abs() < 1e-10);
        assert!((before.y - 64.0 - scrolled.y).abs() < 1e-10);
    }

    #[test]
    fn contribution_preserves_protocol_neutral_placement() {
        let contribution = ImageContribution::Present(ImagePlacement {
            fit: crate::image::ImageFit::Stretch,
            allocation: None,
            key: ImageKey::new("diagram:turn-1"),
            payload: ImagePayload::Png {
                bytes: vec![1, 2, 3].into(),
                width: 320,
                height: 200,
            },
            destination: Rect::new(4, 6, 40, 10),
            clip: Rect::new(0, 2, 80, 20),
            lifecycle: ImageLifecycle::Frame,
            z: 0,
        });

        let ImageContribution::Present(placement) = contribution else {
            panic!("expected a presented image");
        };
        assert_eq!(placement.key.as_str(), "diagram:turn-1");
        assert_eq!(placement.destination, Rect::new(4, 6, 40, 10));
        assert_eq!(placement.clip, Rect::new(0, 2, 80, 20));
        assert_eq!(placement.lifecycle, ImageLifecycle::Frame);
    }
}
