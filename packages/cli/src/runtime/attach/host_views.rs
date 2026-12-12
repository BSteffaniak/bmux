//! The attach client's own views, shown above every plugin layer and published
//! through the plugin UI runtime like any plugin's: the compositor stacks,
//! clips, damages and repaints them as it does every published surface, and
//! only what changed is published.
//!
//! - Help is a [`PluginUi`] ([`HelpView`]) mounted on the client's
//!   presentation resources. It owns its state and takes its keys and wheel
//!   through the runtime, as any focused plugin UI does.
//! - Views the client paints itself are [`Overlay`]s, modal layers of one
//!   runtime view keyed by name: the prompt, whose text editing reads
//!   lossless terminal key events the runtime's key names do not carry.
//!
//! Every host view is framed by extension chrome (a theme's overlay border)
//! and traced by name: [`host_view`] names the view a surface id belongs to.

use std::collections::BTreeMap;

use bmux_attach_pipeline::render::published_layers::local_op;
use bmux_plugin::surface::{
    PluginSurfaceId, PluginSurfacePublishError, PluginSurfaceRegionId, PluginSurfaceRegistry,
    PluginSurfaceTarget,
};
use bmux_plugin::{AttachPresentationResources, ExtensionRect, RenderOp};
use bmux_plugin_ui::{
    Effects, Element, Layer, Length, Mount, MountedUi, PluginUi, UiHandle, UiRuntime, ViewCx,
};
use bmux_presentation_scene::scene::{Anchor, Insets, OverlayArea};
use bmux_tui::component::{Component, Constraints, LayoutCx, LayoutNode};
use bmux_tui::paint::PaintCx;
use bmux_tui_components::theme::ComponentTheme;
use switchy_uuid::Uuid;

use super::input::TerminalGeometry;

/// The host views' publisher in the presentation registry.
pub const OWNER: &str = "bmux.attach";
/// The help view.
pub const HELP: &str = "help";
/// The prompt.
pub const PROMPT: &str = "prompt";
/// Every host view, bottom to top.
const VIEWS: [&str; 2] = [HELP, PROMPT];
/// Above every plugin layer.
const LAYER: i16 = i16::MAX;

/// The retained surface id of the host view `name`.
#[must_use]
pub fn surface_id(name: &str) -> Uuid {
    PluginSurfaceId::keyed(OWNER, name).retained_id
}

/// The host view a retained surface shows, if it is one.
#[must_use]
pub fn host_view(id: Uuid) -> Option<&'static str> {
    VIEWS.into_iter().find(|name| surface_id(name) == id)
}

/// Where a host view stacks among host views.
fn order(name: &str) -> i32 {
    VIEWS
        .iter()
        .position(|view| *view == name)
        .map_or(i32::MAX, |index| i32::try_from(index).unwrap_or(i32::MAX))
}

/// `child` as the modal layer `name` at exactly `rect`, above every plugin layer.
fn host_layer<Msg>(name: &str, rect: ExtensionRect, child: Element<Msg>) -> Element<Msg> {
    Element::layer(
        Layer::anchored(name, Anchor::TopLeft)
            .area(OverlayArea::Viewport)
            .margin(Insets {
                top: rect.y,
                left: rect.x,
                ..Insets::default()
            })
            .size(rect.w, rect.h)
            .layer(LAYER)
            .z(order(name))
            .modal(true),
        child
            .width(Length::Cells(rect.w))
            .height(Length::Cells(rect.h)),
    )
}

// ── Views the client paints ─────────────────────────────────────────────────

/// A view the client paints: where it is and what it paints (absolute ops).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Overlay {
    pub rect: ExtensionRect,
    pub ops: Vec<RenderOp>,
}

#[derive(Default)]
struct Overlays {
    shown: BTreeMap<String, Overlay>,
}

impl PluginUi for Overlays {
    type Msg = ();

    fn view(&self, _cx: &ViewCx) -> Element<()> {
        Element::stack(
            self.shown
                .iter()
                .map(|(name, overlay)| {
                    let ops = overlay
                        .ops
                        .iter()
                        .map(|op| local_op(op.clone(), overlay.rect.x, overlay.rect.y))
                        .collect();
                    host_layer(name, overlay.rect, Element::canvas(ops))
                })
                .collect(),
        )
    }

