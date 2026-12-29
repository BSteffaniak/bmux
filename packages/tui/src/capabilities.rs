//! Bounded terminal presentation capability detection.
//!
//! These values describe renderer capabilities only. They do not select an
//! application theme or alter product behavior.

/// Best-effort terminal background appearance.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum TerminalBackground {
    /// The terminal did not expose a trustworthy background hint.
    #[default]
    Unknown,
    /// The terminal background is expected to be dark.
    Dark,
    /// The terminal background is expected to be light.
    Light,
}

/// Best-effort terminal color depth.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum TerminalColorDepth {
    /// Color presentation was explicitly disabled.
    Monochrome,
    /// ANSI 16-color presentation.
    #[default]
    Ansi16,
    /// Indexed 256-color presentation.
    Ansi256,
    /// 24-bit RGB presentation.
    TrueColor,
}

/// Renderer-neutral facts detected from the terminal process environment.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TerminalCapabilities {
    /// Best-effort background appearance.
    pub background: TerminalBackground,
    /// Best-effort supported color depth.
    pub color_depth: TerminalColorDepth,
}

impl TerminalCapabilities {
    /// Detect capabilities from the current process environment.
    #[must_use]
    pub fn detect() -> Self {
        Self::detect_with(|name| switchy_env::var(name).ok())
    }

    /// Detect capabilities from an explicit environment lookup.
    ///
    /// This keeps policy deterministic and testable while allowing native
    /// frontends to supply a captured environment instead of global state.
    #[must_use]
    pub fn detect_with(mut value: impl FnMut(&str) -> Option<String>) -> Self {
        let no_color = value("NO_COLOR").is_some();
        let color_term = value("COLORTERM").unwrap_or_default().to_ascii_lowercase();
        let term = value("TERM").unwrap_or_default().to_ascii_lowercase();
        let color_depth = if no_color || term == "dumb" {
            TerminalColorDepth::Monochrome
        } else if matches!(color_term.as_str(), "truecolor" | "24bit") {
            TerminalColorDepth::TrueColor
        } else if term.contains("256color") {
            TerminalColorDepth::Ansi256
        } else {
            TerminalColorDepth::Ansi16
        };
        let background = value("COLORFGBG")
            .as_deref()
            .and_then(parse_colorfgbg_background)
            .unwrap_or_default();
        Self {
            background,
            color_depth,
        }
    }
}

/// What a host terminal shows beyond colors, so encoders keep it or degrade it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TerminalOutputFeatures {
    /// Styled and colored underlines: `SGR 4:2`..`4:5` (double, curly, dotted, dashed) and
    /// `SGR 58`/`59`. Without them an encoder writes a single underline (`SGR 4`) in the
    /// foreground color.
    pub styled_underlines: bool,
    /// OSC 8 hyperlinks. Without them an encoder writes linked cells unlinked.
    pub hyperlinks: bool,
}

impl TerminalOutputFeatures {
    /// Every feature: for hosts known to show them all.
    pub const ALL: Self = Self {
        styled_underlines: true,
        hyperlinks: true,
    };

    /// Detect features from the current process environment.
    #[must_use]
    pub fn detect() -> Self {
        Self::detect_with(|name| switchy_env::var(name).ok())
    }

    /// Detect features from an explicit environment lookup.
    ///
    /// A conservative allowlist, as for left/right margins: a terminal that does not know
    /// `SGR 4:x` may take `4:3` for `SGR 4` and `3` (italic), or `58` for an unknown color and
    /// garble what follows. True only for terminals identified directly (kitty, `WezTerm`,
    /// foot, Ghostty, iTerm2, Contour, Alacritty, and VTE 0.52 or later; for hyperlinks also VTE
    /// 0.50 and Windows Terminal) and never inside another multiplexer, which presents its own
    /// screen. A bmux pane (`BMUX_PANE`) shows them all: its grid keeps them, and its client
    /// degrades them for its own host (a bmux too old to keep them reads `4:x` as `4` and
    /// ignores `58` and OSC 8).
    #[must_use]
    pub fn detect_with(mut value: impl FnMut(&str) -> Option<String>) -> Self {
        let term = value("TERM").unwrap_or_default().to_ascii_lowercase();
        if value("TMUX").is_some()
            || value("STY").is_some()
            || value("ZELLIJ").is_some()
            || term.starts_with("screen")
            || term.starts_with("tmux")
        {
            return Self::default();
        }
        if value("BMUX_PANE").is_some() {
            return Self::ALL;
        }
        let program = value("TERM_PROGRAM")
            .unwrap_or_default()
            .to_ascii_lowercase();
        let vte = value("VTE_VERSION")
            .and_then(|version| version.trim().parse::<u32>().ok())
            .unwrap_or(0);
        let styled_underlines = matches!(
            program.as_str(),
            "iterm.app" | "ghostty" | "wezterm" | "foot" | "contour" | "kitty"
        ) || value("KITTY_WINDOW_ID").is_some()
            || value("WEZTERM_PANE").is_some()
            || value("ALACRITTY_WINDOW_ID").is_some()
            || matches!(
                term.as_str(),
                "xterm-kitty" | "xterm-ghostty" | "wezterm" | "alacritty" | "contour"
            )
            || term.starts_with("foot")
            || vte >= 5200;
        let hyperlinks = styled_underlines || vte >= 5000 || value("WT_SESSION").is_some();
        Self {
            styled_underlines,
            hyperlinks,
        }
    }
}

