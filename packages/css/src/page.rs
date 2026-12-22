//! `@page` rules (CSS Paged Media 3): page selectors, page sizes and page margins, and the
//! cascade that gives one page its box.

use std::sync::Arc;

use crate::properties::custom::trim;
use crate::syntax::{BlockItem, ComponentValue, Cursor, Token, parse_block_contents};
use crate::values::length::{LengthOptions, LengthPercentage};

/// CSS px per inch.
const PX_PER_IN: f32 = 96.0;
/// CSS px per millimetre.
const PX_PER_MM: f32 = PX_PER_IN / 25.4;

/// A page pseudo-class (§4.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PagePseudo {
    /// `:first`.
    First,
    /// `:blank`.
    Blank,
    /// `:left`.
    Left,
    /// `:right`.
    Right,
}

impl PagePseudo {
    /// Whether `page` has it.
    #[must_use]
    pub const fn matches(self, page: &PageContext<'_>) -> bool {
        match self {
            Self::First => page.index == 0,
            Self::Blank => page.blank,
            Self::Left => page.left,
            Self::Right => !page.left,
        }
    }
}

/// One page selector (`name? :first? :left? ...`); a rule with none matches every page.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PageSelector {
    /// The page name (`@page chapter`), matched against `page`.
    pub name: Option<Arc<str>>,
    /// The pseudo-classes.
    pub pseudos: Vec<PagePseudo>,
}

impl PageSelector {
    /// Specificity (§4.2): names, then `:first` / `:blank`, then `:left` / `:right`.
    #[must_use]
    pub fn specificity(&self) -> (u8, u8, u8) {
        let count = |kinds: &[PagePseudo]| {
            u8::try_from(self.pseudos.iter().filter(|p| kinds.contains(p)).count())
                .unwrap_or(u8::MAX)
        };
        (
            u8::from(self.name.is_some()),
            count(&[PagePseudo::First, PagePseudo::Blank]),
            count(&[PagePseudo::Left, PagePseudo::Right]),
        )
    }

    /// Whether it matches `page`.
    #[must_use]
    pub fn matches(&self, page: &PageContext<'_>) -> bool {
        self.name
            .as_deref()
            .is_none_or(|name| page.name == Some(name))
            && self.pseudos.iter().all(|pseudo| pseudo.matches(page))
    }
}

/// A page box size (`size`, §7.1).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PageSize {
    /// `auto`: the host's page size.
    Auto,
    /// `portrait`: the host's size, taller than wide.
    Portrait,
    /// `landscape`: the host's size, wider than tall.
    Landscape,
    /// An explicit size in CSS px (width, height).
    Size(f32, f32),
}

/// A page margin (`margin-*` in `@page`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PageMargin {
    /// `auto`: the host's margin.
    Auto,
    /// CSS px.
    Px(f32),
    /// A percentage (of the page width for left / right, its height for top / bottom).
    Percent(f32),
}

/// A page-margin box (CSS Paged Media 3 §5): one of the sixteen boxes around the page area.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum MarginBoxKind {
    /// `@top-left-corner`.
    TopLeftCorner,
    /// `@top-left`.
    TopLeft,
    /// `@top-center`.
    TopCenter,
    /// `@top-right`.
    TopRight,
    /// `@top-right-corner`.
    TopRightCorner,
    /// `@right-top`.
    RightTop,
    /// `@right-middle`.
    RightMiddle,
    /// `@right-bottom`.
    RightBottom,
    /// `@bottom-right-corner`.
    BottomRightCorner,
    /// `@bottom-right`.
    BottomRight,
    /// `@bottom-center`.
    BottomCenter,
    /// `@bottom-left`.
    BottomLeft,
    /// `@bottom-left-corner`.
    BottomLeftCorner,
    /// `@left-bottom`.
    LeftBottom,
    /// `@left-middle`.
    LeftMiddle,
    /// `@left-top`.
    LeftTop,
}

impl MarginBoxKind {
    /// Every kind with its at-rule name.
    pub const ALL: [(Self, &'static str); 16] = [
        (Self::TopLeftCorner, "top-left-corner"),
        (Self::TopLeft, "top-left"),
        (Self::TopCenter, "top-center"),
        (Self::TopRight, "top-right"),
        (Self::TopRightCorner, "top-right-corner"),
        (Self::RightTop, "right-top"),
        (Self::RightMiddle, "right-middle"),
        (Self::RightBottom, "right-bottom"),
        (Self::BottomRightCorner, "bottom-right-corner"),
        (Self::BottomRight, "bottom-right"),
        (Self::BottomCenter, "bottom-center"),
        (Self::BottomLeft, "bottom-left"),
        (Self::BottomLeftCorner, "bottom-left-corner"),
        (Self::LeftBottom, "left-bottom"),
        (Self::LeftMiddle, "left-middle"),
        (Self::LeftTop, "left-top"),
    ];

    /// The kind an at-rule name gives.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL
            .iter()
            .find(|(_, n)| n.eq_ignore_ascii_case(name))
            .map(|(kind, _)| *kind)
    }

