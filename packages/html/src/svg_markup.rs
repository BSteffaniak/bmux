//! SVG markup from any [`Dom`], for drawing SVG that scripts built or changed.
//!
//! SVG rasterizers do not lay out HTML, so each `<foreignObject>` is replaced
//! by SVG text: its HTML content's lines, in the box the foreignObject
//! declares, at the content's font size, aligned as the HTML would be (inline
//! styles, so page stylesheets for SVG text do not move it). Script measurement of such content
//! (see the script prelude) uses the same font and lines, so labels fit the
//! boxes reserved for them.

use std::fmt::Write as _;

use crate::models::{NodeId, PixelSize};
use crate::seams::{Dom, NodeKind, SVG_NAMESPACE};

/// Levels of elements written below an `<svg>`: the rasterizer draws no deeper ones, and
/// refuses a document that nests much deeper.
const MAX_DEPTH: usize = 128;

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// The pixel size an inline `<svg>` declares (`width`/`height`, else its
/// `viewBox`).
pub fn intrinsic_size<D: Dom + ?Sized>(dom: &D, svg: NodeId) -> Option<PixelSize> {
    let length = |name: &str| {
        dom.attribute(svg, name)?
            .trim()
            .trim_end_matches("px")
            .parse::<f64>()
            .ok()
            .filter(|value| value.is_finite() && *value > 0.0)
    };
    let view_box = dom.attribute(svg, "viewBox").and_then(|text| {
        let parts: Vec<f64> = text
            .split([' ', ','])
            .filter(|part| !part.is_empty())
            .filter_map(|part| part.parse().ok())
            .collect();
        (parts.len() == 4 && parts[2] > 0.0 && parts[3] > 0.0).then(|| (parts[2], parts[3]))
    });
    let (width, height) = match (length("width"), length("height"), view_box) {
        (Some(w), Some(h), _) => (w, h),
        (Some(w), None, Some((vw, vh))) => (w, w * vh / vw),
        (None, Some(h), Some((vw, vh))) => (h * vw / vh, h),
        (None, None, Some(size)) => size,
        _ => return None,
    };
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    // Positive, finite lengths, clamped to the u32 range.
    Some(PixelSize::new(
        width.ceil().min(f64::from(u32::MAX)) as u32,
        height.ceil().min(f64::from(u32::MAX)) as u32,
    ))
}

/// Serialize the SVG subtree at `svg` as a standalone document.
pub fn serialize<D: Dom + ?Sized>(dom: &D, svg: NodeId) -> String {
    let mut out = String::new();
    write_node(dom, svg, 0, &mut out);
    out
}

fn write_node<D: Dom + ?Sized>(dom: &D, node: NodeId, depth: usize, out: &mut String) {
    if depth > MAX_DEPTH {
        return;
    }
    let root = depth == 0;
    match dom.kind(node) {
        Some(NodeKind::Text) => out.push_str(&escape(&dom.text_content(node))),
        Some(NodeKind::Element) => {
            let Some(tag) = dom.tag_name(node) else {
                return;
            };
            if tag == "script" {
                return;
            }
            if tag.eq_ignore_ascii_case("foreignObject") {
                foreign_object(dom, node, out);
                return;
            }
            let _ = write!(out, "<{tag}");
            let names = dom.attribute_names(node);
            if root && !names.iter().any(|name| name == "xmlns") {
                let _ = write!(out, " xmlns=\"{SVG_NAMESPACE}\"");
            }
            for name in names {
                if let Some(value) = dom.attribute(node, &name) {
                    let _ = write!(out, " {name}=\"{}\"", escape(&value));
                }
            }
            out.push('>');
            for child in dom.children(node) {
                write_node(dom, child, depth + 1, out);
            }
            let _ = write!(out, "</{tag}>");
        }
        _ => {}
    }
}

/// An inline style property of `node` or its nearest ancestor that sets it.
fn inherited_style<D: Dom + ?Sized>(dom: &D, node: NodeId, property: &str) -> Option<String> {
    let mut current = Some(node);
    while let Some(at) = current {
        if let Some(style) = dom.attribute(at, "style") {
            for declaration in style.split(';') {
                if let Some((name, value)) = declaration.split_once(':')
                    && name.trim().eq_ignore_ascii_case(property)
                {
                    return Some(
                        value
                            .trim()
                            .trim_end_matches("!important")
                            .trim()
                            .to_string(),
                    );
                }
            }
        }
        current = dom.parent(at);
    }
    None
}

