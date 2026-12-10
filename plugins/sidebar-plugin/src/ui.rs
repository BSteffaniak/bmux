//! The sidebar as a plugin UI: its component painted from the companion's
//! state, and every gesture on it turned into a message.
//!
//! The runtime (`bmux_plugin_ui`) owns what the sidebar used to hand-roll:
//! surface identity and revisions, publishing only what changed (and
//! retrying without text selection when the host refuses it), the hit tables
//! that resolved region keys, pointer capture during drags, the layout
//! request, the allocation, and input, paste and focus registration.

use std::collections::BTreeSet;

use bmux_plugin::layout::PluginLayoutRequest;
use bmux_plugin::surface::PluginSurfaceCursor;
use bmux_plugin::{AttachPointerButton, AttachPointerPhase, ExtensionRect};
use bmux_plugin_ui::{Effects, Element, PluginUi, Pointer, ViewCx};
use bmux_presentation_state::visibility::VisibilityCommand;
use bmux_tui_components::panel_window::WindowControl;
use bmux_tui_components::virtual_list::{CursorInput, CursorOutcome};

use super::{
    ColumnGesture, CompanionState, Engagement, Placement, ResizeDrag, SidebarHit, WIDTH_STEP,
    WidthMode, activate_tab_invocation, item_region_id, layout_request, painted_item, resize_edge,
    sidebar_view, thumb_cursor, visible_field_text,
};

/// Everything that changes the sidebar from input.
#[derive(Debug, Clone)]
pub enum Msg {
    /// The pointer moved onto a region (or off the sidebar: `None`).
    Hover(Option<SidebarHit>),
    /// A left press on a region: a row or control activates, the column
    /// facing the panes starts a resize or scroll gesture.
    Press(SidebarHit, Pointer),
    /// A drag or release of the column gesture in progress.
    Column(Pointer),
    /// A key on a region with the keyboard.
    Key(SidebarHit, String),
    /// A wheel step (positive up).
    Scroll(i16),
    /// Keyboard focus moved onto or off a region.
    Focus {
        region: String,
        focused: bool,
    },
    Visibility(VisibilityCommand),
    /// Step the width by [`WIDTH_STEP`] cells.
    Width {
        widen: bool,
    },
    /// The server rejected or failed an optimistic `activate-tab` request:
    /// revert to the authoritative selection immediately.
    ActivationFailed,
}

impl PluginUi for CompanionState {
    type Msg = Msg;

    fn view(&self, _cx: &ViewCx) -> Element<Msg> {
        // A hidden sidebar keeps its state but draws (and measures) nothing.
        if !self.visible() {
            return Element::empty();
        }
        let rows = if self.is_strip() {
            Vec::new()
        } else {
            self.row_views()
        };
        let component = sidebar_view(self, &rows);
        let (width, height) = component.size;
        let drag = self.resize.map(|drag| drag.mode);
        let mut placed = BTreeSet::new();
        let painted = bmux_plugin_ui::tui::component(&component, width, height, |hit| {
            painted_item(&hit)
                .filter(|item| placed.insert(*item))
                .map(|item| hit_element(item, drag))
        });
        // Fields are laid out at the list's width, one column short of the
        // sidebar's while the scrollbar shows.
        let painted =
            painted.selection_text(visible_field_text(&rows, &placed, component.list_columns.1));
        // A drag keeps reaching the region it pressed, even when what it did
        // (a resize from the thumb) took that region off the sidebar.
        match self.resize.filter(|drag| !placed.contains(&drag.origin)) {
            Some(gesture) => {
                let at = resize_edge(self, 0).map_or_else(
                    || ExtensionRect::new(0, 0, 1, 1),
                    |edge| ExtensionRect::new(edge.x, edge.y, 1, 1),
                );
                Element::stack(vec![
                    painted,
                    Element::place(vec![(at, hit_element(gesture.origin, drag))]),
                ])
            }
            None => painted,
        }
    }

    fn update(&mut self, msg: Msg, fx: &mut Effects) {
        match msg {
            Msg::Hover(item) => self.hover(item, fx),
            Msg::Press(item @ (SidebarHit::ResizeEdge | SidebarHit::Scrollbar), pointer) => {
                self.column_press(item, &pointer, fx);
            }
            Msg::Press(item, _) => self.activate(item, fx),
            Msg::Column(pointer) => self.column_moved(&pointer, fx),
            Msg::Key(item, key) => self.key(item, &key, fx),
            Msg::Scroll(delta) => {
                if self.is_strip() || delta == 0 {
                    decline(fx);
                } else if !self.scroll_rows(if delta > 0 { -1 } else { 1 }) {
                    fx.unchanged();
                }
            }
            Msg::Focus { region, focused } => {
                if !self.set_focus(&region, focused) {
                    fx.unchanged();
                }
            }
            Msg::Visibility(command) => self.apply_visibility(command, fx),
            Msg::Width { widen } => self.step_width(widen, fx),
            Msg::ActivationFailed => {
                if !self.clear_optimistic_selection() {
                    fx.unchanged();
                }
            }
        }
    }

