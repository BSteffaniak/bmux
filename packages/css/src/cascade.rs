//! The cascade (CSS Cascading and Inheritance Level 5).
//!
//! Winning declarations are picked by origin, importance, layer, specificity and order,
//! with `revert` / `revert-layer`, then values are computed in dependency order.

use std::sync::Arc;

use crate::media::{ColorScheme, Device};
use crate::names::NameMap;
use crate::properties::custom::{
    CustomDeclarationValue, CustomProperties, Registered, WithInitial, changes_nothing,
    compute_custom_properties, substitute,
};
use crate::properties::declaration::{PropertyDeclarationBlock, parse_substituted};
use crate::properties::keywords::{BorderStyle, Direction, Float, Overflow, Position, WritingMode};
use crate::properties::longhands::{
    apply_inherited, apply_reset, inherit_inherited, inherit_reset, initial_inherited,
    initial_reset,
};
use crate::properties::values::{Display, FontFamily, FontFamilyList, FontStyle, GenericFamily};
use crate::properties::{
    ComputeContext, ComputedValues, CssWideKeyword, InheritedValues, LonghandId,
    PropertyDeclaration, ResetValues,
};
use crate::stylesheet::Origin;
use crate::values::color::AbsoluteColor;
use crate::values::length::{ContainerSize, FontMetrics, LengthContext};

/// The `monospace` generic's default size relative to the default font size (13px of 16px).
const MONOSPACE_DEFAULT_RATIO: f32 = 13.0 / 16.0;

/// Supplies real font metrics for font-relative units; approximations are used without one.
pub trait FontMetricsProvider {
    /// Metrics for a font, in CSS px.
    fn metrics(
        &self,
        family: &FontFamilyList,
        font_size: f32,
        weight: f32,
        style: FontStyle,
    ) -> FontMetrics;
}

/// One block of declarations that applies to the element, at one importance.
#[derive(Debug, Clone)]
pub struct ApplicableDeclaration {
    /// The declarations.
    pub block: Arc<PropertyDeclarationBlock>,
    /// Which declarations of the block apply: the important or the normal ones.
    pub important: bool,
    /// The origin.
    pub origin: Origin,
    /// The cascade rank (origin, importance and layer; see [`cascade_rank`]).
    pub rank: u32,
    /// The selector specificity.
    pub specificity: u32,
    /// Source order.
    pub order: u32,
}

impl ApplicableDeclaration {
    /// The sort key: ascending precedence.
    #[must_use]
    pub const fn sort_key(&self) -> (u32, u32, u32) {
        (self.rank, self.specificity, self.order)
    }
}

/// Where in a cascade origin a declaration sits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum LayerPosition {
    /// HTML presentational hints (below every author layer).
    PresentationalHint,
    /// A named or anonymous layer with its order (lower is earlier).
    Layer(u16),
    /// Unlayered style rules.
    Unlayered,
    /// The `style` attribute.
    StyleAttribute,
}

/// The cascade rank of a declaration: higher wins.
#[must_use]
pub fn cascade_rank(origin: Origin, important: bool, position: LayerPosition) -> u32 {
    let block: u32 = match (origin, important) {
        (Origin::UserAgent, false) => 1,
        (Origin::User, false) => 2,
        (Origin::Author, false) => 3,
        (Origin::Author, true) => 5,
        (Origin::User, true) => 6,
        (Origin::UserAgent, true) => 7,
    };
    let within: u32 = if important {
        // Important declarations reverse the layer order; the style attribute still wins.
        match position {
            LayerPosition::PresentationalHint => 0xFFFE,
            LayerPosition::Layer(order) => 0xFFFD - u32::from(order),
            LayerPosition::Unlayered => 1,
            LayerPosition::StyleAttribute => 0xFFFF,
        }
    } else {
        match position {
            LayerPosition::PresentationalHint => 0,
            LayerPosition::Layer(order) => 1 + u32::from(order),
            LayerPosition::Unlayered => 0xFFFE,
            LayerPosition::StyleAttribute => 0xFFFF,
        }
    };
    (block << 16) | within
}