    /// The box's rectangle on a page of `size` with `margins` (CSS px: top, right, bottom,
    /// left), as `(x, y, width, height)`: corners take the margins' corner squares; the
    /// three boxes of a side share the side's length beside the corners in thirds.
    #[must_use]
    pub fn rect(self, size: (f32, f32), margins: [f32; 4]) -> (f32, f32, f32, f32) {
        let (w, h) = size;
        let [top, right, bottom, left] = margins;
        let inner_w = (w - left - right).max(0.0);
        let inner_h = (h - top - bottom).max(0.0);
        let third_w = inner_w / 3.0;
        let third_h = inner_h / 3.0;
        let (two_w, two_h) = (left + third_w + third_w, top + third_h + third_h);
        let (bottom_y, right_x) = (h - bottom, w - right);
        match self {
            Self::TopLeftCorner => (0.0, 0.0, left, top),
            Self::TopLeft => (left, 0.0, third_w, top),
            Self::TopCenter => (left + third_w, 0.0, third_w, top),
            Self::TopRight => (two_w, 0.0, third_w, top),
            Self::TopRightCorner => (right_x, 0.0, right, top),
            Self::RightTop => (right_x, top, right, third_h),
            Self::RightMiddle => (right_x, top + third_h, right, third_h),
            Self::RightBottom => (right_x, two_h, right, third_h),
            Self::BottomRightCorner => (right_x, bottom_y, right, bottom),
            Self::BottomRight => (two_w, bottom_y, third_w, bottom),
            Self::BottomCenter => (left + third_w, bottom_y, third_w, bottom),
            Self::BottomLeft => (left, bottom_y, third_w, bottom),
            Self::BottomLeftCorner => (0.0, bottom_y, left, bottom),
            Self::LeftBottom => (0.0, two_h, left, third_h),
            Self::LeftMiddle => (0.0, top + third_h, left, third_h),
            Self::LeftTop => (0.0, top, left, third_h),
        }
    }

    /// How text aligns in the box horizontally: -1 start, 0 center, 1 end (§5.3: left boxes
    /// and corners start, centers center, right boxes end).
    #[must_use]
    pub const fn align(self) -> i8 {
        match self {
            // Boxes of the left side and the left corners hug the page area.
            Self::TopRight
            | Self::BottomRight
            | Self::TopLeftCorner
            | Self::LeftTop
            | Self::LeftMiddle
            | Self::LeftBottom
            | Self::BottomLeftCorner => 1,
            Self::TopLeft
            | Self::BottomLeft
            | Self::TopRightCorner
            | Self::RightTop
            | Self::RightMiddle
            | Self::RightBottom
            | Self::BottomRightCorner => -1,
            Self::TopCenter | Self::BottomCenter => 0,
        }
    }
}

/// A rectangle in CSS px: `(x, y, width, height)`.
pub type PxRect = (f32, f32, f32, f32);

/// Two flexible sizes sharing `length` (CSS Paged Media 3 §5.3.2.1): each from its
/// `(min-content, max-content)`. Room to spare grows them in proportion to their
/// max-content sizes; too little shrinks them from max-content in proportion to what they
/// may lose; less than both min-content sizes leaves them there.
fn flex_pair(a: (f32, f32), b: (f32, f32), length: f32) -> (f32, f32) {
    let (min_sum, max_sum) = (a.0 + b.0, a.1 + b.1);
    if max_sum <= length {
        if max_sum <= 0.0 {
            return (length / 2.0, length / 2.0);
        }
        let spare = length - max_sum;
        (a.1 + spare * a.1 / max_sum, b.1 + spare * b.1 / max_sum)
    } else if min_sum <= length {
        let deficit = max_sum - length;
        let room = max_sum - min_sum;
        let shrink = |x: (f32, f32)| x.1 - deficit * (x.1 - x.0) / room.max(f32::EPSILON);
        (shrink(a), shrink(b))
    } else {
        (a.0, b.0)
    }
}

/// Where the boxes of one side go along it (§5.3.2): `start`, `center` and `end`'s
/// `(min-content, max-content)` sizes (`None` for a box without content) on a side of
/// `length`. With a center box, it takes its share against twice the larger outer box (so
/// it stays centred) and the outer boxes get half of the rest each; without one, the outer
/// boxes share the side. Returns each present box's `(offset, size)` along the side.
fn side_layout(
    start: Option<(f32, f32)>,
    center: Option<(f32, f32)>,
    end: Option<(f32, f32)>,
    length: f32,
) -> [Option<(f32, f32)>; 3] {
    center.map_or_else(
        || outer_layout(start, end, length),
        |center| centered_layout(start, center, end, length),
    )
}

/// [`side_layout`] with a center box.
fn centered_layout(
    start: Option<(f32, f32)>,
    center: (f32, f32),
    end: Option<(f32, f32)>,
    length: f32,
) -> [Option<(f32, f32)>; 3] {
    let zero = (0.0, 0.0);
    let (s, e) = (start.unwrap_or(zero), end.unwrap_or(zero));
    let outer = (2.0 * s.0.max(e.0), 2.0 * s.1.max(e.1));
    let (middle, sides) = flex_pair(center, outer, length);
    let side = (sides / 2.0).max(0.0);
    [
        start.map(|_| (0.0, side)),
        Some(((length - middle) / 2.0, middle)),
        end.map(|_| (length - side, side)),
    ]
}

