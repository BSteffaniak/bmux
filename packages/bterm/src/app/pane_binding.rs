//! Which live pane a zoom request belongs to.
use bmux_cli::attach::NativeAttachEvent;
use bmux_error::Result;

use crate::pane_zoom::PaneViewBinding;

pub(super) fn live_pane_binding(event: &NativeAttachEvent) -> Result<PaneViewBinding> {
    let NativeAttachEvent::SetPaneZoom { target, .. } = event else {
        bmux_error::bail!("not a pane zoom target");
    };
    PaneViewBinding::new(
        &format!(
            "{}/{}/{}",
            target.identity.epoch, target.identity.attached_id, target.view_id
        ),
        &format!("{}/{}", target.pane_id, target.execution_id),
    )
}

pub(super) fn same_live_pane(previous: &NativeAttachEvent, current: &NativeAttachEvent) -> bool {
    let (
        NativeAttachEvent::SetPaneZoom {
            target: previous, ..
        },
        NativeAttachEvent::SetPaneZoom {
            target: current, ..
        },
    ) = (previous, current)
    else {
        return false;
    };
    previous.identity.epoch == current.identity.epoch
        && previous.identity.attached_id == current.identity.attached_id
        && previous.pane_id == current.pane_id
        && previous.view_id == current.view_id
        && previous.execution_id == current.execution_id
}
