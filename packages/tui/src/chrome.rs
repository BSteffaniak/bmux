//! Panel, border, and modal chrome primitives.

use crate::geometry::Insets;
use crate::gradient::ColorGradient;
use crate::style::Style;

/// Border glyph set.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct BorderSet {
    /// Top-left corner.
    pub top_left: char,
    /// Top-right corner.
    pub top_right: char,
    /// Bottom-left corner.
    pub bottom_left: char,
    /// Bottom-right corner.
    pub bottom_right: char,
    /// Horizontal edge.
    pub horizontal: char,
    /// Vertical edge.
    pub vertical: char,
}

impl BorderSet {
    /// Single-line border glyphs.
    pub const SINGLE: Self = Self {
        top_left: '┌',
        top_right: '┐',
        bottom_left: '└',
        bottom_right: '┘',
        horizontal: '─',
        vertical: '│',
    };

    /// Rounded border glyphs.
    pub const ROUNDED: Self = Self {
        top_left: '╭',
        top_right: '╮',
        bottom_left: '╰',
        bottom_right: '╯',
        horizontal: '─',
        vertical: '│',
    };

    /// ASCII-safe border glyphs.
    pub const ASCII: Self = Self {
        top_left: '+',
        top_right: '+',
        bottom_left: '+',
        bottom_right: '+',
        horizontal: '-',
        vertical: '|',
    };

    /// Double-line border glyphs.
    pub const DOUBLE: Self = Self {
        top_left: '╔',
        top_right: '╗',
        bottom_left: '╚',
        bottom_right: '╝',
        horizontal: '═',
        vertical: '║',
    };

    /// Thick border glyphs.
    pub const THICK: Self = Self {
        top_left: '┏',
        top_right: '┓',
        bottom_left: '┗',
        bottom_right: '┛',
        horizontal: '━',
        vertical: '┃',
    };

    /// Glyphs ending a frame one row tall, at its left and right.
    ///
    /// A one-row frame's row is both its top and bottom edge, so a corner,
    /// which turns toward a side that is not there, does not fit. Sets whose
    /// top and bottom corners are the same glyph (such as [`Self::ASCII`]'s
    /// `+`) use that corner; light and heavy lines end in half lines (`╶─╴`,
    /// `╺━╸`); other sets continue the horizontal edge to the ends.
    #[must_use]
    pub const fn single_row_ends(self) -> (char, char) {
        if self.top_left == self.bottom_left && self.top_right == self.bottom_right {
            return (self.top_left, self.top_right);
        }
        match self.horizontal {
            '─' => ('╶', '╴'),
            '━' => ('╺', '╸'),
            other => (other, other),
        }
    }

    /// Glyphs ending a frame one column wide, at its top and bottom.
    ///
    /// The counterpart of [`Self::single_row_ends`]: sets whose left and right
    /// corners are the same glyph use that corner; light and heavy lines end in
    /// half lines (`╷│╵`, `╻┃╹`); other sets continue the vertical edge.
    #[must_use]
    pub const fn single_column_ends(self) -> (char, char) {
        if self.top_left == self.top_right && self.bottom_left == self.bottom_right {
            return (self.top_left, self.bottom_left);
        }
        match self.vertical {
            '│' => ('╷', '╵'),
            '┃' => ('╻', '╹'),
            other => (other, other),
        }
    }
}

/// Border side selection.
#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BorderSides {
    /// Render the top edge.
    pub top: bool,
    /// Render the right edge.
    pub right: bool,
    /// Render the bottom edge.
    pub bottom: bool,
    /// Render the left edge.
    pub left: bool,
}

impl BorderSides {
    /// All border sides.
    pub const ALL: Self = Self::new(true, true, true, true);
    /// No border sides.
    pub const NONE: Self = Self::new(false, false, false, false);
    /// Top border side only.
    pub const TOP: Self = Self::new(true, false, false, false);
    /// Right border side only.
    pub const RIGHT: Self = Self::new(false, true, false, false);
    /// Bottom border side only.
    pub const BOTTOM: Self = Self::new(false, false, true, false);
    /// Left border side only.
    pub const LEFT: Self = Self::new(false, false, false, true);

    /// Create a border side selection.
    #[allow(clippy::fn_params_excessive_bools)]
    #[must_use]
    pub const fn new(top: bool, right: bool, bottom: bool, left: bool) -> Self {
        Self {
            top,
            right,
            bottom,
            left,
        }
    }

