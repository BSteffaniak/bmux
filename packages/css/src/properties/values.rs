//! Structured property values: specified forms, parsing, and computed forms.

use std::sync::Arc;

use crate::syntax::{ComponentValue, Cursor, ParseError, ParseResult, Token};
use crate::values::calc::{CalcNode, Leaf};
use crate::values::color::Color;
use crate::values::length::{
    ClampMode, ComputedLengthPercentage, Length, LengthOptions, LengthPercentage,
};
use crate::values::numeric::{
    NumberOrPercentage, parse_angle, parse_integer, parse_non_negative_number, parse_number,
    parse_number_or_percentage, parse_percentage,
};

use super::context::{ComputeContext, ComputedColor};

const NON_NEGATIVE: LengthOptions = LengthOptions { non_negative: true };
const ANY: LengthOptions = LengthOptions {
    non_negative: false,
};

/// Parses a `<length-percentage>` allowing negatives.
///
/// # Errors
///
/// Fails when the next value is not a length-percentage.
pub fn parse_lp(cursor: &mut Cursor<'_>) -> ParseResult<LengthPercentage> {
    LengthPercentage::parse(cursor, ANY)
}

/// Parses a non-negative `<length-percentage>`.
///
/// # Errors
///
/// Fails when the next value is not a non-negative length-percentage.
pub fn parse_lp_non_negative(cursor: &mut Cursor<'_>) -> ParseResult<LengthPercentage> {
    LengthPercentage::parse(cursor, NON_NEGATIVE)
}

/// Parses a `<length>` allowing negatives.
///
/// # Errors
///
/// Fails when the next value is not a length.
pub fn parse_length(cursor: &mut Cursor<'_>) -> ParseResult<Length> {
    Length::parse(cursor, ANY)
}

/// Parses a non-negative `<length>`.
///
/// # Errors
///
/// Fails when the next value is not a non-negative length.
pub fn parse_length_non_negative(cursor: &mut Cursor<'_>) -> ParseResult<Length> {
    Length::parse(cursor, NON_NEGATIVE)
}

// --- Display ---

/// The outer display type.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum DisplayOutside {
    /// `block`.
    Block,
    /// `inline`.
    Inline,
    /// `run-in`.
    RunIn,
}

/// The inner display type.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum DisplayInside {
    /// `flow`.
    Flow,
    /// `flow-root`.
    FlowRoot,
    /// `table`.
    Table,
    /// `flex`.
    Flex,
    /// `grid`.
    Grid,
    /// `ruby`.
    Ruby,
    /// `math`.
    Math,
}

/// An internal (layout-specific) display type.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum DisplayInternal {
    /// `table-row-group`.
    TableRowGroup,
    /// `table-header-group`.
    TableHeaderGroup,
    /// `table-footer-group`.
    TableFooterGroup,
    /// `table-row`.
    TableRow,
    /// `table-cell`.
    TableCell,
    /// `table-column-group`.
    TableColumnGroup,
    /// `table-column`.
    TableColumn,
    /// `table-caption`.
    TableCaption,
    /// `ruby-base`.
    RubyBase,
    /// `ruby-text`.
    RubyText,
    /// `ruby-base-container`.
    RubyBaseContainer,
    /// `ruby-text-container`.
    RubyTextContainer,
}

/// `display`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Display {
    /// `none`.
    None,
    /// `contents`.
    Contents,
    /// An outer and inner type, optionally a list item.
    Normal {
        /// Outer type.
        outside: DisplayOutside,
        /// Inner type.
        inside: DisplayInside,
        /// Whether it generates a `::marker`.
        list_item: bool,
    },
    /// An internal table or ruby type.
    Internal(DisplayInternal),
}

impl Default for Display {
    fn default() -> Self {
        Self::INLINE
    }
}

impl Display {
    /// `inline`.
    pub const INLINE: Self = Self::Normal {
        outside: DisplayOutside::Inline,
        inside: DisplayInside::Flow,
        list_item: false,
    };
    /// `block`.
    pub const BLOCK: Self = Self::Normal {
        outside: DisplayOutside::Block,
        inside: DisplayInside::Flow,
        list_item: false,
    };

    /// Whether the element generates no box.
    #[must_use]
    pub const fn is_none(self) -> bool {
        matches!(self, Self::None)
    }

    /// The outer type, for normal displays.
    #[must_use]
    pub const fn outside(self) -> Option<DisplayOutside> {
        match self {
            Self::Normal { outside, .. } => Some(outside),
            _ => None,
        }
    }

    /// The inner type, for normal displays.
    #[must_use]
    pub const fn inside(self) -> Option<DisplayInside> {
        match self {
            Self::Normal { inside, .. } => Some(inside),
            _ => None,
        }
    }

    /// Whether the box is inline-level.
    #[must_use]
    pub const fn is_inline_level(self) -> bool {
        matches!(
            self,
            Self::Normal {
                outside: DisplayOutside::Inline,
                ..
            }
        )
    }

    /// Whether this is a list item.
    #[must_use]
    pub const fn is_list_item(self) -> bool {
        matches!(
            self,
            Self::Normal {
                list_item: true,
                ..
            }
        )
    }

    /// Whether children are flex items.
    #[must_use]
    pub const fn is_flex_container(self) -> bool {
        matches!(
            self,
            Self::Normal {
                inside: DisplayInside::Flex,
                ..
            }
        )
    }

    /// Whether children are grid items.
    #[must_use]
    pub const fn is_grid_container(self) -> bool {
        matches!(
            self,
            Self::Normal {
                inside: DisplayInside::Grid,
                ..
            }
        )
    }

    /// The blockified display (CSS Display, section 2.7).
    #[must_use]
    pub const fn blockify(self) -> Self {
        match self {
            Self::Normal {
                inside, list_item, ..
            } => Self::Normal {
                outside: DisplayOutside::Block,
                inside,
                list_item,
            },
            Self::Internal(_) => Self::BLOCK,
            other => other,
        }
    }

    /// Parses `display`.
    ///
    /// # Errors
    ///
    /// Fails on invalid display syntax.
    #[allow(clippy::too_many_lines)]
    // One arm per display keyword form.
    pub fn parse(cursor: &mut Cursor<'_>) -> ParseResult<Self> {
        cursor.try_parse(|cursor| {
            let first = cursor.expect_ident()?.to_ascii_lowercase();
            let legacy = match first.as_str() {
                "none" => Some(Self::None),
                "contents" => Some(Self::Contents),
                "inline-block" => Some(Self::Normal {
                    outside: DisplayOutside::Inline,
                    inside: DisplayInside::FlowRoot,
                    list_item: false,
                }),
                "inline-table" => Some(Self::Normal {
                    outside: DisplayOutside::Inline,
                    inside: DisplayInside::Table,
                    list_item: false,
                }),
                "inline-flex" | "-webkit-inline-box" | "-webkit-inline-flex" => {
                    Some(Self::Normal {
                        outside: DisplayOutside::Inline,
                        inside: DisplayInside::Flex,
                        list_item: false,
                    })
                }
                "-webkit-box" | "-webkit-flex" => Some(Self::Normal {
                    outside: DisplayOutside::Block,
                    inside: DisplayInside::Flex,
                    list_item: false,
                }),
                "inline-grid" => Some(Self::Normal {
                    outside: DisplayOutside::Inline,
                    inside: DisplayInside::Grid,
                    list_item: false,
                }),
                "table-row-group" => Some(Self::Internal(DisplayInternal::TableRowGroup)),
                "table-header-group" => Some(Self::Internal(DisplayInternal::TableHeaderGroup)),
                "table-footer-group" => Some(Self::Internal(DisplayInternal::TableFooterGroup)),
                "table-row" => Some(Self::Internal(DisplayInternal::TableRow)),
                "table-cell" => Some(Self::Internal(DisplayInternal::TableCell)),
                "table-column-group" => Some(Self::Internal(DisplayInternal::TableColumnGroup)),
                "table-column" => Some(Self::Internal(DisplayInternal::TableColumn)),
                "table-caption" => Some(Self::Internal(DisplayInternal::TableCaption)),
                "ruby-base" => Some(Self::Internal(DisplayInternal::RubyBase)),
                "ruby-text" => Some(Self::Internal(DisplayInternal::RubyText)),
                "ruby-base-container" => Some(Self::Internal(DisplayInternal::RubyBaseContainer)),
                "ruby-text-container" => Some(Self::Internal(DisplayInternal::RubyTextContainer)),
                _ => None,
            };
            if let Some(display) = legacy {
                return Ok(display);
            }
            // Multi-keyword syntax: [outside || inside] or [outside? && flow-type? && list-item].
            let mut outside = None;
            let mut inside = None;
            let mut list_item = false;
            let mut words = vec![first];
            while let Ok(word) = cursor.expect_ident() {
                words.push(word.to_ascii_lowercase());
                if words.len() > 3 {
                    return Err(cursor.error("too many display keywords"));
                }
            }
            for word in &words {
                match word.as_str() {
                    "block" | "inline" | "run-in" if outside.is_none() => {
                        outside = Some(match word.as_str() {
                            "block" => DisplayOutside::Block,
                            "inline" => DisplayOutside::Inline,
                            _ => DisplayOutside::RunIn,
                        });
                    }
                    "flow" | "flow-root" | "table" | "flex" | "grid" | "ruby" | "math"
                        if inside.is_none() =>
                    {
                        inside = Some(match word.as_str() {
                            "flow" => DisplayInside::Flow,
                            "flow-root" => DisplayInside::FlowRoot,
                            "table" => DisplayInside::Table,
                            "flex" => DisplayInside::Flex,
                            "grid" => DisplayInside::Grid,
                            "ruby" => DisplayInside::Ruby,
                            _ => DisplayInside::Math,
                        });
                    }
                    "list-item" if !list_item => list_item = true,
                    _ => return Err(cursor.error("invalid display keyword")),
                }
            }
            if list_item
                && !matches!(
                    inside,
                    None | Some(DisplayInside::Flow | DisplayInside::FlowRoot)
                )
            {
                return Err(cursor.error("list-item needs a flow inner type"));
            }
            let inside = inside.unwrap_or(DisplayInside::Flow);
            let outside = outside.unwrap_or(if inside == DisplayInside::Ruby {
                DisplayOutside::Inline
            } else {
                DisplayOutside::Block
            });
            Ok(Self::Normal {
                outside,
                inside,
                list_item,
            })
        })
    }
}

// --- Sizes ---

/// `<length-percentage> | auto`.
#[derive(Debug, Clone, PartialEq)]
pub enum LengthPercentageOrAuto {
    /// `auto`.
    Auto,
    /// A length-percentage.
    LengthPercentage(LengthPercentage),
}

/// Computed `<length-percentage> | auto`.
#[derive(Debug, Clone, PartialEq, Default)]
pub enum ComputedLengthPercentageOrAuto {
    /// `auto`.
    #[default]
    Auto,
    /// A length-percentage.
    LengthPercentage(ComputedLengthPercentage),
}

impl ComputedLengthPercentageOrAuto {
    /// Zero.
    pub const ZERO: Self = Self::LengthPercentage(ComputedLengthPercentage::ZERO);

    /// Resolves against a basis, `None` for `auto`.
    #[must_use]
    pub fn resolve(&self, basis: f32) -> Option<f32> {
        match self {
            Self::Auto => None,
            Self::LengthPercentage(lp) => Some(lp.resolve(basis)),
        }
    }

    /// Whether this is `auto`.
    #[must_use]
    pub const fn is_auto(&self) -> bool {
        matches!(self, Self::Auto)
    }
}

impl LengthPercentageOrAuto {
    /// Parses, rejecting negatives when `non_negative`.
    ///
    /// # Errors
    ///
    /// Fails on invalid input.
    pub fn parse(cursor: &mut Cursor<'_>, non_negative: bool) -> ParseResult<Self> {
        if cursor.expect_ident_matching("auto").is_ok() {
            return Ok(Self::Auto);
        }
        let options = if non_negative { NON_NEGATIVE } else { ANY };
        LengthPercentage::parse(cursor, options).map(Self::LengthPercentage)
    }

    /// Computes.
    #[must_use]
    pub fn compute(
        &self,
        cx: &ComputeContext<'_>,
        clamp: ClampMode,
    ) -> ComputedLengthPercentageOrAuto {
        match self {
            Self::Auto => ComputedLengthPercentageOrAuto::Auto,
            Self::LengthPercentage(lp) => {
                ComputedLengthPercentageOrAuto::LengthPercentage(cx.lp(lp, clamp))
            }
        }
    }
}

/// A box size (`width`, `min-width`, `max-width`, ...).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum Size<L> {
    /// `auto` (or `none` for max sizes).
    #[default]
    Auto,
    /// A length-percentage.
    LengthPercentage(L),
    /// `min-content`.
    MinContent,
    /// `max-content`.
    MaxContent,
    /// `fit-content` or `fit-content(<length-percentage>)`.
    FitContent(Option<L>),
    /// `stretch` (also `-webkit-fill-available`).
    Stretch,
}

/// A computed box size.
pub type ComputedSize = Size<ComputedLengthPercentage>;

