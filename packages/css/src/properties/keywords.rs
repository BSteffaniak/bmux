//! Keyword-only property values.

use crate::syntax::{Cursor, ParseResult};

/// Defines a keyword enum with parsing, a CSS name, and a default.
macro_rules! keyword_enum {
    (
        $(#[$meta:meta])*
        $name:ident {
            $($variant:ident = $css:literal $(| $alias:literal)*),+ $(,)?
        }
        default $default:ident
    ) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub enum $name {
            $(
                #[doc = concat!("`", $css, "`.")]
                $variant,
            )+
        }

        impl Default for $name {
            fn default() -> Self {
                Self::$default
            }
        }

        impl super::serialize::ToComputedCss for $name {
            fn to_computed_css(&self, _: &super::serialize::SerializeContext<'_>) -> String {
                self.as_str().into()
            }
        }

        impl $name {
            /// The value for a keyword (ASCII case-insensitive).
            #[must_use]
            pub const fn from_ident(ident: &str) -> Option<Self> {
                $(
                    if ident.eq_ignore_ascii_case($css) $(|| ident.eq_ignore_ascii_case($alias))* {
                        return Some(Self::$variant);
                    }
                )+
                None
            }

            /// The CSS keyword.
            #[must_use]
            pub const fn as_str(self) -> &'static str {
                match self {
                    $(Self::$variant => $css,)+
                }
            }

            /// Parses the keyword.
            ///
            /// # Errors
            ///
            /// Fails when the next value is not one of the keywords.
            pub fn parse(cursor: &mut Cursor<'_>) -> ParseResult<Self> {
                cursor.try_parse(|cursor| {
                    let ident = cursor.expect_ident()?;
                    Self::from_ident(ident).ok_or_else(|| cursor.error("unexpected keyword"))
                })
            }
        }
    };
}

#[allow(unused_imports)]
pub(crate) use keyword_enum;

keyword_enum! {
    /// `position`.
    Position { Static = "static", Relative = "relative", Absolute = "absolute", Fixed = "fixed", Sticky = "sticky" | "-webkit-sticky" }
    default Static
}

keyword_enum! {
    /// `float`.
    Float { None = "none", Left = "left", Right = "right", InlineStart = "inline-start", InlineEnd = "inline-end" }
    default None
}

keyword_enum! {
    /// `clear`.
    Clear { None = "none", Left = "left", Right = "right", Both = "both", InlineStart = "inline-start", InlineEnd = "inline-end" }
    default None
}

keyword_enum! {
    /// `box-sizing`.
    BoxSizing { ContentBox = "content-box", BorderBox = "border-box" }
    default ContentBox
}

keyword_enum! {
    /// `overflow-x` / `overflow-y`.
    Overflow { Visible = "visible", Hidden = "hidden", Clip = "clip", Scroll = "scroll", Auto = "auto" | "overlay" }
    default Visible
}

keyword_enum! {
    /// `visibility`.
    Visibility { Visible = "visible", Hidden = "hidden", Collapse = "collapse" }
    default Visible
}

keyword_enum! {
    /// A border or outline line style.
    BorderStyle {
        None = "none", Hidden = "hidden", Dotted = "dotted", Dashed = "dashed", Solid = "solid",
        Double = "double", Groove = "groove", Ridge = "ridge", Inset = "inset", Outset = "outset",
    }
    default None
}

impl BorderStyle {
    /// Whether the style draws nothing (`none` or `hidden`).
    #[must_use]
    pub const fn is_none_or_hidden(self) -> bool {
        matches!(self, Self::None | Self::Hidden)
    }
}

keyword_enum! {
    /// `font-style` keywords (`oblique` angles are handled separately).
    FontStyleKeyword { Normal = "normal", Italic = "italic", Oblique = "oblique" }
    default Normal
}

keyword_enum! {
    /// `font-variant-caps`.
    FontVariantCaps {
        Normal = "normal", SmallCaps = "small-caps", AllSmallCaps = "all-small-caps",
        PetiteCaps = "petite-caps", AllPetiteCaps = "all-petite-caps", Unicase = "unicase",
        TitlingCaps = "titling-caps",
    }
    default Normal
}

keyword_enum! {
    /// `font-kerning`.
    FontKerning { Auto = "auto", Normal = "normal", None = "none" }
    default Auto
}

keyword_enum! {
    /// `text-align`.
    TextAlign {
        Start = "start", End = "end", Left = "left", Right = "right", Center = "center",
        Justify = "justify", MatchParent = "match-parent" | "-webkit-match-parent", WebkitCenter = "-webkit-center",
        WebkitLeft = "-webkit-left", WebkitRight = "-webkit-right",
        InternalCenter = "-internal-center",
    }
    default Start
}

