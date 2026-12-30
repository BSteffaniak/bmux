//! Whether this client's view can be seen at all, as the server is told.
//!
//! A native window reports itself covered or minimized (occluded) and its surface going away
//! (suspended); a terminal reports neither. The server counts a view visible until told
//! otherwise (`clients-view-visibility-v1`), so work done only for people to see, such as
//! animation ticks, can pause while nobody can see it.

/// What this client's view last reported, and why it is hidden now.
#[derive(Debug, Clone, Copy)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "four independent facts, not the states of one machine"
)]
pub(super) struct ViewVisibility {
    occluded: bool,
    suspended: bool,
    /// The host is a window that says when it is covered; a terminal never does.
    tells: bool,
    /// What this connection's server was last told; it counts the view visible before.
    reported: Option<bool>,
    /// A frame is due though nobody can see it: the first one, and one the host asked for.
    frame_due: bool,
}

impl Default for ViewVisibility {
    fn default() -> Self {
        Self {
            occluded: false,
            suspended: false,
            tells: false,
            reported: None,
            frame_due: true,
        }
    }
}

impl ViewVisibility {
    /// Whether to put off drawing: nobody can see the view, and no frame of it is due.
    pub(super) const fn puts_off_frames(self) -> bool {
        !self.visible() && !self.frame_due
    }

    /// The host has to have a frame, whether or not anybody sees it.
    pub(super) const fn frame_wanted(&mut self) {
        self.frame_due = true;
    }

    /// A frame was drawn.
    pub(super) const fn frame_drawn(&mut self) {
        self.frame_due = false;
    }

    /// The host is a window: it says when it is covered.
    pub(super) const fn set_tells(&mut self) {
        self.tells = true;
    }

    /// The window was covered or minimized (`true`), or shows again.
    pub(super) const fn set_occluded(&mut self, occluded: bool) {
        self.occluded = occluded;
    }

    /// The window is seen after all. Whether it was covered until now.
    pub(super) const fn set_seen(&mut self) -> bool {
        std::mem::replace(&mut self.occluded, false)
    }

    /// The window's surface went away (`true`), or came back.
    pub(super) const fn set_suspended(&mut self, suspended: bool) {
        self.suspended = suspended;
    }

    /// Whether the view can be seen now.
    pub(super) const fn visible(self) -> bool {
        !self.occluded && !self.suspended
    }

    /// Whether a person may see the view, `focused` or not. A terminal never says that it is
    /// covered, so without focus it counts as that; the server judges alike.
    pub(super) const fn seen(self, focused: bool) -> bool {
        self.visible() && (focused || self.tells)
    }

    /// What to tell the server, when that changed since it was last told: it is then taken
    /// as told.
    pub(super) const fn take_report(&mut self) -> Option<bool> {
        let visible = self.visible();
        if visible != matches!(self.reported, Some(false)) {
            return None;
        }
        self.reported = Some(visible);
        Some(visible)
    }

    /// What to tell a server that has heard nothing yet of a view that can tell: without focus,
    /// it takes one that never told for hidden.
    pub(super) const fn take_introduction(&mut self) -> Option<bool> {
        if !self.tells || self.reported.is_some() {
            return None;
        }
        self.reported = Some(self.visible());
        self.reported
    }

    /// A new connection's server knows nothing of this view: it counts it visible.
    pub(super) const fn reconnected(&mut self) {
        self.reported = None;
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
    fn only_a_window_introduces_itself_once_to_each_server() {
        let mut view = ViewVisibility::default();
        assert_eq!(view.take_introduction(), None, "a terminal cannot tell");
        view.set_tells();
        assert_eq!(view.take_introduction(), Some(true));
        assert_eq!(view.take_introduction(), None);
        assert_eq!(view.take_report(), None);
        view.reconnected();
        view.set_occluded(true);
        assert_eq!(view.take_report(), Some(false));
        assert_eq!(view.take_introduction(), None, "it has told already");
    }

    #[test]
    fn a_hidden_view_draws_only_its_first_frame_and_those_asked_for() {
        let mut view = ViewVisibility::default();
        view.set_occluded(true);
        assert!(!view.puts_off_frames(), "the host waits for a first frame");
        view.frame_drawn();
        assert!(view.puts_off_frames());
        view.frame_wanted();
        assert!(!view.puts_off_frames());
        view.frame_drawn();
        view.set_occluded(false);
        assert!(!view.puts_off_frames());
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
