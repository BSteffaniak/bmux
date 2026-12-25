//! Fragments: the immutable output of layout.
//!
//! Every fragment's children are positioned relative to the fragment's own border-box origin,
//! so a cached subtree can be reused at a different position. [`crate::tree::FragmentTree`]
//! flattens the result into absolute coordinates for painting and queries.

use std::ops::Range;
use std::sync::Arc;

use crate::boxtree::BoxId;
use crate::geom::{Point, Rect, Sides, Size};
use crate::input::NodeKey;

/// A text fragment: part of one text box on one line.
#[derive(Debug, Clone, PartialEq)]
pub struct TextFragment {
    /// The white-space-processed text of the inline formatting context.
    pub text: Arc<str>,
    /// The byte range of this fragment in `text`.
    pub range: Range<usize>,
    /// The byte range in the source text node.
    pub source_range: Range<usize>,
    /// The baseline, from the fragment's top.
    pub baseline: f32,
    /// Whether the text runs right to left (an odd bidi level): glyphs paint in reverse.
    pub rtl: bool,
    /// Whether the text runs vertically (a vertical writing mode): glyphs stack top to
    /// bottom in a fragment whose height is its advance.
    pub vertical: bool,
}

impl TextFragment {
    /// The fragment's text.
    #[must_use]
    pub fn as_str(&self) -> &str {
        self.text.get(self.range.clone()).unwrap_or("")
    }
}

/// What a fragment represents.
#[derive(Debug, Clone, PartialEq)]
pub enum FragmentKind {
    /// A box: block-level, atomic inline, flex / grid / table part, replaced element.
    Box,
    /// The part of an inline box on one line.
    InlineBox {
        /// Whether this is the first fragment of the box (has start decorations).
        first: bool,
        /// Whether this is the last fragment of the box (has end decorations).
        last: bool,
    },
    /// A line box.
    Line {
        /// The baseline, from the line's top.
        baseline: f32,
    },
    /// Text.
    Text(TextFragment),
    /// A run of consecutive children of a block container with many children, grouped so
    /// that layout and the fragment tree touch only the group a change falls in (see the
    /// crate README, "Wide containers"). A group is transparent: it has no box, paints
    /// nothing, is never hit, and its children are its container's children for every
    /// purpose but their offsets, which are relative to the group (at its origin, sized
    /// zero; its `overflow` is its children's).
    Group,
}

/// Bit flags describing a box fragment.
#[allow(clippy::struct_excessive_bools)]
// Independent flags, kept as plain fields for readability.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FragmentFlags {
    /// The box is a scroll container (overflow not visible).
    pub scroll_container: bool,
    /// The box is floated.
    pub float: bool,
    /// The box is absolutely or fixed positioned.
    pub out_of_flow: bool,
    /// The box is an outside list marker.
    pub marker: bool,
    /// The box is placed against a containing block whose block size is not known yet
    /// (progressive layout stopped inside it): its place is provisional, so it is neither
    /// painted nor hit until a layout that goes on past it (`FragmentTree` walks skip it).
    pub provisional: bool,
}

/// One fragment.
#[derive(Debug, Clone, PartialEq)]
pub struct Fragment {
    /// The box that generated it.
    pub box_id: Option<BoxId>,
    /// The generating node (`None` for anonymous boxes).
    pub node: Option<NodeKey>,
    /// The kind.
    pub kind: FragmentKind,
    /// The border-box size.
    pub size: Size,
    /// Used border widths.
    pub border: Sides,
    /// Used padding.
    pub padding: Sides,
    /// Used margins.
    pub margin: Sides,
    /// The first baseline from the border-box top, if any.
    pub baseline: Option<f32>,
    /// The scrollable overflow rectangle relative to the border-box origin (it always
    /// contains the padding box).
    pub overflow: Rect,
    /// Flags.
    pub flags: FragmentFlags,
    /// Children with their offsets from this fragment's border-box origin.
    pub children: Vec<Child>,
    /// Column rule rectangles of a multi-column container, relative to the border-box
    /// origin (painted with the box's `column-rule-*` style).
    pub column_rules: Vec<Rect>,
}

/// A positioned child fragment.
#[derive(Debug, Clone, PartialEq)]
pub struct Child {
    /// Offset of the child's border box from the parent's border-box origin.
    pub offset: Point,
    /// The child.
    pub fragment: Arc<Fragment>,
}

