//! Per-panel behaviour, refusals and events.

/// What closing a panel does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum CloseBehavior {
    /// The layout hides the panel where it is, remembering its place and size for
    /// [`super::PanelLayout::reopen`], and reports [`PanelEvent::Closed`].
    #[default]
    Hide,
    /// The layout only reports [`PanelEvent::CloseRequested`]; the application decides (for
    /// example by changing its own state and calling [`super::PanelLayout::set_present`]).
    Request,
}

/// How a panel pushed out of the layout by its width rules is shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Fallback {
    /// Not at all.
    #[default]
    Hide,
    /// By the application, over the layout (a modal or a drawer): the panel is listed in
    /// [`super::Arrangement::overlays`].
    Overlay,
}

/// Behaviour and limits of one panel.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[allow(clippy::struct_excessive_bools)]
pub struct PanelSpec {
    /// Whether the panel can be closed.
    pub closable: bool,
    /// What closing does.
    pub close: CloseBehavior,
    /// Whether the panel can be minimized.
    pub minimizable: bool,
    /// Whether the panel can be maximized.
    pub maximizable: bool,
    /// Whether the panel can be moved, docked or stacked elsewhere.
    pub movable: bool,
    /// Fewest columns it takes (chrome included).
    pub min_width: u16,
    /// Fewest rows it takes (chrome included).
    pub min_height: u16,
    /// Most columns it takes, if limited.
    pub max_width: Option<u16>,
    /// Most rows it takes, if limited.
    pub max_height: Option<u16>,
    /// Hidden while the whole layout is narrower than this many columns.
    pub hide_below: Option<u16>,
    /// Hidden while the whole layout is shorter than this many rows.
    pub hide_below_height: Option<u16>,
    /// Hidden while the whole layout is narrower than this many columns, unless the user
    /// showed it ([`super::PanelLayout::reveal`] or [`super::PanelLayout::reopen`]; closing
    /// it forgets that). [`Self::hide_below`] hides it whatever the user did.
    pub auto_hide_below: Option<u16>,
    /// Whether this panel is the one shown when only one is
    /// ([`super::PanelLayoutOptions::focus_only_below`]), ahead of the focused panel.
    pub primary: bool,
    /// When panels do not fit their minimum sizes, panels with a priority are hidden, lowest
    /// first, until the rest fit. Panels without one are never hidden for room.
    pub priority: Option<u8>,
    /// How the panel shows while width rules push it out.
    pub fallback: Fallback,
    /// Whether the panel can share a place with other panels behind tabs (be stacked onto
    /// another panel, or have another stacked onto it).
    pub stackable: bool,
    /// Whether the panel is drawn without pane chrome (border, title row, controls), like
    /// [`super::PanelContent::bare`]. The layout knows it too, so a divider beside it covers
    /// the bordered neighbour's border instead of the bare panel's content, and
    /// [`super::PanelFrame`] gives it its whole place as body.
    pub bare: bool,
}

impl Default for PanelSpec {
    fn default() -> Self {
        Self {
            closable: true,
            close: CloseBehavior::Hide,
            minimizable: true,
            maximizable: true,
            movable: true,
            min_width: 3,
            min_height: 1,
            max_width: None,
            max_height: None,
            hide_below: None,
            hide_below_height: None,
            auto_hide_below: None,
            primary: false,
            priority: None,
            fallback: Fallback::Hide,
            stackable: true,
            bare: false,
        }
    }
}

impl PanelSpec {
    /// Closable, minimizable, maximizable and movable, at least 3 columns and 1 row.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Set whether the panel can be closed.
    #[must_use]
    pub const fn closable(mut self, closable: bool) -> Self {
        self.closable = closable;
        self
    }

    /// Set what closing does.
    #[must_use]
    pub const fn on_close(mut self, close: CloseBehavior) -> Self {
        self.close = close;
        self
    }

    /// Set whether the panel can be minimized.
    #[must_use]
    pub const fn minimizable(mut self, minimizable: bool) -> Self {
        self.minimizable = minimizable;
        self
    }

    /// Set whether the panel can be maximized.
    #[must_use]
    pub const fn maximizable(mut self, maximizable: bool) -> Self {
        self.maximizable = maximizable;
        self
    }

    /// Set whether the panel can be moved.
    #[must_use]
    pub const fn movable(mut self, movable: bool) -> Self {
        self.movable = movable;
        self
    }

    /// Set the fewest columns and rows it takes.
    #[must_use]
    pub const fn min(mut self, width: u16, height: u16) -> Self {
        self.min_width = width;
        self.min_height = height;
        self
    }

