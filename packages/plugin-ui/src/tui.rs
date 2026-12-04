//! A `bmux_tui` component in a view: the stock components (lists, scroll
//! views, window controls, menus) and a plugin's own, painted by the runtime.
//!
//! The component is laid out and painted at the size the view gives it, its
//! hit regions become elements the plugin gives handlers, and its selection
//! and semantic metadata are published with the surface, so its text can be
//! copied like any other the view shows.

use bmux_plugin::ExtensionRect;
use bmux_plugin::component_viewport::ComponentViewport;
use bmux_plugin::surface::PluginSurfaceRegion;
use bmux_tui::component::{Component, Constraints, LayoutCx};
use bmux_tui::geometry::{Point, Rect, Size};

use crate::element::Element;

/// `component` painted `width` by `height` cells, as an element placed at the
/// surface's origin (its metadata is in surface cells).
///
/// Each region the component paints is offered to `region`, which returns
/// the element that takes its input (an [`Element::empty`] with handlers,
/// an id and a cursor), or `None` to leave it inert. The element is placed
/// over the region's cells.
pub fn component<Msg: Clone>(
    component: &dyn Component,
    width: u16,
    height: u16,
    mut region: impl FnMut(PluginSurfaceRegion) -> Option<Element<Msg>>,
) -> Element<Msg> {
    let layout = component.layout(
        Constraints::tight(Size::new(width, height)),
        &mut LayoutCx::new(),
    );
    let Some(viewport) =
        ComponentViewport::new(layout, Rect::new(0, 0, width, height), Point::new(0, 0))
    else {
        return Element::empty();
    };
    let painted = viewport.paint(component);
    let full = ExtensionRect::new(0, 0, width, height);
    let mut children = vec![(
        full,
        Element::canvas(bmux_plugin::component_render::buffer_render_ops(
            &painted.buffer,
        ))
        .key("paint"),
    )];
    for (index, hit) in painted.hits.into_iter().enumerate() {
        let rect = hit.rect;
        if let Some(element) = region(hit) {
            children.push((rect, element.key(format!("hit{index}"))));
        }
    }
    Element::place(children).metadata(painted.selection, painted.semantics)
}
