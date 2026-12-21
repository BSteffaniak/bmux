//! [`PanelLayoutComponent`]: draws a [`PanelLayout`] and drives it from pointer and keys.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fmt::Debug;
use std::hash::{Hash, Hasher};

#[cfg(not(target_arch = "wasm32"))]
use std::time::Instant;
#[cfg(target_arch = "wasm32")]
use web_time::Instant;

use bmux_keyboard::{KeyCode, KeyStroke};
use bmux_tui::component::{
    ChildLayout, Component, ComponentRevision, Constraints, Element, EventCx, LayoutCx, LayoutId,
    LayoutNode, LogicalSize,
};
use bmux_tui::event::{Event, EventOutcome, MouseButton, MouseEvent, MouseEventKind};
use bmux_tui::geometry::{Point, Rect, Size as CellSize};
use bmux_tui::hit::{HitRegion, HitRole};
use bmux_tui::paint::{LocalRect, PaintCx};
use bmux_tui::pointer::{PointerIntent, PointerShape};
use bmux_tui::style::{Color, Modifier, Style};
use bmux_tui::text::{Line, Span};

use super::PanelLayout;
use super::arrange::{Arrangement, PlacedPanel};
use super::command::{KeymapOutcome, PanelCommand, PanelKeymap};
use super::spec::{Direction, PanelEvent, PanelMode, PanelRefusal, Target};
use crate::pane::{Pane, PaneComponent, PaneState, PaneStyles, PaneTitleAction};
use crate::panel_chrome::{
    DOUBLE_CLICK, PanelShape, TitleTarget, WindowControl, WindowControls, WindowGlyphs,
    minimized_content,
};
use crate::panel_group::PanelGroupAxis;
use crate::scroll_view::ScrollSource;

/// Which panel behaviours the component offers. Everything is on by default; turn off what an
/// application does not want ([`Self::layout_only`] turns everything off).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[allow(clippy::struct_excessive_bools)]
pub struct PanelFeatures {
    /// Drag dividers to resize.
    pub resize: bool,
    /// Minimize control and command.
    pub minimize: bool,
    /// Maximize control and command.
    pub maximize: bool,
    /// Close control and command.
    pub close: bool,
    /// Drag a panel by its title to swap it or move it within its group.
    pub reorder: bool,
    /// Drag a panel anywhere: beside any panel (splitting its place) or along a side of the
    /// layout.
    pub dock: bool,
    /// Drag a panel onto another's title row to stack them behind tabs; drag tabs to reorder
    /// them or out of their stack.
    pub stack: bool,
    /// Run the keymap's commands.
    pub keyboard: bool,
    /// Double-click a title row to maximize or restore.
    pub double_click_maximize: bool,
    /// Click a panel to focus it.
    pub click_to_focus: bool,
    /// When window controls show.
    pub controls: ControlsShown,
}

/// When window controls show on a panel's title row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum ControlsShown {
    /// On every panel.
    Always,
    /// On the focused panel and the panel under the pointer.
    #[default]
    FocusedOrHovered,
    /// Never (minimized panels still show their restore control).
    Never,
}

impl Default for PanelFeatures {
    fn default() -> Self {
        Self::all()
    }
}

impl PanelFeatures {
    /// Every behaviour.
    #[must_use]
    pub const fn all() -> Self {
        Self {
            resize: true,
            minimize: true,
            maximize: true,
            close: true,
            reorder: true,
            dock: true,
            stack: true,
            keyboard: true,
            double_click_maximize: true,
            click_to_focus: true,
            controls: ControlsShown::FocusedOrHovered,
        }
    }

    /// No behaviour: the layout is only drawn.
    #[must_use]
    pub const fn layout_only() -> Self {
        Self {
            resize: false,
            minimize: false,
            maximize: false,
            close: false,
            reorder: false,
            dock: false,
            stack: false,
            keyboard: false,
            double_click_maximize: false,
            click_to_focus: false,
            controls: ControlsShown::Never,
        }
    }

    /// Set divider resizing.
    #[must_use]
    pub const fn resize(mut self, on: bool) -> Self {
        self.resize = on;
        self
    }

    /// Set minimizing.
    #[must_use]
    pub const fn minimize(mut self, on: bool) -> Self {
        self.minimize = on;
        self
    }

    /// Set maximizing.
    #[must_use]
    pub const fn maximize(mut self, on: bool) -> Self {
        self.maximize = on;
        self
    }

    /// Set closing.
    #[must_use]
    pub const fn close(mut self, on: bool) -> Self {
        self.close = on;
        self
    }

    /// Set reordering within a group.
    #[must_use]
    pub const fn reorder(mut self, on: bool) -> Self {
        self.reorder = on;
        self
    }

    /// Set docking anywhere.
    #[must_use]
    pub const fn dock(mut self, on: bool) -> Self {
        self.dock = on;
        self
    }

    /// Set stacking behind tabs.
    #[must_use]
    pub const fn stack(mut self, on: bool) -> Self {
        self.stack = on;
        self
    }

    /// Set keyboard commands.
    #[must_use]
    pub const fn keyboard(mut self, on: bool) -> Self {
        self.keyboard = on;
        self
    }

    /// Set double-click maximizing.
    #[must_use]
    pub const fn double_click_maximize(mut self, on: bool) -> Self {
        self.double_click_maximize = on;
        self
    }

    /// Set click-to-focus.
    #[must_use]
    pub const fn click_to_focus(mut self, on: bool) -> Self {
        self.click_to_focus = on;
        self
    }

    /// Set when controls show.
    #[must_use]
    pub const fn controls(mut self, controls: ControlsShown) -> Self {
        self.controls = controls;
        self
    }

    const fn moves(self) -> bool {
        self.reorder || self.dock || self.stack
    }
}

/// How panels are drawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PanelChrome {
    /// Pane borders, titles and background.
    pub pane: PaneStyles,
    /// Window control glyphs.
    pub glyphs: WindowGlyphs,
    /// Window control style.
    pub control: Style,
    /// Style over a hovered minimize or maximize control.
    pub control_hover: Style,
    /// Style over a hovered close control.
    pub close_hover: Style,
    /// A stack's other tabs.
    pub tab: Style,
    /// A stack's shown tab.
    pub active_tab: Style,
    /// Divider line (gap dividers).
    pub divider: Style,
    /// Divider under the pointer.
    pub divider_hover: Style,
    /// Divider being dragged.
    pub divider_active: Style,
    /// Where a dragged panel would go.
    pub drop: Style,
    /// A minimized strip's name.
    pub minimized_name: Style,
    /// Cells of title the controls leave.
    pub min_title_width: u16,
    /// Pane border glyphs and focus effects (the theme's own, from a [`ComponentTheme`]).
    ///
    /// [`ComponentTheme`]: crate::theme::ComponentTheme
    pub borders: crate::theme::ComponentChrome,
    /// Text between a stack's tabs.
    pub tab_separator: &'static str,
}

impl Default for PanelChrome {
    fn default() -> Self {
        let pane = PaneStyles::default();
        Self {
            pane,
            glyphs: WindowGlyphs::UNICODE,
            control: Style::new(),
            control_hover: Style::new().add_modifier(Modifier::BOLD),
            close_hover: Style::new().fg(Color::Red).add_modifier(Modifier::BOLD),
            tab: Style::new().fg(Color::BrightBlack),
            active_tab: Style::new().add_modifier(Modifier::BOLD),
            divider: Style::new().fg(Color::BrightBlack),
            divider_hover: Style::new().fg(Color::Cyan),
            divider_active: Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD),
            drop: Style::new().bg(Color::Blue),
            minimized_name: Style::new(),
            min_title_width: crate::panel_chrome::DEFAULT_MIN_TITLE,
            borders: crate::theme::ComponentChrome::DEFAULT,
            tab_separator: "│",
        }
    }
}

impl From<crate::theme::ComponentTheme> for PanelChrome {
    fn from(theme: crate::theme::ComponentTheme) -> Self {
        let normal = theme.for_surface(crate::theme::ComponentSurfaceDepth::Normal);
        Self {
            pane: PaneStyles::from(theme),
            control: normal.muted,
            control_hover: normal.title,
            close_hover: normal.error,
            tab: normal.muted,
            active_tab: normal.title,
            divider: normal.border,
            divider_hover: normal.border_focused,
            divider_active: normal.border_focused.add_modifier(Modifier::BOLD),
            drop: normal.selected,
            minimized_name: normal.muted,
            borders: theme.chrome,
            ..Self::default()
        }
    }
}

