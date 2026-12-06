//! Content plugin surfaces embed: where it is placed, which embed holds the
//! keyboard, and the terminals plugins drive themselves (fed from their
//! output streams rather than read from the server).
//!
//! The attach loop calls these at three seams: placing embeds when surfaces
//! or the layout change ([`placed_embeds`], [`follow_terminal_outputs`]),
//! showing focus in a layout ([`apply_embed_focus`]), and feeding output
//! that arrived ([`feed_terminal_outputs`]). Input for embedded content goes
//! through `send_attach_bytes_to_focused`, which sends a driven terminal's
//! keys back to its plugin.

use std::collections::BTreeMap;

use bmux_attach_pipeline::{DamageRect, PaneRenderBuffer};
use bmux_client::AttachLayoutState;
use bmux_plugin::ExtensionRect;
use bmux_plugin::layout::resolve_plugin_layout;
use switchy_uuid::Uuid;

use super::runtime::{focused_attach_pane_id, mark_pane_surface_dirty};
use super::state::{AttachDirtySource, AttachViewState};

/// Whether `content` is a terminal a plugin drives, emulated here rather than
/// read from the server.
pub(super) fn is_local_terminal(view_state: &AttachViewState, content: Uuid) -> bool {
    view_state
        .embeds
        .iter()
        .any(|embed| embed.content == content && embed.source == bmux_plugin::EmbedSource::Output)
}

/// Follow the terminal output of the plugins whose terminals are embedded.
pub(super) fn follow_terminal_outputs(view_state: &mut AttachViewState) {
    let owners = view_state
        .embeds
        .iter()
        .filter(|embed| embed.source == bmux_plugin::EmbedSource::Output)
        .map(|embed| embed.owner.clone())
        .collect();
    view_state.terminal_outputs.follow(
        &owners,
        &view_state.presentation_events,
        &view_state.stream_resyncs,
    );
    // A terminal without a grid here (new, or dropped by a resync) is drawn
    // again by its plugin from the whole screen.
    for embed in &view_state.embeds {
        if embed.source != bmux_plugin::EmbedSource::Output
            || view_state.pane_buffers.contains_key(&embed.content)
        {
            continue;
        }
        view_state
            .pane_buffers
            .insert(embed.content, PaneRenderBuffer::default());
        if let Ok(mut pending) = view_state.stream_resyncs.lock() {
            pending.insert(format!(
                "{}/resync",
                bmux_plugin::surface::terminal_output_kind(&embed.owner)
            ));
        }
    }
}

/// Feed the output that arrived for terminals plugins drive into their grids
/// (sized to their embeds when the frame lays the scene out).
pub(super) fn feed_terminal_outputs(view_state: &mut AttachViewState) {
    for frame in view_state.terminal_outputs.take() {
        if !is_local_terminal(view_state, frame.content) {
            continue;
        }
        let buffer = view_state.pane_buffers.entry(frame.content).or_default();
        bmux_attach_pipeline::render::append_pane_output(buffer, &frame.data);
        view_state
            .dirty
            .mark_pane_dirty(frame.content, AttachDirtySource::PaneOutput);
    }
}

/// Where the content plugin surfaces embed shows in `viewport`.
pub(super) fn placed_embeds(
    view_state: &AttachViewState,
    viewport: DamageRect,
) -> Vec<bmux_attach_pipeline::PlacedEmbed> {
    let surfaces = view_state.presentation_surfaces.surface_arcs();
    let embeds = surfaces.iter().any(|surface| {
        surface
            .items
            .iter()
            .any(|item| matches!(item.item, bmux_plugin::RenderLayerItem::Embed(_)))
    });
    if !embeds {
        return Vec::new();
    }
    let Ok(plugin_layout) = resolve_plugin_layout(
        ExtensionRect::new(viewport.x, viewport.y, viewport.w, viewport.h),
        (1, 1),
        &view_state.presentation_layouts.requests(),
    ) else {
        return Vec::new();
    };
    let allocations = plugin_layout
        .allocations
        .into_iter()
        .map(|allocation| (allocation.id, allocation.rect))
        .collect::<BTreeMap<_, _>>();
    let rects = bmux_attach_pipeline::resolve_plugin_surface_rects(
        &surfaces,
        &allocations,
        plugin_layout.remaining,
        viewport,
    );
    bmux_attach_pipeline::place_embeds(&surfaces, &rects, viewport)
}

/// Show the focused interactive embed, if it is still shown, as `layout`'s
/// focused pane; otherwise it loses focus.
pub(super) fn apply_embed_focus(view_state: &mut AttachViewState, layout: &mut AttachLayoutState) {
    let Some(content) = view_state.embed_focus else {
        return;
    };
    let shown = layout.scene.surfaces.iter().any(|surface| {
        surface.visible && surface.accepts_input && surface.pane_id == Some(content)
    }) && view_state
        .embeds
        .iter()
        .any(|embed| embed.interactive && embed.content == content);
    if shown {
        layout.focused_pane_id = content;
        layout.scene.focus =
            bmux_attach_layout_protocol::AttachFocusTarget::Pane { pane_id: content };
        // The terminal cursor is the focused embed's.
        for surface in &mut layout.scene.surfaces {
            surface.cursor_owner = surface.accepts_input && surface.pane_id == Some(content);
        }
    } else {
        view_state.embed_focus = None;
    }
}

/// Focus interactive embedded content: locally, since its pane belongs to no
/// layout the server focuses in.
pub(super) fn focus_attach_embed(view_state: &mut AttachViewState, content: Uuid) {
    let previous_focus = focused_attach_pane_id(view_state);
    view_state.embed_focus = Some(content);
    view_state.mouse.last_focused_pane_id = Some(content);
    let Some(mut layout_state) = view_state.cached_layout_state.take() else {
        return;
    };
    apply_embed_focus(view_state, &mut layout_state);
    for pane in previous_focus.into_iter().chain(std::iter::once(content)) {
        mark_pane_surface_dirty(
            &mut view_state.dirty,
            &layout_state,
            pane,
            AttachDirtySource::FocusChanged,
        );
    }
    view_state.cached_layout_state = Some(layout_state);
}
