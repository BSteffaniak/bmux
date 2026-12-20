//! Math functions (CSS Values and Units Level 4, section 10): `calc()`, `min()`, `max()`,
//! `clamp()`, stepped values, trigonometry, exponentials and sign-related functions, with
//! typed arithmetic.

use crate::math;
use crate::syntax::{ComponentValue, Cursor, Function, ParseError, ParseResult, Token};

use super::units::{Unit, UnitCategory};

/// The deepest nesting of math expressions accepted.
const MAX_DEPTH: usize = 32;

/// How a percentage resolves in the property being parsed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PercentMode {
    /// Percentages are not allowed.
    Invalid,
    /// Percentages resolve against a value of this category (for example lengths).
    As(UnitCategory),
    /// Percentages are their own type (the result must be a pure percentage, or a number when
    /// the context mixes them, as colour channels do).
    Pure,
}

/// The typed-arithmetic type of an expression: an exponent per base type.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CalcType {
    exponents: [i8; 7],
}

impl CalcType {
    const NUMBER: Self = Self { exponents: [0; 7] };

    const fn index(category: UnitCategory) -> Option<usize> {
        Some(match category {
            UnitCategory::Length => 0,
            UnitCategory::Angle => 1,
            UnitCategory::Time => 2,
            UnitCategory::Frequency => 3,
            UnitCategory::Resolution => 4,
            UnitCategory::Flex => 5,
            UnitCategory::Percentage => 6,
            UnitCategory::Number => return None,
        })
    }

    /// The type of one value of `category`.
    #[must_use]
    pub const fn of(category: UnitCategory) -> Self {
        let mut exponents = [0; 7];
        if let Some(index) = Self::index(category) {
            exponents[index] = 1;
        }
        Self { exponents }
    }

    /// The single category this type matches, if it is a plain (power one) type or a number.
    #[must_use]
    pub fn category(&self) -> Option<UnitCategory> {
        let mut found = UnitCategory::Number;
        for (index, &exponent) in self.exponents.iter().enumerate() {
            match exponent {
                0 => {}
                1 if found == UnitCategory::Number => {
                    found = match index {
                        0 => UnitCategory::Length,
                        1 => UnitCategory::Angle,
                        2 => UnitCategory::Time,
                        3 => UnitCategory::Frequency,
                        4 => UnitCategory::Resolution,
                        5 => UnitCategory::Flex,
                        _ => UnitCategory::Percentage,
                    };
                }
                _ => return None,
            }
        }
        Some(found)
    }

    fn multiply(self, other: Self) -> Option<Self> {
        let mut exponents = [0; 7];
        for (index, slot) in exponents.iter_mut().enumerate() {
            *slot = self.exponents[index].checked_add(other.exponents[index])?;
        }
        Some(Self { exponents })
    }

    fn invert(self) -> Option<Self> {
        let mut exponents = [0; 7];
        for (index, slot) in exponents.iter_mut().enumerate() {
            *slot = self.exponents[index].checked_neg()?;
        }
        Some(Self { exponents })
    }
}

/// How `round()` picks a value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum RoundingStrategy {
    /// To the nearest multiple, halves towards positive infinity.
    Nearest,
    /// Towards positive infinity.
    Up,
    /// Towards negative infinity.
    Down,
    /// Towards zero.
    ToZero,
}

/// A leaf value of a math expression.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Leaf {
    /// A number.
    Number(f64),
    /// A percentage, as written (50 for 50%).
    Percentage(f64),
    /// A dimension.
    Dimension(f64, Unit),
}

/// A math expression tree.
#[derive(Debug, Clone, PartialEq)]
pub enum CalcNode {
    /// A value.
    Leaf(Leaf),
    /// A sum.
    Sum(Vec<Self>),
    /// A product.
    Product(Vec<Self>),
    /// `-x`.
    Negate(Box<Self>),
    /// `1 / x`.
    Invert(Box<Self>),
    /// `min(...)`.
    Min(Vec<Self>),
    /// `max(...)`.
    Max(Vec<Self>),
    /// `clamp(min, value, max)`; `none` bounds are absent.
    Clamp(Option<Box<Self>>, Box<Self>, Option<Box<Self>>),
    /// `round(strategy, value, step)`.
    Round(RoundingStrategy, Box<Self>, Option<Box<Self>>),
    /// `mod(a, b)`.
    Mod(Box<Self>, Box<Self>),
    /// `rem(a, b)`.
    Rem(Box<Self>, Box<Self>),
    /// `abs(x)`.
    Abs(Box<Self>),
    /// `sign(x)`.
    Sign(Box<Self>),
    /// A trigonometric function; `angle` says whether the argument is an angle (else radians as
    /// a number).
    Trig(Trig, Box<Self>, bool),
    /// An inverse trigonometric function, producing degrees.
    InverseTrig(InverseTrig, Box<Self>),
    /// `atan2(y, x)`, producing degrees.
    Atan2(Box<Self>, Box<Self>),
    /// `pow(base, exponent)`.
    Pow(Box<Self>, Box<Self>),
    /// `sqrt(x)`.
    Sqrt(Box<Self>),
    /// `hypot(...)`.
    Hypot(Vec<Self>),
    /// `log(x, base?)`.
    Log(Box<Self>, Option<Box<Self>>),
    /// `exp(x)`.
    Exp(Box<Self>),
}

