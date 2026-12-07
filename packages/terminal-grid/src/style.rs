use serde::{Deserialize, Serialize};

mod index;
mod links;
use index::StyleIndex;
use links::LinkTable;
pub use links::{Hyperlink, LinkId, MAX_LINK_ID_BYTES, MAX_LINK_URI_BYTES};

/// Terminal color representation used by the structured grid.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Color {
    /// ANSI indexed color.
    Indexed(u8),
    /// 24-bit RGB color.
    Rgb { r: u8, g: u8, b: u8 },
}

/// How underlined text is underlined: the `SGR 4:x` sub-parameter (and `SGR 21`, double).
///
/// Only meaningful while [`Style::underline`] is set; a style without an underline keeps the
/// default, [`UnderlineStyle::Single`], so equal-looking styles stay equal.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize,
)]
pub enum UnderlineStyle {
    /// `SGR 4` or `4:1`.
    #[default]
    Single,
    /// `SGR 4:2` or `21`.
    Double,
    /// `SGR 4:3`.
    Curly,
    /// `SGR 4:4`.
    Dotted,
    /// `SGR 4:5`.
    Dashed,
}

impl UnderlineStyle {
    /// The style an `SGR 4:x` sub-parameter selects, from 1 (single) to 5 (dashed).
    #[must_use]
    pub const fn from_sgr(subparameter: u16) -> Option<Self> {
        Some(match subparameter {
            1 => Self::Single,
            2 => Self::Double,
            3 => Self::Curly,
            4 => Self::Dotted,
            5 => Self::Dashed,
            _ => return None,
        })
    }

    /// The `SGR 4:x` sub-parameter selecting this style.
    #[must_use]
    pub const fn sgr(self) -> u8 {
        match self {
            Self::Single => 1,
            Self::Double => 2,
            Self::Curly => 3,
            Self::Dotted => 4,
            Self::Dashed => 5,
        }
    }
}

/// Interned style identifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct StyleId(pub u32);

impl StyleId {
    /// Default terminal style.
    pub const DEFAULT: Self = Self(0);
}

/// Display attributes for one or more terminal cells.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[allow(clippy::struct_excessive_bools)] // Terminal SGR attributes are independent bit flags.
pub struct Style {
    pub fg: Option<Color>,
    pub bg: Option<Color>,
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    pub inverse: bool,
    pub dim: bool,
    pub strike: bool,
    /// Conceal glyphs while retaining their occupied cells and background.
    #[serde(default)]
    pub hidden: bool,
    /// How the underline is drawn while [`Self::underline`] is set (`SGR 4:x`, `21`).
    #[serde(default)]
    pub underline_style: UnderlineStyle,
    /// The underline's own color (`SGR 58`), or the foreground's (`SGR 59`, `None`).
    #[serde(default)]
    pub underline_color: Option<Color>,
    /// The OSC 8 hyperlink the cell belongs to, resolved by the palette the style is interned
    /// in ([`StylePalette::link`]). Not an SGR attribute: `SGR 0` keeps it.
    #[serde(default)]
    pub link: Option<LinkId>,
}

// Styles are hashed on every interned SGR change: as two words, not field by field.
impl std::hash::Hash for Style {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        let color = |color: Option<Color>| -> u64 {
            match color {
                None => 0,
                Some(Color::Indexed(index)) => 1 << 32 | u64::from(index),
                Some(Color::Rgb { r, g, b }) => {
                    2 << 32 | u64::from(r) << 16 | u64::from(g) << 8 | u64::from(b)
                }
            }
        };
        let flags = u64::from(self.bold)
            | u64::from(self.italic) << 1
            | u64::from(self.underline) << 2
            | u64::from(self.inverse) << 3
            | u64::from(self.dim) << 4
            | u64::from(self.strike) << 5
            | u64::from(self.hidden) << 6
            | (self.underline_style as u64) << 7;
        state.write_u64(color(self.fg) | flags << 40);
        // The underline color packed as the palette index packs colors: two tag bits, 24 payload.
        let underline_color = match self.underline_color {
            None => 0,
            Some(Color::Indexed(index)) => 1 << 24 | u64::from(index),
            Some(Color::Rgb { r, g, b }) => {
                2 << 24 | u64::from(r) << 16 | u64::from(g) << 8 | u64::from(b)
            }
        };
        state.write_u64(color(self.bg) | underline_color << 34);
        if let Some(link) = self.link {
            state.write_u64(link.get());
        }
    }
}

