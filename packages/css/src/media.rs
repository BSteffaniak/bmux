//! Media Queries Level 4 (with range syntax) and the device they are evaluated against.

use crate::syntax::{BlockKind, ComponentValue, Cursor, ParseError, ParseResult, Token};
use crate::values::length::{FontMetrics, Length, LengthContext, LengthOptions};
use crate::values::numeric::{parse_dimension, parse_integer, parse_number};
use crate::values::units::UnitCategory;

/// The preferred colour scheme.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub enum ColorScheme {
    /// Light.
    #[default]
    Light,
    /// Dark.
    Dark,
}

/// The primary pointing device's accuracy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub enum Pointer {
    /// No pointing device.
    None,
    /// Limited accuracy (touch, or a terminal's cell-granular mouse).
    Coarse,
    /// Accurate (mouse).
    #[default]
    Fine,
}

/// The output media type.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub enum MediaType {
    /// `screen`.
    #[default]
    Screen,
    /// `print`.
    Print,
}

/// The `prefers-contrast` preference.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub enum Contrast {
    /// `no-preference`.
    #[default]
    NoPreference,
    /// `more`.
    More,
    /// `less`.
    Less,
    /// `custom`.
    Custom,
}

/// How quickly the output can change (`update`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub enum Update {
    /// `none`.
    None,
    /// `slow`.
    Slow,
    /// `fast`.
    #[default]
    Fast,
}

/// Scripting support (`scripting`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub enum Scripting {
    /// `none`.
    None,
    /// `initial-only`.
    InitialOnly,
    /// `enabled`.
    #[default]
    Enabled,
}

/// The colour gamut the output supports (`color-gamut`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub enum ColorGamut {
    /// `srgb`.
    #[default]
    Srgb,
    /// `p3`.
    P3,
    /// `rec2020`.
    Rec2020,
}

/// Everything media queries and viewport units read.
#[derive(Debug, Clone, PartialEq)]
#[allow(clippy::struct_excessive_bools)]
// Each flag mirrors one boolean media feature; an enum per flag would add nothing.
pub struct Device {
    /// The media type.
    pub media_type: MediaType,
    /// Viewport width in CSS px.
    pub viewport_width: f64,
    /// Viewport height in CSS px.
    pub viewport_height: f64,
    /// Output device width (deprecated `device-width`); defaults to the viewport.
    pub device_width: f64,
    /// Output device height.
    pub device_height: f64,
    /// Device pixels per CSS px.
    pub resolution_dppx: f64,
    /// Bits per colour component (0 for monochrome devices).
    pub color_bits: u32,
    /// Colour lookup table size (`color-index`).
    pub color_index: u32,
    /// Bits per pixel of a monochrome device.
    pub monochrome_bits: u32,
    /// Whether the device is grid based (`grid`).
    pub grid: bool,
    /// `update`.
    pub update: Update,
    /// `scripting`.
    pub scripting: Scripting,
    /// `prefers-color-scheme`.
    pub prefers_color_scheme: ColorScheme,
    /// `prefers-reduced-motion: reduce`.
    pub prefers_reduced_motion: bool,
    /// `prefers-reduced-transparency: reduce`.
    pub prefers_reduced_transparency: bool,
    /// `prefers-reduced-data: reduce`.
    pub prefers_reduced_data: bool,
    /// `prefers-contrast`.
    pub prefers_contrast: Contrast,
    /// `forced-colors: active`.
    pub forced_colors: bool,
    /// `inverted-colors: inverted`.
    pub inverted_colors: bool,
    /// Primary input can hover.
    pub hover: bool,
    /// Any input can hover.
    pub any_hover: bool,
    /// Primary pointer accuracy.
    pub pointer: Pointer,
    /// Best pointer accuracy of any input.
    pub any_pointer: Pointer,
    /// `color-gamut`.
    pub color_gamut: ColorGamut,
    /// `dynamic-range: high`.
    pub high_dynamic_range: bool,
    /// `display-mode` (for example `browser`, `standalone`, `fullscreen`).
    pub display_mode: String,
    /// `overflow-block` (`none`, `scroll`, `paged`).
    pub overflow_block: String,
    /// `overflow-inline` (`none`, `scroll`).
    pub overflow_inline: String,
    /// The initial font size (`medium`) in px, also used for `em` in media queries.
    pub default_font_size: f64,
}

impl Default for Device {
    fn default() -> Self {
        Self {
            media_type: MediaType::Screen,
            viewport_width: 1024.0,
            viewport_height: 768.0,
            device_width: 1024.0,
            device_height: 768.0,
            resolution_dppx: 1.0,
            color_bits: 8,
            color_index: 0,
            monochrome_bits: 0,
            grid: false,
            update: Update::Fast,
            scripting: Scripting::Enabled,
            prefers_color_scheme: ColorScheme::Light,
            prefers_reduced_motion: false,
            prefers_reduced_transparency: false,
            prefers_reduced_data: false,
            prefers_contrast: Contrast::NoPreference,
            forced_colors: false,
            inverted_colors: false,
            hover: true,
            any_hover: true,
            pointer: Pointer::Fine,
            any_pointer: Pointer::Fine,
            color_gamut: ColorGamut::Srgb,
            high_dynamic_range: false,
            display_mode: "browser".to_string(),
            overflow_block: "scroll".to_string(),
            overflow_inline: "scroll".to_string(),
            default_font_size: 16.0,
        }
    }
}