/// [`side_layout`] without a center box: the outer boxes share the side.
fn outer_layout(
    start: Option<(f32, f32)>,
    end: Option<(f32, f32)>,
    length: f32,
) -> [Option<(f32, f32)>; 3] {
    let zero = (0.0, 0.0);
    let (a, b) = flex_pair(start.unwrap_or(zero), end.unwrap_or(zero), length);
    let (a, b) = match (start, end) {
        (Some(_), None) => (length, 0.0),
        (None, Some(_)) => (0.0, length),
        _ => (a, b),
    };
    [start.map(|_| (0.0, a)), None, end.map(|_| (length - b, b))]
}

/// The rectangles of `page`'s margin boxes (§5.3), in the order of `page.margin_boxes`.
///
/// `measure` gives a box's `(min-content, max-content)` outer size along its side (its
/// width for top and bottom boxes, its height for left and right ones, padding and borders
/// included). Corners fill the margins' corner squares; the other boxes take the margin's
/// depth across their side.
#[must_use]
pub fn margin_box_rects(page: &PageBox, measure: &dyn Fn(&MarginBox) -> (f32, f32)) -> Vec<PxRect> {
    use MarginBoxKind as K;
    let (w, h) = page.size;
    let [top, right, bottom, left] = page.margins;
    let size_of = |kind: MarginBoxKind| {
        page.margin_boxes
            .iter()
            .find(|b| b.kind == kind)
            .map(measure)
    };
    let mut placed: std::collections::BTreeMap<MarginBoxKind, PxRect> =
        std::collections::BTreeMap::new();
    let sides: [([MarginBoxKind; 3], bool, f32, f32); 4] = [
        ([K::TopLeft, K::TopCenter, K::TopRight], true, 0.0, top),
        (
            [K::BottomLeft, K::BottomCenter, K::BottomRight],
            true,
            h - bottom,
            bottom,
        ),
        ([K::LeftTop, K::LeftMiddle, K::LeftBottom], false, 0.0, left),
        (
            [K::RightTop, K::RightMiddle, K::RightBottom],
            false,
            w - right,
            right,
        ),
    ];
    for (kinds, horizontal, at, depth) in sides {
        let (origin, length) = if horizontal {
            (left, (w - left - right).max(0.0))
        } else {
            (top, (h - top - bottom).max(0.0))
        };
        let laid = side_layout(
            size_of(kinds[0]),
            size_of(kinds[1]),
            size_of(kinds[2]),
            length,
        );
        for (kind, slot) in kinds.into_iter().zip(laid) {
            if let Some((offset, size)) = slot {
                let rect = if horizontal {
                    (origin + offset, at, size, depth)
                } else {
                    (at, origin + offset, depth, size)
                };
                placed.insert(kind, rect);
            }
        }
    }
    page.margin_boxes
        .iter()
        .map(|b| {
            placed
                .get(&b.kind)
                .copied()
                .unwrap_or_else(|| b.kind.rect(page.size, page.margins))
        })
        .collect()
}

/// A piece of a page-margin box's `content`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MarginContent {
    /// A string.
    Text(Arc<str>),
    /// `counter(page)`: the page number (from 1).
    Page,
    /// `counter(pages)`: the page count.
    Pages,
}

/// A page-margin box's `content` (`none` is empty).
pub type MarginBoxContent = Vec<MarginContent>;

/// The styles a page-margin box takes from its rule (CSS Paged Media 3 §5.2); unset
/// values are `None` (the defaults: the host's text color, regular weight, the box's own
/// alignment).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MarginStyle {
    /// `color`, as 8-bit sRGBA.
    pub color: Option<[u8; 4]>,
    /// `background-color`.
    pub background: Option<[u8; 4]>,
    /// Bold (`font-weight` 600 or more).
    pub bold: Option<bool>,
    /// Italic (`font-style: italic` or `oblique`).
    pub italic: Option<bool>,
    /// `text-align`: -1 start, 0 center, 1 end.
    pub text_align: Option<i8>,
    /// `vertical-align`: -1 top, 0 middle, 1 bottom.
    pub vertical_align: Option<i8>,
    /// `padding` in CSS px (top, right, bottom, left).
    pub padding: [Option<f32>; 4],
    /// `border-*-width` in CSS px (top, right, bottom, left).
    pub border: [Option<f32>; 4],
    /// `border-color`.
    pub border_color: Option<[u8; 4]>,
}

impl MarginStyle {
    /// `self` with what `later` sets (the cascade of two rules).
    fn merge(&mut self, later: &Self) {
        const fn take<T: Copy>(slot: &mut Option<T>, value: Option<T>) {
            if value.is_some() {
                *slot = value;
            }
        }
        take(&mut self.color, later.color);
        take(&mut self.background, later.background);
        take(&mut self.bold, later.bold);
        take(&mut self.italic, later.italic);
        take(&mut self.text_align, later.text_align);
        take(&mut self.vertical_align, later.vertical_align);
        take(&mut self.border_color, later.border_color);
        for (slot, value) in self.padding.iter_mut().zip(later.padding) {
            take(slot, value);
        }
        for (slot, value) in self.border.iter_mut().zip(later.border) {
            take(slot, value);
        }
    }

