//! Computed values serialized as CSS (CSSOM, "serialize a CSS value"), for
//! `getComputedStyle`: every longhand the cascade computes has a serialization.
//!
//! Lengths serialize in px, numbers in their shortest form, colours as `rgb()` / `rgba()`
//! (`currentcolor` resolved against the element's `color`), keywords as written.
//! Resolved values that need layout (used sizes, margins, insets) are the host's to
//! substitute.

use std::fmt::Write as _;
use std::sync::Arc;

use super::ComputedValues;
use super::context::ComputedColor;
use super::longhands::LonghandId;
use super::values::{
    AlignKeyword, Alignment, AspectRatio, BackgroundSize, ColorOrAuto, ColorSchemeValue,
    ComputedLengthPercentageOrAuto, ComputedLineHeight, Contain, ContainerName, Content,
    ContentItem, Counters, CursorValue, DecorationLength, Display, DisplayInside, DisplayInternal,
    DisplayOutside, FlexBasis, FontFamily, FontFamilyList, FontStyle, Gap, GenericFamily, Gradient,
    GradientItem, GradientKind, GridAutoFlow, GridLine, GridTemplate, GridTemplateAreas, Image,
    ListStyleType, Quotes, RepeatCount, Shadow, Size, TabSize, TextDecorationLine, TextOverflow,
    TrackBreadth, TrackListItem, TrackSize, TransformFunction, VerticalAlign, ZIndex,
};
use crate::values::color::AbsoluteColor;
use crate::values::length::ComputedLengthPercentage;

/// What serialization needs beyond the value: the element's `color` for `currentcolor`.
#[derive(Debug, Clone, Copy)]
pub struct SerializeContext<'a> {
    /// The element's computed `color`.
    pub color: &'a AbsoluteColor,
}

