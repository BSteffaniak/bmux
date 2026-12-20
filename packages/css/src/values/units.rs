//! Units of dimensions (CSS Values and Units Level 4).

/// The category of a unit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum UnitCategory {
    /// A plain number.
    Number,
    /// `<length>`.
    Length,
    /// `<angle>`.
    Angle,
    /// `<time>`.
    Time,
    /// `<frequency>`.
    Frequency,
    /// `<resolution>`.
    Resolution,
    /// `<flex>` (`fr`).
    Flex,
    /// `<percentage>`.
    Percentage,
}

macro_rules! units {
    ($($variant:ident => $name:literal, $category:ident, $canonical:expr;)*) => {
        /// A dimension unit.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub enum Unit {
            $(
                #[doc = concat!("`", $name, "`.")]
                $variant,
            )*
        }

        impl Unit {
            /// The unit for a (case-insensitive) name.
            #[must_use]
            pub fn from_name(name: &str) -> Option<Self> {
                let lower = name.to_ascii_lowercase();
                match lower.as_str() {
                    $($name => Some(Self::$variant),)*
                    _ => None,
                }
            }

            /// The unit's name.
            #[must_use]
            pub const fn name(self) -> &'static str {
                match self {
                    $(Self::$variant => $name,)*
                }
            }

            /// The unit's category.
            #[must_use]
            pub const fn category(self) -> UnitCategory {
                match self {
                    $(Self::$variant => UnitCategory::$category,)*
                }
            }

            /// Converts a value to the canonical unit of its category (px, deg, s, Hz, dppx,
            /// fr), or `None` for relative units that need context.
            #[must_use]
            pub fn to_canonical(self, value: f64) -> Option<f64> {
                let factor: Option<f64> = match self {
                    $(Self::$variant => $canonical,)*
                };
                factor.map(|factor| value * factor)
            }
        }
    };
}

units! {
    Px => "px", Length, Some(1.0);
    Cm => "cm", Length, Some(96.0 / 2.54);
    Mm => "mm", Length, Some(96.0 / 25.4);
    Q => "q", Length, Some(96.0 / 101.6);
    In => "in", Length, Some(96.0);
    Pt => "pt", Length, Some(96.0 / 72.0);
    Pc => "pc", Length, Some(16.0);
    Em => "em", Length, None;
    Rem => "rem", Length, None;
    Ex => "ex", Length, None;
    Rex => "rex", Length, None;
    Cap => "cap", Length, None;
    Rcap => "rcap", Length, None;
    Ch => "ch", Length, None;
    Rch => "rch", Length, None;
    Ic => "ic", Length, None;
    Ric => "ric", Length, None;
    Lh => "lh", Length, None;
    Rlh => "rlh", Length, None;
    Vw => "vw", Length, None;
    Vh => "vh", Length, None;
    Vi => "vi", Length, None;
    Vb => "vb", Length, None;
    Vmin => "vmin", Length, None;
    Vmax => "vmax", Length, None;
    Svw => "svw", Length, None;
    Svh => "svh", Length, None;
    Svi => "svi", Length, None;
    Svb => "svb", Length, None;
    Svmin => "svmin", Length, None;
    Svmax => "svmax", Length, None;
    Lvw => "lvw", Length, None;
    Lvh => "lvh", Length, None;
    Lvi => "lvi", Length, None;
    Lvb => "lvb", Length, None;
    Lvmin => "lvmin", Length, None;
    Lvmax => "lvmax", Length, None;
    Dvw => "dvw", Length, None;
    Dvh => "dvh", Length, None;
    Dvi => "dvi", Length, None;
    Dvb => "dvb", Length, None;
    Dvmin => "dvmin", Length, None;
    Dvmax => "dvmax", Length, None;
    Cqw => "cqw", Length, None;
    Cqh => "cqh", Length, None;
    Cqi => "cqi", Length, None;
    Cqb => "cqb", Length, None;
    Cqmin => "cqmin", Length, None;
    Cqmax => "cqmax", Length, None;
    Deg => "deg", Angle, Some(1.0);
    Grad => "grad", Angle, Some(0.9);
    Rad => "rad", Angle, Some(180.0 / std::f64::consts::PI);
    Turn => "turn", Angle, Some(360.0);
    S => "s", Time, Some(1.0);
    Ms => "ms", Time, Some(0.001);
    Hz => "hz", Frequency, Some(1.0);
    Khz => "khz", Frequency, Some(1000.0);
    Dpi => "dpi", Resolution, Some(1.0 / 96.0);
    Dpcm => "dpcm", Resolution, Some(2.54 / 96.0);
    Dppx => "dppx", Resolution, Some(1.0);
    X => "x", Resolution, Some(1.0);
    Fr => "fr", Flex, Some(1.0);
}

impl Unit {
    /// The canonical unit of a category.
    #[must_use]
    pub const fn canonical(category: UnitCategory) -> Option<Self> {
        Some(match category {
            UnitCategory::Length => Self::Px,
            UnitCategory::Angle => Self::Deg,
            UnitCategory::Time => Self::S,
            UnitCategory::Frequency => Self::Hz,
            UnitCategory::Resolution => Self::Dppx,
            UnitCategory::Flex => Self::Fr,
            UnitCategory::Number | UnitCategory::Percentage => return None,
        })
    }

    /// Whether this is a font-relative length unit.
    #[must_use]
    pub const fn is_font_relative(self) -> bool {
        matches!(
            self,
            Self::Em
                | Self::Rem
                | Self::Ex
                | Self::Rex
                | Self::Cap
                | Self::Rcap
                | Self::Ch
                | Self::Rch
                | Self::Ic
                | Self::Ric
                | Self::Lh
                | Self::Rlh
        )
    }

    /// Whether this is a viewport-relative length unit.
    #[must_use]
    pub const fn is_viewport_relative(self) -> bool {
        matches!(
            self,
            Self::Vw
                | Self::Vh
                | Self::Vi
                | Self::Vb
                | Self::Vmin
                | Self::Vmax
                | Self::Svw
                | Self::Svh
                | Self::Svi
                | Self::Svb
                | Self::Svmin
                | Self::Svmax
                | Self::Lvw
                | Self::Lvh
                | Self::Lvi
                | Self::Lvb
                | Self::Lvmin
                | Self::Lvmax
                | Self::Dvw
                | Self::Dvh
                | Self::Dvi
                | Self::Dvb
                | Self::Dvmin
                | Self::Dvmax
        )
    }

    /// Whether this is a container query length unit.
    #[must_use]
    pub const fn is_container_relative(self) -> bool {
        matches!(
            self,
            Self::Cqw | Self::Cqh | Self::Cqi | Self::Cqb | Self::Cqmin | Self::Cqmax
        )
    }
}