/// How well a terminal is known to draw a set of glyphs.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum GlyphSupport {
    /// Nothing says that it does.
    #[default]
    Unknown,
    /// It has them, or nearly every font does, but whether they show, and fill their cell
    /// without gaps, depends on its version or its fonts: good enough to ask for, not to pick
    /// unasked.
    Likely,
    /// It draws them itself, to the cell's edges, whatever its font.
    Drawn,
}

impl GlyphSupport {
    /// The support's name.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::Likely => "likely",
            Self::Drawn => "drawn by the terminal",
        }
    }
}

/// Which mosaic glyphs, finer than half blocks, a terminal shows. (Half blocks are taken for
/// granted.)
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct TerminalGlyphs {
    /// Quadrants, 2 × 2 (`U+2596` to `U+259F`).
    pub quadrants: GlyphSupport,
    /// Sextants, 2 × 3 (`U+1FB00` to `U+1FB3B`, Unicode 13).
    pub sextants: GlyphSupport,
    /// Octants, 2 × 4 (`U+1CD00` to `U+1CDE5`, Unicode 16, and 26 older glyphs).
    pub octants: GlyphSupport,
    /// Braille patterns, 2 × 4 dots (`U+2800` to `U+28FF`).
    pub braille: GlyphSupport,
}

impl TerminalGlyphs {
    /// The environment variable in which a user says what the terminal draws, for one that is
    /// not known or cannot be seen (inside a multiplexer): names of these fields, comma
    /// separated, or `none`. It replaces what is detected.
    pub const VARIABLE: &'static str = "BMUX_TERMINAL_GLYPHS";

    /// Every glyph, drawn by the terminal.
    pub const ALL: Self = Self {
        quadrants: GlyphSupport::Drawn,
        sextants: GlyphSupport::Drawn,
        octants: GlyphSupport::Drawn,
        braille: GlyphSupport::Drawn,
    };

    /// Detect glyphs from the current process environment.
    #[must_use]
    pub fn detect() -> Self {
        Self::detect_with(|name| switchy_env::var(name).ok())
    }

    /// Detect glyphs from an explicit environment lookup.
    ///
    /// Terminals that draw a set themselves are known by name, and by version where the
    /// environment has one and it matters (Ghostty draws octants from 1.2, `WezTerm` after its
    /// release of February 2024). Where a set came with some version the environment does not
    /// tell (octants in kitty and foot, sextants in Alacritty, either in VTE), it is
    /// [`GlyphSupport::Likely`]. Inside a multiplexer, a bmux pane included, the terminals that
    /// show the screen are not known and may be several: only what nearly every font has is
    /// likely there. The Linux console has 512 glyphs and none of these.
    #[must_use]
    pub fn detect_with(mut value: impl FnMut(&str) -> Option<String>) -> Self {
        use GlyphSupport::{Drawn, Likely, Unknown};

        if let Some(said) = value(Self::VARIABLE) {
            return Self::parse(&said);
        }
        let term = value("TERM").unwrap_or_default().to_ascii_lowercase();
        if matches!(term.as_str(), "" | "dumb" | "linux") {
            return Self::default();
        }
        // In nearly every monospace font, or one it falls back to.
        let fonts = Self {
            quadrants: Likely,
            braille: Likely,
            ..Self::default()
        };
        if ["TMUX", "STY", "ZELLIJ", "BMUX_PANE"]
            .iter()
            .any(|name| value(name).is_some())
            || term.starts_with("screen")
            || term.starts_with("tmux")
        {
            return fonts;
        }
        let program = value("TERM_PROGRAM")
            .unwrap_or_default()
            .to_ascii_lowercase();
        let version = value("TERM_PROGRAM_VERSION").unwrap_or_default();
        let drawn = |octants: GlyphSupport| Self {
            octants,
            ..Self::ALL
        };
        if program == "ghostty" || term == "xterm-ghostty" {
            let mut parts = version.split('.').map(|part| part.parse::<u32>().ok());
            let version = (parts.next().flatten(), parts.next().flatten());
            let octants = version >= (Some(1), Some(2));
            return drawn(if octants { Drawn } else { Likely });
        }
        if program == "wezterm" || term == "wezterm" || value("WEZTERM_PANE").is_some() {
            // Its versions are dates: `20240203-110809-5046fc22`.
            let date = version.split('-').next().and_then(|date| date.parse().ok());
            let octants = date.is_some_and(|date: u32| date > 20_240_203);
            return drawn(if octants { Drawn } else { Unknown });
        }
        if program == "kitty" || term == "xterm-kitty" || value("KITTY_WINDOW_ID").is_some() {
            return drawn(Likely);
        }
        if program == "foot" || term.starts_with("foot") {
            return drawn(Likely);
        }
        if program == "alacritty"
            || term.starts_with("alacritty")
            || value("ALACRITTY_WINDOW_ID").is_some()
        {
            return Self {
                quadrants: Drawn,
                sextants: Likely,
                ..fonts
            };
        }
        if value("VTE_VERSION").is_some() {
            return Self {
                quadrants: Drawn,
                sextants: Likely,
                octants: Likely,
                ..fonts
            };
        }
        fonts
    }