    fn update(&mut self, (): (), fx: &mut Effects) {
        fx.unchanged();
    }
}

// ── Help ────────────────────────────────────────────────────────────────────

/// What help shows and where it is.
#[derive(Clone, Default)]
pub struct HelpView {
    open: bool,
    lines: Vec<String>,
    scroll: usize,
    geometry: Option<TerminalGeometry>,
    theme: ComponentTheme,
}

#[derive(Clone, Copy)]
pub enum HelpMsg {
    Scroll(isize),
    Page(isize),
    Top,
    Bottom,
    Close,
}

impl HelpView {
    fn visible_rows(&self) -> usize {
        self.geometry.map_or(1, |geometry| {
            super::runtime::help_overlay_visible_rows(&self.lines, geometry)
        })
    }

    fn rect(&self) -> Option<ExtensionRect> {
        let surface = super::runtime::help_overlay_surface(&self.lines, self.geometry?)?;
        Some(ExtensionRect::new(
            surface.rect.x,
            surface.rect.y,
            surface.rect.w,
            surface.rect.h,
        ))
    }

    fn key(key: &str) -> Option<HelpMsg> {
        Some(match key {
            "esc" | "enter" | "q" | "?" => HelpMsg::Close,
            "up" | "k" => HelpMsg::Scroll(-1),
            "down" | "j" => HelpMsg::Scroll(1),
            "pageup" => HelpMsg::Page(-1),
            "pagedown" => HelpMsg::Page(1),
            "home" | "g" => HelpMsg::Top,
            "end" | "G" => HelpMsg::Bottom,
            _ => return None,
        })
    }
}

impl PluginUi for HelpView {
    type Msg = HelpMsg;

    fn view(&self, _cx: &ViewCx) -> Element<HelpMsg> {
        let Some(rect) = self.rect().filter(|_| self.open) else {
            return Element::empty();
        };
        let content = HelpContent {
            lines: &self.lines,
            scroll: self.scroll,
            theme: &self.theme,
        };
        host_layer(
            HELP,
            rect,
            Element::stack(vec![
                bmux_plugin_ui::tui::component(&content, rect.w, rect.h, |_| None),
                // The whole view takes the keyboard and the wheel.
                Element::empty()
                    .id(HELP)
                    .focusable()
                    .on_key(Self::key)
                    .on_scroll(|delta| HelpMsg::Scroll(isize::from(delta))),
            ]),
        )
    }

    fn update(&mut self, msg: HelpMsg, _fx: &mut Effects) {
        let visible = self.visible_rows();
        let total = self.lines.len();
        let scroll = |current, delta| {
            super::runtime::adjust_help_overlay_scroll(current, delta, total, visible)
        };
        match msg {
            HelpMsg::Scroll(delta) => self.scroll = scroll(self.scroll, delta),
            HelpMsg::Page(pages) => {
                self.scroll = scroll(self.scroll, pages * visible.cast_signed());
            }
            HelpMsg::Top => self.scroll = 0,
            HelpMsg::Bottom => self.scroll = total.saturating_sub(visible),
            HelpMsg::Close => {
                self.open = false;
                self.scroll = 0;
            }
        }
    }
}

/// Help's painted content, as a `bmux_tui` component.
struct HelpContent<'a> {
    lines: &'a [String],
    scroll: usize,
    theme: &'a ComponentTheme,
}

impl Component for HelpContent<'_> {
    fn layout(&self, constraints: Constraints, cx: &mut LayoutCx) -> LayoutNode {
        cx.record_measurement();
        LayoutNode::leaf(
            bmux_tui::component::LayoutId::new("attach.help"),
            constraints.constrain(bmux_tui::component::LogicalSize::new(u64::MAX, u64::MAX)),
        )
    }

    fn paint(&self, layout: &LayoutNode, cx: &mut PaintCx<'_, '_>) {
        let width = u16::try_from(layout.size.width).unwrap_or(u16::MAX);
        let height = u16::try_from(layout.size.height).unwrap_or(u16::MAX);
        super::runtime::paint_help(
            cx,
            bmux_tui::geometry::Rect::new(0, 0, width, height),
            self.lines,
            self.scroll,
            self.theme,
        );
    }
}

// ── The views ───────────────────────────────────────────────────────────────