impl Style {
    /// Style used to fill cells erased or newly exposed while this style is
    /// active.
    ///
    /// This implements background color erase (BCE), which the `bmux-256color`
    /// terminfo entry advertises through `xterm-256color`. Applications rely on
    /// it to paint a region by setting a background and then erasing (`EL`,
    /// `ED`, `ECH`) or scrolling, instead of writing spaces across every column.
    ///
    /// `bg` is the erase color and is always preserved. SGR attributes
    /// (`bold`, `italic`, `underline`, `inverse`, `dim`, `strike`, `hidden`)
    /// and `fg` are not carried into erased cells, matching xterm/VT BCE
    /// semantics.
    ///
    /// When the active style contributes no background, this returns
    /// [`Style::default`] so erased cells stay default-styled and remain
    /// discardable trailing blanks.
    #[must_use]
    pub const fn erase_fill(self) -> Self {
        Self {
            fg: None,
            bg: self.bg,
            inverse: false,
            bold: false,
            italic: false,
            underline: false,
            dim: false,
            strike: false,
            hidden: false,
            underline_style: UnderlineStyle::Single,
            underline_color: None,
            link: None,
        }
    }

    /// Whether the style has an attribute beyond the colors and flags most styles use: an
    /// underline style other than single, an underline color or a hyperlink.
    #[must_use]
    #[inline]
    pub const fn is_extended(&self) -> bool {
        !matches!(self.underline_style, UnderlineStyle::Single)
            || self.underline_color.is_some()
            || self.link.is_some()
    }

    /// The underline drawn, if any: its style when [`Self::underline`] is set.
    #[must_use]
    pub const fn underline_kind(&self) -> Option<UnderlineStyle> {
        if self.underline {
            Some(self.underline_style)
        } else {
            None
        }
    }
}

/// Small style interner. The default style is always id 0.
///
/// It also keeps the hyperlinks its styles name ([`Style::link`]), so a palette carried with
/// rows (a frozen window, a snapshot, a frame) carries their links too.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StylePalette {
    styles: std::sync::Arc<Vec<Style>>,
    /// Hyperlinks the styles name. Absent from palettes serialized before hyperlinks.
    #[serde(default)]
    links: LinkTable,
    /// Each style's first id, derived from `styles` and rebuilt for any it does not yet cover
    /// (a deserialized or shared palette starts with none); shared by clones until one inserts.
    #[serde(skip)]
    index: StyleIndex,
}

impl PartialEq for StylePalette {
    fn eq(&self, other: &Self) -> bool {
        self.styles == other.styles && self.links == other.links
    }
}

impl Eq for StylePalette {}

impl Default for StylePalette {
    fn default() -> Self {
        Self::from_shared_styles(std::sync::Arc::new(vec![Style::default()]))
    }
}

impl StylePalette {
    /// Build a palette from styles already encoded in id order.
    #[must_use]
    pub fn from_styles(styles: Vec<Style>) -> Self {
        Self::from_shared_styles(std::sync::Arc::new(styles))
    }

    /// Share an immutable id-ordered palette without copying its entries.
    #[must_use]
    pub fn from_shared_styles(styles: std::sync::Arc<Vec<Style>>) -> Self {
        let styles = if styles.is_empty() {
            std::sync::Arc::new(vec![Style::default()])
        } else {
            styles
        };
        Self {
            styles,
            links: LinkTable::default(),
            index: StyleIndex::default(),
        }
    }

    /// The hyperlink `id` names, if this palette holds it.
    #[must_use]
    pub fn link(&self, id: LinkId) -> Option<&Hyperlink> {
        self.links.get(id)
    }

    /// The hyperlink of the style `id` names, if any: what a frontend opens for a cell.
    #[must_use]
    pub fn style_link(&self, id: StyleId) -> Option<&Hyperlink> {
        let index = usize::try_from(id.0).ok()?;
        self.links.get(self.styles.get(index)?.link?)
    }

    /// Whether this palette holds the hyperlink `id` names.
    #[must_use]
    pub fn has_link(&self, id: LinkId) -> bool {
        self.links.contains(id)
    }

    /// Keep `link`, so styles naming it resolve to it, and return its identity.
    pub fn add_link(&mut self, link: Hyperlink) -> LinkId {
        self.links.insert(link)
    }