/// `sin`, `cos`, `tan`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Trig {
    /// Sine.
    Sin,
    /// Cosine.
    Cos,
    /// Tangent.
    Tan,
}

/// `asin`, `acos`, `atan`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum InverseTrig {
    /// Arc sine.
    Asin,
    /// Arc cosine.
    Acos,
    /// Arc tangent.
    Atan,
}

/// Resolves leaves during evaluation.
pub trait LeafResolver {
    /// The value of a leaf in canonical units (px, deg, s, Hz, dppx), or `None` when it cannot
    /// be resolved here (for example a percentage without a basis).
    fn resolve(&self, leaf: &Leaf) -> Option<f64>;
}

/// Resolves only absolute units; percentages scale by `percent_scale` when given.
#[derive(Debug, Clone, Copy, Default)]
pub struct AbsoluteResolver {
    /// What 100% is, if percentages resolve.
    pub percent_basis: Option<f64>,
}

impl LeafResolver for AbsoluteResolver {
    fn resolve(&self, leaf: &Leaf) -> Option<f64> {
        match *leaf {
            Leaf::Number(value) => Some(value),
            Leaf::Percentage(value) => self.percent_basis.map(|basis| value / 100.0 * basis),
            Leaf::Dimension(value, unit) => unit.to_canonical(value),
        }
    }
}

impl CalcNode {
    /// Evaluates the expression.
    #[must_use]
    #[allow(clippy::too_many_lines)]
    // One arm per math function.
    pub fn eval(&self, resolver: &dyn LeafResolver) -> Option<f64> {
        let eval = |node: &Self| node.eval(resolver);
        Some(match self {
            Self::Leaf(leaf) => resolver.resolve(leaf)?,
            Self::Sum(items) => {
                let mut total = 0.0;
                for item in items {
                    total += eval(item)?;
                }
                total
            }
            Self::Product(items) => {
                let mut total = 1.0;
                for item in items {
                    total *= eval(item)?;
                }
                total
            }
            Self::Negate(inner) => -eval(inner)?,
            Self::Invert(inner) => 1.0 / eval(inner)?,
            Self::Min(items) => {
                let mut best = f64::INFINITY;
                for item in items {
                    let value = eval(item)?;
                    if value.is_nan() {
                        return Some(f64::NAN);
                    }
                    best = best.min(value);
                }
                best
            }
            Self::Max(items) => {
                let mut best = f64::NEG_INFINITY;
                for item in items {
                    let value = eval(item)?;
                    if value.is_nan() {
                        return Some(f64::NAN);
                    }
                    best = best.max(value);
                }
                best
            }
            Self::Clamp(min, value, max) => {
                let mut result = eval(value)?;
                if let Some(max) = max {
                    result = result.min(eval(max)?);
                }
                if let Some(min) = min {
                    result = result.max(eval(min)?);
                }
                result
            }
            Self::Round(strategy, value, step) => {
                let value = eval(value)?;
                let step = match step {
                    Some(step) => eval(step)?,
                    None => 1.0,
                };
                round(*strategy, value, step)
            }
            Self::Mod(a, b) => {
                let (a, b) = (eval(a)?, eval(b)?);
                if b == 0.0 || a.is_infinite() {
                    f64::NAN
                } else if b.is_infinite() {
                    if a == 0.0 || (a > 0.0) == (b > 0.0) {
                        a
                    } else {
                        f64::NAN
                    }
                } else {
                    let r = a % b;
                    if r != 0.0 && (r < 0.0) != (b < 0.0) {
                        r + b
                    } else {
                        r
                    }
                }
            }
            Self::Rem(a, b) => {
                let (a, b) = (eval(a)?, eval(b)?);
                if b == 0.0 || a.is_infinite() {
                    f64::NAN
                } else if b.is_infinite() {
                    a
                } else {
                    a % b
                }
            }
            Self::Abs(inner) => eval(inner)?.abs(),
            Self::Sign(inner) => {
                let value = eval(inner)?;
                if value.is_nan() || value == 0.0 {
                    value
                } else {
                    value.signum()
                }
            }
            Self::Trig(kind, inner, angle) => {
                let mut value = eval(inner)?;
                if *angle {
                    value = value.to_radians();
                }
                match kind {
                    Trig::Sin => math::sin(value),
                    Trig::Cos => math::cos(value),
                    Trig::Tan => math::tan(value),
                }
            }
            Self::InverseTrig(kind, inner) => {
                let value = eval(inner)?;
                let radians = match kind {
                    InverseTrig::Asin => math::asin(value),
                    InverseTrig::Acos => math::acos(value),
                    InverseTrig::Atan => math::atan(value),
                };
                radians.to_degrees()
            }
            Self::Atan2(y, x) => math::atan2(eval(y)?, eval(x)?).to_degrees(),
            Self::Pow(base, exponent) => math::pow(eval(base)?, eval(exponent)?),
            Self::Sqrt(inner) => eval(inner)?.sqrt(),
            Self::Hypot(items) => {
                let mut total = 0.0;
                for item in items {
                    let value = eval(item)?;
                    total = value.mul_add(value, total);
                }
                total.sqrt()
            }
            Self::Log(value, base) => {
                let value = math::ln(eval(value)?);
                match base {
                    Some(base) => value / math::ln(eval(base)?),
                    None => value,
                }
            }
            Self::Exp(inner) => math::exp(eval(inner)?),
        })
    }

