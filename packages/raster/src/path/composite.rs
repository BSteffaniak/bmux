//! Premultiplied RGBA8 pixmaps, paints, clip masks and Porter-Duff compositing.

use super::{FillRule, Mask, Path, Transform, rasterize_in};

/// A premultiplied RGBA8 image, rows top to bottom.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pixmap {
    /// Width in pixels.
    pub width: usize,
    /// Height in pixels.
    pub height: usize,
    /// Premultiplied RGBA bytes.
    pub data: Vec<u8>,
}

impl Pixmap {
    /// A transparent pixmap.
    #[must_use]
    pub fn new(width: usize, height: usize) -> Self {
        Self {
            width,
            height,
            data: vec![0; width * height * 4],
        }
    }

    /// The premultiplied pixel at (`x`, `y`), transparent outside.
    #[must_use]
    pub fn pixel(&self, x: usize, y: usize) -> [u8; 4] {
        if x >= self.width || y >= self.height {
            return [0; 4];
        }
        let i = (y * self.width + x) * 4;
        [
            self.data[i],
            self.data[i + 1],
            self.data[i + 2],
            self.data[i + 3],
        ]
    }

    /// Straight-alpha RGBA bytes.
    #[must_use]
    pub fn to_straight(&self) -> Vec<u8> {
        self.data
            .as_chunks::<4>()
            .0
            .iter()
            .flat_map(|p| unpremultiply([p[0], p[1], p[2], p[3]]))
            .collect()
    }
}

/// Premultiply a straight-alpha colour.
#[must_use]
pub fn premultiply(c: [u8; 4]) -> [u8; 4] {
    let a = u16::from(c[3]);
    let m = |v: u8| u8::try_from((u16::from(v) * a + 127) / 255).unwrap_or(255);
    [m(c[0]), m(c[1]), m(c[2]), c[3]]
}

/// Un-premultiply a colour.
#[must_use]
pub fn unpremultiply(c: [u8; 4]) -> [u8; 4] {
    if c[3] == 0 {
        return [0; 4];
    }
    let a = u16::from(c[3]);
    let m = |v: u8| u8::try_from(((u16::from(v) * 255 + a / 2) / a).min(255)).unwrap_or(255);
    [m(c[0]), m(c[1]), m(c[2]), c[3]]
}

/// Porter-Duff operators.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BlendMode {
    /// Clear.
    Clear,
    /// Source only.
    Source,
    /// Destination only.
    Destination,
    /// Source over destination.
    #[default]
    SourceOver,
    /// Destination over source.
    DestinationOver,
    /// Source inside destination.
    SourceIn,
    /// Destination inside source.
    DestinationIn,
    /// Source outside destination.
    SourceOut,
    /// Destination outside source.
    DestinationOut,
    /// Source atop destination.
    SourceAtop,
    /// Destination atop source.
    DestinationAtop,
    /// Exclusive or.
    Xor,
    /// Saturating addition.
    Plus,
}

/// What a fill paints.
#[derive(Clone, Copy)]
pub enum Paint<'a> {
    /// A premultiplied colour.
    Solid([u8; 4]),
    /// A shader returning the premultiplied colour at a device-space pixel centre.
    Shader(&'a dyn Fn(f32, f32) -> [u8; 4]),
}

impl std::fmt::Debug for Paint<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Solid(c) => write!(f, "Solid({c:?})"),
            Self::Shader(_) => f.write_str("Shader"),
        }
    }
}

fn mul(a: u8, b: u8) -> u16 {
    (u16::from(a) * u16::from(b) + 127) / 255
}

/// Composite premultiplied `src` onto `dst` with `mode`.
#[must_use]
pub fn composite(dst: [u8; 4], src: [u8; 4], mode: BlendMode) -> [u8; 4] {
    let (sa, da) = (src[3], dst[3]);
    let pd = |fs: u8, fd: u8| -> [u8; 4] {
        std::array::from_fn(|i| {
            u8::try_from((mul(src[i], fs) + mul(dst[i], fd)).min(255)).unwrap_or(255)
        })
    };
    match mode {
        BlendMode::Clear => [0; 4],
        BlendMode::Source => src,
        BlendMode::Destination => dst,
        BlendMode::SourceOver => pd(255, 255 - sa),
        BlendMode::DestinationOver => pd(255 - da, 255),
        BlendMode::SourceIn => pd(da, 0),
        BlendMode::DestinationIn => pd(0, sa),
        BlendMode::SourceOut => pd(255 - da, 0),
        BlendMode::DestinationOut => pd(0, 255 - sa),
        BlendMode::SourceAtop => pd(da, 255 - sa),
        BlendMode::DestinationAtop => pd(255 - da, sa),
        BlendMode::Xor => pd(255 - da, 255 - sa),
        BlendMode::Plus => std::array::from_fn(|i| src[i].saturating_add(dst[i])),
    }
}

fn lerp(a: u8, b: u8, t: u16) -> u8 {
    let (a, b) = (i32::from(a), i32::from(b));
    u8::try_from(a + ((b - a) * i32::from(t) + 127 * (b - a).signum()) / 255).unwrap_or(0)
}

