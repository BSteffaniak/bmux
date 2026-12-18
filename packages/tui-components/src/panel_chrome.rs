//! Window chrome for panels: title-row window controls and minimized shapes.
//!
//! * **Title-row controls.** [`WindowControls`] appends a panel's controls to a [`Pane`] as its
//!   last title-row actions, one cluster joined to the border (`┤ ▾ ⤢ × ├`), left to right:
//!   minimize (restore while minimized), maximize (restore while maximized) and close. Their
//!   painting, their hit regions (`<pane id>.action.minimize`, `.maximize`, `.close`) and
//!   [`WindowControls::target`] all come from the pane's one title layout. The caller decides
//!   when they show ([`WindowControls::shown`], conventionally on the focused or hovered panel;
//!   a minimized panel always shows its restore control) and which one is hovered
//!   ([`WindowControls::hovered`]). The title keeps [`WindowControls::min_title_width`] cells
//!   (or all of a shorter title): with less room the pane drops the leftmost actions first
//!   (the panel's own actions, then minimize, then maximize; close goes last, taking the caps
//!   with it), then clips the title.
//! * **Shapes.** A minimized panel collapses along the axis of the group it sits in
//!   ([`PanelShape::minimized_along`]): to its title row when stacked ([`PanelShape::Row`]), or
//!   to a strip [`WindowControls::strip_width`] columns wide when side by side
//!   ([`PanelShape::Strip`]), showing only its restore control and its name down the strip
//!   ([`minimized_content`]).
//!
//! [`crate::panel_layout`] uses this chrome for the panels it lays out; applications drawing
//! their own panels (such as a sidebar docked by a host) can use it directly.

use std::time::Duration;

use bmux_tui::composition::{Column, TextBlock};
use bmux_tui::geometry::{Point, Rect};
use bmux_tui::style::{Modifier, Style};
use bmux_tui::text::{Line, Span, Text, TextWrap};

use crate::pane::{Pane, PaneTitleAction, PaneTitleGroup};
use crate::panel_group::PanelGroupAxis;

/// Two presses on a panel's title row within this time make a double click.
pub const DOUBLE_CLICK: Duration = Duration::from_millis(400);

/// Cells of a panel's title its controls leave it at least, unless configured otherwise.
pub const DEFAULT_MIN_TITLE: u16 = 16;

/// How a panel is shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PanelShape {
    /// At its size.
    #[default]
    Normal,
    /// Minimized to its title row (in a stacked group).
    Row,
    /// Minimized to a strip (in a side-by-side group).
    Strip,
    /// Maximized.
    Maximized,
}

impl PanelShape {
    /// Whether the panel is minimized (a row or a strip).
    #[must_use]
    pub const fn minimized(self) -> bool {
        matches!(self, Self::Row | Self::Strip)
    }

    /// The shape of a panel minimized in a group laid out along `axis`.
    #[must_use]
    pub const fn minimized_along(axis: PanelGroupAxis) -> Self {
        match axis {
            PanelGroupAxis::Horizontal => Self::Strip,
            PanelGroupAxis::Vertical => Self::Row,
        }
    }
}

/// A title-row window control.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum WindowControl {
    /// Minimize, or restore a minimized panel.
    Minimize,
    /// Maximize, or restore a maximized panel.
    Maximize,
    /// Close the panel.
    Close,
}

impl WindowControl {
    /// Every control, in title-row order.
    pub const ALL: [Self; 3] = [Self::Minimize, Self::Maximize, Self::Close];

    /// The title action id (the hit region is `<pane id>.action.<id>`).
    #[must_use]
    pub const fn id(self) -> &'static str {
        match self {
            Self::Minimize => "minimize",
            Self::Maximize => "maximize",
            Self::Close => "close",
        }
    }

    /// The control with title action id `id`.
    #[must_use]
    pub fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|control| control.id() == id)
    }
}

/// Glyphs of the window controls, and the caps that join their cluster to the border.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct WindowGlyphs {
    /// The minimize control.
    pub minimize: &'static str,
    /// The restore control of a minimized panel.
    pub restore_minimized: &'static str,
    /// The maximize control.
    pub maximize: &'static str,
    /// The restore control of a maximized panel.
    pub restore_maximized: &'static str,
    /// The close control.
    pub close: &'static str,
    /// The cap before the cluster, joining the border line on its left.
    pub cap_start: &'static str,
    /// The cap after the cluster, joining the border line on its right.
    pub cap_end: &'static str,
}

