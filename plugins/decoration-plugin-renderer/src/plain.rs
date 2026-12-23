//! Borders around panes whose server has no decoration plugin.
//!
//! Servers reserve a cell around each pane either way; without borders in it,
//! nothing separates two panes or shows which one has the focus.

use std::sync::Arc;

use bmux_attach_layout_protocol::attach_layout_protocol::AttachSurfaceSummary;
use bmux_scene_protocol::scene_protocol::{
    BorderGlyphs, Color, NamedColor, PaintCommand, Style, SurfaceDecoration,
};
use switchy_uuid::Uuid;

use crate::replica::{REPLICA_STATE_KIND, SceneReplica, current};

/// Show the scene of a server without decoration: one border around each pane
/// of `surfaces`, brighter around `focused_pane`.
pub fn publish_plain_scene_on(
    bus: &bmux_plugin::EventBus,
    surfaces: &[AttachSurfaceSummary],
    focused_pane: Option<Uuid>,
) {
    let held = current(bus);
    let surfaces = surfaces
        .iter()
        .filter(|surface| surface.visible && surface.pane_id.is_some())
        .filter(|surface| surface.content_rect != surface.rect)
        .filter(|surface| surface.rect.w >= 2 && surface.rect.h >= 2)
        .map(|surface| {
            let id = surface.surface_id;
            let next = bordered(surface, surface.pane_id == focused_pane);
            // An unchanged surface keeps its pointer, so it is not derived again.
            let shared = held.surfaces.get(&id).filter(|held| ***held == next);
            (id, shared.cloned().unwrap_or_else(|| Arc::new(next)))
        })
        .collect();
    let scene = SceneReplica {
        revision: held.revision + 1,
        surfaces,
        ..SceneReplica::default()
    };
    let _ = bus.publish_state(&REPLICA_STATE_KIND, scene);
}

fn bordered(surface: &AttachSurfaceSummary, focused: bool) -> SurfaceDecoration {
    let name = if focused {
        NamedColor::BrightWhite
    } else {
        NamedColor::White
    };
    SurfaceDecoration {
        surface_id: surface.surface_id,
        rect: surface.rect.clone(),
        content_rect: surface.content_rect.clone(),
        before_content_paint_commands: Vec::new(),
        paint_commands: vec![PaintCommand::BoxBorder {
            rect: surface.rect.clone(),
            z: 0,
            glyphs: BorderGlyphs::Rounded,
            style: Style {
                fg: Some(Color::Named { name }),
                bg: None,
                bold: focused,
                underline: false,
                italic: false,
                reverse: false,
                dim: false,
                blink: false,
                strikethrough: false,
            },
        }],
        interactive_regions: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bmux_scene_protocol::scene_protocol::Rect;

    fn surface(id: u128, x: u16, inset: u16) -> AttachSurfaceSummary {
        AttachSurfaceSummary {
            surface_id: Uuid::from_u128(id),
            pane_id: Some(Uuid::from_u128(id)),
            rect: Rect {
                x,
                y: 0,
                w: 10,
                h: 5,
            },
            content_rect: Rect {
                x: x + inset,
                y: inset,
                w: 10 - 2 * inset,
                h: 5 - 2 * inset,
            },
            visible: true,
        }
    }

    #[test]
    fn panes_get_borders_that_show_the_focus() {
        let bus = bmux_plugin::EventBus::new();
        let (a, b, bare) = (surface(1, 0, 1), surface(2, 10, 1), surface(3, 20, 0));
        let hidden = AttachSurfaceSummary {
            visible: false,
            ..surface(4, 0, 1)
        };
        let panes = [a, b, bare, hidden];
        publish_plain_scene_on(&bus, &panes, Some(Uuid::from_u128(1)));
        let first = current(&bus);
        let bold = |scene: &SceneReplica, id: u128| {
            let commands = &scene.surfaces[&Uuid::from_u128(id)].paint_commands;
            let [PaintCommand::BoxBorder { style, .. }] = commands.as_slice() else {
                panic!("one border: {commands:?}");
            };
            style.bold
        };
        assert_eq!(first.surfaces.len(), 2, "no border without room or in view");
        assert!(bold(&first, 1) && !bold(&first, 2));

        publish_plain_scene_on(&bus, &panes, Some(Uuid::from_u128(2)));
        let second = current(&bus);
        assert!(second.revision > first.revision);
        assert!(!bold(&second, 1) && bold(&second, 2));

        publish_plain_scene_on(&bus, &panes[..2], Some(Uuid::from_u128(2)));
        let id = Uuid::from_u128(1);
        assert!(Arc::ptr_eq(
            &second.surfaces[&id],
            &current(&bus).surfaces[&id]
        ));
    }
}
