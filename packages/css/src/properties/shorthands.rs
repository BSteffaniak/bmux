//! Shorthand properties and their expansion into longhands.
//!
//! Omitted components reset their longhands to the initial value, expressed as
//! `PropertyDeclaration::CssWide(id, Initial)`.

use crate::syntax::{Cursor, ParseResult};
use crate::values::color::Color;

use super::keywords::{
    BorderStyle, BreakBetween, BreakInside, FlexDirection, FlexWrap, FontVariantCaps,
    ListStylePosition, Overflow, TextDecorationStyle, TextWrapMode, TextWrapStyle,
    WhiteSpaceCollapse,
};
use super::longhands::{CssWideKeyword, LonghandId as L, PropertyDeclaration as D, parse_longhand};
use super::values::{
    Alignment, BackgroundSize, BorderWidth, CONTENT_KEYWORDS, ContainerName, ContainerType,
    CornerRadius, DecorationLength, FlexBasis, FontFamilyList, FontSize, FontStyle, FontWeight,
    GridAutoFlow, GridLine, GridTemplate, GridTemplateAreas, ITEMS_KEYWORDS, LineHeight,
    ListStyleType, SELF_KEYWORDS, Size, SpecifiedImage, TextDecorationLine, TrackListItem,
    parse_background_repeat, parse_font_stretch, parse_position,
};

macro_rules! shorthands {
    ($($variant:ident, $name:literal => [$($longhand:ident),* $(,)?];)*) => {
        /// A shorthand property.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub enum ShorthandId {
            /// `all`.
            All,
            $( #[doc = concat!("`", $name, "`.")] $variant, )*
        }

        impl ShorthandId {
            /// The property name.
            #[must_use]
            pub const fn name(self) -> &'static str {
                match self {
                    Self::All => "all",
                    $(Self::$variant => $name,)*
                }
            }

            /// The shorthand for a lowercase name.
            #[must_use]
            pub fn from_name(name: &str) -> Option<Self> {
                Some(match name {
                    "all" => Self::All,
                    $($name => Self::$variant,)*
                    _ => return None,
                })
            }

            /// The longhands it sets.
            #[must_use]
            pub fn longhands(self) -> &'static [L] {
                match self {
                    Self::All => ALL_LONGHANDS,
                    $(Self::$variant => &[$(L::$longhand),*],)*
                }
            }
        }
    };
}

shorthands! {
    Margin, "margin" => [MarginTop, MarginRight, MarginBottom, MarginLeft];
    Padding, "padding" => [PaddingTop, PaddingRight, PaddingBottom, PaddingLeft];
    Inset, "inset" => [Top, Right, Bottom, Left];
    MarginBlock, "margin-block" => [MarginBlockStart, MarginBlockEnd];
    MarginInline, "margin-inline" => [MarginInlineStart, MarginInlineEnd];
    PaddingBlock, "padding-block" => [PaddingBlockStart, PaddingBlockEnd];
    PaddingInline, "padding-inline" => [PaddingInlineStart, PaddingInlineEnd];
    InsetBlock, "inset-block" => [InsetBlockStart, InsetBlockEnd];
    InsetInline, "inset-inline" => [InsetInlineStart, InsetInlineEnd];
    BorderWidth, "border-width" => [BorderTopWidth, BorderRightWidth, BorderBottomWidth, BorderLeftWidth];
    BorderStyle, "border-style" => [BorderTopStyle, BorderRightStyle, BorderBottomStyle, BorderLeftStyle];
    BorderColor, "border-color" => [BorderTopColor, BorderRightColor, BorderBottomColor, BorderLeftColor];
    BorderBlockWidth, "border-block-width" => [BorderBlockStartWidth, BorderBlockEndWidth];
    BorderBlockStyle, "border-block-style" => [BorderBlockStartStyle, BorderBlockEndStyle];
    BorderBlockColor, "border-block-color" => [BorderBlockStartColor, BorderBlockEndColor];
    BorderInlineWidth, "border-inline-width" => [BorderInlineStartWidth, BorderInlineEndWidth];
    BorderInlineStyle, "border-inline-style" => [BorderInlineStartStyle, BorderInlineEndStyle];
    BorderInlineColor, "border-inline-color" => [BorderInlineStartColor, BorderInlineEndColor];
    BorderTop, "border-top" => [BorderTopWidth, BorderTopStyle, BorderTopColor];
    BorderRight, "border-right" => [BorderRightWidth, BorderRightStyle, BorderRightColor];
    BorderBottom, "border-bottom" => [BorderBottomWidth, BorderBottomStyle, BorderBottomColor];
    BorderLeft, "border-left" => [BorderLeftWidth, BorderLeftStyle, BorderLeftColor];
    BorderBlockStart, "border-block-start" => [BorderBlockStartWidth, BorderBlockStartStyle, BorderBlockStartColor];
    BorderBlockEnd, "border-block-end" => [BorderBlockEndWidth, BorderBlockEndStyle, BorderBlockEndColor];
    BorderInlineStart, "border-inline-start" => [BorderInlineStartWidth, BorderInlineStartStyle, BorderInlineStartColor];
    BorderInlineEnd, "border-inline-end" => [BorderInlineEndWidth, BorderInlineEndStyle, BorderInlineEndColor];
    BorderBlock, "border-block" => [BorderBlockStartWidth, BorderBlockStartStyle, BorderBlockStartColor, BorderBlockEndWidth, BorderBlockEndStyle, BorderBlockEndColor];
    BorderInline, "border-inline" => [BorderInlineStartWidth, BorderInlineStartStyle, BorderInlineStartColor, BorderInlineEndWidth, BorderInlineEndStyle, BorderInlineEndColor];
    Border, "border" => [
        BorderTopWidth, BorderTopStyle, BorderTopColor, BorderRightWidth, BorderRightStyle,
        BorderRightColor, BorderBottomWidth, BorderBottomStyle, BorderBottomColor,
        BorderLeftWidth, BorderLeftStyle, BorderLeftColor,
    ];
    BorderRadius, "border-radius" => [BorderTopLeftRadius, BorderTopRightRadius, BorderBottomRightRadius, BorderBottomLeftRadius];
    Outline, "outline" => [OutlineColor, OutlineStyle, OutlineWidth];
    Background, "background" => [
        BackgroundColor, BackgroundImage, BackgroundRepeat, BackgroundPositionX,
        BackgroundPositionY, BackgroundSize, BackgroundAttachment, BackgroundOrigin,
        BackgroundClip,
    ];
    BackgroundPosition, "background-position" => [BackgroundPositionX, BackgroundPositionY];
    Font, "font" => [FontStyle, FontVariantCaps, FontWeight, FontStretch, FontSize, LineHeight, FontFamily, FontKerning];
    ListStyle, "list-style" => [ListStylePosition, ListStyleImage, ListStyleType];
    Flex, "flex" => [FlexGrow, FlexShrink, FlexBasis];
    FlexFlow, "flex-flow" => [FlexDirection, FlexWrap];
    Gap, "gap" => [RowGap, ColumnGap];
    ContainIntrinsicSize, "contain-intrinsic-size" => [ContainIntrinsicWidth, ContainIntrinsicHeight];
    PlaceContent, "place-content" => [AlignContent, JustifyContent];
    PlaceItems, "place-items" => [AlignItems, JustifyItems];
    PlaceSelf, "place-self" => [AlignSelf, JustifySelf];
    GridTemplate, "grid-template" => [GridTemplateRows, GridTemplateColumns, GridTemplateAreas];
    Grid, "grid" => [GridTemplateRows, GridTemplateColumns, GridTemplateAreas, GridAutoRows, GridAutoColumns, GridAutoFlow];
    GridRow, "grid-row" => [GridRowStart, GridRowEnd];
    GridColumn, "grid-column" => [GridColumnStart, GridColumnEnd];
    GridArea, "grid-area" => [GridRowStart, GridColumnStart, GridRowEnd, GridColumnEnd];
    Overflow, "overflow" => [OverflowX, OverflowY];
    TextDecoration, "text-decoration" => [TextDecorationLine, TextDecorationStyle, TextDecorationColor, TextDecorationThickness];
    WhiteSpace, "white-space" => [WhiteSpaceCollapse, TextWrapMode];
    TextWrap, "text-wrap" => [TextWrapMode, TextWrapStyle];
    Container, "container" => [ContainerName, ContainerType];
    Columns, "columns" => [ColumnWidth, ColumnCount];
    PageBreakBefore, "page-break-before" => [BreakBefore];
    PageBreakAfter, "page-break-after" => [BreakAfter];
    PageBreakInside, "page-break-inside" => [BreakInside];
    ColumnRule, "column-rule" => [ColumnRuleWidth, ColumnRuleStyle, ColumnRuleColor];
}