impl Device {
    /// A device with the given viewport, other fields at their defaults.
    #[must_use]
    pub fn with_viewport(width: f64, height: f64) -> Self {
        Self {
            viewport_width: width,
            viewport_height: height,
            device_width: width,
            device_height: height,
            ..Self::default()
        }
    }

    /// The length context media queries use (font units relative to the initial font size).
    #[must_use]
    pub fn media_length_context(&self) -> LengthContext {
        let font = FontMetrics::approximate(self.default_font_size);
        LengthContext {
            font,
            root_font: font,
            viewport_width: self.viewport_width,
            viewport_height: self.viewport_height,
            vertical: false,
            container: None,
        }
    }
}

/// Three-valued logic for media and container conditions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Kleene {
    /// False.
    False,
    /// Unknown (treated as false at the top level).
    Unknown,
    /// True.
    True,
}

impl Kleene {
    const fn from_bool(value: bool) -> Self {
        if value { Self::True } else { Self::False }
    }

    const fn not(self) -> Self {
        match self {
            Self::True => Self::False,
            Self::False => Self::True,
            Self::Unknown => Self::Unknown,
        }
    }

    fn and(items: impl Iterator<Item = Self>) -> Self {
        let mut result = Self::True;
        for item in items {
            match item {
                Self::False => return Self::False,
                Self::Unknown => result = Self::Unknown,
                Self::True => {}
            }
        }
        result
    }

    fn or(items: impl Iterator<Item = Self>) -> Self {
        let mut result = Self::False;
        for item in items {
            match item {
                Self::True => return Self::True,
                Self::Unknown => result = Self::Unknown,
                Self::False => {}
            }
        }
        result
    }
}

/// A comparison in a range feature.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum RangeOperator {
    /// `<`.
    Less,
    /// `<=`.
    LessEqual,
    /// `>`.
    Greater,
    /// `>=`.
    GreaterEqual,
    /// `=`.
    Equal,
}

impl RangeOperator {
    fn holds(self, left: f64, right: f64) -> bool {
        match self {
            Self::Less => left < right,
            Self::LessEqual => left <= right,
            Self::Greater => left > right,
            Self::GreaterEqual => left >= right,
            Self::Equal => (left - right).abs() < 1e-9 * right.abs().max(1.0),
        }
    }

    const fn flip(self) -> Self {
        match self {
            Self::Less => Self::Greater,
            Self::LessEqual => Self::GreaterEqual,
            Self::Greater => Self::Less,
            Self::GreaterEqual => Self::LessEqual,
            Self::Equal => Self::Equal,
        }
    }
}

/// A media feature value.
#[derive(Debug, Clone, PartialEq)]
pub enum FeatureValue {
    /// A length.
    Length(Length),
    /// A number (or integer).
    Number(f64),
    /// A ratio `a / b`.
    Ratio(f64, f64),
    /// A resolution in dppx.
    Resolution(f64),
    /// A keyword, lowercase.
    Ident(String),
}

/// How a feature is compared.
#[derive(Debug, Clone, PartialEq)]
pub enum FeatureTest {
    /// `(name)`: the feature is non-zero / not `none`.
    Boolean,
    /// `(name: value)` (with `min-` / `max-` mapped to `>=` / `<=`).
    Compare(RangeOperator, FeatureValue),
    /// `(a op name op b)` or a one-sided range; operators read "value op feature".
    Range {
        /// `value op feature` on the left.
        left: Option<(FeatureValue, RangeOperator)>,
        /// `feature op value` on the right.
        right: Option<(RangeOperator, FeatureValue)>,
    },
}

/// A media feature test.
#[derive(Debug, Clone, PartialEq)]
pub struct MediaFeature {
    /// The feature name, lowercase, without `min-` / `max-`.
    pub name: String,
    /// The test.
    pub test: FeatureTest,
}

/// A media (or container) condition.
#[derive(Debug, Clone, PartialEq)]
pub enum Condition<F> {
    /// `not ...`.
    Not(Box<Self>),
    /// `... and ...`.
    And(Vec<Self>),
    /// `... or ...`.
    Or(Vec<Self>),
    /// A feature test.
    Feature(F),
    /// Unrecognized syntax in parentheses (evaluates to unknown).
    GeneralEnclosed,
}

/// A media condition.
pub type MediaCondition = Condition<MediaFeature>;

/// The media type part of a query.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum MediaTypeMatch {
    /// `all` (or omitted).
    All,
    /// `screen`.
    Screen,
    /// `print`.
    Print,
    /// Another valid media type, which never matches.
    Other(String),
}

/// A media query.
#[derive(Debug, Clone, PartialEq)]
pub struct MediaQuery {
    /// Whether the query starts with `not`.
    pub negated: bool,
    /// The media type.
    pub media_type: MediaTypeMatch,
    /// The condition.
    pub condition: Option<MediaCondition>,
}

impl MediaQuery {
    /// `not all`, used for queries that failed to parse.
    #[must_use]
    pub const fn never() -> Self {
        Self {
            negated: true,
            media_type: MediaTypeMatch::All,
            condition: None,
        }
    }
}

/// A media query list; empty matches everything.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct MediaQueryList {
    /// The queries.
    pub queries: Vec<MediaQuery>,
}