    fn parse(said: &str) -> Self {
        let mut glyphs = Self::default();
        for name in said.split(',') {
            match name.trim().to_ascii_lowercase().as_str() {
                "all" => return Self::ALL,
                "quadrants" => glyphs.quadrants = GlyphSupport::Drawn,
                "sextants" => glyphs.sextants = GlyphSupport::Drawn,
                "octants" => glyphs.octants = GlyphSupport::Drawn,
                "braille" => glyphs.braille = GlyphSupport::Drawn,
                _ => {}
            }
        }
        glyphs
    }
}

/// How a presenter shows pictures of pixels, if it does.
///
/// `bmux_image` detects a terminal's (`HostImageCapabilities::graphics`) and encodes for it; a
/// presenter that draws images itself (a window, a browser) says so. What is presented
/// elsewhere as well (another viewer, a recording) still needs cells.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
#[allow(clippy::struct_excessive_bools)] // Independent facts: a target has any mix of them.
pub struct TerminalGraphics {
    /// The presenter draws image contributions itself, at its own resolution.
    pub presenter: bool,
    /// The kitty graphics protocol.
    pub kitty: bool,
    /// Sixels.
    pub sixel: bool,
    /// iTerm2's inline images (`OSC 1337`).
    pub iterm2: bool,
    /// A cell's size in pixels, where known.
    pub cell: Option<[u16; 2]>,
}

/// What the terminal, window or browser a frame is shown on can show.
///
/// It says nothing about anyone else who may see the same frame (a remote viewer, a recording),
/// so who shows pixels paints cells under them.
///
/// A presenter's owner declares it
/// ([`PictureCapabilities::with_display`](crate::native_picture::PictureCapabilities::with_display)),
/// and what paints reads it from the frame ([`PaintCx::display`](crate::paint::PaintCx::display)).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct DisplayCapabilities {
    /// Its colours.
    pub colors: TerminalColorDepth,
    /// Its glyphs beyond half blocks.
    pub glyphs: TerminalGlyphs,
    /// The pictures it shows.
    pub graphics: TerminalGraphics,
    /// Its 16 ANSI colours, where they are known.
    pub ansi: Option<[bmux_color::Rgb; 16]>,
}

impl DisplayCapabilities {
    /// A terminal of which nothing is known but that it has every colour: half blocks.
    pub const TRUE_COLOR: Self = Self {
        colors: TerminalColorDepth::TrueColor,
        glyphs: TerminalGlyphs {
            quadrants: GlyphSupport::Unknown,
            sextants: GlyphSupport::Unknown,
            octants: GlyphSupport::Unknown,
            braille: GlyphSupport::Unknown,
        },
        graphics: TerminalGraphics {
            presenter: false,
            kitty: false,
            sixel: false,
            iterm2: false,
            cell: None,
        },
        ansi: None,
    };

    /// The colours and glyphs of the terminal this process runs in, by its environment. Its
    /// graphics are for whoever writes images to it to add ([`Self::graphics`]).
    #[must_use]
    pub fn detect() -> Self {
        Self {
            colors: TerminalCapabilities::detect().color_depth,
            glyphs: TerminalGlyphs::detect(),
            ..Self::TRUE_COLOR
        }
    }

    /// Return these with `colors`.
    #[must_use]
    pub const fn colors(mut self, colors: TerminalColorDepth) -> Self {
        self.colors = colors;
        self
    }

    /// Return these with `glyphs`.
    #[must_use]
    pub const fn glyphs(mut self, glyphs: TerminalGlyphs) -> Self {
        self.glyphs = glyphs;
        self
    }

    /// Return these with `graphics`.
    #[must_use]
    pub const fn graphics(mut self, graphics: TerminalGraphics) -> Self {
        self.graphics = graphics;
        self
    }