impl WindowGlyphs {
    /// Symbol glyphs, with caps for a single-line border.
    pub const UNICODE: Self = Self {
        minimize: "▾",
        restore_minimized: "▸",
        maximize: "⤢",
        restore_maximized: "⤡",
        close: "×",
        cap_start: "┤",
        cap_end: "├",
    };

    /// ASCII glyphs, for terminals without the symbols.
    pub const ASCII: Self = Self {
        minimize: "v",
        restore_minimized: ">",
        maximize: "+",
        restore_maximized: "=",
        close: "x",
        cap_start: "|",
        cap_end: "|",
    };
}

impl Default for WindowGlyphs {
    fn default() -> Self {
        Self::UNICODE
    }
}

/// The window controls of one panel in one shape.
///
/// On a title row the controls form one cluster, `┤ ▾ ⤢ × ├`: the caps join the border, a
/// space sits between the glyphs, and a border cell separates the cluster from the title and
/// the right title. A minimized strip shows its restore control alone, padded by a space on
/// each side.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WindowControls {
    shape: PanelShape,
    options: WindowControlOptions,
    shown: bool,
    glyphs: WindowGlyphs,
    style: Style,
    hover: Style,
    close_hover: Style,
    hovered: Option<WindowControl>,
    min_title: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct WindowControlOptions {
    closable: bool,
    maximizable: bool,
    minimizable: bool,
}

impl WindowControls {
    /// Shown controls of a closable panel shown as `shape`, with [`WindowGlyphs::UNICODE`],
    /// no style, bold while hovered, and a [`DEFAULT_MIN_TITLE`] title.
    #[must_use]
    pub const fn new(shape: PanelShape) -> Self {
        let bold = Style::new().add_modifier(Modifier::BOLD);
        Self {
            shape,
            options: WindowControlOptions {
                closable: true,
                maximizable: true,
                minimizable: true,
            },
            shown: true,
            glyphs: WindowGlyphs::UNICODE,
            style: Style::new(),
            hover: bold,
            close_hover: bold,
            hovered: None,
            min_title: DEFAULT_MIN_TITLE,
        }
    }

    /// Whether the panel offers a close control.
    #[must_use]
    pub const fn closable(mut self, closable: bool) -> Self {
        self.options.closable = closable;
        self
    }

    /// Whether the expanded panel offers a minimize control (a minimized panel always offers
    /// its restore control).
    #[must_use]
    pub const fn minimizable(mut self, minimizable: bool) -> Self {
        self.options.minimizable = minimizable;
        self
    }

    /// Whether the expanded panel offers a maximize control.
    #[must_use]
    pub const fn maximizable(mut self, maximizable: bool) -> Self {
        self.options.maximizable = maximizable;
        self
    }

    /// Whether the controls are shown (the default). Applications conventionally show them
    /// only on the focused panel and the panel under the pointer, so other panels' title rows
    /// keep the room. A minimized panel always shows its restore control, since nothing else
    /// on it restores it by pointer. Hidden controls are not added to the pane, so they have
    /// no hit regions and [`Self::target`] finds none.
    #[must_use]
    pub const fn shown(mut self, shown: bool) -> Self {
        self.shown = shown;
        self
    }

    /// The glyphs of the controls.
    #[must_use]
    pub const fn glyphs(mut self, glyphs: WindowGlyphs) -> Self {
        self.glyphs = glyphs;
        self
    }

    /// The style of the controls' glyphs.
    #[must_use]
    pub const fn style(mut self, style: Style) -> Self {
        self.style = style;
        self
    }

    /// The styles layered over a hovered control: `hover` for minimize and maximize,
    /// `close_hover` for close.
    #[must_use]
    pub const fn hover_styles(mut self, hover: Style, close_hover: Style) -> Self {
        self.hover = hover;
        self.close_hover = close_hover;
        self
    }

    /// The control under the pointer, if any (see [`Self::target`]).
    #[must_use]
    pub const fn hovered(mut self, control: Option<WindowControl>) -> Self {
        self.hovered = control;
        self
    }

    /// Cells of the title the controls leave it at least (the whole title when it is
    /// shorter); controls that would leave it less drop, leftmost first. A strip ignores it.
    #[must_use]
    pub const fn min_title_width(mut self, cells: u16) -> Self {
        self.min_title = cells;
        self
    }

    /// How the panel is shown.
    #[must_use]
    pub const fn shape(&self) -> PanelShape {
        self.shape
    }

    /// Whether the controls are painted: shown, or the panel is minimized.
    #[must_use]
    pub const fn is_shown(&self) -> bool {
        self.shown || self.shape.minimized()
    }