impl PanelChrome {
    fn hash_into(&self, state: &mut impl Hasher) {
        self.pane.background.hash(state);
        self.pane.border.hash(state);
        self.pane.focused_border.hash(state);
        self.pane.title.hash(state);
        self.pane.focused_title.hash(state);
        self.glyphs.hash(state);
        self.control.hash(state);
        self.control_hover.hash(state);
        self.close_hover.hash(state);
        self.tab.hash(state);
        self.active_tab.hash(state);
        self.divider.hash(state);
        self.divider_hover.hash(state);
        self.divider_active.hash(state);
        self.drop.hash(state);
        self.minimized_name.hash(state);
        self.min_title_width.hash(state);
        self.borders.hash(state);
        self.tab_separator.hash(state);
    }
}

/// What a panel shows: its title row and its body.
pub struct PanelContent<'a> {
    title: Line,
    tab: Option<Line>,
    right_title: Option<Line>,
    footer: Option<Line>,
    actions: Vec<PaneTitleAction>,
    body: Element<'a>,
    title_content: Option<Element<'a>>,
    scrollbar: Option<(LayoutId, &'a dyn ScrollSource)>,
    bare: bool,
    min_title: Option<u16>,
    right_title_first: bool,
}

impl<'a> PanelContent<'a> {
    /// A panel titled `title` showing `body`.
    #[must_use]
    pub fn new(title: impl Into<Line>, body: impl Component + 'a) -> Self {
        Self {
            title: title.into(),
            tab: None,
            right_title: None,
            footer: None,
            actions: Vec::new(),
            body: Element::new(body),
            title_content: None,
            scrollbar: None,
            bare: false,
            min_title: None,
            right_title_first: false,
        }
    }

    /// A panel without pane chrome: `body` fills its whole area, with no border, title row
    /// or window controls (commands and the keymap still apply to it), even while minimized
    /// (it then gets a strip's or a row's room, which its body fills). For a panel the app
    /// frames itself, such as a full-screen view docked beside other panels.
    #[must_use]
    pub fn bare(body: impl Component + 'a) -> Self {
        Self {
            bare: true,
            ..Self::new(Line::default(), body)
        }
    }

    /// Draw `title` as the title instead of the text title (see
    /// [`PaneComponent::title_content`]), for example a row of the panel's own views with
    /// hit regions of their own. The text title still names the panel (as a stack tab, on a
    /// minimized strip). A stack of two or more panels shows its tabs instead.
    #[must_use]
    pub fn title_content(mut self, title: impl Component + 'a) -> Self {
        self.title_content = Some(Element::new(title));
        self
    }

    /// A scrollbar on the right border for the scroll viewport laid out as `viewport` in the
    /// body (see [`PaneComponent::border_scrollbar`]).
    #[must_use]
    pub fn border_scrollbar(
        mut self,
        viewport: impl Into<LayoutId>,
        source: &'a dyn ScrollSource,
    ) -> Self {
        self.scrollbar = Some((viewport.into(), source));
        self
    }

    /// Its label as a tab of a stack (its title unless set).
    #[must_use]
    pub fn tab(mut self, tab: impl Into<Line>) -> Self {
        self.tab = Some(tab.into());
        self
    }

    /// Text at the right of the title row.
    #[must_use]
    pub fn right_title(mut self, title: impl Into<Line>) -> Self {
        self.right_title = Some(title.into());
        self
    }

    /// Keep the right title ahead of the title: when both do not fit, the title is cut (down
    /// to its kept cells, [`Self::min_title_width`]) instead of the right title being dropped.
    #[must_use]
    pub const fn right_title_first(mut self) -> Self {
        self.right_title_first = true;
        self
    }

    /// Cells of this panel's title its window controls and actions leave it, instead of
    /// [`PanelChrome::min_title_width`].
    #[must_use]
    pub const fn min_title_width(mut self, cells: u16) -> Self {
        self.min_title = Some(cells);
        self
    }

    /// Text on the bottom border.
    #[must_use]
    pub fn footer(mut self, footer: impl Into<Line>) -> Self {
        self.footer = Some(footer.into());
        self
    }

    /// A title-row action of the panel's own (before its window controls). A click on it is
    /// reported as [`PanelEvent::Action`].
    #[must_use]
    pub fn action(mut self, action: PaneTitleAction) -> Self {
        self.actions.push(action);
        self
    }
}

impl PanelContent<'static> {
    /// A panel titled `title` whose body the application paints itself, into
    /// [`PanelFrame::body`] (see [`PanelLayoutComponent::paint_at`]): its body paints nothing.
    #[must_use]
    pub fn painted_by_app(title: impl Into<Line>) -> Self {
        Self::new(title, bmux_tui::composition::Column::new())
    }
}

/// Where an event landed in a panel layout ([`PanelRouted::hit`], [`PanelFrame::hit`]).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum PanelHit<K> {
    /// The layout's chrome: a title row, border, window control, tab, title action, minimized
    /// strip or divider, a pointer gesture of the layout in progress (a press on a title that
    /// may become a drag, a panel or divider drag), or a key the keymap took.
    Chrome,
    /// The body of this panel: the pointer is inside it, or a key goes to it (the focused
    /// panel).
    Body(K),
}

/// What [`PanelLayoutComponent::event_at`] did with an event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PanelRouted<K> {
    /// What the component returned (the body's own outcome for an event routed to it).
    pub outcome: EventOutcome,
    /// Where the event landed: `None` for a pointer over no panel or divider, a key with no
    /// panel focused, or an event for every panel (a resize, a tick).
    pub hit: Option<PanelHit<K>>,
    /// Whether the chrome needs painting again: the layout changed, or its pointer state did
    /// (hover over a panel, control or divider, a drag's preview).
    pub chrome_changed: bool,
}

impl<K> PanelRouted<K> {
    /// Whether the layout's chrome took the event ([`PanelHit::Chrome`]): the application
    /// should not handle it as well.
    #[must_use]
    pub const fn is_chrome(&self) -> bool {
        matches!(self.hit, Some(PanelHit::Chrome))
    }

    /// The panel whose body the event belongs to, if any.
    #[must_use]
    pub const fn body(&self) -> Option<&K> {
        match &self.hit {
            Some(PanelHit::Body(key)) => Some(key),
            Some(PanelHit::Chrome) | None => None,
        }
    }
}

/// A panel layout placed at an area: its arrangement and every shown panel's body.
///
/// Rects are in the coordinates the area was given in (terminal cells for
/// [`PanelLayoutComponent::event_at`]). For applications that paint panel bodies themselves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PanelFrame<K> {
    /// The arrangement, moved to the area.
    pub arrangement: Arrangement<K>,
    /// Shown panels with room for a body, in arrangement order, and their body: inside the
    /// border and title row, or the whole place of a bare panel (see [`PanelContent::bare`],
    /// [`super::PanelSpec::bare`], [`Arrangement::bare`]). Minimized panels have none (unless
    /// bare).
    pub bodies: Vec<(K, Rect)>,
    /// Whether dividers are drag handles ([`PanelFeatures::resize`]).
    resize: bool,
}

impl<K: PartialEq + Clone> PanelFrame<K> {
    /// The area the layout fills.
    #[must_use]
    pub const fn area(&self) -> Rect {
        self.arrangement.area
    }

    /// Where `key`'s body is, if it is shown with room for one.
    #[must_use]
    pub fn body(&self, key: &K) -> Option<Rect> {
        self.bodies
            .iter()
            .find(|(body, _)| body == key)
            .map(|(_, rect)| *rect)
    }

    /// What is at `point`: a panel's body, the chrome (its title row, border, strip, or a
    /// divider handle), or nothing.
    #[must_use]
    pub fn hit(&self, point: Point) -> Option<PanelHit<K>> {
        if self.resize
            && self
                .arrangement
                .dividers
                .iter()
                .any(|divider| divider.resizable && divider.rect.contains(point))
        {
            return Some(PanelHit::Chrome);
        }
        let placed = self
            .arrangement
            .panels
            .iter()
            .find(|placed| placed.rect.contains(point))?;
        Some(match self.body(&placed.key) {
            Some(body) if body.contains(point) => PanelHit::Body(placed.key.clone()),
            _ => PanelHit::Chrome,
        })
    }
}