impl MediaQueryList {
    /// Parses a media query list (invalid queries become `not all`).
    #[must_use]
    pub fn parse(cursor: &mut Cursor<'_>) -> Self {
        let queries = cursor
            .split_commas()
            .into_iter()
            .map(|items| {
                let mut inner = Cursor::new(items);
                match parse_media_query(&mut inner) {
                    Ok(query) if inner.is_exhausted() => query,
                    _ => MediaQuery::never(),
                }
            })
            .collect::<Vec<_>>();
        cursor.skip_to_end();
        // A list that is only whitespace is empty (matches all); a list with an empty item
        // between commas has that item as `not all`.
        Self { queries }
    }

    /// Parses media query text.
    #[must_use]
    pub fn parse_str(text: &str) -> Self {
        let source = crate::syntax::preprocess(text);
        let values = crate::syntax::parse_component_values(&source);
        let mut cursor = Cursor::new(&values);
        if cursor.is_exhausted() {
            return Self::default();
        }
        Self::parse(&mut cursor)
    }

    /// Whether the list matches the device.
    #[must_use]
    pub fn matches(&self, device: &Device) -> bool {
        self.queries.is_empty() || self.queries.iter().any(|query| query.matches(device))
    }
}

impl MediaQuery {
    /// Whether the query matches the device.
    #[must_use]
    pub fn matches(&self, device: &Device) -> bool {
        let type_matches = match &self.media_type {
            MediaTypeMatch::All => true,
            MediaTypeMatch::Screen => device.media_type == MediaType::Screen,
            MediaTypeMatch::Print => device.media_type == MediaType::Print,
            MediaTypeMatch::Other(_) => false,
        };
        let result = Kleene::and(
            [
                Kleene::from_bool(type_matches),
                self.condition
                    .as_ref()
                    .map_or(Kleene::True, |condition| evaluate_media(condition, device)),
            ]
            .into_iter(),
        );
        let result = if self.negated { result.not() } else { result };
        result == Kleene::True
    }
}

fn parse_media_query(cursor: &mut Cursor<'_>) -> ParseResult<MediaQuery> {
    if let Ok(condition) = cursor.try_parse(|c| parse_condition(c, &parse_media_feature, true)) {
        return Ok(MediaQuery {
            negated: false,
            media_type: MediaTypeMatch::All,
            condition: Some(condition),
        });
    }
    let mut negated = false;
    let mut ident = cursor.expect_ident()?;
    let lower = ident.to_ascii_lowercase();
    if lower == "not" || lower == "only" {
        negated = lower == "not";
        ident = cursor.expect_ident()?;
    }
    let media_type = match ident.to_ascii_lowercase().as_str() {
        "all" => MediaTypeMatch::All,
        "screen" => MediaTypeMatch::Screen,
        "print" => MediaTypeMatch::Print,
        "only" | "not" | "and" | "or" | "layer" => return Err(cursor.error("reserved media type")),
        other => MediaTypeMatch::Other(other.to_string()),
    };
    let condition = if cursor.expect_ident_matching("and").is_ok() {
        Some(parse_condition(cursor, &parse_media_feature, false)?)
    } else {
        None
    };
    Ok(MediaQuery {
        negated,
        media_type,
        condition,
    })
}

/// Parses a condition (`not`, `and`, `or`, parenthesized features). `allow_or` is false after
/// a media type.
///
/// # Errors
///
/// Fails on invalid syntax.
pub fn parse_condition<F>(
    cursor: &mut Cursor<'_>,
    feature: &dyn Fn(&mut Cursor<'_>) -> ParseResult<F>,
    allow_or: bool,
) -> ParseResult<Condition<F>> {
    if cursor.expect_ident_matching("not").is_ok() {
        return Ok(Condition::Not(Box::new(parse_in_parens(cursor, feature)?)));
    }
    let first = parse_in_parens(cursor, feature)?;
    let mut items = vec![first];
    let mut operator: Option<bool> = None;
    loop {
        let state = cursor.state();
        let Ok(word) = cursor.expect_ident() else {
            break;
        };
        let is_and = match word.to_ascii_lowercase().as_str() {
            "and" => true,
            "or" if allow_or => false,
            _ => {
                cursor.reset(state);
                break;
            }
        };
        if operator.is_some_and(|op| op != is_and) {
            return Err(cursor.error("mixed and/or without parentheses"));
        }
        operator = Some(is_and);
        items.push(parse_in_parens(cursor, feature)?);
    }
    Ok(match operator {
        None => items.pop().unwrap_or(Condition::GeneralEnclosed),
        Some(true) => Condition::And(items),
        Some(false) => Condition::Or(items),
    })
}

fn parse_in_parens<F>(
    cursor: &mut Cursor<'_>,
    feature: &dyn Fn(&mut Cursor<'_>) -> ParseResult<F>,
) -> ParseResult<Condition<F>> {
    let span = cursor.current_span();
    match cursor.next() {
        Some(ComponentValue::Block(block)) if block.kind == BlockKind::Paren => {
            let mut inner = Cursor::of_block(block);
            if let Ok(condition) = inner.try_parse(|c| {
                let condition = parse_condition(c, feature, true)?;
                c.expect_exhausted()?;
                Ok::<_, ParseError>(condition)
            }) {
                return Ok(condition);
            }
            let mut inner = Cursor::of_block(block);
            if let Ok(parsed) = inner.try_parse(|c| {
                let parsed = feature(c)?;
                c.expect_exhausted()?;
                Ok::<_, ParseError>(parsed)
            }) {
                return Ok(Condition::Feature(parsed));
            }
            Ok(Condition::GeneralEnclosed)
        }
        Some(ComponentValue::Function(_)) => Ok(Condition::GeneralEnclosed),
        _ => Err(ParseError::new(span, "expected a parenthesized condition")),
    }
}

fn parse_range_operator(cursor: &mut Cursor<'_>) -> ParseResult<RangeOperator> {
    cursor.try_parse(|cursor| {
        let first = cursor.next_token()?.clone();
        let base = match first {
            Token::Delim('<') => RangeOperator::Less,
            Token::Delim('>') => RangeOperator::Greater,
            Token::Delim('=') => return Ok(RangeOperator::Equal),
            _ => return Err(cursor.error("expected a comparison")),
        };
        // `<=` / `>=` must be adjacent.
        if cursor
            .peek_including_whitespace()
            .is_some_and(|v| v.is_token(&Token::Delim('=')))
        {
            cursor.next_including_whitespace();
            return Ok(match base {
                RangeOperator::Less => RangeOperator::LessEqual,
                _ => RangeOperator::GreaterEqual,
            });
        }
        Ok(base)
    })
}

/// Parses a feature value of any kind.
fn parse_feature_value(cursor: &mut Cursor<'_>) -> ParseResult<FeatureValue> {
    if let Ok(length) = cursor.try_parse(|c| Length::parse(c, LengthOptions::default())) {
        return Ok(FeatureValue::Length(length));
    }
    if let Ok(resolution) = cursor.try_parse(|c| parse_dimension(c, UnitCategory::Resolution)) {
        return Ok(FeatureValue::Resolution(resolution));
    }
    if let Ok(number) = cursor.try_parse(parse_number) {
        if let Ok(denominator) = cursor.try_parse(|c| {
            c.expect_delim('/')?;
            parse_number(c)
        }) {
            return Ok(FeatureValue::Ratio(number, denominator));
        }
        return Ok(FeatureValue::Number(number));
    }
    if let Ok(integer) = cursor.try_parse(parse_integer) {
        return Ok(FeatureValue::Number(f64::from(integer)));
    }
    let ident = cursor.expect_ident()?;
    Ok(FeatureValue::Ident(ident.to_ascii_lowercase()))
}

/// The value type a media feature accepts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FeatureKind {
    Length,
    Ratio,
    Integer,
    Resolution,
    Keyword(&'static [&'static str]),
}