/// Paint `mask` (positioned by its `left` / `top`) into `pixmap`, optionally clipped by
/// `clip` (a mask in the pixmap's coordinate space).
pub fn fill_mask(
    pixmap: &mut Pixmap,
    mask: &Mask,
    paint: Paint<'_>,
    mode: BlendMode,
    clip: Option<&Mask>,
) {
    for my in 0..mask.height {
        let Ok(y) = usize::try_from(i64::from(mask.top) + i64::try_from(my).unwrap_or(0)) else {
            continue;
        };
        if y >= pixmap.height {
            continue;
        }
        for mx in 0..mask.width {
            let Ok(x) = usize::try_from(i64::from(mask.left) + i64::try_from(mx).unwrap_or(0))
            else {
                continue;
            };
            if x >= pixmap.width {
                continue;
            }
            let mut cov = u16::from(mask.get(mx, my));
            if let Some(c) = clip {
                let cx = i64::try_from(x).unwrap_or(0) - i64::from(c.left);
                let cy = i64::try_from(y).unwrap_or(0) - i64::from(c.top);
                let v = match (usize::try_from(cx), usize::try_from(cy)) {
                    (Ok(cx), Ok(cy)) => c.get(cx, cy),
                    _ => 0,
                };
                cov = (cov * u16::from(v) + 127) / 255;
            }
            if cov == 0 {
                continue;
            }
            #[allow(clippy::cast_precision_loss)] // Pixel coordinates are small.
            let src = match paint {
                Paint::Solid(c) => c,
                Paint::Shader(f) => f(x as f32 + 0.5, y as f32 + 0.5),
            };
            let i = (y * pixmap.width + x) * 4;
            let dst = [
                pixmap.data[i],
                pixmap.data[i + 1],
                pixmap.data[i + 2],
                pixmap.data[i + 3],
            ];
            let out = composite(dst, src, mode);
            for k in 0..4 {
                pixmap.data[i + k] = lerp(dst[k], out[k], cov);
            }
        }
    }
}

/// Fill `path` (mapped by `transform` to pixels) into `pixmap`.
pub fn fill_path(
    pixmap: &mut Pixmap,
    path: &Path,
    transform: &Transform,
    fill: FillRule,
    paint: Paint<'_>,
    mode: BlendMode,
    clip: Option<&Mask>,
) {
    let bounds = [
        0,
        0,
        i32::try_from(pixmap.width).unwrap_or(i32::MAX),
        i32::try_from(pixmap.height).unwrap_or(i32::MAX),
    ];
    let mask = rasterize_in(path, transform, fill, Some(bounds));
    fill_mask(pixmap, &mask, paint, mode, clip);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::path::PathSink;

    #[test]
    fn porter_duff_operators() {
        let red = [255, 0, 0, 255];
        let half_blue = [0, 0, 128, 128];
        assert_eq!(
            composite(red, half_blue, BlendMode::SourceOver),
            [127, 0, 128, 255]
        );
        assert_eq!(composite(red, half_blue, BlendMode::DestinationOver), red);
        assert_eq!(composite([0; 4], red, BlendMode::SourceIn), [0; 4]);
        assert_eq!(composite(red, half_blue, BlendMode::Clear), [0; 4]);
        assert_eq!(
            composite(red, half_blue, BlendMode::Plus),
            [255, 0, 128, 255]
        );
        let back = unpremultiply(premultiply([200, 100, 50, 128]));
        assert!(
            back.iter()
                .zip([200u8, 100, 50, 128])
                .all(|(a, b)| a.abs_diff(b) <= 1)
        );
    }

    #[test]
    fn fills_paths_with_solid_and_shader_paints_and_clips() {
        let mut p = Path::new();
        p.move_to(0.0, 0.0);
        p.line_to(4.0, 0.0);
        p.line_to(4.0, 4.0);
        p.line_to(0.0, 4.0);
        p.close();
        let mut pixmap = Pixmap::new(4, 4);
        fill_path(
            &mut pixmap,
            &p,
            &Transform::IDENTITY,
            FillRule::NonZero,
            Paint::Solid([0, 255, 0, 255]),
            BlendMode::SourceOver,
            None,
        );
        assert_eq!(pixmap.pixel(3, 3), [0, 255, 0, 255]);
        let shader = |x: f32, _y: f32| {
            if x < 2.0 {
                [255, 0, 0, 255]
            } else {
                [0, 0, 255, 255]
            }
        };
        let clip = Mask {
            width: 4,
            height: 2,
            left: 0,
            top: 0,
            data: vec![255; 8],
        };
        fill_path(
            &mut pixmap,
            &p,
            &Transform::IDENTITY,
            FillRule::NonZero,
            Paint::Shader(&shader),
            BlendMode::SourceOver,
            Some(&clip),
        );
        assert_eq!(pixmap.pixel(0, 0), [255, 0, 0, 255]);
        assert_eq!(pixmap.pixel(3, 1), [0, 0, 255, 255]);
        assert_eq!(pixmap.pixel(3, 3), [0, 255, 0, 255]);
    }
}