/// Pointer and key state of a component, kept in its [`PanelLayout`].
#[derive(Debug, Clone)]
pub(super) struct Interaction<K> {
    /// Increases whenever something here changes what is drawn.
    version: u64,
    /// The arrangement last laid out.
    laid_out: Option<Arrangement<K>>,
    hovered_panel: Option<K>,
    hovered_control: Option<(K, WindowControl)>,
    hovered_divider: Option<usize>,
    divider_drag: Option<(usize, Point)>,
    press: Option<(K, Point)>,
    /// The press focuses its panel when released without a drag (a title an accordion
    /// collapsed: focusing it at once would reflow the layout under the pointer).
    press_focuses: bool,
    drag: Option<Drag<K>>,
    last_click: Option<(K, Instant)>,
    pending: Vec<KeyStroke>,
    refusal: Option<PanelRefusal>,
    /// Where the last event landed.
    hit: Option<PanelHit<K>>,
}

#[derive(Debug, Clone)]
struct Drag<K> {
    key: K,
    target: Option<Target<K>>,
    preview: Option<Rect>,
}

impl<K> Default for Interaction<K> {
    fn default() -> Self {
        Self {
            version: 0,
            laid_out: None,
            hovered_panel: None,
            hovered_control: None,
            hovered_divider: None,
            divider_drag: None,
            press: None,
            press_focuses: false,
            drag: None,
            last_click: None,
            pending: Vec::new(),
            refusal: None,
            hit: None,
        }
    }
}

impl<K: Ord + Clone> PanelLayout<K> {
    /// The last operation the component refused (for a status line), taken.
    pub const fn take_refusal(&mut self) -> Option<PanelRefusal> {
        self.ui.refusal.take()
    }

    /// The panel being dragged, if any.
    #[must_use]
    pub fn dragging(&self) -> Option<&K> {
        self.ui.drag.as_ref().map(|drag| &drag.key)
    }

    /// Where the dragged panel would go, in the component's coordinates: the area the
    /// component highlights. For an application that paints panel bodies itself after the
    /// component, to highlight it again over them.
    #[must_use]
    pub fn drop_preview(&self) -> Option<Rect> {
        self.ui.drag.as_ref().and_then(|drag| drag.preview)
    }

    /// The divider (an index into [`Arrangement::dividers`]) being dragged, if any.
    #[must_use]
    pub fn divider_dragging(&self) -> Option<usize> {
        self.ui.divider_drag.map(|(divider, _)| divider)
    }

    /// The divider under the pointer, if any.
    #[must_use]
    pub const fn hovered_divider(&self) -> Option<usize> {
        self.ui.hovered_divider
    }

    /// Whether a key sequence of the keymap is waiting for its next key.
    #[must_use]
    pub const fn key_pending(&self) -> bool {
        !self.ui.pending.is_empty()
    }

    /// Whether a pointer gesture of the component is in progress: a press on a title that may
    /// become a drag, a panel drag or a divider drag. Its pointer events are the layout's.
    #[must_use]
    pub const fn gesture_active(&self) -> bool {
        self.ui.drag.is_some() || self.ui.divider_drag.is_some() || self.ui.press.is_some()
    }

    /// Increases whenever anything the component draws changes: the layout
    /// ([`Self::generation`]) or its pointer state (hover over a panel, control or divider, a
    /// press, a drag and its preview). An application painting the chrome itself repaints it
    /// when this changes.
    #[must_use]
    pub const fn chrome_version(&self) -> u64 {
        self.generation().wrapping_add(self.ui.version)
    }

    /// Stop any pointer gesture in progress (a drag, a divider drag).
    pub fn cancel_gesture(&mut self) {
        let ui = &mut self.ui;
        if ui.drag.is_some() || ui.divider_drag.is_some() || ui.press.is_some() {
            ui.drag = None;
            ui.divider_drag = None;
            ui.press = None;
            ui.press_focuses = false;
            ui.version += 1;
        }
    }
}

/// A [`PanelLayout`] drawn as bordered panes, and driven by the pointer and keys.
///
/// Dragging dividers resizes, title controls minimize, maximize and close, double-clicking a
/// title maximizes, dragging a title moves the panel (with a preview of where it goes),
/// clicking focuses, and the keymap runs [`PanelCommand`]s. Stacks show tabs on their title
/// row.
///
/// The application gives each panel its [`PanelContent`]; everything else (geometry, window
/// state, focus, hover, drags) lives in the layout, and changes are reported as
/// [`PanelEvent`]s. Keys go to the keymap first, then to the focused panel's body; pointer
/// events go to the panel under the pointer.
pub struct PanelLayoutComponent<'a, K> {
    id: LayoutId,
    layout: &'a RefCell<PanelLayout<K>>,
    contents: BTreeMap<K, PanelContent<'a>>,
    features: PanelFeatures,
    chrome: PanelChrome,
    keymap: PanelKeymap,
    can_drop: Option<DropFilter<'a, K>>,
}

/// An application's rule for where a panel may be dropped.
type DropFilter<'a, K> = Box<dyn Fn(&K, &Target<K>) -> bool + 'a>;

impl<'a, K: Ord + Clone + Hash + Debug> PanelLayoutComponent<'a, K> {
    /// Draw and drive `layout`, with every feature, the default chrome and keymap.
    #[must_use]
    pub fn new(id: impl Into<LayoutId>, layout: &'a RefCell<PanelLayout<K>>) -> Self {
        Self {
            id: id.into(),
            layout,
            contents: BTreeMap::new(),
            features: PanelFeatures::all(),
            chrome: PanelChrome::default(),
            keymap: PanelKeymap::default(),
            can_drop: None,
        }
    }

    /// Set `key`'s content.
    #[must_use]
    pub fn panel(mut self, key: K, content: PanelContent<'a>) -> Self {
        self.contents.insert(key, content);
        self
    }

    /// Set the content of every open panel from `content`.
    #[must_use]
    pub fn contents(mut self, mut content: impl FnMut(&K) -> PanelContent<'a>) -> Self {
        let keys = self.layout.borrow().keys();
        for key in keys {
            if self.layout.borrow().is_open(&key) {
                let made = content(&key);
                self.contents.insert(key, made);
            }
        }
        self
    }

    /// Set the features.
    #[must_use]
    pub const fn features(mut self, features: PanelFeatures) -> Self {
        self.features = features;
        self
    }

    /// Set the chrome.
    #[must_use]
    pub const fn chrome(mut self, chrome: PanelChrome) -> Self {
        self.chrome = chrome;
        self
    }

    /// Set the keymap.
    #[must_use]
    pub fn keymap(mut self, keymap: PanelKeymap) -> Self {
        self.keymap = keymap;
        self
    }

    /// Allow a drop only when `allow(panel, target)` agrees (on top of each panel's
    /// [`super::PanelSpec::movable`] and the features).
    #[must_use]
    pub fn can_drop(mut self, allow: impl Fn(&K, &Target<K>) -> bool + 'a) -> Self {
        self.can_drop = Some(Box::new(allow));
        self
    }

    /// `key` as an id segment: its debug form without quotes, other punctuation as `_`.
    fn name(key: &K) -> String {
        format!("{key:?}")
            .trim_matches('"')
            .chars()
            .map(|ch| {
                if ch.is_alphanumeric() || ch == '-' || ch == '_' {
                    ch
                } else {
                    '_'
                }
            })
            .collect()
    }

    fn pane_id(&self, key: &K) -> String {
        format!("{}.{}", self.id.as_str(), Self::name(key))
    }

    /// Whether window controls show on `key` now.
    fn controls_shown(&self, layout: &PanelLayout<K>, key: &K) -> bool {
        match self.features.controls {
            ControlsShown::Always => true,
            ControlsShown::Never => false,
            ControlsShown::FocusedOrHovered => {
                layout.focus.as_ref() == Some(key) || layout.ui.hovered_panel.as_ref() == Some(key)
            }
        }
    }

    fn controls(&self, layout: &PanelLayout<K>, placed: &PlacedPanel<K>) -> WindowControls {
        let spec = layout.spec(&placed.key);
        let hovered = layout
            .ui
            .hovered_control
            .as_ref()
            .filter(|(key, _)| *key == placed.key)
            .map(|(_, control)| *control);
        let shown = self.controls_shown(layout, &placed.key)
            && (self.features.minimize || self.features.maximize || self.features.close);
        let min_title = self
            .contents
            .get(&placed.key)
            .and_then(|content| content.min_title)
            .unwrap_or(self.chrome.min_title_width);
        WindowControls::new(placed.shape)
            .glyphs(self.chrome.glyphs)
            .style(self.chrome.control)
            .hover_styles(self.chrome.control_hover, self.chrome.close_hover)
            .min_title_width(min_title)
            .minimizable(self.features.minimize && spec.minimizable)
            .maximizable(self.features.maximize && spec.maximizable)
            .closable(self.features.close && spec.closable)
            .shown(shown)
            .hovered(hovered)
    }