    /// Calls `f` on every leaf.
    pub fn for_each_leaf(&self, f: &mut dyn FnMut(&Leaf)) {
        match self {
            Self::Leaf(leaf) => f(leaf),
            Self::Sum(items)
            | Self::Product(items)
            | Self::Min(items)
            | Self::Max(items)
            | Self::Hypot(items) => {
                for item in items {
                    item.for_each_leaf(f);
                }
            }
            Self::Negate(a)
            | Self::Invert(a)
            | Self::Abs(a)
            | Self::Sign(a)
            | Self::Trig(_, a, _)
            | Self::InverseTrig(_, a)
            | Self::Sqrt(a)
            | Self::Exp(a) => a.for_each_leaf(f),
            Self::Clamp(min, value, max) => {
                if let Some(min) = min {
                    min.for_each_leaf(f);
                }
                value.for_each_leaf(f);
                if let Some(max) = max {
                    max.for_each_leaf(f);
                }
            }
            Self::Round(_, a, b) | Self::Log(a, b) => {
                a.for_each_leaf(f);
                if let Some(b) = b {
                    b.for_each_leaf(f);
                }
            }
            Self::Mod(a, b) | Self::Rem(a, b) | Self::Atan2(a, b) | Self::Pow(a, b) => {
                a.for_each_leaf(f);
                b.for_each_leaf(f);
            }
        }
    }

    /// Replaces every leaf with `f(leaf)`.
    #[must_use]
    pub fn map_leaves(&self, f: &mut dyn FnMut(&Leaf) -> Leaf) -> Self {
        let mut map = |node: &Self| Box::new(node.map_leaves(f));
        match self {
            Self::Leaf(leaf) => Self::Leaf(f(leaf)),
            Self::Sum(items) => Self::Sum(items.iter().map(|i| i.map_leaves(f)).collect()),
            Self::Product(items) => Self::Product(items.iter().map(|i| i.map_leaves(f)).collect()),
            Self::Min(items) => Self::Min(items.iter().map(|i| i.map_leaves(f)).collect()),
            Self::Max(items) => Self::Max(items.iter().map(|i| i.map_leaves(f)).collect()),
            Self::Hypot(items) => Self::Hypot(items.iter().map(|i| i.map_leaves(f)).collect()),
            Self::Negate(a) => Self::Negate(map(a)),
            Self::Invert(a) => Self::Invert(map(a)),
            Self::Abs(a) => Self::Abs(map(a)),
            Self::Sign(a) => Self::Sign(map(a)),
            Self::Trig(kind, a, angle) => Self::Trig(*kind, map(a), *angle),
            Self::InverseTrig(kind, a) => Self::InverseTrig(*kind, map(a)),
            Self::Sqrt(a) => Self::Sqrt(map(a)),
            Self::Exp(a) => Self::Exp(map(a)),
            Self::Clamp(min, value, max) => {
                let min = min.as_ref().map(|m| map(m));
                let value = map(value);
                let max = max.as_ref().map(|m| map(m));
                Self::Clamp(min, value, max)
            }
            Self::Round(strategy, a, b) => {
                let a = map(a);
                Self::Round(*strategy, a, b.as_ref().map(|b| map(b)))
            }
            Self::Log(a, b) => {
                let a = map(a);
                Self::Log(a, b.as_ref().map(|b| map(b)))
            }
            Self::Mod(a, b) => {
                let a = map(a);
                Self::Mod(a, map(b))
            }
            Self::Rem(a, b) => {
                let a = map(a);
                Self::Rem(a, map(b))
            }
            Self::Atan2(a, b) => {
                let a = map(a);
                Self::Atan2(a, map(b))
            }
            Self::Pow(a, b) => {
                let a = map(a);
                Self::Pow(a, map(b))
            }
        }
    }

    /// Whether any leaf satisfies `f`.
    #[must_use]
    pub fn any_leaf(&self, f: &dyn Fn(&Leaf) -> bool) -> bool {
        let mut found = false;
        self.for_each_leaf(&mut |leaf| found |= f(leaf));
        found
    }

    /// Whether the expression contains a percentage.
    #[must_use]
    pub fn has_percentage(&self) -> bool {
        self.any_leaf(&|leaf| matches!(leaf, Leaf::Percentage(_)))
    }

    /// Whether every leaf is a number or an absolute unit, so the expression evaluates without
    /// context.
    #[must_use]
    pub fn is_context_free(&self) -> bool {
        !self.any_leaf(&|leaf| match leaf {
            Leaf::Number(_) => false,
            Leaf::Percentage(_) => true,
            Leaf::Dimension(_, unit) => unit.to_canonical(1.0).is_none(),
        })
    }

