//! `globalCompositeOperation` and the drawing model's layers.
//!
//! A layer is the source image a drawing operation produces (premultiplied, floating
//! point); it is composited onto the output bitmap through the clipping region.

use bmux_raster::path::composite::composite;
use bmux_raster::path::{BlendMode, Mask, Pixmap};

/// A `globalCompositeOperation` value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CompositeOp {
    /// `clear` (Compositing Level 1): transparent where the source is drawn.
    Clear,
    /// `source-over`.
    #[default]
    SourceOver,
    /// `source-in`.
    SourceIn,
    /// `source-out`.
    SourceOut,
    /// `source-atop`.
    SourceAtop,
    /// `destination-over`.
    DestinationOver,
    /// `destination-in`.
    DestinationIn,
    /// `destination-out`.
    DestinationOut,
    /// `destination-atop`.
    DestinationAtop,
    /// `lighter`.
    Lighter,
    /// `copy`.
    Copy,
    /// `xor`.
    Xor,
    /// `multiply`.
    Multiply,
    /// `screen`.
    Screen,
    /// `overlay`.
    Overlay,
    /// `darken`.
    Darken,
    /// `lighten`.
    Lighten,
    /// `color-dodge`.
    ColorDodge,
    /// `color-burn`.
    ColorBurn,
    /// `hard-light`.
    HardLight,
    /// `soft-light`.
    SoftLight,
    /// `difference`.
    Difference,
    /// `exclusion`.
    Exclusion,
    /// `hue`.
    Hue,
    /// `saturation`.
    Saturation,
    /// `color`.
    Color,
    /// `luminosity`.
    Luminosity,
}

const NAMES: [(&str, CompositeOp); 27] = [
    ("clear", CompositeOp::Clear),
    ("source-over", CompositeOp::SourceOver),
    ("source-in", CompositeOp::SourceIn),
    ("source-out", CompositeOp::SourceOut),
    ("source-atop", CompositeOp::SourceAtop),
    ("destination-over", CompositeOp::DestinationOver),
    ("destination-in", CompositeOp::DestinationIn),
    ("destination-out", CompositeOp::DestinationOut),
    ("destination-atop", CompositeOp::DestinationAtop),
    ("lighter", CompositeOp::Lighter),
    ("copy", CompositeOp::Copy),
    ("xor", CompositeOp::Xor),
    ("multiply", CompositeOp::Multiply),
    ("screen", CompositeOp::Screen),
    ("overlay", CompositeOp::Overlay),
    ("darken", CompositeOp::Darken),
    ("lighten", CompositeOp::Lighten),
    ("color-dodge", CompositeOp::ColorDodge),
    ("color-burn", CompositeOp::ColorBurn),
    ("hard-light", CompositeOp::HardLight),
    ("soft-light", CompositeOp::SoftLight),
    ("difference", CompositeOp::Difference),
    ("exclusion", CompositeOp::Exclusion),
    ("hue", CompositeOp::Hue),
    ("saturation", CompositeOp::Saturation),
    ("color", CompositeOp::Color),
    ("luminosity", CompositeOp::Luminosity),
];

impl CompositeOp {
    /// Parse a value (case-sensitive, as the IDL attribute is).
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        NAMES
            .iter()
            .find(|(name, _)| *name == text)
            .map(|(_, op)| *op)
    }

    /// The attribute value.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        NAMES
            .iter()
            .find(|(_, op)| *op == self)
            .map_or("source-over", |(name, _)| name)
    }

    /// The rasterizer's operator.
    #[must_use]
    pub const fn blend_mode(self) -> BlendMode {
        match self {
            Self::Clear => BlendMode::Clear,
            Self::SourceOver => BlendMode::SourceOver,
            Self::SourceIn => BlendMode::SourceIn,
            Self::SourceOut => BlendMode::SourceOut,
            Self::SourceAtop => BlendMode::SourceAtop,
            Self::DestinationOver => BlendMode::DestinationOver,
            Self::DestinationIn => BlendMode::DestinationIn,
            Self::DestinationOut => BlendMode::DestinationOut,
            Self::DestinationAtop => BlendMode::DestinationAtop,
            Self::Lighter => BlendMode::Plus,
            Self::Copy => BlendMode::Source,
            Self::Xor => BlendMode::Xor,
            Self::Multiply => BlendMode::Multiply,
            Self::Screen => BlendMode::Screen,
            Self::Overlay => BlendMode::Overlay,
            Self::Darken => BlendMode::Darken,
            Self::Lighten => BlendMode::Lighten,
            Self::ColorDodge => BlendMode::ColorDodge,
            Self::ColorBurn => BlendMode::ColorBurn,
            Self::HardLight => BlendMode::HardLight,
            Self::SoftLight => BlendMode::SoftLight,
            Self::Difference => BlendMode::Difference,
            Self::Exclusion => BlendMode::Exclusion,
            Self::Hue => BlendMode::Hue,
            Self::Saturation => BlendMode::Saturation,
            Self::Color => BlendMode::Color,
            Self::Luminosity => BlendMode::Luminosity,
        }
    }

    /// Whether a transparent source changes the destination (so compositing covers the
    /// whole clipping region, not only the source's bounds).
    #[must_use]
    pub const fn is_unbounded(self) -> bool {
        matches!(
            self,
            Self::SourceIn
                | Self::SourceOut
                | Self::DestinationIn
                | Self::DestinationAtop
                | Self::Copy
        )
    }
}