    /// Horizontal-only border sides.
    #[must_use]
    pub const fn horizontal() -> Self {
        Self::new(true, false, true, false)
    }

    /// Vertical-only border sides.
    #[must_use]
    pub const fn vertical() -> Self {
        Self::new(false, true, false, true)
    }

    /// Insets occupied by these border sides.
    #[must_use]
    pub const fn insets(self) -> Insets {
        Insets::new(
            if self.top { 1 } else { 0 },
            if self.right { 1 } else { 0 },
            if self.bottom { 1 } else { 0 },
            if self.left { 1 } else { 0 },
        )
    }
}

impl Default for BorderSides {
    fn default() -> Self {
        Self::ALL
    }
}

/// Optional per-side border style overrides.
///
/// Each override is patched over [`Border::style`] for the cells of that side.
/// Corner cells join two sides and take the vertical (left or right) side's
/// style, so a left-accent border keeps its accent through both corners.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct BorderSideStyles {
    /// Top edge override.
    pub top: Option<Style>,
    /// Right edge and right corner override.
    pub right: Option<Style>,
    /// Bottom edge override.
    pub bottom: Option<Style>,
    /// Left edge and left corner override.
    pub left: Option<Style>,
}

impl BorderSideStyles {
    /// No per-side overrides.
    pub const NONE: Self = Self {
        top: None,
        right: None,
        bottom: None,
        left: None,
    };
}

/// One border side, used to resolve per-side styles.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BorderSide {
    /// Top edge.
    Top,
    /// Right edge.
    Right,
    /// Bottom edge.
    Bottom,
    /// Left edge.
    Left,
}

/// Border configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Border {
    /// Border glyphs.
    pub set: BorderSet,
    /// Border style.
    pub style: Style,
    /// Border sides to render.
    pub sides: BorderSides,
    /// Per-side style overrides patched over [`Self::style`].
    pub side_styles: BorderSideStyles,
    /// Optional foreground gradient running diagonally from the top-left to
    /// the bottom-right corner. Replaces only the style's foreground.
    pub gradient: Option<ColorGradient>,
}

impl Border {
    /// Create a border with a glyph set and style.
    #[must_use]
    pub const fn new(set: BorderSet, style: Style) -> Self {
        Self {
            set,
            style,
            sides: BorderSides::ALL,
            side_styles: BorderSideStyles::NONE,
            gradient: None,
        }
    }

    /// Create a single-line border with default style.
    #[must_use]
    pub const fn single() -> Self {
        Self::new(BorderSet::SINGLE, Style::new())
    }

    /// Create a rounded border with default style.
    #[must_use]
    pub const fn rounded() -> Self {
        Self::new(BorderSet::ROUNDED, Style::new())
    }

    /// Create an ASCII-safe border with default style.
    #[must_use]
    pub const fn ascii() -> Self {
        Self::new(BorderSet::ASCII, Style::new())
    }

    /// Create a double-line border with default style.
    #[must_use]
    pub const fn double() -> Self {
        Self::new(BorderSet::DOUBLE, Style::new())
    }

    /// Create a thick border with default style.
    #[must_use]
    pub const fn thick() -> Self {
        Self::new(BorderSet::THICK, Style::new())
    }

    /// Set border sides.
    #[must_use]
    pub const fn sides(mut self, sides: BorderSides) -> Self {
        self.sides = sides;
        self
    }

    /// Set border style.
    #[must_use]
    pub const fn style(mut self, style: Style) -> Self {
        self.style = style;
        self
    }

    /// Set per-side style overrides.
    #[must_use]
    pub const fn side_styles(mut self, side_styles: BorderSideStyles) -> Self {
        self.side_styles = side_styles;
        self
    }

    /// Resolve the style of one side: [`Self::style`] patched with that
    /// side's override, if any.
    #[must_use]
    pub const fn side_style(&self, side: BorderSide) -> Style {
        let side_override = match side {
            BorderSide::Top => self.side_styles.top,
            BorderSide::Right => self.side_styles.right,
            BorderSide::Bottom => self.side_styles.bottom,
            BorderSide::Left => self.side_styles.left,
        };
        match side_override {
            Some(style) => self.style.patch(style),
            None => self.style,
        }
    }

    /// Paint the border foreground with `gradient`.
    #[must_use]
    pub const fn gradient(mut self, gradient: ColorGradient) -> Self {
        self.gradient = Some(gradient);
        self
    }
}