    fn focus_changed(&self, region: &str, focused: bool) -> Option<Msg> {
        Some(Msg::Focus {
            region: region.to_owned(),
            focused,
        })
    }

    fn resized(&mut self, cx: ViewCx) {
        // A hidden sidebar's request allocates nothing; keep the last shown
        // geometry so showing it again restores scroll and layout.
        if self.visible() {
            self.resize(ExtensionRect::new(cx.x, cx.y, cx.width, cx.height));
        }
    }

    fn awaits_allocation(&self) -> bool {
        // Restored from minimized: the host's next allocation, strip or not,
        // decides whether to expand explicitly.
        self.expand_if_strip
    }

    fn visible(&self) -> bool {
        self.visibility.visible()
    }

    fn layout(&self, _cx: &ViewCx) -> Option<PluginLayoutRequest> {
        Some(layout_request(
            &self.settings,
            self.width,
            self.visible(),
            self.width_mode,
        ))
    }
}

/// The input was not the sidebar's: let it go where it would have gone.
const fn decline(fx: &mut Effects) {
    fx.unchanged();
    fx.pass_through();
}

/// The element over a region the sidebar's component painted: its id, its
/// pointer shape, and the gestures it takes.
fn hit_element(item: SidebarHit, drag: Option<ColumnGesture>) -> Element<Msg> {
    let cursor = match item {
        SidebarHit::ResizeEdge => PluginSurfaceCursor::ResizeHorizontal,
        SidebarHit::Scrollbar => thumb_cursor(drag),
        SidebarHit::Tab(_) | SidebarHit::Group(_) | SidebarHit::Control(_) => {
            PluginSurfaceCursor::Pointer
        }
    };
    let column = matches!(item, SidebarHit::ResizeEdge | SidebarHit::Scrollbar);
    let element = Element::empty()
        .id(item_region_id(item))
        .cursor(cursor)
        .focusable()
        .on_pointer(move |pointer| match pointer.phase {
            AttachPointerPhase::Enter | AttachPointerPhase::Move => Some(Msg::Hover(Some(item))),
            AttachPointerPhase::Leave => Some(Msg::Hover(None)),
            AttachPointerPhase::Down if pointer.button == Some(AttachPointerButton::Left) => {
                Some(Msg::Press(item, pointer.clone()))
            }
            AttachPointerPhase::Drag | AttachPointerPhase::Up if column => {
                Some(Msg::Column(pointer.clone()))
            }
            // Wheel steps go to `on_scroll`; other presses are not the sidebar's.
            _ => None,
        })
        .on_scroll(Msg::Scroll);
    match item {
        // Rows take the keyboard under the pointer, like panes, where the
        // user has focus-on-hover.
        SidebarHit::Tab(_) | SidebarHit::Group(_) => element
            .focus_on_hover()
            .on_key(move |key| Some(Msg::Key(item, key.to_owned()))),
        // A window control activates on Enter; Escape leaves from anywhere.
        SidebarHit::Control(_) => element.on_key(move |key| {
            matches!(key, "enter" | "esc").then(|| Msg::Key(item, key.to_owned()))
        }),
        SidebarHit::Scrollbar => {
            element.on_key(move |key| (key == "esc").then(|| Msg::Key(item, key.to_owned())))
        }
        SidebarHit::ResizeEdge => element,
    }
}

impl CompanionState {
    /// The pointer is over `item` now (`None`: off the sidebar).
    fn hover(&mut self, item: Option<SidebarHit>, fx: &mut Effects) {
        // A drag owns the pointer until it is released.
        if self.resize.is_some() {
            fx.preserve_focus();
            fx.unchanged();
            return;
        }
        // Hover lights the sidebar but is never only the sidebar's.
        fx.pass_through();
        let previous = self.engaged;
        // The column facing the panes lights up anywhere on it, thumb included.
        self.engaged.edge_hovered =
            matches!(item, Some(SidebarHit::ResizeEdge | SidebarHit::Scrollbar));
        self.engaged.control_hovered = match item {
            Some(SidebarHit::Control(control)) => Some(control),
            _ => None,
        };
        let row = item.filter(|item| matches!(item, SidebarHit::Tab(_) | SidebarHit::Group(_)));
        if !self.cursor.set_hovered(row) && previous == self.engaged {
            fx.unchanged();
        }
    }