/// A computed value that serializes as CSS.
pub trait ToComputedCss {
    /// The serialization.
    fn to_computed_css(&self, cx: &SerializeContext<'_>) -> String;
}

/// A number in its shortest form with at most six significant digits, as browsers
/// serialize them (`1`, `0.5`, `19.2`, `0.333333`).
#[must_use]
pub fn number(value: f32) -> String {
    if !value.is_finite() || value == 0.0 {
        return "0".into();
    }
    // (Most are whole.)
    if value.abs() < 1_000_000.0 && value.fract() == 0.0 {
        #[allow(clippy::cast_possible_truncation)]
        // It is whole, and in range.
        return (value as i32).to_string();
    }
    let value = f64::from(value);
    // Digits before the decimal point (at least one), so six significant digits leave
    // `6 - digits` decimals.
    let mut digits = 1usize;
    let mut magnitude = value.abs();
    while magnitude >= 10.0 && digits < 6 {
        magnitude /= 10.0;
        digits += 1;
    }
    let decimals = if magnitude < 1.0 {
        // Below one: six significant digits after the leading zeros.
        let mut zeros = 0usize;
        while magnitude < 0.1 && zeros < 12 {
            magnitude *= 10.0;
            zeros += 1;
        }
        6 + zeros
    } else {
        6usize.saturating_sub(digits)
    };
    let mut text = format!("{value:.decimals$}");
    if text.contains('.') {
        while text.ends_with('0') {
            text.pop();
        }
        if text.ends_with('.') {
            text.pop();
        }
    }
    if text == "-0" {
        text = "0".into();
    }
    text
}

/// A length in px.
#[must_use]
pub fn px(value: f32) -> String {
    format!("{}px", number(value))
}

fn join<T: ToComputedCss>(items: &[T], separator: &str, cx: SerializeContext<'_>) -> String {
    items
        .iter()
        .map(|item| item.to_computed_css(&cx))
        .collect::<Vec<_>>()
        .join(separator)
}

fn quoted(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if c.is_control() => {
                let _ = write!(out, "\\{:x} ", u32::from(c));
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

impl ToComputedCss for f32 {
    fn to_computed_css(&self, _: &SerializeContext<'_>) -> String {
        number(*self)
    }
}

impl ToComputedCss for i32 {
    fn to_computed_css(&self, _: &SerializeContext<'_>) -> String {
        self.to_string()
    }
}

impl ToComputedCss for u32 {
    fn to_computed_css(&self, _: &SerializeContext<'_>) -> String {
        self.to_string()
    }
}

impl ToComputedCss for Option<u32> {
    fn to_computed_css(&self, _: &SerializeContext<'_>) -> String {
        self.map_or_else(|| "auto".into(), |value| value.to_string())
    }
}

impl ToComputedCss for Option<f32> {
    fn to_computed_css(&self, _: &SerializeContext<'_>) -> String {
        self.map_or_else(|| "auto".into(), px)
    }
}

impl ToComputedCss for (f32, f32) {
    fn to_computed_css(&self, _: &SerializeContext<'_>) -> String {
        format!("{} {}", px(self.0), px(self.1))
    }
}

impl ToComputedCss for AbsoluteColor {
    fn to_computed_css(&self, _: &SerializeContext<'_>) -> String {
        self.to_css()
    }
}

impl ToComputedCss for ComputedColor {
    fn to_computed_css(&self, cx: &SerializeContext<'_>) -> String {
        self.resolve(cx.color).to_css()
    }
}

impl<C: ToComputedCss> ToComputedCss for ColorOrAuto<C> {
    fn to_computed_css(&self, cx: &SerializeContext<'_>) -> String {
        match self {
            Self::Auto => "auto".into(),
            Self::Color(color) => color.to_computed_css(cx),
        }
    }
}

impl ToComputedCss for ComputedLengthPercentage {
    fn to_computed_css(&self, _: &SerializeContext<'_>) -> String {
        match self {
            Self::Length(value) => px(*value),
            Self::Percentage(value) => format!("{}%", number(value * 100.0)),
            Self::Calc(calc) => {
                if calc.expression.is_some() || calc.percentage == 0.0 {
                    if calc.percentage == 0.0 && calc.expression.is_none() {
                        return px(calc.length);
                    }
                    return format!("calc({})", px(self.resolve(0.0)));
                }
                if calc.length == 0.0 {
                    return format!("{}%", number(calc.percentage * 100.0));
                }
                format!(
                    "calc({}% + {})",
                    number(calc.percentage * 100.0),
                    px(calc.length)
                )
            }
        }
    }
}

impl ToComputedCss for ComputedLengthPercentageOrAuto {
    fn to_computed_css(&self, cx: &SerializeContext<'_>) -> String {
        match self {
            Self::Auto => "auto".into(),
            Self::LengthPercentage(value) => value.to_computed_css(cx),
        }
    }
}

impl<L: ToComputedCss> ToComputedCss for Size<L> {
    fn to_computed_css(&self, cx: &SerializeContext<'_>) -> String {
        match self {
            Self::Auto => "auto".into(),
            Self::LengthPercentage(value) => value.to_computed_css(cx),
            Self::MinContent => "min-content".into(),
            Self::MaxContent => "max-content".into(),
            Self::FitContent(None) => "fit-content".into(),
            Self::FitContent(Some(value)) => format!("fit-content({})", value.to_computed_css(cx)),
            Self::Stretch => "stretch".into(),
        }
    }
}

impl<L: ToComputedCss> ToComputedCss for FlexBasis<L> {
    fn to_computed_css(&self, cx: &SerializeContext<'_>) -> String {
        match self {
            Self::Content => "content".into(),
            Self::Size(size) => size.to_computed_css(cx),
        }
    }
}

impl<L: ToComputedCss> ToComputedCss for Gap<L> {
    fn to_computed_css(&self, cx: &SerializeContext<'_>) -> String {
        match self {
            Self::Normal => "normal".into(),
            Self::LengthPercentage(value) => value.to_computed_css(cx),
        }
    }
}

impl<L: ToComputedCss> ToComputedCss for super::values::CornerRadius<L> {
    fn to_computed_css(&self, cx: &SerializeContext<'_>) -> String {
        let (h, v) = (
            self.horizontal.to_computed_css(cx),
            self.vertical.to_computed_css(cx),
        );
        if h == v { h } else { format!("{h} {v}") }
    }
}

impl ToComputedCss for DecorationLength<f32> {
    fn to_computed_css(&self, _: &SerializeContext<'_>) -> String {
        match self {
            Self::Auto => "auto".into(),
            Self::FromFont => "from-font".into(),
            Self::LengthPercentage(value) => px(*value),
        }
    }
}

impl ToComputedCss for VerticalAlign<f32> {
    fn to_computed_css(&self, _: &SerializeContext<'_>) -> String {
        match self {
            Self::Baseline => "baseline",
            Self::Sub => "sub",
            Self::Super => "super",
            Self::TextTop => "text-top",
            Self::TextBottom => "text-bottom",
            Self::Middle => "middle",
            Self::Top => "top",
            Self::Bottom => "bottom",
            Self::LengthPercentage(value) => return px(*value),
        }
        .into()
    }
}

impl ToComputedCss for ComputedLineHeight {
    fn to_computed_css(&self, _: &SerializeContext<'_>) -> String {
        match self {
            Self::Normal => "normal".into(),
            Self::Number(value) => number(*value),
            Self::Length(value) => px(*value),
        }
    }
}

impl ToComputedCss for TabSize {
    fn to_computed_css(&self, _: &SerializeContext<'_>) -> String {
        match self {
            Self::Number(value) => number(*value),
            Self::Length(value) => px(*value),
        }
    }
}

impl ToComputedCss for ZIndex {
    fn to_computed_css(&self, _: &SerializeContext<'_>) -> String {
        match self {
            Self::Auto => "auto".into(),
            Self::Integer(value) => value.to_string(),
        }
    }
}

impl ToComputedCss for Display {
    fn to_computed_css(&self, _: &SerializeContext<'_>) -> String {
        match *self {
            Self::None => "none".into(),
            Self::Contents => "contents".into(),
            Self::Normal {
                outside,
                inside,
                list_item,
            } => {
                let base = match (outside, inside) {
                    (DisplayOutside::Inline, DisplayInside::Flow) => "inline",
                    (DisplayOutside::Block, DisplayInside::FlowRoot) => "flow-root",
                    (DisplayOutside::Inline, DisplayInside::FlowRoot) => "inline-block",
                    (DisplayOutside::Block, DisplayInside::Flex) => "flex",
                    (DisplayOutside::Inline, DisplayInside::Flex) => "inline-flex",
                    (DisplayOutside::Block, DisplayInside::Grid) => "grid",
                    (DisplayOutside::Inline, DisplayInside::Grid) => "inline-grid",
                    (DisplayOutside::Block, DisplayInside::Table) => "table",
                    (DisplayOutside::Inline, DisplayInside::Table) => "inline-table",
                    _ => "block",
                };
                match (list_item, base) {
                    (false, base) => base.into(),
                    (true, "block") => "list-item".into(),
                    (true, base) => format!("{base} list-item"),
                }
            }
            Self::Internal(internal) => match internal {
                DisplayInternal::TableRowGroup => "table-row-group",
                DisplayInternal::TableHeaderGroup => "table-header-group",
                DisplayInternal::TableFooterGroup => "table-footer-group",
                DisplayInternal::TableRow => "table-row",
                DisplayInternal::TableCell => "table-cell",
                DisplayInternal::TableColumnGroup => "table-column-group",
                DisplayInternal::TableColumn => "table-column",
                DisplayInternal::TableCaption => "table-caption",
                _ => "inline",
            }
            .into(),
        }
    }
}

impl ToComputedCss for FontStyle {
    fn to_computed_css(&self, _: &SerializeContext<'_>) -> String {
        match self {
            Self::Normal => "normal".into(),
            Self::Italic => "italic".into(),
            Self::Oblique(angle) if (*angle - 14.0).abs() < f32::EPSILON => "oblique".into(),
            Self::Oblique(angle) => format!("oblique {}deg", number(*angle)),
        }
    }
}

const fn generic_name(generic: GenericFamily) -> &'static str {
    match generic {
        GenericFamily::Serif => "serif",
        GenericFamily::SansSerif => "sans-serif",
        GenericFamily::Monospace => "monospace",
        GenericFamily::Cursive => "cursive",
        GenericFamily::Fantasy => "fantasy",
        GenericFamily::SystemUi => "system-ui",
        GenericFamily::UiSerif => "ui-serif",
        GenericFamily::UiSansSerif => "ui-sans-serif",
        GenericFamily::UiMonospace => "ui-monospace",
        GenericFamily::UiRounded => "ui-rounded",
        GenericFamily::Math => "math",
        GenericFamily::Emoji => "emoji",
        GenericFamily::Fangsong => "fangsong",
    }
}

impl ToComputedCss for FontFamilyList {
    fn to_computed_css(&self, _: &SerializeContext<'_>) -> String {
        self.0
            .iter()
            .map(|family| match family {
                FontFamily::Generic(generic) => generic_name(*generic).to_string(),
                FontFamily::Named(name) => {
                    let plain = !name.is_empty()
                        && name.split(' ').all(|word| {
                            !word.is_empty()
                                && word
                                    .chars()
                                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
                                && !word.starts_with(|c: char| c.is_ascii_digit())
                        });
                    if plain {
                        name.to_string()
                    } else {
                        quoted(name)
                    }
                }
            })
            .collect::<Vec<_>>()
            .join(", ")
    }
}

impl ToComputedCss for Alignment {
    fn to_computed_css(&self, _: &SerializeContext<'_>) -> String {
        let keyword = match self.keyword {
            AlignKeyword::Auto => "auto",
            AlignKeyword::Normal => "normal",
            AlignKeyword::Stretch => "stretch",
            AlignKeyword::Baseline => "baseline",
            AlignKeyword::LastBaseline => "last baseline",
            AlignKeyword::Center => "center",
            AlignKeyword::Start => "start",
            AlignKeyword::End => "end",
            AlignKeyword::SelfStart => "self-start",
            AlignKeyword::SelfEnd => "self-end",
            AlignKeyword::FlexStart => "flex-start",
            AlignKeyword::FlexEnd => "flex-end",
            AlignKeyword::Left => "left",
            AlignKeyword::Right => "right",
            AlignKeyword::SpaceBetween => "space-between",
            AlignKeyword::SpaceAround => "space-around",
            AlignKeyword::SpaceEvenly => "space-evenly",
            AlignKeyword::Legacy => "legacy",
            AlignKeyword::AnchorCenter => "anchor-center",
        };
        match (self.legacy, self.safe) {
            (true, _) if self.keyword != AlignKeyword::Legacy => format!("legacy {keyword}"),
            (_, true) => format!("safe {keyword}"),
            _ => keyword.into(),
        }
    }
}

impl ToComputedCss for GridLine {
    fn to_computed_css(&self, _: &SerializeContext<'_>) -> String {
        if self.auto {
            return "auto".into();
        }
        let mut parts = Vec::new();
        if self.span {
            parts.push("span".to_string());
        }
        if self.integer != 0 && !(self.span && self.integer == 1 && self.name.is_some()) {
            parts.push(self.integer.to_string());
        }
        if let Some(name) = &self.name {
            parts.push(name.to_string());
        }
        if parts.is_empty() {
            "auto".into()
        } else {
            parts.join(" ")
        }
    }
}

impl ToComputedCss for GridAutoFlow {
    fn to_computed_css(&self, _: &SerializeContext<'_>) -> String {
        match (self.column, self.dense) {
            (false, false) => "row",
            (true, false) => "column",
            (false, true) => "dense",
            (true, true) => "column dense",
        }
        .into()
    }
}

impl<L: ToComputedCss> ToComputedCss for TrackBreadth<L> {
    fn to_computed_css(&self, cx: &SerializeContext<'_>) -> String {
        match self {
            Self::Length(value) => value.to_computed_css(cx),
            Self::Flex(fr) => format!("{}fr", number(*fr)),
            Self::Auto => "auto".into(),
            Self::MinContent => "min-content".into(),
            Self::MaxContent => "max-content".into(),
        }
    }
}

impl<L: ToComputedCss> ToComputedCss for TrackSize<L> {
    fn to_computed_css(&self, cx: &SerializeContext<'_>) -> String {
        match self {
            Self::Breadth(breadth) => breadth.to_computed_css(cx),
            Self::MinMax(min, max) => format!(
                "minmax({}, {})",
                min.to_computed_css(cx),
                max.to_computed_css(cx)
            ),
            Self::FitContent(limit) => format!("fit-content({})", limit.to_computed_css(cx)),
        }
    }
}

impl<L: ToComputedCss> ToComputedCss for Arc<[TrackSize<L>]> {
    fn to_computed_css(&self, cx: &SerializeContext<'_>) -> String {
        join(self, " ", *cx)
    }
}

fn line_names(names: Option<&Vec<Arc<str>>>) -> Option<String> {
    let names = names.filter(|names| !names.is_empty())?;
    Some(format!(
        "[{}]",
        names
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(" ")
    ))
}

impl<L: ToComputedCss> ToComputedCss for GridTemplate<L> {
    fn to_computed_css(&self, cx: &SerializeContext<'_>) -> String {
        match self {
            Self::None => "none".into(),
            Self::Masonry => "masonry".into(),
            Self::Subgrid(names) => {
                let mut out = String::from("subgrid");
                for name in names {
                    if let Some(names) = line_names(Some(name)) {
                        out.push(' ');
                        out.push_str(&names);
                    }
                }
                out
            }
            Self::Tracks { items, names } => {
                let mut parts = Vec::new();
                for (index, item) in items.iter().enumerate() {
                    if let Some(names) = line_names(names.get(index)) {
                        parts.push(names);
                    }
                    parts.push(match item {
                        TrackListItem::Track(track) => track.to_computed_css(cx),
                        TrackListItem::Repeat {
                            count,
                            tracks,
                            names,
                        } => {
                            let count = match count {
                                RepeatCount::Count(n) => n.to_string(),
                                RepeatCount::AutoFill => "auto-fill".into(),
                                RepeatCount::AutoFit => "auto-fit".into(),
                            };
                            let mut inner = Vec::new();
                            for (i, track) in tracks.iter().enumerate() {
                                if let Some(names) = line_names(names.get(i)) {
                                    inner.push(names);
                                }
                                inner.push(track.to_computed_css(cx));
                            }
                            if let Some(names) = line_names(names.get(tracks.len())) {
                                inner.push(names);
                            }
                            format!("repeat({count}, {})", inner.join(" "))
                        }
                    });
                }
                if let Some(names) = line_names(names.get(items.len())) {
                    parts.push(names);
                }
                parts.join(" ")
            }
        }
    }
}

impl ToComputedCss for GridTemplateAreas {
    fn to_computed_css(&self, _: &SerializeContext<'_>) -> String {
        if self.strings.is_empty() {
            return "none".into();
        }
        self.strings
            .iter()
            .map(|row| quoted(row))
            .collect::<Vec<_>>()
            .join(" ")
    }
}

impl ToComputedCss for ListStyleType {
    fn to_computed_css(&self, _: &SerializeContext<'_>) -> String {
        match self {
            Self::None => "none".into(),
            Self::Named(name) => name.to_string(),
            Self::String(text) => quoted(text),
        }
    }
}

impl ToComputedCss for Quotes {
    fn to_computed_css(&self, _: &SerializeContext<'_>) -> String {
        match self {
            Self::Auto => "auto".into(),
            Self::None => "none".into(),
            Self::Pairs(pairs) => pairs
                .iter()
                .map(|(open, close)| format!("{} {}", quoted(open), quoted(close)))
                .collect::<Vec<_>>()
                .join(" "),
        }
    }
}

impl ToComputedCss for Counters {
    fn to_computed_css(&self, _: &SerializeContext<'_>) -> String {
        if self.0.is_empty() {
            return "none".into();
        }
        self.0
            .iter()
            .map(|(name, value)| format!("{name} {value}"))
            .collect::<Vec<_>>()
            .join(" ")
    }
}

impl ToComputedCss for Content {
    fn to_computed_css(&self, _: &SerializeContext<'_>) -> String {
        match self {
            Self::Normal => "normal".into(),
            Self::None => "none".into(),
            Self::Items(items, alt) => {
                let mut out = items
                    .iter()
                    .map(|item| match item {
                        ContentItem::String(text) => quoted(text),
                        ContentItem::Url(url) => format!("url({})", quoted(url)),
                        ContentItem::Counter(name, style) if &**style == "decimal" => {
                            format!("counter({name})")
                        }
                        ContentItem::Counter(name, style) => format!("counter({name}, {style})"),
                        ContentItem::Counters(name, separator, style) if &**style == "decimal" => {
                            format!("counters({name}, {})", quoted(separator))
                        }
                        ContentItem::Counters(name, separator, style) => {
                            format!("counters({name}, {}, {style})", quoted(separator))
                        }
                        ContentItem::Attr(name) => format!("attr({name})"),
                        ContentItem::OpenQuote => "open-quote".into(),
                        ContentItem::CloseQuote => "close-quote".into(),
                        ContentItem::NoOpenQuote => "no-open-quote".into(),
                        ContentItem::NoCloseQuote => "no-close-quote".into(),
                    })
                    .collect::<Vec<_>>()
                    .join(" ");
                if let Some(alt) = alt {
                    let _ = write!(out, " / {}", quoted(alt));
                }
                out
            }
        }
    }
}

impl ToComputedCss for TextDecorationLine {
    fn to_computed_css(&self, _: &SerializeContext<'_>) -> String {
        let mut parts = Vec::new();
        for (flag, name) in [
            (Self::UNDERLINE, "underline"),
            (Self::OVERLINE, "overline"),
            (Self::LINE_THROUGH, "line-through"),
            (Self::BLINK, "blink"),
            (Self::SPELLING_ERROR, "spelling-error"),
        ] {
            if self.0 & flag.0 != 0 {
                parts.push(name);
            }
        }
        if parts.is_empty() {
            "none".into()
        } else {
            parts.join(" ")
        }
    }
}

impl ToComputedCss for TextOverflow {
    fn to_computed_css(&self, _: &SerializeContext<'_>) -> String {
        match self {
            Self::Clip => "clip".into(),
            Self::Ellipsis => "ellipsis".into(),
            Self::String(text) => quoted(text),
        }
    }
}

impl ToComputedCss for Contain {
    fn to_computed_css(&self, _: &SerializeContext<'_>) -> String {
        let mut parts = Vec::new();
        for (flag, name) in [
            (Self::SIZE, "size"),
            (Self::INLINE_SIZE, "inline-size"),
            (Self::LAYOUT, "layout"),
            (Self::STYLE, "style"),
            (Self::PAINT, "paint"),
        ] {
            if self.0 & flag != 0 {
                parts.push(name);
            }
        }
        if parts.is_empty() {
            "none".into()
        } else {
            parts.join(" ")
        }
    }
}

impl ToComputedCss for super::values::PageName {
    fn to_computed_css(&self, _: &SerializeContext<'_>) -> String {
        self.0.as_deref().unwrap_or("auto").to_string()
    }
}

impl ToComputedCss for ContainerName {
    fn to_computed_css(&self, _: &SerializeContext<'_>) -> String {
        if self.0.is_empty() {
            return "none".into();
        }
        self.0
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(" ")
    }
}

impl ToComputedCss for super::values::ContainerType {
    fn to_computed_css(&self, _: &SerializeContext<'_>) -> String {
        match self {
            Self::Normal => "normal",
            Self::Size => "size",
            Self::InlineSize => "inline-size",
        }
        .into()
    }
}

impl ToComputedCss for ColorSchemeValue {
    fn to_computed_css(&self, _: &SerializeContext<'_>) -> String {
        let mut parts = Vec::new();
        if self.light {
            parts.push("light");
        }
        if self.dark {
            parts.push("dark");
        }
        if parts.is_empty() {
            return "normal".into();
        }
        if self.only {
            parts.push("only");
        }
        parts.join(" ")
    }
}

impl ToComputedCss for super::values::ContainIntrinsic<f32> {
    fn to_computed_css(&self, _: &SerializeContext<'_>) -> String {
        let length = self
            .length
            .map_or_else(|| "none".to_string(), |px| format!("{}px", number(px)));
        if self.auto {
            format!("auto {length}")
        } else {
            length
        }
    }
}

impl ToComputedCss for AspectRatio {
    fn to_computed_css(&self, _: &SerializeContext<'_>) -> String {
        match (self.auto, self.ratio) {
            (_, None) => "auto".into(),
            (auto, Some((w, h))) => {
                let ratio = format!("{} / {}", number(w), number(h));
                if auto { format!("auto {ratio}") } else { ratio }
            }
        }
    }
}

impl ToComputedCss for CursorValue {
    fn to_computed_css(&self, _: &SerializeContext<'_>) -> String {
        let mut parts: Vec<String> = self
            .images
            .iter()
            .map(|(url, hotspot)| match hotspot {
                Some((x, y)) => format!("url({}) {} {}", quoted(url), number(*x), number(*y)),
                None => format!("url({})", quoted(url)),
            })
            .collect();
        parts.push(self.keyword.as_str().into());
        parts.join(", ")
    }
}

impl<L: ToComputedCss> ToComputedCss for Shadow<L, ComputedColor> {
    fn to_computed_css(&self, cx: &SerializeContext<'_>) -> String {
        let mut out = format!(
            "{} {} {} {}",
            self.color.to_computed_css(cx),
            self.offset_x.to_computed_css(cx),
            self.offset_y.to_computed_css(cx),
            self.blur.to_computed_css(cx),
        );
        let spread = self.spread.to_computed_css(cx);
        if spread != "0px" {
            let _ = write!(out, " {spread}");
        }
        if self.inset {
            out.push_str(" inset");
        }
        out
    }
}

/// A shadow component length (box and text shadow lengths are px).
#[derive(Debug, Clone, Copy)]
struct Px(f32);

impl ToComputedCss for Px {
    fn to_computed_css(&self, _: &SerializeContext<'_>) -> String {
        px(self.0)
    }
}

impl ToComputedCss for Arc<[Shadow<f32, ComputedColor>]> {
    fn to_computed_css(&self, cx: &SerializeContext<'_>) -> String {
        if self.is_empty() {
            return "none".into();
        }
        self.iter()
            .map(|shadow| {
                Shadow {
                    offset_x: Px(shadow.offset_x),
                    offset_y: Px(shadow.offset_y),
                    blur: Px(shadow.blur),
                    spread: Px(shadow.spread),
                    color: shadow.color,
                    inset: shadow.inset,
                }
                .to_computed_css(cx)
            })
            .collect::<Vec<_>>()
            .join(", ")
    }
}

fn gradient_css<L: ToComputedCss>(
    gradient: &Gradient<ComputedColor, L>,
    cx: SerializeContext<'_>,
) -> String {
    let cx = &cx;
    let (name, prefix) = match &gradient.kind {
        GradientKind::Linear { .. } => ("linear-gradient", None),
        GradientKind::Radial { .. } => ("radial-gradient", None),
        GradientKind::Conic { .. } => ("conic-gradient", None::<String>),
    };
    let mut parts: Vec<String> = prefix.into_iter().collect();
    if let GradientKind::Linear { .. } = &gradient.kind
        && let Some(direction) = linear_direction(&gradient.kind)
    {
        parts.push(direction);
    }
    for item in &gradient.items {
        parts.push(match item {
            GradientItem::Stop { color, positions } => {
                let mut stop = color.to_computed_css(cx);
                for position in positions {
                    stop.push(' ');
                    stop.push_str(&position.to_computed_css(cx));
                }
                stop
            }
            GradientItem::Hint(position) => position.to_computed_css(cx),
        });
    }
    let name = if gradient.repeating {
        format!("repeating-{name}")
    } else {
        name.to_string()
    };
    format!("{name}({})", parts.join(", "))
}

fn linear_direction(kind: &GradientKind) -> Option<String> {
    let text = format!("{kind:?}");
    // Angles serialize in degrees; the default (to bottom, 180deg) is omitted.
    let angle = text
        .split("angle: ")
        .nth(1)
        .and_then(|rest| rest.split([',', ' ', '}']).next())
        .and_then(|value| value.parse::<f32>().ok())?;
    ((angle - 180.0).abs() > 0.001).then(|| format!("{}deg", number(angle)))
}

impl<L: ToComputedCss> ToComputedCss for Image<ComputedColor, L> {
    fn to_computed_css(&self, cx: &SerializeContext<'_>) -> String {
        match self {
            Self::None => "none".into(),
            Self::Url(url) => format!("url({})", quoted(url)),
            Self::Gradient(gradient) => gradient_css(gradient, *cx),
        }
    }
}

impl<L: ToComputedCss> ToComputedCss for Arc<[Image<ComputedColor, L>]> {
    fn to_computed_css(&self, cx: &SerializeContext<'_>) -> String {
        join(self, ", ", *cx)
    }
}

impl ToComputedCss for Arc<[ComputedLengthPercentage]> {
    fn to_computed_css(&self, cx: &SerializeContext<'_>) -> String {
        join(self, ", ", *cx)
    }
}

impl<L: ToComputedCss> ToComputedCss for BackgroundSize<L> {
    fn to_computed_css(&self, cx: &SerializeContext<'_>) -> String {
        match self {
            Self::Cover => "cover".into(),
            Self::Contain => "contain".into(),
            Self::Explicit(w, h) => {
                let side = |v: &Option<L>| {
                    v.as_ref()
                        .map_or_else(|| "auto".into(), |v| v.to_computed_css(cx))
                };
                let (w, h) = (side(w), side(h));
                if h == "auto" { w } else { format!("{w} {h}") }
            }
        }
    }
}

impl<L: ToComputedCss> ToComputedCss for Arc<[BackgroundSize<L>]> {
    fn to_computed_css(&self, cx: &SerializeContext<'_>) -> String {
        join(self, ", ", *cx)
    }
}

impl ToComputedCss for super::values::BackgroundRepeat {
    fn to_computed_css(&self, _: &SerializeContext<'_>) -> String {
        use super::keywords::BackgroundRepeatKeyword as K;
        match self {
            (K::Repeat, K::NoRepeat) => "repeat-x".into(),
            (K::NoRepeat, K::Repeat) => "repeat-y".into(),
            (x, y) if x == y => x.as_str().into(),
            (x, y) => format!("{} {}", x.as_str(), y.as_str()),
        }
    }
}

impl<T: ToComputedCss + KeywordLayer> ToComputedCss for Arc<[T]> {
    fn to_computed_css(&self, cx: &SerializeContext<'_>) -> String {
        join(self, ", ", *cx)
    }
}

/// Keyword values that come as comma-separated layers (`background-clip`, ...).
pub trait KeywordLayer {}

impl KeywordLayer for super::keywords::BackgroundBox {}
impl KeywordLayer for super::keywords::BackgroundAttachment {}
impl KeywordLayer for super::values::BackgroundRepeat {}

fn transform_function(
    function: &TransformFunction<f32, ComputedLengthPercentage>,
    cx: SerializeContext<'_>,
) -> String {
    let cx = &cx;
    let n = |value: f64| {
        #[allow(clippy::cast_possible_truncation)]
        // Transform numbers serialize at f32 precision.
        let narrow = value as f32;
        number(narrow)
    };
    match function {
        TransformFunction::Matrix(m) => format!(
            "matrix({})",
            m.iter().map(|v| n(*v)).collect::<Vec<_>>().join(", ")
        ),
        TransformFunction::Matrix3d(m) => format!(
            "matrix3d({})",
            m.iter().map(|v| n(*v)).collect::<Vec<_>>().join(", ")
        ),
        TransformFunction::Translate(x, y) => format!(
            "translate({}, {})",
            x.to_computed_css(cx),
            y.to_computed_css(cx)
        ),
        TransformFunction::Translate3d(x, y, z) => format!(
            "translate3d({}, {}, {})",
            x.to_computed_css(cx),
            y.to_computed_css(cx),
            px(*z)
        ),
        TransformFunction::Scale(x, y) => format!("scale({}, {})", n(*x), n(*y)),
        TransformFunction::Scale3d(x, y, z) => format!("scale3d({}, {}, {})", n(*x), n(*y), n(*z)),
        TransformFunction::Rotate(angle) => format!("rotate({}deg)", n(*angle)),
        TransformFunction::Rotate3d(x, y, z, angle) => {
            format!(
                "rotate3d({}, {}, {}, {}deg)",
                n(*x),
                n(*y),
                n(*z),
                n(*angle)
            )
        }
        TransformFunction::Skew(x, y) => format!("skew({}deg, {}deg)", n(*x), n(*y)),
        TransformFunction::Perspective(None) => "perspective(none)".into(),
        TransformFunction::Perspective(Some(d)) => format!("perspective({})", px(*d)),
    }
}

impl ToComputedCss for Arc<[TransformFunction<f32, ComputedLengthPercentage>]> {
    fn to_computed_css(&self, cx: &SerializeContext<'_>) -> String {
        if self.is_empty() {
            return "none".into();
        }
        self.iter()
            .map(|f| transform_function(f, *cx))
            .collect::<Vec<_>>()
            .join(" ")
    }
}

impl ToComputedCss for (ComputedLengthPercentage, ComputedLengthPercentage) {
    fn to_computed_css(&self, cx: &SerializeContext<'_>) -> String {
        format!(
            "{} {}",
            self.0.to_computed_css(cx),
            self.1.to_computed_css(cx)
        )
    }
}

impl ToComputedCss for (ComputedLengthPercentage, ComputedLengthPercentage, f32) {
    fn to_computed_css(&self, cx: &SerializeContext<'_>) -> String {
        let mut out = format!(
            "{} {}",
            self.0.to_computed_css(cx),
            self.1.to_computed_css(cx)
        );
        if self.2 != 0.0 {
            let _ = write!(out, " {}", px(self.2));
        }
        out
    }
}

/// Longhands whose plain-number computed value is a length (serialized in px).
const fn is_px_number(id: LonghandId) -> bool {
    matches!(
        id,
        LonghandId::FontSize
            | LonghandId::WordSpacing
            | LonghandId::BorderTopWidth
            | LonghandId::BorderRightWidth
            | LonghandId::BorderBottomWidth
            | LonghandId::BorderLeftWidth
            | LonghandId::OutlineWidth
            | LonghandId::OutlineOffset
            | LonghandId::ColumnRuleWidth
    )
}

impl ComputedValues {
    /// The computed value of a longhand serialized as CSS (`getComputedStyle`), resolving
    /// logical longhands through this style's writing mode and direction.
    #[must_use]
    pub fn serialize_longhand(&self, id: LonghandId) -> String {
        let id = id.to_physical(self.inherited.writing_mode, self.inherited.direction);
        let cx = SerializeContext {
            color: &self.inherited.color,
        };
        match id {
            LonghandId::LetterSpacing if self.inherited.letter_spacing == 0.0 => "normal".into(),
            LonghandId::LetterSpacing => px(self.inherited.letter_spacing),
            LonghandId::FontStretch => format!("{}%", number(self.inherited.font_stretch)),
            // `auto` max sizes are `none`.
            LonghandId::MaxWidth | LonghandId::MaxHeight
                if matches!(
                    if id == LonghandId::MaxWidth {
                        &self.reset.max_width
                    } else {
                        &self.reset.max_height
                    },
                    Size::Auto
                ) =>
            {
                "none".into()
            }
            _ => {
                let raw = super::longhands::serialize_raw(id, self, &cx);
                match (is_px_number(id), raw) {
                    (true, Some(text)) => text.parse::<f32>().map_or(text, px),
                    (_, Some(text)) => text,
                    (_, None) => String::new(),
                }
            }
        }
    }

    /// The computed value of a property by name (longhands only; custom properties as
    /// written), serialized as CSS.
    #[must_use]
    pub fn serialize_property(&self, name: &str) -> Option<String> {
        if name.starts_with("--") {
            return self.custom_property(name);
        }
        let lower = name.to_ascii_lowercase();
        let id =
            LonghandId::from_name(&lower).or_else(|| super::longhands::longhand_alias(&lower))?;
        Some(self.serialize_longhand(id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_take_their_shortest_form() {
        assert_eq!(number(1.0), "1");
        assert_eq!(number(0.5), "0.5");
        assert_eq!(number(19.2), "19.2");
        assert_eq!(px(-9999.0), "-9999px");
        assert_eq!(number(30.000_002), "30");
        assert_eq!(number(1.0 / 3.0), "0.333333");
        assert_eq!(number(0.000_125), "0.000125");
        assert_eq!(number(999_999.0), "999999");
        assert_eq!(number(-16.0), "-16");
    }
}