fn number<D: Dom + ?Sized>(dom: &D, node: NodeId, name: &str) -> f64 {
    dom.attribute(node, name)
        .and_then(|value| value.trim().trim_end_matches("px").parse::<f64>().ok())
        .filter(|value| value.is_finite())
        .unwrap_or(0.0)
}

/// The text lines of HTML content, split at line breaks and block elements. (What is left
/// waits in a list, the last first: content can nest deeper than the stack.)
fn lines<D: Dom + ?Sized>(dom: &D, node: NodeId, current: &mut String, out: &mut Vec<String>) {
    let mut waiting: Vec<Option<NodeId>> = dom.children(node).into_iter().map(Some).collect();
    waiting.reverse();
    while let Some(next) = waiting.pop() {
        let Some(child) = next else {
            // The end of a block element.
            out.push(std::mem::take(current));
            continue;
        };
        match dom.kind(child) {
            Some(NodeKind::Text) => current.push_str(&dom.text_content(child)),
            Some(NodeKind::Element) => {
                let tag = dom.tag_name(child).unwrap_or_default();
                if tag == "br" {
                    out.push(std::mem::take(current));
                    continue;
                }
                let block = matches!(
                    tag.as_str(),
                    "div" | "p" | "li" | "tr" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6"
                );
                if block {
                    if !current.trim().is_empty() {
                        out.push(std::mem::take(current));
                    }
                    waiting.push(None);
                }
                waiting.extend(dom.children(child).into_iter().rev().map(Some));
            }
            _ => {}
        }
    }
}

fn foreign_object<D: Dom + ?Sized>(dom: &D, node: NodeId, out: &mut String) {
    let (x, y, width) = (
        number(dom, node, "x"),
        number(dom, node, "y"),
        number(dom, node, "width"),
    );
    let content = dom
        .children(node)
        .into_iter()
        .find(|&child| dom.kind(child) == Some(NodeKind::Element));
    let probe = content.unwrap_or(node);
    // The deepest element carries the most specific inline style.
    let mut deepest = probe;
    while let Some(child) = dom
        .children(deepest)
        .into_iter()
        .find(|&child| dom.kind(child) == Some(NodeKind::Element))
    {
        deepest = child;
    }
    let size = inherited_style(dom, deepest, "font-size")
        .and_then(|value| value.trim_end_matches("px").trim().parse::<f64>().ok())
        .filter(|size| size.is_finite() && *size > 0.0)
        .unwrap_or(16.0);
    let line_height = size * 1.5;
    let color = inherited_style(dom, deepest, "color");
    let centered =
        inherited_style(dom, deepest, "text-align").is_some_and(|align| align == "center");
    let mut text = Vec::new();
    let mut current = String::new();
    lines(dom, node, &mut current, &mut text);
    text.push(current);
    let text: Vec<String> = text
        .into_iter()
        .map(|line| line.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|line| !line.is_empty())
        .collect();
    let transform = dom
        .attribute(node, "transform")
        .map(|value| format!(" transform=\"{}\"", escape(&value)))
        .unwrap_or_default();
    let _ = write!(out, "<g{transform}>");
    for (index, line) in text.iter().enumerate() {
        #[allow(clippy::cast_precision_loss)]
        // A handful of lines.
        let baseline = line_height.mul_add(index as f64 + 0.5, y);
        let (anchor_x, anchor) = if centered {
            (width.mul_add(0.5, x), "middle")
        } else {
            (x, "start")
        };
        let fill = color
            .as_deref()
            .map(|color| format!(" fill=\"{}\"", escape(color)))
            .unwrap_or_default();
        let _ = write!(
            out,
            "<text x=\"{anchor_x}\" y=\"{baseline}\" style=\"font-size: {size}px; text-anchor: {anchor}; dominant-baseline: central\"{fill}>{}</text>",
            escape(line)
        );
    }
    out.push_str("</g>");
}