/// The attach client's own views.
pub struct HostViews {
    overlays: UiRuntime<Overlays>,
    help: Option<MountedUi<HelpView>>,
    /// Help opened and waits for its region to take the keyboard.
    help_focus_pending: bool,
}

impl Default for HostViews {
    fn default() -> Self {
        Self {
            overlays: UiRuntime::new(
                Overlays::default(),
                Mount::new(
                    OWNER,
                    "overlays",
                    PluginSurfaceTarget::Explicit(ExtensionRect::new(0, 0, 0, 0)),
                ),
            ),
            help: None,
            help_focus_pending: false,
        }
    }
}

impl HostViews {
    /// Show the painted view `name` (none: hide it) in `registry`. Returns
    /// whether anything was published.
    ///
    /// # Errors
    ///
    /// The registry rejected the publication.
    pub fn show(
        &mut self,
        name: &str,
        overlay: Option<Overlay>,
        registry: &PluginSurfaceRegistry,
    ) -> Result<bool, PluginSurfacePublishError> {
        let publication = self.overlays.with_app_if(|overlays| {
            let shown = overlays.shown.get(name);
            if shown == overlay.as_ref() {
                return false;
            }
            match overlay {
                Some(overlay) => overlays.shown.insert(name.to_owned(), overlay),
                None => overlays.shown.remove(name),
            };
            true
        });
        if publication.is_empty() {
            return Ok(false);
        }
        registry.apply(OWNER, publication)?;
        Ok(true)
    }

    fn help(&self) -> Option<UiHandle<HelpView>> {
        self.help.as_ref().map(MountedUi::handle)
    }

    /// Whether help is open.
    #[must_use]
    pub fn help_open(&self) -> bool {
        self.help()
            .and_then(|help| help.read(|view| view.open))
            .unwrap_or(false)
    }

    /// Help's scroll position.
    #[must_use]
    #[cfg(any(test, feature = "bundled-plugin-playbook"))]
    pub fn help_scroll(&self) -> usize {
        self.help()
            .and_then(|help| help.read(|view| view.scroll))
            .unwrap_or(0)
    }

    /// Open or close help, mounting it on `resources` the first time.
    pub fn set_help_open(&mut self, open: bool, resources: &AttachPresentationResources) {
        if self.help.is_none() {
            if !open {
                return;
            }
            self.help = Some(MountedUi::mount(
                &resources.scope(),
                HelpView::default(),
                Mount::new(
                    OWNER,
                    "help-root",
                    PluginSurfaceTarget::Explicit(ExtensionRect::new(0, 0, 0, 0)),
                ),
                None,
            ));
        }
        if let Some(help) = self.help() {
            help.update(|view| {
                view.open = open;
                view.scroll = 0;
            });
        }
        self.help_focus_pending = open;
    }

    /// Keep help current with what it shows and where.
    pub fn sync_help(&self, lines: &[String], geometry: TerminalGeometry, theme: &ComponentTheme) {
        if let Some(help) = self.help() {
            help.update_if(|view| {
                let changed =
                    view.lines != lines || view.geometry != Some(geometry) || view.theme != *theme;
                if changed {
                    lines.clone_into(&mut view.lines);
                    view.geometry = Some(geometry);
                    view.theme = *theme;
                    let visible = view.visible_rows();
                    view.scroll = view.scroll.min(view.lines.len().saturating_sub(visible));
                }
                changed
            });
        }
    }

    /// The region that takes the keyboard while help is open and has not yet.
    #[must_use]
    pub fn pending_help_focus(&self) -> Option<PluginSurfaceRegionId> {
        self.help_focus_pending.then(|| PluginSurfaceRegionId {
            owner_plugin_id: OWNER.to_owned(),
            surface_local_id: HELP.to_owned(),
            region_local_id: HELP.to_owned(),
        })
    }

    /// Help's region took the keyboard.
    pub const fn help_focused(&mut self) {
        self.help_focus_pending = false;
    }

    #[cfg(any(test, feature = "bundled-plugin-playbook"))]
    /// Run `key` (a key name) through help as its focused region would:
    /// whether help took it.
    pub fn help_key(&self, key: &str) -> bool {
        match (self.help(), HelpView::key(key)) {
            (Some(help), Some(msg)) if self.help_open() => {
                let _ = help.input(msg);
                true
            }
            _ => false,
        }
    }
}