impl Size<LengthPercentage> {
    /// Parses a size; `none_keyword` selects `none` (max sizes) instead of `auto`.
    ///
    /// # Errors
    ///
    /// Fails on invalid input.
    pub fn parse(cursor: &mut Cursor<'_>, none_keyword: bool) -> ParseResult<Self> {
        if let Ok(value) = LengthPercentage::parse(cursor, NON_NEGATIVE) {
            return Ok(Self::LengthPercentage(value));
        }
        if let Ok(function) = cursor.try_parse(|c| {
            c.parse_function("fit-content", |inner| {
                LengthPercentage::parse(inner, NON_NEGATIVE)
            })
        }) {
            return Ok(Self::FitContent(Some(function)));
        }
        cursor.try_parse(|cursor| {
            let ident = cursor.expect_ident()?.to_ascii_lowercase();
            Ok(match ident.as_str() {
                "auto" if !none_keyword => Self::Auto,
                "none" if none_keyword => Self::Auto,
                "min-content" | "-webkit-min-content" => Self::MinContent,
                "max-content" | "-webkit-max-content" => Self::MaxContent,
                "fit-content" | "-webkit-fit-content" | "-moz-fit-content" => {
                    Self::FitContent(None)
                }
                "stretch" | "-webkit-fill-available" | "-moz-available" => Self::Stretch,
                _ => return Err(cursor.error("invalid size")),
            })
        })
    }

    /// Computes.
    #[must_use]
    pub fn compute(&self, cx: &ComputeContext<'_>) -> ComputedSize {
        match self {
            Self::Auto => Size::Auto,
            Self::LengthPercentage(lp) => Size::LengthPercentage(cx.lp(lp, ClampMode::NonNegative)),
            Self::MinContent => Size::MinContent,
            Self::MaxContent => Size::MaxContent,
            Self::FitContent(lp) => {
                Size::FitContent(lp.as_ref().map(|lp| cx.lp(lp, ClampMode::NonNegative)))
            }
            Self::Stretch => Size::Stretch,
        }
    }
}

// --- Fonts ---

/// A generic font family.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum GenericFamily {
    /// `serif`.
    Serif,
    /// `sans-serif`.
    SansSerif,
    /// `monospace`.
    Monospace,
    /// `cursive`.
    Cursive,
    /// `fantasy`.
    Fantasy,
    /// `system-ui`.
    SystemUi,
    /// `ui-serif`.
    UiSerif,
    /// `ui-sans-serif`.
    UiSansSerif,
    /// `ui-monospace`.
    UiMonospace,
    /// `ui-rounded`.
    UiRounded,
    /// `math`.
    Math,
    /// `emoji`.
    Emoji,
    /// `fangsong`.
    Fangsong,
}

/// One entry of `font-family`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum FontFamily {
    /// A named family.
    Named(Arc<str>),
    /// A generic family.
    Generic(GenericFamily),
}

/// `font-family`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct FontFamilyList(pub Arc<[FontFamily]>);

impl Default for FontFamilyList {
    fn default() -> Self {
        Self(Arc::from([FontFamily::Generic(GenericFamily::Serif)]))
    }
}

impl FontFamilyList {
    /// Whether the first generic family in the list is `monospace`-like.
    #[must_use]
    pub fn is_monospace(&self) -> bool {
        self.0.iter().any(|family| {
            matches!(
                family,
                FontFamily::Generic(GenericFamily::Monospace | GenericFamily::UiMonospace)
            )
        })
    }

    /// Parses `font-family`.
    ///
    /// # Errors
    ///
    /// Fails on invalid family names.
    pub fn parse(cursor: &mut Cursor<'_>) -> ParseResult<Self> {
        let families = cursor.parse_comma_separated(|cursor| {
            if let Ok(name) = cursor.expect_string() {
                return Ok(FontFamily::Named(Arc::from(name)));
            }
            let mut words = Vec::new();
            while let Ok(word) = cursor.expect_ident() {
                words.push(word.to_string());
            }
            if words.is_empty() {
                return Err(cursor.error("expected a font family"));
            }
            if words.len() == 1 {
                let generic = match words[0].to_ascii_lowercase().as_str() {
                    "serif" => Some(GenericFamily::Serif),
                    "sans-serif" => Some(GenericFamily::SansSerif),
                    "monospace" => Some(GenericFamily::Monospace),
                    "cursive" => Some(GenericFamily::Cursive),
                    "fantasy" => Some(GenericFamily::Fantasy),
                    "system-ui" | "-apple-system" | "blinkmacsystemfont" => {
                        Some(GenericFamily::SystemUi)
                    }
                    "ui-serif" => Some(GenericFamily::UiSerif),
                    "ui-sans-serif" => Some(GenericFamily::UiSansSerif),
                    "ui-monospace" => Some(GenericFamily::UiMonospace),
                    "ui-rounded" => Some(GenericFamily::UiRounded),
                    "math" => Some(GenericFamily::Math),
                    "emoji" => Some(GenericFamily::Emoji),
                    "fangsong" => Some(GenericFamily::Fangsong),
                    "initial" | "inherit" | "unset" | "default" | "revert" | "revert-layer" => {
                        return Err(cursor.error("reserved family name"));
                    }
                    _ => None,
                };
                if let Some(generic) = generic {
                    return Ok(FontFamily::Generic(generic));
                }
            }
            Ok(FontFamily::Named(Arc::from(words.join(" ").as_str())))
        })?;
        Ok(Self(families.into()))
    }
}

/// Specified `font-size`.
#[derive(Debug, Clone, PartialEq)]
pub enum FontSize {
    /// An absolute-size keyword, as a scale of `medium`.
    Keyword(f32),
    /// `larger`.
    Larger,
    /// `smaller`.
    Smaller,
    /// A length-percentage (relative to the parent's font size).
    LengthPercentage(LengthPercentage),
}

impl FontSize {
    /// Parses `font-size`.
    ///
    /// # Errors
    ///
    /// Fails on invalid input.
    pub fn parse(cursor: &mut Cursor<'_>) -> ParseResult<Self> {
        if let Ok(value) = LengthPercentage::parse(cursor, NON_NEGATIVE) {
            return Ok(Self::LengthPercentage(value));
        }
        cursor.try_parse(|cursor| {
            Ok(match cursor.expect_ident()?.to_ascii_lowercase().as_str() {
                "xx-small" => Self::Keyword(3.0 / 5.0),
                "x-small" => Self::Keyword(3.0 / 4.0),
                "small" => Self::Keyword(8.0 / 9.0),
                "medium" | "math" => Self::Keyword(1.0),
                "large" => Self::Keyword(6.0 / 5.0),
                "x-large" => Self::Keyword(3.0 / 2.0),
                "xx-large" => Self::Keyword(2.0),
                "xxx-large" => Self::Keyword(3.0),
                "larger" => Self::Larger,
                "smaller" => Self::Smaller,
                _ => return Err(cursor.error("invalid font size")),
            })
        })
    }
}

/// Specified `font-weight`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum FontWeight {
    /// A number in 1..=1000.
    Absolute(f32),
    /// `bolder`.
    Bolder,
    /// `lighter`.
    Lighter,
}

impl FontWeight {
    /// Parses `font-weight`.
    ///
    /// # Errors
    ///
    /// Fails on invalid input.
    pub fn parse(cursor: &mut Cursor<'_>) -> ParseResult<Self> {
        if let Ok(number) = cursor.try_parse(|c| {
            let value = parse_number(c)?;
            if (1.0..=1000.0).contains(&value) {
                Ok(value)
            } else {
                Err(c.error("font-weight out of range"))
            }
        }) {
            #[allow(clippy::cast_possible_truncation)]
            // In 1..=1000.
            return Ok(Self::Absolute(number as f32));
        }
        cursor.try_parse(|cursor| {
            Ok(match cursor.expect_ident()?.to_ascii_lowercase().as_str() {
                "normal" => Self::Absolute(400.0),
                "bold" => Self::Absolute(700.0),
                "bolder" => Self::Bolder,
                "lighter" => Self::Lighter,
                _ => return Err(cursor.error("invalid font weight")),
            })
        })
    }

    /// Computes against the parent's weight (CSS Fonts, section 2.2.1 table).
    #[must_use]
    pub fn compute(self, parent: f32) -> f32 {
        match self {
            Self::Absolute(value) => value,
            Self::Bolder => {
                if parent < 350.0 {
                    400.0
                } else if parent < 550.0 {
                    700.0
                } else {
                    parent.max(900.0)
                }
            }
            Self::Lighter => {
                if parent < 100.0 {
                    parent
                } else if parent < 550.0 {
                    100.0
                } else if parent < 750.0 {
                    400.0
                } else {
                    700.0
                }
            }
        }
    }
}

/// `font-style`.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub enum FontStyle {
    /// `normal`.
    #[default]
    Normal,
    /// `italic`.
    Italic,
    /// `oblique <angle>?` (degrees, default 14).
    Oblique(f32),
}

impl FontStyle {
    /// Parses `font-style`.
    ///
    /// # Errors
    ///
    /// Fails on invalid input.
    pub fn parse(cursor: &mut Cursor<'_>) -> ParseResult<Self> {
        cursor.try_parse(|cursor| {
            Ok(match cursor.expect_ident()?.to_ascii_lowercase().as_str() {
                "normal" => Self::Normal,
                "italic" => Self::Italic,
                "oblique" => {
                    let angle = cursor.try_parse(|c| parse_angle(c, false)).unwrap_or(14.0);
                    if !(-90.0..=90.0).contains(&angle) {
                        return Err(cursor.error("oblique angle out of range"));
                    }
                    #[allow(clippy::cast_possible_truncation)]
                    // In -90..=90.
                    Self::Oblique(angle as f32)
                }
                _ => return Err(cursor.error("invalid font style")),
            })
        })
    }

    /// Whether the style is italic or oblique.
    #[must_use]
    pub const fn is_italic(self) -> bool {
        !matches!(self, Self::Normal)
    }
}

/// Parses `font-stretch` / `font-width` into a percentage.
///
/// # Errors
///
/// Fails on invalid input.
pub fn parse_font_stretch(cursor: &mut Cursor<'_>) -> ParseResult<f32> {
    if let Ok(value) = cursor.try_parse(parse_percentage) {
        if value < 0.0 {
            return Err(cursor.error("negative stretch"));
        }
        #[allow(clippy::cast_possible_truncation)]
        // Percentages of reasonable magnitude.
        return Ok(value as f32);
    }
    cursor.try_parse(|cursor| {
        Ok(match cursor.expect_ident()?.to_ascii_lowercase().as_str() {
            "ultra-condensed" => 50.0,
            "extra-condensed" => 62.5,
            "condensed" => 75.0,
            "semi-condensed" => 87.5,
            "normal" => 100.0,
            "semi-expanded" => 112.5,
            "expanded" => 125.0,
            "extra-expanded" => 150.0,
            "ultra-expanded" => 200.0,
            _ => return Err(cursor.error("invalid font stretch")),
        })
    })
}

/// Specified `line-height`.
#[derive(Debug, Clone, PartialEq)]
pub enum LineHeight {
    /// `normal`.
    Normal,
    /// A number (inherited as a number).
    Number(f32),
    /// A length-percentage (percentages of the font size).
    LengthPercentage(LengthPercentage),
}

/// Computed `line-height`.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub enum ComputedLineHeight {
    /// `normal`.
    #[default]
    Normal,
    /// A number multiplier.
    Number(f32),
    /// px.
    Length(f32),
}

impl ComputedLineHeight {
    /// The used line height in px for a font size (`normal` is 1.2).
    #[must_use]
    pub fn to_px(self, font_size: f32) -> f32 {
        match self {
            Self::Normal => font_size * 1.2,
            Self::Number(n) => font_size * n,
            Self::Length(px) => px,
        }
    }
}

impl LineHeight {
    /// Parses `line-height`.
    ///
    /// # Errors
    ///
    /// Fails on invalid input.
    pub fn parse(cursor: &mut Cursor<'_>) -> ParseResult<Self> {
        if cursor.expect_ident_matching("normal").is_ok() {
            return Ok(Self::Normal);
        }
        if let Ok(number) = cursor.try_parse(parse_non_negative_number) {
            #[allow(clippy::cast_possible_truncation)]
            // Line height multipliers are small.
            return Ok(Self::Number(number as f32));
        }
        LengthPercentage::parse(cursor, NON_NEGATIVE).map(Self::LengthPercentage)
    }

    /// Computes for a computed font size.
    #[must_use]
    pub fn compute(&self, cx: &ComputeContext<'_>, font_size: f32) -> ComputedLineHeight {
        match self {
            Self::Normal => ComputedLineHeight::Normal,
            Self::Number(n) => ComputedLineHeight::Number(*n),
            Self::LengthPercentage(lp) => {
                ComputedLineHeight::Length(cx.lp(lp, ClampMode::NonNegative).resolve(font_size))
            }
        }
    }
}

/// `letter-spacing` / `word-spacing`: `normal` or a length-percentage of the font size.
#[derive(Debug, Clone, PartialEq)]
pub enum Spacing {
    /// `normal`.
    Normal,
    /// A length-percentage.
    LengthPercentage(LengthPercentage),
}

impl Spacing {
    /// Parses.
    ///
    /// # Errors
    ///
    /// Fails on invalid input.
    pub fn parse(cursor: &mut Cursor<'_>) -> ParseResult<Self> {
        if cursor.expect_ident_matching("normal").is_ok() {
            return Ok(Self::Normal);
        }
        parse_lp(cursor).map(Self::LengthPercentage)
    }

    /// Computes to px (`normal` is 0).
    #[must_use]
    pub fn compute(&self, cx: &ComputeContext<'_>) -> f32 {
        match self {
            Self::Normal => 0.0,
            Self::LengthPercentage(lp) => cx
                .lp(lp, ClampMode::All)
                .resolve(super::f64_to_f32(cx.length.font.font_size)),
        }
    }
}

/// Computed `tab-size`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum TabSize {
    /// A number of space advances.
    Number(f32),
    /// px.
    Length(f32),
}

impl Default for TabSize {
    fn default() -> Self {
        Self::Number(8.0)
    }
}

/// Specified `tab-size`.
#[derive(Debug, Clone, PartialEq)]
pub enum SpecifiedTabSize {
    /// A number.
    Number(f32),
    /// A length.
    Length(Length),
}