    /// The title line: the title, or a stack's tabs.
    fn title_line(&self, placed: &PlacedPanel<K>) -> Line {
        if placed.tabs.len() < 2 {
            return self
                .contents
                .get(&placed.key)
                .map(|content| content.title.clone())
                .unwrap_or_default();
        }
        let mut spans = Vec::new();
        for (index, tab) in placed.tabs.iter().enumerate() {
            if index > 0 {
                spans.push(Span::styled(self.chrome.tab_separator, self.chrome.tab));
            }
            let style = if *tab == placed.key {
                self.chrome.active_tab
            } else {
                self.chrome.tab
            };
            let label = self.tab_label(tab);
            let (lead, trail) = tab_padding(&label);
            if lead {
                spans.push(Span::styled(" ", style));
            }
            for span in label.spans {
                spans.push(Span::styled(span.content, style.patch(span.style)));
            }
            if trail {
                spans.push(Span::styled(" ", style));
            }
        }
        Line::from_spans(spans)
    }

    fn tab_label(&self, key: &K) -> Line {
        self.contents.get(key).map_or_else(
            || Line::from(Self::name(key)),
            |content| content.tab.clone().unwrap_or_else(|| content.title.clone()),
        )
    }

    /// The pane of a placed panel, with its controls applied.
    fn pane(
        &self,
        layout: &PanelLayout<K>,
        placed: &PlacedPanel<K>,
    ) -> (Pane<'static>, WindowControls) {
        let controls = self.controls(layout, placed);
        let mut pane = Pane::new()
            .title(self.title_line(placed))
            .styles(self.chrome.pane)
            .chrome(self.chrome.borders)
            .title_hit(false);
        if let Some(content) = self.contents.get(&placed.key) {
            if let Some(right) = &content.right_title {
                pane = pane.right_title(right.clone());
            }
            if let Some(footer) = &content.footer {
                pane = pane.footer(footer.clone());
            }
            for action in &content.actions {
                pane = pane.action(action.clone());
            }
            pane = pane.right_title_first(content.right_title_first);
        }
        (controls.apply(pane), controls)
    }

    /// Whether `point` is on `placed`'s title component (not on a control or action).
    fn title_content_at(
        &self,
        layout: &PanelLayout<K>,
        placed: &PlacedPanel<K>,
        point: Point,
    ) -> bool {
        if point.y != placed.rect.y
            || placed.shape == PanelShape::Strip
            || placed.tabs.len() > 1
            || self.is_bare(layout, &placed.key)
            || self
                .contents
                .get(&placed.key)
                .is_none_or(|content| content.title_content.is_none())
        {
            return false;
        }
        let (pane, controls) = self.pane(layout, placed);
        matches!(
            controls.target(&pane, placed.rect, point),
            Some(TitleTarget::Title) | None
        )
    }

    /// Whether `key` is drawn without pane chrome: its content is [`PanelContent::bare`], its
    /// spec is [`super::PanelSpec::bare`], or it is shown alone bare
    /// ([`super::Arrangement::bare`]).
    fn is_bare(&self, layout: &PanelLayout<K>, key: &K) -> bool {
        let alone = layout
            .ui
            .laid_out
            .as_ref()
            .is_some_and(|arrangement| arrangement.bare);
        self.bare_in(layout, alone, key)
    }

    fn bare_in(&self, layout: &PanelLayout<K>, alone: bool, key: &K) -> bool {
        alone || layout.spec(key).bare || self.contents.get(key).is_some_and(|content| content.bare)
    }

    /// Where `placed`'s body is in `arrangement`: inside its pane's border, its whole place when
    /// bare, nothing while minimized (unless bare) or too small.
    fn body_rect(
        &self,
        layout: &PanelLayout<K>,
        arrangement: &Arrangement<K>,
        placed: &PlacedPanel<K>,
    ) -> Option<Rect> {
        let rect = if self.bare_in(layout, arrangement.bare, &placed.key) {
            placed.rect
        } else if placed.shape.minimized() {
            return None;
        } else {
            let (pane, _) = self.pane(layout, placed);
            pane.inner_area(&PaneState::new(placed.rect))
        };
        (rect.width > 0 && rect.height > 0).then_some(rect)
    }

    /// `arrangement` (laid out at the origin) as a frame moved to `area`.
    fn frame_of(
        &self,
        layout: &PanelLayout<K>,
        arrangement: Arrangement<K>,
        area: Rect,
    ) -> PanelFrame<K> {
        let bodies = arrangement
            .panels
            .iter()
            .filter_map(|placed| {
                let body = self.body_rect(layout, &arrangement, placed)?;
                Some((placed.key.clone(), offset(body, area.x, area.y)))
            })
            .collect();
        PanelFrame {
            arrangement: arrangement.offset(area.x, area.y),
            bodies,
            resize: self.features.resize,
        }
    }

    /// Lay the layout out at `area` (in whatever coordinates the application uses, usually
    /// terminal cells) without painting: each panel's place and body there. Routing with
    /// [`Self::event_at`] uses the same arrangement.
    #[must_use]
    pub fn frame_at(&self, area: Rect) -> PanelFrame<K> {
        let mut layout = self.layout.borrow_mut();
        let arranged = layout
            .arrange_in(Rect::new(0, 0, area.width, area.height))
            .clone();
        layout.ui.laid_out = Some(arranged.clone());
        self.frame_of(&layout, arranged, area)
    }

    /// Paint the layout at `area` of `cx` (its local coordinates; terminal cells for a frame's
    /// root context) and return where everything is. For an application that paints panel
    /// bodies itself: give panels [`PanelContent::painted_by_app`] (or
    /// [`PanelContent::bare`] with an empty body), call this first, paint each body into
    /// [`PanelFrame::body`], then [`Self::paint_overlays_at`].
    pub fn paint_at(&self, cx: &mut PaintCx<'_, '_>, area: Rect) -> PanelFrame<K> {
        if area.is_empty() {
            return self.frame_at(area);
        }
        cx.paint_component(self, area);
        let layout = self.layout.borrow();
        let arranged = layout
            .ui
            .laid_out
            .clone()
            .unwrap_or_else(|| layout.arrange(Rect::new(0, 0, area.width, area.height)));
        self.frame_of(&layout, arranged, area)
    }

    /// Paint what the layout highlights over panel bodies at `area` (as given to
    /// [`Self::paint_at`]): the hovered or dragged divider and where a dragged panel would go.
    /// Call it after painting bodies yourself.
    pub fn paint_overlays_at(&self, cx: &mut PaintCx<'_, '_>, area: Rect) {
        let layout = self.layout.borrow();
        let Some(arrangement) = layout.ui.laid_out.as_ref() else {
            return;
        };
        cx.with_child(
            i32::from(area.x),
            i64::from(area.y),
            LocalRect::new(0, 0, area.width, area.height),
            |cx| {
                for (index, divider) in arrangement.dividers.iter().enumerate() {
                    if let Some(style) = self.divider_highlight(&layout, index, divider.resizable) {
                        cx.restyle(local_rect(divider.rect), style);
                    }
                }
                if let Some(preview) = layout.ui.drag.as_ref().and_then(|drag| drag.preview) {
                    cx.restyle(local_rect(preview), self.chrome.drop);
                }
            },
        );
    }

    /// Route `event` to the layout laid out at `area` (terminal cells: pointer positions are),
    /// as painted with [`Self::paint_at`] or laid out with [`Self::frame_at`]. Returns what it
    /// did, where the event landed (the chrome, or a panel's body for the application to
    /// handle), and whether the chrome needs painting again.
    #[must_use]
    pub fn event_at(&self, event: &Event, area: Rect) -> PanelRouted<K> {
        let node = self.layout(Constraints::tight(area.size()), &mut LayoutCx::new());
        let before = self.layout.borrow().chrome_version();
        let root = LayoutNode::with_children(
            LayoutId::new(format!("{}.area", self.id.as_str())),
            LogicalSize::terminal(CellSize::new(area.right(), area.bottom())),
            vec![ChildLayout::new(u64::from(area.x), u64::from(area.y), node)],
        );
        let mut cx = EventCx::new(&root);
        let child = &root.children[0];
        let outcome = cx.with_child(child, |cx| self.event(event, &child.node, cx));
        let layout = self.layout.borrow();
        PanelRouted {
            outcome,
            hit: layout.ui.hit.clone(),
            chrome_changed: layout.chrome_version() != before,
        }
    }