    /// Splits a linear expression into `(canonical, percentage)` parts, where `percentage` is as
    /// written (50 for 50%). Returns `None` when the expression is not a linear combination.
    #[must_use]
    pub fn linear_parts(&self, resolver: &dyn LeafResolver) -> Option<(f64, f64)> {
        match self {
            Self::Leaf(Leaf::Percentage(value)) => Some((0.0, *value)),
            Self::Leaf(leaf) => Some((resolver.resolve(leaf)?, 0.0)),
            Self::Sum(items) => {
                let mut total = (0.0, 0.0);
                for item in items {
                    let (a, b) = item.linear_parts(resolver)?;
                    total.0 += a;
                    total.1 += b;
                }
                Some(total)
            }
            Self::Negate(inner) => {
                let (a, b) = inner.linear_parts(resolver)?;
                Some((-a, -b))
            }
            Self::Product(items) => {
                let mut factor = 1.0;
                let mut linear: Option<(f64, f64)> = None;
                for item in items {
                    if item.has_percentage() || linear.is_none() && !item.is_numeric_only() {
                        if linear.is_some() {
                            return None;
                        }
                        linear = Some(item.linear_parts(resolver)?);
                    } else {
                        factor *= item.eval(resolver)?;
                    }
                }
                let (a, b) = linear.unwrap_or((1.0, 0.0));
                Some((a * factor, b * factor))
            }
            _ if !self.has_percentage() => Some((self.eval(resolver)?, 0.0)),
            _ => None,
        }
    }

    fn is_numeric_only(&self) -> bool {
        !self.any_leaf(&|leaf| !matches!(leaf, Leaf::Number(_)))
    }
}

fn round(strategy: RoundingStrategy, value: f64, step: f64) -> f64 {
    if step == 0.0 || value.is_nan() || step.is_nan() {
        return f64::NAN;
    }
    if value.is_infinite() {
        return if step.is_infinite() { f64::NAN } else { value };
    }
    if step.is_infinite() {
        return match strategy {
            RoundingStrategy::Up => {
                if value > 0.0 {
                    f64::INFINITY
                } else if value < 0.0 {
                    -0.0
                } else {
                    value
                }
            }
            RoundingStrategy::Down => {
                if value < 0.0 {
                    f64::NEG_INFINITY
                } else if value > 0.0 {
                    0.0
                } else {
                    value
                }
            }
            RoundingStrategy::Nearest | RoundingStrategy::ToZero => {
                if value < 0.0 {
                    -0.0
                } else {
                    0.0
                }
            }
        };
    }
    let step = step.abs();
    let lower = (value / step).floor() * step;
    let upper = (value / step).ceil() * step;
    match strategy {
        RoundingStrategy::Up => upper,
        RoundingStrategy::Down => lower,
        RoundingStrategy::ToZero => {
            if value < 0.0 {
                upper
            } else {
                lower
            }
        }
        RoundingStrategy::Nearest => {
            if value - lower < upper - value {
                lower
            } else {
                upper
            }
        }
    }
}

/// Parsing options for a math expression.
#[derive(Debug, Clone, Copy)]
pub struct CalcOptions {
    /// How percentages resolve.
    pub percent: PercentMode,
}

struct CalcParser {
    options: CalcOptions,
    depth: usize,
}

/// Whether `name` names a math function.
#[must_use]
pub fn is_math_function(name: &str) -> bool {
    const NAMES: &[&str] = &[
        "calc", "min", "max", "clamp", "round", "mod", "rem", "sin", "cos", "tan", "asin", "acos",
        "atan", "atan2", "pow", "sqrt", "hypot", "log", "exp", "abs", "sign",
    ];
    NAMES.iter().any(|n| name.eq_ignore_ascii_case(n))
}

impl CalcParser {
    const fn leaf_type(&self, leaf: &Leaf, span: crate::syntax::Span) -> ParseResult<CalcType> {
        match leaf {
            Leaf::Number(_) => Ok(CalcType::NUMBER),
            Leaf::Percentage(_) => match self.options.percent {
                PercentMode::Invalid => Err(ParseError::new(span, "percentage not allowed")),
                PercentMode::As(category) => Ok(CalcType::of(category)),
                PercentMode::Pure => Ok(CalcType::of(UnitCategory::Percentage)),
            },
            Leaf::Dimension(_, unit) => Ok(CalcType::of(unit.category())),
        }
    }

    /// Parses a math function, returning the tree and its type.
    fn function(&mut self, function: &Function) -> ParseResult<(CalcNode, CalcType)> {
        if self.depth >= MAX_DEPTH {
            return Err(ParseError::new(function.span, "math nested too deeply"));
        }
        self.depth += 1;
        let result = self.function_inner(function);
        self.depth -= 1;
        result
    }

    fn arguments(&mut self, function: &Function) -> ParseResult<Vec<(CalcNode, CalcType)>> {
        let mut cursor = Cursor::of_function(function);
        cursor.parse_comma_separated(|cursor| self.sum(cursor))
    }