impl SpecifiedTabSize {
    /// Parses.
    ///
    /// # Errors
    ///
    /// Fails on invalid input.
    pub fn parse(cursor: &mut Cursor<'_>) -> ParseResult<Self> {
        if let Ok(number) = cursor.try_parse(parse_non_negative_number) {
            return Ok(Self::Number(super::f64_to_f32(number)));
        }
        parse_length_non_negative(cursor).map(Self::Length)
    }

    /// Computes.
    #[must_use]
    pub fn compute(&self, cx: &ComputeContext<'_>) -> TabSize {
        match self {
            Self::Number(n) => TabSize::Number(*n),
            Self::Length(length) => TabSize::Length(cx.px_non_negative(length)),
        }
    }
}

// --- Borders ---

/// Specified border width.
#[derive(Debug, Clone, PartialEq)]
pub enum BorderWidth {
    /// `thin` (1px).
    Thin,
    /// `medium` (3px).
    Medium,
    /// `thick` (5px).
    Thick,
    /// A length.
    Length(Length),
}

impl BorderWidth {
    /// Parses a `<line-width>`.
    ///
    /// # Errors
    ///
    /// Fails on invalid input.
    pub fn parse(cursor: &mut Cursor<'_>) -> ParseResult<Self> {
        if let Ok(length) = parse_length_non_negative(cursor) {
            return Ok(Self::Length(length));
        }
        cursor.try_parse(|cursor| {
            Ok(match cursor.expect_ident()?.to_ascii_lowercase().as_str() {
                "thin" => Self::Thin,
                "medium" => Self::Medium,
                "thick" => Self::Thick,
                _ => return Err(cursor.error("invalid line width")),
            })
        })
    }

    /// Computes, snapping as a border width (CSS Values 4, section 6.1.1).
    #[must_use]
    pub fn compute(&self, cx: &ComputeContext<'_>) -> f32 {
        let px = match self {
            Self::Thin => 1.0,
            Self::Medium => 3.0,
            Self::Thick => 5.0,
            Self::Length(length) => cx.px_non_negative(length),
        };
        snap_border_width(px, super::f64_to_f32(cx.device.resolution_dppx))
    }
}

/// Snaps a border width to device pixels.
#[must_use]
pub fn snap_border_width(px: f32, dppx: f32) -> f32 {
    if px <= 0.0 || dppx <= 0.0 {
        return px.max(0.0);
    }
    let device = px * dppx;
    if device < 1.0 {
        1.0 / dppx
    } else {
        device.floor() / dppx
    }
}

/// A corner radius: horizontal and vertical.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CornerRadius<L> {
    /// Horizontal radius.
    pub horizontal: L,
    /// Vertical radius.
    pub vertical: L,
}

impl CornerRadius<LengthPercentage> {
    /// Parses one or two non-negative length-percentages.
    ///
    /// # Errors
    ///
    /// Fails on invalid input.
    pub fn parse(cursor: &mut Cursor<'_>) -> ParseResult<Self> {
        let horizontal = parse_lp_non_negative(cursor)?;
        let vertical = cursor
            .try_parse(parse_lp_non_negative)
            .unwrap_or_else(|_| horizontal.clone());
        Ok(Self {
            horizontal,
            vertical,
        })
    }

    /// Computes.
    #[must_use]
    pub fn compute(&self, cx: &ComputeContext<'_>) -> CornerRadius<ComputedLengthPercentage> {
        CornerRadius {
            horizontal: cx.lp(&self.horizontal, ClampMode::NonNegative),
            vertical: cx.lp(&self.vertical, ClampMode::NonNegative),
        }
    }
}

/// `z-index`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub enum ZIndex {
    /// `auto`.
    #[default]
    Auto,
    /// An integer.
    Integer(i32),
}

impl ZIndex {
    /// Parses.
    ///
    /// # Errors
    ///
    /// Fails on invalid input.
    pub fn parse(cursor: &mut Cursor<'_>) -> ParseResult<Self> {
        if cursor.expect_ident_matching("auto").is_ok() {
            return Ok(Self::Auto);
        }
        parse_integer(cursor).map(Self::Integer)
    }
}

/// `<alpha-value>` for `opacity`: clamped to 0..=1 at computed time.
///
/// # Errors
///
/// Fails on invalid input.
pub fn parse_alpha(cursor: &mut Cursor<'_>) -> ParseResult<f32> {
    match parse_number_or_percentage(cursor, false)? {
        NumberOrPercentage::Number(n) => Ok(super::f64_to_f32(n)),
        NumberOrPercentage::Percentage(p) => Ok(super::f64_to_f32(p / 100.0)),
        NumberOrPercentage::None => Err(cursor.error("none not allowed")),
    }
}

/// `<color> | auto` (`caret-color`, `accent-color`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum ColorOrAuto<C> {
    /// `auto`.
    #[default]
    Auto,
    /// A colour.
    Color(C),
}

impl ColorOrAuto<Color> {
    /// Parses.
    ///
    /// # Errors
    ///
    /// Fails on invalid input.
    pub fn parse(cursor: &mut Cursor<'_>) -> ParseResult<Self> {
        if cursor.expect_ident_matching("auto").is_ok() {
            return Ok(Self::Auto);
        }
        Color::parse(cursor).map(Self::Color)
    }

    /// Computes.
    #[must_use]
    pub fn compute(&self, cx: &ComputeContext<'_>) -> ColorOrAuto<ComputedColor> {
        match self {
            Self::Auto => ColorOrAuto::Auto,
            Self::Color(color) => ColorOrAuto::Color(cx.color(color)),
        }
    }
}

// --- Shadows ---

/// A box or text shadow.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Shadow<L, C> {
    /// Horizontal offset.
    pub offset_x: L,
    /// Vertical offset.
    pub offset_y: L,
    /// Blur radius.
    pub blur: L,
    /// Spread (box shadows only).
    pub spread: L,
    /// Colour (`currentcolor` when omitted).
    pub color: C,
    /// `inset` (box shadows only).
    pub inset: bool,
}

/// A computed shadow.
pub type ComputedShadow = Shadow<f32, ComputedColor>;

/// Parses a shadow list (`none` is an empty list). `box_shadow` allows spread and `inset`.
///
/// # Errors
///
/// Fails on invalid input.
pub fn parse_shadows(
    cursor: &mut Cursor<'_>,
    box_shadow: bool,
) -> ParseResult<Vec<Shadow<Length, Color>>> {
    if cursor.expect_ident_matching("none").is_ok() {
        return Ok(Vec::new());
    }
    cursor.parse_comma_separated(|cursor| {
        let mut color = None;
        let mut lengths: Option<Vec<Length>> = None;
        let mut inset = false;
        loop {
            if box_shadow && !inset && cursor.expect_ident_matching("inset").is_ok() {
                inset = true;
                continue;
            }
            if color.is_none()
                && let Ok(value) = Color::parse(cursor)
            {
                color = Some(value);
                continue;
            }
            if lengths.is_none()
                && let Ok(first) = parse_length(cursor)
            {
                let mut values = vec![first];
                let max = if box_shadow { 4 } else { 3 };
                while values.len() < max {
                    let parsed = if values.len() >= 2 {
                        if values.len() == 2 {
                            parse_length_non_negative(cursor)
                        } else {
                            parse_length(cursor)
                        }
                    } else {
                        parse_length(cursor)
                    };
                    match parsed {
                        Ok(length) => values.push(length),
                        Err(_) => break,
                    }
                }
                if values.len() < 2 {
                    return Err(cursor.error("shadow needs two offsets"));
                }
                lengths = Some(values);
                continue;
            }
            break;
        }
        let lengths = lengths.ok_or_else(|| cursor.error("shadow needs offsets"))?;
        let get = |index: usize| lengths.get(index).cloned().unwrap_or(Length::ZERO);
        Ok(Shadow {
            offset_x: get(0),
            offset_y: get(1),
            blur: get(2),
            spread: get(3),
            color: color.unwrap_or(Color::CurrentColor),
            inset,
        })
    })
}

/// Computes a shadow list.
#[must_use]
pub fn compute_shadows(
    shadows: &[Shadow<Length, Color>],
    cx: &ComputeContext<'_>,
) -> Arc<[ComputedShadow]> {
    shadows
        .iter()
        .map(|shadow| Shadow {
            offset_x: cx.px(&shadow.offset_x),
            offset_y: cx.px(&shadow.offset_y),
            blur: cx.px_non_negative(&shadow.blur),
            spread: cx.px(&shadow.spread),
            color: cx.color(&shadow.color),
            inset: shadow.inset,
        })
        .collect()
}

// --- Images ---

/// A gradient's direction or shape.
#[derive(Debug, Clone, PartialEq)]
pub enum GradientKind {
    /// `linear-gradient()`, with an angle in degrees (corners resolve to angles at paint
    /// time; `to top right` is stored as `Corner`).
    Linear(LinearDirection),
    /// `radial-gradient()`: circle or ellipse.
    Radial {
        /// Whether the shape is a circle.
        circle: bool,
    },
    /// `conic-gradient()` with its starting angle in degrees.
    Conic {
        /// `from <angle>`.
        from: f32,
    },
}

/// The direction of a linear gradient.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum LinearDirection {
    /// An angle in degrees (0 points up).
    Angle(f32),
    /// `to` a corner: (right?, bottom?).
    Corner {
        /// Towards the right edge.
        right: bool,
        /// Towards the bottom edge.
        bottom: bool,
    },
}

/// A colour stop or transition hint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GradientItem<C, L> {
    /// A colour with up to two positions.
    Stop {
        /// The colour.
        color: C,
        /// The positions.
        positions: Vec<L>,
    },
    /// An interpolation hint position.
    Hint(L),
}

/// A gradient image.
#[derive(Debug, Clone, PartialEq)]
pub struct Gradient<C, L> {
    /// The kind.
    pub kind: GradientKind,
    /// Whether it repeats.
    pub repeating: bool,
    /// The stops and hints.
    pub items: Vec<GradientItem<C, L>>,
}

/// An `<image>`.
#[derive(Debug, Clone, PartialEq, Default)]
pub enum Image<C, L> {
    /// `none`.
    #[default]
    None,
    /// `url()`.
    Url(Arc<str>),
    /// A gradient.
    Gradient(Box<Gradient<C, L>>),
}

/// A specified image.
pub type SpecifiedImage = Image<Color, LengthPercentage>;
/// A computed image.
pub type ComputedImage = Image<ComputedColor, ComputedLengthPercentage>;

impl SpecifiedImage {
    /// Parses an image or `none`.
    ///
    /// # Errors
    ///
    /// Fails on invalid input.
    #[allow(clippy::too_many_lines)]
    // One arm per gradient function keeps each grammar readable.
    pub fn parse(cursor: &mut Cursor<'_>) -> ParseResult<Self> {
        if cursor.expect_ident_matching("none").is_ok() {
            return Ok(Self::None);
        }
        if let Ok(url) = cursor.expect_url() {
            return Ok(Self::Url(Arc::from(url.as_str())));
        }
        let function = cursor.expect_function()?;
        let name = function.name.to_ascii_lowercase();
        let repeating = name.starts_with("repeating-");
        let base = name
            .strip_prefix("repeating-")
            .or_else(|| name.strip_prefix("-webkit-"))
            .unwrap_or(&name);
        let args = Cursor::of_function(function);
        let parts = args.split_commas();
        let mut iter = parts.into_iter().peekable();
        let kind = match base {
            "linear-gradient" => {
                let mut direction = LinearDirection::Angle(180.0);
                if let Some(first) = iter.peek() {
                    let mut c = Cursor::new(first);
                    if let Ok(angle) = parse_angle(&mut c, true)
                        && c.is_exhausted()
                    {
                        direction = LinearDirection::Angle(super::f64_to_f32(angle));
                        iter.next();
                    } else if c.expect_ident_matching("to").is_ok() {
                        let mut horizontal = None;
                        let mut vertical = None;
                        while let Ok(word) = c.expect_ident() {
                            match word.to_ascii_lowercase().as_str() {
                                "left" if horizontal.is_none() => horizontal = Some(false),
                                "right" if horizontal.is_none() => horizontal = Some(true),
                                "top" if vertical.is_none() => vertical = Some(false),
                                "bottom" if vertical.is_none() => vertical = Some(true),
                                _ => return Err(c.error("invalid gradient side")),
                            }
                        }
                        c.expect_exhausted()?;
                        direction = match (horizontal, vertical) {
                            (Some(right), Some(bottom)) => {
                                LinearDirection::Corner { right, bottom }
                            }
                            (Some(true), None) => LinearDirection::Angle(90.0),
                            (Some(false), None) => LinearDirection::Angle(270.0),
                            (None, Some(true)) => LinearDirection::Angle(180.0),
                            (None, Some(false)) => LinearDirection::Angle(0.0),
                            (None, None) => return Err(c.error("missing gradient side")),
                        };
                        iter.next();
                    }
                }
                GradientKind::Linear(direction)
            }
            "radial-gradient" => {
                let mut circle = false;
                if let Some(first) = iter.peek() {
                    let mut c = Cursor::new(first);
                    if Color::parse(&mut c).is_err() {
                        // A shape / size / position prelude.
                        let text = first;
                        circle = text.iter().any(|v| {
                            matches!(v, ComponentValue::Token(Token::Ident(word), _) if word.eq_ignore_ascii_case("circle"))
                        });
                        iter.next();
                    }
                }
                GradientKind::Radial { circle }
            }
            "conic-gradient" => {
                let mut from = 0.0;
                if let Some(first) = iter.peek() {
                    let mut c = Cursor::new(first);
                    if Color::parse(&mut c).is_err() {
                        let mut c = Cursor::new(first);
                        if c.expect_ident_matching("from").is_ok() {
                            from = super::f64_to_f32(parse_angle(&mut c, true)?);
                        }
                        iter.next();
                    }
                }
                GradientKind::Conic { from }
            }
            _ => return Err(ParseError::new(function.span, "unsupported image function")),
        };
        let mut items = Vec::new();
        for part in iter {
            let mut c = Cursor::new(part);
            if let Ok(hint) = c.try_parse(|c| {
                let lp = parse_lp(c)?;
                c.expect_exhausted()?;
                Ok::<_, ParseError>(lp)
            }) {
                items.push(GradientItem::Hint(hint));
                continue;
            }
            let mut positions = Vec::new();
            let mut color = None;
            for _ in 0..3 {
                if color.is_none()
                    && let Ok(value) = Color::parse(&mut c)
                {
                    color = Some(value);
                    continue;
                }
                if positions.len() < 2 {
                    if let Ok(lp) = parse_lp(&mut c) {
                        positions.push(lp);
                        if let Ok(second) = parse_lp(&mut c) {
                            positions.push(second);
                        }
                        continue;
                    }
                    if let Ok(angle) = parse_angle(&mut c, false) {
                        positions.push(LengthPercentage::Percentage(angle / 3.6));
                        continue;
                    }
                }
                break;
            }
            c.expect_exhausted()?;
            let color = color.ok_or_else(|| c.error("expected a colour stop"))?;
            items.push(GradientItem::Stop { color, positions });
        }
        if items
            .iter()
            .filter(|i| matches!(i, GradientItem::Stop { .. }))
            .count()
            < 1
        {
            return Err(ParseError::new(
                function.span,
                "gradient needs colour stops",
            ));
        }
        Ok(Self::Gradient(Box::new(Gradient {
            kind,
            repeating,
            items,
        })))
    }

