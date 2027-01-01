//! Host terminal image capability detection.
//!
//! Probes the host terminal at attach time to determine which image
//! protocols are supported, allowing the compositor to emit images in
//! the best available format.

use crate::model::ImageProtocol;

/// What Kitty, Ghostty and WezTerm are given of Kitty images on one screen. Each keeps 320 MB
/// (Ghostty's `image-storage-limit` can change it) and then gives up images as it likes: a little
/// less leaves the choice to the compositor, which knows what it will show again.
const KNOWN_KITTY_STORAGE: usize = 300_000_000;

/// Detected host terminal image capabilities.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HostImageCapabilities {
    /// Host supports Sixel graphics.
    pub sixel: bool,
    /// Host supports Kitty graphics protocol.
    pub kitty_graphics: bool,
    /// Host supports iTerm2 inline images (OSC 1337).
    pub iterm2_inline: bool,
    /// Maximum image width in pixels (if reported by the terminal).
    pub max_pixel_width: Option<u32>,
    /// Maximum image height in pixels (if reported by the terminal).
    pub max_pixel_height: Option<u32>,
    /// Most bytes of decoded Kitty images to leave with the terminal on one screen, if it is
    /// known what it keeps.
    pub kitty_storage: Option<usize>,
    /// Cell dimensions in pixels (width, height). (0, 0) = unknown.
    pub cell_pixel_width: u16,
    pub cell_pixel_height: u16,
}

impl HostImageCapabilities {
    /// Cell metrics for fitting. Unknown hosts use an explicit 8x16 estimate,
    /// not square cells; measured dimensions always take precedence.
    #[must_use]
    pub const fn fitting_cell_size(&self) -> (u16, u16) {
        if self.cell_pixel_width != 0 && self.cell_pixel_height != 0 {
            (self.cell_pixel_width, self.cell_pixel_height)
        } else {
            (8, 16)
        }
    }

    /// Returns the preferred image protocol based on detected capabilities.
    ///
    /// Preference order: Kitty > Sixel > iTerm2.
    /// Kitty is preferred because it supports transmit-once-place-many,
    /// reducing bandwidth for redraws.
    pub fn preferred_protocol(&self) -> Option<ImageProtocol> {
        if self.kitty_graphics {
            Some(ImageProtocol::KittyGraphics)
        } else if self.sixel {
            Some(ImageProtocol::Sixel)
        } else if self.iterm2_inline {
            Some(ImageProtocol::ITerm2)
        } else {
            None
        }
    }

    /// These capabilities with `protocol` as the only one, so that images are sent with it
    /// whatever else the host supports; with none if it does not support `protocol`.
    #[must_use]
    pub const fn only(mut self, protocol: ImageProtocol) -> Self {
        self.kitty_graphics &= matches!(protocol, ImageProtocol::KittyGraphics);
        self.sixel &= matches!(protocol, ImageProtocol::Sixel);
        self.iterm2_inline &= matches!(protocol, ImageProtocol::ITerm2);
        self
    }

    /// What the host shows of pictures, for whoever chooses how to draw one. Only protocols
    /// this build encodes count.
    #[must_use]
    pub fn graphics(&self) -> bmux_tui::capabilities::TerminalGraphics {
        let known = self.cell_pixel_width != 0 && self.cell_pixel_height != 0;
        bmux_tui::capabilities::TerminalGraphics {
            presenter: false,
            kitty: self.kitty_graphics && cfg!(feature = "kitty"),
            sixel: self.sixel && cfg!(feature = "sixel"),
            iterm2: self.iterm2_inline && cfg!(feature = "iterm2"),
            cell: known.then_some([self.cell_pixel_width, self.cell_pixel_height]),
        }
    }

    /// Whether any image protocol is available.
    pub fn any_supported(&self) -> bool {
        self.sixel || self.kitty_graphics || self.iterm2_inline
    }
}