fn feature_kind(name: &str) -> Option<(FeatureKind, bool)> {
    // (kind, is_range)
    Some(match name {
        "width" | "height" | "device-width" | "device-height" => (FeatureKind::Length, true),
        "aspect-ratio" | "device-aspect-ratio" => (FeatureKind::Ratio, true),
        "color" | "color-index" | "monochrome" => (FeatureKind::Integer, true),
        "resolution" => (FeatureKind::Resolution, true),
        "orientation" => (FeatureKind::Keyword(&["portrait", "landscape"]), false),
        "grid" => (FeatureKind::Integer, false),
        "scan" => (FeatureKind::Keyword(&["interlace", "progressive"]), false),
        "update" => (FeatureKind::Keyword(&["none", "slow", "fast"]), false),
        "hover" | "any-hover" => (FeatureKind::Keyword(&["none", "hover"]), false),
        "pointer" | "any-pointer" => (FeatureKind::Keyword(&["none", "coarse", "fine"]), false),
        "prefers-color-scheme" => (FeatureKind::Keyword(&["light", "dark"]), false),
        "prefers-reduced-motion" | "prefers-reduced-transparency" | "prefers-reduced-data" => {
            (FeatureKind::Keyword(&["no-preference", "reduce"]), false)
        }
        "prefers-contrast" => (
            FeatureKind::Keyword(&["no-preference", "more", "less", "custom"]),
            false,
        ),
        "forced-colors" => (FeatureKind::Keyword(&["none", "active"]), false),
        "inverted-colors" => (FeatureKind::Keyword(&["none", "inverted"]), false),
        "scripting" => (
            FeatureKind::Keyword(&["none", "initial-only", "enabled"]),
            false,
        ),
        "color-gamut" => (FeatureKind::Keyword(&["srgb", "p3", "rec2020"]), false),
        "dynamic-range" | "video-dynamic-range" => {
            (FeatureKind::Keyword(&["standard", "high"]), false)
        }
        "display-mode" => (
            FeatureKind::Keyword(&[
                "fullscreen",
                "standalone",
                "minimal-ui",
                "browser",
                "picture-in-picture",
            ]),
            false,
        ),
        "overflow-block" => (FeatureKind::Keyword(&["none", "scroll", "paged"]), false),
        "overflow-inline" => (FeatureKind::Keyword(&["none", "scroll"]), false),
        _ => return None,
    })
}

fn value_fits(kind: FeatureKind, value: &FeatureValue) -> bool {
    match (kind, value) {
        (FeatureKind::Length, FeatureValue::Length(_))
        | (FeatureKind::Resolution, FeatureValue::Resolution(_))
        | (FeatureKind::Ratio, FeatureValue::Ratio(..)) => true,
        (FeatureKind::Ratio, FeatureValue::Number(n)) => *n >= 0.0,
        (FeatureKind::Integer, FeatureValue::Number(n)) => n.fract() == 0.0 && *n >= 0.0,
        (FeatureKind::Keyword(allowed), FeatureValue::Ident(ident)) => {
            allowed.contains(&ident.as_str())
        }
        // `resolution: infinite`.
        (FeatureKind::Resolution, FeatureValue::Ident(ident)) => ident == "infinite",
        _ => false,
    }
}

/// Parses the inside of a media feature's parentheses.
///
/// # Errors
///
/// Fails when the feature is unknown or its value invalid.
pub fn parse_media_feature(cursor: &mut Cursor<'_>) -> ParseResult<MediaFeature> {
    parse_feature_generic(cursor, &feature_kind)
}