    /// Computes.
    #[must_use]
    pub fn compute(&self, cx: &ComputeContext<'_>) -> ComputedImage {
        match self {
            Self::None => Image::None,
            Self::Url(url) => Image::Url(url.clone()),
            Self::Gradient(gradient) => Image::Gradient(Box::new(Gradient {
                kind: gradient.kind.clone(),
                repeating: gradient.repeating,
                items: gradient
                    .items
                    .iter()
                    .map(|item| match item {
                        GradientItem::Stop { color, positions } => GradientItem::Stop {
                            color: cx.color(color),
                            positions: positions.iter().map(|p| cx.lp(p, ClampMode::All)).collect(),
                        },
                        GradientItem::Hint(lp) => GradientItem::Hint(cx.lp(lp, ClampMode::All)),
                    })
                    .collect(),
            })),
        }
    }
}

// --- Backgrounds ---

/// `background-size` for one layer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackgroundSize<L> {
    /// `cover`.
    Cover,
    /// `contain`.
    Contain,
    /// Explicit width and height (`None` is `auto`).
    Explicit(Option<L>, Option<L>),
}

impl<L> Default for BackgroundSize<L> {
    fn default() -> Self {
        Self::Explicit(None, None)
    }
}

impl BackgroundSize<LengthPercentage> {
    /// Parses one layer.
    ///
    /// # Errors
    ///
    /// Fails on invalid input.
    pub fn parse(cursor: &mut Cursor<'_>) -> ParseResult<Self> {
        if cursor.expect_ident_matching("cover").is_ok() {
            return Ok(Self::Cover);
        }
        if cursor.expect_ident_matching("contain").is_ok() {
            return Ok(Self::Contain);
        }
        let one = |c: &mut Cursor<'_>| -> ParseResult<Option<LengthPercentage>> {
            if c.expect_ident_matching("auto").is_ok() {
                return Ok(None);
            }
            parse_lp_non_negative(c).map(Some)
        };
        let width = one(cursor)?;
        let height = cursor.try_parse(one).unwrap_or(None);
        Ok(Self::Explicit(width, height))
    }

    /// Computes.
    #[must_use]
    pub fn compute(&self, cx: &ComputeContext<'_>) -> BackgroundSize<ComputedLengthPercentage> {
        match self {
            Self::Cover => BackgroundSize::Cover,
            Self::Contain => BackgroundSize::Contain,
            Self::Explicit(w, h) => BackgroundSize::Explicit(
                w.as_ref().map(|v| cx.lp(v, ClampMode::NonNegative)),
                h.as_ref().map(|v| cx.lp(v, ClampMode::NonNegative)),
            ),
        }
    }
}

/// One item of a `<position>`: an edge keyword (axis, percentage) and/or an offset.
type PositionItem<A> = (Option<(A, f64)>, Option<LengthPercentage>);

/// Parses a `<position>` into horizontal and vertical length-percentages (keywords map to
/// percentages; edge offsets like `right 10px` become `calc(100% - 10px)`).
///
/// # Errors
///
/// Fails on invalid input.
pub fn parse_position(
    cursor: &mut Cursor<'_>,
) -> ParseResult<(LengthPercentage, LengthPercentage)> {
    #[derive(Clone, Copy, PartialEq)]
    enum Axis {
        X,
        Y,
        Either,
    }
    let keyword = |c: &mut Cursor<'_>| -> ParseResult<(Axis, f64)> {
        c.try_parse(|c| {
            Ok(match c.expect_ident()?.to_ascii_lowercase().as_str() {
                "left" => (Axis::X, 0.0),
                "right" => (Axis::X, 100.0),
                "top" => (Axis::Y, 0.0),
                "bottom" => (Axis::Y, 100.0),
                "center" => (Axis::Either, 50.0),
                _ => return Err(c.error("position keyword")),
            })
        })
    };
    let offset_from = |edge: f64, offset: LengthPercentage| -> LengthPercentage {
        if edge == 0.0 {
            return offset;
        }
        // 100% - offset.
        let node = match offset {
            LengthPercentage::Dimension(v, unit) => CalcNode::Leaf(Leaf::Dimension(v, unit)),
            LengthPercentage::Percentage(p) => CalcNode::Leaf(Leaf::Percentage(p)),
            LengthPercentage::Calc(node) => (*node).clone(),
        };
        LengthPercentage::Calc(Arc::new(CalcNode::Sum(vec![
            CalcNode::Leaf(Leaf::Percentage(edge)),
            CalcNode::Negate(Box::new(node)),
        ])))
    };
    let mut items: Vec<PositionItem<Axis>> = Vec::new();
    for _ in 0..4 {
        if let Ok(k) = keyword(cursor) {
            items.push((Some(k), None));
        } else if let Ok(lp) = cursor.try_parse(parse_lp) {
            if let Some(last) = items.last_mut()
                && last.0.is_some_and(|k| k.0 != Axis::Either)
                && last.1.is_none()
            {
                // `right 10px` style offset; only valid in 3/4 value syntax, accepted loosely.
                last.1 = Some(lp);
                continue;
            }
            items.push((None, Some(lp)));
        } else {
            break;
        }
    }
    let to_lp = |item: &PositionItem<Axis>| -> LengthPercentage {
        match item {
            (Some((_, edge)), Some(offset)) => offset_from(*edge, offset.clone()),
            (Some((_, edge)), None) => LengthPercentage::Percentage(*edge),
            (None, Some(lp)) => lp.clone(),
            (None, None) => LengthPercentage::Percentage(50.0),
        }
    };
    match items.len() {
        1 => {
            let item = &items[0];
            let lp = to_lp(item);
            match item.0 {
                Some((Axis::Y, _)) => Ok((LengthPercentage::Percentage(50.0), lp)),
                _ => Ok((lp, LengthPercentage::Percentage(50.0))),
            }
        }
        2 => {
            let (a, b) = (&items[0], &items[1]);
            let swap = matches!(a.0, Some((Axis::Y, _))) || matches!(b.0, Some((Axis::X, _)));
            if swap {
                if a.0.is_none() || b.0.is_none() {
                    return Err(cursor.error("invalid position"));
                }
                Ok((to_lp(b), to_lp(a)))
            } else {
                Ok((to_lp(a), to_lp(b)))
            }
        }
        _ => Err(cursor.error("invalid position")),
    }
}

// --- Transforms ---

/// A transform function.
#[derive(Debug, Clone, PartialEq)]
pub enum TransformFunction<L, LP> {
    /// `matrix()`.
    Matrix([f64; 6]),
    /// `matrix3d()`.
    Matrix3d(Box<[f64; 16]>),
    /// `translate()`, `translateX()`, `translateY()`.
    Translate(LP, LP),
    /// `translate3d()`, `translateZ()`.
    Translate3d(LP, LP, L),
    /// `scale()`, `scaleX()`, `scaleY()`.
    Scale(f64, f64),
    /// `scale3d()`, `scaleZ()`.
    Scale3d(f64, f64, f64),
    /// `rotate()` / `rotateZ()` in degrees.
    Rotate(f64),
    /// `rotate3d()`, `rotateX()`, `rotateY()`: axis and degrees.
    Rotate3d(f64, f64, f64, f64),
    /// `skew()`, `skewX()`, `skewY()` in degrees.
    Skew(f64, f64),
    /// `perspective()`; `None` is `none`.
    Perspective(Option<L>),
}

/// A specified transform list (empty is `none`).
pub type SpecifiedTransform = Vec<TransformFunction<Length, LengthPercentage>>;
/// A computed transform list.
pub type ComputedTransform = Arc<[TransformFunction<f32, ComputedLengthPercentage>]>;

fn number_or_percent(cursor: &mut Cursor<'_>) -> ParseResult<f64> {
    match parse_number_or_percentage(cursor, false)? {
        NumberOrPercentage::Number(n) => Ok(n),
        NumberOrPercentage::Percentage(p) => Ok(p / 100.0),
        NumberOrPercentage::None => Err(cursor.error("none")),
    }
}

/// Parses `transform`.
///
/// # Errors
///
/// Fails on invalid input.
#[allow(clippy::too_many_lines)]
// One arm per transform function.
pub fn parse_transform(cursor: &mut Cursor<'_>) -> ParseResult<SpecifiedTransform> {
    if cursor.expect_ident_matching("none").is_ok() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    while let Ok(function) = cursor.expect_function() {
        let mut c = Cursor::of_function(function);
        let name = function.name.to_ascii_lowercase();
        let numbers = |c: &mut Cursor<'_>, count: usize| -> ParseResult<Vec<f64>> {
            let mut values = Vec::with_capacity(count);
            for index in 0..count {
                if index > 0 {
                    c.expect_comma()?;
                }
                values.push(parse_number(c)?);
            }
            Ok(values)
        };
        let angle = |c: &mut Cursor<'_>| parse_angle(c, true);
        let item = match name.as_str() {
            "matrix" => {
                let v = numbers(&mut c, 6)?;
                TransformFunction::Matrix([v[0], v[1], v[2], v[3], v[4], v[5]])
            }
            "matrix3d" => {
                let v = numbers(&mut c, 16)?;
                let mut m = [0.0; 16];
                m.copy_from_slice(&v);
                TransformFunction::Matrix3d(Box::new(m))
            }
            "translate" => {
                let x = parse_lp(&mut c)?;
                let y = if c.try_comma() {
                    parse_lp(&mut c)?
                } else {
                    LengthPercentage::ZERO
                };
                TransformFunction::Translate(x, y)
            }
            "translatex" => TransformFunction::Translate(parse_lp(&mut c)?, LengthPercentage::ZERO),
            "translatey" => TransformFunction::Translate(LengthPercentage::ZERO, parse_lp(&mut c)?),
            "translatez" => TransformFunction::Translate3d(
                LengthPercentage::ZERO,
                LengthPercentage::ZERO,
                parse_length(&mut c)?,
            ),
            "translate3d" => {
                let x = parse_lp(&mut c)?;
                c.expect_comma()?;
                let y = parse_lp(&mut c)?;
                c.expect_comma()?;
                TransformFunction::Translate3d(x, y, parse_length(&mut c)?)
            }
            "scale" => {
                let x = number_or_percent(&mut c)?;
                let y = if c.try_comma() {
                    number_or_percent(&mut c)?
                } else {
                    x
                };
                TransformFunction::Scale(x, y)
            }
            "scalex" => TransformFunction::Scale(number_or_percent(&mut c)?, 1.0),
            "scaley" => TransformFunction::Scale(1.0, number_or_percent(&mut c)?),
            "scalez" => TransformFunction::Scale3d(1.0, 1.0, number_or_percent(&mut c)?),
            "scale3d" => {
                let x = number_or_percent(&mut c)?;
                c.expect_comma()?;
                let y = number_or_percent(&mut c)?;
                c.expect_comma()?;
                TransformFunction::Scale3d(x, y, number_or_percent(&mut c)?)
            }
            "rotate" | "rotatez" => TransformFunction::Rotate(angle(&mut c)?),
            "rotatex" => TransformFunction::Rotate3d(1.0, 0.0, 0.0, angle(&mut c)?),
            "rotatey" => TransformFunction::Rotate3d(0.0, 1.0, 0.0, angle(&mut c)?),
            "rotate3d" => {
                let v = numbers(&mut c, 3)?;
                c.expect_comma()?;
                TransformFunction::Rotate3d(v[0], v[1], v[2], angle(&mut c)?)
            }
            "skew" => {
                let x = angle(&mut c)?;
                let y = if c.try_comma() { angle(&mut c)? } else { 0.0 };
                TransformFunction::Skew(x, y)
            }
            "skewx" => TransformFunction::Skew(angle(&mut c)?, 0.0),
            "skewy" => TransformFunction::Skew(0.0, angle(&mut c)?),
            "perspective" => {
                if c.expect_ident_matching("none").is_ok() {
                    TransformFunction::Perspective(None)
                } else {
                    TransformFunction::Perspective(Some(parse_length_non_negative(&mut c)?))
                }
            }
            _ => return Err(ParseError::new(function.span, "unknown transform function")),
        };
        c.expect_exhausted()?;
        out.push(item);
    }
    if out.is_empty() {
        return Err(cursor.error("expected a transform"));
    }
    Ok(out)
}