/// Every physical longhand except `direction` and `unicode-bidi` (what `all` sets).
static ALL_LONGHANDS: &[L] = &{
    let mut out = [L::Color; ALL_COUNT];
    let mut index = 0;
    let mut written = 0;
    while index < L::COUNT {
        let id = L::ALL[index];
        if !matches!(id, L::Direction | L::UnicodeBidi) && id.logical_kind().is_none() {
            out[written] = id;
            written += 1;
        }
        index += 1;
    }
    out
};

const ALL_COUNT: usize = {
    let mut count = 0;
    let mut index = 0;
    while index < L::COUNT {
        let id = L::ALL[index];
        if !matches!(id, L::Direction | L::UnicodeBidi) && id.logical_kind().is_none() {
            count += 1;
        }
        index += 1;
    }
    count
};

/// Shorthand aliases.
#[must_use]
pub fn shorthand_alias(name: &str) -> Option<ShorthandId> {
    Some(match name {
        "grid-gap" => ShorthandId::Gap,
        "-webkit-flex" => ShorthandId::Flex,
        "-webkit-flex-flow" => ShorthandId::FlexFlow,
        "-webkit-border-radius" => ShorthandId::BorderRadius,
        "-webkit-text-decoration" => ShorthandId::TextDecoration,
        _ => return None,
    })
}

const fn initial(id: L) -> D {
    D::CssWide(id, CssWideKeyword::Initial)
}