    fn same_type(
        args: &[(CalcNode, CalcType)],
        span: crate::syntax::Span,
    ) -> ParseResult<CalcType> {
        let first = args
            .first()
            .map(|a| a.1)
            .ok_or_else(|| ParseError::new(span, "missing argument"))?;
        if args.iter().all(|a| a.1 == first) {
            Ok(first)
        } else {
            Err(ParseError::new(span, "mismatched types"))
        }
    }

    #[allow(clippy::too_many_lines)]
    // One arm per math function keeps the grammar readable.
    fn function_inner(&mut self, function: &Function) -> ParseResult<(CalcNode, CalcType)> {
        let name = function.name.to_ascii_lowercase();
        let span = function.span;
        let number = |args: &[(CalcNode, CalcType)]| -> ParseResult<()> {
            if args.iter().all(|a| a.1 == CalcType::NUMBER) {
                Ok(())
            } else {
                Err(ParseError::new(span, "expected numbers"))
            }
        };
        let exactly = |args: &[(CalcNode, CalcType)], n: usize| -> ParseResult<()> {
            if args.len() == n {
                Ok(())
            } else {
                Err(ParseError::new(span, "wrong number of arguments"))
            }
        };
        match name.as_str() {
            "calc" => {
                let mut cursor = Cursor::of_function(function);
                let result = self.sum(&mut cursor)?;
                cursor.expect_exhausted()?;
                Ok(result)
            }
            "min" | "max" | "hypot" => {
                let args = self.arguments(function)?;
                let ty = Self::same_type(&args, span)?;
                let nodes = args.into_iter().map(|a| a.0).collect();
                Ok((
                    match name.as_str() {
                        "min" => CalcNode::Min(nodes),
                        "max" => CalcNode::Max(nodes),
                        _ => CalcNode::Hypot(nodes),
                    },
                    ty,
                ))
            }
            "clamp" => {
                let mut cursor = Cursor::of_function(function);
                let parts = cursor.split_commas();
                if parts.len() != 3 {
                    return Err(ParseError::new(span, "clamp() takes three arguments"));
                }
                let mut bound =
                    |items: &[ComponentValue]| -> ParseResult<Option<(CalcNode, CalcType)>> {
                        let mut inner = Cursor::new(items);
                        if inner.expect_ident_matching("none").is_ok() {
                            inner.expect_exhausted()?;
                            return Ok(None);
                        }
                        let value = self.sum(&mut inner)?;
                        inner.expect_exhausted()?;
                        Ok(Some(value))
                    };
                let min = bound(parts[0])?;
                let value = bound(parts[1])?.ok_or_else(|| ParseError::new(span, "clamp value"))?;
                let max = bound(parts[2])?;
                let ty = value.1;
                if min.as_ref().is_some_and(|m| m.1 != ty)
                    || max.as_ref().is_some_and(|m| m.1 != ty)
                {
                    return Err(ParseError::new(span, "mismatched types"));
                }
                cursor.reset(cursor.state());
                Ok((
                    CalcNode::Clamp(
                        min.map(|m| Box::new(m.0)),
                        Box::new(value.0),
                        max.map(|m| Box::new(m.0)),
                    ),
                    ty,
                ))
            }
            "round" => {
                let mut cursor = Cursor::of_function(function);
                let strategy = cursor
                    .try_parse(|c| {
                        let ident = c.expect_ident()?;
                        let strategy = match ident.to_ascii_lowercase().as_str() {
                            "nearest" => RoundingStrategy::Nearest,
                            "up" => RoundingStrategy::Up,
                            "down" => RoundingStrategy::Down,
                            "to-zero" => RoundingStrategy::ToZero,
                            _ => return Err(c.error("rounding strategy")),
                        };
                        c.expect_comma()?;
                        Ok(strategy)
                    })
                    .unwrap_or(RoundingStrategy::Nearest);
                let args = cursor.parse_comma_separated(|c| self.sum(c))?;
                if args.is_empty() || args.len() > 2 {
                    return Err(ParseError::new(span, "round() arguments"));
                }
                let ty = Self::same_type(&args, span)?;
                if args.len() == 1 && ty != CalcType::NUMBER {
                    return Err(ParseError::new(span, "round() needs a step"));
                }
                let mut iter = args.into_iter().map(|a| Box::new(a.0));
                let value = iter
                    .next()
                    .ok_or_else(|| ParseError::new(span, "round() value"))?;
                Ok((CalcNode::Round(strategy, value, iter.next()), ty))
            }
            "mod" | "rem" | "atan2" => {
                let args = self.arguments(function)?;
                exactly(&args, 2)?;
                let ty = Self::same_type(&args, span)?;
                let mut iter = args.into_iter().map(|a| Box::new(a.0));
                let (a, b) = (iter.next(), iter.next());
                let (Some(a), Some(b)) = (a, b) else {
                    return Err(ParseError::new(span, "two arguments"));
                };
                Ok(match name.as_str() {
                    "mod" => (CalcNode::Mod(a, b), ty),
                    "rem" => (CalcNode::Rem(a, b), ty),
                    _ => (CalcNode::Atan2(a, b), CalcType::of(UnitCategory::Angle)),
                })
            }
            "sin" | "cos" | "tan" => {
                let args = self.arguments(function)?;
                exactly(&args, 1)?;
                let angle = args[0].1 == CalcType::of(UnitCategory::Angle);
                if !angle && args[0].1 != CalcType::NUMBER {
                    return Err(ParseError::new(span, "expected an angle or number"));
                }
                let kind = match name.as_str() {
                    "sin" => Trig::Sin,
                    "cos" => Trig::Cos,
                    _ => Trig::Tan,
                };
                let node = args
                    .into_iter()
                    .next()
                    .map_or(CalcNode::Leaf(Leaf::Number(0.0)), |a| a.0);
                Ok((
                    CalcNode::Trig(kind, Box::new(node), angle),
                    CalcType::NUMBER,
                ))
            }
            "asin" | "acos" | "atan" => {
                let args = self.arguments(function)?;
                exactly(&args, 1)?;
                number(&args)?;
                let kind = match name.as_str() {
                    "asin" => InverseTrig::Asin,
                    "acos" => InverseTrig::Acos,
                    _ => InverseTrig::Atan,
                };
                let node = args
                    .into_iter()
                    .next()
                    .map_or(CalcNode::Leaf(Leaf::Number(0.0)), |a| a.0);
                Ok((
                    CalcNode::InverseTrig(kind, Box::new(node)),
                    CalcType::of(UnitCategory::Angle),
                ))
            }
            "pow" => {
                let args = self.arguments(function)?;
                exactly(&args, 2)?;
                number(&args)?;
                let mut iter = args.into_iter().map(|a| Box::new(a.0));
                let (Some(a), Some(b)) = (iter.next(), iter.next()) else {
                    return Err(ParseError::new(span, "two arguments"));
                };
                Ok((CalcNode::Pow(a, b), CalcType::NUMBER))
            }
            "sqrt" | "exp" => {
                let args = self.arguments(function)?;
                exactly(&args, 1)?;
                number(&args)?;
                let node = Box::new(
                    args.into_iter()
                        .next()
                        .map_or(CalcNode::Leaf(Leaf::Number(0.0)), |a| a.0),
                );
                Ok((
                    if name == "sqrt" {
                        CalcNode::Sqrt(node)
                    } else {
                        CalcNode::Exp(node)
                    },
                    CalcType::NUMBER,
                ))
            }
            "log" => {
                let args = self.arguments(function)?;
                if args.is_empty() || args.len() > 2 {
                    return Err(ParseError::new(span, "log() arguments"));
                }
                number(&args)?;
                let mut iter = args.into_iter().map(|a| Box::new(a.0));
                let value = iter
                    .next()
                    .ok_or_else(|| ParseError::new(span, "log() value"))?;
                Ok((CalcNode::Log(value, iter.next()), CalcType::NUMBER))
            }
            "abs" | "sign" => {
                let args = self.arguments(function)?;
                exactly(&args, 1)?;
                let ty = args[0].1;
                let node = Box::new(
                    args.into_iter()
                        .next()
                        .map_or(CalcNode::Leaf(Leaf::Number(0.0)), |a| a.0),
                );
                Ok(if name == "abs" {
                    (CalcNode::Abs(node), ty)
                } else {
                    (CalcNode::Sign(node), CalcType::NUMBER)
                })
            }
            _ => Err(ParseError::new(span, "unknown math function")),
        }
    }

