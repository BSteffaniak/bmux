//! Painting: the page as `bmux_paint` sees it.
//!
//! [`PageSource`] answers `bmux_paint`'s questions about layout keys (styles, generated
//! content, element semantics, form controls and replaced content) from the page's arena and
//! prepared styles. `bmux_paint` builds the display list from the fragment tree and projects
//! it onto cells as the [`crate::models::LayoutSnapshot`].

use bmux_css::properties::ComputedValues;
use bmux_dom::NodeId as Id;
use bmux_layout::input::NodeKey;
use bmux_paint::{ControlContent, IslandContent, PaintSource, Pseudo, Resolved, Semantics};

use super::dom::{NativeDom, ext};
use super::image_source::image_source;
use super::images::{Image, Images};
use super::style::{Generated, Styles, split_key};
use crate::assets::AssetLoader;
use crate::models::{FocusRole, IslandKind, IslandSource, NodeId};

/// The page's arena and styles behind `bmux_paint`'s [`PaintSource`].
pub struct PageSource<'a> {
    /// The page's DOM.
    pub page: &'a NativeDom,
    /// Prepared styles.
    pub styles: &'a Styles,
    /// Resolves link targets.
    pub assets: &'a AssetLoader,
    /// Loaded images.
    pub images: &'a Images,
    /// The frames shown in `<iframe>`s (which paint them, not a placeholder).
    pub frames: Option<&'a std::collections::BTreeMap<NodeId, crate::frames::FrameSlot>>,
}

const fn key(id: Id) -> NodeKey {
    NodeKey(id.to_bits())
}

impl PageSource<'_> {
    const fn dom(&self) -> &bmux_dom::Dom {
        &self.page.dom
    }

    const fn element(element: NodeKey) -> Option<Id> {
        split_key(element.0).0
    }

    fn fieldset_legend(&self, fieldset: Id) -> Option<Id> {
        let dom = self.dom();
        if !dom.is_html_element(fieldset, "fieldset") {
            return None;
        }
        dom.first_element_child(fieldset)
            .filter(|&child| dom.is_html_element(child, "legend"))
    }
}