    /// The highlight of divider `index` (hovered or dragged), if any.
    fn divider_highlight(
        &self,
        layout: &PanelLayout<K>,
        index: usize,
        resizable: bool,
    ) -> Option<Style> {
        if !resizable || !self.features.resize {
            None
        } else if layout
            .ui
            .divider_drag
            .is_some_and(|(active, _)| active == index)
        {
            Some(self.chrome.divider_active)
        } else if layout.ui.hovered_divider == Some(index) {
            Some(self.chrome.divider_hover)
        } else {
            None
        }
    }

    /// Note where a pointer event lands, before the layout handles it.
    fn note_pointer_hit(&self, mouse: MouseEvent, origin: Point) {
        let mut layout = self.layout.borrow_mut();
        let hit = if layout.gesture_active() {
            Some(PanelHit::Chrome)
        } else if mouse.position.x < origin.x || mouse.position.y < origin.y {
            None
        } else {
            let point = Point::new(mouse.position.x - origin.x, mouse.position.y - origin.y);
            layout.ui.laid_out.clone().and_then(|arrangement| {
                let area = Rect::new(0, 0, arrangement.area.width, arrangement.area.height);
                self.frame_of(&layout, arrangement, area).hit(point)
            })
        };
        layout.ui.hit = hit;
    }