/// Computes a transform list.
#[must_use]
pub fn compute_transform(
    transform: &SpecifiedTransform,
    cx: &ComputeContext<'_>,
) -> ComputedTransform {
    transform
        .iter()
        .map(|function| match function {
            TransformFunction::Matrix(m) => TransformFunction::Matrix(*m),
            TransformFunction::Matrix3d(m) => TransformFunction::Matrix3d(m.clone()),
            TransformFunction::Translate(x, y) => {
                TransformFunction::Translate(cx.lp(x, ClampMode::All), cx.lp(y, ClampMode::All))
            }
            TransformFunction::Translate3d(x, y, z) => TransformFunction::Translate3d(
                cx.lp(x, ClampMode::All),
                cx.lp(y, ClampMode::All),
                cx.px(z),
            ),
            TransformFunction::Scale(x, y) => TransformFunction::Scale(*x, *y),
            TransformFunction::Scale3d(x, y, z) => TransformFunction::Scale3d(*x, *y, *z),
            TransformFunction::Rotate(a) => TransformFunction::Rotate(*a),
            TransformFunction::Rotate3d(x, y, z, a) => TransformFunction::Rotate3d(*x, *y, *z, *a),
            TransformFunction::Skew(x, y) => TransformFunction::Skew(*x, *y),
            TransformFunction::Perspective(p) => {
                TransformFunction::Perspective(p.as_ref().map(|p| cx.px_non_negative(p)))
            }
        })
        .collect()
}

// --- Alignment ---

/// An alignment keyword.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub enum AlignKeyword {
    /// `auto`.
    Auto,
    /// `normal`.
    #[default]
    Normal,
    /// `stretch`.
    Stretch,
    /// `baseline` / `first baseline`.
    Baseline,
    /// `last baseline`.
    LastBaseline,
    /// `center`.
    Center,
    /// `start`.
    Start,
    /// `end`.
    End,
    /// `self-start`.
    SelfStart,
    /// `self-end`.
    SelfEnd,
    /// `flex-start`.
    FlexStart,
    /// `flex-end`.
    FlexEnd,
    /// `left`.
    Left,
    /// `right`.
    Right,
    /// `space-between`.
    SpaceBetween,
    /// `space-around`.
    SpaceAround,
    /// `space-evenly`.
    SpaceEvenly,
    /// `legacy` (for `justify-items`).
    Legacy,
    /// `anchor-center`.
    AnchorCenter,
}

/// An alignment value with its overflow position.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct Alignment {
    /// The keyword.
    pub keyword: AlignKeyword,
    /// `safe` (true) or `unsafe`/unspecified (false).
    pub safe: bool,
    /// Whether `legacy` was combined with `left`/`right`/`center` (`justify-items`).
    pub legacy: bool,
}

impl Alignment {
    /// An alignment from a keyword.
    #[must_use]
    pub const fn new(keyword: AlignKeyword) -> Self {
        Self {
            keyword,
            safe: false,
            legacy: false,
        }
    }

    /// Parses an alignment value, accepting `allowed` keywords.
    ///
    /// # Errors
    ///
    /// Fails on invalid input.
    pub fn parse(cursor: &mut Cursor<'_>, allowed: &[AlignKeyword]) -> ParseResult<Self> {
        cursor.try_parse(|cursor| {
            let mut safe = false;
            let mut overflow = false;
            let mut legacy = false;
            let mut keyword = None;
            for _ in 0..3 {
                let Ok(word) = cursor.expect_ident() else {
                    break;
                };
                match word.to_ascii_lowercase().as_str() {
                    "safe" if !overflow && keyword.is_none() => {
                        safe = true;
                        overflow = true;
                    }
                    "unsafe" if !overflow && keyword.is_none() => overflow = true,
                    "first" if keyword.is_none() => {
                        cursor.expect_ident_matching("baseline")?;
                        keyword = Some(AlignKeyword::Baseline);
                    }
                    "last" if keyword.is_none() => {
                        cursor.expect_ident_matching("baseline")?;
                        keyword = Some(AlignKeyword::LastBaseline);
                    }
                    "legacy" if allowed.contains(&AlignKeyword::Legacy) && !legacy => {
                        legacy = true;
                        if keyword.is_some() {
                            break;
                        }
                    }
                    other if keyword.is_none() => {
                        keyword = Some(match other {
                            "auto" => AlignKeyword::Auto,
                            "normal" => AlignKeyword::Normal,
                            "stretch" => AlignKeyword::Stretch,
                            "baseline" => AlignKeyword::Baseline,
                            "center" => AlignKeyword::Center,
                            "start" => AlignKeyword::Start,
                            "end" => AlignKeyword::End,
                            "self-start" => AlignKeyword::SelfStart,
                            "self-end" => AlignKeyword::SelfEnd,
                            "flex-start" => AlignKeyword::FlexStart,
                            "flex-end" => AlignKeyword::FlexEnd,
                            "left" => AlignKeyword::Left,
                            "right" => AlignKeyword::Right,
                            "space-between" => AlignKeyword::SpaceBetween,
                            "space-around" => AlignKeyword::SpaceAround,
                            "space-evenly" => AlignKeyword::SpaceEvenly,
                            "anchor-center" => AlignKeyword::AnchorCenter,
                            _ => return Err(cursor.error("invalid alignment")),
                        });
                        if !overflow
                            && !legacy
                            && allowed.contains(&AlignKeyword::Legacy)
                            && cursor.expect_ident_matching("legacy").is_ok()
                        {
                            legacy = true;
                        }
                        break;
                    }
                    _ => return Err(cursor.error("invalid alignment")),
                }
            }
            let keyword = match (keyword, legacy) {
                (Some(keyword), _) => keyword,
                (None, true) => AlignKeyword::Legacy,
                (None, false) => return Err(cursor.error("missing alignment keyword")),
            };
            if !allowed.contains(&keyword) {
                return Err(cursor.error("alignment keyword not allowed here"));
            }
            if legacy
                && !matches!(
                    keyword,
                    AlignKeyword::Left
                        | AlignKeyword::Right
                        | AlignKeyword::Center
                        | AlignKeyword::Legacy
                )
            {
                return Err(cursor.error("legacy needs left, right or center"));
            }
            Ok(Self {
                keyword,
                safe,
                legacy: legacy && keyword != AlignKeyword::Legacy,
            })
        })
    }
}

/// Allowed keywords for `justify-content` / `align-content`.
pub const CONTENT_KEYWORDS: &[AlignKeyword] = &[
    AlignKeyword::Normal,
    AlignKeyword::Stretch,
    AlignKeyword::Baseline,
    AlignKeyword::LastBaseline,
    AlignKeyword::Center,
    AlignKeyword::Start,
    AlignKeyword::End,
    AlignKeyword::FlexStart,
    AlignKeyword::FlexEnd,
    AlignKeyword::Left,
    AlignKeyword::Right,
    AlignKeyword::SpaceBetween,
    AlignKeyword::SpaceAround,
    AlignKeyword::SpaceEvenly,
];

/// Allowed keywords for `align-self` / `justify-self`.
pub const SELF_KEYWORDS: &[AlignKeyword] = &[
    AlignKeyword::Auto,
    AlignKeyword::Normal,
    AlignKeyword::Stretch,
    AlignKeyword::Baseline,
    AlignKeyword::LastBaseline,
    AlignKeyword::Center,
    AlignKeyword::Start,
    AlignKeyword::End,
    AlignKeyword::SelfStart,
    AlignKeyword::SelfEnd,
    AlignKeyword::FlexStart,
    AlignKeyword::FlexEnd,
    AlignKeyword::Left,
    AlignKeyword::Right,
    AlignKeyword::AnchorCenter,
];

/// Allowed keywords for `align-items` / `justify-items`.
pub const ITEMS_KEYWORDS: &[AlignKeyword] = &[
    AlignKeyword::Normal,
    AlignKeyword::Stretch,
    AlignKeyword::Baseline,
    AlignKeyword::LastBaseline,
    AlignKeyword::Center,
    AlignKeyword::Start,
    AlignKeyword::End,
    AlignKeyword::SelfStart,
    AlignKeyword::SelfEnd,
    AlignKeyword::FlexStart,
    AlignKeyword::FlexEnd,
    AlignKeyword::Left,
    AlignKeyword::Right,
    AlignKeyword::AnchorCenter,
    AlignKeyword::Legacy,
];

/// `row-gap` / `column-gap`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum Gap<L> {
    /// `normal`.
    #[default]
    Normal,
    /// A length-percentage.
    LengthPercentage(L),
}

impl Gap<LengthPercentage> {
    /// Parses.
    ///
    /// # Errors
    ///
    /// Fails on invalid input.
    pub fn parse(cursor: &mut Cursor<'_>) -> ParseResult<Self> {
        if cursor.expect_ident_matching("normal").is_ok() {
            return Ok(Self::Normal);
        }
        parse_lp_non_negative(cursor).map(Self::LengthPercentage)
    }

    /// Computes.
    #[must_use]
    pub fn compute(&self, cx: &ComputeContext<'_>) -> Gap<ComputedLengthPercentage> {
        match self {
            Self::Normal => Gap::Normal,
            Self::LengthPercentage(lp) => Gap::LengthPercentage(cx.lp(lp, ClampMode::NonNegative)),
        }
    }
}

/// `flex-basis`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FlexBasis<L> {
    /// `content`.
    Content,
    /// A width value.
    Size(Size<L>),
}

impl<L> Default for FlexBasis<L> {
    fn default() -> Self {
        Self::Size(Size::Auto)
    }
}

impl FlexBasis<LengthPercentage> {
    /// Parses.
    ///
    /// # Errors
    ///
    /// Fails on invalid input.
    pub fn parse(cursor: &mut Cursor<'_>) -> ParseResult<Self> {
        if cursor.expect_ident_matching("content").is_ok() {
            return Ok(Self::Content);
        }
        Size::parse(cursor, false).map(Self::Size)
    }

    /// Computes.
    #[must_use]
    pub fn compute(&self, cx: &ComputeContext<'_>) -> FlexBasis<ComputedLengthPercentage> {
        match self {
            Self::Content => FlexBasis::Content,
            Self::Size(size) => FlexBasis::Size(size.compute(cx)),
        }
    }
}

// --- Grid ---

/// A track breadth.
#[derive(Debug, Clone, PartialEq)]
pub enum TrackBreadth<L> {
    /// A length-percentage.
    Length(L),
    /// `<flex>` in fr.
    Flex(f32),
    /// `auto`.
    Auto,
    /// `min-content`.
    MinContent,
    /// `max-content`.
    MaxContent,
}

/// A track size.
#[derive(Debug, Clone, PartialEq)]
pub enum TrackSize<L> {
    /// A single breadth.
    Breadth(TrackBreadth<L>),
    /// `minmax(min, max)`.
    MinMax(TrackBreadth<L>, TrackBreadth<L>),
    /// `fit-content(limit)`.
    FitContent(L),
}

impl<L> Default for TrackSize<L> {
    fn default() -> Self {
        Self::Breadth(TrackBreadth::Auto)
    }
}

/// A repeat count.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum RepeatCount {
    /// An explicit count.
    Count(u32),
    /// `auto-fill`.
    AutoFill,
    /// `auto-fit`.
    AutoFit,
}

/// An entry of a track list.
#[derive(Debug, Clone, PartialEq)]
pub enum TrackListItem<L> {
    /// A track.
    Track(TrackSize<L>),
    /// `repeat()`: the count, tracks, and line names around them (one more than tracks).
    Repeat {
        /// The count.
        count: RepeatCount,
        /// The repeated tracks.
        tracks: Vec<TrackSize<L>>,
        /// The line names (`tracks.len() + 1` entries).
        names: Vec<Vec<Arc<str>>>,
    },
}

/// `grid-template-columns` / `grid-template-rows`.
#[derive(Debug, Clone, PartialEq, Default)]
pub enum GridTemplate<L> {
    /// `none`.
    #[default]
    None,
    /// A track list: items and line names (`items.len() + 1` entries).
    Tracks {
        /// The tracks.
        items: Vec<TrackListItem<L>>,
        /// The line names.
        names: Vec<Vec<Arc<str>>>,
    },
    /// `subgrid` with line names.
    Subgrid(Vec<Vec<Arc<str>>>),
    /// `masonry`.
    Masonry,
}

fn parse_line_names(cursor: &mut Cursor<'_>) -> Vec<Arc<str>> {
    cursor
        .try_parse(|c| {
            let block = c.expect_block(crate::syntax::BlockKind::Square)?;
            let mut inner = Cursor::of_block(block);
            let mut names = Vec::new();
            while let Ok(name) = inner.expect_ident() {
                names.push(Arc::from(name));
            }
            inner.expect_exhausted()?;
            Ok::<_, ParseError>(names)
        })
        .unwrap_or_default()
}