/// Feature parsing shared by media and container queries.
fn parse_feature_generic(
    cursor: &mut Cursor<'_>,
    kinds: &dyn Fn(&str) -> Option<(FeatureKind, bool)>,
) -> ParseResult<MediaFeature> {
    // `name`, `name: value`, `name op value`.
    if let Ok(feature) = cursor.try_parse(|cursor| {
        let raw = cursor.expect_ident()?.to_ascii_lowercase();
        if cursor.is_exhausted() {
            let (_, _) = kinds(&raw).ok_or_else(|| cursor.error("unknown feature"))?;
            return Ok(MediaFeature {
                name: raw,
                test: FeatureTest::Boolean,
            });
        }
        if cursor.expect_token(&Token::Colon).is_ok() {
            let prefixed = raw
                .strip_prefix("min-")
                .map(|rest| (rest.to_string(), RangeOperator::GreaterEqual))
                .or_else(|| {
                    raw.strip_prefix("max-")
                        .map(|rest| (rest.to_string(), RangeOperator::LessEqual))
                });
            let (name, operator) = prefixed.unwrap_or((raw, RangeOperator::Equal));
            let (kind, range) = kinds(&name).ok_or_else(|| cursor.error("unknown feature"))?;
            if operator != RangeOperator::Equal && !range {
                return Err(cursor.error("min-/max- on a discrete feature"));
            }
            let value = parse_feature_value(cursor)?;
            if !value_fits(kind, &value) {
                return Err(cursor.error("invalid feature value"));
            }
            return Ok(MediaFeature {
                name,
                test: FeatureTest::Compare(operator, value),
            });
        }
        let (kind, range) = kinds(&raw).ok_or_else(|| cursor.error("unknown feature"))?;
        if !range {
            return Err(cursor.error("range syntax on a discrete feature"));
        }
        let operator = parse_range_operator(cursor)?;
        let value = parse_feature_value(cursor)?;
        if !value_fits(kind, &value) {
            return Err(cursor.error("invalid feature value"));
        }
        Ok(MediaFeature {
            name: raw,
            test: FeatureTest::Range {
                left: None,
                right: Some((operator, value)),
            },
        })
    }) {
        return Ok(feature);
    }
    // `value op name [op value]`.
    let left_value = parse_feature_value(cursor)?;
    let left_op = parse_range_operator(cursor)?;
    let name = cursor.expect_ident()?.to_ascii_lowercase();
    let (kind, range) = kinds(&name).ok_or_else(|| cursor.error("unknown feature"))?;
    if !range || !value_fits(kind, &left_value) {
        return Err(cursor.error("invalid range"));
    }
    let right = if cursor.is_exhausted() {
        None
    } else {
        let op = parse_range_operator(cursor)?;
        // Both operators must point the same way.
        let less = |o: RangeOperator| matches!(o, RangeOperator::Less | RangeOperator::LessEqual);
        let greater =
            |o: RangeOperator| matches!(o, RangeOperator::Greater | RangeOperator::GreaterEqual);
        if !((less(left_op) && less(op)) || (greater(left_op) && greater(op))) {
            return Err(cursor.error("mismatched range operators"));
        }
        let value = parse_feature_value(cursor)?;
        if !value_fits(kind, &value) {
            return Err(cursor.error("invalid feature value"));
        }
        Some((op, value))
    };
    Ok(MediaFeature {
        name,
        test: FeatureTest::Range {
            left: Some((left_value, left_op)),
            right,
        },
    })
}

/// A device value a feature compares against.
enum Actual<'a> {
    Number(f64),
    Keyword(&'a str),
}

fn numeric(value: &FeatureValue, context: &LengthContext) -> Option<f64> {
    match value {
        FeatureValue::Length(length) => Some(length.to_px(context)),
        FeatureValue::Number(n) => Some(*n),
        FeatureValue::Ratio(a, b) => Some(if *b == 0.0 { f64::INFINITY } else { a / b }),
        FeatureValue::Resolution(r) => Some(*r),
        FeatureValue::Ident(ident) if ident == "infinite" => Some(f64::INFINITY),
        FeatureValue::Ident(_) => None,
    }
}

/// Evaluates a feature test against an actual value.
fn evaluate_test(test: &FeatureTest, actual: &Actual<'_>, context: &LengthContext) -> Kleene {
    match (test, actual) {
        (FeatureTest::Boolean, Actual::Number(n)) => Kleene::from_bool(*n != 0.0),
        (FeatureTest::Boolean, Actual::Keyword(k)) => {
            Kleene::from_bool(*k != "none" && *k != "no-preference")
        }
        (FeatureTest::Compare(op, value), Actual::Number(n)) => numeric(value, context)
            .map_or(Kleene::Unknown, |expected| {
                Kleene::from_bool(op.flip().holds(expected, *n))
            }),
        (FeatureTest::Compare(_, FeatureValue::Ident(ident)), Actual::Keyword(k)) => {
            Kleene::from_bool(ident == k)
        }
        (FeatureTest::Range { left, right }, Actual::Number(n)) => {
            let mut result = true;
            if let Some((value, op)) = left {
                let Some(v) = numeric(value, context) else {
                    return Kleene::Unknown;
                };
                result &= op.holds(v, *n);
            }
            if let Some((op, value)) = right {
                let Some(v) = numeric(value, context) else {
                    return Kleene::Unknown;
                };
                result &= op.holds(*n, v);
            }
            Kleene::from_bool(result)
        }
        _ => Kleene::Unknown,
    }
}