/// Parses 1–4 values for the four physical sides (top, right, bottom, left).
fn four<T: Clone>(
    cursor: &mut Cursor<'_>,
    mut parse: impl FnMut(&mut Cursor<'_>) -> ParseResult<T>,
) -> ParseResult<[T; 4]> {
    let first = parse(cursor)?;
    let mut values = vec![first];
    while values.len() < 4 {
        match cursor.try_parse(&mut parse) {
            Ok(value) => values.push(value),
            Err(_) => break,
        }
    }
    Ok(match values.len() {
        1 => [
            values[0].clone(),
            values[0].clone(),
            values[0].clone(),
            values[0].clone(),
        ],
        2 => [
            values[0].clone(),
            values[1].clone(),
            values[0].clone(),
            values[1].clone(),
        ],
        3 => [
            values[0].clone(),
            values[1].clone(),
            values[2].clone(),
            values[1].clone(),
        ],
        _ => [
            values[0].clone(),
            values[1].clone(),
            values[2].clone(),
            values[3].clone(),
        ],
    })
}

/// Parses one or two values for a start/end pair.
fn two<T: Clone>(
    cursor: &mut Cursor<'_>,
    mut parse: impl FnMut(&mut Cursor<'_>) -> ParseResult<T>,
) -> ParseResult<[T; 2]> {
    let first = parse(cursor)?;
    let second = cursor
        .try_parse(&mut parse)
        .unwrap_or_else(|_| first.clone());
    Ok([first, second])
}

/// Parses each longhand of `ids` with the longhand's own grammar, side by side.
fn sides(cursor: &mut Cursor<'_>, ids: &[L]) -> ParseResult<Vec<D>> {
    let first = ids[0];
    if ids.len() == 4 {
        let values = four(cursor, |c| parse_longhand(first, c))?;
        return Ok(ids
            .iter()
            .zip(values)
            .map(|(id, value)| retarget(value, *id))
            .collect());
    }
    let values = two(cursor, |c| parse_longhand(first, c))?;
    Ok(ids
        .iter()
        .zip(values)
        .map(|(id, value)| retarget(value, *id))
        .collect())
}

/// Moves a parsed value to a sibling longhand with the same value type by re-parsing its
/// declaration under the target id. The value types of sibling longhands are identical, so
/// this goes through a small match.
#[allow(clippy::too_many_lines)]
// One group per family of sibling longhands.
fn retarget(value: D, target: L) -> D {
    use super::values::{Gap, LengthPercentageOrAuto};
    use crate::values::length::LengthPercentage;
    macro_rules! group {
        ($value:ident, $target:expr, $ty:ty, [$($v:ident),*]) => {
            let extracted: Option<$ty> = match &$value {
                $(D::$v(inner) => Some(inner.clone()),)*
                _ => None,
            };
            if let Some(inner) = extracted {
                match $target {
                    $(L::$v => return D::$v(inner),)*
                    _ => return $value,
                }
            }
        };
    }
    group!(
        value,
        target,
        LengthPercentageOrAuto,
        [
            MarginTop,
            MarginRight,
            MarginBottom,
            MarginLeft,
            Top,
            Right,
            Bottom,
            Left,
            MarginBlockStart,
            MarginBlockEnd,
            MarginInlineStart,
            MarginInlineEnd,
            InsetBlockStart,
            InsetBlockEnd,
            InsetInlineStart,
            InsetInlineEnd
        ]
    );
    group!(
        value,
        target,
        LengthPercentage,
        [
            PaddingTop,
            PaddingRight,
            PaddingBottom,
            PaddingLeft,
            PaddingBlockStart,
            PaddingBlockEnd,
            PaddingInlineStart,
            PaddingInlineEnd
        ]
    );
    group!(
        value,
        target,
        BorderWidth,
        [
            BorderTopWidth,
            BorderRightWidth,
            BorderBottomWidth,
            BorderLeftWidth,
            BorderBlockStartWidth,
            BorderBlockEndWidth,
            BorderInlineStartWidth,
            BorderInlineEndWidth,
            OutlineWidth
        ]
    );
    group!(
        value,
        target,
        BorderStyle,
        [
            BorderTopStyle,
            BorderRightStyle,
            BorderBottomStyle,
            BorderLeftStyle,
            BorderBlockStartStyle,
            BorderBlockEndStyle,
            BorderInlineStartStyle,
            BorderInlineEndStyle
        ]
    );
    group!(
        value,
        target,
        Color,
        [
            BorderTopColor,
            BorderRightColor,
            BorderBottomColor,
            BorderLeftColor,
            BorderBlockStartColor,
            BorderBlockEndColor,
            BorderInlineStartColor,
            BorderInlineEndColor,
            OutlineColor
        ]
    );
    group!(
        value,
        target,
        CornerRadius<LengthPercentage>,
        [
            BorderTopLeftRadius,
            BorderTopRightRadius,
            BorderBottomRightRadius,
            BorderBottomLeftRadius
        ]
    );
    group!(
        value,
        target,
        GridLine,
        [GridRowStart, GridRowEnd, GridColumnStart, GridColumnEnd]
    );
    group!(value, target, Overflow, [OverflowX, OverflowY]);
    group!(value, target, Gap<LengthPercentage>, [RowGap, ColumnGap]);
    group!(
        value,
        target,
        super::values::ContainIntrinsic<crate::values::length::Length>,
        [ContainIntrinsicWidth, ContainIntrinsicHeight]
    );
    value
}

/// Parses `<line-width> || <line-style> || <color>` into (width, style, color) declarations
/// for the given longhands.
fn border_side(cursor: &mut Cursor<'_>, width: L, style: L, color: L) -> ParseResult<Vec<D>> {
    let mut w = None;
    let mut s = None;
    let mut c = None;
    for _ in 0..3 {
        if w.is_none()
            && let Ok(value) = cursor.try_parse(BorderWidth::parse)
        {
            w = Some(value);
            continue;
        }
        if s.is_none()
            && let Ok(value) = cursor.try_parse(BorderStyle::parse)
        {
            s = Some(value);
            continue;
        }
        if c.is_none()
            && let Ok(value) = cursor.try_parse(Color::parse)
        {
            c = Some(value);
            continue;
        }
        break;
    }
    if w.is_none() && s.is_none() && c.is_none() {
        return Err(cursor.error("expected a border value"));
    }
    Ok(vec![
        w.map_or_else(|| initial(width), |v| retarget(D::BorderTopWidth(v), width)),
        s.map_or_else(|| initial(style), |v| retarget(D::BorderTopStyle(v), style)),
        c.map_or_else(|| initial(color), |v| retarget(D::BorderTopColor(v), color)),
    ])
}

fn parse_font(cursor: &mut Cursor<'_>) -> ParseResult<Vec<D>> {
    // System fonts.
    if let Ok(keyword) = cursor.try_parse(|c| {
        let ident = c.expect_ident()?.to_ascii_lowercase();
        if matches!(
            ident.as_str(),
            "caption" | "icon" | "menu" | "message-box" | "small-caption" | "status-bar"
        ) {
            Ok(ident)
        } else {
            Err(c.error("system font"))
        }
    }) {
        let size = if keyword == "small-caption" {
            FontSize::Keyword(8.0 / 9.0)
        } else {
            FontSize::Keyword(1.0)
        };
        return Ok(vec![
            initial(L::FontStyle),
            initial(L::FontVariantCaps),
            initial(L::FontWeight),
            initial(L::FontStretch),
            D::FontSize(size),
            initial(L::LineHeight),
            D::FontFamily(FontFamilyList(std::sync::Arc::from([
                super::values::FontFamily::Generic(super::values::GenericFamily::SystemUi),
            ]))),
            initial(L::FontKerning),
        ]);
    }
    let mut style = None;
    let mut caps = None;
    let mut weight = None;
    let mut stretch = None;
    let mut normals = 0;
    for _ in 0..4 {
        if cursor.expect_ident_matching("normal").is_ok() {
            normals += 1;
            continue;
        }
        if style.is_none()
            && let Ok(value) = cursor.try_parse(FontStyle::parse)
        {
            style = Some(value);
            continue;
        }
        if caps.is_none()
            && let Ok(value) = cursor.try_parse(|c| {
                let value = FontVariantCaps::parse(c)?;
                if matches!(value, FontVariantCaps::Normal | FontVariantCaps::SmallCaps) {
                    Ok(value)
                } else {
                    Err(c.error("font shorthand caps"))
                }
            })
        {
            caps = Some(value);
            continue;
        }
        if weight.is_none()
            && let Ok(value) = cursor.try_parse(|c| {
                // A bare number must not be mistaken for the font size.
                FontWeight::parse(c)
            })
        {
            weight = Some(value);
            continue;
        }
        if stretch.is_none()
            && let Ok(value) = cursor.try_parse(|c| {
                // Only keywords in the shorthand.
                if c.peek()
                    .is_some_and(|v| v.token().and_then(|t| t.ident()).is_some())
                {
                    parse_font_stretch(c)
                } else {
                    Err(c.error("font-stretch keyword"))
                }
            })
        {
            stretch = Some(value);
            continue;
        }
        break;
    }
    let _ = normals;
    let size = FontSize::parse(cursor)?;
    let line_height = if cursor.expect_delim('/').is_ok() {
        Some(LineHeight::parse(cursor)?)
    } else {
        None
    };
    let family = FontFamilyList::parse(cursor)?;
    Ok(vec![
        style.map_or_else(|| initial(L::FontStyle), D::FontStyle),
        caps.map_or_else(|| initial(L::FontVariantCaps), D::FontVariantCaps),
        weight.map_or_else(|| initial(L::FontWeight), D::FontWeight),
        stretch.map_or_else(|| initial(L::FontStretch), D::FontStretch),
        D::FontSize(size),
        line_height.map_or_else(|| initial(L::LineHeight), D::LineHeight),
        D::FontFamily(family),
        initial(L::FontKerning),
    ])
}

#[allow(clippy::too_many_lines)]
// Background layers have many interleaved components.
fn parse_background(cursor: &mut Cursor<'_>) -> ParseResult<Vec<D>> {
    use super::keywords::{BackgroundAttachment, BackgroundBox};
    let layers = cursor.split_commas();
    let count = layers.len();
    let mut color = None;
    let mut images = Vec::new();
    let mut repeats = Vec::new();
    let mut xs = Vec::new();
    let mut ys = Vec::new();
    let mut sizes = Vec::new();
    let mut attachments = Vec::new();
    let mut origins = Vec::new();
    let mut clips = Vec::new();
    for (index, layer) in layers.into_iter().enumerate() {
        let mut c = Cursor::new(layer);
        let mut image = None;
        let mut repeat = None;
        let mut position = None;
        let mut size = None;
        let mut attachment = None;
        let mut boxes: Vec<BackgroundBox> = Vec::new();
        let mut layer_color = None;
        for _ in 0..8 {
            if image.is_none()
                && let Ok(value) = c.try_parse(SpecifiedImage::parse)
            {
                image = Some(value);
                continue;
            }
            if position.is_none()
                && let Ok(value) = c.try_parse(parse_position)
            {
                position = Some(value);
                if c.expect_delim('/').is_ok() {
                    size = Some(BackgroundSize::parse(&mut c)?);
                }
                continue;
            }
            if repeat.is_none()
                && let Ok(value) = c.try_parse(parse_background_repeat)
            {
                repeat = Some(value);
                continue;
            }
            if attachment.is_none()
                && let Ok(value) = c.try_parse(BackgroundAttachment::parse)
            {
                attachment = Some(value);
                continue;
            }
            if boxes.len() < 2
                && let Ok(value) = c.try_parse(BackgroundBox::parse)
            {
                boxes.push(value);
                continue;
            }
            if index + 1 == count
                && layer_color.is_none()
                && let Ok(value) = c.try_parse(Color::parse)
            {
                layer_color = Some(value);
                continue;
            }
            break;
        }
        c.expect_exhausted()?;
        if layer
            .iter()
            .all(crate::syntax::ComponentValue::is_whitespace)
        {
            return Err(c.error("empty background layer"));
        }
        if layer_color.is_some() {
            color = layer_color;
        }
        images.push(image.unwrap_or(SpecifiedImage::None));
        repeats.push(repeat.unwrap_or_default());
        let (x, y) = position.unwrap_or((
            crate::values::length::LengthPercentage::Percentage(0.0),
            crate::values::length::LengthPercentage::Percentage(0.0),
        ));
        xs.push(x);
        ys.push(y);
        sizes.push(size.unwrap_or_default());
        attachments.push(attachment.unwrap_or_default());
        let origin = boxes.first().copied().unwrap_or(BackgroundBox::PaddingBox);
        let clip = boxes
            .get(1)
            .or_else(|| boxes.first())
            .copied()
            .unwrap_or(BackgroundBox::BorderBox);
        origins.push(origin);
        clips.push(clip);
    }
    cursor.skip_to_end();
    Ok(vec![
        color.map_or_else(|| initial(L::BackgroundColor), D::BackgroundColor),
        D::BackgroundImage(images.into()),
        D::BackgroundRepeat(repeats.into()),
        D::BackgroundPositionX(xs.into()),
        D::BackgroundPositionY(ys.into()),
        D::BackgroundSize(sizes.into()),
        D::BackgroundAttachment(attachments.into()),
        D::BackgroundOrigin(origins.into()),
        D::BackgroundClip(clips.into()),
    ])
}

fn parse_flex(cursor: &mut Cursor<'_>) -> ParseResult<Vec<D>> {
    use crate::values::length::LengthPercentage;
    if cursor.expect_ident_matching("none").is_ok() {
        return Ok(vec![
            D::FlexGrow(0.0),
            D::FlexShrink(0.0),
            D::FlexBasis(FlexBasis::Size(Size::Auto)),
        ]);
    }
    let mut grow = None;
    let mut shrink = None;
    let mut basis = None;
    for _ in 0..2 {
        if grow.is_none()
            && let Ok(value) = cursor.try_parse(super::values::parse_non_negative_f32)
        {
            grow = Some(value);
            shrink = cursor.try_parse(super::values::parse_non_negative_f32).ok();
            continue;
        }
        if basis.is_none()
            && let Ok(value) = cursor.try_parse(FlexBasis::parse)
        {
            basis = Some(value);
            continue;
        }
        break;
    }
    if grow.is_none() && basis.is_none() {
        return Err(cursor.error("expected a flex value"));
    }
    Ok(vec![
        D::FlexGrow(grow.unwrap_or(1.0)),
        D::FlexShrink(shrink.unwrap_or(1.0)),
        D::FlexBasis(basis.unwrap_or(FlexBasis::Size(Size::LengthPercentage(
            LengthPercentage::Percentage(0.0),
        )))),
    ])
}

fn parse_grid_line_pair(cursor: &mut Cursor<'_>) -> ParseResult<(GridLine, GridLine)> {
    let start = GridLine::parse(cursor)?;
    let end = if cursor.expect_delim('/').is_ok() {
        GridLine::parse(cursor)?
    } else if start.name.is_some() && !start.span && start.integer == 0 {
        start.clone()
    } else {
        GridLine::auto()
    };
    Ok((start, end))
}

fn parse_grid_template(cursor: &mut Cursor<'_>) -> ParseResult<(D, D, D)> {
    if cursor.expect_ident_matching("none").is_ok() {
        return Ok((
            D::GridTemplateRows(GridTemplate::None),
            D::GridTemplateColumns(GridTemplate::None),
            D::GridTemplateAreas(GridTemplateAreas::default()),
        ));
    }
    if let Ok(result) = cursor.try_parse(|c| {
        let rows = GridTemplate::parse(c)?;
        c.expect_delim('/')?;
        let columns = GridTemplate::parse(c)?;
        Ok::<_, crate::syntax::ParseError>((rows, columns))
    }) {
        return Ok((
            D::GridTemplateRows(result.0),
            D::GridTemplateColumns(result.1),
            D::GridTemplateAreas(GridTemplateAreas::default()),
        ));
    }
    // [ <line-names>? <string> <track-size>? <line-names>? ]+ [ / <explicit-track-list> ]?
    let mut strings = Vec::new();
    let mut items = Vec::new();
    let mut names: Vec<Vec<std::sync::Arc<str>>> = vec![Vec::new()];
    loop {
        let leading = parse_names(cursor);
        if let Some(last) = names.last_mut() {
            last.extend(leading);
        }
        let Ok(string) = cursor.expect_string() else {
            break;
        };
        strings.push(string.to_string());
        let track = cursor
            .try_parse(super::values::parse_track_size)
            .unwrap_or_default();
        items.push(TrackListItem::Track(track));
        names.push(parse_names(cursor));
    }
    if strings.is_empty() {
        return Err(cursor.error("invalid grid-template"));
    }
    let areas =
        GridTemplateAreas::from_strings(&strings).ok_or_else(|| cursor.error("invalid areas"))?;
    let columns = if cursor.expect_delim('/').is_ok() {
        GridTemplate::parse(cursor)?
    } else {
        GridTemplate::None
    };
    Ok((
        D::GridTemplateRows(GridTemplate::Tracks { items, names }),
        D::GridTemplateColumns(columns),
        D::GridTemplateAreas(areas),
    ))
}

fn parse_names(cursor: &mut Cursor<'_>) -> Vec<std::sync::Arc<str>> {
    cursor
        .try_parse(|c| {
            let block = c.expect_block(crate::syntax::BlockKind::Square)?;
            let mut inner = Cursor::of_block(block);
            let mut names = Vec::new();
            while let Ok(name) = inner.expect_ident() {
                names.push(std::sync::Arc::from(name));
            }
            inner.expect_exhausted()?;
            Ok::<_, crate::syntax::ParseError>(names)
        })
        .unwrap_or_default()
}

fn parse_white_space(cursor: &mut Cursor<'_>) -> ParseResult<Vec<D>> {
    if let Ok(keyword) = cursor.try_parse(|c| {
        let ident = c.expect_ident()?.to_ascii_lowercase();
        let value = match ident.as_str() {
            "normal" => (WhiteSpaceCollapse::Collapse, TextWrapMode::Wrap),
            "pre" => (WhiteSpaceCollapse::Preserve, TextWrapMode::Nowrap),
            "nowrap" => (WhiteSpaceCollapse::Collapse, TextWrapMode::Nowrap),
            "pre-wrap" => (WhiteSpaceCollapse::Preserve, TextWrapMode::Wrap),
            "pre-line" => (WhiteSpaceCollapse::PreserveBreaks, TextWrapMode::Wrap),
            "break-spaces" => (WhiteSpaceCollapse::BreakSpaces, TextWrapMode::Wrap),
            _ => return Err(c.error("white-space keyword")),
        };
        c.expect_exhausted()?;
        Ok(value)
    }) {
        return Ok(vec![
            D::WhiteSpaceCollapse(keyword.0),
            D::TextWrapMode(keyword.1),
        ]);
    }
    let mut collapse = None;
    let mut wrap = None;
    for _ in 0..2 {
        if collapse.is_none()
            && let Ok(value) = cursor.try_parse(WhiteSpaceCollapse::parse)
        {
            collapse = Some(value);
            continue;
        }
        if wrap.is_none()
            && let Ok(value) = cursor.try_parse(TextWrapMode::parse)
        {
            wrap = Some(value);
            continue;
        }
        break;
    }
    if collapse.is_none() && wrap.is_none() {
        return Err(cursor.error("white-space"));
    }
    Ok(vec![
        collapse.map_or_else(|| initial(L::WhiteSpaceCollapse), D::WhiteSpaceCollapse),
        wrap.map_or_else(|| initial(L::TextWrapMode), D::TextWrapMode),
    ])
}

fn parse_border_radius(cursor: &mut Cursor<'_>) -> ParseResult<Vec<D>> {
    let horizontal = four(cursor, super::values::parse_lp_non_negative)?;
    let vertical = if cursor.expect_delim('/').is_ok() {
        four(cursor, super::values::parse_lp_non_negative)?
    } else {
        horizontal.clone()
    };
    let corner = |index: usize| CornerRadius {
        horizontal: horizontal[index].clone(),
        vertical: vertical[index].clone(),
    };
    Ok(vec![
        D::BorderTopLeftRadius(corner(0)),
        D::BorderTopRightRadius(corner(1)),
        D::BorderBottomRightRadius(corner(2)),
        D::BorderBottomLeftRadius(corner(3)),
    ])
}

impl ShorthandId {
    /// Parses the shorthand's value into longhand declarations.
    ///
    /// # Errors
    ///
    /// Fails when the value does not match the shorthand's grammar.
    #[allow(clippy::too_many_lines)]
    // One arm per shorthand keeps each grammar next to its longhands.
    pub fn parse(self, cursor: &mut Cursor<'_>) -> ParseResult<Vec<D>> {
        let ids = self.longhands();
        match self {
            Self::All => Err(cursor.error("all only takes CSS-wide keywords")),
            Self::Margin
            | Self::Padding
            | Self::Inset
            | Self::MarginBlock
            | Self::MarginInline
            | Self::PaddingBlock
            | Self::PaddingInline
            | Self::InsetBlock
            | Self::InsetInline
            | Self::BorderWidth
            | Self::BorderStyle
            | Self::BorderColor
            | Self::BorderBlockWidth
            | Self::BorderBlockStyle
            | Self::BorderBlockColor
            | Self::BorderInlineWidth
            | Self::BorderInlineStyle
            | Self::BorderInlineColor
            | Self::Gap
            | Self::ContainIntrinsicSize => sides(cursor, ids),
            Self::BorderTop
            | Self::BorderRight
            | Self::BorderBottom
            | Self::BorderLeft
            | Self::BorderBlockStart
            | Self::BorderBlockEnd
            | Self::BorderInlineStart
            | Self::BorderInlineEnd => border_side(cursor, ids[0], ids[1], ids[2]),
            Self::BorderBlock | Self::BorderInline => {
                let mut out = border_side(cursor, ids[0], ids[1], ids[2])?;
                let copy: Vec<D> = out
                    .iter()
                    .zip(&ids[3..])
                    .map(|(value, id)| match value {
                        D::CssWide(_, keyword) => D::CssWide(*id, *keyword),
                        other => retarget(other.clone(), *id),
                    })
                    .collect();
                out.extend(copy);
                Ok(out)
            }
            Self::Border => {
                let side = border_side(
                    cursor,
                    L::BorderTopWidth,
                    L::BorderTopStyle,
                    L::BorderTopColor,
                )?;
                let mut out = Vec::with_capacity(12);
                for chunk in ids.chunks(3) {
                    for (value, id) in side.iter().zip(chunk) {
                        out.push(match value {
                            D::CssWide(_, keyword) => D::CssWide(*id, *keyword),
                            other => retarget(other.clone(), *id),
                        });
                    }
                }
                Ok(out)
            }
            Self::BorderRadius => parse_border_radius(cursor),
            Self::Outline => {
                let mut color = None;
                let mut style = None;
                let mut width = None;
                for _ in 0..3 {
                    if width.is_none()
                        && let Ok(value) = cursor.try_parse(BorderWidth::parse)
                    {
                        width = Some(value);
                        continue;
                    }
                    if style.is_none()
                        && let Ok(value) = cursor.try_parse(|c| parse_longhand(L::OutlineStyle, c))
                    {
                        style = Some(value);
                        continue;
                    }
                    if color.is_none()
                        && let Ok(value) = cursor.try_parse(|c| parse_longhand(L::OutlineColor, c))
                    {
                        color = Some(value);
                        continue;
                    }
                    break;
                }
                if color.is_none() && style.is_none() && width.is_none() {
                    return Err(cursor.error("outline"));
                }
                Ok(vec![
                    color.unwrap_or_else(|| initial(L::OutlineColor)),
                    style.unwrap_or_else(|| initial(L::OutlineStyle)),
                    width.map_or_else(|| initial(L::OutlineWidth), D::OutlineWidth),
                ])
            }
            Self::ColumnRule => {
                let mut color = None;
                let mut style = None;
                let mut width = None;
                for _ in 0..3 {
                    if width.is_none()
                        && let Ok(value) = cursor.try_parse(BorderWidth::parse)
                    {
                        width = Some(value);
                        continue;
                    }
                    if style.is_none()
                        && let Ok(value) =
                            cursor.try_parse(|c| parse_longhand(L::ColumnRuleStyle, c))
                    {
                        style = Some(value);
                        continue;
                    }
                    if color.is_none()
                        && let Ok(value) =
                            cursor.try_parse(|c| parse_longhand(L::ColumnRuleColor, c))
                    {
                        color = Some(value);
                        continue;
                    }
                    break;
                }
                if color.is_none() && style.is_none() && width.is_none() {
                    return Err(cursor.error("column-rule"));
                }
                Ok(vec![
                    width.map_or_else(|| initial(L::ColumnRuleWidth), D::ColumnRuleWidth),
                    style.unwrap_or_else(|| initial(L::ColumnRuleStyle)),
                    color.unwrap_or_else(|| initial(L::ColumnRuleColor)),
                ])
            }
            Self::Background => parse_background(cursor),
            Self::BackgroundPosition => {
                let layers = cursor.parse_comma_separated(parse_position)?;
                let (xs, ys): (Vec<_>, Vec<_>) = layers.into_iter().unzip();
                Ok(vec![
                    D::BackgroundPositionX(xs.into()),
                    D::BackgroundPositionY(ys.into()),
                ])
            }
            Self::Font => parse_font(cursor),
            Self::ListStyle => {
                let mut position = None;
                let mut image = None;
                let mut kind = None;
                let mut nones = 0;
                for _ in 0..3 {
                    if cursor.expect_ident_matching("none").is_ok() {
                        nones += 1;
                        continue;
                    }
                    if position.is_none()
                        && let Ok(value) = cursor.try_parse(ListStylePosition::parse)
                    {
                        position = Some(value);
                        continue;
                    }
                    if image.is_none()
                        && let Ok(value) = cursor.try_parse(SpecifiedImage::parse)
                    {
                        image = Some(value);
                        continue;
                    }
                    if kind.is_none()
                        && let Ok(value) = cursor.try_parse(ListStyleType::parse)
                    {
                        kind = Some(value);
                        continue;
                    }
                    break;
                }
                // `none` sets whichever of image and type is not otherwise given.
                match nones {
                    0 => {}
                    1 => {
                        if image.is_none() {
                            image = Some(SpecifiedImage::None);
                        } else if kind.is_none() {
                            kind = Some(ListStyleType::None);
                        } else {
                            return Err(cursor.error("too many none"));
                        }
                        if kind.is_none() && image == Some(SpecifiedImage::None) {
                            kind = Some(ListStyleType::None);
                        }
                    }
                    2 if image.is_none() && kind.is_none() => {
                        image = Some(SpecifiedImage::None);
                        kind = Some(ListStyleType::None);
                    }
                    _ => return Err(cursor.error("too many none")),
                }
                if position.is_none() && image.is_none() && kind.is_none() {
                    return Err(cursor.error("list-style"));
                }
                Ok(vec![
                    position.map_or_else(|| initial(L::ListStylePosition), D::ListStylePosition),
                    image.map_or_else(|| initial(L::ListStyleImage), D::ListStyleImage),
                    kind.map_or_else(|| initial(L::ListStyleType), D::ListStyleType),
                ])
            }
            Self::Flex => parse_flex(cursor),
            Self::FlexFlow => {
                let mut direction = None;
                let mut wrap = None;
                for _ in 0..2 {
                    if direction.is_none()
                        && let Ok(value) = cursor.try_parse(FlexDirection::parse)
                    {
                        direction = Some(value);
                        continue;
                    }
                    if wrap.is_none()
                        && let Ok(value) = cursor.try_parse(FlexWrap::parse_value)
                    {
                        wrap = Some(value);
                        continue;
                    }
                    break;
                }
                if direction.is_none() && wrap.is_none() {
                    return Err(cursor.error("flex-flow"));
                }
                Ok(vec![
                    direction.map_or_else(|| initial(L::FlexDirection), D::FlexDirection),
                    wrap.map_or_else(|| initial(L::FlexWrap), D::FlexWrap),
                ])
            }
            Self::PlaceContent => {
                let align = Alignment::parse(cursor, CONTENT_KEYWORDS)?;
                let justify = cursor
                    .try_parse(|c| Alignment::parse(c, CONTENT_KEYWORDS))
                    .unwrap_or(align);
                Ok(vec![D::AlignContent(align), D::JustifyContent(justify)])
            }
            Self::PlaceItems => {
                let align = Alignment::parse(cursor, ITEMS_KEYWORDS)?;
                let justify = cursor
                    .try_parse(|c| Alignment::parse(c, ITEMS_KEYWORDS))
                    .unwrap_or(align);
                Ok(vec![D::AlignItems(align), D::JustifyItems(justify)])
            }
            Self::PlaceSelf => {
                let align = Alignment::parse(cursor, SELF_KEYWORDS)?;
                let justify = cursor
                    .try_parse(|c| Alignment::parse(c, SELF_KEYWORDS))
                    .unwrap_or(align);
                Ok(vec![D::AlignSelf(align), D::JustifySelf(justify)])
            }
            Self::GridTemplate => {
                let (rows, columns, areas) = parse_grid_template(cursor)?;
                Ok(vec![rows, columns, areas])
            }
            Self::Grid => {
                if let Ok((rows, columns, areas)) = cursor.try_parse(|c| {
                    let result = parse_grid_template(c)?;
                    c.expect_exhausted()?;
                    Ok::<_, crate::syntax::ParseError>(result)
                }) {
                    return Ok(vec![
                        rows,
                        columns,
                        areas,
                        initial(L::GridAutoRows),
                        initial(L::GridAutoColumns),
                        initial(L::GridAutoFlow),
                    ]);
                }
                // <rows> / auto-flow && dense? <auto-columns>?  or the mirror image.
                if let Ok(rows) = cursor.try_parse(GridTemplate::parse) {
                    cursor.expect_delim('/')?;
                    let mut dense = false;
                    let mut auto_flow = false;
                    for _ in 0..2 {
                        if cursor.expect_ident_matching("auto-flow").is_ok() {
                            auto_flow = true;
                        } else if cursor.expect_ident_matching("dense").is_ok() {
                            dense = true;
                        }
                    }
                    if !auto_flow {
                        return Err(cursor.error("grid: expected auto-flow"));
                    }
                    let columns = cursor
                        .try_parse(|c| parse_longhand(L::GridAutoColumns, c))
                        .ok();
                    return Ok(vec![
                        D::GridTemplateRows(rows),
                        initial(L::GridTemplateColumns),
                        initial(L::GridTemplateAreas),
                        initial(L::GridAutoRows),
                        columns.unwrap_or_else(|| initial(L::GridAutoColumns)),
                        D::GridAutoFlow(GridAutoFlow {
                            column: true,
                            dense,
                        }),
                    ]);
                }
                let mut dense = false;
                let mut auto_flow = false;
                for _ in 0..2 {
                    if cursor.expect_ident_matching("auto-flow").is_ok() {
                        auto_flow = true;
                    } else if cursor.expect_ident_matching("dense").is_ok() {
                        dense = true;
                    }
                }
                if !auto_flow {
                    return Err(cursor.error("grid"));
                }
                let rows = cursor
                    .try_parse(|c| parse_longhand(L::GridAutoRows, c))
                    .ok();
                cursor.expect_delim('/')?;
                let columns = GridTemplate::parse(cursor)?;
                Ok(vec![
                    initial(L::GridTemplateRows),
                    D::GridTemplateColumns(columns),
                    initial(L::GridTemplateAreas),
                    rows.unwrap_or_else(|| initial(L::GridAutoRows)),
                    initial(L::GridAutoColumns),
                    D::GridAutoFlow(GridAutoFlow {
                        column: false,
                        dense,
                    }),
                ])
            }
            Self::GridRow | Self::GridColumn => {
                let (start, end) = parse_grid_line_pair(cursor)?;
                Ok(vec![
                    retarget(D::GridRowStart(start), ids[0]),
                    retarget(D::GridRowStart(end), ids[1]),
                ])
            }
            Self::GridArea => {
                let mut lines = vec![GridLine::parse(cursor)?];
                while lines.len() < 4 && cursor.expect_delim('/').is_ok() {
                    lines.push(GridLine::parse(cursor)?);
                }
                let fallback = |line: &GridLine| {
                    if line.name.is_some() && !line.span && line.integer == 0 {
                        line.clone()
                    } else {
                        GridLine::auto()
                    }
                };
                let row_start = lines[0].clone();
                let column_start = lines
                    .get(1)
                    .cloned()
                    .unwrap_or_else(|| fallback(&row_start));
                let row_end = lines
                    .get(2)
                    .cloned()
                    .unwrap_or_else(|| fallback(&row_start));
                let column_end = lines
                    .get(3)
                    .cloned()
                    .unwrap_or_else(|| fallback(&column_start));
                Ok(vec![
                    D::GridRowStart(row_start),
                    D::GridColumnStart(column_start),
                    D::GridRowEnd(row_end),
                    D::GridColumnEnd(column_end),
                ])
            }
            Self::Overflow => {
                let [x, y] = two(cursor, Overflow::parse)?;
                Ok(vec![D::OverflowX(x), D::OverflowY(y)])
            }
            Self::TextDecoration => {
                let mut line = None;
                let mut style = None;
                let mut color = None;
                let mut thickness = None;
                for _ in 0..4 {
                    if line.is_none()
                        && let Ok(value) = cursor.try_parse(TextDecorationLine::parse)
                    {
                        line = Some(value);
                        continue;
                    }
                    if style.is_none()
                        && let Ok(value) = cursor.try_parse(TextDecorationStyle::parse)
                    {
                        style = Some(value);
                        continue;
                    }
                    if color.is_none()
                        && let Ok(value) = cursor.try_parse(Color::parse)
                    {
                        color = Some(value);
                        continue;
                    }
                    if thickness.is_none()
                        && let Ok(value) = cursor.try_parse(DecorationLength::parse)
                    {
                        thickness = Some(value);
                        continue;
                    }
                    break;
                }
                if line.is_none() && style.is_none() && color.is_none() && thickness.is_none() {
                    return Err(cursor.error("text-decoration"));
                }
                Ok(vec![
                    line.map_or_else(|| initial(L::TextDecorationLine), D::TextDecorationLine),
                    style.map_or_else(|| initial(L::TextDecorationStyle), D::TextDecorationStyle),
                    color.map_or_else(|| initial(L::TextDecorationColor), D::TextDecorationColor),
                    thickness.map_or_else(
                        || initial(L::TextDecorationThickness),
                        D::TextDecorationThickness,
                    ),
                ])
            }
            Self::WhiteSpace => parse_white_space(cursor),
            Self::TextWrap => {
                let mut mode = None;
                let mut style = None;
                for _ in 0..2 {
                    if mode.is_none()
                        && let Ok(value) = cursor.try_parse(TextWrapMode::parse)
                    {
                        mode = Some(value);
                        continue;
                    }
                    if style.is_none()
                        && let Ok(value) = cursor.try_parse(TextWrapStyle::parse)
                    {
                        style = Some(value);
                        continue;
                    }
                    break;
                }
                if mode.is_none() && style.is_none() {
                    return Err(cursor.error("text-wrap"));
                }
                Ok(vec![
                    mode.map_or_else(|| initial(L::TextWrapMode), D::TextWrapMode),
                    style.map_or_else(|| initial(L::TextWrapStyle), D::TextWrapStyle),
                ])
            }
            Self::Container => {
                let name = ContainerName::parse(cursor)?;
                let kind = if cursor.expect_delim('/').is_ok() {
                    Some(ContainerType::parse(cursor)?)
                } else {
                    None
                };
                Ok(vec![
                    D::ContainerName(name),
                    kind.map_or_else(|| initial(L::ContainerType), D::ContainerType),
                ])
            }
            // CSS Fragmentation 3 §3.4: legacy aliases (`always` is `page`).
            Self::PageBreakBefore | Self::PageBreakAfter => {
                let ident = cursor.expect_ident()?;
                let value = match ident.to_ascii_lowercase().as_str() {
                    "auto" => BreakBetween::Auto,
                    "always" => BreakBetween::Page,
                    "avoid" => BreakBetween::Avoid,
                    "left" => BreakBetween::Left,
                    "right" => BreakBetween::Right,
                    _ => return Err(cursor.error("page-break-*")),
                };
                Ok(vec![if self == Self::PageBreakBefore {
                    D::BreakBefore(value)
                } else {
                    D::BreakAfter(value)
                }])
            }
            Self::PageBreakInside => {
                let ident = cursor.expect_ident()?;
                let value = match ident.to_ascii_lowercase().as_str() {
                    "auto" => BreakInside::Auto,
                    "avoid" => BreakInside::Avoid,
                    _ => return Err(cursor.error("page-break-inside")),
                };
                Ok(vec![D::BreakInside(value)])
            }
            Self::Columns => {
                let mut width = None;
                let mut count = None;
                for _ in 0..2 {
                    if count.is_none()
                        && let Ok(value) = cursor.try_parse(|c| {
                            if c.peek().is_some_and(|v| {
                                matches!(v.token(), Some(crate::syntax::Token::Number(_)))
                            }) {
                                super::values::parse_auto_or_positive_integer(c)
                            } else {
                                Err(c.error("count"))
                            }
                        })
                    {
                        count = Some(value);
                        continue;
                    }
                    if width.is_none()
                        && let Ok(value) = cursor.try_parse(super::values::parse_auto_or_length)
                    {
                        width = Some(value);
                        continue;
                    }
                    break;
                }
                if width.is_none() && count.is_none() {
                    return Err(cursor.error("columns"));
                }
                Ok(vec![
                    width.map_or_else(|| initial(L::ColumnWidth), D::ColumnWidth),
                    count.map_or_else(|| initial(L::ColumnCount), D::ColumnCount),
                ])
            }
        }
    }
}
