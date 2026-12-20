//! `<image>`: data URLs and loader callbacks, decoded with `bmux_raster` or parsed as
//! nested SVG documents.

use std::sync::Arc;

use crate::Tree;
use crate::doc::NodeId;
use crate::tree::{Image, ImageKind, ImageRendering, Node, RasterImage, Rect, Units};
use crate::values::{Length, parse_aspect, parse_length};

use super::{Axis, Converter, State};

/// The natural size of image content in user units.
pub fn intrinsic_size(kind: &ImageKind) -> (f32, f32) {
    match kind {
        #[allow(clippy::cast_precision_loss)] // Image sides are bounded by the limits.
        ImageKind::Raster(r) => (r.width as f32, r.height as f32),
        ImageKind::Svg(t) => (t.size().width(), t.size().height()),
    }
}

impl Converter<'_> {
    pub fn convert_image(&mut self, node: NodeId, state: &State, out: &mut Vec<Node>) {
        let Some(href) = self
            .doc
            .attr(node, "href")
            .map(str::trim)
            .map(str::to_owned)
        else {
            return;
        };
        let Some(kind) = self.load_image(&href) else {
            return;
        };
        let zero = Length::zero();
        let x = self.length_attr(node, "x", Axis::X, state, zero);
        let y = self.length_attr(node, "y", Axis::Y, state, zero);
        let (iw, ih) = intrinsic_size(&kind);
        let side = |c: &mut Self, name: &str, axis: Axis| -> Option<f32> {
            let v = c.doc.attr(node, name)?.trim();
            if v == "auto" {
                return None;
            }
            let l = parse_length(v)?;
            Some(c.user_length(node, l, axis, state, Units::UserSpaceOnUse))
        };
        let (w, h) = match (side(self, "width", Axis::X), side(self, "height", Axis::Y)) {
            (Some(w), Some(h)) => (w, h),
            (Some(w), None) => (w, if iw > 0.0 { w * ih / iw } else { 0.0 }),
            (None, Some(h)) => (if ih > 0.0 { h * iw / ih } else { 0.0 }, h),
            (None, None) => (iw, ih),
        };
        if !(w > 0.0 && h > 0.0) {
            return;
        }
        let visible = !matches!(
            self.doc.prop(node, "visibility"),
            Some("hidden" | "collapse")
        );
        let rendering = match self.doc.prop(node, "image-rendering") {
            Some("optimizeSpeed" | "pixelated" | "crisp-edges") => ImageRendering::Pixelated,
            _ => ImageRendering::Smooth,
        };
        out.push(Node::Image(Box::new(Image {
            id: self.doc.attr(node, "id").unwrap_or("").to_owned(),
            visible,
            view_rect: Rect::new(x, y, w, h),
            aspect: parse_aspect(self.doc.attr(node, "preserveAspectRatio").unwrap_or("")),
            rendering,
            kind,
        })));
    }

    /// Fetch and decode an image reference.
    pub fn load_image(&self, href: &str) -> Option<ImageKind> {
        let limits = &self.opt.limits;
        let (bytes, mime) = if let Some(rest) = href.strip_prefix("data:") {
            decode_data_url(rest, limits.max_image_bytes)?
        } else {
            let loader = self.opt.image_loader.as_ref()?;
            let decoded = percent_decode(href.as_bytes(), href.len())?;
            let bytes = loader(&String::from_utf8_lossy(&decoded))?;
            if bytes.len() > limits.max_image_bytes {
                return None;
            }
            (bytes, String::new())
        };
        let is_svg = mime.contains("svg")
            || bytes.starts_with(&[0x1f, 0x8b])
            || bytes
                .iter()
                .find(|b| !b.is_ascii_whitespace())
                .is_some_and(|&b| b == b'<');
        if is_svg {
            if self.nesting >= limits.max_image_nesting {
                return None;
            }
            // Nested documents may not load further external resources.
            let mut nested = self.opt.clone();
            nested.image_loader = None;
            let tree = Tree::from_data_nested(&bytes, &nested, self.nesting + 1).ok()?;
            return Some(ImageKind::Svg(Arc::new(tree)));
        }
        let max_side =
            u32::try_from(limits.max_image_pixels.min(u64::from(u32::MAX))).unwrap_or(u32::MAX);
        let raster = bmux_raster::decode(
            &bytes,
            max_side,
            max_side,
            limits.max_image_pixels.saturating_mul(4),
        )
        .ok()?;
        if u64::from(raster.width) * u64::from(raster.height) > limits.max_image_pixels
            || raster.width == 0
            || raster.height == 0
        {
            return None;
        }
        let mut data = raster.rgba;
        for px in data.as_chunks_mut::<4>().0 {
            *px = bmux_raster::path::composite::premultiply(*px);
        }
        Some(ImageKind::Raster(Arc::new(RasterImage {
            width: raster.width,
            height: raster.height,
            data,
        })))
    }
}

/// Decode the part of a `data:` URL after the scheme: `[mime][;base64],payload`.
fn decode_data_url(rest: &str, limit: usize) -> Option<(Vec<u8>, String)> {
    let (meta, payload) = rest.split_once(',')?;
    let meta = meta.trim().to_ascii_lowercase();
    let base64 = meta.split(';').any(|p| p.trim() == "base64");
    let mime = meta.split(';').next().unwrap_or("").trim().to_owned();
    let bytes = if base64 {
        decode_base64(payload, limit)?
    } else {
        percent_decode(payload.as_bytes(), limit)?
    };
    Some((bytes, mime))
}

fn decode_base64(s: &str, limit: usize) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity((s.len() / 4 * 3).min(limit));
    let mut acc = 0u32;
    let mut bits = 0u32;
    for b in s.bytes() {
        let v = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            b'=' => break,
            b' ' | b'\t' | b'\r' | b'\n' | b'\x0c' => continue,
            _ => return None,
        };
        acc = (acc << 6) | u32::from(v);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(u8::try_from((acc >> bits) & 0xff).unwrap_or(0));
            if out.len() > limit {
                return None;
            }
        }
    }
    Some(out)
}

fn percent_decode(b: &[u8], limit: usize) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(b.len().min(limit));
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && i + 2 < b.len()
            && let (Some(h), Some(l)) = (hex(b[i + 1]), hex(b[i + 2]))
        {
            out.push(h * 16 + l);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
        if out.len() > limit {
            return None;
        }
    }
    Some(out)
}

const fn hex(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_data_urls() {
        assert_eq!(decode_base64("aGVs bG8=", 100).unwrap(), b"hello");
        let (bytes, mime) = decode_data_url("image/svg+xml;utf8,%3Csvg%2F%3E", 100).unwrap();
        assert_eq!(bytes, b"<svg/>");
        assert_eq!(mime, "image/svg+xml");
        assert!(decode_base64("!!", 100).is_none());
    }
}