    /// Hyperlinks held, in identity order.
    pub fn links(&self) -> impl Iterator<Item = &Hyperlink> {
        self.links.iter()
    }

    /// Hyperlinks held.
    #[must_use]
    pub fn link_count(&self) -> usize {
        self.links.len()
    }

    /// This palette holding `other`'s hyperlinks too: rows copied with their styles keep
    /// their links.
    #[must_use]
    pub(crate) fn with_links_of(mut self, other: &Self) -> Self {
        if self.links.is_empty() {
            self.links = other.links.clone();
        } else {
            for link in other.links.iter() {
                self.links.insert(link.clone());
            }
        }
        self
    }

    /// Drop every hyperlink no style names.
    pub(crate) fn retain_named_links(&mut self) {
        if self.links.is_empty() {
            return;
        }
        let named: std::collections::BTreeSet<LinkId> =
            self.styles.iter().filter_map(|style| style.link).collect();
        self.links.retain(|id| named.contains(&id));
    }

    /// Return an interned id for `style`: its first id when the palette holds it.
    #[must_use]
    pub fn intern(&mut self, style: Style) -> StyleId {
        if self.index.covered < self.styles.len() {
            self.index.cover(&self.styles);
        }
        if style.is_extended() {
            return self.intern_extended(style);
        }
        let key = index::key(&style);
        let lookup = self.index.find(key);
        if lookup & index::MISSING == 0 {
            #[allow(clippy::cast_possible_truncation)] // A found id is a u32.
            return StyleId(lookup as u32);
        }
        let vacancy = lookup & !index::MISSING;
        let id = u32::try_from(self.styles.len()).unwrap_or(u32::MAX);
        std::sync::Arc::make_mut(&mut self.styles).push(style);
        self.index.insert(self.styles.len(), key, vacancy);
        StyleId(id)
    }

    #[cold]
    fn intern_extended(&mut self, style: Style) -> StyleId {
        if let Some(id) = self.index.find_extended(&style) {
            return StyleId(id);
        }
        let id = self.styles.len();
        std::sync::Arc::make_mut(&mut self.styles).push(style);
        self.index.insert_extended(id, &style);
        StyleId(u32::try_from(id).unwrap_or(u32::MAX))
    }

    /// Resolve a style id.
    #[must_use]
    pub fn get(&self, id: StyleId) -> Style {
        usize::try_from(id.0)
            .ok()
            .and_then(|index| self.styles.get(index).copied())
            .unwrap_or_default()
    }

    pub(crate) fn capacity(&self) -> usize {
        self.styles.capacity()
    }

    /// Styles held.
    #[must_use]
    pub fn len(&self) -> usize {
        self.styles.len()
    }

