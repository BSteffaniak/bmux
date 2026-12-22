//! The longhand property table. One macro invocation generates [`LonghandId`],
//! [`PropertyDeclaration`], [`InheritedValues`], [`ResetValues`] and the parse / compute
//! dispatch.

use std::sync::Arc;

use crate::syntax::{Cursor, ParseResult};
use crate::values::calc::{CalcNode, Leaf};
use crate::values::color::{AbsoluteColor, Color, ColorContext};
use crate::values::length::{ClampMode, ComputedLengthPercentage, Length, LengthPercentage};

use super::context::{ComputeContext, ComputedColor};
use super::custom::UnparsedValue;
use super::keywords::{
    Appearance, BackgroundAttachment, BackgroundBox, BorderCollapse, BorderStyle,
    BoxDecorationBreak, BoxSizing, BreakBetween, BreakInside, CaptionSide, Clear, ColumnFill,
    ColumnSpan, ContentVisibility, Direction, EmptyCells, FlexDirection, FlexWrap, Float,
    FontKerning, FontVariantCaps, ForcedColorAdjust, Hyphens, ImageRendering, Isolation, LineBreak,
    ListStylePosition, MixBlendMode, ObjectFit, Overflow, OverflowWrap, PointerEvents, Position,
    Resize, ScrollBehavior, ScrollbarWidth, TableLayout, TextAlign, TextAlignLast,
    TextDecorationSkipInk, TextDecorationStyle, TextJustify, TextOrientation, TextRendering,
    TextTransform, TextUnderlinePosition, TextWrapMode, TextWrapStyle, UnicodeBidi, UserSelect,
    Visibility, WhiteSpaceCollapse, WordBreak, WritingMode,
};
use super::values::{
    AlignKeyword, Alignment, AspectRatio, BackgroundRepeat, BackgroundSize, BorderWidth,
    CONTENT_KEYWORDS, ColorOrAuto, ColorSchemeValue, ComputedImage, ComputedLengthPercentageOrAuto,
    ComputedLineHeight, ComputedShadow, ComputedSize, ComputedTransform, Contain, ContainIntrinsic,
    ContainerName, ContainerType, Content, CornerRadius, Counters, CursorValue, DecorationLength,
    Display, FlexBasis, FontFamilyList, FontSize, FontStyle, FontWeight, Gap, GridAutoFlow,
    GridLine, GridTemplate, GridTemplateAreas, ITEMS_KEYWORDS, LengthPercentageOrAuto, LineHeight,
    ListStyleType, PageName, Quotes, SELF_KEYWORDS, Shadow, Size, Spacing, SpecifiedImage,
    SpecifiedTabSize, SpecifiedTransform, TabSize, TextDecorationLine, TextOverflow, TrackBreadth,
    TrackSize, VerticalAlign, ZIndex,
};

/// A CSS-wide keyword.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum CssWideKeyword {
    /// `initial`.
    Initial,
    /// `inherit`.
    Inherit,
    /// `unset`.
    Unset,
    /// `revert`.
    Revert,
    /// `revert-layer`.
    RevertLayer,
}

impl CssWideKeyword {
    /// The keyword for an identifier.
    #[must_use]
    pub fn from_ident(ident: &str) -> Option<Self> {
        Some(match ident.to_ascii_lowercase().as_str() {
            "initial" => Self::Initial,
            "inherit" => Self::Inherit,
            "unset" => Self::Unset,
            "revert" => Self::Revert,
            "revert-layer" => Self::RevertLayer,
            _ => return None,
        })
    }
}

/// A logical side or axis of a logical longhand.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum LogicalKind {
    /// `block-start`.
    BlockStart,
    /// `block-end`.
    BlockEnd,
    /// `inline-start`.
    InlineStart,
    /// `inline-end`.
    InlineEnd,
    /// The inline axis (`inline-size`).
    InlineAxis,
    /// The block axis (`block-size`).
    BlockAxis,
    /// `start-start` corner (block-start, inline-start).
    StartStart,
    /// `start-end` corner.
    StartEnd,
    /// `end-start` corner.
    EndStart,
    /// `end-end` corner.
    EndEnd,
}

/// Physical side index: 0 top, 1 right, 2 bottom, 3 left.
fn physical_side(kind: LogicalKind, writing_mode: WritingMode, direction: Direction) -> usize {
    let rtl = direction == Direction::Rtl;
    let block_start = match writing_mode {
        WritingMode::HorizontalTb => 0,
        WritingMode::VerticalRl | WritingMode::SidewaysRl => 1,
        WritingMode::VerticalLr | WritingMode::SidewaysLr => 3,
    };
    let inline_start = match writing_mode {
        WritingMode::HorizontalTb => {
            if rtl {
                1
            } else {
                3
            }
        }
        WritingMode::VerticalRl | WritingMode::VerticalLr | WritingMode::SidewaysRl => {
            if rtl {
                2
            } else {
                0
            }
        }
        WritingMode::SidewaysLr => {
            if rtl {
                0
            } else {
                2
            }
        }
    };
    match kind {
        LogicalKind::BlockStart => block_start,
        LogicalKind::BlockEnd => (block_start + 2) % 4,
        LogicalKind::InlineStart => inline_start,
        LogicalKind::InlineEnd => (inline_start + 2) % 4,
        _ => 0,
    }
}

impl LogicalKind {
    /// The physical index for this logical kind: a side (0 top, 1 right, 2 bottom, 3 left), an
    /// axis (0 horizontal, 1 vertical) or a corner (0 top-left, 1 top-right, 2 bottom-right,
    /// 3 bottom-left).
    #[must_use]
    pub fn physical_index(self, writing_mode: WritingMode, direction: Direction) -> usize {
        let vertical = writing_mode.is_vertical();
        match self {
            Self::BlockStart | Self::BlockEnd | Self::InlineStart | Self::InlineEnd => {
                physical_side(self, writing_mode, direction)
            }
            Self::InlineAxis => usize::from(vertical),
            Self::BlockAxis => usize::from(!vertical),
            Self::StartStart | Self::StartEnd | Self::EndStart | Self::EndEnd => {
                let (block, inline) = match self {
                    Self::StartStart => (Self::BlockStart, Self::InlineStart),
                    Self::StartEnd => (Self::BlockStart, Self::InlineEnd),
                    Self::EndStart => (Self::BlockEnd, Self::InlineStart),
                    _ => (Self::BlockEnd, Self::InlineEnd),
                };
                let a = physical_side(block, writing_mode, direction);
                let b = physical_side(inline, writing_mode, direction);
                let top = a == 0 || b == 0;
                let left = a == 3 || b == 3;
                match (top, left) {
                    (true, true) => 0,
                    (true, false) => 1,
                    (false, false) => 2,
                    (false, true) => 3,
                }
            }
        }
    }
}