    /// Return these with the terminal's 16 colours.
    #[must_use]
    pub const fn ansi(mut self, colors: Option<[bmux_color::Rgb; 16]>) -> Self {
        self.ansi = colors;
        self
    }
}

impl Default for DisplayCapabilities {
    fn default() -> Self {
        Self::TRUE_COLOR
    }
}

/// Colors a host shows in place of the terminal's own.
///
/// Cells without a color, or with one of the 16 ANSI colors, are written in them. Cells keep naming the default, so nothing that looks
/// at them changes; `None` leaves the terminal's.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DefaultColors {
    /// Text without a color of its own.
    pub foreground: Option<[u8; 3]>,
    /// Cells without a background of their own.
    pub background: Option<[u8; 3]>,
    /// The cursor, unless a program set its color.
    pub cursor: Option<[u8; 3]>,
    /// The 16 ANSI colors.
    pub ansi: [Option<[u8; 3]>; 16],
}

impl DefaultColors {
    /// Whether every color is the terminal's own.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// `style` with these colors in place of the default and ANSI ones it names.
    #[must_use]
    pub fn resolve(&self, mut style: crate::style::Style) -> crate::style::Style {
        use crate::style::Color;
        let resolve = |color: Option<Color>, default: Option<[u8; 3]>| {
            let own = match color {
                None | Some(Color::Default) => default,
                Some(named) => named
                    .ansi_index()
                    .and_then(|index| self.ansi[usize::from(index)]),
            };
            own.map_or(color, |[r, g, b]| Some(Color::Rgb(r, g, b)))
        };
        style.fg = resolve(style.fg, self.foreground);
        style.bg = resolve(style.bg, self.background);
        // An underline without a color of its own is drawn in the text's.
        style.underline_color = resolve(style.underline_color, None);
        style
    }
}

/// How an ANSI encoder writes styles: colors reduced to a depth, the features the host shows,
/// the hyperlinks the cells name, and the colors of cells that name none.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AnsiOutput<'links> {
    /// Colors are reduced to this depth.
    pub color_depth: TerminalColorDepth,
    /// Features beyond colors.
    pub features: TerminalOutputFeatures,
    /// The targets of the hyperlinks cells name; a cell naming one it lacks is written
    /// unlinked.
    pub links: Option<&'links crate::link::LinkTable>,
    /// Colors in place of the terminal's own.
    pub defaults: Option<&'links DefaultColors>,
}

impl From<TerminalColorDepth> for AnsiOutput<'_> {
    /// Colors reduced to `color_depth`, and no feature beyond them.
    fn from(color_depth: TerminalColorDepth) -> Self {
        Self {
            color_depth,
            features: TerminalOutputFeatures::default(),
            links: None,
            defaults: None,
        }
    }
}

impl<'links> AnsiOutput<'links> {
    /// `style` as this output writes it.
    #[must_use]
    pub fn reduce(self, style: crate::style::Style) -> crate::style::Style {
        let style = self
            .defaults
            .map_or(style, |defaults| defaults.resolve(style));
        let mut style = style.quantized(self.color_depth);
        if !self.features.styled_underlines {
            style = style.plain_underline();
        }
        if style.link.is_some_and(|key| self.link(key).is_none()) {
            style.link = None;
        }
        style
    }

    /// The hyperlink `key` names, when the host shows hyperlinks.
    #[must_use]
    pub fn link(self, key: crate::link::LinkKey) -> Option<&'links crate::link::Hyperlink> {
        if self.features.hyperlinks {
            self.links?.get(key)
        } else {
            None
        }
    }
}

impl TerminalCapabilities {
    /// `DECRQM` query for DEC private mode 69 (left/right margin mode, `DECLRMM`).
    ///
    /// Terminals that implement `DECRQM` reply with `CSI ? 69 ; <Ps> $ y`, which
    /// can be parsed with [`Self::parse_left_right_margins_reply`].
    pub const LEFT_RIGHT_MARGINS_QUERY: &'static [u8] = b"\x1b[?69$p";

    /// Whether the terminal is known to implement left/right margin mode
    /// (DEC private mode 69 with DECSLRM), detected from the current process
    /// environment. See [`Self::left_right_margins_with`].
    #[must_use]
    pub fn left_right_margins() -> bool {
        Self::left_right_margins_with(|name| switchy_env::var(name).ok())
    }