/// A premultiplied floating-point image covering a device-space rectangle.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Layer {
    /// Left edge in device pixels.
    pub left: i32,
    /// Top edge in device pixels.
    pub top: i32,
    /// Width.
    pub width: usize,
    /// Height.
    pub height: usize,
    /// Premultiplied RGBA in 0..1, row-major.
    pub data: Vec<[f32; 4]>,
}

impl Layer {
    /// A transparent layer.
    #[must_use]
    pub fn new(left: i32, top: i32, width: usize, height: usize) -> Self {
        Self {
            left,
            top,
            width,
            height,
            data: vec![[0.0; 4]; width * height],
        }
    }

    /// The pixel at device coordinates, transparent outside.
    #[must_use]
    pub fn get(&self, x: i64, y: i64) -> [f32; 4] {
        let lx = x - i64::from(self.left);
        let ly = y - i64::from(self.top);
        match (usize::try_from(lx), usize::try_from(ly)) {
            (Ok(lx), Ok(ly)) if lx < self.width && ly < self.height => {
                self.data[ly * self.width + lx]
            }
            _ => [0.0; 4],
        }
    }

    /// Multiply every pixel by `alpha`.
    pub fn scale_alpha(&mut self, alpha: f32) {
        if (alpha - 1.0).abs() > f32::EPSILON {
            for p in &mut self.data {
                for v in p.iter_mut() {
                    *v *= alpha;
                }
            }
        }
    }

    /// Whether every pixel is transparent.
    #[must_use]
    pub fn is_transparent(&self) -> bool {
        self.data.iter().all(|p| p[3] <= 0.0)
    }
}

fn to_byte(v: f32) -> u8 {
    // Clamped to 0..=255 first.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let byte = (v * 255.0).round().clamp(0.0, 255.0) as u8;
    byte
}

/// Quantize a premultiplied float colour to bytes (colour channels never exceed alpha).
#[must_use]
pub fn quantize(p: [f32; 4]) -> [u8; 4] {
    let a = to_byte(p[3]);
    [
        to_byte(p[0]).min(a),
        to_byte(p[1]).min(a),
        to_byte(p[2]).min(a),
        a,
    ]
}

fn lerp(a: u8, b: u8, t: u8) -> u8 {
    if t == 255 {
        return b;
    }
    let (a, b, t) = (i32::from(a), i32::from(b), i32::from(t));
    u8::try_from(a + ((b - a) * t + 127 * (b - a).signum()) / 255).unwrap_or(0)
}

fn clip_at(clip: Option<&Mask>, x: usize, y: usize) -> u8 {
    clip.map_or(255, |c| {
        let cx = i64::try_from(x).unwrap_or(0) - i64::from(c.left);
        let cy = i64::try_from(y).unwrap_or(0) - i64::from(c.top);
        match (usize::try_from(cx), usize::try_from(cy)) {
            (Ok(cx), Ok(cy)) => c.get(cx, cy),
            _ => 0,
        }
    })
}

/// Composite `layer` onto `surface` with `op`, through the clipping region `clip`.
pub fn composite_layer(surface: &mut Pixmap, layer: &Layer, op: CompositeOp, clip: Option<&Mask>) {
    let (sw, sh) = (
        i64::try_from(surface.width).unwrap_or(0),
        i64::try_from(surface.height).unwrap_or(0),
    );
    let (x0, y0, x1, y1) = if op.is_unbounded() {
        (0, 0, sw, sh)
    } else {
        let l = i64::from(layer.left);
        let t = i64::from(layer.top);
        (
            l.max(0),
            t.max(0),
            (l + i64::try_from(layer.width).unwrap_or(0)).min(sw),
            (t + i64::try_from(layer.height).unwrap_or(0)).min(sh),
        )
    };
    let mode = op.blend_mode();
    for y in y0..y1 {
        for x in x0..x1 {
            // In bounds: 0 <= x < width, 0 <= y < height.
            #[allow(clippy::cast_sign_loss, clippy::cast_possible_truncation)]
            let (ux, uy) = (x as usize, y as usize);
            let c = clip_at(clip, ux, uy);
            if c == 0 {
                continue;
            }
            let src = quantize(layer.get(x, y));
            if src[3] == 0 && !op.is_unbounded() {
                continue;
            }
            let i = (uy * surface.width + ux) * 4;
            let dst = [
                surface.data[i],
                surface.data[i + 1],
                surface.data[i + 2],
                surface.data[i + 3],
            ];
            let out = composite(dst, src, mode);
            for k in 0..4 {
                surface.data[i + k] = lerp(dst[k], out[k], c);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_every_operator() {
        for (name, op) in NAMES {
            assert_eq!(CompositeOp::parse(name), Some(op));
            assert_eq!(op.as_str(), name);
        }
        assert_eq!(CompositeOp::parse("Source-Over"), None);
        assert_eq!(CompositeOp::parse("over"), None);
    }

    #[test]
    fn unbounded_operators_clear_outside_the_source() {
        let mut surface = Pixmap::new(2, 1);
        surface.data = vec![255, 0, 0, 255, 255, 0, 0, 255];
        let mut layer = Layer::new(0, 0, 1, 1);
        layer.data[0] = [0.0, 1.0, 0.0, 1.0];
        composite_layer(&mut surface, &layer, CompositeOp::Copy, None);
        assert_eq!(surface.pixel(0, 0), [0, 255, 0, 255]);
        assert_eq!(surface.pixel(1, 0), [0, 0, 0, 0]);
    }
}
