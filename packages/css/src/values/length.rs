//! Lengths and length-percentages: specified forms, resolution context and computed forms.

use std::sync::Arc;

use crate::syntax::{ComponentValue, Cursor, ParseError, ParseResult, Token};

use super::calc::{
    CalcNode, CalcOptions, Leaf, LeafResolver, PercentMode, is_math_function, parse_math_function,
};
use super::units::{Unit, UnitCategory};

/// Font metrics used by font-relative units, in CSS px.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FontMetrics {
    /// The font size (`em`).
    pub font_size: f64,
    /// The x-height (`ex`).
    pub x_height: f64,
    /// The advance of "0" (`ch`).
    pub zero_advance: f64,
    /// The cap height (`cap`).
    pub cap_height: f64,
    /// The advance of "水" (`ic`).
    pub ideographic_advance: f64,
    /// The computed line height (`lh`).
    pub line_height: f64,
}

impl FontMetrics {
    /// Approximate metrics for a font size, as browsers use when the font lacks data.
    #[must_use]
    pub fn approximate(font_size: f64) -> Self {
        Self {
            font_size,
            x_height: font_size * 0.5,
            zero_advance: font_size * 0.5,
            cap_height: font_size * 0.7,
            ideographic_advance: font_size,
            line_height: font_size * 1.2,
        }
    }
}

/// The size of a query container, in CSS px, for container query units.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ContainerSize {
    /// Inline size, if the container has size containment in that axis.
    pub width: Option<f64>,
    /// Block size, if the container has size containment in that axis.
    pub height: Option<f64>,
}

/// Everything length units resolve against.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LengthContext {
    /// The element's font.
    pub font: FontMetrics,
    /// The root element's font.
    pub root_font: FontMetrics,
    /// The viewport width.
    pub viewport_width: f64,
    /// The viewport height.
    pub viewport_height: f64,
    /// Whether the writing mode is vertical (for `vi`, `vb`, `cqi`, `cqb`).
    pub vertical: bool,
    /// The nearest container's size for container units; viewport (small) units otherwise.
    pub container: Option<ContainerSize>,
}

impl LengthContext {
    /// Resolves a length unit to px.
    #[must_use]
    pub fn unit_to_px(&self, value: f64, unit: Unit) -> f64 {
        if let Some(px) = unit.to_canonical(value) {
            return px;
        }
        let (vw, vh) = (self.viewport_width / 100.0, self.viewport_height / 100.0);
        let (vi, vb) = if self.vertical { (vh, vw) } else { (vw, vh) };
        let container_w = self
            .container
            .and_then(|c| c.width)
            .map_or(vw, |w| w / 100.0);
        let container_h = self
            .container
            .and_then(|c| c.height)
            .map_or(vh, |h| h / 100.0);
        let (ci, cb) = if self.vertical {
            (container_h, container_w)
        } else {
            (container_w, container_h)
        };
        value
            * match unit {
                Unit::Em => self.font.font_size,
                Unit::Rem => self.root_font.font_size,
                Unit::Ex => self.font.x_height,
                Unit::Rex => self.root_font.x_height,
                Unit::Cap => self.font.cap_height,
                Unit::Rcap => self.root_font.cap_height,
                Unit::Ch => self.font.zero_advance,
                Unit::Rch => self.root_font.zero_advance,
                Unit::Ic => self.font.ideographic_advance,
                Unit::Ric => self.root_font.ideographic_advance,
                Unit::Lh => self.font.line_height,
                Unit::Rlh => self.root_font.line_height,
                Unit::Vw | Unit::Svw | Unit::Lvw | Unit::Dvw => vw,
                Unit::Vh | Unit::Svh | Unit::Lvh | Unit::Dvh => vh,
                Unit::Vi | Unit::Svi | Unit::Lvi | Unit::Dvi => vi,
                Unit::Vb | Unit::Svb | Unit::Lvb | Unit::Dvb => vb,
                Unit::Vmin | Unit::Svmin | Unit::Lvmin | Unit::Dvmin => vw.min(vh),
                Unit::Vmax | Unit::Svmax | Unit::Lvmax | Unit::Dvmax => vw.max(vh),
                Unit::Cqw => container_w,
                Unit::Cqh => container_h,
                Unit::Cqi => ci,
                Unit::Cqb => cb,
                Unit::Cqmin => ci.min(cb),
                Unit::Cqmax => ci.max(cb),
                _ => 0.0,
            }
    }
}

