//! Picture capabilities viewers declare in their presentation subscriptions (F7).
//!
//! A viewer that can draw projected pictures itself declares it explicitly with
//! `GET /presentation?version=2&pictures=<token>`; the host never infers it. The frame authority
//! feeding this host prepares frames for the union of what viewers declared recently
//! ([`crate::ViewControl::picture_demand`]), and each viewer receives the representation it
//! subscribed to: version 1 (cells only, the fallback of every draw) or version 2 (the cells
//! and the native draws beside them). Viewers that declare nothing, and hosts that do not offer
//! version 2, stay on cells.
use std::time::{Duration, Instant};

/// How long a declaration counts toward the demand after the viewer's last subscription
/// request. Polling viewers renew it at least every poll timeout.
pub(crate) const DEMAND_WINDOW: Duration = Duration::from_secs(60);

/// The projections a viewer draws pictures through itself.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ViewerProjections {
    /// None: cells only.
    #[default]
    None,
    /// Every class but projective.
    Affine,
    /// Every class.
    Projective,
}

/// What a viewer draws besides cells, as declared in its subscription.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct ViewerPictures {
    pub native: ViewerProjections,
    /// It rasterizes pictures beyond `native` to pixels itself.
    pub pixel_fallback: bool,
}

impl ViewerPictures {
    /// Cells only: what a viewer that declares nothing gets.
    pub const CELLS_ONLY: Self = Self {
        native: ViewerProjections::None,
        pixel_fallback: false,
    };

    /// Parse a subscription token: `none`, `affine` or `projective`, optionally followed by
    /// `-pixels`.
    #[must_use]
    pub fn parse(token: &str) -> Option<Self> {
        let (native, pixel_fallback) = match token.strip_suffix("-pixels") {
            Some(native) => (native, true),
            None => (token, false),
        };
        let native = match native {
            "none" => ViewerProjections::None,
            "affine" => ViewerProjections::Affine,
            "projective" => ViewerProjections::Projective,
            _ => return None,
        };
        Some(Self {
            native,
            pixel_fallback,
        })
    }

    /// The subscription token of these capabilities.
    #[must_use]
    pub const fn token(self) -> &'static str {
        match (self.native, self.pixel_fallback) {
            (ViewerProjections::None, false) => "none",
            (ViewerProjections::None, true) => "none-pixels",
            (ViewerProjections::Affine, false) => "affine",
            (ViewerProjections::Affine, true) => "affine-pixels",
            (ViewerProjections::Projective, false) => "projective",
            (ViewerProjections::Projective, true) => "projective-pixels",
        }
    }

    /// Whether it draws anything besides cells.
    #[must_use]
    pub const fn draws_pictures(self) -> bool {
        !matches!(self.native, ViewerProjections::None) || self.pixel_fallback
    }

    /// What either declares: frames prepared for it serve both (a draw one of them cannot
    /// draw shows its fallback cells there).
    #[must_use]
    pub fn union(self, other: Self) -> Self {
        Self {
            native: self.native.max(other.native),
            pixel_fallback: self.pixel_fallback || other.pixel_fallback,
        }
    }

    const fn slot(self) -> usize {
        let native = match self.native {
            ViewerProjections::None => 0,
            ViewerProjections::Affine => 1,
            ViewerProjections::Projective => 2,
        };
        native * 2 + if self.pixel_fallback { 1 } else { 0 }
    }

    const ALL: [Self; 6] = [
        Self::of(ViewerProjections::None, false),
        Self::of(ViewerProjections::None, true),
        Self::of(ViewerProjections::Affine, false),
        Self::of(ViewerProjections::Affine, true),
        Self::of(ViewerProjections::Projective, false),
        Self::of(ViewerProjections::Projective, true),
    ];

    const fn of(native: ViewerProjections, pixel_fallback: bool) -> Self {
        Self {
            native,
            pixel_fallback,
        }
    }
}

#[cfg(feature = "presentation")]
impl From<ViewerPictures> for bmux_tui::native_picture::PictureCapabilities {
    fn from(pictures: ViewerPictures) -> Self {
        use bmux_tui::native_picture::NativeProjections;
        Self::native(match pictures.native {
            ViewerProjections::None => NativeProjections::None,
            ViewerProjections::Affine => NativeProjections::Affine,
            ViewerProjections::Projective => NativeProjections::Projective,
        })
        .with_pixel_fallback(pictures.pixel_fallback)
    }
}

/// When each distinct declaration was last seen: bounded (six slots), no viewer identity.
#[derive(Debug, Default)]
pub(crate) struct PictureDemand {
    seen: [Option<Instant>; 6],
}

impl PictureDemand {
    pub(crate) fn declare(&mut self, pictures: ViewerPictures, now: Instant) {
        if pictures.draws_pictures() {
            self.seen[pictures.slot()] = Some(now);
        }
    }

    /// The union of the declarations seen within [`DEMAND_WINDOW`] of `now`.
    pub(crate) fn current(&self, now: Instant) -> ViewerPictures {
        ViewerPictures::ALL
            .into_iter()
            .filter(|pictures| {
                self.seen[pictures.slot()]
                    .is_some_and(|seen| now.saturating_duration_since(seen) < DEMAND_WINDOW)
            })
            .fold(ViewerPictures::CELLS_ONLY, ViewerPictures::union)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_round_trip_and_reject_anything_else() {
        for pictures in ViewerPictures::ALL {
            assert_eq!(ViewerPictures::parse(pictures.token()), Some(pictures));
        }
        for invalid in [
            "",
            "pixels",
            "Projective",
            "projective-",
            "3d",
            "none-pixels-pixels",
        ] {
            assert_eq!(ViewerPictures::parse(invalid), None, "{invalid}");
        }
    }

    #[cfg(feature = "presentation")]
    #[test]
    fn tokens_match_the_renderer_and_convert_to_the_core_capabilities() {
        for pictures in ViewerPictures::ALL {
            let capabilities = bmux_tui::native_picture::PictureCapabilities::from(pictures);
            assert_eq!(
                bmux_web_renderer::native::capabilities_token(capabilities),
                pictures.token()
            );
            assert_eq!(
                bmux_web_renderer::native::parse_capabilities_token(pictures.token()),
                Some(capabilities)
            );
        }
    }

    #[test]
    fn demand_is_the_union_of_recent_declarations() {
        let start = Instant::now();
        let mut demand = PictureDemand::default();
        assert_eq!(demand.current(start), ViewerPictures::CELLS_ONLY);
        demand.declare(ViewerPictures::CELLS_ONLY, start);
        assert_eq!(demand.current(start), ViewerPictures::CELLS_ONLY);
        let affine_pixels = ViewerPictures::parse("affine-pixels").unwrap();
        demand.declare(affine_pixels, start);
        let projective = ViewerPictures::parse("projective").unwrap();
        demand.declare(projective, start + Duration::from_secs(30));
        assert_eq!(
            demand.current(start + Duration::from_secs(31)),
            ViewerPictures::parse("projective-pixels").unwrap()
        );
        // The affine viewer stopped polling: only the projective declaration remains.
        assert_eq!(
            demand.current(start + DEMAND_WINDOW + Duration::from_secs(1)),
            projective
        );
        assert_eq!(
            demand.current(start + DEMAND_WINDOW + Duration::from_secs(31)),
            ViewerPictures::CELLS_ONLY
        );
    }
}