    /// Set the fewest columns it takes.
    #[must_use]
    pub const fn min_width(mut self, width: u16) -> Self {
        self.min_width = width;
        self
    }

    /// Set the fewest rows it takes.
    #[must_use]
    pub const fn min_height(mut self, height: u16) -> Self {
        self.min_height = height;
        self
    }

    /// Set the most columns it takes.
    #[must_use]
    pub const fn max_width(mut self, width: u16) -> Self {
        self.max_width = Some(width);
        self
    }

    /// Set the most rows it takes.
    #[must_use]
    pub const fn max_height(mut self, height: u16) -> Self {
        self.max_height = Some(height);
        self
    }

    /// Hide the panel while the layout is narrower than `width` columns.
    #[must_use]
    pub const fn hide_below(mut self, width: u16) -> Self {
        self.hide_below = Some(width);
        self
    }

    /// Hide the panel while the layout is shorter than `height` rows. With
    /// [`Fallback::Overlay`] it is offered as an overlay meanwhile.
    #[must_use]
    pub const fn hide_below_height(mut self, height: u16) -> Self {
        self.hide_below_height = Some(height);
        self
    }

    /// Hide the panel while the layout is narrower than `width` columns, unless the user
    /// showed it ([`super::PanelLayout::reveal`], [`super::PanelLayout::reopen`]). With
    /// [`Fallback::Overlay`] it is offered as an overlay meanwhile.
    #[must_use]
    pub const fn auto_hide_below(mut self, width: u16) -> Self {
        self.auto_hide_below = Some(width);
        self
    }

    /// Make this the panel shown when only one is
    /// ([`super::PanelLayoutOptions::focus_only_below`]), ahead of the focused panel.
    #[must_use]
    pub const fn primary(mut self, primary: bool) -> Self {
        self.primary = primary;
        self
    }

    /// Let the panel be hidden for room, lower priorities first.
    #[must_use]
    pub const fn priority(mut self, priority: u8) -> Self {
        self.priority = Some(priority);
        self
    }

    /// Set how the panel shows while width rules push it out.
    #[must_use]
    pub const fn fallback(mut self, fallback: Fallback) -> Self {
        self.fallback = fallback;
        self
    }

    /// Set whether the panel can share a place behind tabs (see [`Self::stackable`]).
    #[must_use]
    pub const fn stackable(mut self, stackable: bool) -> Self {
        self.stackable = stackable;
        self
    }

    /// Set whether the panel is drawn without pane chrome (see [`Self::bare`]).
    #[must_use]
    pub const fn bare(mut self, bare: bool) -> Self {
        self.bare = bare;
        self
    }
}

/// Why a layout operation did nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PanelRefusal {
    /// No such panel.
    Unknown,
    /// The panel is not shown (absent, closed or pushed out).
    Hidden,
    /// The panel cannot be closed.
    NotClosable,
    /// The panel cannot be minimized.
    NotMinimizable,
    /// The panel cannot be maximized.
    NotMaximizable,
    /// The panel cannot be moved.
    NotMovable,
    /// Its group keeps one member expanded and this is the last.
    KeepOneExpanded,
    /// Nothing to resize against, or no room.
    NotResizable,
    /// No panel in that direction.
    NoNeighbor,
    /// The target is the panel itself, or not allowed.
    InvalidTarget,
    /// Already as requested.
    Unchanged,
}

impl PanelRefusal {
    /// A short message for a status line.
    #[must_use]
    pub const fn message(self) -> &'static str {
        match self {
            Self::Unknown => "No such panel",
            Self::Hidden => "Panel is hidden",
            Self::NotClosable => "This panel stays open",
            Self::NotMinimizable => "This panel cannot be minimized",
            Self::NotMaximizable => "This panel cannot be maximized",
            Self::NotMovable => "This panel cannot be moved",
            Self::KeepOneExpanded => "One panel here stays expanded",
            Self::NotResizable => "Nothing to resize here",
            Self::NoNeighbor => "No panel there",
            Self::InvalidTarget => "Cannot move there",
            Self::Unchanged => "Already so",
        }
    }
}