    /// `<calc-sum>`.
    fn sum(&mut self, cursor: &mut Cursor<'_>) -> ParseResult<(CalcNode, CalcType)> {
        let (first, ty) = self.product(cursor)?;
        let mut terms = vec![first];
        loop {
            let state = cursor.state();
            // The operator must be surrounded by whitespace.
            if !cursor
                .peek_including_whitespace()
                .is_some_and(ComponentValue::is_whitespace)
            {
                break;
            }
            cursor.skip_whitespace();
            let operator = if let Some(ComponentValue::Token(Token::Delim(c @ ('+' | '-')), _)) =
                cursor.peek_including_whitespace()
            {
                *c
            } else {
                cursor.reset(state);
                break;
            };
            cursor.next_including_whitespace();
            if !cursor
                .peek_including_whitespace()
                .is_some_and(ComponentValue::is_whitespace)
            {
                return Err(cursor.error("whitespace required around + and -"));
            }
            let (term, term_type) = self.product(cursor)?;
            if term_type != ty {
                return Err(cursor.error("mismatched types in sum"));
            }
            terms.push(if operator == '-' {
                CalcNode::Negate(Box::new(term))
            } else {
                term
            });
        }
        if terms.len() == 1 {
            return Ok((terms.pop().unwrap_or(CalcNode::Leaf(Leaf::Number(0.0))), ty));
        }
        Ok((CalcNode::Sum(terms), ty))
    }