impl LeafResolver for LengthContext {
    fn resolve(&self, leaf: &Leaf) -> Option<f64> {
        match *leaf {
            Leaf::Number(value) => Some(value),
            Leaf::Percentage(_) => None,
            Leaf::Dimension(value, unit) => {
                if unit.category() == UnitCategory::Length {
                    Some(self.unit_to_px(value, unit))
                } else {
                    unit.to_canonical(value)
                }
            }
        }
    }
}

/// Options for parsing lengths.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct LengthOptions {
    /// Reject negative values (math results are clamped at computed-value time instead).
    pub non_negative: bool,
}

/// A specified `<length>`.
#[derive(Debug, Clone, PartialEq)]
pub enum Length {
    /// A dimension (unitless zero is `0px`).
    Dimension(f64, Unit),
    /// A math function.
    Calc(Arc<CalcNode>),
}

/// A specified `<length-percentage>`.
#[derive(Debug, Clone, PartialEq)]
pub enum LengthPercentage {
    /// A dimension.
    Dimension(f64, Unit),
    /// A percentage as written (50 for 50%).
    Percentage(f64),
    /// A math function (possibly with percentages).
    Calc(Arc<CalcNode>),
}

impl Length {
    /// Zero.
    pub const ZERO: Self = Self::Dimension(0.0, Unit::Px);

    /// A px length.
    #[must_use]
    pub const fn px(value: f64) -> Self {
        Self::Dimension(value, Unit::Px)
    }

    /// Parses a `<length>`.
    ///
    /// # Errors
    ///
    /// Fails when the next value is not a valid length.
    pub fn parse(cursor: &mut Cursor<'_>, options: LengthOptions) -> ParseResult<Self> {
        match LengthPercentage::parse_with(cursor, options, false)? {
            LengthPercentage::Dimension(value, unit) => Ok(Self::Dimension(value, unit)),
            LengthPercentage::Calc(node) => Ok(Self::Calc(node)),
            LengthPercentage::Percentage(_) => Err(cursor.error("percentage not allowed")),
        }
    }

    /// Resolves to px.
    #[must_use]
    pub fn to_px(&self, context: &LengthContext) -> f64 {
        match self {
            Self::Dimension(value, unit) => context.unit_to_px(*value, *unit),
            Self::Calc(node) => node.eval(context).unwrap_or(0.0),
        }
    }

    /// Whether resolution needs font metrics.
    #[must_use]
    pub fn is_font_relative(&self) -> bool {
        match self {
            Self::Dimension(_, unit) => unit.is_font_relative(),
            Self::Calc(node) => node.any_leaf(
                &|leaf| matches!(leaf, Leaf::Dimension(_, unit) if unit.is_font_relative()),
            ),
        }
    }
}

impl LengthPercentage {
    /// Zero.
    pub const ZERO: Self = Self::Dimension(0.0, Unit::Px);

    /// Parses a `<length-percentage>`.
    ///
    /// # Errors
    ///
    /// Fails when the next value is not a valid length or percentage.
    pub fn parse(cursor: &mut Cursor<'_>, options: LengthOptions) -> ParseResult<Self> {
        Self::parse_with(cursor, options, true)
    }