    /// The component of a placed panel: its pane over its body (or its minimized content),
    /// or the body alone for a bare panel.
    fn pane_component<'s>(
        &'s self,
        layout: &PanelLayout<K>,
        placed: &PlacedPanel<K>,
    ) -> Element<'s> {
        if self.is_bare(layout, &placed.key) {
            return self.contents.get(&placed.key).map_or_else(
                || Element::new(bmux_tui::composition::Column::new()),
                |content| Element::new(BodyRef(&content.body)),
            );
        }
        let (pane, _) = self.pane(layout, placed);
        let mut state = PaneState::new(placed.rect);
        state.interaction.focused = layout.focus.as_ref() == Some(&placed.key);
        let id = self.pane_id(&placed.key);
        let body: Element<'s> = match placed.shape {
            PanelShape::Strip | PanelShape::Row => {
                let name = self
                    .contents
                    .get(&placed.key)
                    .map(|content| content.tab.as_ref().unwrap_or(&content.title).plain_text())
                    .unwrap_or_default();
                Element::new(
                    minimized_content(
                        format!("{id}.minimized"),
                        placed.shape,
                        &name,
                        self.chrome.minimized_name,
                    )
                    .unwrap_or_default(),
                )
            }
            PanelShape::Normal | PanelShape::Maximized => {
                self.contents.get(&placed.key).map_or_else(
                    || Element::new(bmux_tui::composition::Column::new()),
                    |content| Element::new(BodyRef(&content.body)),
                )
            }
        };
        let mut component = PaneComponent::detached(id, pane, state, body);
        if let Some(content) = self.contents.get(&placed.key) {
            if placed.tabs.len() < 2
                && placed.shape != PanelShape::Strip
                && let Some(title) = &content.title_content
            {
                component = component.title_content(BodyRef(title));
            }
            if !placed.shape.minimized()
                && let Some((viewport, source)) = &content.scrollbar
            {
                component = component.border_scrollbar(viewport.clone(), *source);
            }
        }
        Element::new(component)
    }

    /// Where the dragged `key` would go with the pointer at `point`, and its preview area.
    fn drop_target(
        &self,
        layout: &PanelLayout<K>,
        arrangement: &Arrangement<K>,
        key: &K,
        point: Point,
    ) -> Option<(Target<K>, Rect)> {
        let area = arrangement.area;
        let from = arrangement.panel(key)?;
        let same_parent = |placed: &PlacedPanel<K>| {
            placed.path.split_last().map(|(_, parent)| parent)
                == from.path.split_last().map(|(_, parent)| parent)
        };
        // Along the layout's outer edge: dock beside the whole layout.
        if self.features.dock {
            let side = if point.x == area.x {
                Some(Direction::Left)
            } else if point.x.saturating_add(1) == area.right() {
                Some(Direction::Right)
            } else if point.y.saturating_add(1) == area.bottom() {
                Some(Direction::Down)
            } else {
                None
            };
            if let Some(side) = side {
                let target = Target::Root(side);
                return self
                    .allowed(layout, key, &target)
                    .then(|| (target, half(area, side, 4)));
            }
        }
        let placed = arrangement
            .panels
            .iter()
            .find(|placed| placed.rect.contains(point))?;
        let rect = placed.rect;
        let in_stack = placed.tabs.contains(key);
        if placed.key == *key && !in_stack {
            return None;
        }
        if placed.key == *key && in_stack && placed.tabs.len() < 2 {
            return None;
        }
        // On a title row: stack behind its tabs (or reorder tabs in the same stack).
        if point.y == rect.y && self.features.stack && !placed.shape.minimized() {
            let target_key = if in_stack {
                self.tab_at(layout, placed, point)
                    .filter(|tab| tab != key)?
            } else {
                placed.key.clone()
            };
            let target = Target::Stack(target_key);
            return self
                .allowed(layout, key, &target)
                .then(|| (target, Rect::new(rect.x, rect.y, rect.width, 1)));
        }
        if in_stack {
            // Out of its own stack: dock beside it (beside the tabs it leaves behind, as it
            // cannot dock beside itself).
            let side = nearest_side(rect, point);
            let of = placed.tabs.iter().find(|tab| *tab != key)?.clone();
            let target = Target::Edge { of, side };
            return (self.features.dock && self.allowed(layout, key, &target))
                .then(|| (target, half(rect, side, 2)));
        }
        let edge = edge_zone(rect, point);
        let target = edge.map_or_else(
            || Target::Swap(placed.key.clone()),
            |side| Target::Edge {
                of: placed.key.clone(),
                side,
            },
        );
        let within_group =
            same_parent(placed) && edge.is_none_or(|side| placed.axis == Some(axis_of(side)));
        let feature = self.features.dock || (self.features.reorder && within_group);
        let preview = edge.map_or(rect, |side| half(rect, side, 2));
        (feature && self.allowed(layout, key, &target)).then_some((target, preview))
    }

    fn allowed(&self, layout: &PanelLayout<K>, key: &K, target: &Target<K>) -> bool {
        layout.can_move(key, target)
            && self
                .can_drop
                .as_ref()
                .is_none_or(|allow| allow(key, target))
    }

    /// The tab of a placed stack under `point` on its title row.
    fn tab_at(&self, layout: &PanelLayout<K>, placed: &PlacedPanel<K>, point: Point) -> Option<K> {
        if placed.tabs.len() < 2 || point.y != placed.rect.y {
            return None;
        }
        let (pane, _) = self.pane(layout, placed);
        let title = pane
            .title_layout(Rect::new(0, 0, placed.rect.width, placed.rect.height))
            .title?;
        let x = point.x.checked_sub(placed.rect.x)?;
        if x < title.x || x >= title.right() {
            return None;
        }
        let mut cursor = title.x;
        for (index, tab) in placed.tabs.iter().enumerate() {
            if index > 0 {
                cursor = cursor.saturating_add(
                    u16::try_from(self.chrome.tab_separator.chars().count()).unwrap_or(u16::MAX),
                );
            }
            let label = self.tab_label(tab);
            let (lead, trail) = tab_padding(&label);
            let width = u16::try_from(
                label.plain_text().chars().count() + usize::from(lead) + usize::from(trail),
            )
            .unwrap_or(u16::MAX);
            if x < cursor.saturating_add(width) {
                return Some(tab.clone());
            }
            cursor = cursor.saturating_add(width);
        }
        None
    }

    /// Run a window control on `key`.
    fn run_control(
        layout: &mut PanelLayout<K>,
        key: &K,
        control: WindowControl,
        shape: PanelShape,
    ) {
        let result = match control {
            // Collapsed by an accordion mode, not minimized: focusing expands it.
            WindowControl::Minimize if shape.minimized() && !layout.is_minimized(key) => {
                layout.focus(key)
            }
            // Shown maximized by the zoom mode: restoring leaves the mode.
            WindowControl::Maximize
                if layout.mode() == PanelMode::Zoom && layout.maximized() != Some(key) =>
            {
                layout.set_mode(PanelMode::Normal);
                Ok(())
            }
            WindowControl::Minimize => {
                if shape.minimized() {
                    layout.set_minimized(key, false)
                } else {
                    layout.set_minimized(key, true)
                }
            }
            WindowControl::Maximize => layout.toggle_maximize(key).map(|_| ()),
            WindowControl::Close => layout.close(key),
        };
        if let Err(refusal) = result {
            layout.ui.refusal = Some(refusal);
        }
    }

    fn route_to(
        &self,
        layout_node: &LayoutNode,
        index: usize,
        event: &Event,
        cx: &mut EventCx<'_>,
    ) -> EventOutcome {
        let (Some(child), Some(placed)) = (
            layout_node.children.get(index),
            self.layout
                .borrow()
                .ui
                .laid_out
                .as_ref()
                .and_then(|arrangement| arrangement.panels.get(index).cloned()),
        ) else {
            return EventOutcome::Ignored;
        };
        let pane = {
            let layout = self.layout.borrow();
            self.pane_component(&layout, &placed)
        };
        cx.with_child(child, |cx| pane.event(event, &child.node, cx))
    }

    /// A left press on the panel `placed` (number `index`): its title row, else its body
    /// (focusing it first with click-to-focus).
    #[allow(clippy::too_many_arguments)] // The event's context, passed on to the panel.
    fn press_panel(
        &self,
        mut layout: std::cell::RefMut<'_, PanelLayout<K>>,
        placed: &PlacedPanel<K>,
        index: usize,
        point: Point,
        event: &Event,
        layout_node: &LayoutNode,
        cx: &mut EventCx<'_>,
    ) -> EventOutcome {
        let key = placed.key.clone();
        // A title component of the panel's own sees presses on it too (after the
        // layout focuses, restores or arms a drag), so its own regions work.
        let forward = self.title_content_at(&layout, placed, point);
        if (point.y == placed.rect.y || placed.shape == PanelShape::Strip)
            && !self.is_bare(&layout, &key)
            && let Some(outcome) = self.press_title(&mut layout, placed, point)
        {
            if forward {
                drop(layout);
                return outcome.merge(self.route_to(layout_node, index, event, cx));
            }
            return outcome;
        }
        let refocus = self.features.click_to_focus && layout.focus.as_ref() != Some(&key);
        if refocus {
            let _ = layout.focus(&key);
        }
        drop(layout);
        let routed = self.route_to(layout_node, index, event, cx);
        if refocus {
            EventOutcome::Redraw
        } else {
            routed
        }
    }

    fn handle_mouse(
        &self,
        mouse: MouseEvent,
        event: &Event,
        layout_node: &LayoutNode,
        origin: Point,
        cx: &mut EventCx<'_>,
    ) -> EventOutcome {
        let point = Point::new(
            mouse.position.x.saturating_sub(origin.x),
            mouse.position.y.saturating_sub(origin.y),
        );
        let mut layout = self.layout.borrow_mut();
        let Some(arrangement) = layout.ui.laid_out.clone() else {
            return EventOutcome::Ignored;
        };
        if let Some(outcome) = self.continue_gesture(&mut layout, &arrangement, mouse, point) {
            return outcome;
        }
        // Outside the component only a gesture in progress continues; elsewhere the pointer
        // is over no panel or divider.
        let inside = mouse.position.x >= origin.x
            && mouse.position.y >= origin.y
            && arrangement.area.contains(point);
        let panel_index = arrangement
            .panels
            .iter()
            .position(|placed| inside && placed.rect.contains(point));
        let divider =
            self.features
                .resize
                .then(|| {
                    arrangement.dividers.iter().position(|divider| {
                        inside && divider.resizable && divider.rect.contains(point)
                    })
                })
                .flatten();
        match mouse.kind {
            MouseEventKind::Move => {
                let hovered_panel = panel_index.map(|index| arrangement.panels[index].key.clone());
                // Hovering shows a panel's controls, so hit test them as shown.
                let previous_panel =
                    std::mem::replace(&mut layout.ui.hovered_panel, hovered_panel.clone());
                let hovered_control = panel_index.and_then(|index| {
                    let placed = &arrangement.panels[index];
                    if self.is_bare(&layout, &placed.key) {
                        return None;
                    }
                    let (pane, controls) = self.pane(&layout, placed);
                    match controls.target(&pane, placed.rect, point) {
                        Some(TitleTarget::Control(control)) => Some((placed.key.clone(), control)),
                        _ => None,
                    }
                });
                let changed = previous_panel != hovered_panel
                    || layout.ui.hovered_control != hovered_control
                    || layout.ui.hovered_divider != divider;
                if changed {
                    layout.ui.hovered_control = hovered_control;
                    layout.ui.hovered_divider = divider;
                    layout.ui.version += 1;
                }
                drop(layout);
                let routed = panel_index.map_or(EventOutcome::Ignored, |index| {
                    self.route_to(layout_node, index, event, cx)
                });
                if changed {
                    EventOutcome::Redraw
                } else {
                    routed
                }
            }
            MouseEventKind::Down(MouseButton::Left) => {
                if let Some(divider) = divider {
                    layout.ui.divider_drag = Some((divider, point));
                    layout.ui.version += 1;
                    return EventOutcome::Redraw;
                }
                let Some(index) = panel_index else {
                    return EventOutcome::Ignored;
                };
                let placed = arrangement.panels[index].clone();
                self.press_panel(layout, &placed, index, point, event, layout_node, cx)
            }
            _ => {
                drop(layout);
                panel_index.map_or(EventOutcome::Ignored, |index| {
                    self.route_to(layout_node, index, event, cx)
                })
            }
        }
    }

    /// Continue a pointer gesture in progress (a panel drag, a divider drag, a press on a
    /// title), if any.
    fn continue_gesture(
        &self,
        layout: &mut PanelLayout<K>,
        arrangement: &Arrangement<K>,
        mouse: MouseEvent,
        point: Point,
    ) -> Option<EventOutcome> {
        // A drag of a panel in progress.
        if layout.ui.drag.is_some() {
            match mouse.kind {
                MouseEventKind::Drag(MouseButton::Left) | MouseEventKind::Move => {
                    let key = layout.ui.drag.as_ref().map(|drag| drag.key.clone());
                    if let Some(key) = key {
                        let found = self.drop_target(layout, arrangement, &key, point);
                        if let Some(drag) = layout.ui.drag.as_mut() {
                            let (target, preview) =
                                found.map_or((None, None), |(t, p)| (Some(t), Some(p)));
                            if drag.target != target || drag.preview != preview {
                                drag.target = target;
                                drag.preview = preview;
                                layout.ui.version += 1;
                            }
                        }
                    }
                    return Some(EventOutcome::Redraw);
                }
                MouseEventKind::Up(MouseButton::Left) => {
                    let drag = layout.ui.drag.take();
                    layout.ui.press = None;
                    layout.ui.version += 1;
                    if let Some(Drag {
                        key,
                        target: Some(target),
                        ..
                    }) = drag
                        && let Err(refusal) = layout.move_panel(&key, &target)
                    {
                        layout.ui.refusal = Some(refusal);
                    }
                    return Some(EventOutcome::Redraw);
                }
                _ => return Some(EventOutcome::Handled),
            }
        }
        // A divider drag in progress.
        if let Some((divider, last)) = layout.ui.divider_drag {
            match mouse.kind {
                MouseEventKind::Drag(MouseButton::Left) => {
                    let axis = arrangement.dividers.get(divider).map(|d| d.axis);
                    let delta = match axis {
                        Some(PanelGroupAxis::Horizontal) => i32::from(point.x) - i32::from(last.x),
                        Some(PanelGroupAxis::Vertical) => i32::from(point.y) - i32::from(last.y),
                        None => 0,
                    };
                    if delta != 0 && layout.resize_divider(divider, delta).is_ok() {
                        layout.ui.divider_drag = Some((divider, point));
                        // Re-arrange now so the next move measures from the new sizes.
                        let area = arrangement.area;
                        let arranged = layout.arrange_in(area).clone();
                        layout.ui.laid_out = Some(arranged);
                    }
                    return Some(EventOutcome::Redraw);
                }
                MouseEventKind::Up(_) => {
                    layout.ui.divider_drag = None;
                    layout.ui.version += 1;
                    return Some(EventOutcome::Redraw);
                }
                _ => return Some(EventOutcome::Handled),
            }
        }
        // A press on a title that may become a drag.
        if let Some((key, origin_point)) = layout.ui.press.clone() {
            match mouse.kind {
                MouseEventKind::Drag(MouseButton::Left) => {
                    let moved = point.x.abs_diff(origin_point.x) > 1
                        || point.y.abs_diff(origin_point.y) > 0;
                    if moved {
                        layout.ui.press = None;
                        layout.ui.press_focuses = false;
                        if self.features.moves() && layout.spec(&key).movable {
                            let found = self.drop_target(layout, arrangement, &key, point);
                            let (target, preview) =
                                found.map_or((None, None), |(t, p)| (Some(t), Some(p)));
                            layout.ui.drag = Some(Drag {
                                key,
                                target,
                                preview,
                            });
                            layout.ui.last_click = None;
                            layout.ui.version += 1;
                            return Some(EventOutcome::Redraw);
                        }
                    }
                    return Some(EventOutcome::Handled);
                }
                MouseEventKind::Up(_) => {
                    layout.ui.press = None;
                    if std::mem::take(&mut layout.ui.press_focuses) {
                        let _ = layout.focus(&key);
                        layout.ui.version += 1;
                        return Some(EventOutcome::Redraw);
                    }
                    return Some(EventOutcome::Handled);
                }
                _ => {}
            }
        }
        None
    }

    /// A press on `placed`'s title row (or anywhere on a strip): its controls, its own
    /// actions, restoring it when minimized, tabs, double clicks, and arming a drag.
    fn press_title(
        &self,
        layout: &mut PanelLayout<K>,
        placed: &PlacedPanel<K>,
        point: Point,
    ) -> Option<EventOutcome> {
        let key = placed.key.clone();
        {
            let (pane, controls) = self.pane(layout, placed);
            let target = controls.target(&pane, placed.rect, point);
            match target {
                Some(TitleTarget::Control(control)) => {
                    Self::run_control(layout, &key, control, placed.shape);
                    return Some(EventOutcome::Redraw);
                }
                Some(TitleTarget::Action(action)) => {
                    let id = pane.actions().get(action).map(|action| action.id.clone());
                    if let Some(id) = id {
                        layout.emit(PanelEvent::Action(key, id));
                    }
                    return Some(EventOutcome::Redraw);
                }
                Some(TitleTarget::Title) | None => {}
            }
            if placed.shape.minimized() {
                if !layout.is_minimized(&key) {
                    // Collapsed by an accordion mode: focusing expands it, on release so that
                    // the layout does not reflow under the pointer before a drag can start.
                    layout.ui.press = Some((key, point));
                    layout.ui.press_focuses = true;
                    layout.ui.version += 1;
                } else if self.features.minimize
                    && let Err(refusal) = layout.set_minimized(&key, false)
                {
                    layout.ui.refusal = Some(refusal);
                }
                return Some(EventOutcome::Redraw);
            }
            if point.y == placed.rect.y {
                let clicked = self.tab_at(layout, placed, point).unwrap_or(key);
                if clicked != placed.key {
                    layout.activate_tab(&clicked);
                }
                let now = Instant::now();
                let double = layout.ui.last_click.as_ref().is_some_and(|(last, at)| {
                    *last == clicked && now.saturating_duration_since(*at) <= DOUBLE_CLICK
                });
                if double && self.features.double_click_maximize && self.features.maximize {
                    layout.ui.last_click = None;
                    if layout.mode() == PanelMode::Zoom {
                        // Shown maximized by the zoom mode: restoring leaves the mode.
                        layout.set_mode(PanelMode::Normal);
                    } else if let Err(refusal) = layout.toggle_maximize(&clicked) {
                        layout.ui.refusal = Some(refusal);
                    }
                    return Some(EventOutcome::Redraw);
                }
                layout.ui.last_click = Some((clicked.clone(), now));
                if self.features.click_to_focus {
                    let _ = layout.focus(&clicked);
                }
                layout.ui.press = Some((clicked, point));
                layout.ui.version += 1;
                return Some(EventOutcome::Redraw);
            }
        }
        None
    }

    fn handle_key(
        &self,
        stroke: KeyStroke,
        event: &Event,
        layout_node: &LayoutNode,
        cx: &mut EventCx<'_>,
    ) -> EventOutcome {
        {
            let mut layout = self.layout.borrow_mut();
            // The keymap's keys are the chrome's; any other goes to the focused body.
            layout.ui.hit = Some(PanelHit::Chrome);
            if layout.ui.drag.is_some() && stroke.key == KeyCode::Escape {
                layout.cancel_gesture();
                return EventOutcome::Redraw;
            }
            if self.features.keyboard {
                let mut pending = std::mem::take(&mut layout.ui.pending);
                let outcome = self.keymap.feed(&mut pending, stroke);
                layout.ui.pending = pending;
                match outcome {
                    KeymapOutcome::Pending => return EventOutcome::Handled,
                    KeymapOutcome::Command(command) if self.allows(command) => {
                        match layout.command(command) {
                            Ok(()) => return EventOutcome::Redraw,
                            // Escape with nothing maximized is the focused panel's key.
                            Err(PanelRefusal::Unchanged)
                                if command == PanelCommand::RestoreMaximized => {}
                            Err(refusal) => {
                                layout.ui.refusal = Some(refusal);
                                return EventOutcome::Redraw;
                            }
                        }
                    }
                    KeymapOutcome::Command(_) | KeymapOutcome::Ignored => {}
                }
            }
        }
        self.route_focused(layout_node, event, cx)
    }

    /// Whether the features allow `command`.
    const fn allows(&self, command: PanelCommand) -> bool {
        match command {
            PanelCommand::Grow(..) | PanelCommand::Shrink(..) | PanelCommand::ResetSize => {
                self.features.resize
            }
            PanelCommand::ToggleMaximize | PanelCommand::RestoreMaximized => self.features.maximize,
            PanelCommand::ToggleMinimize => self.features.minimize,
            PanelCommand::Close => self.features.close,
            PanelCommand::Move(_) => self.features.reorder || self.features.dock,
            PanelCommand::FocusNext
            | PanelCommand::FocusPrevious
            | PanelCommand::Focus(_)
            | PanelCommand::ResetLayout
            | PanelCommand::NextTab
            | PanelCommand::PreviousTab => true,
        }
    }

    fn route_focused(
        &self,
        layout_node: &LayoutNode,
        event: &Event,
        cx: &mut EventCx<'_>,
    ) -> EventOutcome {
        let index = {
            let mut layout = self.layout.borrow_mut();
            let focus = layout.focus.clone();
            let index = layout.ui.laid_out.as_ref().and_then(|arrangement| {
                arrangement
                    .panels
                    .iter()
                    .position(|placed| Some(&placed.key) == focus.as_ref())
            });
            layout.ui.hit = index.and(focus).map(PanelHit::Body);
            index
        };
        index.map_or(EventOutcome::Ignored, |index| {
            self.route_to(layout_node, index, event, cx)
        })
    }
}