    /// The controls the panel offers in title-row order, left to right, shown or not. A
    /// minimized panel has only its restore control.
    #[must_use]
    pub fn list(&self) -> Vec<WindowControl> {
        if self.shape.minimized() {
            return vec![WindowControl::Minimize];
        }
        let mut list = Vec::with_capacity(3);
        if self.options.minimizable {
            list.push(WindowControl::Minimize);
        }
        if self.options.maximizable {
            list.push(WindowControl::Maximize);
        }
        if self.options.closable {
            list.push(WindowControl::Close);
        }
        list
    }

    /// The controls [`Self::apply`] adds: [`Self::list`] while [`Self::is_shown`], else none.
    #[must_use]
    pub fn painted(&self) -> Vec<WindowControl> {
        if self.is_shown() {
            self.list()
        } else {
            Vec::new()
        }
    }

    /// The glyph of `control` in this shape.
    #[must_use]
    pub const fn glyph(&self, control: WindowControl) -> &'static str {
        match control {
            WindowControl::Minimize if self.shape.minimized() => self.glyphs.restore_minimized,
            WindowControl::Minimize => self.glyphs.minimize,
            WindowControl::Maximize if matches!(self.shape, PanelShape::Maximized) => {
                self.glyphs.restore_maximized
            }
            WindowControl::Maximize => self.glyphs.maximize,
            WindowControl::Close => self.glyphs.close,
        }
    }

    /// The label of `control`: its glyph, padded by a space on each side in a strip.
    #[must_use]
    pub fn label(&self, control: WindowControl) -> Line {
        let glyph = self.glyph(control);
        if self.shape == PanelShape::Strip {
            Line::from_spans(vec![Span::styled(format!(" {glyph} "), self.style)])
        } else {
            Line::from_spans(vec![Span::styled(glyph, self.style)])
        }
    }

    /// The style layered over `control` while it is hovered: the close hover for close, the
    /// other hover for the rest.
    const fn hover_style(&self, control: WindowControl) -> Style {
        match control {
            WindowControl::Close => self.close_hover,
            WindowControl::Minimize | WindowControl::Maximize => self.hover,
        }
    }

    /// Cells [`Self::paint_inline`] takes for the painted controls given all the room they
    /// want: their glyphs, a space between each two.
    #[must_use]
    pub fn inline_width(&self) -> u16 {
        let controls = self.painted();
        let glyphs = controls
            .iter()
            .map(|control| self.glyph_width(*control))
            .fold(0, u16::saturating_add);
        let gaps = u16::try_from(controls.len().saturating_sub(1)).unwrap_or(u16::MAX);
        glyphs.saturating_add(gaps)
    }

    /// Cells of `control`'s glyph.
    fn glyph_width(&self, control: WindowControl) -> u16 {
        u16::try_from(Line::raw(self.glyph(control)).width()).unwrap_or(u16::MAX)
    }

    /// Paint the painted controls ([`Self::painted`]) at the end of a borderless title row,
    /// `area`, each with a hit region `<id>.action.<control id>`: a space between each two
    /// when [`Self::inline_width`] fits, packed otherwise, and those that do not fit at all
    /// left out from the right. Returns the first column they take, so the caller can fit the
    /// rest of the row around them.
    pub fn paint_inline(
        &self,
        id: &str,
        area: Rect,
        cx: &mut bmux_tui::paint::PaintCx<'_, '_>,
    ) -> u16 {
        use bmux_tui::hit::{HitRegion, HitRole};
        use bmux_tui::paint::LocalRect;
        use bmux_tui::pointer::PointerIntent;

        let controls = self.painted();
        let gap = u16::from(self.inline_width() <= area.width);
        let packed = controls
            .iter()
            .map(|control| self.glyph_width(*control))
            .fold(0, u16::saturating_add);
        let gaps = u16::try_from(controls.len().saturating_sub(1)).unwrap_or(u16::MAX);
        let mut x = area
            .right()
            .saturating_sub(packed.saturating_add(gaps * gap))
            .max(area.x);
        let start = x;
        for control in controls {
            let width = self.glyph_width(control);
            if x.saturating_add(width) > area.right() || area.height == 0 {
                break;
            }
            let style = if self.hovered == Some(control) {
                self.style.patch(self.hover_style(control))
            } else {
                self.style
            };
            let line = Line::from_spans(vec![Span::styled(self.glyph(control), style)]);
            cx.write_line_with_fallback_style(
                LocalRect::new(i32::from(x), i64::from(area.y), width, 1),
                &line,
                style,
            );
            cx.push_hit(
                HitRegion::new(
                    format!("{id}.action.{}", control.id()),
                    Rect::new(x, area.y, width, 1),
                )
                .role(HitRole::Action)
                .pointer_intent(PointerIntent::Auto),
            );
            x = x.saturating_add(width).saturating_add(gap);
        }
        start
    }

    /// The cluster's caps and separator: each cap a space inside its border glyph.
    #[must_use]
    pub fn group(&self) -> PaneTitleGroup {
        PaneTitleGroup::new(
            format!("{} ", self.glyphs.cap_start),
            " ",
            format!(" {}", self.glyphs.cap_end),
        )
    }

    /// Width of a minimized strip: its padded controls between the pane's two corners.
    #[must_use]
    pub fn strip_width(&self) -> u16 {
        let strip = Self {
            shape: PanelShape::Strip,
            ..*self
        };
        let width = strip
            .list()
            .into_iter()
            .map(|control| strip.label(control).width())
            .sum::<usize>();
        u16::try_from(width).unwrap_or(u16::MAX).saturating_add(2)
    }

    /// The title action of `control`.
    fn action(&self, control: WindowControl) -> PaneTitleAction {
        PaneTitleAction::new(control.id(), self.label(control))
            .hover_style(self.hover_style(control))
    }

    /// `pane` with the painted controls appended as its last title-row actions: one cluster
    /// ([`Self::group`]) on a title row, or individual controls in a strip. Unless the
    /// panel is a strip, the title keeps [`Self::min_title_width`].
    #[must_use]
    pub fn apply<'a>(&self, mut pane: Pane<'a>) -> Pane<'a> {
        let painted = self.painted();
        if self.shape == PanelShape::Strip {
            for control in painted {
                pane = pane.action(self.action(control));
            }
        } else {
            pane = pane.min_title_width(self.min_title);
            if !painted.is_empty() {
                pane = pane.action_group(
                    self.group(),
                    painted.iter().map(|control| self.action(*control)),
                );
            }
        }
        match self
            .hovered
            .filter(|control| self.painted().contains(control))
        {
            Some(control) => pane.hovered_action(Some(control.id())),
            None => pane,
        }
    }

    /// What `position` is on in the title row of `pane` (built with [`Self::apply`]) laid out
    /// at `area` (absolute): a painted control, one of the pane's own actions, or elsewhere on
    /// the row. It hit tests the pane's own title layout, so it agrees with what the pane
    /// paints. `None` off the title row, and on its corners (which a divider may cover).
    #[must_use]
    pub fn target(&self, pane: &Pane<'_>, area: Rect, position: Point) -> Option<TitleTarget> {
        if area.width < 3
            || area.height == 0
            || position.y != area.y
            || position.x <= area.x
            || position.x >= area.right().saturating_sub(1)
        {
            return None;
        }
        let list = self.painted();
        let own = pane.actions().len().saturating_sub(list.len());
        let layout = pane.title_layout(Rect::new(0, 0, area.width, area.height));
        for (index, rect) in layout.actions {
            let absolute = Rect::new(area.x + rect.x, area.y + rect.y, rect.width, rect.height);
            if absolute.contains(position) {
                return Some(
                    index
                        .checked_sub(own)
                        .and_then(|slot| list.get(slot).copied())
                        .map_or(TitleTarget::Action(index), TitleTarget::Control),
                );
            }
        }
        Some(TitleTarget::Title)
    }
}

/// What a press on a pane's title row is on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TitleTarget {
    /// One of the window controls.
    Control(WindowControl),
    /// One of the pane's own title actions (index into them).
    Action(usize),
    /// Elsewhere on the title row, inside the corners.
    Title,
}

/// The content of a panel minimized as `shape`, `None` while it is not minimized.
///
/// For a strip, the panel's `name` down the strip, a grapheme a row after a cell of padding,
/// clipped to the strip by the layout; for a row, nothing (the pane shows only its title row).
#[must_use]
pub fn minimized_content(
    id: impl Into<bmux_tui::component::LayoutId>,
    shape: PanelShape,
    name: &str,
    style: Style,
) -> Option<Column<'static>> {
    match shape {
        PanelShape::Strip => {
            let mut column = Column::new().id(id);
            for grapheme in bmux_unicode_segmentation::graphemes(name) {
                column = column.child(
                    TextBlock::new(Text::from_lines(vec![Line::from_spans(vec![
                        Span::styled(format!(" {grapheme}"), style),
                    ])]))
                    .wrap(TextWrap::None),
                );
            }
            Some(column)
        }
        PanelShape::Row => Some(Column::new().id(id)),
        PanelShape::Normal | PanelShape::Maximized => None,
    }
}