/// Detect host terminal image capabilities from environment heuristics.
///
/// This function performs no terminal I/O and does not consume input. It is
/// safe to call before runtime input admission begins. Applications that opt
/// into active terminal queries must call [`detect_with_queries`] while raw
/// mode is active and before starting any competing input reader.
pub fn detect_from_env() -> HostImageCapabilities {
    let mut caps = HostImageCapabilities::default();
    let (width, height) = query_cell_pixel_size();
    if width != 0 && height != 0 {
        caps.cell_pixel_width = width;
        caps.cell_pixel_height = height;
    }

    // A BMUX pane is an emulated terminal boundary. Never inherit physical-host
    // capability hints such as TERM_PROGRAM=ghostty into the pane. BMUX
    // advertises only protocols its pane interceptor can safely virtualize.
    if switchy_env::var_os("BMUX_PANE").is_some() {
        match switchy_env::var("BMUX_IMAGE_PROTOCOL")
            .unwrap_or_default()
            .to_ascii_lowercase()
            .as_str()
        {
            "kitty" => caps.kitty_graphics = true,
            "sixel" => caps.sixel = true,
            "iterm2" => caps.iterm2_inline = true,
            _ => {}
        }
        return caps;
    }

    // -- Environment variable heuristics ----------------------------------

    let term_program = switchy_env::var("TERM_PROGRAM").unwrap_or_default();
    let term_program_normalized = term_program.to_ascii_lowercase();
    let lc_terminal = switchy_env::var("LC_TERMINAL").unwrap_or_default();

    match term_program_normalized.as_str() {
        "iterm.app" => {
            caps.iterm2_inline = true;
            // iTerm2 also supports sixel since v3.3.0
            caps.sixel = true;
        }
        "wezterm" => {
            caps.sixel = true;
            caps.kitty_graphics = true;
            caps.kitty_storage = Some(KNOWN_KITTY_STORAGE);
            caps.iterm2_inline = true;
        }
        "ghostty" => {
            caps.kitty_graphics = true;
            caps.kitty_storage = Some(KNOWN_KITTY_STORAGE);
        }
        _ => {}
    }

    if lc_terminal == "iTerm2" {
        caps.iterm2_inline = true;
        caps.sixel = true;
    }

    let term = switchy_env::var("TERM").unwrap_or_default();
    let term_normalized = term.to_ascii_lowercase();
    if term_normalized.contains("kitty") || term_normalized.contains("ghostty") {
        caps.kitty_graphics = true;
        caps.kitty_storage = Some(KNOWN_KITTY_STORAGE);
    }

    // foot terminal
    if term_program == "foot" || term.starts_with("foot") {
        caps.sixel = true;
    }

    // Alacritty supports sixel since 0.14
    if term_program == "Alacritty" || term.starts_with("alacritty") {
        caps.sixel = true;
    }

    // Windows Terminal
    if term_program == "Windows_Terminal" {
        caps.sixel = true;
    }

    caps
}

#[cfg(not(feature = "simulator"))]
mod native;
#[cfg(not(feature = "simulator"))]
pub use native::{detect_with_queries, query_cell_pixel_size};

/// A simulated terminal reports no pixels.
#[cfg(feature = "simulator")]
#[must_use]
pub const fn query_cell_pixel_size() -> (u16, u16) {
    (0, 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preferred_protocol_order() {
        let caps = HostImageCapabilities {
            sixel: true,
            kitty_graphics: true,
            iterm2_inline: true,
            ..Default::default()
        };
        assert_eq!(
            caps.preferred_protocol(),
            Some(ImageProtocol::KittyGraphics)
        );

        let caps = HostImageCapabilities {
            sixel: true,
            kitty_graphics: false,
            iterm2_inline: true,
            ..Default::default()
        };
        assert_eq!(caps.preferred_protocol(), Some(ImageProtocol::Sixel));
    }

    #[test]
    fn no_support_returns_none() {
        let caps = HostImageCapabilities::default();
        assert_eq!(caps.preferred_protocol(), None);
        assert!(!caps.any_supported());
    }
}
