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

/// An `@page` rule.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PageRule {
    /// The selectors (any of them matching selects the rule; none matches every page).
    pub selectors: Vec<PageSelector>,
    /// `size`.
    pub size: Option<PageSize>,
    /// `margin-top`, `-right`, `-bottom`, `-left`.
    pub margins: [Option<PageMargin>; 4],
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
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PageBox {
    /// Width and height.
    pub size: (f32, f32),
    /// Margins: top, right, bottom, left.
    pub margins: [f32; 4],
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
        let BlockItem::Declaration(declaration) = item else {
            continue;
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
    for (_, _, rule) in matching {
        if let Some(value) = rule.size {
            size = value;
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
    PageBox { size, margins: out }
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