fn parse_breadth(cursor: &mut Cursor<'_>) -> ParseResult<TrackBreadth<LengthPercentage>> {
    if let Ok(lp) = cursor.try_parse(parse_lp_non_negative) {
        return Ok(TrackBreadth::Length(lp));
    }
    if let Ok(fr) = cursor.try_parse(|c| {
        crate::values::numeric::parse_dimension(c, crate::values::units::UnitCategory::Flex)
    }) {
        if fr < 0.0 {
            return Err(cursor.error("negative flex"));
        }
        return Ok(TrackBreadth::Flex(super::f64_to_f32(fr)));
    }
    cursor.try_parse(|c| {
        Ok(match c.expect_ident()?.to_ascii_lowercase().as_str() {
            "auto" => TrackBreadth::Auto,
            "min-content" => TrackBreadth::MinContent,
            "max-content" => TrackBreadth::MaxContent,
            _ => return Err(c.error("invalid track breadth")),
        })
    })
}

/// Parses a `<track-size>`.
///
/// # Errors
///
/// Fails on invalid input.
pub fn parse_track_size(cursor: &mut Cursor<'_>) -> ParseResult<TrackSize<LengthPercentage>> {
    if let Ok(size) = cursor.try_parse(|c| {
        c.parse_function("minmax", |inner| {
            let min = parse_breadth(inner)?;
            if matches!(min, TrackBreadth::Flex(_)) {
                return Err(inner.error("flex minimum"));
            }
            inner.expect_comma()?;
            let max = parse_breadth(inner)?;
            Ok(TrackSize::MinMax(min, max))
        })
    }) {
        return Ok(size);
    }
    if let Ok(size) = cursor.try_parse(|c| {
        c.parse_function("fit-content", |inner| {
            parse_lp_non_negative(inner).map(TrackSize::FitContent)
        })
    }) {
        return Ok(size);
    }
    parse_breadth(cursor).map(TrackSize::Breadth)
}

impl GridTemplate<LengthPercentage> {
    /// Parses `grid-template-columns` / `-rows`.
    ///
    /// # Errors
    ///
    /// Fails on invalid input.
    pub fn parse(cursor: &mut Cursor<'_>) -> ParseResult<Self> {
        if cursor.expect_ident_matching("none").is_ok() {
            return Ok(Self::None);
        }
        if cursor.expect_ident_matching("masonry").is_ok() {
            return Ok(Self::Masonry);
        }
        if cursor.expect_ident_matching("subgrid").is_ok() {
            let mut names = Vec::new();
            while cursor
                .peek()
                .is_some_and(|v| v.block(crate::syntax::BlockKind::Square).is_some())
            {
                names.push(parse_line_names(cursor));
            }
            return Ok(Self::Subgrid(names));
        }
        let mut items = Vec::new();
        let mut names = vec![parse_line_names(cursor)];
        loop {
            if let Ok(repeat) = cursor.try_parse(|c| {
                c.parse_function("repeat", |inner| {
                    let count = if inner.expect_ident_matching("auto-fill").is_ok() {
                        RepeatCount::AutoFill
                    } else if inner.expect_ident_matching("auto-fit").is_ok() {
                        RepeatCount::AutoFit
                    } else {
                        let n = parse_integer(inner)?;
                        if n < 1 {
                            return Err(inner.error("repeat count"));
                        }
                        RepeatCount::Count(u32::try_from(n).unwrap_or(1).min(10_000))
                    };
                    inner.expect_comma()?;
                    let mut tracks = Vec::new();
                    let mut names = vec![parse_line_names(inner)];
                    while let Ok(track) = parse_track_size(inner) {
                        tracks.push(track);
                        names.push(parse_line_names(inner));
                    }
                    if tracks.is_empty() {
                        return Err(inner.error("empty repeat"));
                    }
                    Ok(TrackListItem::Repeat {
                        count,
                        tracks,
                        names,
                    })
                })
            }) {
                items.push(repeat);
            } else if let Ok(track) = parse_track_size(cursor) {
                items.push(TrackListItem::Track(track));
            } else {
                break;
            }
            names.push(parse_line_names(cursor));
        }
        if items.is_empty() {
            return Err(cursor.error("expected a track list"));
        }
        Ok(Self::Tracks { items, names })
    }

    /// Computes.
    #[must_use]
    pub fn compute(&self, cx: &ComputeContext<'_>) -> GridTemplate<ComputedLengthPercentage> {
        let track = |t: &TrackSize<LengthPercentage>| compute_track(t, cx);
        match self {
            Self::None => GridTemplate::None,
            Self::Masonry => GridTemplate::Masonry,
            Self::Subgrid(names) => GridTemplate::Subgrid(names.clone()),
            Self::Tracks { items, names } => GridTemplate::Tracks {
                items: items
                    .iter()
                    .map(|item| match item {
                        TrackListItem::Track(t) => TrackListItem::Track(track(t)),
                        TrackListItem::Repeat {
                            count,
                            tracks,
                            names,
                        } => TrackListItem::Repeat {
                            count: *count,
                            tracks: tracks.iter().map(track).collect(),
                            names: names.clone(),
                        },
                    })
                    .collect(),
                names: names.clone(),
            },
        }
    }
}

/// Computes a track size.
#[must_use]
pub fn compute_track(
    track: &TrackSize<LengthPercentage>,
    cx: &ComputeContext<'_>,
) -> TrackSize<ComputedLengthPercentage> {
    let breadth = |b: &TrackBreadth<LengthPercentage>| match b {
        TrackBreadth::Length(lp) => TrackBreadth::Length(cx.lp(lp, ClampMode::NonNegative)),
        TrackBreadth::Flex(f) => TrackBreadth::Flex(*f),
        TrackBreadth::Auto => TrackBreadth::Auto,
        TrackBreadth::MinContent => TrackBreadth::MinContent,
        TrackBreadth::MaxContent => TrackBreadth::MaxContent,
    };
    match track {
        TrackSize::Breadth(b) => TrackSize::Breadth(breadth(b)),
        TrackSize::MinMax(a, b) => TrackSize::MinMax(breadth(a), breadth(b)),
        TrackSize::FitContent(lp) => TrackSize::FitContent(cx.lp(lp, ClampMode::NonNegative)),
    }
}

/// A named grid area.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct NamedArea {
    /// The name.
    pub name: Arc<str>,
    /// First row line (1-based).
    pub row_start: u32,
    /// Last row line (exclusive).
    pub row_end: u32,
    /// First column line.
    pub column_start: u32,
    /// Last column line (exclusive).
    pub column_end: u32,
}

/// `grid-template-areas`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default)]
pub struct GridTemplateAreas {
    /// Row strings as written (empty for `none`).
    pub strings: Vec<Arc<str>>,
    /// Number of columns.
    pub columns: u32,
    /// The named areas.
    pub areas: Vec<NamedArea>,
}

impl GridTemplateAreas {
    /// Parses `none` or row strings, validating rectangular areas.
    ///
    /// # Errors
    ///
    /// Fails on invalid input.
    pub fn parse(cursor: &mut Cursor<'_>) -> ParseResult<Self> {
        if cursor.expect_ident_matching("none").is_ok() {
            return Ok(Self::default());
        }
        let mut strings = Vec::new();
        while let Ok(string) = cursor.expect_string() {
            strings.push(string.to_string());
        }
        Self::from_strings(&strings).ok_or_else(|| cursor.error("invalid grid areas"))
    }

    /// Builds areas from row strings.
    #[must_use]
    pub fn from_strings(strings: &[String]) -> Option<Self> {
        if strings.is_empty() {
            return None;
        }
        let rows: Vec<Vec<String>> = strings.iter().map(|s| tokenize_area_row(s)).collect();
        let columns = rows[0].len();
        if columns == 0 || rows.iter().any(|r| r.len() != columns) {
            return None;
        }
        let mut areas: Vec<NamedArea> = Vec::new();
        for (row_index, row) in rows.iter().enumerate() {
            for (column_index, cell) in row.iter().enumerate() {
                if cell == "." {
                    continue;
                }
                let row_line = u32::try_from(row_index).ok()? + 1;
                let column_line = u32::try_from(column_index).ok()? + 1;
                if let Some(area) = areas.iter_mut().find(|a| &*a.name == cell.as_str()) {
                    // Extend; validated for rectangularity below.
                    area.row_end = area.row_end.max(row_line + 1);
                    area.column_end = area.column_end.max(column_line + 1);
                    area.row_start = area.row_start.min(row_line);
                    area.column_start = area.column_start.min(column_line);
                } else {
                    areas.push(NamedArea {
                        name: Arc::from(cell.as_str()),
                        row_start: row_line,
                        row_end: row_line + 1,
                        column_start: column_line,
                        column_end: column_line + 1,
                    });
                }
            }
        }
        for area in &areas {
            for row in area.row_start..area.row_end {
                for column in area.column_start..area.column_end {
                    let cell = &rows[(row - 1) as usize][(column - 1) as usize];
                    if cell.as_str() != &*area.name {
                        return None;
                    }
                }
            }
            let count = rows
                .iter()
                .flatten()
                .filter(|cell| cell.as_str() == &*area.name)
                .count();
            if u32::try_from(count).ok()?
                != (area.row_end - area.row_start) * (area.column_end - area.column_start)
            {
                return None;
            }
        }
        Some(Self {
            strings: strings.iter().map(|s| Arc::from(s.as_str())).collect(),
            columns: u32::try_from(columns).ok()?,
            areas,
        })
    }
}

fn tokenize_area_row(row: &str) -> Vec<String> {
    let mut cells = Vec::new();
    let mut chars = row.chars().peekable();
    while let Some(&c) = chars.peek() {
        if c.is_whitespace() {
            chars.next();
        } else if c == '.' {
            while chars.peek() == Some(&'.') {
                chars.next();
            }
            cells.push(".".to_string());
        } else if c.is_alphanumeric() || c == '-' || c == '_' || !c.is_ascii() {
            let mut name = String::new();
            while let Some(&c) = chars.peek() {
                if c.is_alphanumeric() || c == '-' || c == '_' || !c.is_ascii() {
                    name.push(c);
                    chars.next();
                } else {
                    break;
                }
            }
            cells.push(name);
        } else {
            // A trash token makes the declaration invalid.
            return Vec::new();
        }
    }
    cells
}

/// `grid-auto-flow`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct GridAutoFlow {
    /// Whether items flow by column.
    pub column: bool,
    /// Whether `dense` packing is on.
    pub dense: bool,
}

impl GridAutoFlow {
    /// Parses.
    ///
    /// # Errors
    ///
    /// Fails on invalid input.
    pub fn parse(cursor: &mut Cursor<'_>) -> ParseResult<Self> {
        let mut direction = None;
        let mut dense = false;
        while let Ok(word) = cursor.expect_ident() {
            match word.to_ascii_lowercase().as_str() {
                "row" if direction.is_none() => direction = Some(false),
                "column" if direction.is_none() => direction = Some(true),
                "dense" if !dense => dense = true,
                _ => return Err(cursor.error("invalid grid-auto-flow")),
            }
        }
        if direction.is_none() && !dense {
            return Err(cursor.error("empty grid-auto-flow"));
        }
        Ok(Self {
            column: direction.unwrap_or(false),
            dense,
        })
    }
}

/// A grid line (`grid-row-start`, ...).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default)]
pub struct GridLine {
    /// Whether this is `auto` (no other fields set).
    pub auto: bool,
    /// The line number or span count (0 when absent).
    pub integer: i32,
    /// The line name.
    pub name: Option<Arc<str>>,
    /// Whether `span` was given.
    pub span: bool,
}

impl GridLine {
    /// `auto`.
    #[must_use]
    pub const fn auto() -> Self {
        Self {
            auto: true,
            integer: 0,
            name: None,
            span: false,
        }
    }

    /// Parses.
    ///
    /// # Errors
    ///
    /// Fails on invalid input.
    pub fn parse(cursor: &mut Cursor<'_>) -> ParseResult<Self> {
        if cursor.expect_ident_matching("auto").is_ok() {
            return Ok(Self::auto());
        }
        let mut line = Self::default();
        let mut seen_integer = false;
        for _ in 0..3 {
            if !line.span && cursor.expect_ident_matching("span").is_ok() {
                line.span = true;
                continue;
            }
            if !seen_integer && let Ok(n) = cursor.try_parse(parse_integer) {
                if n == 0 {
                    return Err(cursor.error("grid line 0"));
                }
                line.integer = n;
                seen_integer = true;
                continue;
            }
            if line.name.is_none()
                && let Ok(name) = cursor.try_parse(|c| {
                    let ident = c.expect_ident()?;
                    if ident.eq_ignore_ascii_case("span") || ident.eq_ignore_ascii_case("auto") {
                        return Err(c.error("reserved"));
                    }
                    Ok(Arc::<str>::from(ident))
                })
            {
                line.name = Some(name);
                continue;
            }
            break;
        }
        if !seen_integer && line.name.is_none() {
            return Err(cursor.error("invalid grid line"));
        }
        if line.span && line.integer < 0 {
            return Err(cursor.error("negative span"));
        }
        if line.span && !seen_integer {
            line.integer = 1;
        }
        Ok(line)
    }
}

// --- Generated content and lists ---

/// An item of `content`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ContentItem {
    /// A string.
    String(Arc<str>),
    /// An image URL.
    Url(Arc<str>),
    /// `counter(name, style)`.
    Counter(Arc<str>, Arc<str>),
    /// `counters(name, separator, style)`.
    Counters(Arc<str>, Arc<str>, Arc<str>),
    /// `attr(name)`.
    Attr(Arc<str>),
    /// `open-quote`.
    OpenQuote,
    /// `close-quote`.
    CloseQuote,
    /// `no-open-quote`.
    NoOpenQuote,
    /// `no-close-quote`.
    NoCloseQuote,
}

/// `content`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default)]
pub enum Content {
    /// `normal`.
    #[default]
    Normal,
    /// `none`.
    None,
    /// Items and optional alternative text.
    Items(Arc<[ContentItem]>, Option<Arc<str>>),
}