/// Evaluates a media condition.
#[must_use]
pub fn evaluate_media(condition: &MediaCondition, device: &Device) -> Kleene {
    evaluate_condition(condition, &|feature| {
        evaluate_media_feature(feature, device)
    })
}

/// Evaluates any condition with a feature evaluator.
pub fn evaluate_condition<F>(condition: &Condition<F>, feature: &dyn Fn(&F) -> Kleene) -> Kleene {
    match condition {
        Condition::Not(inner) => evaluate_condition(inner, feature).not(),
        Condition::And(items) => Kleene::and(items.iter().map(|c| evaluate_condition(c, feature))),
        Condition::Or(items) => Kleene::or(items.iter().map(|c| evaluate_condition(c, feature))),
        Condition::Feature(f) => feature(f),
        Condition::GeneralEnclosed => Kleene::Unknown,
    }
}

const fn pointer_name(pointer: Pointer) -> &'static str {
    match pointer {
        Pointer::None => "none",
        Pointer::Coarse => "coarse",
        Pointer::Fine => "fine",
    }
}

#[allow(clippy::too_many_lines)]
// One arm per media feature.
fn evaluate_media_feature(feature: &MediaFeature, device: &Device) -> Kleene {
    let context = device.media_length_context();
    let bool_keyword = |on: bool, yes: &'static str, no: &'static str| if on { yes } else { no };
    let actual = match feature.name.as_str() {
        "width" => Actual::Number(device.viewport_width),
        "height" => Actual::Number(device.viewport_height),
        "device-width" => Actual::Number(device.device_width),
        "device-height" => Actual::Number(device.device_height),
        "aspect-ratio" => {
            Actual::Number(device.viewport_width / device.viewport_height.max(f64::MIN_POSITIVE))
        }
        "device-aspect-ratio" => {
            Actual::Number(device.device_width / device.device_height.max(f64::MIN_POSITIVE))
        }
        "color" => Actual::Number(f64::from(device.color_bits)),
        "color-index" => Actual::Number(f64::from(device.color_index)),
        "monochrome" => Actual::Number(f64::from(device.monochrome_bits)),
        "resolution" => Actual::Number(device.resolution_dppx),
        "grid" => Actual::Number(if device.grid { 1.0 } else { 0.0 }),
        "orientation" => Actual::Keyword(bool_keyword(
            device.viewport_height >= device.viewport_width,
            "portrait",
            "landscape",
        )),
        "scan" => Actual::Keyword("progressive"),
        "update" => Actual::Keyword(match device.update {
            Update::None => "none",
            Update::Slow => "slow",
            Update::Fast => "fast",
        }),
        "hover" => Actual::Keyword(bool_keyword(device.hover, "hover", "none")),
        "any-hover" => Actual::Keyword(bool_keyword(device.any_hover, "hover", "none")),
        "pointer" => Actual::Keyword(pointer_name(device.pointer)),
        "any-pointer" => {
            // `any-pointer: coarse` matches when any input is coarse; approximate with the best
            // and primary inputs.
            if let FeatureTest::Compare(_, FeatureValue::Ident(wanted)) = &feature.test {
                let any = [device.any_pointer, device.pointer]
                    .iter()
                    .any(|p| pointer_name(*p) == wanted);
                return Kleene::from_bool(any);
            }
            Actual::Keyword(pointer_name(device.any_pointer))
        }
        "prefers-color-scheme" => Actual::Keyword(match device.prefers_color_scheme {
            ColorScheme::Light => "light",
            ColorScheme::Dark => "dark",
        }),
        "prefers-reduced-motion" => Actual::Keyword(bool_keyword(
            device.prefers_reduced_motion,
            "reduce",
            "no-preference",
        )),
        "prefers-reduced-transparency" => Actual::Keyword(bool_keyword(
            device.prefers_reduced_transparency,
            "reduce",
            "no-preference",
        )),
        "prefers-reduced-data" => Actual::Keyword(bool_keyword(
            device.prefers_reduced_data,
            "reduce",
            "no-preference",
        )),
        "prefers-contrast" => Actual::Keyword(match device.prefers_contrast {
            Contrast::NoPreference => "no-preference",
            Contrast::More => "more",
            Contrast::Less => "less",
            Contrast::Custom => "custom",
        }),
        "forced-colors" => Actual::Keyword(bool_keyword(device.forced_colors, "active", "none")),
        "inverted-colors" => {
            Actual::Keyword(bool_keyword(device.inverted_colors, "inverted", "none"))
        }
        "scripting" => Actual::Keyword(match device.scripting {
            Scripting::None => "none",
            Scripting::InitialOnly => "initial-only",
            Scripting::Enabled => "enabled",
        }),
        "color-gamut" => {
            // Matches the device gamut and every smaller one.
            if let FeatureTest::Compare(_, FeatureValue::Ident(wanted)) = &feature.test {
                let rank = |name: &str| match name {
                    "srgb" => 0,
                    "p3" => 1,
                    _ => 2,
                };
                let device_rank = match device.color_gamut {
                    ColorGamut::Srgb => 0,
                    ColorGamut::P3 => 1,
                    ColorGamut::Rec2020 => 2,
                };
                return Kleene::from_bool(rank(wanted) <= device_rank);
            }
            Actual::Keyword("srgb")
        }
        "dynamic-range" | "video-dynamic-range" => {
            if let FeatureTest::Compare(_, FeatureValue::Ident(wanted)) = &feature.test {
                return Kleene::from_bool(wanted == "standard" || device.high_dynamic_range);
            }
            Actual::Keyword("standard")
        }
        "display-mode" => Actual::Keyword(device.display_mode.as_str()),
        "overflow-block" => Actual::Keyword(device.overflow_block.as_str()),
        "overflow-inline" => Actual::Keyword(device.overflow_inline.as_str()),
        _ => return Kleene::Unknown,
    };
    evaluate_test(&feature.test, &actual, &context)
}