keyword_enum! {
    /// `text-align-last`.
    TextAlignLast {
        Auto = "auto", Start = "start", End = "end", Left = "left", Right = "right",
        Center = "center", Justify = "justify", MatchParent = "match-parent",
    }
    default Auto
}

keyword_enum! {
    /// `text-justify`.
    TextJustify { Auto = "auto", None = "none", InterWord = "inter-word", InterCharacter = "inter-character" | "distribute" }
    default Auto
}

keyword_enum! {
    /// `text-transform`.
    TextTransform {
        None = "none", Capitalize = "capitalize", Uppercase = "uppercase",
        Lowercase = "lowercase", FullWidth = "full-width", FullSizeKana = "full-size-kana",
    }
    default None
}

keyword_enum! {
    /// `white-space-collapse`.
    WhiteSpaceCollapse {
        Collapse = "collapse", Preserve = "preserve", PreserveBreaks = "preserve-breaks",
        PreserveSpaces = "preserve-spaces", BreakSpaces = "break-spaces", Discard = "discard",
    }
    default Collapse
}

keyword_enum! {
    /// `text-wrap-mode`.
    TextWrapMode { Wrap = "wrap", Nowrap = "nowrap" }
    default Wrap
}

keyword_enum! {
    /// `text-wrap-style`.
    TextWrapStyle { Auto = "auto", Balance = "balance", Stable = "stable", Pretty = "pretty" }
    default Auto
}

keyword_enum! {
    /// `word-break`.
    WordBreak { Normal = "normal", BreakAll = "break-all", KeepAll = "keep-all", BreakWord = "break-word", AutoPhrase = "auto-phrase" }
    default Normal
}

keyword_enum! {
    /// `overflow-wrap` (and its `word-wrap` alias).
    OverflowWrap { Normal = "normal", Anywhere = "anywhere", BreakWord = "break-word" }
    default Normal
}

keyword_enum! {
    /// `line-break`.
    LineBreak { Auto = "auto", Loose = "loose", Normal = "normal", Strict = "strict", Anywhere = "anywhere" }
    default Auto
}

keyword_enum! {
    /// `hyphens`.
    Hyphens { None = "none", Manual = "manual", Auto = "auto" }
    default Manual
}

keyword_enum! {
    /// `direction`.
    Direction { Ltr = "ltr", Rtl = "rtl" }
    default Ltr
}

keyword_enum! {
    /// `writing-mode` (with SVG 1.1 aliases).
    WritingMode {
        HorizontalTb = "horizontal-tb" | "lr" | "lr-tb" | "rl" | "rl-tb",
        VerticalRl = "vertical-rl" | "tb" | "tb-rl",
        VerticalLr = "vertical-lr",
        SidewaysRl = "sideways-rl",
        SidewaysLr = "sideways-lr",
    }
    default HorizontalTb
}

impl WritingMode {
    /// Whether the block axis is horizontal.
    #[must_use]
    pub const fn is_vertical(self) -> bool {
        !matches!(self, Self::HorizontalTb)
    }
}

keyword_enum! {
    /// `text-orientation`.
    TextOrientation { Mixed = "mixed", Upright = "upright", Sideways = "sideways" | "sideways-right" }
    default Mixed
}

keyword_enum! {
    /// `list-style-position`.
    ListStylePosition { Outside = "outside", Inside = "inside" }
    default Outside
}

keyword_enum! {
    /// `border-collapse`.
    BorderCollapse { Separate = "separate", Collapse = "collapse" }
    default Separate
}

keyword_enum! {
    /// `caption-side`.
    CaptionSide { Top = "top", Bottom = "bottom" }
    default Top
}

keyword_enum! {
    /// `empty-cells`.
    EmptyCells { Show = "show", Hide = "hide" }
    default Show
}

keyword_enum! {
    /// `table-layout`.
    TableLayout { Auto = "auto", Fixed = "fixed" }
    default Auto
}

keyword_enum! {
    /// `pointer-events`.
    PointerEvents {
        Auto = "auto", None = "none", VisiblePainted = "visiblepainted", VisibleFill = "visiblefill",
        VisibleStroke = "visiblestroke", Visible = "visible", Painted = "painted", Fill = "fill",
        Stroke = "stroke", All = "all", BoundingBox = "bounding-box",
    }
    default Auto
}

keyword_enum! {
    /// `flex-direction`.
    FlexDirection { Row = "row", RowReverse = "row-reverse", Column = "column", ColumnReverse = "column-reverse" }
    default Row
}

keyword_enum! {
    /// `column-span` (CSS Multi-column Layout 1 §6.1).
    ColumnSpan { None = "none", All = "all" }
    default None
}