impl Fragment {
    /// An empty box fragment.
    #[must_use]
    pub fn new(kind: FragmentKind, size: Size) -> Self {
        Self {
            box_id: None,
            node: None,
            kind,
            size,
            border: Sides::ZERO,
            padding: Sides::ZERO,
            margin: Sides::ZERO,
            baseline: None,
            overflow: Rect::from_origin_size(Point::ZERO, size),
            flags: FragmentFlags::default(),
            children: Vec::new(),
            column_rules: Vec::new(),
        }
    }

    /// The fragment without its children (of which a long list takes time to copy).
    pub(crate) fn childless(&self) -> Self {
        Self {
            box_id: self.box_id,
            node: self.node,
            kind: self.kind.clone(),
            size: self.size,
            border: self.border,
            padding: self.padding,
            margin: self.margin,
            baseline: self.baseline,
            overflow: self.overflow,
            flags: self.flags,
            children: Vec::new(),
            column_rules: self.column_rules.clone(),
        }
    }

    /// The border-box rectangle at the origin.
    #[must_use]
    pub const fn border_rect(&self) -> Rect {
        Rect::from_origin_size(Point::ZERO, self.size)
    }

    /// The padding-box rectangle relative to the border-box origin.
    #[must_use]
    pub fn padding_rect(&self) -> Rect {
        self.border_rect().deflate(&self.border)
    }

    /// The content-box rectangle relative to the border-box origin.
    #[must_use]
    pub fn content_rect(&self) -> Rect {
        self.padding_rect().deflate(&self.padding)
    }

    /// A group of `children` (offsets relative to the group's origin).
    #[must_use]
    pub fn group(children: Vec<Child>) -> Self {
        let mut fragment = Self::new(FragmentKind::Group, Size::ZERO);
        fragment.children = children;
        fragment.overflow = fragment.children_extent().unwrap_or_default();
        fragment
    }

    /// Whether this is a [`FragmentKind::Group`].
    #[must_use]
    pub const fn is_group(&self) -> bool {
        matches!(self.kind, FragmentKind::Group)
    }

    /// The children with groups (which may hold groups) looked through, with their
    /// offsets from this fragment.
    #[must_use]
    pub fn ungrouped_children(&self) -> Vec<(Point, &Arc<Self>)> {
        fn visit<'f>(fragment: &'f Fragment, at: Point, out: &mut Vec<(Point, &'f Arc<Fragment>)>) {
            for child in &fragment.children {
                let offset = at + child.offset;
                if child.fragment.is_group() {
                    visit(&child.fragment, offset, out);
                } else {
                    out.push((offset, &child.fragment));
                }
            }
        }
        let mut out = Vec::with_capacity(self.children.len());
        visit(self, Point::ZERO, &mut out);
        out
    }

    /// The union of what the children contribute to scrollable overflow, relative to the
    /// border-box origin (groups contribute their children's).
    fn children_extent(&self) -> Option<Rect> {
        let mut content: Option<Rect> = None;
        for child in &self.children {
            let fragment = &child.fragment;
            let child_rect = if fragment.is_group() {
                if fragment.children.is_empty() {
                    continue;
                }
                fragment.overflow
            } else if matches!(fragment.kind, FragmentKind::Text(_)) && fragment.size.width <= 0.0 {
                continue;
            } else if fragment.flags.scroll_container {
                fragment.border_rect()
            } else {
                fragment.overflow.union(&fragment.border_rect())
            };
            let child_rect = child_rect.translate(child.offset);
            content = Some(content.map_or(child_rect, |c| c.union(&child_rect)));
        }
        content
    }

    /// Computes `overflow` from the padding box and the children (CSS Overflow 3 §2.2):
    /// children's border boxes and, for children that do not clip, their own overflow.
    pub fn compute_overflow(&mut self) {
        let mut rect = self.padding_rect();
        if rect.is_empty() {
            rect = self.border_rect();
        }
        if let Some(content) = self.children_extent() {
            // Scrollable overflow includes the content plus the end padding.
            let padded = Rect::new(
                content.x,
                content.y,
                content.width + self.padding.right,
                content.height + self.padding.bottom,
            );
            rect = rect.union(&padded);
        }
        self.overflow = rect;
    }
}