/// Something a layout changed, for the application to react to (save the layout, update a
/// status line). Taken with [`super::PanelLayout::drain_events`].
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum PanelEvent<K> {
    /// Sizes changed (a divider moved, a panel grew or shrank, a size was reset).
    Resized,
    /// A panel was minimized (`true`) or restored (`false`).
    Minimized(K, bool),
    /// The maximized panel changed.
    Maximized(Option<K>),
    /// A panel was closed (hidden where it was).
    Closed(K),
    /// Closing a panel with [`CloseBehavior::Request`] was asked for.
    CloseRequested(K),
    /// A closed panel was reopened.
    Reopened(K),
    /// A panel moved, docked or stacked elsewhere, or two panels swapped.
    Moved(K),
    /// A stack shows another tab.
    Activated(K),
    /// Focus moved.
    Focused(Option<K>),
    /// Panels were added, removed, or the layout was reset or restored.
    Rebuilt,
    /// One of the panel's own title-row actions was clicked (its id).
    Action(K, String),
    /// The transient mode changed ([`super::PanelLayout::set_mode`], or the component leaving
    /// [`PanelMode::Zoom`]): the new mode.
    ModeChanged(PanelMode),
}

impl<K> PanelEvent<K> {
    /// Whether the event changed something worth saving (not focus or a request).
    #[must_use]
    pub const fn changes_layout(&self) -> bool {
        !matches!(
            self,
            Self::Focused(_) | Self::CloseRequested(_) | Self::Action(..) | Self::ModeChanged(_)
        )
    }
}

/// A direction on screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Direction {
    /// Toward the left.
    Left,
    /// Toward the right.
    Right,
    /// Upward.
    Up,
    /// Downward.
    Down,
}

/// Where a moved panel goes.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Target<K> {
    /// Beside panel `of` on `side`, splitting its place when its group runs the other way.
    Edge {
        /// The panel docked beside.
        of: K,
        /// Which side of it.
        side: Direction,
    },
    /// In `of`'s place, `of` going to the moved panel's place.
    Swap(K),
    /// Behind a tab in `of`'s place.
    Stack(K),
    /// Along one side of the whole layout.
    Root(Direction),
}

/// Where a panel sits while the layout is narrow ([`super::PanelLayout::relocate_below`]), or
/// while the layout no longer fits at its minimum width ([`Relocation::when_cramped`]).
///
/// The rule is keyed by panels, so it keeps working after the user rearranges the layout.
/// The user's own arrangement stays what is saved: the relocation is applied only when the
/// layout is arranged.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Relocation<K> {
    /// Applies while the layout is narrower than this many columns.
    pub below: u16,
    /// Applies too while the layout, with the panel where the user put it, is narrower than
    /// its panels' minimum widths add up to ([`PanelSpec::min_width`]): the rule moves the
    /// panel exactly when it no longer fits beside the rest.
    pub cramped: bool,
    /// Where the panel sits meanwhile. [`Target::Swap`] is not a place and is ignored.
    pub target: Target<K>,
    /// Its size there until the user resizes it there (half the place it docks beside when
    /// unset). Cells or a share ([`super::Size::percent`]) keep best.
    pub size: Option<super::Size>,
}

impl<K> Relocation<K> {
    /// Sit at `target` while the layout is narrower than `below` columns.
    #[must_use]
    pub const fn new(below: u16, target: Target<K>) -> Self {
        Self {
            below,
            target,
            cramped: false,
            size: None,
        }
    }

    /// Sit at `target` while the layout, with the panel where the user put it, does not fit
    /// at its panels' minimum widths (see [`Self::cramped`]).
    #[must_use]
    pub const fn when_cramped(target: Target<K>) -> Self {
        Self {
            below: 0,
            target,
            cramped: true,
            size: None,
        }
    }

    /// Also apply while the layout does not fit at its minimum widths (see [`Self::cramped`]).
    #[must_use]
    pub const fn cramped(mut self, cramped: bool) -> Self {
        self.cramped = cramped;
        self
    }

    /// Set its size at the target until the user resizes it there.
    #[must_use]
    pub const fn size(mut self, size: super::Size) -> Self {
        self.size = Some(size);
        self
    }
}

/// A transient way of showing the layout ([`super::PanelLayout::set_mode`]). Modes apply when
/// the layout is arranged: they never change the saved minimized or maximized panels and are
/// not part of snapshots.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum PanelMode {
    /// The layout as it is.
    #[default]
    Normal,
    /// Only the focused panel's member of its group is expanded: every other member of that
    /// group is minimized (hidden with `hide`), following focus. When groups of the tree
    /// [remember focus](super::Member::remember_focus), only those groups act, each keeping its
    /// last-focused member expanded even while focus is elsewhere.
    Accordion {
        /// Hide the other members instead of minimizing them.
        hide: bool,
    },
    /// The focused panel is shown maximized.
    Zoom,
}
