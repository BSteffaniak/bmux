//! What the user does to dialogs and popovers, and what buttons do to them (HTML §4.11.4,
//! §6.12). (What scripts ask for, the script platform does with the same parts of the page.)

use super::{Hosted, fire_plain, set_focus};
use crate::controls;
use crate::models::{CellPoint, DomEvent, EventDetail, NodeId, TopLayerKind};
use crate::seams::Page;

fn fire_toggle(hosted: &mut Hosted, kind: &str, node: NodeId, opens: bool) -> bool {
    hosted.fire(&DomEvent {
        kind: kind.to_string(),
        target: node,
        bubbles: false,
        cancelable: opens && kind == "beforetoggle",
        detail: EventDetail::Toggle { opens },
    })
}

/// Fire `toggle` at what opened or closed.
pub(super) fn toggled(hosted: &mut Hosted, node: NodeId, opens: bool) {
    fire_toggle(hosted, "toggle", node, opens);
}

fn shown_as(hosted: &Hosted, node: NodeId) -> Option<TopLayerKind> {
    let shown = hosted.page.borrow().top_layer();
    (shown.iter()).find_map(|&(shown, kind)| (shown == node).then_some(kind))
}

fn is_open_dialog(page: &dyn Page, node: NodeId) -> bool {
    page.tag_name(node).as_deref() == Some("dialog") && page.attribute(node, "open").is_some()
}

/// Put `node` over the page, with the focus where it belongs.
fn enter(hosted: &mut Hosted, node: NodeId, kind: TopLayerKind, from: Option<NodeId>) {
    let focused = hosted.focus;
    let inside = {
        let mut page = hosted.page.borrow_mut();
        page.enter_top_layer(node, kind, from, focused);
        page.top_layer_focus(node)
    };
    if let Some(inside) = inside.or_else(|| (kind == TopLayerKind::Modal).then_some(node)) {
        set_focus(hosted, Some(inside));
    }
}

/// Take `node` out of the top layer. The focus goes back to where it was, if it is in `node`
/// or `always`.
fn leave(hosted: &mut Hosted, node: NodeId, refocus: bool, always: bool) {
    let before = hosted.page.borrow_mut().leave_top_layer(node);
    let inside = || {
        let page = hosted.page.borrow();
        std::iter::successors(hosted.focus, |&at| page.parent(at)).any(|at| at == node)
    };
    if let Some(before) = before
        && refocus
        && (always || inside())
    {
        set_focus(hosted, before);
    }
}

fn show_popover(hosted: &mut Hosted, node: NodeId, from: NodeId) {
    if shown_as(hosted, node).is_some()
        || !fire_toggle(hosted, "beforetoggle", node, true)
        || shown_as(hosted, node).is_some()
    {
        return;
    }
    let Some(kind) = hosted.page.borrow().popover_kind(node) else {
        return;
    };
    if kind != TopLayerKind::Manual {
        let others = (hosted.page.borrow()).popovers_to_close(Some(node), Some(from));
        for other in others {
            hide_popover(hosted, other, false);
        }
    }
    enter(hosted, node, kind, Some(from));
    toggled(hosted, node, true);
}

fn hide_popover(hosted: &mut Hosted, node: NodeId, refocus: bool) {
    if shown_as(hosted, node).is_none_or(|kind| kind == TopLayerKind::Modal) {
        return;
    }
    let over = hosted.page.borrow().popovers_over(node);
    for other in over {
        hide_popover(hosted, other, false);
    }
    fire_toggle(hosted, "beforetoggle", node, false);
    leave(hosted, node, refocus, false);
    toggled(hosted, node, false);
}

fn show_modal(hosted: &mut Hosted, dialog: NodeId, from: NodeId) {
    if hosted.page.borrow().attribute(dialog, "open").is_some()
        || !fire_toggle(hosted, "beforetoggle", dialog, true)
    {
        return;
    }
    let others = (hosted.page.borrow()).popovers_to_close(Some(dialog), Some(from));
    for other in others {
        hide_popover(hosted, other, false);
    }
    if hosted
        .page
        .borrow_mut()
        .set_attribute(dialog, "open", "")
        .is_ok()
    {
        enter(hosted, dialog, TopLayerKind::Modal, Some(from));
        toggled(hosted, dialog, true);
    }
}

fn close_dialog(hosted: &mut Hosted, dialog: NodeId, value: Option<&str>) {
    if !is_open_dialog(&*hosted.page.borrow(), dialog) {
        return;
    }
    fire_toggle(hosted, "beforetoggle", dialog, false);
    {
        let mut page = hosted.page.borrow_mut();
        let _ = page.remove_attribute(dialog, "open");
        if let Some(value) = value {
            page.set_dialog_value(dialog, value);
        }
    }
    leave(hosted, dialog, true, true);
    toggled(hosted, dialog, false);
    fire_plain(hosted, "close", dialog, false, false);
}

/// Close a dialog unless the page cancels it.
fn request_close(hosted: &mut Hosted, dialog: NodeId, value: Option<&str>) {
    if is_open_dialog(&*hosted.page.borrow(), dialog)
        && fire_plain(hosted, "cancel", dialog, false, true)
    {
        close_dialog(hosted, dialog, value);
    }
}