/// A borrowed body element, so pane components can be rebuilt around it.
struct BodyRef<'s, 'a>(&'s Element<'a>);

impl Component for BodyRef<'_, '_> {
    fn revision(&self) -> ComponentRevision {
        self.0.revision()
    }

    fn layout(&self, constraints: Constraints, cx: &mut LayoutCx) -> LayoutNode {
        self.0.layout(constraints, cx)
    }

    fn paint(&self, layout: &LayoutNode, cx: &mut PaintCx<'_, '_>) {
        self.0.paint(layout, cx);
    }

    fn event(&self, event: &Event, layout: &LayoutNode, cx: &mut EventCx<'_>) -> EventOutcome {
        self.0.event(event, layout, cx)
    }
}

fn hash_line(line: &Line, state: &mut impl Hasher) {
    for span in &line.spans {
        span.content.hash(state);
        span.style.hash(state);
    }
}

impl<K: Ord + Clone + Hash + Debug> Component for PanelLayoutComponent<'_, K> {
    fn revision(&self) -> ComponentRevision {
        let layout = self.layout.borrow();
        let mut shape = std::collections::hash_map::DefaultHasher::new();
        self.id.as_str().hash(&mut shape);
        layout.generation().hash(&mut shape);
        let mut paint = std::collections::hash_map::DefaultHasher::new();
        layout.generation().hash(&mut paint);
        layout.ui.version.hash(&mut paint);
        self.features.hash(&mut paint);
        self.chrome.hash_into(&mut paint);
        for (key, content) in &self.contents {
            key.hash(&mut shape);
            content.bare.hash(&mut shape);
            content.min_title.hash(&mut paint);
            content.right_title_first.hash(&mut paint);
            for element in std::iter::once(&content.body).chain(content.title_content.iter()) {
                let revision = element.revision();
                revision.layout.hash(&mut shape);
                revision.paint.hash(&mut paint);
            }
            if let Some((viewport, _)) = &content.scrollbar {
                viewport.as_str().hash(&mut shape);
            }
            for line in std::iter::once(&content.title)
                .chain(content.tab.iter())
                .chain(content.right_title.iter())
                .chain(content.footer.iter())
            {
                hash_line(line, &mut paint);
            }
            for action in &content.actions {
                action.id.hash(&mut paint);
                hash_line(&action.label, &mut paint);
            }
        }
        ComponentRevision::new(shape.finish(), paint.finish())
    }

    fn layout(&self, constraints: Constraints, cx: &mut LayoutCx) -> LayoutNode {
        cx.record_measurement();
        let width = u16::try_from(constraints.max_width()).unwrap_or(u16::MAX);
        let height =
            u16::try_from(constraints.max_height().unwrap_or(u64::MAX)).unwrap_or(u16::MAX);
        let area = Rect::new(0, 0, width, height);
        let arrangement = {
            let mut layout = self.layout.borrow_mut();
            let arranged = layout.arrange_in(area).clone();
            layout.ui.laid_out = Some(arranged.clone());
            arranged
        };
        let layout = self.layout.borrow();
        let children = arrangement
            .panels
            .iter()
            .map(|placed| {
                let pane = self.pane_component(&layout, placed);
                let node = pane.layout(
                    Constraints::tight(CellSize::new(placed.rect.width, placed.rect.height)),
                    cx,
                );
                ChildLayout::new(u64::from(placed.rect.x), u64::from(placed.rect.y), node)
            })
            .collect();
        LayoutNode::with_children(
            self.id.clone(),
            constraints.constrain(LogicalSize::new(u64::from(width), u64::from(height))),
            children,
        )
    }

    fn paint(&self, layout_node: &LayoutNode, cx: &mut PaintCx<'_, '_>) {
        let layout = self.layout.borrow();
        let Some(arrangement) = layout.ui.laid_out.clone() else {
            return;
        };
        let moves = self.features.moves();
        // Title rows are drag handles, beneath the controls the panes add.
        for placed in &arrangement.panels {
            if moves
                && layout.spec(&placed.key).movable
                && !placed.shape.minimized()
                && !self.is_bare(&layout, &placed.key)
                && placed.rect.width > 2
            {
                cx.push_hit(
                    HitRegion::new(
                        format!("{}.title", self.pane_id(&placed.key)),
                        Rect::new(placed.rect.x + 1, placed.rect.y, placed.rect.width - 2, 1),
                    )
                    .role(HitRole::DragHandle)
                    .pointer_intent(PointerIntent::Shape(PointerShape::Grab))
                    .hoverable(true)
                    .focusable(false),
                );
            }
        }
        for (placed, child) in arrangement.panels.iter().zip(&layout_node.children) {
            let pane = self.pane_component(&layout, placed);
            cx.paint_retained(&pane, child);
        }
        let overlay = matches!(
            layout.options.divider_mode,
            crate::panel_group::PanelDividerMode::Overlay { .. }
        );
        for (index, divider) in arrangement.dividers.iter().enumerate() {
            let rect = divider.rect;
            let local = LocalRect::new(
                i32::from(rect.x),
                i64::from(rect.y),
                rect.width,
                rect.height,
            );
            let resizable = divider.resizable && self.features.resize;
            if resizable {
                cx.push_hit(
                    HitRegion::new(format!("{}.divider.{index}", self.id.as_str()), rect)
                        .role(HitRole::ResizeHandle)
                        .pointer_intent(PointerIntent::Shape(match divider.axis {
                            PanelGroupAxis::Horizontal => PointerShape::EwResize,
                            PanelGroupAxis::Vertical => PointerShape::NsResize,
                        }))
                        .hoverable(true)
                        .focusable(false),
                );
            }
            let highlight = self.divider_highlight(&layout, index, divider.resizable);
            if overlay {
                if let Some(style) = highlight {
                    cx.restyle(local, style);
                }
            } else {
                let symbol = match divider.axis {
                    PanelGroupAxis::Horizontal => "│",
                    PanelGroupAxis::Vertical => "─",
                };
                cx.fill(local, symbol, highlight.unwrap_or(self.chrome.divider));
            }
        }
        if let Some(preview) = layout.ui.drag.as_ref().and_then(|drag| drag.preview) {
            cx.restyle(local_rect(preview), self.chrome.drop);
        }
    }

    fn event(&self, event: &Event, layout_node: &LayoutNode, cx: &mut EventCx<'_>) -> EventOutcome {
        self.layout.borrow_mut().ui.hit = None;
        match event {
            Event::Mouse(mouse) => {
                let origin = cx
                    .find_visible_rect(&self.id)
                    .map_or(Point::new(0, 0), |rect| Point::new(rect.x, rect.y));
                self.note_pointer_hit(*mouse, origin);
                self.handle_mouse(*mouse, event, layout_node, origin, cx)
            }
            Event::Key(stroke) => self.handle_key(*stroke, event, layout_node, cx),
            Event::Paste(_) => self.route_focused(layout_node, event, cx),
            Event::Resize(_) | Event::Focus(_) | Event::Tick | Event::User(_) => {
                let count = layout_node.children.len();
                let mut outcome = EventOutcome::Ignored;
                for index in 0..count {
                    outcome = outcome.merge(self.route_to(layout_node, index, event, cx));
                }
                outcome
            }
        }
    }
}