// --- Container queries ---

fn container_feature_kind(name: &str) -> Option<(FeatureKind, bool)> {
    Some(match name {
        "width" | "height" | "inline-size" | "block-size" => (FeatureKind::Length, true),
        "aspect-ratio" => (FeatureKind::Ratio, true),
        "orientation" => (FeatureKind::Keyword(&["portrait", "landscape"]), false),
        _ => return None,
    })
}

/// A container query feature: a size feature or a `style()` query.
#[derive(Debug, Clone, PartialEq)]
pub enum ContainerFeature {
    /// A size feature.
    Size(MediaFeature),
    /// `style(--name: value)` or `style(--name)`; the value is kept as CSS text.
    Style {
        /// The custom property name.
        name: String,
        /// The value to compare, if any.
        value: Option<String>,
    },
}

/// A container condition.
pub type ContainerCondition = Condition<ContainerFeature>;

/// Parses a container feature (the inside of parentheses, or a `style()` function's
/// arguments handled by the caller).
fn parse_container_feature(cursor: &mut Cursor<'_>) -> ParseResult<ContainerFeature> {
    parse_feature_generic(cursor, &container_feature_kind).map(ContainerFeature::Size)
}

/// Parses a container condition, including `style()` queries.
///
/// # Errors
///
/// Fails on invalid syntax.
pub fn parse_container_condition(cursor: &mut Cursor<'_>) -> ParseResult<ContainerCondition> {
    // `style()` queries appear as functions, which the generic parser treats as general
    // enclosed; pre-scan for them.
    parse_condition_with_style(cursor)
}

fn parse_condition_with_style(cursor: &mut Cursor<'_>) -> ParseResult<ContainerCondition> {
    if cursor.expect_ident_matching("not").is_ok() {
        return Ok(Condition::Not(Box::new(container_in_parens(cursor)?)));
    }
    let mut items = vec![container_in_parens(cursor)?];
    let mut operator: Option<bool> = None;
    loop {
        let state = cursor.state();
        let Ok(word) = cursor.expect_ident() else {
            break;
        };
        let is_and = match word.to_ascii_lowercase().as_str() {
            "and" => true,
            "or" => false,
            _ => {
                cursor.reset(state);
                break;
            }
        };
        if operator.is_some_and(|op| op != is_and) {
            return Err(cursor.error("mixed and/or"));
        }
        operator = Some(is_and);
        items.push(container_in_parens(cursor)?);
    }
    Ok(match operator {
        None => items.pop().unwrap_or(Condition::GeneralEnclosed),
        Some(true) => Condition::And(items),
        Some(false) => Condition::Or(items),
    })
}

fn container_in_parens(cursor: &mut Cursor<'_>) -> ParseResult<ContainerCondition> {
    let span = cursor.current_span();
    match cursor.next() {
        Some(ComponentValue::Function(function)) if function.name.eq_ignore_ascii_case("style") => {
            let mut inner = Cursor::of_function(function);
            let name = inner.expect_ident()?.to_string();
            if !name.starts_with("--") {
                return Ok(Condition::GeneralEnclosed);
            }
            let value = if inner.expect_token(&Token::Colon).is_ok() {
                Some(crate::syntax::to_css(inner.remaining()).trim().to_string())
            } else {
                None
            };
            Ok(Condition::Feature(ContainerFeature::Style { name, value }))
        }
        Some(ComponentValue::Block(block)) if block.kind == BlockKind::Paren => {
            let mut inner = Cursor::of_block(block);
            if let Ok(condition) = inner.try_parse(|c| {
                let condition = parse_condition_with_style(c)?;
                c.expect_exhausted()?;
                Ok::<_, ParseError>(condition)
            }) {
                return Ok(condition);
            }
            let mut inner = Cursor::of_block(block);
            if let Ok(feature) = inner.try_parse(|c| {
                let feature = parse_container_feature(c)?;
                c.expect_exhausted()?;
                Ok::<_, ParseError>(feature)
            }) {
                return Ok(Condition::Feature(feature));
            }
            Ok(Condition::GeneralEnclosed)
        }
        Some(ComponentValue::Function(_)) => Ok(Condition::GeneralEnclosed),
        _ => Err(ParseError::new(span, "expected a container condition")),
    }
}

/// What a container query is evaluated against.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct QueryContainer {
    /// Content-box width in px, when the container has inline-axis size containment.
    pub width: Option<f64>,
    /// Content-box height in px, when it has block-axis size containment.
    pub height: Option<f64>,
    /// Whether the container's writing mode is vertical.
    pub vertical: bool,
}