    /// Whether the palette holds no style.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.styles.is_empty()
    }

    /// Append `style` at the next id, as a replica copies its source's palette in order.
    pub(crate) fn push(&mut self, style: Style) {
        std::sync::Arc::make_mut(&mut self.styles).push(style);
    }

    /// All interned styles in id order.
    #[must_use]
    pub fn styles(&self) -> &[Style] {
        &self.styles
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replica_append_and_clone_keep_first_id_across_spill() {
        let mut palette = StylePalette::default();
        for i in 0..160 {
            let style = Style {
                fg: Some(Color::Indexed(i)),
                ..Style::default()
            };
            assert_eq!(palette.intern(style), StyleId(u32::from(i) + 1));
        }
        let shared = palette.clone();
        let first = shared.get(StyleId(2));
        palette.push(first);
        for id in (1..=160).rev() {
            let style = shared.get(StyleId(id));
            assert_eq!(palette.intern(style), StyleId(id));
            assert_eq!(palette.intern(style), StyleId(id));
        }
        assert_eq!(palette.intern(first), StyleId(2));
        assert_eq!(shared.len(), 161);
        assert_eq!(palette.len(), 162);
    }

    #[test]
    fn packed_style_words_are_stable() {
        use std::hash::{Hash, Hasher};
        #[derive(Default)]
        struct Words(Vec<u64>);
        impl Hasher for Words {
            fn finish(&self) -> u64 {
                unreachable!()
            }
            fn write(&mut self, _: &[u8]) {
                panic!("expected packed words")
            }
            fn write_u64(&mut self, word: u64) {
                self.0.push(word);
            }
        }
        for bit in 0..=7 {
            let style = Style {
                fg: Some(Color::Rgb { r: 1, g: 2, b: 3 }),
                bg: Some(Color::Indexed(255)),
                bold: bit == 0,
                italic: bit == 1,
                underline: bit == 2,
                inverse: bit == 3,
                dim: bit == 4,
                strike: bit == 5,
                hidden: bit == 6,
                ..Style::default()
            };
            let mut words = Words::default();
            style.hash(&mut words);
            let flag = if bit == 7 { 0 } else { 1 << (40 + bit) };
            assert_eq!(words.0, [flag | 0x2_0001_0203, 0x1_0000_00ff]);
        }
        // Underline styles follow the flags; the underline color sits above the background.
        let curly = Style {
            underline: true,
            underline_style: UnderlineStyle::Curly,
            underline_color: Some(Color::Rgb { r: 4, g: 5, b: 6 }),
            ..Style::default()
        };
        let mut words = Words::default();
        curly.hash(&mut words);
        assert_eq!(words.0, [1 << 42 | 2 << 47, 0x204_0506 << 34]);
        let mut words = Words::default();
        Style::default().hash(&mut words);
        assert_eq!(words.0, [0, 0]);
    }

    /// A fixed pseudo-random sequence, so the differential test replays exactly.
    struct Lcg(u64);

    impl Lcg {
        fn next(&mut self) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            self.0 >> 24
        }

        fn below(&mut self, n: usize) -> usize {
            usize::try_from(self.next()).unwrap() % n
        }

        fn byte(&mut self) -> u8 {
            self.next().to_le_bytes()[0]
        }

        fn color(&mut self) -> Option<Color> {
            match self.next() % 4 {
                0 => None,
                1 => Some(Color::Indexed(self.byte())),
                _ => Some(Color::Rgb {
                    r: self.byte(),
                    g: self.byte(),
                    b: self.byte(),
                }),
            }
        }

        fn style(&mut self) -> Style {
            let flags = self.next();
            Style {
                fg: self.color(),
                bg: self.color(),
                bold: flags & 1 != 0,
                italic: flags & 2 != 0,
                underline: flags & 4 != 0,
                inverse: flags & 8 != 0,
                dim: flags & 16 != 0,
                strike: flags & 32 != 0,
                hidden: flags & 64 != 0,
                // Some styles are extended, indexed apart from the rest.
                underline_style: if flags & 0x700 == 0x700 {
                    UnderlineStyle::Curly
                } else {
                    UnderlineStyle::Single
                },
                underline_color: if flags & 0x3800 == 0x3800 {
                    self.color()
                } else {
                    None
                },
                link: (flags & 0x1c000 == 0x1c000)
                    .then(|| LinkId::of(&format!("https://{}", self.byte() % 4), None)),
            }
        }
    }

    /// What `intern` must return: a style's first id, or the next id for a new one.
    fn reference(styles: &[Style], style: Style) -> StyleId {
        let id = styles
            .iter()
            .position(|held| *held == style)
            .unwrap_or(styles.len());
        StyleId(u32::try_from(id).unwrap())
    }

    /// Interning matches a scan for the first id across repeated, alternating and mostly-new
    /// styles, through clones (first lookup and insertion), replica appends (duplicates
    /// included), rebuilt and deserialized palettes, at every palette size from inline to large
    /// tables.
    #[test]
    fn interning_matches_first_id_scan_through_clones_appends_and_rebuilds() {
        let mut lcg = Lcg(0x5eed);
        for round in 0..24 {
            // Small pools repeat and alternate; large ones are mostly new.
            let pool: Vec<Style> = (0..[1, 3, 8, 9, 40, 700][round % 6])
                .map(|_| lcg.style())
                .collect();
            let mut palette = StylePalette::default();
            let mut clones = Vec::new();
            for _ in 0..3000 {
                match lcg.next() % 64 {
                    0 => clones.push(palette.clone()),
                    1 => {
                        // Replica append, possibly duplicating an existing style.
                        let style = if lcg.next().is_multiple_of(2) {
                            palette.get(StyleId(u32::try_from(lcg.below(palette.len())).unwrap()))
                        } else {
                            lcg.style()
                        };
                        palette.push(style);
                    }
                    2 => palette = StylePalette::from_styles(palette.styles().to_vec()),
                    3 => {
                        let wire = serde_json::to_string(&palette).unwrap();
                        palette = serde_json::from_str(&wire).unwrap();
                    }
                    4 => {
                        if let Some(clone) = clones.pop() {
                            palette = clone;
                        }
                    }
                    _ => {
                        let style = pool[lcg.below(pool.len())];
                        let expected = reference(palette.styles(), style);
                        assert_eq!(palette.intern(style), expected);
                        assert_eq!(palette.get(expected), style);
                    }
                }
            }
            // Clones kept their own styles and still find each one's first id.
            for mut clone in clones {
                let styles = clone.styles().to_vec();
                for style in styles.iter().rev() {
                    assert_eq!(clone.intern(*style), reference(&styles, *style));
                }
                assert_eq!(clone.styles(), styles.as_slice());
            }
        }
    }

    /// Interning finds styles a palette was built or deserialized with, keeping a duplicated
    /// style's first id, and gives a new style the next id.
    #[test]
    fn interning_finds_existing_styles_by_their_first_id() {
        let bold = Style {
            bold: true,
            ..Style::default()
        };
        let red = Style {
            fg: Some(Color::Indexed(1)),
            ..Style::default()
        };
        let mut built = StylePalette::from_styles(vec![Style::default(), bold, red, bold]);
        assert_eq!(built.intern(bold), StyleId(1));
        assert_eq!(built.intern(red), StyleId(2));
        let wire = serde_json::to_string(&built).unwrap();
        let mut restored: StylePalette = serde_json::from_str(&wire).unwrap();
        assert_eq!(restored, built);
        assert_eq!(restored.intern(bold), StyleId(1));
        let italic = Style {
            italic: true,
            ..Style::default()
        };
        assert_eq!(restored.intern(italic), StyleId(4));
        assert_eq!(restored.intern(italic), StyleId(4));
        assert_eq!(restored.get(StyleId(4)), italic);
    }

    /// Extended styles (underline styles and colors) intern by their first id, apart from the
    /// styles they extend, and the palette keeps them through serialization.
    #[test]
    fn extended_styles_intern_apart_from_the_styles_they_extend() {
        let underlined = Style {
            underline: true,
            ..Style::default()
        };
        let styles = [
            underlined,
            Style {
                underline_style: UnderlineStyle::Double,
                ..underlined
            },
            Style {
                underline_style: UnderlineStyle::Dashed,
                ..underlined
            },
            Style {
                underline_color: Some(Color::Indexed(1)),
                ..underlined
            },
            Style {
                underline_color: Some(Color::Rgb { r: 0, g: 0, b: 1 }),
                ..underlined
            },
        ];
        let mut palette = StylePalette::default();
        for (n, style) in styles.iter().enumerate() {
            assert_eq!(
                palette.intern(*style),
                StyleId(u32::try_from(n).unwrap() + 1)
            );
        }
        let wire = serde_json::to_string(&palette).unwrap();
        let mut restored: StylePalette = serde_json::from_str(&wire).unwrap();
        for (n, style) in styles.iter().enumerate().rev() {
            assert_eq!(
                restored.intern(*style),
                StyleId(u32::try_from(n).unwrap() + 1)
            );
        }
        // Styles serialized before underline styles existed read as single, uncolored.
        let legacy: Style = serde_json::from_str(
            r#"{"fg":null,"bg":null,"bold":false,"italic":false,"underline":true,
                "inverse":false,"dim":false,"strike":false}"#,
        )
        .unwrap();
        assert_eq!(legacy, underlined);
    }

    #[test]
    fn palette_clones_share_until_mutation_and_preserve_wire_shape() {
        let mut palette = StylePalette::default();
        let saved = palette.clone();
        assert!(std::sync::Arc::ptr_eq(&saved.styles, &palette.styles));
        assert_eq!(palette.intern(Style::default()), StyleId::DEFAULT);
        assert!(std::sync::Arc::ptr_eq(&saved.styles, &palette.styles));
        let bold = Style {
            bold: true,
            ..Style::default()
        };
        let id = palette.intern(bold);
        assert!(!std::sync::Arc::ptr_eq(&saved.styles, &palette.styles));
        assert_eq!(saved.styles().len(), 1);
        assert_eq!(palette.get(id), bold);
        let wire = serde_json::to_value(&palette).unwrap();
        assert_eq!(
            wire["styles"],
            serde_json::to_value(palette.styles()).unwrap()
        );
        assert_eq!(
            serde_json::from_value::<StylePalette>(wire).unwrap(),
            palette
        );
    }
}