    /// A left press, or Enter, on `item`: a tab's card switches to it, a
    /// header collapses or expands its group, a window control minimizes,
    /// restores or closes the sidebar.
    fn activate(&mut self, item: SidebarHit, fx: &mut Effects) {
        match item {
            // The tab shown takes the keyboard: activating it leaves the
            // sidebar. A handled endpoint never reaches the plugin's
            // service, so the client runs `activate-tab`. Optimistically mark
            // the clicked tab active immediately so the highlight moves on the
            // very next local frame before the server round-trip completes.
            SidebarHit::Tab(target) => {
                fx.invoke(activate_tab_invocation(target));
                fx.preserve_focus();
                fx.release_capture();
                if !self.optimistic_select(target) {
                    fx.unchanged();
                }
            }
            SidebarHit::Group(workspace) => {
                if let Some(error) = self.toggle_group(workspace) {
                    fx.status(error);
                }
            }
            SidebarHit::Control(WindowControl::Minimize) => {
                if self.is_strip() {
                    self.restore();
                } else {
                    self.width_mode = WidthMode::Collapsed;
                }
                fx.preserve_focus();
            }
            SidebarHit::Control(WindowControl::Close) => {
                self.apply_visibility(VisibilityCommand::Hide, fx);
            }
            SidebarHit::Control(WindowControl::Maximize)
            | SidebarHit::ResizeEdge
            | SidebarHit::Scrollbar => decline(fx),
        }
    }

    /// A key on `item`: Enter activates it, Escape hands the keyboard back,
    /// the arrows, Home and End move the highlight, and on a header left
    /// collapses, right expands and space toggles its group.
    fn key(&mut self, item: SidebarHit, key: &str, fx: &mut Effects) {
        let input = match key {
            "enter" => return self.activate(item, fx),
            // Escape hands the keyboard back to the panes.
            "esc" => {
                fx.release_capture();
                fx.unchanged();
                return;
            }
            _ if !matches!(item, SidebarHit::Tab(_) | SidebarHit::Group(_)) => {
                return decline(fx);
            }
            "up" => CursorInput::Up,
            "down" => CursorInput::Down,
            "home" => CursorInput::Home,
            "end" => CursorInput::End,
            "left" | "right" | "space" => {
                let SidebarHit::Group(workspace) = item else {
                    return decline(fx);
                };
                let Some(collapsed) = self.group_collapsed(workspace) else {
                    return decline(fx);
                };
                let toggle = match key {
                    "left" => !collapsed,
                    "right" => collapsed,
                    _ => true,
                };
                if !toggle {
                    fx.unchanged();
                } else if let Some(error) = self.toggle_group(workspace) {
                    fx.status(error);
                }
                return;
            }
            _ => return decline(fx),
        };
        // The keyboard moves from the focused row; the highlight follows it.
        let keys = self.item_keys();
        self.cursor.set_cursor(Some(item));
        if let CursorOutcome::Moved(next) = self.cursor.apply(&keys, input) {
            self.cursor.set_hovered(Some(next));
            self.reveal_item(next);
        } else {
            self.cursor.set_hovered(Some(item));
        }
    }

    /// A left press on the column facing the panes (the resize edge,
    /// carrying the scrollbar's thumb while the rows overflow) starts a
    /// gesture its first movement decides.
    fn column_press(&mut self, origin: SidebarHit, pointer: &Pointer, fx: &mut Effects) {
        let row = self.track_row(pointer.screen_y);
        let grab = (origin == SidebarHit::Scrollbar)
            .then(|| self.scrollbar_geometry())
            .flatten()
            .map(|(_, layout)| row - i32::from(layout.thumb_start));
        self.resize = Some(ResizeDrag {
            origin,
            start_col: pointer.screen_x,
            start_width: self.allocated_width(),
            restore_width: self.width,
            start_row: row,
            grab,
            mode: ColumnGesture::Undecided,
        });
        fx.preserve_focus();
    }