/// What `button` does to the popover or dialog it names.
pub(super) fn button(hosted: &mut Hosted, button: NodeId) {
    let (command, target, popover, action) = {
        let page = hosted.page.borrow();
        let named = |name: &str| {
            let id = page.attribute(button, name)?;
            page.element_by_id(&id)
        };
        let is_button = page.tag_name(button).as_deref() == Some("button");
        let text = |name: &str| page.attribute(button, name).unwrap_or_default();
        (
            text("command"),
            is_button.then(|| named("commandfor")).flatten(),
            named("popovertarget").filter(|&node| page.popover_kind(node).is_some()),
            text("popovertargetaction").to_ascii_lowercase(),
        )
    };
    if let Some(target) = target {
        run_command(hosted, button, &command, target);
    } else if let Some(popover) = popover {
        let shown = shown_as(hosted, popover).is_some();
        if shown && action != "show" {
            hide_popover(hosted, popover, true);
        } else if !shown && action != "hide" {
            show_popover(hosted, popover, button);
        }
    }
}

fn run_command(hosted: &mut Hosted, button: NodeId, command: &str, target: NodeId) {
    let name = command.to_ascii_lowercase();
    let (is_popover, is_dialog) = {
        let page = hosted.page.borrow();
        let is_dialog = page.tag_name(target).as_deref() == Some("dialog");
        (page.popover_kind(target).is_some(), is_dialog)
    };
    let known = match name.as_str() {
        "toggle-popover" | "show-popover" | "hide-popover" => is_popover,
        "show-modal" | "close" | "request-close" => is_dialog,
        // (A command of the page's own.)
        _ => name.starts_with("--"),
    };
    let event = DomEvent {
        kind: "command".to_string(),
        target,
        bubbles: false,
        cancelable: true,
        detail: EventDetail::Command {
            command: command.to_string(),
            source: button,
        },
    };
    if !known || !hosted.fire(&event) {
        return;
    }
    let value = hosted.page.borrow().attribute(button, "value");
    let shown = shown_as(hosted, target).is_some();
    match name.as_str() {
        "show-popover" => show_popover(hosted, target, button),
        "toggle-popover" if !shown => show_popover(hosted, target, button),
        "hide-popover" | "toggle-popover" => hide_popover(hosted, target, true),
        "show-modal" => show_modal(hosted, target, button),
        "close" => close_dialog(hosted, target, value.as_deref()),
        "request-close" => request_close(hosted, target, value.as_deref()),
        _ => {}
    }
}

/// Submit a form whose method is `dialog`: the dialog it is in closes, with the value of the
/// button.
pub(super) fn submit(hosted: &mut Hosted, form: NodeId, submitter: Option<NodeId>) {
    let (dialog, value) = {
        let page = hosted.page.borrow();
        let dialog = std::iter::successors(Some(form), |&at| page.parent(at))
            .find(|&at| page.tag_name(at).as_deref() == Some("dialog"));
        (
            dialog,
            submitter.and_then(|node| page.attribute(node, "value")),
        )
    };
    if let Some(dialog) = dialog {
        close_dialog(hosted, dialog, value.as_deref());
    }
}

/// Escape closes what is on top, if that closes so.
pub(super) fn escape(hosted: &mut Hosted) {
    let top = hosted.page.borrow().top_layer();
    let Some(&(node, kind)) = (top.iter().rev()).find(|(_, kind)| *kind != TopLayerKind::Manual)
    else {
        return;
    };
    if kind != TopLayerKind::Modal {
        hide_popover(hosted, node, true);
    } else if closed_by(hosted, node).as_deref() != Some("none") {
        request_close(hosted, node, None);
    }
}

fn closed_by(hosted: &Hosted, dialog: NodeId) -> Option<String> {
    (hosted.page.borrow())
        .attribute(dialog, "closedby")
        .map(|value| value.to_ascii_lowercase())
}

/// A click at `node` (or nothing) closes the popovers it is not in, and a dialog it is not in
/// that says so.
pub(super) fn dismiss(hosted: &mut Hosted, node: Option<NodeId>, point: CellPoint) {
    let top = hosted.page.borrow().top_layer();
    if top.is_empty() {
        return;
    }
    let (popovers, outside) = {
        let page = hosted.page.borrow();
        let ancestors: Vec<NodeId> = std::iter::successors(node, |&at| page.parent(at)).collect();
        // A popover stays for the button that toggles it: that closes it.
        let own = (ancestors.iter()).find_map(|&at| {
            matches!(page.tag_name(at).as_deref(), Some("button" | "input"))
                .then(|| {
                    page.attribute(at, "popovertarget")
                        .or_else(|| page.attribute(at, "commandfor"))
                })
                .flatten()
                .filter(|_| !controls::is_disabled(&*page, at))
                .and_then(|id| page.element_by_id(&id))
        });
        // (At the dialog itself may be at what is behind it.)
        let outside = (top.iter().rev())
            .find(|(_, kind)| *kind == TopLayerKind::Modal)
            .map(|&(dialog, _)| dialog)
            .filter(|&dialog| {
                !ancestors.contains(&dialog)
                    || node == Some(dialog)
                        && !page
                            .node_rect(dialog)
                            .is_some_and(|rect| rect.contains(point))
            });
        (page.popovers_to_close(own, node), outside)
    };
    let closed = !popovers.is_empty();
    for popover in popovers {
        hide_popover(hosted, popover, false);
    }
    if let Some(dialog) = outside
        && !closed
        && closed_by(hosted, dialog).as_deref() == Some("any")
    {
        request_close(hosted, dialog, None);
    }
}