    /// `<calc-product>`.
    fn product(&mut self, cursor: &mut Cursor<'_>) -> ParseResult<(CalcNode, CalcType)> {
        let (first, mut ty) = self.value(cursor)?;
        let mut factors = vec![first];
        loop {
            let state = cursor.state();
            let operator = if let Some(ComponentValue::Token(Token::Delim(c @ ('*' | '/')), _)) =
                cursor.next()
            {
                *c
            } else {
                cursor.reset(state);
                break;
            };
            let (factor, factor_type) = self.value(cursor)?;
            if operator == '*' {
                ty = ty
                    .multiply(factor_type)
                    .ok_or_else(|| cursor.error("type overflow"))?;
                factors.push(factor);
            } else {
                ty = factor_type
                    .invert()
                    .and_then(|t| ty.multiply(t))
                    .ok_or_else(|| cursor.error("type overflow"))?;
                factors.push(CalcNode::Invert(Box::new(factor)));
            }
        }
        if factors.len() == 1 {
            return Ok((
                factors.pop().unwrap_or(CalcNode::Leaf(Leaf::Number(0.0))),
                ty,
            ));
        }
        Ok((CalcNode::Product(factors), ty))
    }

    /// `<calc-value>`.
    fn value(&mut self, cursor: &mut Cursor<'_>) -> ParseResult<(CalcNode, CalcType)> {
        let span = cursor.current_span();
        match cursor.next() {
            Some(ComponentValue::Token(token, span)) => {
                let leaf = match token {
                    Token::Number(n) => Leaf::Number(n.value),
                    Token::Percentage(n) => Leaf::Percentage(n.value),
                    Token::Dimension { number, unit } => Leaf::Dimension(
                        number.value,
                        Unit::from_name(unit)
                            .ok_or_else(|| ParseError::new(*span, "unknown unit"))?,
                    ),
                    Token::Ident(name) => Leaf::Number(match name.to_ascii_lowercase().as_str() {
                        "e" => std::f64::consts::E,
                        "pi" => std::f64::consts::PI,
                        "infinity" => f64::INFINITY,
                        "-infinity" => f64::NEG_INFINITY,
                        "nan" => f64::NAN,
                        _ => return Err(ParseError::new(*span, "unknown constant")),
                    }),
                    _ => return Err(ParseError::new(*span, "unexpected token in math")),
                };
                let ty = self.leaf_type(&leaf, *span)?;
                Ok((CalcNode::Leaf(leaf), ty))
            }
            Some(ComponentValue::Block(block)) if block.kind == crate::syntax::BlockKind::Paren => {
                if self.depth >= MAX_DEPTH {
                    return Err(ParseError::new(block.span, "math nested too deeply"));
                }
                self.depth += 1;
                let mut inner = Cursor::of_block(block);
                let result = self.sum(&mut inner);
                self.depth -= 1;
                let result = result?;
                inner.expect_exhausted()?;
                Ok(result)
            }
            Some(ComponentValue::Function(function)) if is_math_function(&function.name) => {
                self.function(function)
            }
            _ => Err(ParseError::new(span, "unexpected value in math")),
        }
    }
}

/// Parses a math function, returning the tree and the single category of its result (number,
/// length, angle, ...; `Percentage` for a pure percentage).
///
/// # Errors
///
/// Fails on syntax errors and type mismatches.
pub fn parse_math_function(
    function: &Function,
    options: CalcOptions,
) -> ParseResult<(CalcNode, UnitCategory)> {
    let mut parser = CalcParser { options, depth: 0 };
    let (node, ty) = parser.function(function)?;
    let category = ty
        .category()
        .ok_or_else(|| ParseError::new(function.span, "math result has a compound type"))?;
    Ok((simplify(node, category), category))
}