    /// A drag or release of the column gesture: sideways resizes (within
    /// the minimum and maximum, and remembered on release); up or down from
    /// the thumb scrolls, from where it was grabbed; released without moving
    /// on the track, the list jumps there.
    fn column_moved(&mut self, pointer: &Pointer, fx: &mut Effects) {
        let Some(drag) = self.resize else {
            return decline(fx);
        };
        fx.preserve_focus();
        let row = self.track_row(pointer.screen_y);
        match pointer.phase {
            AttachPointerPhase::Drag => {
                if !self.drag_column(drag, pointer.screen_x, row) {
                    fx.unchanged();
                }
            }
            AttachPointerPhase::Up => {
                self.resize = None;
                fx.release_capture();
                match drag.mode {
                    ColumnGesture::Resize => {
                        if let Err(error) = self.remember_width() {
                            fx.status(error);
                        }
                    }
                    ColumnGesture::Undecided if drag.grab.is_none() => {
                        // A click on the track jumps there.
                        if let Some((_, layout)) = self.scrollbar_geometry()
                            && (0..i32::from(layout.track_len)).contains(&row)
                        {
                            self.scroll_thumb_to(layout, row - i32::from(layout.thumb_len) / 2);
                        }
                    }
                    ColumnGesture::Undecided | ColumnGesture::Scroll => {}
                }
            }
            // The drag owns the pointer until it is released.
            _ => fx.unchanged(),
        }
    }

    /// One step of a drag on the column facing the panes: decide what it is
    /// by its first movement, then resize or scroll. Returns whether
    /// anything changed.
    fn drag_column(&mut self, mut drag: ResizeDrag, screen_col: u16, row: i32) -> bool {
        let sideways = i32::from(screen_col) - i32::from(drag.start_col);
        if drag.mode == ColumnGesture::Undecided {
            if sideways != 0 {
                drag.mode = ColumnGesture::Resize;
            } else if row != drag.start_row && drag.grab.is_some() {
                drag.mode = ColumnGesture::Scroll;
            }
        }
        let decided = self
            .resize
            .is_some_and(|previous| previous.mode != drag.mode);
        self.resize = Some(drag);
        match drag.mode {
            ColumnGesture::Resize => {
                let width = match self.settings.placement {
                    Placement::Left => i32::from(drag.start_width) + sideways,
                    Placement::Right => i32::from(drag.start_width) - sideways,
                };
                let width = u16::try_from(width.max(0)).unwrap_or(u16::MAX);
                if !self.set_width(width) {
                    return decided;
                }
                if matches!(self.width_mode, WidthMode::Collapsed) {
                    self.width = drag.restore_width;
                }
                true
            }
            ColumnGesture::Scroll => {
                if let (Some(grab), Some((_, layout))) = (drag.grab, self.scrollbar_geometry()) {
                    self.scroll_thumb_to(layout, row - grab);
                }
                true
            }
            ColumnGesture::Undecided => false,
        }
    }

    /// Show, hide or toggle the sidebar in this client.
    fn apply_visibility(&mut self, command: VisibilityCommand, fx: &mut Effects) {
        let changed = match self.visibility.apply(command) {
            Ok(changed) => changed,
            // The new state still applies to this client; say it was not kept.
            Err(error) => {
                fx.status(error);
                true
            }
        };
        if !changed {
            fx.unchanged();
            return;
        }
        if !self.visible() {
            self.cursor.set_hovered(None);
            self.engaged = Engagement::default();
            self.resize = None;
            self.width_mode = WidthMode::Responsive;
            self.expand_if_strip = false;
            fx.release_capture();
        }
    }

    /// Widen or narrow the sidebar by [`WIDTH_STEP`] cells and remember it.
    fn step_width(&mut self, widen: bool, fx: &mut Effects) {
        // From a strip (minimized, or the host's below `collapse_below_width`),
        // widening starts from the remembered expanded width, not the strip's.
        let responsive_strip =
            self.visible() && self.is_strip() && self.width_mode == WidthMode::Responsive;
        let width = if widen && (responsive_strip || self.width_mode == WidthMode::Collapsed) {
            self.width
        } else if responsive_strip {
            self.allocated_width()
        } else {
            self.requested_width()
        };
        let width = if widen {
            width.saturating_add(WIDTH_STEP)
        } else {
            width.saturating_sub(WIDTH_STEP)
        };
        let changed = self.set_width(width);
        if changed {
            // The edge moved out from under the pointer; the next move re-hovers it.
            self.engaged.edge_hovered = false;
            if let Err(error) = self.remember_width() {
                fx.status(error);
            }
        }
        // A hidden sidebar draws nothing; its layout request still follows.
        if !changed || !self.visible() {
            fx.unchanged();
        }
    }
}
