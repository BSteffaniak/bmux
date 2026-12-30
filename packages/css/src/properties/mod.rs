//! Properties: the longhand table, shorthands, declarations, custom properties and computed
//! values.

pub mod context;
pub mod custom;
pub mod declaration;
pub mod keywords;
pub mod longhands;
pub mod serialize;
pub mod shorthands;
pub mod values;

use std::sync::{Arc, OnceLock};

pub use context::{ComputeContext, ComputedColor, ParserContext};
pub use custom::{CustomProperties, CustomValue};
pub use declaration::{PropertyDeclarationBlock, PropertyId, parse_property_declaration};
pub use longhands::{
    CssWideKeyword, InheritedValues, LonghandId, PropertyDeclaration, ResetValues,
};
pub use shorthands::ShorthandId;

use crate::values::color::AbsoluteColor;

/// Converts a computed f64 to the f32 stored in computed values.
#[allow(clippy::cast_possible_truncation)]
// Computed values are stored as f32, as in other engines.
pub(crate) const fn f64_to_f32(value: f64) -> f32 {
    value as f32
}

/// The computed style of an element (or pseudo-element).
///
/// Inherited and non-inherited properties live in two shared structs, so elements that set no
/// inherited (or no non-inherited) property share their parent's (or the initial) struct.
#[derive(Debug, Clone, PartialEq)]
pub struct ComputedValues {
    /// Inherited properties.
    pub inherited: Arc<InheritedValues>,
    /// Non-inherited properties.
    pub reset: Arc<ResetValues>,
    /// Custom properties.
    pub custom: Arc<CustomProperties>,
    /// Whether a declaration takes a value of [`Self::reset`] from the parent (`inherit`).
    pub inherits_reset: bool,
}

fn initial_structs() -> &'static (
    Arc<InheritedValues>,
    Arc<ResetValues>,
    Arc<CustomProperties>,
) {
    static INITIAL: OnceLock<(
        Arc<InheritedValues>,
        Arc<ResetValues>,
        Arc<CustomProperties>,
    )> = OnceLock::new();
    INITIAL.get_or_init(|| {
        (
            Arc::new(InheritedValues::initial()),
            Arc::new(ResetValues::initial()),
            Arc::new(CustomProperties::new()),
        )
    })
}

impl ComputedValues {
    /// Initial values for every property, with `font-size` set to the device's default.
    #[must_use]
    pub fn initial(default_font_size: f32) -> Self {
        let (inherited, reset, custom) = initial_structs();
        let mut inherited = inherited.clone();
        if (inherited.font_size - default_font_size).abs() > f32::EPSILON {
            Arc::make_mut(&mut inherited).font_size = default_font_size;
        }
        Self {
            inherited,
            reset: reset.clone(),
            custom: custom.clone(),
            inherits_reset: false,
        }
    }

    /// The shared initial reset struct.
    #[must_use]
    pub fn initial_reset() -> Arc<ResetValues> {
        initial_structs().1.clone()
    }

    /// Resolves a computed colour against this style's `color`.
    #[must_use]
    pub fn resolve_color(&self, color: &ComputedColor) -> AbsoluteColor {
        color.resolve(&self.inherited.color)
    }

    /// The value of a custom property, as CSS text.
    #[must_use]
    pub fn custom_property(&self, name: &str) -> Option<String> {
        self.custom.get(name).map(|value| value.to_css())
    }

    /// The used line height in px.
    #[must_use]
    pub fn line_height_px(&self) -> f32 {
        self.inherited.line_height.to_px(self.inherited.font_size)
    }

    /// Whether the element is rendered with no box.
    #[must_use]
    pub fn is_display_none(&self) -> bool {
        self.reset.display.is_none()
    }
}

#[cfg(test)]
mod tests;