    /// Whether the terminal is known to implement left/right margin mode,
    /// detected from an explicit environment lookup.
    ///
    /// Terminals that do not implement the mode misread its sequences, so
    /// this is a conservative allowlist: true only for terminals identified
    /// directly (iTerm2, Ghostty, `WezTerm`, Foot, Contour, and Mintty through
    /// `TERM_PROGRAM`/`TERM`, and xterm through `XTERM_VERSION`) and never
    /// inside a multiplexer (`TMUX`, `STY`, `BMUX_PANE`, or a `screen`/`tmux`
    /// `TERM`), which presents its own screen to the application.
    #[must_use]
    pub fn left_right_margins_with(mut value: impl FnMut(&str) -> Option<String>) -> bool {
        let term = value("TERM").unwrap_or_default().to_ascii_lowercase();
        if value("TMUX").is_some()
            || value("STY").is_some()
            || value("BMUX_PANE").is_some()
            || term.starts_with("screen")
            || term.starts_with("tmux")
        {
            return false;
        }
        let program = value("TERM_PROGRAM")
            .unwrap_or_default()
            .to_ascii_lowercase();
        matches!(
            program.as_str(),
            "iterm.app" | "ghostty" | "wezterm" | "foot" | "contour" | "mintty"
        ) || term == "xterm-ghostty"
            || term == "wezterm"
            || term.starts_with("foot")
            || term.starts_with("contour")
            || term.starts_with("mintty")
            || value("XTERM_VERSION").is_some()
    }

    /// Parse a `DECRPM` reply (`CSI ? 69 ; <Ps> $ y`) for left/right margin mode
    /// (`DECLRMM`, DEC private mode 69) from a terminal response buffer.
    ///
    /// * Returns `Some(true)` when `Ps` is `1` (set) or `2` (reset), indicating
    ///   `DECLRMM` is recognized and changeable.
    /// * Returns `Some(false)` when `Ps` is `0` (not recognized) or `4`
    ///   (permanently reset), indicating `DECLRMM` is unsupported.
    /// * Returns `None` when `Ps` is `3` (permanently set) or out of range, or
    ///   when no valid reply is present, so callers can fall back to environment
    ///   heuristics.
    #[must_use]
    pub fn parse_left_right_margins_reply(response: &[u8]) -> Option<bool> {
        const PREFIX: &[u8] = b"\x1b[?69;";
        let mut rest = response;
        while let Some(pos) = rest
            .windows(PREFIX.len())
            .position(|window| window == PREFIX)
        {
            let after_prefix = &rest[pos + PREFIX.len()..];
            let digit_len = after_prefix
                .iter()
                .take_while(|byte| byte.is_ascii_digit())
                .count();
            if digit_len > 0 && after_prefix[digit_len..].starts_with(b"$y") {
                let digits = std::str::from_utf8(&after_prefix[..digit_len]).ok()?;
                return match digits.parse::<u8>().ok() {
                    Some(1 | 2) => Some(true),
                    Some(0 | 4) => Some(false),
                    _ => None,
                };
            }
            rest = &rest[pos + 1..];
        }
        None
    }
}

fn parse_colorfgbg_background(value: &str) -> Option<TerminalBackground> {
    let index = value.rsplit(';').next()?.trim().parse::<u8>().ok()?;
    Some(if index <= 6 || index == 8 {
        TerminalBackground::Dark
    } else {
        TerminalBackground::Light
    })
}

/// Number of ANSI palette entries requested by [`TerminalColorReport::QUERY`].
pub const REPORTED_PALETTE_LEN: usize = 16;

/// Terminal-reported default colors and base palette.
///
/// Terminals answer OSC 10 (foreground), OSC 11 (background), and OSC 4
/// (palette) queries with their actual RGB values. Applications write
/// [`Self::QUERY`] once and feed opaque input frames to [`Self::observe`];
/// terminals that do not support a query simply never answer it, so every
/// field stays optional and nothing blocks waiting for a reply.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TerminalColorReport {
    /// Default foreground color.
    pub foreground: Option<bmux_color::Rgb>,
    /// Default background color.
    pub background: Option<bmux_color::Rgb>,
    /// ANSI palette entries 0–15.
    pub palette: [Option<bmux_color::Rgb>; REPORTED_PALETTE_LEN],
}

impl TerminalColorReport {
    /// Query for the default foreground, background, and palette entries 0–15.
    pub const QUERY: &'static [u8] = b"\x1b]10;?\x1b\\\x1b]11;?\x1b\\\x1b]4;0;?;1;?;2;?;3;?;4;?;5;?;6;?;7;?;8;?;9;?;10;?;11;?;12;?;13;?;14;?;15;?\x1b\\";

    /// Record a color reply contained in one complete OSC frame.
    ///
    /// Returns `true` when the frame was a recognized color report (and should
    /// therefore not be treated as user input). Malformed or unrelated frames
    /// return `false` and leave the report unchanged.
    pub fn observe(&mut self, frame: &[u8]) -> bool {
        let Some(body) = osc_body(frame) else {
            return false;
        };
        let Ok(body) = std::str::from_utf8(body) else {
            return false;
        };
        let mut fields = body.split(';');
        match fields.next() {
            Some("10") => fields
                .next()
                .and_then(parse_x11_rgb)
                .map(|color| self.foreground = Some(color))
                .is_some(),
            Some("11") => fields
                .next()
                .and_then(parse_x11_rgb)
                .map(|color| self.background = Some(color))
                .is_some(),
            Some("4") => {
                let mut recognized = false;
                while let (Some(index), Some(value)) = (fields.next(), fields.next()) {
                    let (Ok(index), Some(color)) = (index.parse::<usize>(), parse_x11_rgb(value))
                    else {
                        continue;
                    };
                    if let Some(slot) = self.palette.get_mut(index) {
                        *slot = Some(color);
                        recognized = true;
                    }
                }
                recognized
            }
            _ => false,
        }
    }

