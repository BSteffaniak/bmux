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
    /// Its page-margin boxes with their `content`.
    pub margin_boxes: Vec<(MarginBoxKind, MarginBoxContent)>,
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
    /// The page-margin boxes with content, in [`MarginBoxKind`] order.
    pub margin_boxes: Vec<(MarginBoxKind, MarginBoxContent)>,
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
                // A page-margin box: its `content` (other properties are not used).
                if let (Some(kind), Some(block)) = (MarginBoxKind::from_name(&at.name), &at.block) {
                    let content = parse_block_contents(&block.contents)
                        .into_iter()
                        .filter_map(|item| match item {
                            BlockItem::Declaration(d) if d.name.eq_ignore_ascii_case("content") => {
                                margin_content(&mut Cursor::new(trim(&d.value)))
                            }
                            _ => None,
                        })
                        .next_back();
                    if let Some(content) = content {
                        rule.margin_boxes.retain(|(k, _)| *k != kind);
                        rule.margin_boxes.push((kind, content));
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
    let mut boxes: std::collections::BTreeMap<MarginBoxKind, MarginBoxContent> =
        std::collections::BTreeMap::new();
    for (_, _, rule) in matching {
        if let Some(value) = rule.size {
            size = value;
        }
        for (kind, content) in &rule.margin_boxes {
            boxes.insert(*kind, content.clone());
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
        margin_boxes: boxes.into_iter().filter(|(_, c)| !c.is_empty()).collect(),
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
        let (kind, content) = &second.margin_boxes[1];
        assert_eq!(*kind, MarginBoxKind::BottomRight);
        assert_eq!(margin_text(content, 2, 5), "Page 2 of 5");
        assert_eq!(
            MarginBoxKind::TopCenter.rect((200.0, 300.0), [20.0; 4]),
            (20.0 + 160.0 / 3.0, 0.0, 160.0 / 3.0, 20.0)
        );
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