keyword_enum! {
    /// `break-before` / `break-after` (CSS Fragmentation 3 §3.1).
    BreakBetween {
        Auto = "auto", Avoid = "avoid", AvoidPage = "avoid-page", Page = "page", Left = "left",
        Right = "right", Recto = "recto", Verso = "verso", AvoidColumn = "avoid-column",
        Column = "column", Always = "always"
    }
    default Auto
}

keyword_enum! {
    /// `break-inside` (CSS Fragmentation 3 §3.2).
    BreakInside { Auto = "auto", Avoid = "avoid", AvoidPage = "avoid-page", AvoidColumn = "avoid-column" }
    default Auto
}

keyword_enum! {
    /// `box-decoration-break` (CSS Fragmentation 3 §5.4).
    BoxDecorationBreak { Slice = "slice", Clone = "clone" }
    default Slice
}

keyword_enum! {
    /// `column-fill` (CSS Multi-column Layout 1 §7.1).
    ColumnFill { Balance = "balance", Auto = "auto", BalanceAll = "balance-all" }
    default Balance
}

keyword_enum! {
    /// `flex-wrap` (with the `balance` keyword of CSS Flexbox 2: `balance` alone or with
    /// `wrap` is [`FlexWrap::Balance`], with `wrap-reverse` [`FlexWrap::BalanceReverse`]).
    FlexWrap { Nowrap = "nowrap", Wrap = "wrap", WrapReverse = "wrap-reverse", Balance = "balance", BalanceReverse = "wrap-reverse balance" }
    default Nowrap
}

impl FlexWrap {
    /// Parses `[ nowrap | wrap | wrap-reverse ] || balance`.
    ///
    /// # Errors
    ///
    /// Fails when no `flex-wrap` keyword follows.
    pub fn parse_value(cursor: &mut Cursor<'_>) -> ParseResult<Self> {
        let mut wrap = None;
        let mut balance = false;
        for _ in 0..2 {
            if !balance
                && cursor
                    .try_parse(|c| c.expect_ident_matching("balance"))
                    .is_ok()
            {
                balance = true;
                continue;
            }
            if wrap.is_none()
                && let Ok(value) = cursor.try_parse(|c| {
                    let ident = c.expect_ident()?;
                    match Self::from_ident(ident) {
                        Some(v @ (Self::Nowrap | Self::Wrap | Self::WrapReverse)) => Ok(v),
                        _ => Err(c.error("unexpected keyword")),
                    }
                })
            {
                wrap = Some(value);
                continue;
            }
            break;
        }
        match (wrap, balance) {
            (None, false) => Err(cursor.error("flex-wrap")),
            (Some(Self::WrapReverse), true) => Ok(Self::BalanceReverse),
            (_, true) => Ok(Self::Balance),
            (Some(value), false) => Ok(value),
        }
    }

    /// Whether items wrap onto multiple lines.
    #[must_use]
    pub const fn is_multi_line(self) -> bool {
        !matches!(self, Self::Nowrap)
    }

    /// Whether lines stack from the cross end.
    #[must_use]
    pub const fn is_reverse(self) -> bool {
        matches!(self, Self::WrapReverse | Self::BalanceReverse)
    }

    /// Whether lines are balanced.
    #[must_use]
    pub const fn is_balance(self) -> bool {
        matches!(self, Self::Balance | Self::BalanceReverse)
    }
}

keyword_enum! {
    /// `text-decoration-style`.
    TextDecorationStyle { Solid = "solid", Double = "double", Dotted = "dotted", Dashed = "dashed", Wavy = "wavy" }
    default Solid
}

keyword_enum! {
    /// `text-decoration-skip-ink`.
    TextDecorationSkipInk { Auto = "auto", None = "none", All = "all" }
    default Auto
}

keyword_enum! {
    /// `text-underline-position` (single keyword form).
    TextUnderlinePosition { Auto = "auto", FromFont = "from-font", Under = "under", Left = "left", Right = "right" }
    default Auto
}

keyword_enum! {
    /// `isolation`.
    Isolation { Auto = "auto", Isolate = "isolate" }
    default Auto
}

keyword_enum! {
    /// `mix-blend-mode`.
    MixBlendMode {
        Normal = "normal", Multiply = "multiply", Screen = "screen", Overlay = "overlay",
        Darken = "darken", Lighten = "lighten", ColorDodge = "color-dodge", ColorBurn = "color-burn",
        HardLight = "hard-light", SoftLight = "soft-light", Difference = "difference",
        Exclusion = "exclusion", Hue = "hue", Saturation = "saturation", Color = "color",
        Luminosity = "luminosity", PlusDarker = "plus-darker", PlusLighter = "plus-lighter",
    }
    default Normal
}

keyword_enum! {
    /// `content-visibility`.
    ContentVisibility { Visible = "visible", Auto = "auto", Hidden = "hidden" }
    default Visible
}