/// Evaluates a container condition against a container's size; `style()` queries use
/// `custom_property` to read the container's computed custom properties.
#[must_use]
pub fn evaluate_container(
    condition: &ContainerCondition,
    container: &QueryContainer,
    context: &LengthContext,
    custom_property: &dyn Fn(&str) -> Option<String>,
) -> Kleene {
    evaluate_condition(condition, &|feature| match feature {
        ContainerFeature::Style { name, value } => {
            let actual = custom_property(name);
            match value {
                None => Kleene::from_bool(actual.is_some()),
                Some(expected) => {
                    Kleene::from_bool(actual.is_some_and(|actual| actual.trim() == expected))
                }
            }
        }
        ContainerFeature::Size(feature) => {
            let (inline, block) = if container.vertical {
                (container.height, container.width)
            } else {
                (container.width, container.height)
            };
            let actual = match feature.name.as_str() {
                "width" => container.width,
                "height" => container.height,
                "inline-size" => inline,
                "block-size" => block,
                "aspect-ratio" => match (container.width, container.height) {
                    (Some(w), Some(h)) if h > 0.0 => Some(w / h),
                    _ => None,
                },
                "orientation" => {
                    let (Some(w), Some(h)) = (container.width, container.height) else {
                        return Kleene::Unknown;
                    };
                    let keyword = if h >= w { "portrait" } else { "landscape" };
                    return evaluate_test(&feature.test, &Actual::Keyword(keyword), context);
                }
                _ => None,
            };
            actual.map_or(Kleene::Unknown, |value| {
                evaluate_test(&feature.test, &Actual::Number(value), context)
            })
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn matches(query: &str, device: &Device) -> bool {
        MediaQueryList::parse_str(query).matches(device)
    }

    #[test]
    fn media_types_and_features() {
        let device = Device::with_viewport(800.0, 600.0);
        assert!(matches("", &device));
        assert!(matches("all", &device));
        assert!(matches("screen", &device));
        assert!(!matches("print", &device));
        assert!(matches("not print", &device));
        assert!(matches("only screen and (min-width: 500px)", &device));
        assert!(!matches("screen and (max-width: 500px)", &device));
        assert!(matches("(width: 800px)", &device));
        assert!(matches("(min-width: 40em)", &device));
        assert!(!matches("(min-width: 60em)", &device));
        assert!(matches("(orientation: landscape)", &device));
        assert!(matches("(aspect-ratio: 4/3)", &device));
        assert!(matches("(min-aspect-ratio: 1)", &device));
        assert!(matches("(color)", &device));
        assert!(!matches("(monochrome)", &device));
        assert!(matches("(hover: hover) and (pointer: fine)", &device));
        assert!(matches("(prefers-color-scheme: light)", &device));
        assert!(matches("(min-resolution: 1dppx)", &device));
        assert!(matches("(resolution: 96dpi)", &device));
        assert!(matches("print, screen", &device));
    }

    #[test]
    fn range_syntax() {
        let device = Device::with_viewport(800.0, 600.0);
        assert!(matches("(width >= 800px)", &device));
        assert!(!matches("(width > 800px)", &device));
        assert!(matches("(400px < width <= 800px)", &device));
        assert!(!matches("(400px < width < 800px)", &device));
        assert!(matches("(1000px > width > 100px)", &device));
        assert!(matches("(height < calc(50em))", &device));
        assert!(!matches("(400px < width > 100px)", &device));
    }

    #[test]
    fn logic_and_errors() {
        let device = Device::with_viewport(800.0, 600.0);
        assert!(matches("not (width < 100px)", &device));
        assert!(matches("(width < 100px) or (height > 100px)", &device));
        assert!(!matches("(width < 100px) and (height > 100px)", &device));
        // Mixed and/or is invalid and becomes `not all`.
        assert!(!matches(
            "(width > 1px) and (height > 1px) or (color)",
            &device
        ));
        // Unknown features are unknown: false, and `not unknown` is unknown too.
        assert!(!matches("(unknown-feature)", &device));
        assert!(!matches("not (unknown-feature)", &device));
        assert!(matches("(unknown-feature), screen", &device));
        assert!(!matches("tv", &device));
        assert!(!matches("and", &device));
        assert!(!matches("(min-orientation: portrait)", &device));
        assert!(!matches("(width: 1deg)", &device));
    }

    #[test]
    fn user_preferences() {
        let device = Device {
            prefers_color_scheme: ColorScheme::Dark,
            prefers_reduced_motion: true,
            pointer: Pointer::Coarse,
            hover: false,
            ..Device::default()
        };
        assert!(matches("(prefers-color-scheme: dark)", &device));
        assert!(matches("(prefers-reduced-motion)", &device));
        assert!(matches("(prefers-reduced-motion: reduce)", &device));
        assert!(matches("(pointer: coarse)", &device));
        assert!(matches("(hover: none)", &device));
        assert!(!matches("(hover)", &device));
    }

    #[test]
    fn container_conditions() {
        let parse = |text: &str| {
            let values = crate::syntax::parse_component_values(text);
            let mut cursor = Cursor::new(&values);
            parse_container_condition(&mut cursor).expect(text)
        };
        let container = QueryContainer {
            width: Some(500.0),
            height: None,
            vertical: false,
        };
        let context = Device::default().media_length_context();
        let custom = |name: &str| (name == "--theme").then(|| "dark".to_string());
        let eval = |text: &str| evaluate_container(&parse(text), &container, &context, &custom);
        assert_eq!(eval("(min-width: 400px)"), Kleene::True);
        assert_eq!(eval("(inline-size > 600px)"), Kleene::False);
        assert_eq!(eval("(height > 1px)"), Kleene::Unknown);
        assert_eq!(eval("style(--theme: dark)"), Kleene::True);
        assert_eq!(eval("style(--theme: light) or (width > 1px)"), Kleene::True);
    }
}