impl Content {
    /// Parses.
    ///
    /// # Errors
    ///
    /// Fails on invalid input.
    pub fn parse(cursor: &mut Cursor<'_>) -> ParseResult<Self> {
        if cursor.expect_ident_matching("normal").is_ok() {
            return Ok(Self::Normal);
        }
        if cursor.expect_ident_matching("none").is_ok() {
            return Ok(Self::None);
        }
        let mut items = Vec::new();
        loop {
            if let Ok(string) = cursor.expect_string() {
                items.push(ContentItem::String(Arc::from(string)));
                continue;
            }
            if let Ok(url) = cursor.expect_url() {
                items.push(ContentItem::Url(Arc::from(url.as_str())));
                continue;
            }
            if let Ok(item) = cursor.try_parse(|c| {
                Ok(match c.expect_ident()?.to_ascii_lowercase().as_str() {
                    "open-quote" => ContentItem::OpenQuote,
                    "close-quote" => ContentItem::CloseQuote,
                    "no-open-quote" => ContentItem::NoOpenQuote,
                    "no-close-quote" => ContentItem::NoCloseQuote,
                    _ => return Err(c.error("content keyword")),
                })
            }) {
                items.push(item);
                continue;
            }
            if let Ok(item) = cursor.try_parse(|c| {
                let function = c.expect_function()?;
                let mut args = Cursor::of_function(function);
                let item = match function.name.to_ascii_lowercase().as_str() {
                    "counter" => {
                        let name = args.expect_ident()?;
                        let style = if args.try_comma() {
                            args.expect_ident()?
                        } else {
                            "decimal"
                        };
                        ContentItem::Counter(Arc::from(name), Arc::from(style))
                    }
                    "counters" => {
                        let name = args.expect_ident()?;
                        args.expect_comma()?;
                        let separator = args.expect_string()?;
                        let style = if args.try_comma() {
                            args.expect_ident()?
                        } else {
                            "decimal"
                        };
                        ContentItem::Counters(
                            Arc::from(name),
                            Arc::from(separator),
                            Arc::from(style),
                        )
                    }
                    "attr" => ContentItem::Attr(Arc::from(args.expect_ident()?)),
                    _ => return Err(ParseError::new(function.span, "content function")),
                };
                args.expect_exhausted()?;
                Ok::<_, ParseError>(item)
            }) {
                items.push(item);
                continue;
            }
            break;
        }
        if items.is_empty() {
            return Err(cursor.error("expected content"));
        }
        let alt = if cursor.expect_delim('/').is_ok() {
            let mut text = String::new();
            while let Ok(string) = cursor.expect_string() {
                text.push_str(string);
            }
            Some(Arc::from(text.as_str()))
        } else {
            None
        };
        Ok(Self::Items(items.into(), alt))
    }
}

/// `counter-reset` / `counter-increment` / `counter-set`: names and values.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default)]
pub struct Counters(pub Arc<[(Arc<str>, i32)]>);

impl Counters {
    /// Parses with a default value for names without integers.
    ///
    /// # Errors
    ///
    /// Fails on invalid input.
    pub fn parse(cursor: &mut Cursor<'_>, default: i32) -> ParseResult<Self> {
        if cursor.expect_ident_matching("none").is_ok() {
            return Ok(Self::default());
        }
        let mut items = Vec::new();
        while let Ok(name) = cursor.try_parse(|c| {
            let name = c.expect_ident()?;
            if ["none", "initial", "inherit", "unset", "default"]
                .iter()
                .any(|r| name.eq_ignore_ascii_case(r))
            {
                return Err(c.error("reserved counter name"));
            }
            Ok(Arc::<str>::from(name))
        }) {
            let value = cursor.try_parse(parse_integer).unwrap_or(default);
            items.push((name, value));
        }
        if items.is_empty() {
            return Err(cursor.error("expected counters"));
        }
        Ok(Self(items.into()))
    }
}

/// `list-style-type`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ListStyleType {
    /// `none`.
    None,
    /// A counter style name (`disc`, `decimal`, ...), lowercase for predefined styles.
    Named(Arc<str>),
    /// A literal marker string.
    String(Arc<str>),
}

impl Default for ListStyleType {
    fn default() -> Self {
        Self::Named(Arc::from("disc"))
    }
}

impl ListStyleType {
    /// Parses.
    ///
    /// # Errors
    ///
    /// Fails on invalid input.
    pub fn parse(cursor: &mut Cursor<'_>) -> ParseResult<Self> {
        if let Ok(string) = cursor.expect_string() {
            return Ok(Self::String(Arc::from(string)));
        }
        let ident = cursor.expect_ident()?;
        if ident.eq_ignore_ascii_case("none") {
            return Ok(Self::None);
        }
        Ok(Self::Named(Arc::from(ident.to_ascii_lowercase().as_str())))
    }
}

/// `quotes`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default)]
pub enum Quotes {
    /// `auto`.
    #[default]
    Auto,
    /// `none`.
    None,
    /// Pairs of open and close quotes.
    Pairs(Arc<[(Arc<str>, Arc<str>)]>),
}

impl Quotes {
    /// Parses.
    ///
    /// # Errors
    ///
    /// Fails on invalid input.
    pub fn parse(cursor: &mut Cursor<'_>) -> ParseResult<Self> {
        if cursor.expect_ident_matching("auto").is_ok() {
            return Ok(Self::Auto);
        }
        if cursor.expect_ident_matching("none").is_ok() {
            return Ok(Self::None);
        }
        let mut pairs = Vec::new();
        while let Ok(open) = cursor.expect_string() {
            let close = cursor.expect_string()?;
            pairs.push((Arc::from(open), Arc::from(close)));
        }
        if pairs.is_empty() {
            return Err(cursor.error("expected quotes"));
        }
        Ok(Self::Pairs(pairs.into()))
    }
}

/// A cursor image URL with an optional hotspot.
pub type CursorImage = (Arc<str>, Option<(f32, f32)>);

/// `cursor`.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct CursorValue {
    /// Image URLs with optional hotspots, in order.
    pub images: Arc<[CursorImage]>,
    /// The fallback keyword.
    pub keyword: super::keywords::CursorKind,
}

impl CursorValue {
    /// Parses.
    ///
    /// # Errors
    ///
    /// Fails on invalid input.
    pub fn parse(cursor: &mut Cursor<'_>) -> ParseResult<Self> {
        let mut images = Vec::new();
        while let Ok(url) = cursor.try_parse(|c| {
            let url = c.expect_url()?;
            let hotspot = c
                .try_parse(|c| {
                    let x = parse_number(c)?;
                    let y = parse_number(c)?;
                    Ok::<_, ParseError>((super::f64_to_f32(x), super::f64_to_f32(y)))
                })
                .ok();
            c.expect_comma()?;
            Ok::<_, ParseError>((Arc::<str>::from(url.as_str()), hotspot))
        }) {
            images.push(url);
        }
        let keyword = super::keywords::CursorKind::parse(cursor)?;
        Ok(Self {
            images: images.into(),
            keyword,
        })
    }
}

/// `text-decoration-line` as flags.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct TextDecorationLine(pub u8);

impl TextDecorationLine {
    /// No decoration.
    pub const NONE: Self = Self(0);
    /// `underline`.
    pub const UNDERLINE: Self = Self(1);
    /// `overline`.
    pub const OVERLINE: Self = Self(2);
    /// `line-through`.
    pub const LINE_THROUGH: Self = Self(4);
    /// `blink`.
    pub const BLINK: Self = Self(8);
    /// `spelling-error`.
    pub const SPELLING_ERROR: Self = Self(16);
    /// `grammar-error`.
    pub const GRAMMAR_ERROR: Self = Self(32);

    /// Whether all flags of `other` are set.
    #[must_use]
    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0 && other.0 != 0
    }

    /// Parses.
    ///
    /// # Errors
    ///
    /// Fails on invalid input.
    pub fn parse(cursor: &mut Cursor<'_>) -> ParseResult<Self> {
        if cursor.expect_ident_matching("none").is_ok() {
            return Ok(Self::NONE);
        }
        let mut flags = 0u8;
        while let Ok(flag) = cursor.try_parse(|c| {
            Ok(match c.expect_ident()?.to_ascii_lowercase().as_str() {
                "underline" => Self::UNDERLINE.0,
                "overline" => Self::OVERLINE.0,
                "line-through" => Self::LINE_THROUGH.0,
                "blink" => Self::BLINK.0,
                "spelling-error" => Self::SPELLING_ERROR.0,
                "grammar-error" => Self::GRAMMAR_ERROR.0,
                _ => return Err(c.error("decoration line")),
            })
        }) {
            if flags & flag != 0 {
                return Err(cursor.error("duplicate decoration line"));
            }
            flags |= flag;
        }
        if flags == 0 {
            return Err(cursor.error("expected decoration lines"));
        }
        Ok(Self(flags))
    }
}

/// `text-decoration-thickness` / `text-underline-offset`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum DecorationLength<L> {
    /// `auto`.
    #[default]
    Auto,
    /// `from-font`.
    FromFont,
    /// A length-percentage (of the font size).
    LengthPercentage(L),
}

impl DecorationLength<LengthPercentage> {
    /// Parses.
    ///
    /// # Errors
    ///
    /// Fails on invalid input.
    pub fn parse(cursor: &mut Cursor<'_>) -> ParseResult<Self> {
        if cursor.expect_ident_matching("auto").is_ok() {
            return Ok(Self::Auto);
        }
        if cursor.expect_ident_matching("from-font").is_ok() {
            return Ok(Self::FromFont);
        }
        parse_lp(cursor).map(Self::LengthPercentage)
    }

    /// Computes (percentages resolve against the font size).
    #[must_use]
    pub fn compute(&self, cx: &ComputeContext<'_>) -> DecorationLength<f32> {
        match self {
            Self::Auto => DecorationLength::Auto,
            Self::FromFont => DecorationLength::FromFont,
            Self::LengthPercentage(lp) => DecorationLength::LengthPercentage(
                cx.lp(lp, ClampMode::All)
                    .resolve(super::f64_to_f32(cx.length.font.font_size)),
            ),
        }
    }
}

/// `vertical-align`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum VerticalAlign<L> {
    /// `baseline`.
    #[default]
    Baseline,
    /// `sub`.
    Sub,
    /// `super`.
    Super,
    /// `text-top`.
    TextTop,
    /// `text-bottom`.
    TextBottom,
    /// `middle`.
    Middle,
    /// `top`.
    Top,
    /// `bottom`.
    Bottom,
    /// A length-percentage (percentages of the line height).
    LengthPercentage(L),
}

impl VerticalAlign<LengthPercentage> {
    /// Parses.
    ///
    /// # Errors
    ///
    /// Fails on invalid input.
    pub fn parse(cursor: &mut Cursor<'_>) -> ParseResult<Self> {
        if let Ok(lp) = cursor.try_parse(parse_lp) {
            return Ok(Self::LengthPercentage(lp));
        }
        cursor.try_parse(|c| {
            Ok(match c.expect_ident()?.to_ascii_lowercase().as_str() {
                "baseline" => Self::Baseline,
                "sub" => Self::Sub,
                "super" => Self::Super,
                "text-top" => Self::TextTop,
                "text-bottom" => Self::TextBottom,
                "middle" => Self::Middle,
                "top" => Self::Top,
                "bottom" => Self::Bottom,
                _ => return Err(c.error("vertical-align")),
            })
        })
    }

    /// Computes (percentages resolve against the line height).
    #[must_use]
    pub fn compute(&self, cx: &ComputeContext<'_>, line_height: f32) -> VerticalAlign<f32> {
        match self {
            Self::Baseline => VerticalAlign::Baseline,
            Self::Sub => VerticalAlign::Sub,
            Self::Super => VerticalAlign::Super,
            Self::TextTop => VerticalAlign::TextTop,
            Self::TextBottom => VerticalAlign::TextBottom,
            Self::Middle => VerticalAlign::Middle,
            Self::Top => VerticalAlign::Top,
            Self::Bottom => VerticalAlign::Bottom,
            Self::LengthPercentage(lp) => {
                VerticalAlign::LengthPercentage(cx.lp(lp, ClampMode::All).resolve(line_height))
            }
        }
    }
}

/// `text-overflow` (one value for the end edge).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default)]
pub enum TextOverflow {
    /// `clip`.
    #[default]
    Clip,
    /// `ellipsis`.
    Ellipsis,
    /// A string.
    String(Arc<str>),
}

impl TextOverflow {
    /// Parses one or two values, keeping the last (end edge).
    ///
    /// # Errors
    ///
    /// Fails on invalid input.
    pub fn parse(cursor: &mut Cursor<'_>) -> ParseResult<Self> {
        let one = |c: &mut Cursor<'_>| -> ParseResult<Self> {
            if let Ok(string) = c.expect_string() {
                return Ok(Self::String(Arc::from(string)));
            }
            c.try_parse(|c| {
                Ok(match c.expect_ident()?.to_ascii_lowercase().as_str() {
                    "clip" => Self::Clip,
                    "ellipsis" => Self::Ellipsis,
                    _ => return Err(c.error("text-overflow")),
                })
            })
        };
        let first = one(cursor)?;
        Ok(cursor.try_parse(one).unwrap_or(first))
    }
}

/// `color-scheme`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct ColorSchemeValue {
    /// `light` listed.
    pub light: bool,
    /// `dark` listed.
    pub dark: bool,
    /// `only` given.
    pub only: bool,
}