/// Whether a tab label needs a space before and after it (a title padded itself is not padded
/// again).
fn tab_padding(label: &Line) -> (bool, bool) {
    let text = label.plain_text();
    (!text.starts_with(' '), !text.ends_with(' '))
}

const fn offset(rect: Rect, dx: u16, dy: u16) -> Rect {
    Rect::new(
        rect.x.saturating_add(dx),
        rect.y.saturating_add(dy),
        rect.width,
        rect.height,
    )
}

fn local_rect(rect: Rect) -> LocalRect {
    LocalRect::new(
        i32::from(rect.x),
        i64::from(rect.y),
        rect.width,
        rect.height,
    )
}

const fn axis_of(side: Direction) -> PanelGroupAxis {
    match side {
        Direction::Left | Direction::Right => PanelGroupAxis::Horizontal,
        Direction::Up | Direction::Down => PanelGroupAxis::Vertical,
    }
}

/// The `1/fraction` of `rect` along `side`.
fn half(rect: Rect, side: Direction, fraction: u16) -> Rect {
    let width = (rect.width / fraction).max(1);
    let height = (rect.height / fraction).max(1);
    match side {
        Direction::Left => Rect::new(rect.x, rect.y, width, rect.height),
        Direction::Right => Rect::new(rect.right() - width, rect.y, width, rect.height),
        Direction::Up => Rect::new(rect.x, rect.y, rect.width, height),
        Direction::Down => Rect::new(rect.x, rect.bottom() - height, rect.width, height),
    }
}

/// The side of `rect` whose outer quarter `point` is in (the nearest, relative to the size),
/// or `None` in the middle.
fn edge_zone(rect: Rect, point: Point) -> Option<Direction> {
    let zone_x = (rect.width / 4).max(1);
    let zone_y = (rect.height / 4).max(1);
    let left = point.x - rect.x;
    let right = rect.right() - 1 - point.x;
    let top = point.y - rect.y;
    let bottom = rect.bottom() - 1 - point.y;
    // Compare distances relative to each zone's size.
    [
        (Direction::Left, left, zone_x),
        (Direction::Right, right, zone_x),
        (Direction::Up, top, zone_y),
        (Direction::Down, bottom, zone_y),
    ]
    .into_iter()
    .filter(|(_, distance, zone)| distance < zone)
    .min_by_key(|(_, distance, zone)| u32::from(*distance) * 1000 / u32::from(*zone))
    .map(|(side, _, _)| side)
}

/// The side of `rect` nearest `point`.
fn nearest_side(rect: Rect, point: Point) -> Direction {
    let left = u32::from(point.x - rect.x) * 1000 / u32::from(rect.width.max(1));
    let right = u32::from(rect.right() - 1 - point.x) * 1000 / u32::from(rect.width.max(1));
    let top = u32::from(point.y - rect.y) * 1000 / u32::from(rect.height.max(1));
    let bottom = u32::from(rect.bottom() - 1 - point.y) * 1000 / u32::from(rect.height.max(1));
    [
        (Direction::Left, left),
        (Direction::Right, right),
        (Direction::Up, top),
        (Direction::Down, bottom),
    ]
    .into_iter()
    .min_by_key(|(_, distance)| *distance)
    .map_or(Direction::Right, |(side, _)| side)
}