impl PaintSource for PageSource<'_> {
    fn resolve(&self, node: NodeKey) -> Option<Resolved<'_>> {
        let (id, generated) = split_key(node.0);
        let id = id?;
        let entry = self.styles.get(id)?;
        let (style, pseudo) = match generated {
            None => (&entry.layout, None),
            Some(Generated::Before | Generated::BeforeText) => {
                (entry.before.as_ref()?, Some(Pseudo::Before))
            }
            Some(Generated::After | Generated::AfterText) => {
                (entry.after.as_ref()?, Some(Pseudo::After))
            }
            Some(Generated::Backdrop) => (entry.backdrop.as_deref()?, Some(Pseudo::Backdrop)),
            Some(_) => (entry.marker.as_ref()?, Some(Pseudo::Marker)),
        };
        Some(Resolved {
            element: key(id),
            node: ext(id),
            pseudo,
            style,
            heavy: entry.heavy,
            bar: entry.bar,
        })
    }

    fn parent(&self, node: NodeKey) -> Option<NodeKey> {
        // The flat tree: slotted nodes take their slot's decorations and backgrounds, and
        // shadow trees their host's.
        let id = Self::element(node)?;
        let dom = self.dom();
        dom.flat_tree_parent(id).or_else(|| dom.parent(id)).map(key)
    }

    fn style(&self, element: NodeKey) -> Option<&ComputedValues> {
        let id = Self::element(element)?;
        self.styles.get(id).map(|entry| &entry.layout)
    }

    fn node_id(&self, element: NodeKey) -> NodeId {
        Self::element(element).map_or(NodeId(element.0), ext)
    }

    fn semantics(&self, element: NodeKey) -> Semantics {
        let Some(id) = Self::element(element) else {
            return Semantics::default();
        };
        let dom = self.dom();
        let html = dom.is_html_namespace(id);
        let tag = dom.local_name(id).unwrap_or("");
        let anchor = dom.get_attribute(id, "id").or_else(|| {
            (html && tag == "a")
                .then(|| dom.get_attribute(id, "name"))
                .flatten()
        });
        let document = dom.document();
        Semantics {
            anchor,
            focus: focus_role(dom, id, html, tag).map(|role| (role, tab_index(dom, id))),
            legend: self.fieldset_legend(id).map(key),
            is_legend: tag == "legend"
                && dom
                    .parent(id)
                    .and_then(|fieldset| self.fieldset_legend(fieldset))
                    == Some(id),
            focused: dom.focused_element(document) == Some(id),
        }
    }

    fn code_like(&self, element: NodeKey) -> bool {
        Self::element(element).is_some_and(|id| {
            matches!(
                self.dom().local_name(id),
                Some("code" | "pre" | "kbd" | "samp" | "tt")
            )
        })
    }

    fn link_href(&self, element: NodeKey) -> Option<String> {
        let id = Self::element(element)?;
        let dom = self.dom();
        if !dom.is_html_element(id, "a") {
            return None;
        }
        dom.get_attribute(id, "href")
            .map(|href| self.assets.resolve_href(&href))
    }

    fn id_attribute(&self, element: NodeKey) -> Option<String> {
        self.dom().get_attribute(Self::element(element)?, "id")
    }

    fn island(&self, element: NodeKey) -> Option<IslandContent> {
        let id = Self::element(element)?;
        let dom = self.dom();
        let tag = dom.local_name(id)?;
        let svg_root = tag == "svg"
            && dom
                .parent(id)
                .is_none_or(|parent| dom.local_name(parent) != Some("svg"));
        let html = dom.is_html_namespace(id);
        if !(svg_root || (html && matches!(tag, "img" | "canvas"))) {
            return None;
        }
        let svg_raster = cfg!(feature = "svg-raster");
        let unavailable = |reason: &str| IslandSource::Unavailable {
            reason: reason.to_string(),
        };
        let (kind, intrinsic, source) = match tag {
            "img" => match image_source(dom, id, &self.styles.device())
                .and_then(|source| self.images.peek(self.assets, &source.url))
            {
                Some(Image::Raster(image)) => {
                    (IslandKind::Image, Some(image.size), IslandSource::Lazy)
                }
                Some(Image::Svg(_, size)) if svg_raster => {
                    (IslandKind::Svg, *size, IslandSource::Lazy)
                }
                Some(Image::Svg(_, size)) => (
                    IslandKind::Svg,
                    *size,
                    unavailable("SVG needs the svg-raster feature"),
                ),
                _ => (
                    IslandKind::Image,
                    None,
                    unavailable("the image did not load"),
                ),
            },
            "canvas" => (
                IslandKind::Canvas,
                None,
                unavailable("canvas needs scripts"),
            ),
            _ => {
                let size = crate::svg_markup::intrinsic_size(self.page, ext(id));
                if svg_raster {
                    (IslandKind::Svg, size, IslandSource::Lazy)
                } else {
                    (
                        IslandKind::Svg,
                        size,
                        unavailable("SVG needs the svg-raster feature"),
                    )
                }
            }
        };
        let alt = dom
            .get_attribute(id, "alt")
            .or_else(|| dom.get_attribute(id, "aria-label"))
            .or_else(|| {
                (tag == "svg")
                    .then(|| {
                        dom.children(id)
                            .find(|&child| dom.local_name(child) == Some("title"))
                            .map(|title| dom.descendant_text_content(title))
                    })
                    .flatten()
            })
            .map(|alt| alt.split_whitespace().collect::<Vec<_>>().join(" "))
            .filter(|alt| !alt.is_empty());
        Some(IslandContent {
            kind,
            intrinsic,
            source,
            alt,
            caption: figure_caption(dom, id),
        })
    }

    fn memo_epoch(&self) -> Option<u64> {
        // Styles, the tree and attributes, image loads and focus: what the answers read.
        let dom = self.dom();
        let focused = dom.focused_element(dom.document()).map_or(0, Id::to_bits);
        let mut epoch: u64 = 0xcbf2_9ce4_8422_2325;
        for part in [
            dom.version(),
            self.styles.generation,
            self.images.completions,
            focused,
            self.frames.map_or(0, |frames| frames.len() as u64),
        ] {
            epoch = (epoch ^ part).wrapping_mul(0x0100_0000_01b3);
        }
        Some(epoch)
    }

    fn controls(&self, element: NodeKey) -> Vec<ControlContent> {
        let mut out = Vec::new();
        let Some(id) = Self::element(element) else {
            return out;
        };
        let dom = self.dom();
        if !dom.is_html_namespace(id) {
            return out;
        }
        let tag = dom.local_name(id).unwrap_or("");
        let node = ext(id);
        let page = self.page;
        if tag == "input" && crate::controls::is_range(page, node) {
            out.push(ControlContent::Range(
                crate::controls::range(page, node).fraction(),
            ));
        }
        if matches!(tag, "input" | "select" | "textarea")
            && let Some((text, placeholder)) = crate::controls::display_text(page, node)
        {
            out.push(ControlContent::Text { text, placeholder });
        }
        let framed =
            tag == "iframe" && self.frames.is_some_and(|frames| frames.contains_key(&node));
        if matches!(tag, "iframe" | "video" | "embed" | "object") && !framed {
            let label = match tag {
                "video" => "[video]",
                "iframe" => "[frame]",
                _ => "[embedded content]",
            };
            out.push(ControlContent::Text {
                text: label.to_string(),
                placeholder: false,
            });
        }
        out
    }
}

fn figure_caption(dom: &bmux_dom::Dom, node: Id) -> Option<String> {
    let mut at = dom.parent(node);
    for _ in 0..3 {
        let parent = at?;
        if dom.is_html_element(parent, "figure") {
            return dom
                .element_children(parent)
                .find(|&child| dom.is_html_element(child, "figcaption"))
                .map(|caption| {
                    dom.descendant_text_content(caption)
                        .split_whitespace()
                        .collect::<Vec<_>>()
                        .join(" ")
                });
        }
        at = dom.parent(parent);
    }
    None
}

fn focus_role(dom: &bmux_dom::Dom, id: Id, html: bool, tag: &str) -> Option<FocusRole> {
    let explicit = dom
        .get_attribute(id, "tabindex")
        .and_then(|value| value.trim().parse::<i32>().ok());
    if explicit.is_some_and(|index| index < 0) {
        return None;
    }
    if !html {
        return explicit.map(|_| FocusRole::Other);
    }
    match tag {
        // Links register from their text so their focus geometry is painted text.
        "a" => None,
        "button" => Some(FocusRole::Button),
        "input" | "select" | "textarea" => Some(FocusRole::Input),
        "summary" => Some(FocusRole::Summary),
        _ => explicit.map(|_| FocusRole::Other),
    }
}

fn tab_index(dom: &bmux_dom::Dom, id: Id) -> i32 {
    dom.get_attribute(id, "tabindex")
        .and_then(|value| value.trim().parse().ok())
        .unwrap_or(0)
}
