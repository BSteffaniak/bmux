//! Whether a delivered frame may be shown in the window as it is now.
use bmux_frontend_runtime::presentation::PresentationIdentity;
use bmux_tui::geometry::Rect;
use bterm_native_renderer::RenderError;
use switchy_error_derive::Error;

use super::PresentationViewport;

/// The window's state a frame must match.
pub(super) struct FrameAdmission {
    /// Whether the window has a surface of some size.
    pub(super) drawable: bool,
    pub(super) viewport: PresentationViewport,
    /// The frame shown last, if any.
    pub(super) displayed: Option<PresentationIdentity>,
}

/// Why a frame is not shown. Its receipt settles as failed, and a frame that no later one
/// supersedes is asked for again.
#[derive(Clone, Copy, Debug, Error, PartialEq, Eq)]
pub(super) enum FrameRejection {
    #[error("native surface is not drawable")]
    NotDrawable,
    #[error("native presentation viewport is stale: received {received}, current {current}")]
    StaleViewport { received: u64, current: u64 },
    #[error("native presentation cell allocation does not match the viewport")]
    WrongAllocation,
    #[error(
        "native presentation revision is stale: received {received:?}, last displayed {displayed:?}"
    )]
    StaleRevision {
        received: PresentationIdentity,
        displayed: PresentationIdentity,
    },
}

/// Why a delivered frame was not shown.
#[derive(Debug, Error)]
pub(super) enum PresentError {
    #[error("{0}")]
    Rejected(#[from] FrameRejection),
    #[error("native renderer unavailable")]
    NoRenderer,
    #[error("{0}")]
    Render(#[from] RenderError),
}

impl FrameAdmission {
    /// Check the frame `identity`, which covers the cells of `area`.
    pub(super) fn check(
        &self,
        identity: PresentationIdentity,
        area: Rect,
    ) -> Result<(), FrameRejection> {
        if !self.drawable {
            return Err(FrameRejection::NotDrawable);
        }
        if identity.viewport_generation != self.viewport.generation {
            return Err(FrameRejection::StaleViewport {
                received: identity.viewport_generation,
                current: self.viewport.generation,
            });
        }
        if area != Rect::new(0, 0, self.viewport.columns, self.viewport.rows) {
            return Err(FrameRejection::WrongAllocation);
        }
        match self.displayed {
            Some(displayed)
                if displayed.epoch != identity.epoch || displayed.revision >= identity.revision =>
            {
                Err(FrameRejection::StaleRevision {
                    received: identity,
                    displayed,
                })
            }
            _ => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_frame_must_match_the_window_exactly_and_be_newer_than_the_shown_one() {
        let identity = |revision, viewport_generation| PresentationIdentity {
            epoch: Default::default(),
            attached_id: Default::default(),
            revision,
            viewport_generation,
        };
        let admission = FrameAdmission {
            drawable: true,
            viewport: PresentationViewport {
                columns: 80,
                rows: 24,
                generation: 3,
            },
            displayed: Some(identity(5, 2)),
        };
        let full = Rect::new(0, 0, 80, 24);
        assert_eq!(admission.check(identity(6, 3), full), Ok(()));
        for area in [
            Rect::new(0, 0, 1, 1),
            Rect::new(1, 0, 80, 24),
            Rect::new(0, 1, 80, 24),
            Rect::new(0, 0, 80, 25),
        ] {
            let rejected = admission.check(identity(6, 3), area);
            assert_eq!(rejected, Err(FrameRejection::WrongAllocation));
        }
        assert_eq!(
            admission.check(identity(6, 2), full),
            Err(FrameRejection::StaleViewport {
                received: 2,
                current: 3
            })
        );
        assert!(matches!(
            admission.check(identity(5, 3), full),
            Err(FrameRejection::StaleRevision { .. })
        ));
        let other_epoch = PresentationIdentity {
            epoch: switchy_uuid::Uuid::from_u128(9),
            ..identity(6, 3)
        };
        assert!(matches!(
            admission.check(other_epoch, full),
            Err(FrameRejection::StaleRevision { .. })
        ));
        let hidden = FrameAdmission {
            drawable: false,
            ..admission
        };
        assert_eq!(
            hidden.check(identity(6, 3), full),
            Err(FrameRejection::NotDrawable)
        );
    }
}