    /// Padding plus border widths per side (top, right, bottom, left), in CSS px.
    #[must_use]
    pub fn insets(&self) -> [f32; 4] {
        let mut out = [0.0; 4];
        for (side, slot) in out.iter_mut().enumerate() {
            *slot = self.padding[side].unwrap_or(0.0) + self.border[side].unwrap_or(0.0);
        }
        out
    }
}

/// A page-margin box of a rule: its `content` (when set) and styles.
#[derive(Debug, Clone, PartialEq)]
pub struct MarginBox {
    /// Which box.
    pub kind: MarginBoxKind,
    /// `content` (`None` when the rule leaves it; empty for `none`).
    pub content: Option<MarginBoxContent>,
    /// Its styles.
    pub style: MarginStyle,
}

fn rgba(cursor: &mut Cursor<'_>) -> Option<[u8; 4]> {
    let color = crate::values::color::Color::parse(cursor).ok()?;
    let context = crate::values::color::ColorContext {
        current_color: crate::values::color::AbsoluteColor::from_rgba8(0, 0, 0, 1.0),
        dark: false,
    };
    Some(color.resolve(&context).to_rgba8())
}

fn px(cursor: &mut Cursor<'_>) -> Option<f32> {
    match length(&LengthPercentage::parse(cursor, LengthOptions { non_negative: true }).ok()?)? {
        PageMargin::Px(px) => Some(px),
        _ => None,
    }
}

/// Up to four lengths for the sides (top, right, bottom, left), as the `padding` /
/// `border-width` shorthands expand them.
fn sides(cursor: &mut Cursor<'_>) -> Option<[f32; 4]> {
    let mut values = Vec::new();
    while let Some(value) = px(cursor) {
        values.push(value);
    }
    (cursor.is_exhausted() && (1..=4).contains(&values.len())).then(|| {
        let top = values[0];
        let right = *values.get(1).unwrap_or(&top);
        let bottom = *values.get(2).unwrap_or(&top);
        let left = *values.get(3).unwrap_or(&right);
        [top, right, bottom, left]
    })
}

/// Applies one declaration of a page-margin box's rule to its style.
fn style_declaration(style: &mut MarginStyle, name: &str, cursor: &mut Cursor<'_>) {
    let side = |name: &str, prefix: &str, suffix: &str| {
        ["top", "right", "bottom", "left"]
            .iter()
            .position(|s| name == format!("{prefix}{s}{suffix}"))
    };
    match name {
        "color" => style.color = rgba(cursor).or(style.color),
        "background-color" | "background" => style.background = rgba(cursor).or(style.background),
        "font-weight" => {
            if let Ok(ident) = cursor.try_parse(|c| c.expect_ident().map(str::to_ascii_lowercase)) {
                style.bold = Some(matches!(ident.as_str(), "bold" | "bolder"));
            } else if let Ok(weight) = crate::values::numeric::parse_number(cursor) {
                style.bold = Some(weight >= 600.0);
            }
        }
        "font-style" => {
            if let Ok(ident) = cursor.expect_ident() {
                style.italic = Some(matches!(
                    ident.to_ascii_lowercase().as_str(),
                    "italic" | "oblique"
                ));
            }
        }
        "text-align" => {
            if let Ok(ident) = cursor.expect_ident() {
                style.text_align = match ident.to_ascii_lowercase().as_str() {
                    "left" | "start" => Some(-1),
                    "center" => Some(0),
                    "right" | "end" => Some(1),
                    _ => style.text_align,
                };
            }
        }
        "vertical-align" => {
            if let Ok(ident) = cursor.expect_ident() {
                style.vertical_align = match ident.to_ascii_lowercase().as_str() {
                    "top" => Some(-1),
                    "middle" => Some(0),
                    "bottom" => Some(1),
                    _ => style.vertical_align,
                };
            }
        }
        "padding" => {
            if let Some(values) = sides(cursor) {
                style.padding = values.map(Some);
            }
        }
        "border-width" => {
            if let Some(values) = sides(cursor) {
                style.border = values.map(Some);
            }
        }
        "border-color" => style.border_color = rgba(cursor).or(style.border_color),
        "border" => {
            // `border: <width> <style>? <color>?` in any order.
            let mut width = None;
            while !cursor.is_exhausted() {
                if let Ok(w) = cursor.try_parse(|c| px(c).ok_or_else(|| c.error("width"))) {
                    width = Some(w);
                } else if let Ok(color) =
                    cursor.try_parse(|c| rgba(c).ok_or_else(|| c.error("color")))
                {
                    style.border_color = Some(color);
                } else if cursor.next().is_none() {
                    break;
                }
            }
            if let Some(width) = width {
                style.border = [Some(width); 4];
            }
        }
        other => {
            if let Some(index) = side(other, "padding-", "") {
                style.padding[index] = px(cursor).or(style.padding[index]);
            } else if let Some(index) = side(other, "border-", "-width") {
                style.border[index] = px(cursor).or(style.border[index]);
            }
        }
    }
}