impl ColorSchemeValue {
    /// Parses.
    ///
    /// # Errors
    ///
    /// Fails on invalid input.
    pub fn parse(cursor: &mut Cursor<'_>) -> ParseResult<Self> {
        if cursor.expect_ident_matching("normal").is_ok() {
            return Ok(Self::default());
        }
        let mut value = Self::default();
        let mut count = 0;
        while let Ok(word) = cursor.expect_ident() {
            match word.to_ascii_lowercase().as_str() {
                "light" => value.light = true,
                "dark" => value.dark = true,
                "only" if !value.only => value.only = true,
                "normal" | "none" | "inherit" | "initial" | "unset" => {
                    return Err(cursor.error("reserved"));
                }
                _ => {}
            }
            count += 1;
        }
        if count == 0 || (value.only && !value.light && !value.dark && count == 1) {
            return Err(cursor.error("invalid color-scheme"));
        }
        Ok(value)
    }
}

/// `contain` as flags.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct Contain(pub u8);

impl Contain {
    /// `size`.
    pub const SIZE: u8 = 1;
    /// `inline-size`.
    pub const INLINE_SIZE: u8 = 2;
    /// `layout`.
    pub const LAYOUT: u8 = 4;
    /// `style`.
    pub const STYLE: u8 = 8;
    /// `paint`.
    pub const PAINT: u8 = 16;

    /// Parses.
    ///
    /// # Errors
    ///
    /// Fails on invalid input.
    pub fn parse(cursor: &mut Cursor<'_>) -> ParseResult<Self> {
        if cursor.expect_ident_matching("none").is_ok() {
            return Ok(Self(0));
        }
        if cursor.expect_ident_matching("strict").is_ok() {
            return Ok(Self(Self::SIZE | Self::LAYOUT | Self::STYLE | Self::PAINT));
        }
        if cursor.expect_ident_matching("content").is_ok() {
            return Ok(Self(Self::LAYOUT | Self::STYLE | Self::PAINT));
        }
        let mut flags = 0;
        while let Ok(word) = cursor.expect_ident() {
            let flag = match word.to_ascii_lowercase().as_str() {
                "size" => Self::SIZE,
                "inline-size" => Self::INLINE_SIZE,
                "layout" => Self::LAYOUT,
                "style" => Self::STYLE,
                "paint" => Self::PAINT,
                _ => return Err(cursor.error("contain")),
            };
            if flags & flag != 0 {
                return Err(cursor.error("duplicate contain"));
            }
            flags |= flag;
        }
        if flags == 0 || (flags & Self::SIZE != 0 && flags & Self::INLINE_SIZE != 0) {
            return Err(cursor.error("invalid contain"));
        }
        Ok(Self(flags))
    }
}

/// `container-type`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub enum ContainerType {
    /// `normal`.
    #[default]
    Normal,
    /// `size`.
    Size,
    /// `inline-size`.
    InlineSize,
}

impl ContainerType {
    /// Parses (ignoring `scroll-state`).
    ///
    /// # Errors
    ///
    /// Fails on invalid input.
    pub fn parse(cursor: &mut Cursor<'_>) -> ParseResult<Self> {
        let mut value = None;
        while let Ok(word) = cursor.expect_ident() {
            match word.to_ascii_lowercase().as_str() {
                "normal" if value.is_none() => value = Some(Self::Normal),
                "size" if value.is_none() => value = Some(Self::Size),
                "inline-size" if value.is_none() => value = Some(Self::InlineSize),
                "scroll-state" => {}
                _ => return Err(cursor.error("container-type")),
            }
        }
        value.ok_or_else(|| cursor.error("container-type"))
    }
}

/// `container-name`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default)]
pub struct ContainerName(pub Arc<[Arc<str>]>);

impl ContainerName {
    /// Parses.
    ///
    /// # Errors
    ///
    /// Fails on invalid input.
    pub fn parse(cursor: &mut Cursor<'_>) -> ParseResult<Self> {
        if cursor.expect_ident_matching("none").is_ok() {
            return Ok(Self::default());
        }
        let mut names = Vec::new();
        while let Ok(name) = cursor.try_parse(|c| {
            let name = c.expect_ident()?;
            if [
                "none", "and", "or", "not", "initial", "inherit", "unset", "default",
            ]
            .iter()
            .any(|r| name.eq_ignore_ascii_case(r))
            {
                return Err(c.error("reserved container name"));
            }
            Ok(Arc::<str>::from(name))
        }) {
            names.push(name);
        }
        if names.is_empty() {
            return Err(cursor.error("expected container names"));
        }
        Ok(Self(names.into()))
    }
}

/// `page` (CSS Paged Media 3 §6): `auto` (`None`) or a page name.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default)]
pub struct PageName(pub Option<Arc<str>>);

impl PageName {
    /// Parses.
    ///
    /// # Errors
    ///
    /// Fails on invalid input.
    pub fn parse(cursor: &mut Cursor<'_>) -> ParseResult<Self> {
        let name = cursor.expect_ident()?;
        if name.eq_ignore_ascii_case("auto") {
            return Ok(Self(None));
        }
        if ["initial", "inherit", "unset", "default", "revert"]
            .iter()
            .any(|r| name.eq_ignore_ascii_case(r))
        {
            return Err(cursor.error("reserved page name"));
        }
        Ok(Self(Some(Arc::from(name))))
    }
}

/// `contain-intrinsic-width` / `contain-intrinsic-height` (CSS Sizing 4 §5.1).
///
/// `none | <length> | auto none | auto <length>`: the size a box with size containment (or
/// skipped contents) takes in that axis, `auto` preferring its last remembered size.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ContainIntrinsic<L> {
    /// Whether `auto` is present.
    pub auto: bool,
    /// The length (`None`: `none`).
    pub length: Option<L>,
}

impl ContainIntrinsic<Length> {
    /// Parses.
    ///
    /// # Errors
    ///
    /// Fails on invalid input.
    pub fn parse(cursor: &mut Cursor<'_>) -> ParseResult<Self> {
        let auto = cursor
            .try_parse(|c| c.expect_ident_matching("auto"))
            .is_ok();
        if cursor.expect_ident_matching("none").is_ok() {
            return Ok(Self { auto, length: None });
        }
        let length = parse_length_non_negative(cursor)?;
        Ok(Self {
            auto,
            length: Some(length),
        })
    }

    /// Computes the length to px.
    #[must_use]
    pub fn compute(&self, cx: &ComputeContext<'_>) -> ContainIntrinsic<f32> {
        ContainIntrinsic {
            auto: self.auto,
            length: self
                .length
                .as_ref()
                .map(|length| cx.px_non_negative(length)),
        }
    }
}

/// `aspect-ratio`.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct AspectRatio {
    /// Whether `auto` is present.
    pub auto: bool,
    /// The ratio, if given.
    pub ratio: Option<(f32, f32)>,
}

impl AspectRatio {
    /// Parses.
    ///
    /// # Errors
    ///
    /// Fails on invalid input.
    pub fn parse(cursor: &mut Cursor<'_>) -> ParseResult<Self> {
        let mut value = Self::default();
        for _ in 0..2 {
            if !value.auto && cursor.expect_ident_matching("auto").is_ok() {
                value.auto = true;
                continue;
            }
            if value.ratio.is_none()
                && let Ok(ratio) = cursor.try_parse(|c| {
                    let a = parse_non_negative_number(c)?;
                    let b = if c.expect_delim('/').is_ok() {
                        parse_non_negative_number(c)?
                    } else {
                        1.0
                    };
                    Ok::<_, ParseError>((super::f64_to_f32(a), super::f64_to_f32(b)))
                })
            {
                value.ratio = Some(ratio);
                continue;
            }
            break;
        }
        if !value.auto && value.ratio.is_none() {
            return Err(cursor.error("aspect-ratio"));
        }
        Ok(value)
    }
}

/// A background repeat for one layer (horizontal, vertical).
pub type BackgroundRepeat = (
    super::keywords::BackgroundRepeatKeyword,
    super::keywords::BackgroundRepeatKeyword,
);

/// Parses one layer of `background-repeat`.
///
/// # Errors
///
/// Fails on invalid input.
pub fn parse_background_repeat(cursor: &mut Cursor<'_>) -> ParseResult<BackgroundRepeat> {
    use super::keywords::BackgroundRepeatKeyword as K;
    if cursor.expect_ident_matching("repeat-x").is_ok() {
        return Ok((K::Repeat, K::NoRepeat));
    }
    if cursor.expect_ident_matching("repeat-y").is_ok() {
        return Ok((K::NoRepeat, K::Repeat));
    }
    let x = K::parse(cursor)?;
    let y = cursor.try_parse(K::parse).unwrap_or(x);
    Ok((x, y))
}

/// Parses a comma-separated list of layers.
///
/// # Errors
///
/// Fails when any layer is invalid.
pub fn parse_layers<T>(
    cursor: &mut Cursor<'_>,
    f: impl FnMut(&mut Cursor<'_>) -> ParseResult<T>,
) -> ParseResult<Arc<[T]>> {
    cursor.parse_comma_separated(f).map(Into::into)
}

/// Parses `<number>` for properties that take one (`flex-grow`, ...).
///
/// # Errors
///
/// Fails on invalid input.
pub fn parse_non_negative_f32(cursor: &mut Cursor<'_>) -> ParseResult<f32> {
    parse_non_negative_number(cursor).map(super::f64_to_f32)
}

/// Parses an `<integer>` (`order`, `orphans`, ...).
///
/// # Errors
///
/// Fails on invalid input.
pub fn parse_i32(cursor: &mut Cursor<'_>) -> ParseResult<i32> {
    parse_integer(cursor)
}

/// Parses `auto | <integer [1,∞]>` (`column-count`).
///
/// # Errors
///
/// Fails on invalid input.
pub fn parse_auto_or_positive_integer(cursor: &mut Cursor<'_>) -> ParseResult<Option<u32>> {
    if cursor.expect_ident_matching("auto").is_ok() {
        return Ok(None);
    }
    let value = parse_integer(cursor)?;
    if value < 1 {
        return Err(cursor.error("expected a positive integer"));
    }
    Ok(Some(u32::try_from(value).unwrap_or(1)))
}

/// Parses `<integer [1,∞]>` (`flex-line-count`).
///
/// # Errors
///
/// Fails on invalid input.
pub fn parse_positive_integer(cursor: &mut Cursor<'_>) -> ParseResult<u32> {
    let value = parse_integer(cursor)?;
    if value < 1 {
        return Err(cursor.error("expected a positive integer"));
    }
    Ok(u32::try_from(value).unwrap_or(1))
}

/// Parses `auto | <length [0,∞]>` (`column-width`).
///
/// # Errors
///
/// Fails on invalid input.
pub fn parse_auto_or_length(cursor: &mut Cursor<'_>) -> ParseResult<Option<Length>> {
    if cursor.expect_ident_matching("auto").is_ok() {
        return Ok(None);
    }
    parse_length_non_negative(cursor).map(Some)
}

/// `text-align`: its keywords, with `-internal-center` (the HTML `th` rule) only in the
/// user-agent stylesheet.
///
/// # Errors
///
/// Fails on invalid input.
pub fn parse_text_align(cursor: &mut Cursor<'_>) -> ParseResult<super::keywords::TextAlign> {
    cursor.try_parse(|cursor| {
        let value = super::keywords::TextAlign::parse(cursor)?;
        if value == super::keywords::TextAlign::InternalCenter
            && !crate::ua::parsing_user_agent_sheet()
        {
            return Err(cursor.error("internal keyword"));
        }
        Ok(value)
    })
}

/// `text-indent` is a plain length-percentage (keywords `hanging` / `each-line` are accepted
/// and ignored).
///
/// # Errors
///
/// Fails on invalid input.
pub fn parse_text_indent(cursor: &mut Cursor<'_>) -> ParseResult<LengthPercentage> {
    let mut value = None;
    for _ in 0..3 {
        if value.is_none()
            && let Ok(lp) = cursor.try_parse(parse_lp)
        {
            value = Some(lp);
            continue;
        }
        if cursor.expect_ident_matching("hanging").is_ok()
            || cursor.expect_ident_matching("each-line").is_ok()
        {
            continue;
        }
        break;
    }
    value.ok_or_else(|| cursor.error("text-indent"))
}

/// Parses `border-spacing`.
///
/// # Errors
///
/// Fails on invalid input.
pub fn parse_border_spacing(cursor: &mut Cursor<'_>) -> ParseResult<(Length, Length)> {
    let horizontal = parse_length_non_negative(cursor)?;
    let vertical = cursor
        .try_parse(parse_length_non_negative)
        .unwrap_or_else(|_| horizontal.clone());
    Ok((horizontal, vertical))
}

/// The `transform-origin` value: x, y (length-percentages) and z (length).
///
/// # Errors
///
/// Fails on invalid input.
pub fn parse_transform_origin(
    cursor: &mut Cursor<'_>,
) -> ParseResult<(LengthPercentage, LengthPercentage, Length)> {
    let (x, y) = parse_position(cursor)?;
    let z = cursor.try_parse(parse_length).unwrap_or(Length::ZERO);
    Ok((x, y, z))
}

/// `font-variant-numeric` and similar lists are not modelled; this accepts `normal`.
///
/// # Errors
///
/// Fails on anything but `normal`.
pub fn parse_normal(cursor: &mut Cursor<'_>) -> ParseResult<()> {
    cursor.expect_ident_matching("normal")
}

/// Parses `<number> | <percentage>` scale values (`scale` property components).
///
/// # Errors
///
/// Fails on invalid input.
pub fn parse_scale_component(cursor: &mut Cursor<'_>) -> ParseResult<f64> {
    number_or_percent(cursor)
}

/// Whether a component value is the identifier `name`.
#[must_use]
pub fn is_ident(value: &ComponentValue, name: &str) -> bool {
    matches!(value, ComponentValue::Token(Token::Ident(ident), _) if ident.eq_ignore_ascii_case(name))
}