    fn parse_with(
        cursor: &mut Cursor<'_>,
        options: LengthOptions,
        allow_percentage: bool,
    ) -> ParseResult<Self> {
        cursor.try_parse(|cursor| {
            let span = cursor.current_span();
            let negative = |value: f64| options.non_negative && value < 0.0;
            match cursor.next() {
                Some(ComponentValue::Token(Token::Dimension { number, unit }, span)) => {
                    let unit = Unit::from_name(unit)
                        .filter(|u| u.category() == UnitCategory::Length)
                        .ok_or_else(|| ParseError::new(*span, "expected a length unit"))?;
                    if negative(number.value) {
                        return Err(ParseError::new(*span, "negative length"));
                    }
                    Ok(Self::Dimension(number.value, unit))
                }
                Some(ComponentValue::Token(Token::Number(number), span)) => {
                    if number.value == 0.0 {
                        Ok(Self::Dimension(0.0, Unit::Px))
                    } else {
                        Err(ParseError::new(*span, "unitless length"))
                    }
                }
                Some(ComponentValue::Token(Token::Percentage(number), span))
                    if allow_percentage =>
                {
                    if negative(number.value) {
                        return Err(ParseError::new(*span, "negative percentage"));
                    }
                    Ok(Self::Percentage(number.value))
                }
                Some(ComponentValue::Function(function)) if is_math_function(&function.name) => {
                    let percent = if allow_percentage {
                        PercentMode::As(UnitCategory::Length)
                    } else {
                        PercentMode::Invalid
                    };
                    let (node, category) = parse_math_function(function, CalcOptions { percent })?;
                    if category != UnitCategory::Length {
                        return Err(ParseError::new(
                            function.span,
                            "math result is not a length",
                        ));
                    }
                    Ok(match node {
                        CalcNode::Leaf(Leaf::Dimension(value, unit)) => {
                            Self::Calc(Arc::new(CalcNode::Leaf(Leaf::Dimension(value, unit))))
                        }
                        other => Self::Calc(Arc::new(other)),
                    })
                }
                _ => Err(ParseError::new(span, "expected a length")),
            }
        })
    }

    /// Computes against a length context: lengths become px, percentages stay.
    #[must_use]
    pub fn compute(&self, context: &LengthContext, clamp: ClampMode) -> ComputedLengthPercentage {
        match self {
            Self::Dimension(value, unit) => {
                ComputedLengthPercentage::Length(clamp.apply(context.unit_to_px(*value, *unit)))
            }
            Self::Percentage(value) => {
                ComputedLengthPercentage::Percentage(clamp.apply(*value / 100.0))
            }
            Self::Calc(node) => compute_calc(node, context, clamp),
        }
    }
}

/// Whether a computed value is clamped to be non-negative.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub enum ClampMode {
    /// Any value.
    #[default]
    All,
    /// Non-negative values only.
    NonNegative,
}

impl ClampMode {
    /// Applies the clamp.
    #[must_use]
    pub const fn apply(self, value: f64) -> f32 {
        #[allow(clippy::cast_possible_truncation)]
        // Computed values are stored as f32 like other engines.
        let value = value as f32;
        let value = if value.is_nan() { 0.0 } else { value };
        match self {
            Self::All => value,
            Self::NonNegative => value.max(0.0),
        }
    }
}

fn compute_calc(
    node: &CalcNode,
    context: &LengthContext,
    clamp: ClampMode,
) -> ComputedLengthPercentage {
    if !node.has_percentage() {
        return ComputedLengthPercentage::Length(clamp.apply(node.eval(context).unwrap_or(0.0)));
    }
    if let Some((length, percent)) = node.linear_parts(context) {
        return ComputedLengthPercentage::Calc(Arc::new(CalcLengthPercentage {
            length: crate::properties::f64_to_f32(length),
            percentage: crate::properties::f64_to_f32(percent / 100.0),
            expression: None,
            clamp,
        }));
    }
    // Absolutize lengths but keep the tree for used-value resolution.
    let resolved = node.map_leaves(&mut |leaf| match *leaf {
        Leaf::Dimension(value, unit) if unit.category() == UnitCategory::Length => {
            Leaf::Dimension(context.unit_to_px(value, unit), Unit::Px)
        }
        other => other,
    });
    ComputedLengthPercentage::Calc(Arc::new(CalcLengthPercentage {
        length: 0.0,
        percentage: 0.0,
        expression: Some(Arc::new(resolved)),
        clamp,
    }))
}

/// A computed `calc()` with percentages: `length + percentage * basis`, or a general
/// expression whose lengths are already px.
#[derive(Debug, Clone, PartialEq)]
pub struct CalcLengthPercentage {
    /// The px part.
    pub length: f32,
    /// The percentage part, as a fraction of the basis.
    pub percentage: f32,
    /// A non-linear expression (with px leaves and percentage leaves), when present.
    pub expression: Option<Arc<CalcNode>>,
    /// The clamp applied to the result.
    pub clamp: ClampMode,
}

/// A computed `<length-percentage>`.
#[derive(Debug, Clone, PartialEq)]
pub enum ComputedLengthPercentage {
    /// px.
    Length(f32),
    /// A fraction of the basis (0.5 for 50%).
    Percentage(f32),
    /// A mix of both.
    Calc(Arc<CalcLengthPercentage>),
}