/// A page-margin box from its at-rule block.
fn margin_box(kind: MarginBoxKind, contents: &[ComponentValue]) -> MarginBox {
    let mut out = MarginBox {
        kind,
        content: None,
        style: MarginStyle::default(),
    };
    for item in parse_block_contents(contents) {
        let BlockItem::Declaration(d) = item else {
            continue;
        };
        let name = d.name.to_ascii_lowercase();
        let value = trim(&d.value);
        let cursor = &mut Cursor::new(value);
        if name == "content" {
            out.content = margin_content(cursor).or_else(|| out.content.take());
        } else {
            style_declaration(&mut out.style, &name, cursor);
        }
    }
    out
}

/// Resolves `content` to text for page `number` (from 1) of `count`.
#[must_use]
pub fn margin_text(content: &[MarginContent], number: usize, count: usize) -> String {
    content
        .iter()
        .map(|part| match part {
            MarginContent::Text(text) => text.to_string(),
            MarginContent::Page => number.to_string(),
            MarginContent::Pages => count.to_string(),
        })
        .collect()
}

fn margin_content(cursor: &mut Cursor<'_>) -> Option<MarginBoxContent> {
    if cursor.expect_ident_matching("none").is_ok()
        || cursor.expect_ident_matching("normal").is_ok()
    {
        return Some(Vec::new());
    }
    let mut parts = Vec::new();
    while !cursor.is_exhausted() {
        match cursor.next()? {
            ComponentValue::Token(Token::QuotedString(text), _) => {
                parts.push(MarginContent::Text(Arc::from(text.as_str())));
            }
            ComponentValue::Function(function) if function.name.eq_ignore_ascii_case("counter") => {
                let mut args = Cursor::new(&function.arguments);
                let name = args.expect_ident().ok()?.to_ascii_lowercase();
                parts.push(match name.as_str() {
                    "page" => MarginContent::Page,
                    "pages" => MarginContent::Pages,
                    _ => return None,
                });
            }
            _ => return None,
        }
    }
    Some(parts)
}

/// An `@page` rule.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PageRule {
    /// The selectors (any of them matching selects the rule; none matches every page).
    pub selectors: Vec<PageSelector>,
    /// `size`.
    pub size: Option<PageSize>,
    /// `margin-top`, `-right`, `-bottom`, `-left`.
    pub margins: [Option<PageMargin>; 4],
    /// Its page-margin boxes.
    pub margin_boxes: Vec<MarginBox>,
}

/// The page a box is resolved for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PageContext<'a> {
    /// Its index (0 is the first page).
    pub index: usize,
    /// The `page` name of its content.
    pub name: Option<&'a str>,
    /// Whether it is a left page.
    pub left: bool,
    /// Whether it is blank (inserted by a forced `left` / `right` break).
    pub blank: bool,
}

/// A page's resolved box in CSS px.
#[derive(Debug, Clone, PartialEq)]
pub struct PageBox {
    /// Width and height.
    pub size: (f32, f32),
    /// Margins: top, right, bottom, left.
    pub margins: [f32; 4],
    /// The page-margin boxes with content, in [`MarginBoxKind`] order (their `content`
    /// is set).
    pub margin_boxes: Vec<MarginBox>,
}

impl PageBox {
    /// The page area (the box less its margins): width and height.
    #[must_use]
    pub fn area(&self) -> (f32, f32) {
        let [top, right, bottom, left] = self.margins;
        (
            (self.size.0 - left - right).max(0.0),
            (self.size.1 - top - bottom).max(0.0),
        )
    }
}

/// A named page size (§7.1.1), in CSS px.
fn named_size(name: &str) -> Option<(f32, f32)> {
    let mm = |w: f32, h: f32| Some((w * PX_PER_MM, h * PX_PER_MM));
    let inch = |w: f32, h: f32| Some((w * PX_PER_IN, h * PX_PER_IN));
    match name.to_ascii_lowercase().as_str() {
        "a5" => mm(148.0, 210.0),
        "a4" => mm(210.0, 297.0),
        "a3" => mm(297.0, 420.0),
        "b5" => mm(176.0, 250.0),
        "b4" => mm(250.0, 353.0),
        "jis-b5" => mm(182.0, 257.0),
        "jis-b4" => mm(257.0, 364.0),
        "letter" => inch(8.5, 11.0),
        "legal" => inch(8.5, 14.0),
        "ledger" => inch(11.0, 17.0),
        _ => None,
    }
}

/// An absolute length or percentage in CSS px (font-relative units at 16px).
fn length(value: &LengthPercentage) -> Option<PageMargin> {
    match value {
        LengthPercentage::Dimension(value, unit) => {
            let value = unit.to_canonical(*value).unwrap_or(*value * 16.0);
            #[allow(clippy::cast_possible_truncation)]
            // CSS px fit in f32.
            Some(PageMargin::Px(value as f32))
        }
        #[allow(clippy::cast_possible_truncation)]
        // Percentages fit in f32.
        LengthPercentage::Percentage(value) => Some(PageMargin::Percent(*value as f32)),
        LengthPercentage::Calc(_) => None,
    }
}

