//! Whether this client's view can be seen at all, as the server is told.
//!
//! A native window reports itself covered or minimized (occluded) and its surface going away
//! (suspended); a terminal reports neither. The server counts a view visible until told
//! otherwise (`clients-view-visibility-v1`), so work done only for people to see, such as
//! animation ticks, can pause while nobody can see it.

/// What this client's view last reported, and why it is hidden now.
#[derive(Debug, Clone, Copy)]
pub(super) struct ViewVisibility {
    occluded: bool,
    suspended: bool,
    /// What the server was last told (visible until told otherwise).
    reported: bool,
}

impl Default for ViewVisibility {
    fn default() -> Self {
        Self {
            occluded: false,
            suspended: false,
            reported: true,
        }
    }
}

impl ViewVisibility {
    /// The window was covered or minimized (`true`), or shows again.
    pub(super) const fn set_occluded(&mut self, occluded: bool) {
        self.occluded = occluded;
    }

    /// The window's surface went away (`true`), or came back.
    pub(super) const fn set_suspended(&mut self, suspended: bool) {
        self.suspended = suspended;
    }

    /// Whether the view can be seen now.
    pub(super) const fn visible(self) -> bool {
        !self.occluded && !self.suspended
    }

    /// What to tell the server, when that changed since it was last told: it is then taken
    /// as told.
    pub(super) const fn take_report(&mut self) -> Option<bool> {
        let visible = self.visible();
        if visible == self.reported {
            return None;
        }
        self.reported = visible;
        Some(visible)
    }

    /// A new connection's server knows nothing of this view: it counts it visible.
    pub(super) const fn reconnected(&mut self) {
        self.reported = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reports_only_changes_of_whether_the_view_can_be_seen() {
        let mut view = ViewVisibility::default();
        assert_eq!(view.take_report(), None, "visible until told otherwise");
        view.set_occluded(true);
        assert_eq!(view.take_report(), Some(false));
        view.set_suspended(true);
        assert_eq!(view.take_report(), None, "still hidden");
        view.set_occluded(false);
        assert_eq!(view.take_report(), None, "suspended keeps it hidden");
        view.set_suspended(false);
        assert_eq!(view.take_report(), Some(true));
        assert_eq!(view.take_report(), None);
    }

    #[test]
    fn a_reconnected_server_is_told_again_that_the_view_is_hidden() {
        let mut view = ViewVisibility::default();
        view.set_occluded(true);
        assert_eq!(view.take_report(), Some(false));
        view.reconnected();
        assert_eq!(view.take_report(), Some(false));
    }
}
