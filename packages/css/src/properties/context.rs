//! Contexts for parsing and computing property values.

use crate::media::Device;
use crate::values::color::{AbsoluteColor, Color, ColorContext};
use crate::values::length::{
    ClampMode, ComputedLengthPercentage, Length, LengthContext, LengthPercentage,
};

/// What property parsing may depend on.
#[derive(Debug, Clone, Copy, Default)]
pub struct ParserContext {
    /// Whether the declarations are in a `@keyframes` or other context that forbids
    /// `!important` (reserved for future use).
    pub in_keyframes: bool,
}

/// What computing a value may depend on.
#[derive(Debug, Clone, Copy)]
pub struct ComputeContext<'a> {
    /// The device.
    pub device: &'a Device,
    /// Length resolution (with this element's font metrics once fonts are computed).
    pub length: LengthContext,
    /// The element's computed `color`.
    pub current_color: AbsoluteColor,
    /// Whether the used colour scheme is dark.
    pub dark: bool,
    /// Whether this is the root element.
    pub is_root: bool,
}

impl ComputeContext<'_> {
    /// Resolves a length to px.
    #[must_use]
    pub fn px(&self, length: &Length) -> f32 {
        ClampMode::All.apply(length.to_px(&self.length))
    }

    /// Resolves a non-negative length to px.
    #[must_use]
    pub fn px_non_negative(&self, length: &Length) -> f32 {
        ClampMode::NonNegative.apply(length.to_px(&self.length))
    }

    /// Computes a length-percentage.
    #[must_use]
    pub fn lp(&self, value: &LengthPercentage, clamp: ClampMode) -> ComputedLengthPercentage {
        value.compute(&self.length, clamp)
    }

    /// The colour context for resolving colours.
    #[must_use]
    pub const fn color_context(&self) -> ColorContext {
        ColorContext {
            current_color: self.current_color,
            dark: self.dark,
        }
    }

    /// Computes a colour, keeping `currentcolor` symbolic.
    #[must_use]
    pub fn color(&self, color: &Color) -> ComputedColor {
        match color {
            Color::CurrentColor => ComputedColor::CurrentColor,
            other => ComputedColor::Absolute(other.resolve(&self.color_context())),
        }
    }
}

/// A computed colour: absolute, or `currentcolor` (resolved at used-value time).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ComputedColor {
    /// An absolute colour.
    Absolute(AbsoluteColor),
    /// `currentcolor`.
    CurrentColor,
}

impl Default for ComputedColor {
    fn default() -> Self {
        Self::CurrentColor
    }
}

impl ComputedColor {
    /// Transparent black.
    #[must_use]
    pub const fn transparent() -> Self {
        Self::Absolute(AbsoluteColor::transparent())
    }

    /// Resolves against the element's `color`.
    #[must_use]
    pub const fn resolve(&self, current_color: &AbsoluteColor) -> AbsoluteColor {
        match self {
            Self::Absolute(color) => *color,
            Self::CurrentColor => *current_color,
        }
    }
}