fn margin(cursor: &mut Cursor<'_>) -> Option<PageMargin> {
    if cursor.expect_ident_matching("auto").is_ok() {
        return Some(PageMargin::Auto);
    }
    LengthPercentage::parse(cursor, LengthOptions::default())
        .ok()
        .and_then(|v| length(&v))
}

fn size(cursor: &mut Cursor<'_>) -> Option<PageSize> {
    let px =
        |c: &mut Cursor<'_>| match LengthPercentage::parse(c, LengthOptions { non_negative: true })
        {
            Ok(v @ LengthPercentage::Dimension(..)) => match length(&v) {
                Some(PageMargin::Px(px)) => Some(px),
                _ => None,
            },
            _ => None,
        };
    if let Some(width) = px(cursor) {
        let height = px(cursor).unwrap_or(width);
        return cursor
            .is_exhausted()
            .then_some(PageSize::Size(width, height));
    }
    let mut named = None;
    let mut orientation = None;
    while let Ok(ident) = cursor.expect_ident() {
        let ident = ident.to_ascii_lowercase();
        match ident.as_str() {
            "auto" if named.is_none() && orientation.is_none() => return Some(PageSize::Auto),
            "portrait" | "landscape" if orientation.is_none() => orientation = Some(ident),
            other if named.is_none() => named = Some(named_size(other)?),
            _ => return None,
        }
    }
    if !cursor.is_exhausted() {
        return None;
    }
    match (named, orientation.as_deref()) {
        (Some((w, h)), Some("landscape")) => Some(PageSize::Size(w.max(h), w.min(h))),
        (Some((w, h)), _) => Some(PageSize::Size(w, h)),
        (None, Some("landscape")) => Some(PageSize::Landscape),
        (None, Some(_)) => Some(PageSize::Portrait),
        (None, None) => None,
    }
}

/// Parses an `@page` prelude (comma-separated selectors); `None` when invalid.
#[must_use]
pub fn parse_selectors(prelude: &[ComponentValue]) -> Option<Vec<PageSelector>> {
    let mut selectors = Vec::new();
    for part in prelude.split(|v| matches!(v.token(), Some(Token::Comma))) {
        let part = trim(part);
        if part.is_empty() {
            if prelude.is_empty() {
                break;
            }
            return None;
        }
        let mut selector = PageSelector::default();
        let mut i = usize::from(matches!(part[0].token(), Some(Token::Ident(_))));
        if let Some(Token::Ident(name)) = part[0].token() {
            selector.name = Some(Arc::from(name.as_str()));
        }
        while i < part.len() {
            let (Some(Token::Colon), Some(Token::Ident(pseudo))) = (
                part[i].token(),
                part.get(i + 1).and_then(ComponentValue::token),
            ) else {
                return None;
            };
            match pseudo.to_ascii_lowercase().as_str() {
                "first" => selector.pseudos.push(PagePseudo::First),
                "blank" => selector.pseudos.push(PagePseudo::Blank),
                "left" => selector.pseudos.push(PagePseudo::Left),
                "right" => selector.pseudos.push(PagePseudo::Right),
                _ => return None,
            }
            i += 2;
        }
        selectors.push(selector);
    }
    Some(selectors)
}

/// Parses an `@page` rule's prelude and block contents.
#[must_use]
pub fn parse_page_rule(
    prelude: &[ComponentValue],
    contents: &[ComponentValue],
) -> Option<PageRule> {
    let mut rule = PageRule {
        selectors: parse_selectors(trim(prelude))?,
        ..PageRule::default()
    };
    for item in parse_block_contents(contents) {
        let declaration = match item {
            BlockItem::Declaration(declaration) => declaration,
            BlockItem::Rule(crate::syntax::Rule::At(at)) => {
                // A page-margin box: its `content` and styles.
                if let (Some(kind), Some(block)) = (MarginBoxKind::from_name(&at.name), &at.block) {
                    let parsed = margin_box(kind, &block.contents);
                    match rule.margin_boxes.iter_mut().find(|b| b.kind == kind) {
                        Some(existing) => {
                            if parsed.content.is_some() {
                                existing.content = parsed.content;
                            }
                            existing.style.merge(&parsed.style);
                        }
                        None => rule.margin_boxes.push(parsed),
                    }
                }
                continue;
            }
            _ => continue,
        };
        let mut cursor = Cursor::new(trim(&declaration.value));
        let name = declaration.name.to_ascii_lowercase();
        let side = |n: &str| match n {
            "margin-top" => Some(0),
            "margin-right" => Some(1),
            "margin-bottom" => Some(2),
            "margin-left" => Some(3),
            _ => None,
        };
        if name == "size" {
            if let Some(value) = size(&mut cursor) {
                rule.size = Some(value);
            }
        } else if name == "margin" {
            let mut values = Vec::new();
            while let Some(value) = margin(&mut cursor) {
                values.push(value);
            }
            if cursor.is_exhausted() && (1..=4).contains(&values.len()) {
                let at = |i: usize| values[i.min(values.len() - 1)];
                let [top, right] = [at(0), at(1)];
                let bottom = if values.len() > 2 { values[2] } else { top };
                let left = if values.len() > 3 { values[3] } else { right };
                rule.margins = [Some(top), Some(right), Some(bottom), Some(left)];
            }
        } else if let Some(side) = side(&name)
            && let Some(value) = margin(&mut cursor)
            && cursor.is_exhausted()
        {
            rule.margins[side] = Some(value);
        }
    }
    Some(rule)
}

