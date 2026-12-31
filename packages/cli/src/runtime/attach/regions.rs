//! Where the programs' contents lie in a frame, for a window that draws over them.

use bmux_attach_pipeline::DamageRect;
use bmux_frontend_runtime::presentation::FrameRegion;
use bmux_tui::geometry::Rect;

use super::state::AttachViewState;

/// A region more broken up than this is described by its first parts.
const MAX_PARTS: usize = 64;

const fn rect(area: DamageRect) -> Rect {
    Rect::new(area.x, area.y, area.w, area.h)
}

/// Has the next frame's delivery say where contents lie, if anybody takes it.
pub(super) fn refresh(view: &mut AttachViewState) {
    if !wanted(view) {
        return;
    }
    let regions = frame_regions(view);
    if let Some(publisher) = &mut view.observer
        && *publisher.regions != *regions
    {
        publisher.regions = regions.into();
    }
}

/// Whether the last delivery's regions still hold. Output that changes no cell does not count.
pub(super) fn unchanged(view: &AttachViewState) -> bool {
    !wanted(view)
        || view.observer.as_ref().is_none_or(|publisher| {
            let now = frame_regions(view);
            publisher.regions.len() == now.len()
                && publisher.regions.iter().zip(now).all(|(then, now)| {
                    *then
                        == FrameRegion {
                            output: then.output,
                            ..now
                        }
                })
        })
}

fn wanted(view: &AttachViewState) -> bool {
    view.observer
        .as_ref()
        .is_some_and(super::observer::AttachObserverPublisher::delivers_prepared)
}

fn frame_regions(view: &AttachViewState) -> Vec<FrameRegion> {
    let Some(layout) = &view.cached_layout_state else {
        return Vec::new();
    };
    let graph = &view.retained_compositor;
    graph
        .ordered_surfaces()
        .into_iter()
        .filter_map(|retained| {
            let surface = layout.scene.surfaces.iter().find(|surface| {
                surface.id == retained.id && surface.visible && surface.pane_id.is_some()
            })?;
            let id = surface.pane_id?;
            let content = DamageRect::new(
                surface.content_rect.x,
                surface.content_rect.y,
                surface.content_rect.w,
                surface.content_rect.h,
            );
            Some(FrameRegion {
                id,
                name: layout
                    .panes
                    .iter()
                    .find(|pane| pane.id == id)
                    .and_then(|pane| pane.name.clone()),
                rect: rect(content),
                visible: graph
                    .uncovered(retained.id, content, MAX_PARTS)
                    .into_iter()
                    .map(rect)
                    .collect(),
                focused: layout.focused_pane_id == id,
                selection: selection(view, id, rect(content)),
                output: view.pane_buffers.get(&id).map_or(0, output),
            })
        })
        .collect()
}

/// Grows with every output of the pane's program: frames move the replica, chunks and snapshots
/// the place in the stream.
fn output(buffer: &bmux_attach_pipeline::PaneRenderBuffer) -> u64 {
    buffer
        .expected_stream_start
        .unwrap_or_default()
        .wrapping_add(buffer.replica.epoch)
}

/// The cells selected in a region: one run in each row.
fn selection(view: &AttachViewState, id: switchy_uuid::Uuid, content: Rect) -> Vec<Rect> {
    let (Some(scrollback), Some(buffer)) = (view.scrollback_for(id), view.pane_buffers.get(&id))
    else {
        return Vec::new();
    };
    let Some((start, end)) = buffer.scrollback_selection_bounds(&scrollback) else {
        return Vec::new();
    };
    let base = buffer.scrollback_viewport_base(Some(&scrollback));
    let column = |column: usize| u16::try_from(column).unwrap_or(u16::MAX).min(content.width);
    (0..content.height)
        .filter_map(|row| {
            let line = base.line_for_viewport_row(usize::from(row));
            if line < start.line || line > end.line {
                return None;
            }
            let left = if line == start.line {
                column(start.col)
            } else {
                0
            };
            let right = if line == end.line {
                column(end.col.saturating_add(1))
            } else {
                content.width
            };
            (right > left).then(|| Rect::new(content.x + left, content.y + row, right - left, 1))
        })
        .collect()
}