impl Default for ComputedLengthPercentage {
    fn default() -> Self {
        Self::Length(0.0)
    }
}

impl ComputedLengthPercentage {
    /// Zero px.
    pub const ZERO: Self = Self::Length(0.0);

    /// Resolves against a percentage basis in px.
    #[must_use]
    pub fn resolve(&self, basis: f32) -> f32 {
        match self {
            Self::Length(px) => *px,
            Self::Percentage(fraction) => fraction * basis,
            Self::Calc(calc) => {
                let value = calc.expression.as_ref().map_or_else(
                    || f64::from(calc.percentage.mul_add(basis, calc.length)),
                    |expression| {
                        expression
                            .eval(&PercentBasisResolver(f64::from(basis)))
                            .unwrap_or(0.0)
                    },
                );
                calc.clamp.apply(value)
            }
        }
    }

    /// The px value when there is no percentage part.
    #[must_use]
    pub const fn as_length(&self) -> Option<f32> {
        match self {
            Self::Length(px) => Some(*px),
            _ => None,
        }
    }

    /// Whether the value depends on a percentage basis.
    #[must_use]
    pub const fn has_percentage(&self) -> bool {
        !matches!(self, Self::Length(_))
    }

    /// Whether the value is exactly zero.
    #[must_use]
    pub fn is_zero(&self) -> bool {
        matches!(self, Self::Length(v) | Self::Percentage(v) if *v == 0.0)
    }
}

struct PercentBasisResolver(f64);

impl LeafResolver for PercentBasisResolver {
    fn resolve(&self, leaf: &Leaf) -> Option<f64> {
        match *leaf {
            Leaf::Number(value) => Some(value),
            Leaf::Percentage(value) => Some(value / 100.0 * self.0),
            Leaf::Dimension(value, unit) => unit.to_canonical(value),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::syntax::parse_component_values;

    fn context() -> LengthContext {
        LengthContext {
            font: FontMetrics::approximate(20.0),
            root_font: FontMetrics::approximate(16.0),
            viewport_width: 1000.0,
            viewport_height: 500.0,
            vertical: false,
            container: None,
        }
    }

    fn compute(input: &str) -> ComputedLengthPercentage {
        let values = parse_component_values(input);
        let mut cursor = Cursor::new(&values);
        LengthPercentage::parse(&mut cursor, LengthOptions::default())
            .expect(input)
            .compute(&context(), ClampMode::All)
    }

    #[test]
    fn units_resolve() {
        assert_eq!(compute("2em"), ComputedLengthPercentage::Length(40.0));
        assert_eq!(compute("2rem"), ComputedLengthPercentage::Length(32.0));
        assert_eq!(compute("10vw"), ComputedLengthPercentage::Length(100.0));
        assert_eq!(compute("10vmin"), ComputedLengthPercentage::Length(50.0));
        assert_eq!(compute("1in"), ComputedLengthPercentage::Length(96.0));
        assert_eq!(compute("2ch"), ComputedLengthPercentage::Length(20.0));
        assert_eq!(compute("10cqw"), ComputedLengthPercentage::Length(100.0));
        assert_eq!(compute("0"), ComputedLengthPercentage::Length(0.0));
    }

    #[test]
    fn calc_with_percentages() {
        let value = compute("calc(50% + 1em)");
        assert!((value.resolve(200.0) - 120.0).abs() < 1e-4);
        let value = compute("min(50%, 2em)");
        assert!((value.resolve(200.0) - 40.0).abs() < 1e-4);
        assert!((value.resolve(60.0) - 30.0).abs() < 1e-4);
        let value = compute("clamp(10px, 10%, 3em)");
        assert!((value.resolve(1000.0) - 60.0).abs() < 1e-4);
    }

    #[test]
    fn rejects_bad_lengths() {
        for input in ["5", "5deg", "calc(5)", "calc(1px * 2px / 1px * 1px)"] {
            let values = parse_component_values(input);
            let mut cursor = Cursor::new(&values);
            assert!(
                LengthPercentage::parse(&mut cursor, LengthOptions::default()).is_err(),
                "{input}"
            );
        }
        let values = parse_component_values("-1px");
        let mut cursor = Cursor::new(&values);
        assert!(Length::parse(&mut cursor, LengthOptions { non_negative: true }).is_err());
    }
}