/// The box of `page` from `rules`.
///
/// The matching rules cascade by specificity, then order (later wins); `default_size` and
/// `default_margins` (CSS px: top, right, bottom, left) stand in for `auto` and for what no
/// rule sets.
#[must_use]
pub fn resolve_page<'r>(
    rules: impl IntoIterator<Item = &'r PageRule>,
    page: &PageContext<'_>,
    default_size: (f32, f32),
    default_margins: [f32; 4],
) -> PageBox {
    let mut matching: Vec<((u8, u8, u8), usize, &PageRule)> = rules
        .into_iter()
        .enumerate()
        .filter_map(|(order, rule)| {
            if rule.selectors.is_empty() {
                return Some(((0, 0, 0), order, rule));
            }
            rule.selectors
                .iter()
                .filter(|s| s.matches(page))
                .map(PageSelector::specificity)
                .max()
                .map(|specificity| (specificity, order, rule))
        })
        .collect();
    matching.sort_by_key(|&(specificity, order, _)| (specificity, order));
    let mut size = PageSize::Auto;
    let mut margins = [PageMargin::Auto; 4];
    let mut boxes: std::collections::BTreeMap<MarginBoxKind, MarginBox> =
        std::collections::BTreeMap::new();
    for (_, _, rule) in matching {
        if let Some(value) = rule.size {
            size = value;
        }
        for later in &rule.margin_boxes {
            match boxes.get_mut(&later.kind) {
                Some(existing) => {
                    if later.content.is_some() {
                        existing.content.clone_from(&later.content);
                    }
                    existing.style.merge(&later.style);
                }
                None => {
                    boxes.insert(later.kind, later.clone());
                }
            }
        }
        for (slot, value) in margins.iter_mut().zip(rule.margins) {
            if let Some(value) = value {
                *slot = value;
            }
        }
    }
    let (w, h) = default_size;
    let size = match size {
        PageSize::Auto => (w, h),
        PageSize::Portrait => (w.min(h), w.max(h)),
        PageSize::Landscape => (w.max(h), w.min(h)),
        PageSize::Size(w, h) => (w, h),
    };
    let mut out = [0.0; 4];
    for (side, (value, default)) in margins.iter().zip(default_margins).enumerate() {
        let basis = if side % 2 == 0 { size.1 } else { size.0 };
        out[side] = match value {
            PageMargin::Auto => default,
            PageMargin::Px(px) => *px,
            PageMargin::Percent(p) => basis * p / 100.0,
        };
    }
    PageBox {
        size,
        margins: out,
        margin_boxes: boxes
            .into_values()
            .filter(|b| b.content.as_ref().is_some_and(|c| !c.is_empty()))
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::syntax::parse_component_values;

    fn rule(prelude: &str, block: &str) -> PageRule {
        parse_page_rule(
            &parse_component_values(prelude),
            &parse_component_values(block),
        )
        .expect("valid @page")
    }

    #[test]
    fn sizes_margins_and_selectors_parse() {
        let r = rule(
            ":first, chapter:left",
            "size: A4 landscape; margin: 1in 10% 2cm",
        );
        assert_eq!(r.selectors.len(), 2);
        assert_eq!(r.selectors[0].pseudos, vec![PagePseudo::First]);
        assert_eq!(r.selectors[1].name.as_deref(), Some("chapter"));
        assert_eq!(r.selectors[1].pseudos, vec![PagePseudo::Left]);
        let Some(PageSize::Size(w, h)) = r.size else {
            panic!("{:?}", r.size)
        };
        let (long, short) = (297.0 * PX_PER_MM, 210.0 * PX_PER_MM);
        assert!((w - long).abs() < 0.01 && (h - short).abs() < 0.01);
        assert_eq!(r.margins[0], Some(PageMargin::Px(96.0)));
        assert_eq!(r.margins[1], Some(PageMargin::Percent(10.0)));
        assert_eq!(r.margins[3], Some(PageMargin::Percent(10.0)));
        assert!(
            matches!(r.margins[2], Some(PageMargin::Px(px)) if (px - long / 14.85).abs() < 0.01)
        );
        assert!(parse_page_rule(&parse_component_values(":nope"), &[]).is_none());
    }

    #[test]
    fn margin_boxes_parse_cascade_and_resolve_counters() {
        let rules = [
            rule(
                "",
                r#"margin: 20px; @top-center { content: "Report" } @bottom-right { content: "Page " counter(page) " of " counter(pages) }"#,
            ),
            rule(":first", "@top-center { content: none }"),
        ];
        let page = |index| PageContext {
            index,
            name: None,
            left: index % 2 == 1,
            blank: false,
        };
        let first = resolve_page(&rules, &page(0), (200.0, 300.0), [0.0; 4]);
        assert_eq!(first.margin_boxes.len(), 1, "{:?}", first.margin_boxes);
        let second = resolve_page(&rules, &page(1), (200.0, 300.0), [0.0; 4]);
        assert_eq!(second.margin_boxes.len(), 2);
        let bottom = &second.margin_boxes[1];
        assert_eq!(bottom.kind, MarginBoxKind::BottomRight);
        assert_eq!(
            margin_text(bottom.content.as_deref().unwrap_or_default(), 2, 5),
            "Page 2 of 5"
        );
        assert_eq!(
            MarginBoxKind::TopCenter.rect((200.0, 300.0), [20.0; 4]),
            (20.0 + 160.0 / 3.0, 0.0, 160.0 / 3.0, 20.0)
        );
    }

    #[test]
    fn margin_boxes_take_their_styles_and_size_by_content() {
        let rules = [rule(
            "",
            r#"margin: 20px;
              @top-left { content: "Left side title"; color: rgb(200, 0, 0); font-weight: bold; padding: 2px }
              @top-center { content: "C" }
              @top-right { content: "R"; text-align: left; vertical-align: top; border: 1px solid blue }"#,
        )];
        let page = PageContext {
            index: 0,
            name: None,
            left: false,
            blank: false,
        };
        let resolved = resolve_page(&rules, &page, (300.0, 200.0), [0.0; 4]);
        let left = &resolved.margin_boxes[0];
        assert_eq!(left.style.color, Some([200, 0, 0, 255]));
        assert_eq!(left.style.bold, Some(true));
        assert_eq!(left.style.insets(), [2.0; 4]);
        let right = &resolved.margin_boxes[2];
        assert_eq!(right.style.text_align, Some(-1));
        assert_eq!(right.style.vertical_align, Some(-1));
        assert_eq!(right.style.border, [Some(1.0); 4]);
        assert_eq!(right.style.border_color, Some([0, 0, 255, 255]));
        // 10px per character: max-content is the text plus insets; min-content the longest
        // word plus insets.
        let measure = |b: &MarginBox| {
            let text = margin_text(b.content.as_deref().unwrap_or_default(), 1, 1);
            let insets = b.style.insets();
            let pad = insets[1] + insets[3];
            let longest = text.split(' ').map(str::len).max().unwrap_or(0);
            #[allow(clippy::cast_precision_loss)]
            (
                (longest as f32).mul_add(10.0, pad),
                (text.len() as f32).mul_add(10.0, pad),
            )
        };
        let rects = margin_box_rects(&resolved, &measure);
        // 260px between the margins: the center box (10px) against twice the larger outer
        // box (max-content 2 x 154px, min-content 2 x 54px) is 58px too much, which the
        // outer boxes give up (the center box cannot shrink): 125px each, centred.
        assert_eq!(
            rects,
            vec![
                (20.0, 0.0, 125.0, 20.0),
                (145.0, 0.0, 10.0, 20.0),
                (155.0, 0.0, 125.0, 20.0)
            ]
        );
        // Room to spare grows them in proportion to max-content.
        let wide = PageBox {
            size: (400.0, 200.0),
            ..resolved.clone()
        };
        let rects = margin_box_rects(&wide, &measure);
        let grown = (360.0 - 318.0) * 10.0 / 318.0 + 10.0;
        assert!((rects[1].2 - grown).abs() < 0.01, "{rects:?}");
        // Less than both min-content sizes leaves them there (overflowing).
        let narrow = PageBox {
            size: (120.0, 200.0),
            ..resolved
        };
        let rects = margin_box_rects(&narrow, &measure);
        assert_eq!((rects[0].2, rects[1].2), (54.0, 10.0), "{rects:?}");
    }

    #[test]
    fn the_page_cascade_follows_specificity_then_order() {
        let rules = [
            rule("", "size: 400px 600px; margin: 10px"),
            rule(":first", "margin-top: 50px"),
            rule("", "margin-left: 20px"),
            rule("wide", "size: landscape"),
            rule(":left", "margin-left: 5%"),
        ];
        let page = |index, name, left| PageContext {
            index,
            name,
            left,
            blank: false,
        };
        let first = resolve_page(&rules, &page(0, None, false), (800.0, 1000.0), [0.0; 4]);
        assert_eq!(first.size, (400.0, 600.0));
        assert_eq!(first.margins, [50.0, 10.0, 10.0, 20.0]);
        assert_eq!(first.area(), (370.0, 540.0));
        let left = resolve_page(&rules, &page(1, None, true), (800.0, 1000.0), [0.0; 4]);
        assert_eq!(left.margins, [10.0, 10.0, 10.0, 20.0]);
        let wide = resolve_page(
            &rules,
            &page(2, Some("wide"), false),
            (800.0, 1000.0),
            [0.0; 4],
        );
        assert_eq!(wide.size, (1000.0, 800.0));
    }
}