/// Everything the cascade of one element reads besides its declarations.
#[derive(Clone, Copy)]
pub struct CascadeInputs<'a> {
    /// The device.
    pub device: &'a Device,
    /// The parent's (or originating element's) style; `None` at the root.
    pub parent: Option<&'a ComputedValues>,
    /// The root element's style (for `rem` and friends); `None` when this is the root.
    pub root: Option<&'a ComputedValues>,
    /// Whether this is the root element.
    pub is_root: bool,
    /// Whether this is a pseudo-element (which is not blockified as a flex item here).
    pub is_pseudo: bool,
    /// Font metrics for font-relative units.
    pub font_metrics: Option<&'a dyn FontMetricsProvider>,
    /// The nearest query container's size, for container units.
    pub container: Option<ContainerSize>,
    /// Registered custom properties (`@property`).
    pub registered: &'a Registered,
}

impl std::fmt::Debug for CascadeInputs<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CascadeInputs")
            .field("is_root", &self.is_root)
            .field("is_pseudo", &self.is_pseudo)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Copy, Default)]
struct Threshold {
    origin: Option<Origin>,
    rank: Option<u32>,
}

impl Threshold {
    fn allows(self, entry: &ApplicableDeclaration) -> bool {
        self.origin.is_none_or(|origin| entry.origin < origin)
            && self.rank.is_none_or(|rank| entry.rank < rank)
    }

    fn tighten(&mut self, keyword: CssWideKeyword, entry: &ApplicableDeclaration) {
        match keyword {
            CssWideKeyword::Revert => {
                self.origin = Some(self.origin.map_or(entry.origin, |o| o.min(entry.origin)));
            }
            CssWideKeyword::RevertLayer => {
                self.rank = Some(self.rank.map_or(entry.rank, |r| r.min(entry.rank)));
            }
            _ => {}
        }
    }
}

#[derive(Clone, Copy, Default)]
struct Slot<'d> {
    winner: Option<&'d PropertyDeclaration>,
    threshold: Threshold,
}

impl<'d> Slot<'d> {
    /// Offers a declaration (in descending precedence). Returns true when it won.
    fn offer(
        &mut self,
        declaration: &'d PropertyDeclaration,
        entry: &ApplicableDeclaration,
    ) -> bool {
        if self.winner.is_some() || !self.threshold.allows(entry) {
            return false;
        }
        let keyword = match declaration {
            PropertyDeclaration::CssWide(_, keyword)
            | PropertyDeclaration::Custom(_, CustomDeclarationValue::CssWide(keyword)) => {
                Some(*keyword)
            }
            _ => None,
        };
        if let Some(keyword @ (CssWideKeyword::Revert | CssWideKeyword::RevertLayer)) = keyword {
            self.threshold.tighten(keyword, entry);
            return false;
        }
        self.winner = Some(declaration);
        true
    }
}

/// Declarations applicable to an element in descending precedence, each with its entry.
fn descending(
    declarations: &[ApplicableDeclaration],
) -> impl Iterator<Item = (&PropertyDeclaration, &ApplicableDeclaration)> {
    declarations.iter().rev().flat_map(|entry| {
        entry
            .block
            .iter()
            .rev()
            .filter(move |(_, important)| *important == entry.important)
            .map(move |(declaration, _)| (declaration, entry))
    })
}

/// The order longhands are computed in: writing mode and fonts first (other units depend on
/// them), then colour, then everything else.
fn compute_order() -> &'static [LonghandId] {
    use std::sync::OnceLock;
    static ORDER: OnceLock<Vec<LonghandId>> = OnceLock::new();
    ORDER.get_or_init(|| {
        let early = [
            LonghandId::WritingMode,
            LonghandId::Direction,
            LonghandId::TextOrientation,
            LonghandId::FontFamily,
            LonghandId::FontStyle,
            LonghandId::FontWeight,
            LonghandId::FontStretch,
            LonghandId::FontSize,
            LonghandId::LineHeight,
            LonghandId::ColorScheme,
            LonghandId::Color,
        ];
        let mut order: Vec<LonghandId> = early.to_vec();
        order.extend(
            LonghandId::ALL
                .iter()
                .copied()
                .filter(|id| id.logical_kind().is_none() && !early.contains(id)),
        );
        order
    })
}