/// Folds a context-free expression of result `category` into a single canonical leaf.
#[must_use]
pub fn simplify(node: CalcNode, category: UnitCategory) -> CalcNode {
    if let CalcNode::Leaf(_) = node {
        return node;
    }
    if category == UnitCategory::Percentage {
        let only_percent = !node.any_leaf(&|leaf| matches!(leaf, Leaf::Dimension(..)));
        if only_percent
            && let Some(value) = node.eval(&AbsoluteResolver {
                percent_basis: Some(100.0),
            })
        {
            return CalcNode::Leaf(Leaf::Percentage(value));
        }
        return node;
    }
    if node.is_context_free()
        && let Some(value) = node.eval(&AbsoluteResolver::default())
    {
        return CalcNode::Leaf(
            Unit::canonical(category)
                .map_or(Leaf::Number(value), |unit| Leaf::Dimension(value, unit)),
        );
    }
    node
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::syntax::parse_component_values;

    fn parse(input: &str, percent: PercentMode) -> ParseResult<(CalcNode, UnitCategory)> {
        let values = parse_component_values(input);
        let Some(ComponentValue::Function(function)) = values.first() else {
            panic!("not a function: {input}");
        };
        parse_math_function(function, CalcOptions { percent })
    }

    fn eval(input: &str) -> f64 {
        let (node, _) = parse(input, PercentMode::Invalid).expect(input);
        node.eval(&AbsoluteResolver::default()).expect(input)
    }

    #[test]
    fn arithmetic_and_precedence() {
        assert!((eval("calc(1 + 2 * 3)") - 7.0).abs() < 1e-12);
        assert!((eval("calc((1 + 2) * 3)") - 9.0).abs() < 1e-12);
        assert!((eval("calc(10px / 4)") - 2.5).abs() < 1e-12);
        assert!((eval("calc(1in - 6px)") - 90.0).abs() < 1e-12);
        assert!((eval("calc(2 * 3px * 2)") - 12.0).abs() < 1e-12);
    }

    #[test]
    fn whitespace_rules() {
        assert!(parse("calc(1px+2px)", PercentMode::Invalid).is_err());
        assert!(parse("calc(1px -2px)", PercentMode::Invalid).is_err());
        assert!(parse("calc(1px*2)", PercentMode::Invalid).is_ok());
    }

    #[test]
    fn type_checking() {
        assert!(parse("calc(1px + 2)", PercentMode::Invalid).is_err());
        assert!(parse("calc(1px * 2px)", PercentMode::Invalid).is_err());
        assert_eq!(
            parse("calc(4px * 2px / 1px)", PercentMode::Invalid).map(|r| r.1),
            Ok(UnitCategory::Length)
        );
        assert_eq!(
            parse("calc(10px / 2px)", PercentMode::Invalid).map(|r| r.1),
            Ok(UnitCategory::Number)
        );
        assert!(parse("calc(50% + 1px)", PercentMode::Invalid).is_err());
        assert_eq!(
            parse("calc(50% + 1px)", PercentMode::As(UnitCategory::Length)).map(|r| r.1),
            Ok(UnitCategory::Length)
        );
        assert!(parse("calc(50% + 1px)", PercentMode::Pure).is_err());
    }

    #[test]
    fn comparison_functions() {
        assert!((eval("min(10px, 2px, 5px)") - 2.0).abs() < 1e-12);
        assert!((eval("clamp(1px, 5px, 3px)") - 3.0).abs() < 1e-12);
        assert!((eval("clamp(none, 5px, 3px)") - 3.0).abs() < 1e-12);
        assert!((eval("clamp(10px, 5px, 3px)") - 10.0).abs() < 1e-12);
        assert!(parse("clamp(1px, 2px)", PercentMode::Invalid).is_err());
    }

    #[test]
    fn stepped_and_trig() {
        assert!((eval("round(7px, 5px)") - 5.0).abs() < 1e-12);
        assert!((eval("round(up, 7px, 5px)") - 10.0).abs() < 1e-12);
        assert!((eval("round(to-zero, -7px, 5px)") + 5.0).abs() < 1e-12);
        assert!((eval("round(7.5)") - 8.0).abs() < 1e-12);
        assert!((eval("mod(-7, 5)") - 3.0).abs() < 1e-12);
        assert!((eval("rem(-7, 5)") + 2.0).abs() < 1e-12);
        assert!((eval("sin(90deg)") - 1.0).abs() < 1e-12);
        assert!((eval("cos(0.5turn)") + 1.0).abs() < 1e-12);
        assert!((eval("atan2(1, 1)") - 45.0).abs() < 1e-9);
        assert!((eval("calc(asin(1) / 1deg)") - 90.0).abs() < 1e-9);
        assert!((eval("pow(2, 10)") - 1024.0).abs() < 1e-9);
        assert!((eval("sqrt(16)") - 4.0).abs() < 1e-12);
        assert!((eval("hypot(3px, 4px)") - 5.0).abs() < 1e-12);
        assert!((eval("log(8, 2)") - 3.0).abs() < 1e-12);
        assert!((eval("exp(0)") - 1.0).abs() < 1e-12);
        assert!((eval("abs(-3px)") - 3.0).abs() < 1e-12);
        assert!((eval("sign(-3px)") + 1.0).abs() < 1e-12);
        assert!((eval("calc(pi)") - std::f64::consts::PI).abs() < 1e-12);
        assert!(eval("calc(infinity * 1px)").is_infinite());
    }

    #[test]
    fn linear_parts_keep_percentages() {
        let (node, _) = parse(
            "calc(50% - 2 * 10px + 1in)",
            PercentMode::As(UnitCategory::Length),
        )
        .unwrap();
        let parts = node.linear_parts(&AbsoluteResolver::default());
        assert_eq!(parts, Some((76.0, 50.0)));
        let (node, _) = parse("min(50%, 10px)", PercentMode::As(UnitCategory::Length)).unwrap();
        assert_eq!(node.linear_parts(&AbsoluteResolver::default()), None);
        let resolved = node.eval(&AbsoluteResolver {
            percent_basis: Some(10.0),
        });
        assert_eq!(resolved, Some(5.0));
    }

    #[test]
    fn simplification_folds_constants() {
        let (node, _) = parse("calc(1px + 2px)", PercentMode::Invalid).unwrap();
        assert_eq!(node, CalcNode::Leaf(Leaf::Dimension(3.0, Unit::Px)));
        let (node, _) = parse("calc(1em + 2px)", PercentMode::Invalid).unwrap();
        assert!(matches!(node, CalcNode::Sum(_)));
    }

    #[test]
    fn nesting_is_bounded() {
        let input = format!("{}1{}", "calc(".repeat(100), ")".repeat(100));
        assert!(parse(&input, PercentMode::Invalid).is_err());
    }
}