macro_rules! properties {
    (
        inherited {
            $( $iv:ident, $iname:literal, $ifield:ident : $ispec:ty => $icomp:ty = $iinit:expr,
               parse $iparse:expr, compute $icompute:expr; )*
        }
        reset {
            $( $rv:ident, $rname:literal, $rfield:ident : $rspec:ty => $rcomp:ty = $rinit:expr,
               parse $rparse:expr, compute $rcompute:expr; )*
        }
        logical {
            $( $lv:ident, $lname:literal, $lkind:ident [$p0:ident, $p1:ident, $p2:ident, $p3:ident]
               : $lspec:ty, parse $lparse:expr; )*
        }
    ) => {
        /// A longhand property.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
        #[repr(u16)]
        pub enum LonghandId {
            $( #[doc = concat!("`", $iname, "`.")] $iv, )*
            $( #[doc = concat!("`", $rname, "`.")] $rv, )*
            $( #[doc = concat!("`", $lname, "` (logical).")] $lv, )*
        }

        impl LonghandId {
            /// Every longhand.
            pub const ALL: &'static [Self] = &[$(Self::$iv,)* $(Self::$rv,)* $(Self::$lv,)*];

            /// The number of longhands.
            pub const COUNT: usize = Self::ALL.len();

            /// Every property name, in declaration order, in one string (a `match` returning
            /// each name compiles to a table of string pointers, one relocation per name).
            const NAMES: &'static str = concat!($($iname,)* $($rname,)* $($lname,)*);

            /// Where each name ends in [`LonghandId::NAMES`] (it starts where the previous one
            /// ends).
            const NAME_ENDS: [u16; Self::COUNT] = {
                let lens = [$($iname.len(),)* $($rname.len(),)* $($lname.len(),)*];
                let mut ends = [0_u16; Self::COUNT];
                let mut end = 0;
                let mut i = 0;
                while i < lens.len() {
                    end += lens[i];
                    #[allow(clippy::cast_possible_truncation)] // A few thousand bytes.
                    {
                        ends[i] = end as u16;
                    }
                    i += 1;
                }
                ends
            };

            /// The property name.
            #[must_use]
            pub const fn name(self) -> &'static str {
                let i = self as usize;
                let start = if i == 0 { 0 } else { Self::NAME_ENDS[i - 1] as usize };
                let end = Self::NAME_ENDS[i] as usize;
                Self::NAMES.split_at(end).0.split_at(start).1
            }

            /// The longhand for a (lowercase) property name.
            #[must_use]
            pub fn from_name(name: &str) -> Option<Self> {
                Some(match name {
                    $($iname => Self::$iv,)*
                    $($rname => Self::$rv,)*
                    $($lname => Self::$lv,)*
                    _ => return None,
                })
            }

            /// Whether the property inherits by default.
            #[must_use]
            pub const fn is_inherited(self) -> bool {
                match self {
                    $(Self::$iv => true,)*
                    _ => false,
                }
            }

            /// The logical kind, for logical properties.
            #[must_use]
            pub const fn logical_kind(self) -> Option<LogicalKind> {
                match self {
                    $(Self::$lv => Some(LogicalKind::$lkind),)*
                    _ => None,
                }
            }

            /// The physical longhand under a writing mode and direction (itself when physical).
            #[must_use]
            pub fn to_physical(self, writing_mode: WritingMode, direction: Direction) -> Self {
                match self {
                    $(Self::$lv => {
                        match LogicalKind::$lkind.physical_index(writing_mode, direction) {
                            0 => Self::$p0,
                            1 => Self::$p1,
                            2 => Self::$p2,
                            _ => Self::$p3,
                        }
                    })*
                    other => other,
                }
            }

            /// A dense index.
            #[must_use]
            pub const fn index(self) -> usize {
                self as usize
            }
        }

        /// The computed value of a physical longhand serialized by its type (see
        /// `ComputedValues::serialize_longhand`); `None` for logical longhands.
        pub(crate) fn serialize_raw(
            id: LonghandId,
            style: &super::ComputedValues,
            cx: &super::serialize::SerializeContext<'_>,
        ) -> Option<String> {
            use super::serialize::ToComputedCss;
            Some(match id {
                $(LonghandId::$iv => style.inherited.$ifield.to_computed_css(cx),)*
                $(LonghandId::$rv => style.reset.$rfield.to_computed_css(cx),)*
                _ => return None,
            })
        }

        /// A declared value of one property.
        #[derive(Debug, Clone, PartialEq)]
        pub enum PropertyDeclaration {
            $( #[doc = concat!("`", $iname, "`.")] $iv($ispec), )*
            $( #[doc = concat!("`", $rname, "`.")] $rv($rspec), )*
            $( #[doc = concat!("`", $lname, "`.")] $lv($lspec), )*
            /// A CSS-wide keyword.
            CssWide(LonghandId, CssWideKeyword),
            /// A value containing `var()` / `env()`, parsed at computed-value time.
            WithVariables(LonghandId, Arc<UnparsedValue>),
            /// A custom property.
            Custom(Arc<str>, super::custom::CustomDeclarationValue),
        }

        impl PropertyDeclaration {
            /// The longhand, or `None` for custom properties.
            #[must_use]
            pub const fn id(&self) -> Option<LonghandId> {
                Some(match self {
                    $(Self::$iv(_) => LonghandId::$iv,)*
                    $(Self::$rv(_) => LonghandId::$rv,)*
                    $(Self::$lv(_) => LonghandId::$lv,)*
                    Self::CssWide(id, _) | Self::WithVariables(id, _) => *id,
                    Self::Custom(..) => return None,
                })
            }

            /// Maps a logical declaration to its physical longhand.
            #[must_use]
            pub fn to_physical(&self, writing_mode: WritingMode, direction: Direction) -> Self {
                match self {
                    $(Self::$lv(value) => {
                        match LogicalKind::$lkind.physical_index(writing_mode, direction) {
                            0 => Self::$p0(value.clone()),
                            1 => Self::$p1(value.clone()),
                            2 => Self::$p2(value.clone()),
                            _ => Self::$p3(value.clone()),
                        }
                    })*
                    Self::CssWide(id, keyword) => Self::CssWide(id.to_physical(writing_mode, direction), *keyword),
                    Self::WithVariables(id, value) => {
                        Self::WithVariables(id.to_physical(writing_mode, direction), value.clone())
                    }
                    other => other.clone(),
                }
            }
        }

        /// Parses a longhand's value (the cursor must then be exhausted by the caller).
        ///
        /// # Errors
        ///
        /// Fails when the value does not match the property's grammar.
        pub fn parse_longhand(id: LonghandId, cursor: &mut Cursor<'_>) -> ParseResult<PropertyDeclaration> {
            match id {
                $(LonghandId::$iv => {
                    let parse: fn(&mut Cursor<'_>) -> ParseResult<$ispec> = $iparse;
                    parse(cursor).map(PropertyDeclaration::$iv)
                })*
                $(LonghandId::$rv => {
                    let parse: fn(&mut Cursor<'_>) -> ParseResult<$rspec> = $rparse;
                    parse(cursor).map(PropertyDeclaration::$rv)
                })*
                $(LonghandId::$lv => {
                    let parse: fn(&mut Cursor<'_>) -> ParseResult<$lspec> = $lparse;
                    parse(cursor).map(PropertyDeclaration::$lv)
                })*
            }
        }

        /// Computed values of inherited properties.
        #[derive(Debug, Clone, PartialEq)]
        pub struct InheritedValues {
            $( #[doc = concat!("`", $iname, "`.")] pub $ifield: $icomp, )*
        }

        /// Computed values of non-inherited properties.
        #[derive(Debug, Clone, PartialEq)]
        pub struct ResetValues {
            $( #[doc = concat!("`", $rname, "`.")] pub $rfield: $rcomp, )*
        }

        impl InheritedValues {
            /// Initial values.
            #[must_use]
            pub fn initial() -> Self {
                Self { $($ifield: $iinit,)* }
            }
        }

        impl ResetValues {
            /// Initial values.
            #[must_use]
            pub fn initial() -> Self {
                Self { $($rfield: $rinit,)* }
            }
        }

        /// Computes an inherited property's declaration.
        #[allow(clippy::redundant_closure_call)]
        // Binding each table closure to a typed fn pointer drives closure type inference.
        pub(crate) fn apply_inherited(
            declaration: &PropertyDeclaration,
            inherited: &mut InheritedValues,
            cx: &ComputeContext<'_>,
            parent: &InheritedValues,
        ) {
            match declaration {
                $(PropertyDeclaration::$iv(value) => {
                    let compute: fn(&$ispec, &ComputeContext<'_>, &InheritedValues) -> $icomp = $icompute;
                    inherited.$ifield = compute(value, cx, parent);
                })*
                _ => {}
            }
        }

        /// Computes a non-inherited property's declaration.
        #[allow(clippy::redundant_closure_call)]
        // Binding each table closure to a typed fn pointer drives closure type inference.
        pub(crate) fn apply_reset(
            declaration: &PropertyDeclaration,
            reset: &mut ResetValues,
            cx: &ComputeContext<'_>,
            parent: &InheritedValues,
        ) {
            match declaration {
                $(PropertyDeclaration::$rv(value) => {
                    let compute: fn(&$rspec, &ComputeContext<'_>, &InheritedValues) -> $rcomp = $rcompute;
                    reset.$rfield = compute(value, cx, parent);
                })*
                _ => {}
            }
        }

        /// Sets an inherited longhand to its initial value.
        pub(crate) fn initial_inherited(id: LonghandId, inherited: &mut InheritedValues) {
            match id {
                $(LonghandId::$iv => inherited.$ifield = $iinit,)*
                _ => {}
            }
        }

        /// Sets a non-inherited longhand to its initial value.
        pub(crate) fn initial_reset(id: LonghandId, reset: &mut ResetValues) {
            match id {
                $(LonghandId::$rv => reset.$rfield = $rinit,)*
                _ => {}
            }
        }

        /// Copies an inherited longhand from the parent.
        pub(crate) fn inherit_inherited(id: LonghandId, inherited: &mut InheritedValues, parent: &InheritedValues) {
            match id {
                $(LonghandId::$iv => inherited.$ifield = parent.$ifield.clone(),)*
                _ => {}
            }
        }

        /// Copies a non-inherited longhand from the parent.
        pub(crate) fn inherit_reset(id: LonghandId, reset: &mut ResetValues, parent: &ResetValues) {
            match id {
                $(LonghandId::$rv => reset.$rfield = parent.$rfield.clone(),)*
                _ => {}
            }
        }

        /// Getters for every longhand.
        impl super::ComputedValues {
            $(
                #[doc = concat!("Computed `", $iname, "`.")]
                #[must_use]
                pub fn $ifield(&self) -> &$icomp {
                    &self.inherited.$ifield
                }
            )*
            $(
                #[doc = concat!("Computed `", $rname, "`.")]
                #[must_use]
                pub fn $rfield(&self) -> &$rcomp {
                    &self.reset.$rfield
                }
            )*
        }
    };
}

fn same<T: Clone>(value: &T, _: &ComputeContext<'_>, _: &InheritedValues) -> T {
    value.clone()
}

fn lp_any(
    value: &LengthPercentage,
    cx: &ComputeContext<'_>,
    _: &InheritedValues,
) -> ComputedLengthPercentage {
    cx.lp(value, ClampMode::All)
}

fn lp_non_negative(
    value: &LengthPercentage,
    cx: &ComputeContext<'_>,
    _: &InheritedValues,
) -> ComputedLengthPercentage {
    cx.lp(value, ClampMode::NonNegative)
}

fn lpa(
    value: &LengthPercentageOrAuto,
    cx: &ComputeContext<'_>,
    _: &InheritedValues,
) -> ComputedLengthPercentageOrAuto {
    value.compute(cx, ClampMode::All)
}

fn size(
    value: &Size<LengthPercentage>,
    cx: &ComputeContext<'_>,
    _: &InheritedValues,
) -> ComputedSize {
    value.compute(cx)
}

fn color(value: &Color, cx: &ComputeContext<'_>, _: &InheritedValues) -> ComputedColor {
    cx.color(value)
}

fn border_width(value: &BorderWidth, cx: &ComputeContext<'_>, _: &InheritedValues) -> f32 {
    value.compute(cx)
}

fn radius(
    value: &CornerRadius<LengthPercentage>,
    cx: &ComputeContext<'_>,
    _: &InheritedValues,
) -> CornerRadius<ComputedLengthPercentage> {
    value.compute(cx)
}

fn grid_template(
    value: &GridTemplate<LengthPercentage>,
    cx: &ComputeContext<'_>,
    _: &InheritedValues,
) -> GridTemplate<ComputedLengthPercentage> {
    value.compute(cx)
}

fn tracks(
    value: &Arc<[TrackSize<LengthPercentage>]>,
    cx: &ComputeContext<'_>,
    _: &InheritedValues,
) -> Arc<[TrackSize<ComputedLengthPercentage>]> {
    value
        .iter()
        .map(|t| super::values::compute_track(t, cx))
        .collect()
}

fn image(value: &SpecifiedImage, cx: &ComputeContext<'_>, _: &InheritedValues) -> ComputedImage {
    value.compute(cx)
}

fn images(
    value: &Arc<[SpecifiedImage]>,
    cx: &ComputeContext<'_>,
    _: &InheritedValues,
) -> Arc<[ComputedImage]> {
    value.iter().map(|i| i.compute(cx)).collect()
}

fn lp_list(
    value: &Arc<[LengthPercentage]>,
    cx: &ComputeContext<'_>,
    _: &InheritedValues,
) -> Arc<[ComputedLengthPercentage]> {
    value.iter().map(|lp| cx.lp(lp, ClampMode::All)).collect()
}

fn alignment(
    allowed: &'static [AlignKeyword],
) -> impl Fn(&mut Cursor<'_>) -> ParseResult<Alignment> {
    move |cursor| Alignment::parse(cursor, allowed)
}

fn parse_lpa(cursor: &mut Cursor<'_>) -> ParseResult<LengthPercentageOrAuto> {
    LengthPercentageOrAuto::parse(cursor, false)
}

fn parse_size(cursor: &mut Cursor<'_>) -> ParseResult<Size<LengthPercentage>> {
    Size::parse(cursor, false)
}

fn parse_max_size(cursor: &mut Cursor<'_>) -> ParseResult<Size<LengthPercentage>> {
    Size::parse(cursor, true)
}

fn parse_position_axis(cursor: &mut Cursor<'_>, horizontal: bool) -> ParseResult<LengthPercentage> {
    if let Ok(lp) = cursor.try_parse(super::values::parse_lp) {
        return Ok(lp);
    }
    let keyword = cursor.expect_ident()?.to_ascii_lowercase();
    let edge = match (keyword.as_str(), horizontal) {
        ("left", true) | ("top", false) => 0.0,
        ("right", true) | ("bottom", false) => 100.0,
        ("center", _) => 50.0,
        _ => return Err(cursor.error("position keyword")),
    };
    if let Ok(offset) = cursor.try_parse(super::values::parse_lp) {
        if keyword == "center" {
            return Err(cursor.error("center takes no offset"));
        }
        if matches!(keyword.as_str(), "left" | "top") {
            return Ok(offset);
        }
        let node = match offset {
            LengthPercentage::Dimension(v, unit) => CalcNode::Leaf(Leaf::Dimension(v, unit)),
            LengthPercentage::Percentage(p) => CalcNode::Leaf(Leaf::Percentage(p)),
            LengthPercentage::Calc(node) => (*node).clone(),
        };
        return Ok(LengthPercentage::Calc(Arc::new(CalcNode::Sum(vec![
            CalcNode::Leaf(Leaf::Percentage(100.0)),
            CalcNode::Negate(Box::new(node)),
        ]))));
    }
    Ok(LengthPercentage::Percentage(edge))
}

/// Parses one `background-position-x` / `-y` layer list.
///
/// # Errors
///
/// Fails on invalid input.
pub fn parse_position_list(
    cursor: &mut Cursor<'_>,
    horizontal: bool,
) -> ParseResult<Arc<[LengthPercentage]>> {
    super::values::parse_layers(cursor, |c| parse_position_axis(c, horizontal))
}

fn parse_outline_style(cursor: &mut Cursor<'_>) -> ParseResult<BorderStyle> {
    if cursor.expect_ident_matching("auto").is_ok() {
        return Ok(BorderStyle::Solid);
    }
    let style = BorderStyle::parse(cursor)?;
    if style == BorderStyle::Hidden {
        return Err(cursor.error("outline-style: hidden"));
    }
    Ok(style)
}

fn parse_outline_color(cursor: &mut Cursor<'_>) -> ParseResult<Color> {
    if cursor.expect_ident_matching("auto").is_ok() {
        return Ok(Color::CurrentColor);
    }
    Color::parse(cursor)
}

fn parse_track_list(cursor: &mut Cursor<'_>) -> ParseResult<Arc<[TrackSize<LengthPercentage>]>> {
    let mut tracks = Vec::new();
    while let Ok(track) = super::values::parse_track_size(cursor) {
        tracks.push(track);
    }
    if tracks.is_empty() {
        return Err(cursor.error("expected track sizes"));
    }
    Ok(tracks.into())
}

const fn initial_alignment(keyword: AlignKeyword) -> Alignment {
    Alignment::new(keyword)
}

const fn percent(value: f32) -> ComputedLengthPercentage {
    ComputedLengthPercentage::Percentage(value)
}

properties! {
    inherited {
        Color, "color", color: Color => AbsoluteColor = AbsoluteColor::black(),
            parse Color::parse,
            compute |v, cx, parent| v.resolve(&ColorContext { current_color: parent.color, dark: cx.dark });
        FontFamily, "font-family", font_family: FontFamilyList => FontFamilyList = FontFamilyList::default(),
            parse FontFamilyList::parse, compute same;
        FontSize, "font-size", font_size: FontSize => f32 = 16.0,
            parse FontSize::parse,
            compute |v, cx, parent| match v {
                FontSize::Keyword(scale) => scale * super::f64_to_f32(cx.device.default_font_size),
                FontSize::Larger => parent.font_size * 1.2,
                FontSize::Smaller => parent.font_size / 1.2,
                FontSize::LengthPercentage(lp) => cx.lp(lp, ClampMode::NonNegative).resolve(parent.font_size),
            };
        FontWeight, "font-weight", font_weight: FontWeight => f32 = 400.0,
            parse FontWeight::parse, compute |v, _, parent| v.compute(parent.font_weight);
        FontStyle, "font-style", font_style: FontStyle => FontStyle = FontStyle::Normal,
            parse FontStyle::parse, compute same;
        FontStretch, "font-stretch", font_stretch: f32 => f32 = 100.0,
            parse super::values::parse_font_stretch, compute same;
        FontVariantCaps, "font-variant-caps", font_variant_caps: FontVariantCaps => FontVariantCaps = FontVariantCaps::Normal,
            parse FontVariantCaps::parse, compute same;
        FontKerning, "font-kerning", font_kerning: FontKerning => FontKerning = FontKerning::Auto,
            parse FontKerning::parse, compute same;
        LineHeight, "line-height", line_height: LineHeight => ComputedLineHeight = ComputedLineHeight::Normal,
            parse LineHeight::parse,
            compute |v, cx, _| v.compute(cx, super::f64_to_f32(cx.length.font.font_size));
        LetterSpacing, "letter-spacing", letter_spacing: Spacing => f32 = 0.0,
            parse Spacing::parse, compute |v, cx, _| v.compute(cx);
        WordSpacing, "word-spacing", word_spacing: Spacing => f32 = 0.0,
            parse Spacing::parse, compute |v, cx, _| v.compute(cx);
        TextAlign, "text-align", text_align: TextAlign => TextAlign = TextAlign::Start,
            parse super::values::parse_text_align,
            compute |v, _, parent| match v {
                // HTML 15.3.8: `th` centres unless its parent's `text-align` is not the
                // initial value, which it then inherits.
                TextAlign::InternalCenter => match parent.text_align {
                    TextAlign::Start => TextAlign::Center,
                    other => other,
                },
                TextAlign::MatchParent => match (parent.text_align, parent.direction) {
                    (TextAlign::Start, Direction::Ltr) | (TextAlign::End, Direction::Rtl) => TextAlign::Left,
                    (TextAlign::Start | TextAlign::End, _) => TextAlign::Right,
                    (other, _) => other,
                },
                other => *other,
            };
        TextAlignLast, "text-align-last", text_align_last: TextAlignLast => TextAlignLast = TextAlignLast::Auto,
            parse TextAlignLast::parse, compute same;
        TextJustify, "text-justify", text_justify: TextJustify => TextJustify = TextJustify::Auto,
            parse TextJustify::parse, compute same;
        TextIndent, "text-indent", text_indent: LengthPercentage => ComputedLengthPercentage = ComputedLengthPercentage::ZERO,
            parse super::values::parse_text_indent, compute lp_any;
        TextTransform, "text-transform", text_transform: TextTransform => TextTransform = TextTransform::None,
            parse TextTransform::parse, compute same;
        WhiteSpaceCollapse, "white-space-collapse", white_space_collapse: WhiteSpaceCollapse => WhiteSpaceCollapse = WhiteSpaceCollapse::Collapse,
            parse WhiteSpaceCollapse::parse, compute same;
        TextWrapMode, "text-wrap-mode", text_wrap_mode: TextWrapMode => TextWrapMode = TextWrapMode::Wrap,
            parse TextWrapMode::parse, compute same;
        TextWrapStyle, "text-wrap-style", text_wrap_style: TextWrapStyle => TextWrapStyle = TextWrapStyle::Auto,
            parse TextWrapStyle::parse, compute same;
        WordBreak, "word-break", word_break: WordBreak => WordBreak = WordBreak::Normal,
            parse WordBreak::parse, compute same;
        OverflowWrap, "overflow-wrap", overflow_wrap: OverflowWrap => OverflowWrap = OverflowWrap::Normal,
            parse OverflowWrap::parse, compute same;
        LineBreak, "line-break", line_break: LineBreak => LineBreak = LineBreak::Auto,
            parse LineBreak::parse, compute same;
        Hyphens, "hyphens", hyphens: Hyphens => Hyphens = Hyphens::Manual,
            parse Hyphens::parse, compute same;
        TabSize, "tab-size", tab_size: SpecifiedTabSize => TabSize = TabSize::Number(8.0),
            parse SpecifiedTabSize::parse, compute |v, cx, _| v.compute(cx);
        Direction, "direction", direction: Direction => Direction = Direction::Ltr,
            parse Direction::parse, compute same;
        WritingMode, "writing-mode", writing_mode: WritingMode => WritingMode = WritingMode::HorizontalTb,
            parse WritingMode::parse, compute same;
        TextOrientation, "text-orientation", text_orientation: TextOrientation => TextOrientation = TextOrientation::Mixed,
            parse TextOrientation::parse, compute same;
        Visibility, "visibility", visibility: Visibility => Visibility = Visibility::Visible,
            parse Visibility::parse, compute same;
        Cursor, "cursor", cursor: CursorValue => CursorValue = CursorValue::default(),
            parse CursorValue::parse, compute same;
        ListStyleType, "list-style-type", list_style_type: ListStyleType => ListStyleType = ListStyleType::default(),
            parse ListStyleType::parse, compute same;
        ListStylePosition, "list-style-position", list_style_position: ListStylePosition => ListStylePosition = ListStylePosition::Outside,
            parse ListStylePosition::parse, compute same;
        ListStyleImage, "list-style-image", list_style_image: SpecifiedImage => ComputedImage = ComputedImage::None,
            parse SpecifiedImage::parse, compute image;
        Quotes, "quotes", quotes: Quotes => Quotes = Quotes::Auto,
            parse Quotes::parse, compute same;
        BorderCollapse, "border-collapse", border_collapse: BorderCollapse => BorderCollapse = BorderCollapse::Separate,
            parse BorderCollapse::parse, compute same;
        BorderSpacing, "border-spacing", border_spacing: (Length, Length) => (f32, f32) = (0.0, 0.0),
            parse super::values::parse_border_spacing,
            compute |v, cx, _| (cx.px_non_negative(&v.0), cx.px_non_negative(&v.1));
        CaptionSide, "caption-side", caption_side: CaptionSide => CaptionSide = CaptionSide::Top,
            parse CaptionSide::parse, compute same;
        EmptyCells, "empty-cells", empty_cells: EmptyCells => EmptyCells = EmptyCells::Show,
            parse EmptyCells::parse, compute same;
        PointerEvents, "pointer-events", pointer_events: PointerEvents => PointerEvents = PointerEvents::Auto,
            parse PointerEvents::parse, compute same;
        CaretColor, "caret-color", caret_color: ColorOrAuto<Color> => ColorOrAuto<ComputedColor> = ColorOrAuto::Auto,
            parse ColorOrAuto::parse, compute |v, cx, _| v.compute(cx);
        AccentColor, "accent-color", accent_color: ColorOrAuto<Color> => ColorOrAuto<ComputedColor> = ColorOrAuto::Auto,
            parse ColorOrAuto::parse, compute |v, cx, _| v.compute(cx);
        ColorScheme, "color-scheme", color_scheme: ColorSchemeValue => ColorSchemeValue = ColorSchemeValue::default(),
            parse ColorSchemeValue::parse, compute same;
        TextShadow, "text-shadow", text_shadow: Vec<Shadow<Length, Color>> => Arc<[ComputedShadow]> = Arc::from([]),
            parse |c| super::values::parse_shadows(c, false),
            compute |v, cx, _| super::values::compute_shadows(v, cx);
        TextUnderlinePosition, "text-underline-position", text_underline_position: TextUnderlinePosition => TextUnderlinePosition = TextUnderlinePosition::Auto,
            parse TextUnderlinePosition::parse, compute same;
        TextUnderlineOffset, "text-underline-offset", text_underline_offset: DecorationLength<LengthPercentage> => DecorationLength<f32> = DecorationLength::Auto,
            parse DecorationLength::parse, compute |v, cx, _| v.compute(cx);
        TextDecorationSkipInk, "text-decoration-skip-ink", text_decoration_skip_ink: TextDecorationSkipInk => TextDecorationSkipInk = TextDecorationSkipInk::Auto,
            parse TextDecorationSkipInk::parse, compute same;
        ImageRendering, "image-rendering", image_rendering: ImageRendering => ImageRendering = ImageRendering::Auto,
            parse ImageRendering::parse, compute same;
        TextRendering, "text-rendering", text_rendering: TextRendering => TextRendering = TextRendering::Auto,
            parse TextRendering::parse, compute same;
        Orphans, "orphans", orphans: i32 => i32 = 2,
            parse super::values::parse_i32, compute |v, _, _| (*v).max(1);
        Widows, "widows", widows: i32 => i32 = 2,
            parse super::values::parse_i32, compute |v, _, _| (*v).max(1);
        ForcedColorAdjust, "forced-color-adjust", forced_color_adjust: ForcedColorAdjust => ForcedColorAdjust = ForcedColorAdjust::Auto,
            parse ForcedColorAdjust::parse, compute same;
    }
    reset {
        Display, "display", display: Display => Display = Display::INLINE,
            parse Display::parse, compute same;
        Position, "position", position: Position => Position = Position::Static,
            parse Position::parse, compute same;
        Top, "top", top: LengthPercentageOrAuto => ComputedLengthPercentageOrAuto = ComputedLengthPercentageOrAuto::Auto,
            parse parse_lpa, compute lpa;
        Right, "right", right: LengthPercentageOrAuto => ComputedLengthPercentageOrAuto = ComputedLengthPercentageOrAuto::Auto,
            parse parse_lpa, compute lpa;
        Bottom, "bottom", bottom: LengthPercentageOrAuto => ComputedLengthPercentageOrAuto = ComputedLengthPercentageOrAuto::Auto,
            parse parse_lpa, compute lpa;
        Left, "left", left: LengthPercentageOrAuto => ComputedLengthPercentageOrAuto = ComputedLengthPercentageOrAuto::Auto,
            parse parse_lpa, compute lpa;
        Float, "float", float: Float => Float = Float::None,
            parse Float::parse, compute same;
        Clear, "clear", clear: Clear => Clear = Clear::None,
            parse Clear::parse, compute same;
        ZIndex, "z-index", z_index: ZIndex => ZIndex = ZIndex::Auto,
            parse ZIndex::parse, compute same;
        Width, "width", width: Size<LengthPercentage> => ComputedSize = Size::Auto,
            parse parse_size, compute size;
        Height, "height", height: Size<LengthPercentage> => ComputedSize = Size::Auto,
            parse parse_size, compute size;
        MinWidth, "min-width", min_width: Size<LengthPercentage> => ComputedSize = Size::Auto,
            parse parse_size, compute size;
        MinHeight, "min-height", min_height: Size<LengthPercentage> => ComputedSize = Size::Auto,
            parse parse_size, compute size;
        MaxWidth, "max-width", max_width: Size<LengthPercentage> => ComputedSize = Size::Auto,
            parse parse_max_size, compute size;
        MaxHeight, "max-height", max_height: Size<LengthPercentage> => ComputedSize = Size::Auto,
            parse parse_max_size, compute size;
        MarginTop, "margin-top", margin_top: LengthPercentageOrAuto => ComputedLengthPercentageOrAuto = ComputedLengthPercentageOrAuto::ZERO,
            parse parse_lpa, compute lpa;
        MarginRight, "margin-right", margin_right: LengthPercentageOrAuto => ComputedLengthPercentageOrAuto = ComputedLengthPercentageOrAuto::ZERO,
            parse parse_lpa, compute lpa;
        MarginBottom, "margin-bottom", margin_bottom: LengthPercentageOrAuto => ComputedLengthPercentageOrAuto = ComputedLengthPercentageOrAuto::ZERO,
            parse parse_lpa, compute lpa;
        MarginLeft, "margin-left", margin_left: LengthPercentageOrAuto => ComputedLengthPercentageOrAuto = ComputedLengthPercentageOrAuto::ZERO,
            parse parse_lpa, compute lpa;
        PaddingTop, "padding-top", padding_top: LengthPercentage => ComputedLengthPercentage = ComputedLengthPercentage::ZERO,
            parse super::values::parse_lp_non_negative, compute lp_non_negative;
        PaddingRight, "padding-right", padding_right: LengthPercentage => ComputedLengthPercentage = ComputedLengthPercentage::ZERO,
            parse super::values::parse_lp_non_negative, compute lp_non_negative;
        PaddingBottom, "padding-bottom", padding_bottom: LengthPercentage => ComputedLengthPercentage = ComputedLengthPercentage::ZERO,
            parse super::values::parse_lp_non_negative, compute lp_non_negative;
        PaddingLeft, "padding-left", padding_left: LengthPercentage => ComputedLengthPercentage = ComputedLengthPercentage::ZERO,
            parse super::values::parse_lp_non_negative, compute lp_non_negative;
        BorderTopWidth, "border-top-width", border_top_width: BorderWidth => f32 = 3.0,
            parse BorderWidth::parse, compute border_width;
        BorderRightWidth, "border-right-width", border_right_width: BorderWidth => f32 = 3.0,
            parse BorderWidth::parse, compute border_width;
        BorderBottomWidth, "border-bottom-width", border_bottom_width: BorderWidth => f32 = 3.0,
            parse BorderWidth::parse, compute border_width;
        BorderLeftWidth, "border-left-width", border_left_width: BorderWidth => f32 = 3.0,
            parse BorderWidth::parse, compute border_width;
        BorderTopStyle, "border-top-style", border_top_style: BorderStyle => BorderStyle = BorderStyle::None,
            parse BorderStyle::parse, compute same;
        BorderRightStyle, "border-right-style", border_right_style: BorderStyle => BorderStyle = BorderStyle::None,
            parse BorderStyle::parse, compute same;
        BorderBottomStyle, "border-bottom-style", border_bottom_style: BorderStyle => BorderStyle = BorderStyle::None,
            parse BorderStyle::parse, compute same;
        BorderLeftStyle, "border-left-style", border_left_style: BorderStyle => BorderStyle = BorderStyle::None,
            parse BorderStyle::parse, compute same;
        BorderTopColor, "border-top-color", border_top_color: Color => ComputedColor = ComputedColor::CurrentColor,
            parse Color::parse, compute color;
        BorderRightColor, "border-right-color", border_right_color: Color => ComputedColor = ComputedColor::CurrentColor,
            parse Color::parse, compute color;
        BorderBottomColor, "border-bottom-color", border_bottom_color: Color => ComputedColor = ComputedColor::CurrentColor,
            parse Color::parse, compute color;
        BorderLeftColor, "border-left-color", border_left_color: Color => ComputedColor = ComputedColor::CurrentColor,
            parse Color::parse, compute color;
        BorderTopLeftRadius, "border-top-left-radius", border_top_left_radius: CornerRadius<LengthPercentage> => CornerRadius<ComputedLengthPercentage> = CornerRadius::default(),
            parse CornerRadius::parse, compute radius;
        BorderTopRightRadius, "border-top-right-radius", border_top_right_radius: CornerRadius<LengthPercentage> => CornerRadius<ComputedLengthPercentage> = CornerRadius::default(),
            parse CornerRadius::parse, compute radius;
        BorderBottomRightRadius, "border-bottom-right-radius", border_bottom_right_radius: CornerRadius<LengthPercentage> => CornerRadius<ComputedLengthPercentage> = CornerRadius::default(),
            parse CornerRadius::parse, compute radius;
        BorderBottomLeftRadius, "border-bottom-left-radius", border_bottom_left_radius: CornerRadius<LengthPercentage> => CornerRadius<ComputedLengthPercentage> = CornerRadius::default(),
            parse CornerRadius::parse, compute radius;
        BoxSizing, "box-sizing", box_sizing: BoxSizing => BoxSizing = BoxSizing::ContentBox,
            parse BoxSizing::parse, compute same;
        OverflowX, "overflow-x", overflow_x: Overflow => Overflow = Overflow::Visible,
            parse Overflow::parse, compute same;
        OverflowY, "overflow-y", overflow_y: Overflow => Overflow = Overflow::Visible,
            parse Overflow::parse, compute same;
        TextOverflow, "text-overflow", text_overflow: TextOverflow => TextOverflow = TextOverflow::Clip,
            parse TextOverflow::parse, compute same;
        Opacity, "opacity", opacity: f32 => f32 = 1.0,
            parse super::values::parse_alpha, compute |v, _, _| v.clamp(0.0, 1.0);
        Transform, "transform", transform: SpecifiedTransform => ComputedTransform = Arc::from([]),
            parse super::values::parse_transform,
            compute |v, cx, _| super::values::compute_transform(v, cx);
        TransformOrigin, "transform-origin", transform_origin: (LengthPercentage, LengthPercentage, Length) => (ComputedLengthPercentage, ComputedLengthPercentage, f32) = (percent(0.5), percent(0.5), 0.0),
            parse super::values::parse_transform_origin,
            compute |v, cx, _| (cx.lp(&v.0, ClampMode::All), cx.lp(&v.1, ClampMode::All), cx.px(&v.2));
        BackgroundColor, "background-color", background_color: Color => ComputedColor = ComputedColor::transparent(),
            parse Color::parse, compute color;
        BackgroundImage, "background-image", background_image: Arc<[SpecifiedImage]> => Arc<[ComputedImage]> = Arc::from([ComputedImage::None]),
            parse |c| super::values::parse_layers(c, SpecifiedImage::parse), compute images;
        BackgroundRepeat, "background-repeat", background_repeat: Arc<[BackgroundRepeat]> => Arc<[BackgroundRepeat]> = Arc::from([BackgroundRepeat::default()]),
            parse |c| super::values::parse_layers(c, super::values::parse_background_repeat), compute same;
        BackgroundPositionX, "background-position-x", background_position_x: Arc<[LengthPercentage]> => Arc<[ComputedLengthPercentage]> = Arc::from([percent(0.0)]),
            parse |c| parse_position_list(c, true), compute lp_list;
        BackgroundPositionY, "background-position-y", background_position_y: Arc<[LengthPercentage]> => Arc<[ComputedLengthPercentage]> = Arc::from([percent(0.0)]),
            parse |c| parse_position_list(c, false), compute lp_list;
        BackgroundSize, "background-size", background_size: Arc<[BackgroundSize<LengthPercentage>]> => Arc<[BackgroundSize<ComputedLengthPercentage>]> = Arc::from([BackgroundSize::default()]),
            parse |c| super::values::parse_layers(c, BackgroundSize::parse),
            compute |v, cx, _| v.iter().map(|s| s.compute(cx)).collect();
        BackgroundAttachment, "background-attachment", background_attachment: Arc<[BackgroundAttachment]> => Arc<[BackgroundAttachment]> = Arc::from([BackgroundAttachment::Scroll]),
            parse |c| super::values::parse_layers(c, BackgroundAttachment::parse), compute same;
        BackgroundClip, "background-clip", background_clip: Arc<[BackgroundBox]> => Arc<[BackgroundBox]> = Arc::from([BackgroundBox::BorderBox]),
            parse |c| super::values::parse_layers(c, BackgroundBox::parse), compute same;
        BackgroundOrigin, "background-origin", background_origin: Arc<[BackgroundBox]> => Arc<[BackgroundBox]> = Arc::from([BackgroundBox::PaddingBox]),
            parse |c| super::values::parse_layers(c, BackgroundBox::parse), compute same;
        OutlineStyle, "outline-style", outline_style: BorderStyle => BorderStyle = BorderStyle::None,
            parse parse_outline_style, compute same;
        OutlineWidth, "outline-width", outline_width: BorderWidth => f32 = 3.0,
            parse BorderWidth::parse, compute border_width;
        OutlineColor, "outline-color", outline_color: Color => ComputedColor = ComputedColor::CurrentColor,
            parse parse_outline_color, compute color;
        OutlineOffset, "outline-offset", outline_offset: Length => f32 = 0.0,
            parse super::values::parse_length, compute |v, cx, _| cx.px(v);
        BoxShadow, "box-shadow", box_shadow: Vec<Shadow<Length, Color>> => Arc<[ComputedShadow]> = Arc::from([]),
            parse |c| super::values::parse_shadows(c, true),
            compute |v, cx, _| super::values::compute_shadows(v, cx);
        FlexDirection, "flex-direction", flex_direction: FlexDirection => FlexDirection = FlexDirection::Row,
            parse FlexDirection::parse, compute same;
        FlexWrap, "flex-wrap", flex_wrap: FlexWrap => FlexWrap = FlexWrap::Nowrap,
            parse FlexWrap::parse_value, compute same;
        FlexLineCount, "flex-line-count", flex_line_count: u32 => u32 = 1,
            parse super::values::parse_positive_integer, compute same;
        FlexGrow, "flex-grow", flex_grow: f32 => f32 = 0.0,
            parse super::values::parse_non_negative_f32, compute same;
        FlexShrink, "flex-shrink", flex_shrink: f32 => f32 = 1.0,
            parse super::values::parse_non_negative_f32, compute same;
        FlexBasis, "flex-basis", flex_basis: FlexBasis<LengthPercentage> => FlexBasis<ComputedLengthPercentage> = FlexBasis::default(),
            parse FlexBasis::parse, compute |v, cx, _| v.compute(cx);
        Order, "order", order: i32 => i32 = 0,
            parse super::values::parse_i32, compute same;
        JustifyContent, "justify-content", justify_content: Alignment => Alignment = initial_alignment(AlignKeyword::Normal),
            parse |c| alignment(CONTENT_KEYWORDS)(c), compute same;
        AlignContent, "align-content", align_content: Alignment => Alignment = initial_alignment(AlignKeyword::Normal),
            parse |c| alignment(CONTENT_KEYWORDS)(c), compute same;
        AlignItems, "align-items", align_items: Alignment => Alignment = initial_alignment(AlignKeyword::Normal),
            parse |c| {
                let value = alignment(ITEMS_KEYWORDS)(c)?;
                if value.keyword == AlignKeyword::Legacy || value.legacy || matches!(value.keyword, AlignKeyword::Left | AlignKeyword::Right) {
                    return Err(c.error("align-items does not take legacy, left or right"));
                }
                Ok(value)
            },
            compute same;
        JustifyItems, "justify-items", justify_items: Alignment => Alignment = initial_alignment(AlignKeyword::Legacy),
            parse |c| alignment(ITEMS_KEYWORDS)(c), compute same;
        AlignSelf, "align-self", align_self: Alignment => Alignment = initial_alignment(AlignKeyword::Auto),
            parse |c| {
                let value = alignment(SELF_KEYWORDS)(c)?;
                if matches!(value.keyword, AlignKeyword::Left | AlignKeyword::Right) {
                    return Err(c.error("align-self does not take left or right"));
                }
                Ok(value)
            },
            compute same;
        JustifySelf, "justify-self", justify_self: Alignment => Alignment = initial_alignment(AlignKeyword::Auto),
            parse |c| alignment(SELF_KEYWORDS)(c), compute same;
        RowGap, "row-gap", row_gap: Gap<LengthPercentage> => Gap<ComputedLengthPercentage> = Gap::Normal,
            parse Gap::parse, compute |v, cx, _| v.compute(cx);
        ColumnGap, "column-gap", column_gap: Gap<LengthPercentage> => Gap<ComputedLengthPercentage> = Gap::Normal,
            parse Gap::parse, compute |v, cx, _| v.compute(cx);
        GridTemplateColumns, "grid-template-columns", grid_template_columns: GridTemplate<LengthPercentage> => GridTemplate<ComputedLengthPercentage> = GridTemplate::None,
            parse GridTemplate::parse, compute grid_template;
        GridTemplateRows, "grid-template-rows", grid_template_rows: GridTemplate<LengthPercentage> => GridTemplate<ComputedLengthPercentage> = GridTemplate::None,
            parse GridTemplate::parse, compute grid_template;
        GridTemplateAreas, "grid-template-areas", grid_template_areas: GridTemplateAreas => GridTemplateAreas = GridTemplateAreas::default(),
            parse GridTemplateAreas::parse, compute same;
        GridAutoColumns, "grid-auto-columns", grid_auto_columns: Arc<[TrackSize<LengthPercentage>]> => Arc<[TrackSize<ComputedLengthPercentage>]> = Arc::from([TrackSize::Breadth(TrackBreadth::Auto)]),
            parse parse_track_list, compute tracks;
        GridAutoRows, "grid-auto-rows", grid_auto_rows: Arc<[TrackSize<LengthPercentage>]> => Arc<[TrackSize<ComputedLengthPercentage>]> = Arc::from([TrackSize::Breadth(TrackBreadth::Auto)]),
            parse parse_track_list, compute tracks;
        GridAutoFlow, "grid-auto-flow", grid_auto_flow: GridAutoFlow => GridAutoFlow = GridAutoFlow::default(),
            parse GridAutoFlow::parse, compute same;
        GridRowStart, "grid-row-start", grid_row_start: GridLine => GridLine = GridLine::auto(),
            parse GridLine::parse, compute same;
        GridRowEnd, "grid-row-end", grid_row_end: GridLine => GridLine = GridLine::auto(),
            parse GridLine::parse, compute same;
        GridColumnStart, "grid-column-start", grid_column_start: GridLine => GridLine = GridLine::auto(),
            parse GridLine::parse, compute same;
        GridColumnEnd, "grid-column-end", grid_column_end: GridLine => GridLine = GridLine::auto(),
            parse GridLine::parse, compute same;
        TableLayout, "table-layout", table_layout: TableLayout => TableLayout = TableLayout::Auto,
            parse TableLayout::parse, compute same;
        VerticalAlign, "vertical-align", vertical_align: VerticalAlign<LengthPercentage> => VerticalAlign<f32> = VerticalAlign::Baseline,
            parse VerticalAlign::parse,
            compute |v, cx, _| v.compute(cx, super::f64_to_f32(cx.length.font.line_height));
        Content, "content", content: Content => Content = Content::Normal,
            parse Content::parse, compute same;
        CounterReset, "counter-reset", counter_reset: Counters => Counters = Counters::default(),
            parse |c| Counters::parse(c, 0), compute same;
        CounterIncrement, "counter-increment", counter_increment: Counters => Counters = Counters::default(),
            parse |c| Counters::parse(c, 1), compute same;
        CounterSet, "counter-set", counter_set: Counters => Counters = Counters::default(),
            parse |c| Counters::parse(c, 0), compute same;
        TextDecorationLine, "text-decoration-line", text_decoration_line: TextDecorationLine => TextDecorationLine = TextDecorationLine::NONE,
            parse TextDecorationLine::parse, compute same;
        TextDecorationStyle, "text-decoration-style", text_decoration_style: TextDecorationStyle => TextDecorationStyle = TextDecorationStyle::Solid,
            parse TextDecorationStyle::parse, compute same;
        TextDecorationColor, "text-decoration-color", text_decoration_color: Color => ComputedColor = ComputedColor::CurrentColor,
            parse Color::parse, compute color;
        TextDecorationThickness, "text-decoration-thickness", text_decoration_thickness: DecorationLength<LengthPercentage> => DecorationLength<f32> = DecorationLength::Auto,
            parse DecorationLength::parse, compute |v, cx, _| v.compute(cx);
        Isolation, "isolation", isolation: Isolation => Isolation = Isolation::Auto,
            parse Isolation::parse, compute same;
        MixBlendMode, "mix-blend-mode", mix_blend_mode: MixBlendMode => MixBlendMode = MixBlendMode::Normal,
            parse MixBlendMode::parse, compute same;
        Contain, "contain", contain: Contain => Contain = Contain::default(),
            parse Contain::parse, compute same;
        ContainerType, "container-type", container_type: ContainerType => ContainerType = ContainerType::Normal,
            parse ContainerType::parse, compute same;
        ContainerName, "container-name", container_name: ContainerName => ContainerName = ContainerName::default(),
            parse ContainerName::parse, compute same;
        ContentVisibility, "content-visibility", content_visibility: ContentVisibility => ContentVisibility = ContentVisibility::Visible,
            parse ContentVisibility::parse, compute same;
        ContainIntrinsicWidth, "contain-intrinsic-width", contain_intrinsic_width: ContainIntrinsic<Length> => ContainIntrinsic<f32> = ContainIntrinsic { auto: false, length: None },
            parse ContainIntrinsic::parse, compute |v, cx, _| v.compute(cx);
        ContainIntrinsicHeight, "contain-intrinsic-height", contain_intrinsic_height: ContainIntrinsic<Length> => ContainIntrinsic<f32> = ContainIntrinsic { auto: false, length: None },
            parse ContainIntrinsic::parse, compute |v, cx, _| v.compute(cx);
        AspectRatio, "aspect-ratio", aspect_ratio: AspectRatio => AspectRatio = AspectRatio { auto: true, ratio: None },
            parse AspectRatio::parse, compute same;
        ObjectFit, "object-fit", object_fit: ObjectFit => ObjectFit = ObjectFit::Fill,
            parse ObjectFit::parse, compute same;
        ObjectPosition, "object-position", object_position: (LengthPercentage, LengthPercentage) => (ComputedLengthPercentage, ComputedLengthPercentage) = (percent(0.5), percent(0.5)),
            parse super::values::parse_position,
            compute |v, cx, _| (cx.lp(&v.0, ClampMode::All), cx.lp(&v.1, ClampMode::All));
        Resize, "resize", resize: Resize => Resize = Resize::None,
            parse Resize::parse, compute same;
        Appearance, "appearance", appearance: Appearance => Appearance = Appearance::None,
            parse Appearance::parse, compute same;
        UserSelect, "user-select", user_select: UserSelect => UserSelect = UserSelect::Auto,
            parse UserSelect::parse, compute same;
        UnicodeBidi, "unicode-bidi", unicode_bidi: UnicodeBidi => UnicodeBidi = UnicodeBidi::Normal,
            parse UnicodeBidi::parse, compute same;
        ColumnCount, "column-count", column_count: Option<u32> => Option<u32> = None,
            parse super::values::parse_auto_or_positive_integer, compute same;
        ColumnWidth, "column-width", column_width: Option<Length> => Option<f32> = None,
            parse super::values::parse_auto_or_length,
            compute |v, cx, _| v.as_ref().map(|l| cx.px_non_negative(l));
        ColumnRuleStyle, "column-rule-style", column_rule_style: BorderStyle => BorderStyle = BorderStyle::None,
            parse BorderStyle::parse, compute same;
        ColumnRuleWidth, "column-rule-width", column_rule_width: BorderWidth => f32 = 3.0,
            parse BorderWidth::parse, compute border_width;
        ColumnRuleColor, "column-rule-color", column_rule_color: Color => ComputedColor = ComputedColor::CurrentColor,
            parse Color::parse, compute color;
        ColumnSpan, "column-span", column_span: ColumnSpan => ColumnSpan = ColumnSpan::None,
            parse ColumnSpan::parse, compute same;
        ColumnFill, "column-fill", column_fill: ColumnFill => ColumnFill = ColumnFill::Balance,
            parse ColumnFill::parse, compute same;
        BreakBefore, "break-before", break_before: BreakBetween => BreakBetween = BreakBetween::Auto,
            parse BreakBetween::parse, compute same;
        BreakAfter, "break-after", break_after: BreakBetween => BreakBetween = BreakBetween::Auto,
            parse BreakBetween::parse, compute same;
        BreakInside, "break-inside", break_inside: BreakInside => BreakInside = BreakInside::Auto,
            parse BreakInside::parse, compute same;
        BoxDecorationBreak, "box-decoration-break", box_decoration_break: BoxDecorationBreak => BoxDecorationBreak = BoxDecorationBreak::Slice,
            parse BoxDecorationBreak::parse, compute same;
        Page, "page", page: PageName => PageName = PageName::default(),
            parse PageName::parse, compute same;
        ScrollBehavior, "scroll-behavior", scroll_behavior: ScrollBehavior => ScrollBehavior = ScrollBehavior::Auto,
            parse ScrollBehavior::parse, compute same;
        ScrollbarWidth, "scrollbar-width", scrollbar_width: ScrollbarWidth => ScrollbarWidth = ScrollbarWidth::Auto,
            parse ScrollbarWidth::parse, compute same;
    }
    logical {
        MarginBlockStart, "margin-block-start", BlockStart [MarginTop, MarginRight, MarginBottom, MarginLeft]
            : LengthPercentageOrAuto, parse parse_lpa;
        MarginBlockEnd, "margin-block-end", BlockEnd [MarginTop, MarginRight, MarginBottom, MarginLeft]
            : LengthPercentageOrAuto, parse parse_lpa;
        MarginInlineStart, "margin-inline-start", InlineStart [MarginTop, MarginRight, MarginBottom, MarginLeft]
            : LengthPercentageOrAuto, parse parse_lpa;
        MarginInlineEnd, "margin-inline-end", InlineEnd [MarginTop, MarginRight, MarginBottom, MarginLeft]
            : LengthPercentageOrAuto, parse parse_lpa;
        PaddingBlockStart, "padding-block-start", BlockStart [PaddingTop, PaddingRight, PaddingBottom, PaddingLeft]
            : LengthPercentage, parse super::values::parse_lp_non_negative;
        PaddingBlockEnd, "padding-block-end", BlockEnd [PaddingTop, PaddingRight, PaddingBottom, PaddingLeft]
            : LengthPercentage, parse super::values::parse_lp_non_negative;
        PaddingInlineStart, "padding-inline-start", InlineStart [PaddingTop, PaddingRight, PaddingBottom, PaddingLeft]
            : LengthPercentage, parse super::values::parse_lp_non_negative;
        PaddingInlineEnd, "padding-inline-end", InlineEnd [PaddingTop, PaddingRight, PaddingBottom, PaddingLeft]
            : LengthPercentage, parse super::values::parse_lp_non_negative;
        InsetBlockStart, "inset-block-start", BlockStart [Top, Right, Bottom, Left]
            : LengthPercentageOrAuto, parse parse_lpa;
        InsetBlockEnd, "inset-block-end", BlockEnd [Top, Right, Bottom, Left]
            : LengthPercentageOrAuto, parse parse_lpa;
        InsetInlineStart, "inset-inline-start", InlineStart [Top, Right, Bottom, Left]
            : LengthPercentageOrAuto, parse parse_lpa;
        InsetInlineEnd, "inset-inline-end", InlineEnd [Top, Right, Bottom, Left]
            : LengthPercentageOrAuto, parse parse_lpa;
        BorderBlockStartWidth, "border-block-start-width", BlockStart [BorderTopWidth, BorderRightWidth, BorderBottomWidth, BorderLeftWidth]
            : BorderWidth, parse BorderWidth::parse;
        BorderBlockEndWidth, "border-block-end-width", BlockEnd [BorderTopWidth, BorderRightWidth, BorderBottomWidth, BorderLeftWidth]
            : BorderWidth, parse BorderWidth::parse;
        BorderInlineStartWidth, "border-inline-start-width", InlineStart [BorderTopWidth, BorderRightWidth, BorderBottomWidth, BorderLeftWidth]
            : BorderWidth, parse BorderWidth::parse;
        BorderInlineEndWidth, "border-inline-end-width", InlineEnd [BorderTopWidth, BorderRightWidth, BorderBottomWidth, BorderLeftWidth]
            : BorderWidth, parse BorderWidth::parse;
        BorderBlockStartStyle, "border-block-start-style", BlockStart [BorderTopStyle, BorderRightStyle, BorderBottomStyle, BorderLeftStyle]
            : BorderStyle, parse BorderStyle::parse;
        BorderBlockEndStyle, "border-block-end-style", BlockEnd [BorderTopStyle, BorderRightStyle, BorderBottomStyle, BorderLeftStyle]
            : BorderStyle, parse BorderStyle::parse;
        BorderInlineStartStyle, "border-inline-start-style", InlineStart [BorderTopStyle, BorderRightStyle, BorderBottomStyle, BorderLeftStyle]
            : BorderStyle, parse BorderStyle::parse;
        BorderInlineEndStyle, "border-inline-end-style", InlineEnd [BorderTopStyle, BorderRightStyle, BorderBottomStyle, BorderLeftStyle]
            : BorderStyle, parse BorderStyle::parse;
        BorderBlockStartColor, "border-block-start-color", BlockStart [BorderTopColor, BorderRightColor, BorderBottomColor, BorderLeftColor]
            : Color, parse Color::parse;
        BorderBlockEndColor, "border-block-end-color", BlockEnd [BorderTopColor, BorderRightColor, BorderBottomColor, BorderLeftColor]
            : Color, parse Color::parse;
        BorderInlineStartColor, "border-inline-start-color", InlineStart [BorderTopColor, BorderRightColor, BorderBottomColor, BorderLeftColor]
            : Color, parse Color::parse;
        BorderInlineEndColor, "border-inline-end-color", InlineEnd [BorderTopColor, BorderRightColor, BorderBottomColor, BorderLeftColor]
            : Color, parse Color::parse;
        InlineSize, "inline-size", InlineAxis [Width, Height, Width, Height]
            : Size<LengthPercentage>, parse parse_size;
        BlockSize, "block-size", BlockAxis [Width, Height, Width, Height]
            : Size<LengthPercentage>, parse parse_size;
        MinInlineSize, "min-inline-size", InlineAxis [MinWidth, MinHeight, MinWidth, MinHeight]
            : Size<LengthPercentage>, parse parse_size;
        MinBlockSize, "min-block-size", BlockAxis [MinWidth, MinHeight, MinWidth, MinHeight]
            : Size<LengthPercentage>, parse parse_size;
        MaxInlineSize, "max-inline-size", InlineAxis [MaxWidth, MaxHeight, MaxWidth, MaxHeight]
            : Size<LengthPercentage>, parse parse_max_size;
        MaxBlockSize, "max-block-size", BlockAxis [MaxWidth, MaxHeight, MaxWidth, MaxHeight]
            : Size<LengthPercentage>, parse parse_max_size;
        BorderStartStartRadius, "border-start-start-radius", StartStart [BorderTopLeftRadius, BorderTopRightRadius, BorderBottomRightRadius, BorderBottomLeftRadius]
            : CornerRadius<LengthPercentage>, parse CornerRadius::parse;
        BorderStartEndRadius, "border-start-end-radius", StartEnd [BorderTopLeftRadius, BorderTopRightRadius, BorderBottomRightRadius, BorderBottomLeftRadius]
            : CornerRadius<LengthPercentage>, parse CornerRadius::parse;
        BorderEndStartRadius, "border-end-start-radius", EndStart [BorderTopLeftRadius, BorderTopRightRadius, BorderBottomRightRadius, BorderBottomLeftRadius]
            : CornerRadius<LengthPercentage>, parse CornerRadius::parse;
        BorderEndEndRadius, "border-end-end-radius", EndEnd [BorderTopLeftRadius, BorderTopRightRadius, BorderBottomRightRadius, BorderBottomLeftRadius]
            : CornerRadius<LengthPercentage>, parse CornerRadius::parse;
    }
}

/// Property name aliases (legacy and vendor-prefixed names) and their standard longhands.
#[must_use]
pub fn longhand_alias(name: &str) -> Option<LonghandId> {
    Some(match name {
        "word-wrap" => LonghandId::OverflowWrap,
        "font-width" => LonghandId::FontStretch,
        "grid-row-gap" => LonghandId::RowGap,
        "grid-column-gap" => LonghandId::ColumnGap,
        "-webkit-box-sizing" => LonghandId::BoxSizing,
        "-webkit-user-select" | "-moz-user-select" => LonghandId::UserSelect,
        "-webkit-appearance" | "-moz-appearance" => LonghandId::Appearance,
        "-webkit-transform" => LonghandId::Transform,
        "-webkit-transform-origin" => LonghandId::TransformOrigin,
        "-webkit-box-shadow" => LonghandId::BoxShadow,
        "-webkit-hyphens" => LonghandId::Hyphens,
        "-webkit-text-decoration-line" => LonghandId::TextDecorationLine,
        "-webkit-text-decoration-color" => LonghandId::TextDecorationColor,
        "-webkit-text-decoration-style" => LonghandId::TextDecorationStyle,
        "-webkit-flex-direction" => LonghandId::FlexDirection,
        "-webkit-flex-wrap" => LonghandId::FlexWrap,
        "-webkit-flex-grow" => LonghandId::FlexGrow,
        "-webkit-flex-shrink" => LonghandId::FlexShrink,
        "-webkit-flex-basis" => LonghandId::FlexBasis,
        "-webkit-order" => LonghandId::Order,
        "-webkit-justify-content" => LonghandId::JustifyContent,
        "-webkit-align-items" => LonghandId::AlignItems,
        "-webkit-align-self" => LonghandId::AlignSelf,
        "-webkit-align-content" => LonghandId::AlignContent,
        _ => return None,
    })
}