/// Index in [`compute_order`] after which the element's font metrics are known.
const FONTS_DONE: usize = 9;

fn metrics_for(
    inherited: &InheritedValues,
    provider: Option<&dyn FontMetricsProvider>,
) -> FontMetrics {
    let mut metrics = provider.map_or_else(
        || FontMetrics::approximate(f64::from(inherited.font_size)),
        |p| {
            p.metrics(
                &inherited.font_family,
                inherited.font_size,
                inherited.font_weight,
                inherited.font_style,
            )
        },
    );
    metrics.line_height = f64::from(inherited.line_height.to_px(inherited.font_size));
    metrics
}

/// The declarations of custom properties that win, and those of `writing-mode` and `direction`.
fn first_winners(
    declarations: &[ApplicableDeclaration],
) -> (Vec<(Arc<str>, &CustomDeclarationValue)>, [Slot<'_>; 2]) {
    let mut custom_slots: NameMap<Slot<'_>> = NameMap::default();
    let mut early_slots = [Slot::default(); 2];
    for (declaration, entry) in descending(declarations) {
        match declaration {
            PropertyDeclaration::Custom(name, _) => {
                custom_slots.of(name).offer(declaration, entry);
            }
            other => match other.id() {
                Some(LonghandId::WritingMode) => {
                    early_slots[0].offer(declaration, entry);
                }
                Some(LonghandId::Direction) => {
                    early_slots[1].offer(declaration, entry);
                }
                _ => {}
            },
        }
    }
    let custom_winners = custom_slots
        .iter()
        .filter_map(|(name, slot)| match slot.winner {
            Some(PropertyDeclaration::Custom(_, value)) => Some((name.clone(), value)),
            _ => None,
        })
        .collect();
    (custom_winners, early_slots)
}

/// The custom properties of an element, as [`cascade`] gives them.
pub(crate) fn cascade_custom(
    declarations: &[ApplicableDeclaration],
    parent: &Arc<CustomProperties>,
    registered: &Registered,
) -> Arc<CustomProperties> {
    compute_custom_properties(parent, &first_winners(declarations).0, registered)
}

/// Whether an element that has `style` without `declarations` has it with them too, whatever
/// their place among its others is: what each says is what is there, if it wins or not.
/// (`false` also when that is not easily told.) `inputs` are those that `style` was made with.
pub(crate) fn change_nothing<'d>(
    declarations: impl Iterator<Item = &'d PropertyDeclaration>,
    style: &ComputedValues,
    inputs: &CascadeInputs<'_>,
) -> bool {
    if style.inherits_reset {
        return false;
    }
    let size = crate::properties::f64_to_f32(inputs.device.default_font_size);
    let initial = inputs
        .parent
        .is_none()
        .then(|| ComputedValues::initial(size));
    let Some(parent) = inputs.parent.or(initial.as_ref()) else {
        return false;
    };
    let (writing_mode, direction) = (style.inherited.writing_mode, style.inherited.direction);
    let mut scratch: Option<(ComputeContext<'_>, ResetValues)> = None;
    for declaration in declarations {
        let physical = match declaration {
            PropertyDeclaration::Custom(name, value) => {
                if changes_nothing(name, value, &style.custom) {
                    continue;
                }
                return false;
            }
            PropertyDeclaration::WithVariables(..) => return false,
            other => other.clone().to_physical(writing_mode, direction),
        };
        let Some(id) = physical.id().filter(|id| !id.is_inherited()) else {
            return false;
        };
        let (cx, reset) = scratch.get_or_insert_with(|| {
            let font = metrics_for(&style.inherited, inputs.font_metrics);
            let root_font = inputs.root.map_or_else(
                || FontMetrics::approximate(inputs.device.default_font_size),
                |root| metrics_for(&root.inherited, inputs.font_metrics),
            );
            let cx = ComputeContext {
                device: inputs.device,
                length: LengthContext {
                    font,
                    root_font,
                    viewport_width: inputs.device.viewport_width,
                    viewport_height: inputs.device.viewport_height,
                    vertical: writing_mode.is_vertical(),
                    container: inputs.container,
                },
                current_color: style.inherited.color,
                dark: used_dark_scheme(&style.inherited, inputs.device),
                is_root: inputs.is_root,
            };
            (cx, (*style.reset).clone())
        });
        match &physical {
            PropertyDeclaration::CssWide(_, CssWideKeyword::Initial | CssWideKeyword::Unset) => {
                initial_reset(id, reset);
            }
            PropertyDeclaration::CssWide(..) => return false,
            value => apply_reset(value, reset, cx, &parent.inherited),
        }
        if *reset != *style.reset {
            return false;
        }
    }
    true
}

/// Runs the cascade for one element. `declarations` must be sorted by ascending
/// [`ApplicableDeclaration::sort_key`].
#[must_use]
#[allow(clippy::too_many_lines)]
// The cascade is one ordered algorithm; splitting it would scatter its invariants.
pub fn cascade(
    declarations: &[ApplicableDeclaration],
    inputs: &CascadeInputs<'_>,
) -> ComputedValues {
    let device = inputs.device;
    let default_font_size = crate::properties::f64_to_f32(device.default_font_size);
    let initial = ComputedValues::initial(default_font_size);
    let parent = inputs.parent.unwrap_or(&initial);

    // Pass 1: custom properties, writing-mode and direction.
    let (custom_winners, early_slots) = first_winners(declarations);
    let custom = compute_custom_properties(&parent.custom, &custom_winners, inputs.registered);

    // Resolves `var()` in a winning declaration; `None` means "unset" (invalid at
    // computed-value time).
    let resolve = |declaration: &PropertyDeclaration| -> Option<PropertyDeclaration> {
        match declaration {
            PropertyDeclaration::WithVariables(id, unparsed) => {
                let mut lookup = WithInitial {
                    custom: &custom,
                    registered: inputs.registered,
                };
                let values = substitute(&unparsed.values, &mut lookup)?;
                parse_substituted(*id, unparsed.shorthand, &values)
            }
            other => Some(other.clone()),
        }
    };

    let mut inherited = parent.inherited.clone();
    let mut reset = ComputedValues::initial_reset();
    if inputs.parent.is_none() {
        inherited = initial.inherited.clone();
    }

    // The writing mode and direction decide how logical properties map.
    let mut early_values: [Option<PropertyDeclaration>; 2] = [None, None];
    for (index, slot) in early_slots.iter().enumerate() {
        if let Some(winner) = slot.winner {
            early_values[index] = resolve(winner);
        }
    }
    let writing_mode = match &early_values[0] {
        Some(PropertyDeclaration::WritingMode(mode)) => *mode,
        Some(PropertyDeclaration::CssWide(_, CssWideKeyword::Initial)) => WritingMode::HorizontalTb,
        _ => parent.inherited.writing_mode,
    };
    let direction = match &early_values[1] {
        Some(PropertyDeclaration::Direction(direction)) => *direction,
        Some(PropertyDeclaration::CssWide(_, CssWideKeyword::Initial)) => Direction::Ltr,
        _ => parent.inherited.direction,
    };

    // Pass 2: winners for every physical longhand.
    let mut slots: Vec<Slot<'_>> = vec![Slot::default(); LonghandId::COUNT];
    for (declaration, entry) in descending(declarations) {
        let Some(id) = declaration.id() else {
            continue;
        };
        let physical = id.to_physical(writing_mode, direction);
        slots[physical.index()].offer(declaration, entry);
    }

    // Root font for rem units: the root's own computed font (initial for the root itself).
    let root_font = inputs.root.map_or_else(
        || FontMetrics::approximate(device.default_font_size),
        |root| metrics_for(&root.inherited, inputs.font_metrics),
    );
    let parent_font = metrics_for(&parent.inherited, inputs.font_metrics);
    let mut cx = ComputeContext {
        device,
        length: LengthContext {
            font: parent_font,
            root_font,
            viewport_width: device.viewport_width,
            viewport_height: device.viewport_height,
            vertical: writing_mode.is_vertical(),
            container: inputs.container,
        },
        current_color: parent.inherited.color,
        dark: false,
        is_root: inputs.is_root,
    };
    let parent_inherited = parent.inherited.clone();
    let mut inherits_reset = false;
    let parent_reset = parent.reset.clone();
    let initial_reset_struct = ComputedValues::initial_reset();
    let order = compute_order();
    for (position, id) in order.iter().enumerate() {
        if position == FONTS_DONE {
            // The `monospace` default size (13px for a 16px default, as browsers do): an
            // inherited default size switches between the proportional and monospace
            // defaults when the generic family changes.
            if slots[LonghandId::FontSize.index()].winner.is_none() && inputs.parent.is_some() {
                let mono = |family: &FontFamilyList| {
                    matches!(&*family.0, [FontFamily::Generic(GenericFamily::Monospace)])
                };
                let (own, parents) = (
                    mono(&inherited.font_family),
                    mono(&parent.inherited.font_family),
                );
                let monospace_default = default_font_size * MONOSPACE_DEFAULT_RATIO;
                let size = inherited.font_size;
                if own && !parents && (size - default_font_size).abs() < 0.001 {
                    Arc::make_mut(&mut inherited).font_size = monospace_default;
                } else if !own && parents && (size - monospace_default).abs() < 0.001 {
                    Arc::make_mut(&mut inherited).font_size = default_font_size;
                }
            }
            // Font size and line height are known: font-relative units now use this
            // element's font.
            cx.length.font = metrics_for(&inherited, inputs.font_metrics);
        }
        if *id == LonghandId::Color {
            // `color-scheme` is computed just before `color`.
            cx.dark = used_dark_scheme(&inherited, device);
        }
        let Some(winner) = slots[id.index()].winner else {
            if *id == LonghandId::Color {
                cx.current_color = inherited.color;
            }
            continue;
        };
        let effective = match id {
            LonghandId::WritingMode => early_values[0].clone(),
            LonghandId::Direction => early_values[1].clone(),
            _ => resolve(winner).map(|d| d.to_physical(writing_mode, direction)),
        };
        let keyword = match &effective {
            None => Some(CssWideKeyword::Unset),
            Some(PropertyDeclaration::CssWide(_, keyword)) => Some(*keyword),
            Some(_) => None,
        };
        if id.is_inherited() {
            match (keyword, &effective) {
                (Some(CssWideKeyword::Initial), _) => {
                    let target = Arc::make_mut(&mut inherited);
                    initial_inherited(*id, target);
                    if *id == LonghandId::FontSize {
                        target.font_size = default_font_size;
                    }
                }
                (Some(_), _) => {
                    if !Arc::ptr_eq(&inherited, &parent_inherited) {
                        inherit_inherited(*id, Arc::make_mut(&mut inherited), &parent_inherited);
                    }
                }
                (None, Some(declaration)) => {
                    apply_inherited(
                        declaration,
                        Arc::make_mut(&mut inherited),
                        &cx,
                        &parent_inherited,
                    );
                }
                (None, None) => {}
            }
        } else {
            match (keyword, &effective) {
                (Some(CssWideKeyword::Inherit), _) => {
                    inherits_reset = true;
                    inherit_reset(*id, Arc::make_mut(&mut reset), &parent_reset);
                }
                (Some(_), _) => {
                    if !Arc::ptr_eq(&reset, &initial_reset_struct) {
                        initial_reset(*id, Arc::make_mut(&mut reset));
                    }
                }
                (None, Some(declaration)) => {
                    apply_reset(
                        declaration,
                        Arc::make_mut(&mut reset),
                        &cx,
                        &parent_inherited,
                    );
                }
                (None, None) => {}
            }
        }
        if *id == LonghandId::Color {
            cx.current_color = inherited.color;
        }
        if *id == LonghandId::LineHeight || *id == LonghandId::FontSize {
            cx.length.font = metrics_for(&inherited, inputs.font_metrics);
        }
    }

    let mut values = ComputedValues {
        inherited,
        reset,
        custom,
        inherits_reset,
    };
    adjust(&mut values, inputs);
    values
}

/// Whether the used colour scheme is dark: `color-scheme` lists dark and the device prefers
/// it (or only dark is listed).
fn used_dark_scheme(inherited: &InheritedValues, device: &Device) -> bool {
    let scheme = inherited.color_scheme;
    match (scheme.light, scheme.dark) {
        (false, true) => true,
        (true, true) => device.prefers_color_scheme == ColorScheme::Dark,
        _ => false,
    }
}

/// Computed-value fixups that depend on several properties (CSS Display blockification,
/// border width zeroing, overflow pairing).
fn adjust(values: &mut ComputedValues, inputs: &CascadeInputs<'_>) {
    let reset = &values.reset;
    let positioned = matches!(reset.position, Position::Absolute | Position::Fixed);
    let floated = reset.float != Float::None && !positioned;
    let parent_display = inputs.parent.map(|p| p.reset.display);
    let in_flex_or_grid = !inputs.is_pseudo
        && !inputs.is_root
        && parent_display.is_some_and(|d| d.is_flex_container() || d.is_grid_container());
    let mut display = reset.display;
    if inputs.is_root && display == Display::Contents {
        display = Display::BLOCK;
    }
    if !matches!(display, Display::None | Display::Contents)
        && (inputs.is_root || positioned || floated || in_flex_or_grid)
    {
        display = display.blockify();
    }
    let zero_widths = [
        (reset.border_top_style, reset.border_top_width),
        (reset.border_right_style, reset.border_right_width),
        (reset.border_bottom_style, reset.border_bottom_width),
        (reset.border_left_style, reset.border_left_width),
    ]
    .map(|(style, width)| style.is_none_or_hidden() && width != 0.0);
    let zero_outline = reset.outline_style == BorderStyle::None && reset.outline_width != 0.0;
    let fix_overflow = |own: Overflow, other: Overflow| {
        let other_scrolls = matches!(other, Overflow::Hidden | Overflow::Scroll | Overflow::Auto);
        match own {
            Overflow::Visible if other_scrolls => Overflow::Auto,
            Overflow::Clip if other_scrolls => Overflow::Hidden,
            value => value,
        }
    };
    let overflow_x = fix_overflow(reset.overflow_x, reset.overflow_y);
    let overflow_y = fix_overflow(reset.overflow_y, reset.overflow_x);
    let needs_change = display != reset.display
        || (positioned && reset.float != Float::None)
        || zero_widths.iter().any(|z| *z)
        || zero_outline
        || overflow_x != reset.overflow_x
        || overflow_y != reset.overflow_y;
    if !needs_change {
        return;
    }
    let reset = Arc::make_mut(&mut values.reset);
    reset.display = display;
    if positioned {
        reset.float = Float::None;
    }
    if zero_widths[0] {
        reset.border_top_width = 0.0;
    }
    if zero_widths[1] {
        reset.border_right_width = 0.0;
    }
    if zero_widths[2] {
        reset.border_bottom_width = 0.0;
    }
    if zero_widths[3] {
        reset.border_left_width = 0.0;
    }
    if zero_outline {
        reset.outline_width = 0.0;
    }
    reset.overflow_x = overflow_x;
    reset.overflow_y = overflow_y;
}

/// The colour the element's `color` resolves to, for hosts.
#[must_use]
pub fn current_color(values: &ComputedValues) -> AbsoluteColor {
    values.inherited.color
}