keyword_enum! {
    /// `object-fit`.
    ObjectFit { Fill = "fill", Contain = "contain", Cover = "cover", None = "none", ScaleDown = "scale-down" }
    default Fill
}

keyword_enum! {
    /// `resize`.
    Resize { None = "none", Both = "both", Horizontal = "horizontal", Vertical = "vertical", Block = "block", Inline = "inline" }
    default None
}

keyword_enum! {
    /// `user-select`.
    UserSelect { Auto = "auto" | "-webkit-auto", Text = "text", None = "none", Contain = "contain" | "element", All = "all" }
    default Auto
}

keyword_enum! {
    /// `unicode-bidi`.
    UnicodeBidi {
        Normal = "normal", Embed = "embed", Isolate = "isolate" | "-webkit-isolate",
        BidiOverride = "bidi-override", IsolateOverride = "isolate-override",
        Plaintext = "plaintext" | "-webkit-plaintext",
    }
    default Normal
}

keyword_enum! {
    /// `image-rendering`.
    ImageRendering {
        Auto = "auto", Smooth = "smooth", HighQuality = "high-quality",
        Pixelated = "pixelated", CrispEdges = "crisp-edges" | "-webkit-optimize-contrast",
    }
    default Auto
}

keyword_enum! {
    /// `text-rendering`.
    TextRendering {
        Auto = "auto", OptimizeSpeed = "optimizespeed", OptimizeLegibility = "optimizelegibility",
        GeometricPrecision = "geometricprecision",
    }
    default Auto
}

keyword_enum! {
    /// `scroll-behavior`.
    ScrollBehavior { Auto = "auto", Smooth = "smooth" }
    default Auto
}

keyword_enum! {
    /// `scrollbar-width`.
    ScrollbarWidth { Auto = "auto", Thin = "thin", None = "none" }
    default Auto
}

keyword_enum! {
    /// `forced-color-adjust`.
    ForcedColorAdjust { Auto = "auto", None = "none", PreserveParentColor = "preserve-parent-color" }
    default Auto
}

keyword_enum! {
    /// A background or mask box (`background-clip`, `background-origin`).
    BackgroundBox { BorderBox = "border-box", PaddingBox = "padding-box", ContentBox = "content-box", Text = "text" }
    default BorderBox
}

keyword_enum! {
    /// `background-attachment`.
    BackgroundAttachment { Scroll = "scroll", Fixed = "fixed", Local = "local" }
    default Scroll
}

keyword_enum! {
    /// One axis of `background-repeat`.
    BackgroundRepeatKeyword { Repeat = "repeat", Space = "space", Round = "round", NoRepeat = "no-repeat" }
    default Repeat
}

keyword_enum! {
    /// `appearance` (the commonly used values).
    Appearance {
        None = "none", Auto = "auto", MenulistButton = "menulist-button", Textfield = "textfield",
        Button = "button", Checkbox = "checkbox", Radio = "radio", Listbox = "listbox",
        Menulist = "menulist", Meter = "meter", ProgressBar = "progress-bar",
        SearchField = "searchfield", Textarea = "textarea", PushButton = "push-button",
        SquareButton = "square-button", SliderHorizontal = "slider-horizontal",
    }
    default None
}

keyword_enum! {
    /// `font-display` (an `@font-face` descriptor).
    FontDisplay { Auto = "auto", Block = "block", Swap = "swap", Fallback = "fallback", Optional = "optional" }
    default Auto
}

keyword_enum! {
    /// A standard cursor keyword.
    CursorKind {
        Auto = "auto", Default = "default", None = "none", ContextMenu = "context-menu",
        Help = "help", Pointer = "pointer" | "hand", Progress = "progress", Wait = "wait",
        Cell = "cell", Crosshair = "crosshair", Text = "text", VerticalText = "vertical-text",
        Alias = "alias", Copy = "copy", Move = "move", NoDrop = "no-drop",
        NotAllowed = "not-allowed", Grab = "grab" | "-webkit-grab", Grabbing = "grabbing" | "-webkit-grabbing",
        EResize = "e-resize", NResize = "n-resize", NeResize = "ne-resize", NwResize = "nw-resize",
        SResize = "s-resize", SeResize = "se-resize", SwResize = "sw-resize", WResize = "w-resize",
        EwResize = "ew-resize", NsResize = "ns-resize", NeswResize = "nesw-resize",
        NwseResize = "nwse-resize", ColResize = "col-resize", RowResize = "row-resize",
        AllScroll = "all-scroll", ZoomIn = "zoom-in" | "-webkit-zoom-in", ZoomOut = "zoom-out" | "-webkit-zoom-out",
    }
    default Auto
}