    /// Background appearance implied by the reported background color.
    #[must_use]
    pub fn background_appearance(&self) -> TerminalBackground {
        self.background
            .map_or(TerminalBackground::Unknown, |background| {
                if background.contrast_ratio(bmux_color::Rgb::WHITE)
                    >= background.contrast_ratio(bmux_color::Rgb::BLACK)
                {
                    TerminalBackground::Dark
                } else {
                    TerminalBackground::Light
                }
            })
    }

    /// Return the reported palette as a complete array when every entry is known.
    #[must_use]
    pub fn complete_palette(&self) -> Option<[bmux_color::Rgb; REPORTED_PALETTE_LEN]> {
        let mut palette = [bmux_color::Rgb::BLACK; REPORTED_PALETTE_LEN];
        for (slot, reported) in palette.iter_mut().zip(self.palette) {
            *slot = reported?;
        }
        Some(palette)
    }
}

/// Strip the OSC introducer and BEL/ST terminator from one frame.
fn osc_body(frame: &[u8]) -> Option<&[u8]> {
    let body = frame.strip_prefix(b"\x1b]")?;
    body.strip_suffix(b"\x1b\\")
        .or_else(|| body.strip_suffix(b"\x07"))
}

/// Parse X11 `rgb:R/G/B` (1–4 hex digits per channel) or `#rrggbb` color specs.
fn parse_x11_rgb(value: &str) -> Option<bmux_color::Rgb> {
    if let Some(hex) = value.strip_prefix('#') {
        return (hex.len() == 6).then(|| bmux_color::Rgb::from_hex(hex).ok())?;
    }
    let channels = value.strip_prefix("rgb:")?;
    let mut parts = channels.split('/');
    let mut parse = || -> Option<u8> {
        let part = parts.next()?;
        if part.is_empty() || part.len() > 4 {
            return None;
        }
        let raw = u32::from_str_radix(part, 16).ok()?;
        #[allow(clippy::cast_possible_truncation)] // part.len() is in 1..=4.
        let max = (1_u32 << (4 * part.len() as u32)) - 1;
        u8::try_from((raw * 255 + max / 2) / max).ok()
    };
    let color = bmux_color::Rgb::new(parse()?, parse()?, parse()?);
    parts.next().is_none().then_some(color)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    #[test]
    fn glyphs_are_known_by_terminal_and_never_through_a_multiplexer() {
        use GlyphSupport::{Drawn, Likely, Unknown};

        let detect = |values: &[(&str, &str)]| {
            let values: BTreeMap<_, _> = values.iter().copied().collect();
            let glyphs =
                TerminalGlyphs::detect_with(|name| values.get(name).map(|&value| value.to_owned()));
            [
                glyphs.quadrants,
                glyphs.sextants,
                glyphs.octants,
                glyphs.braille,
            ]
        };
        let fonts = [Likely, Unknown, Unknown, Likely];
        assert_eq!(detect(&[]), [Unknown; 4]);
        assert_eq!(detect(&[("TERM", "linux")]), [Unknown; 4]);
        assert_eq!(detect(&[("TERM", "xterm-256color")]), fonts);
        let ghostty = ("TERM", "xterm-ghostty");
        for (version, octants) in [("1.1.3", Likely), ("1.2.0", Drawn), ("2.0", Drawn)] {
            let found = detect(&[ghostty, ("TERM_PROGRAM_VERSION", version)]);
            assert_eq!(found, [Drawn, Drawn, octants, Drawn], "{version}");
        }
        assert_eq!(detect(&[ghostty, ("TMUX", "/tmp/tmux")]), fonts);
        assert_eq!(detect(&[ghostty, ("BMUX_PANE", "1")]), fonts);
        assert_eq!(
            detect(&[("TERM", "xterm-kitty")]),
            [Drawn, Drawn, Likely, Drawn]
        );
        for (version, octants) in [
            ("20240203-110809-5046fc22", Unknown),
            ("20250101-000000-00000000", Drawn),
        ] {
            let found = detect(&[
                ("TERM", "xterm-256color"),
                ("TERM_PROGRAM", "WezTerm"),
                ("TERM_PROGRAM_VERSION", version),
            ]);
            assert_eq!(found, [Drawn, Drawn, octants, Drawn], "{version}");
        }
        // The user knows better, a pane included.
        let said = ("BMUX_TERMINAL_GLYPHS", "octants, Braille");
        assert_eq!(
            detect(&[ghostty, ("BMUX_PANE", "1"), said]),
            [Unknown, Unknown, Drawn, Drawn]
        );
        assert_eq!(
            detect(&[ghostty, ("BMUX_TERMINAL_GLYPHS", "none")]),
            [Unknown; 4]
        );
    }

    fn detect(values: &[(&str, &str)]) -> TerminalCapabilities {
        let values = values
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect::<BTreeMap<_, _>>();
        TerminalCapabilities::detect_with(|name| values.get(name).cloned())
    }

    #[test]
    fn detects_background_and_truecolor_independently() {
        assert_eq!(
            detect(&[("COLORFGBG", "15;0"), ("COLORTERM", "truecolor")]),
            TerminalCapabilities {
                background: TerminalBackground::Dark,
                color_depth: TerminalColorDepth::TrueColor,
            }
        );
        assert_eq!(
            detect(&[("COLORFGBG", "0;15"), ("TERM", "xterm-256color")]),
            TerminalCapabilities {
                background: TerminalBackground::Light,
                color_depth: TerminalColorDepth::Ansi256,
            }
        );
    }

    #[test]
    fn unknown_background_and_no_color_are_conservative() {
        assert_eq!(
            detect(&[("NO_COLOR", "1"), ("COLORFGBG", "unknown")]),
            TerminalCapabilities {
                background: TerminalBackground::Unknown,
                color_depth: TerminalColorDepth::Monochrome,
            }
        );
    }

    #[test]
    fn left_right_margins_are_detected_only_for_known_terminals_outside_multiplexers() {
        let margins = |values: &[(&str, &str)]| {
            let values = values
                .iter()
                .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
                .collect::<BTreeMap<_, _>>();
            TerminalCapabilities::left_right_margins_with(|name| values.get(name).cloned())
        };
        // Known DECSLRM-capable terminals.
        assert!(margins(&[("TERM_PROGRAM", "iTerm.app")]));
        assert!(margins(&[("TERM_PROGRAM", "ghostty")]));
        assert!(margins(&[("TERM", "xterm-ghostty")]));
        assert!(margins(&[
            ("TERM", "xterm-256color"),
            ("XTERM_VERSION", "XTerm(390)")
        ]));
        assert!(margins(&[("TERM_PROGRAM", "WezTerm")]));
        assert!(margins(&[("TERM", "wezterm")]));
        assert!(margins(&[("TERM", "foot")]));
        assert!(margins(&[("TERM", "foot-extra")]));
        assert!(margins(&[("TERM_PROGRAM", "foot")]));
        assert!(margins(&[("TERM_PROGRAM", "contour")]));
        assert!(margins(&[("TERM_PROGRAM", "Contour")]));
        assert!(margins(&[("TERM", "contour-latest")]));
        assert!(margins(&[("TERM_PROGRAM", "mintty")]));
        assert!(margins(&[("TERM", "mintty-direct")]));

        // Terminals without DECSLRM or generic TERM values stay disabled.
        assert!(!margins(&[("TERM_PROGRAM", "Apple_Terminal")]));
        assert!(!margins(&[("TERM", "xterm-256color")]));
        assert!(!margins(&[("TERM", "xterm-kitty")]));
        assert!(!margins(&[("TERM_PROGRAM", "kitty")]));
        assert!(!margins(&[("TERM", "alacritty")]));
        assert!(!margins(&[("TERM_PROGRAM", "Alacritty")]));

        // Multiplexers always suppress the environment heuristic.
        assert!(!margins(&[
            ("TERM_PROGRAM", "iTerm.app"),
            ("TMUX", "/tmp/tmux,1,0")
        ]));
        assert!(!margins(&[
            ("TERM_PROGRAM", "WezTerm"),
            ("STY", "1234.pts-0.host")
        ]));
        assert!(!margins(&[("TERM", "foot"), ("BMUX_PANE", "pane-1")]));
        assert!(!margins(&[
            ("TERM_PROGRAM", "iTerm.app"),
            ("TERM", "screen-256color")
        ]));
        assert!(!margins(&[
            ("TERM_PROGRAM", "WezTerm"),
            ("TERM", "tmux-256color")
        ]));
    }

    #[test]
    fn decrqm_left_right_margins_query_and_reply_parsing() {
        assert_eq!(
            TerminalCapabilities::LEFT_RIGHT_MARGINS_QUERY,
            b"\x1b[?69$p"
        );

        // Ps = 0 (not recognized) and Ps = 4 (permanently reset) -> unsupported.
        assert_eq!(
            TerminalCapabilities::parse_left_right_margins_reply(b"\x1b[?69;0$y"),
            Some(false)
        );
        assert_eq!(
            TerminalCapabilities::parse_left_right_margins_reply(b"\x1b[?69;4$y"),
            Some(false)
        );

        // Ps = 1 (set) and Ps = 2 (reset) -> supported.
        assert_eq!(
            TerminalCapabilities::parse_left_right_margins_reply(b"\x1b[?69;1$y"),
            Some(true)
        );
        assert_eq!(
            TerminalCapabilities::parse_left_right_margins_reply(b"\x1b[?69;2$y"),
            Some(true)
        );
        assert_eq!(
            TerminalCapabilities::parse_left_right_margins_reply(b"\x1b[?69;02$y"),
            Some(true)
        );

        // Ps = 3 (permanently set) -> fall back to environment heuristic.
        assert_eq!(
            TerminalCapabilities::parse_left_right_margins_reply(b"\x1b[?69;3$y"),
            None
        );

        // Embedded alongside DA1 or noise.
        assert_eq!(
            TerminalCapabilities::parse_left_right_margins_reply(b"\x1b[?69;2$y\x1b[?62;1;4c"),
            Some(true)
        );
        assert_eq!(
            TerminalCapabilities::parse_left_right_margins_reply(b"\x1b[?62;1;4c\x1b[?69;0$y"),
            Some(false)
        );
        assert_eq!(
            TerminalCapabilities::parse_left_right_margins_reply(b"\x1b[?69;bad\x1b[?69;1$y"),
            Some(true)
        );

        // Malformed, unrelated, or out-of-range replies -> None.
        for reply in [
            b"".as_slice(),
            b"\x1b[?62;1;4c",
            b"\x1b[?69;$y",
            b"\x1b[?69;5$y",
            b"\x1b[?69;999$y",
            b"\x1b[?69;2$x",
            b"\x1b[?69;2y",
            b"\x1b[?69;2$",
            b"\x1b[?69;2;0$y",
            b"\x1b[69;2$y",
            b"\x1b[?2026;2$y",
        ] {
            assert_eq!(
                TerminalCapabilities::parse_left_right_margins_reply(reply),
                None,
                "{reply:?}"
            );
        }
    }

    #[test]
    fn color_report_parses_st_and_bel_replies_with_any_digit_width() {
        let mut report = TerminalColorReport::default();
        assert!(report.observe(b"\x1b]11;rgb:1e1e/2e2e/3e3e\x1b\\"));
        assert!(report.observe(b"\x1b]10;rgb:f/e/d\x07"));
        assert!(report.observe(b"\x1b]4;1;rgb:cd/00/00;9;#ff0000\x1b\\"));
        assert_eq!(
            report.background,
            Some(bmux_color::Rgb::new(0x1e, 0x2e, 0x3e))
        );
        assert_eq!(
            report.foreground,
            Some(bmux_color::Rgb::new(0xff, 0xee, 0xdd))
        );
        assert_eq!(report.palette[1], Some(bmux_color::Rgb::new(0xcd, 0, 0)));
        assert_eq!(report.palette[9], Some(bmux_color::Rgb::new(0xff, 0, 0)));
        assert_eq!(report.background_appearance(), TerminalBackground::Dark);
        assert_eq!(report.complete_palette(), None);
    }

    #[test]
    fn color_report_ignores_unrelated_and_malformed_frames() {
        let mut report = TerminalColorReport::default();
        for frame in [
            b"\x1b]11;?\x1b\\".as_slice(),
            b"\x1b]11;rgb:zz/00/00\x1b\\",
            b"\x1b]11;rgb:00/00\x1b\\",
            b"\x1b]11;rgb:00000/0/0\x1b\\",
            b"\x1b]4;99;rgb:0/0/0\x1b\\",
            b"\x1b]52;c;aGk=\x07",
            b"\x1b[?1;2c",
            b"\x1b]11;rgb:0/0/0",
        ] {
            assert!(!report.observe(frame), "{frame:?}");
        }
        assert_eq!(report, TerminalColorReport::default());
    }

    #[test]
    fn light_background_and_complete_palette_are_reported() {
        let mut report = TerminalColorReport::default();
        report.observe(b"\x1b]11;rgb:ffff/ffff/f0f0\x1b\\");
        assert_eq!(report.background_appearance(), TerminalBackground::Light);
        for index in 0..REPORTED_PALETTE_LEN {
            let frame = format!("\x1b]4;{index};rgb:{index:x}/0/0\x07");
            assert!(report.observe(frame.as_bytes()));
        }
        assert_eq!(
            report.complete_palette().map(|palette| palette[15].r),
            Some(255)
        );
    }

    #[test]
    fn query_requests_each_reported_color() {
        let query = std::str::from_utf8(TerminalColorReport::QUERY).unwrap();
        assert!(query.contains("]10;?") && query.contains("]11;?"));
        assert!(query.contains(";15;?"));
    }
}
