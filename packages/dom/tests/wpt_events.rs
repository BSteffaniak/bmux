//! A curated subset of web-platform-tests `dom/events/` and `shadow-dom/` translated to Rust.
//!
//! Each test names the WPT file it comes from (BSD-3-Clause, see `tests/WPT-LICENSE.md`).
//! Listener bodies are Rust closures run by the `Scripted` host.

mod support {
    pub mod wpt;
}

use bmux_dom::events::{EventPhase, MouseEventData};
use bmux_dom::{
    AttachShadowInit, DomError, Event, EventInit, EventTarget, ListenerOptions, ShadowRootMode,
    SlotAssignmentMode, dispatch, dispatch_event,
};
use support::wpt::{BUBBLE, CAPTURE, Scripted, body, by_id, el, node, page};

fn bubbling() -> EventInit {
    EventInit {
        bubbles: true,
        cancelable: true,
        composed: false,
    }
}

// ----- Event-constructors.html / Event-initEvent.html --------------------------------------

#[test]
fn event_defaults_and_init_event() {
    let event = Event::new("x", EventInit::default());
    assert_eq!(event.event_type, "x");
    assert!(!event.bubbles && !event.cancelable && !event.composed && !event.is_trusted);
    assert_eq!(event.event_phase(), EventPhase::None);
    assert_eq!(event.target(), None);
    assert!(!event.default_prevented());
    assert!(event.return_value());
    let mut created = Event::uninitialized(bmux_dom::EventData::Plain);
    let mut dom = page("<body>");
    let mut host = Scripted::default();
    let b = body(&dom);
    assert_eq!(
        dispatch_event(&mut dom, &mut host, node(b), &mut created),
        Err(DomError::InvalidState)
    );
    created.init_event("y", true, true);
    assert_eq!(
        dispatch_event(&mut dom, &mut host, node(b), &mut created),
        Ok(true)
    );
}

// ----- Event-dispatch-order.html / Event-dispatch-order-at-target.html --------------------

#[test]
fn dispatch_order_capture_then_target_then_bubble() {
    let mut dom = page("<body><div id=p><span id=c></span></div>");
    let (p, c) = (by_id(&dom, "p"), by_id(&dom, "c"));
    let mut host = Scripted::default();
    host.logger(&mut dom, node(p), "x", BUBBLE, "p-bubble");
    host.logger(&mut dom, node(p), "x", CAPTURE, "p-capture");
    host.logger(&mut dom, node(c), "x", BUBBLE, "c-bubble");
    host.logger(&mut dom, node(c), "x", CAPTURE, "c-capture");
    let mut event = Event::new("x", bubbling());
    dispatch(&mut dom, &mut host, node(c), &mut event);
    assert_eq!(
        host.entries(),
        vec!["p-capture", "c-capture", "c-bubble", "p-bubble"]
    );
}

#[test]
fn dispatch_reaches_window_and_document() {
    let mut dom = page("<body>");
    let b = body(&dom);
    let doc = dom.document();
    let mut host = Scripted::default();
    host.logger(
        &mut dom,
        EventTarget::Window,
        "x",
        CAPTURE,
        "window-capture",
    );
    host.logger(&mut dom, node(doc), "x", BUBBLE, "document");
    host.logger(&mut dom, EventTarget::Window, "x", BUBBLE, "window-bubble");
    let mut event = Event::new("x", bubbling());
    dispatch(&mut dom, &mut host, node(b), &mut event);
    assert_eq!(
        host.entries(),
        vec!["window-capture", "document", "window-bubble"]
    );
    // A load event does not reach the window from the document.
    host.log.borrow_mut().clear();
    host.logger(&mut dom, node(doc), "load", BUBBLE, "doc-load");
    host.logger(&mut dom, EventTarget::Window, "load", BUBBLE, "win-load");
    let mut load = Event::new("load", bubbling());
    dispatch(&mut dom, &mut host, node(b), &mut load);
    assert_eq!(host.entries(), vec!["doc-load"]);
}

// ----- Event-dispatch-bubbles-false.html ----------------------------------------------------

#[test]
fn non_bubbling_event_still_captures() {
    let mut dom = page("<body><div id=p><span id=c></span></div>");
    let (p, c) = (by_id(&dom, "p"), by_id(&dom, "c"));
    let mut host = Scripted::default();
    host.logger(&mut dom, node(p), "x", CAPTURE, "p-capture");
    host.logger(&mut dom, node(p), "x", BUBBLE, "p-bubble");
    host.logger(&mut dom, node(c), "x", BUBBLE, "c");
    let mut event = Event::new("x", EventInit::default());
    dispatch(&mut dom, &mut host, node(c), &mut event);
    assert_eq!(host.entries(), vec!["p-capture", "c"]);
}

// ----- Event-dispatch-handlers-changed.html -------------------------------------------------

#[test]
fn listeners_added_during_dispatch_do_not_run_removed_ones_do_not_either() {
    let mut dom = page("<body><div id=t></div>");
    let t = by_id(&dom, "t");
    let mut host = Scripted::default();
    let log = host.log.clone();
    let late = host.callback(move |_, _, _| log.borrow_mut().push("late".into()));
    let log = host.log.clone();
    let removed = host.callback(move |_, _, _| log.borrow_mut().push("removed".into()));
    let log = host.log.clone();
    host.listen(&mut dom, node(t), "x", BUBBLE, move |dom, _, _| {
        log.borrow_mut().push("first".into());
        dom.add_event_listener(node(t), "x", late, BUBBLE);
        dom.remove_event_listener(node(t), "x", removed, false);
    });
    dom.add_event_listener(node(t), "x", removed, BUBBLE);
    let mut event = Event::new("x", EventInit::default());
    dispatch(&mut dom, &mut host, node(t), &mut event);
    assert_eq!(host.entries(), vec!["first"]);
    host.log.borrow_mut().clear();
    let mut event = Event::new("x", EventInit::default());
    dispatch(&mut dom, &mut host, node(t), &mut event);
    assert_eq!(host.entries(), vec!["first", "late"]);
}

// ----- Event-dispatch-target-moved.html / -target-removed.html -----------------------------

#[test]
fn path_is_fixed_before_listeners_run() {
    let mut dom =
        page("<body><div id=a><div id=b><span id=t></span></div></div><div id=other></div>");
    let (a, b, t, other) = (
        by_id(&dom, "a"),
        by_id(&dom, "b"),
        by_id(&dom, "t"),
        by_id(&dom, "other"),
    );
    let mut host = Scripted::default();
    host.listen(&mut dom, node(t), "x", BUBBLE, move |dom, _, _| {
        dom.append_child(other, t).unwrap();
        dom.remove(b);
    });
    host.logger(&mut dom, node(b), "x", BUBBLE, "b");
    host.logger(&mut dom, node(a), "x", BUBBLE, "a");
    host.logger(&mut dom, node(other), "x", BUBBLE, "other");
    let mut event = Event::new("x", bubbling());
    dispatch(&mut dom, &mut host, node(t), &mut event);
    assert_eq!(host.entries(), vec!["b", "a"]);
}

// ----- Event-dispatch-detached-click.html / Event-dispatch-other-document.html ------------

#[test]
fn dispatch_on_detached_and_foreign_nodes() {
    let mut dom = page("<body>");
    let detached = el(&mut dom, "div");
    let child = el(&mut dom, "span");
    dom.append_child(detached, child).unwrap();
    let mut host = Scripted::default();
    host.logger(&mut dom, node(detached), "x", BUBBLE, "parent");
    host.logger(&mut dom, EventTarget::Window, "x", BUBBLE, "window");
    let mut event = Event::new("x", bubbling());
    dispatch(&mut dom, &mut host, node(child), &mut event);
    assert_eq!(host.entries(), vec!["parent"]);
    let other = dom.create_html_document(None);
    let other_body = dom.body(other).unwrap();
    host.log.borrow_mut().clear();
    host.logger(&mut dom, node(other), "x", BUBBLE, "other-doc");
    let mut event = Event::new("x", bubbling());
    dispatch(&mut dom, &mut host, node(other_body), &mut event);
    assert_eq!(
        host.entries(),
        vec!["other-doc"],
        "no window for documents without one"
    );
}

// ----- Event-stopPropagation*.html / Event-stopImmediatePropagation.html / cancelBubble ----

#[test]
fn stop_propagation_variants() {
    let mut dom = page("<body><div id=p><span id=c></span></div>");
    let (p, c) = (by_id(&dom, "p"), by_id(&dom, "c"));
    let mut host = Scripted::default();
    host.listen(&mut dom, node(p), "x", CAPTURE, |_, _, e| {
        e.stop_propagation()
    });
    host.logger(&mut dom, node(c), "x", BUBBLE, "target");
    let mut event = Event::new("x", bubbling());
    dispatch(&mut dom, &mut host, node(c), &mut event);
    assert!(host.entries().is_empty(), "stopped in capture");
    // The flags reset after dispatch, so redispatching works.
    assert!(!event.cancel_bubble());
    let mut host = Scripted::default();
    host.listen(&mut dom, node(c), "y", BUBBLE, |_, _, e| {
        e.stop_immediate_propagation()
    });
    host.logger(&mut dom, node(c), "y", BUBBLE, "same-target");
    host.logger(&mut dom, node(p), "y", BUBBLE, "parent");
    let mut event = Event::new("y", bubbling());
    dispatch(&mut dom, &mut host, node(c), &mut event);
    assert!(host.entries().is_empty());
    let mut host = Scripted::default();
    host.listen(&mut dom, node(c), "z", BUBBLE, |_, _, e| {
        e.set_cancel_bubble(true);
        e.set_cancel_bubble(false);
    });
    host.logger(&mut dom, node(c), "z", BUBBLE, "same-target");
    host.logger(&mut dom, node(p), "z", BUBBLE, "parent");
    let mut event = Event::new("z", bubbling());
    dispatch(&mut dom, &mut host, node(c), &mut event);
    assert_eq!(
        host.entries(),
        vec!["same-target"],
        "cancelBubble = false cannot undo"
    );
    // stopPropagation before dispatch still reaches nothing? It is reset at dispatch end
    // only, so an event stopped beforehand invokes no listener.
    let mut host = Scripted::default();
    host.logger(&mut dom, node(c), "w", BUBBLE, "w");
    let mut event = Event::new("w", bubbling());
    event.stop_propagation();
    dispatch(&mut dom, &mut host, node(c), &mut event);
    assert!(host.entries().is_empty());
}

// ----- Event-defaultPrevented.html / Event-returnValue.html --------------------------------

#[test]
fn default_prevented_rules() {
    let mut dom = page("<body>");
    let b = body(&dom);
    let mut host = Scripted::default();
    host.listen(&mut dom, node(b), "x", BUBBLE, |_, _, e| {
        e.prevent_default()
    });
    let mut cancelable = Event::new("x", bubbling());
    assert!(!dispatch(&mut dom, &mut host, node(b), &mut cancelable));
    assert!(cancelable.default_prevented());
    let mut plain = Event::new("x", EventInit::default());
    assert!(dispatch(&mut dom, &mut host, node(b), &mut plain));
    assert!(!plain.default_prevented());
    let mut event = Event::new("y", bubbling());
    event.set_return_value(false);
    assert!(event.default_prevented());
    assert!(!event.return_value());
}

// ----- AddEventListenerOptions-once.html / -passive.html ------------------------------------

#[test]
fn once_listener_is_removed_before_it_runs() {
    let mut dom = page("<body>");
    let b = body(&dom);
    let mut host = Scripted::default();
    let once = ListenerOptions {
        once: true,
        ..ListenerOptions::default()
    };
    let cb = host.listen(&mut dom, node(b), "x", once, move |dom, host, _| {
        // Re-dispatching inside the listener does not reach it again.
        let mut inner = Event::new("x", EventInit::default());
        dispatch(dom, host, node(b), &mut inner);
    });
    let mut event = Event::new("x", EventInit::default());
    dispatch(&mut dom, &mut host, node(b), &mut event);
    assert_eq!(host.calls, vec![cb.0]);
    // Adding a once listener twice registers it once.
    let log_cb = host.logger(&mut dom, node(b), "y", once, "y");
    assert!(dom.add_event_listener(node(b), "y", log_cb, once).is_none());
}

#[test]
fn passive_listeners_cannot_cancel() {
    let mut dom = page("<body><div id=d></div>");
    let d = by_id(&dom, "d");
    let doc = dom.document();
    let mut host = Scripted::default();
    let passive = ListenerOptions {
        passive: Some(true),
        ..ListenerOptions::default()
    };
    host.listen(&mut dom, node(d), "x", passive, |_, _, e| {
        e.prevent_default()
    });
    let mut event = Event::new("x", bubbling());
    assert!(dispatch(&mut dom, &mut host, node(d), &mut event));
    // Default passive for touch / wheel listeners on the window, document and body.
    host.listen(&mut dom, node(doc), "touchstart", BUBBLE, |_, _, e| {
        e.prevent_default()
    });
    let mut touch = Event::new("touchstart", bubbling());
    assert!(dispatch(&mut dom, &mut host, node(d), &mut touch));
    host.listen(&mut dom, node(d), "wheel", BUBBLE, |_, _, e| {
        e.prevent_default()
    });
    let mut wheel = Event::new("wheel", bubbling());
    assert!(
        !dispatch(&mut dom, &mut host, node(d), &mut wheel),
        "not passive on other nodes"
    );
}

// ----- EventTarget-dispatchEvent.html ---------------------------------------------------------

#[test]
fn dispatch_event_while_dispatching_throws() {
    let mut dom = page("<body>");
    let b = body(&dom);
    let mut host = Scripted::default();
    let log = host.log.clone();
    host.listen(&mut dom, node(b), "x", BUBBLE, move |dom, host, e| {
        let result = dispatch_event(dom, host, node(b), e);
        log.borrow_mut().push(format!("{result:?}"));
    });
    let mut event = Event::new("x", EventInit::default());
    event.is_trusted = true;
    assert_eq!(
        dispatch_event(&mut dom, &mut host, node(b), &mut event),
        Ok(true)
    );
    assert_eq!(host.entries(), vec!["Err(InvalidState)"]);
    assert!(!event.is_trusted, "script dispatch is untrusted");
}

// ----- Event-dispatch-click.html (activation behaviour) ----------------------------------

#[test]
fn click_toggles_checkbox_and_cancel_restores() {
    let mut dom = page(
        "<body><label id=l><input id=i type=checkbox></label><input id=r1 type=radio name=g checked><input id=r2 type=radio name=g>",
    );
    let (input, r1, r2) = (by_id(&dom, "i"), by_id(&dom, "r1"), by_id(&dom, "r2"));
    let mut host = Scripted::default();
    let log = host.log.clone();
    host.listen(&mut dom, node(input), "click", BUBBLE, move |dom, _, e| {
        // During the click the state is already toggled.
        log.borrow_mut()
            .push(format!("click checked={}", dom.checkedness(input)));
        let _ = e;
    });
    host.logger(&mut dom, node(input), "input", BUBBLE, "input");
    host.logger(&mut dom, node(input), "change", BUBBLE, "change");
    let click = || {
        Event::mouse(
            "click",
            EventInit {
                bubbles: true,
                cancelable: true,
                composed: true,
            },
            MouseEventData::default(),
            None,
        )
    };
    dispatch(&mut dom, &mut host, node(input), &mut click());
    assert_eq!(
        host.entries(),
        vec!["click checked=true", "input", "change"]
    );
    // A label click forwards to its control.
    host.log.borrow_mut().clear();
    let label = by_id(&dom, "l");
    dispatch(&mut dom, &mut host, node(label), &mut click());
    assert!(!dom.checkedness(input));
    assert_eq!(
        host.entries(),
        vec!["click checked=false", "input", "change"]
    );
    // Canceled radio clicks restore the previously checked radio.
    let mut host = Scripted::default();
    host.listen(&mut dom, node(r2), "click", BUBBLE, |_, _, e| {
        e.prevent_default()
    });
    dispatch(&mut dom, &mut host, node(r2), &mut click());
    assert!(dom.checkedness(r1));
    assert!(!dom.checkedness(r2));
    // A plain Event named click has no activation behaviour.
    let mut plain = Event::new("click", bubbling());
    dispatch(&mut dom, &mut host, node(r2), &mut plain);
    assert!(!dom.checkedness(r2));
}

#[test]
fn summary_click_toggles_details() {
    let mut dom = page("<body><details id=d><summary id=s>S</summary>x</details>");
    let (d, s) = (by_id(&dom, "d"), by_id(&dom, "s"));
    let mut host = Scripted::default();
    let mut click = Event::mouse("click", bubbling(), MouseEventData::default(), None);
    dispatch(&mut dom, &mut host, node(s), &mut click);
    assert!(dom.has_attribute(d, "open"));
}

// ----- shadow-dom/event-composed-path.html / event-composed.html ----------------------------

/// `host > shadow(open) > slot`, with `child` slotted from the light tree.
fn slotted_tree(mode: ShadowRootMode) -> (bmux_dom::Dom, [bmux_dom::NodeId; 5]) {
    let mut dom = page("<body><div id=host><span id=child></span></div>");
    let (host, child) = (by_id(&dom, "host"), by_id(&dom, "child"));
    let shadow = dom
        .attach_shadow(
            host,
            AttachShadowInit {
                mode,
                ..AttachShadowInit::default()
            },
        )
        .unwrap();
    let slot = el(&mut dom, "slot");
    let wrapper = el(&mut dom, "div");
    dom.append_child(wrapper, slot).unwrap();
    dom.append_child(shadow, wrapper).unwrap();
    (dom, [host, child, shadow, slot, wrapper])
}

fn record_paths(dom: &mut bmux_dom::Dom, targets: &[bmux_dom::NodeId]) -> Scripted {
    let mut host = Scripted::default();
    for &t in targets {
        let log = host.log.clone();
        host.listen(dom, node(t), "x", BUBBLE, move |dom, _, e| {
            let path: Vec<String> = e
                .composed_path()
                .into_iter()
                .map(|t| match t {
                    EventTarget::Node(n) => dom
                        .local_name(n)
                        .map(str::to_string)
                        .unwrap_or_else(|| dom.node_name(n)),
                    EventTarget::Window => "window".into(),
                    EventTarget::Host(_) => "host".into(),
                })
                .collect();
            let current = match e.current_target() {
                Some(EventTarget::Node(n)) => dom.local_name(n).unwrap_or("#").to_string(),
                _ => "?".into(),
            };
            log.borrow_mut()
                .push(format!("{current}: {}", path.join(",")));
        });
    }
    host
}

#[test]
fn composed_path_through_a_slot_in_an_open_tree() {
    let (mut dom, [host_el, child, _shadow, slot, wrapper]) = slotted_tree(ShadowRootMode::Open);
    let mut host = record_paths(&mut dom, &[child, slot, wrapper, host_el]);
    let mut event = Event::new(
        "x",
        EventInit {
            bubbles: true,
            composed: false,
            cancelable: false,
        },
    );
    dispatch(&mut dom, &mut host, node(child), &mut event);
    let full = "span,slot,div,#document-fragment,div,body,html,#document,window";
    assert_eq!(
        host.entries(),
        vec![
            format!("span: {full}"),
            format!("slot: {full}"),
            format!("div: {full}"),
            format!("div: {full}"),
        ]
    );
}

#[test]
fn composed_path_hides_closed_trees_from_outside() {
    let (mut dom, [host_el, child, _shadow, slot, _]) = slotted_tree(ShadowRootMode::Closed);
    let mut host = record_paths(&mut dom, &[child, slot, host_el]);
    let mut event = Event::new("x", bubbling());
    dispatch(&mut dom, &mut host, node(child), &mut event);
    let outside = "span,div,body,html,#document,window";
    let inside = "span,slot,div,#document-fragment,div,body,html,#document,window";
    assert_eq!(
        host.entries(),
        vec![
            format!("span: {outside}"),
            format!("slot: {inside}"),
            format!("div: {outside}")
        ]
    );
}

#[test]
fn non_composed_events_stop_at_the_shadow_root() {
    let (mut dom, [host_el, _, shadow, slot, wrapper]) = slotted_tree(ShadowRootMode::Open);
    let inner = el(&mut dom, "b");
    dom.append_child(wrapper, inner).unwrap();
    let mut host = Scripted::default();
    host.logger(&mut dom, node(shadow), "x", BUBBLE, "shadow");
    host.logger(&mut dom, node(host_el), "x", BUBBLE, "host");
    let mut event = Event::new("x", bubbling());
    dispatch(&mut dom, &mut host, node(inner), &mut event);
    assert_eq!(host.entries(), vec!["shadow"]);
    host.log.borrow_mut().clear();
    let mut composed = Event::new(
        "x",
        EventInit {
            bubbles: true,
            composed: true,
            cancelable: false,
        },
    );
    dispatch(&mut dom, &mut host, node(inner), &mut composed);
    assert_eq!(host.entries(), vec!["shadow", "host"]);
    let _ = slot;
}

#[test]
fn targets_are_retargeted_and_cleared_after_dispatch() {
    // shadow-dom/event-post-dispatch.html and retargeting.
    let (mut dom, [host_el, _, _, _, wrapper]) = slotted_tree(ShadowRootMode::Open);
    let inner = el(&mut dom, "b");
    dom.append_child(wrapper, inner).unwrap();
    let mut host = Scripted::default();
    let log = host.log.clone();
    let body_el = body(&dom);
    host.listen(&mut dom, node(body_el), "x", BUBBLE, move |dom, _, e| {
        let t = e.target().and_then(EventTarget::node).unwrap();
        log.borrow_mut()
            .push(dom.local_name(t).unwrap().to_string());
    });
    let mut event = Event::new(
        "x",
        EventInit {
            bubbles: true,
            composed: true,
            cancelable: false,
        },
    );
    dispatch(&mut dom, &mut host, node(inner), &mut event);
    assert_eq!(host.entries(), vec!["div"], "retargeted to the host");
    assert_eq!(
        event.target(),
        Some(node(host_el)),
        "a composed event keeps the host"
    );
    assert!(event.composed_path().is_empty());
    // A non-composed event never leaves the shadow tree, so its targets are cleared.
    let mut local = Event::new("x", bubbling());
    dispatch(&mut dom, &mut host, node(inner), &mut local);
    assert_eq!(local.target(), None);
}

#[test]
fn related_target_retargeting() {
    // shadow-dom/event-with-related-target.html (simplified).
    let (mut dom, [host_el, _, shadow, _, wrapper]) = slotted_tree(ShadowRootMode::Open);
    let a = el(&mut dom, "a");
    let b = el(&mut dom, "b");
    dom.append_child(wrapper, a).unwrap();
    dom.append_child(shadow, b).unwrap();
    let outside = el(&mut dom, "i");
    let body_el = body(&dom);
    dom.append_child(body_el, outside).unwrap();
    let mut host = Scripted::default();
    let log = host.log.clone();
    for t in [a, host_el, body_el] {
        let log = log.clone();
        host.listen(&mut dom, node(t), "x", BUBBLE, move |dom, _, e| {
            let rt = e.related_target().and_then(EventTarget::node);
            let name = rt
                .and_then(|n| dom.local_name(n))
                .unwrap_or("null")
                .to_string();
            let current = e.current_target().and_then(EventTarget::node).unwrap();
            log.borrow_mut()
                .push(format!("{}:{name}", dom.local_name(current).unwrap()));
        });
    }
    // relatedTarget outside the shadow tree: seen as is everywhere.
    let mut event = Event::mouse(
        "x",
        EventInit {
            bubbles: true,
            composed: true,
            cancelable: false,
        },
        MouseEventData::default(),
        Some(node(outside)),
    );
    dispatch(&mut dom, &mut host, node(a), &mut event);
    assert_eq!(host.entries(), vec!["a:i", "div:i", "body:i"]);
    // relatedTarget inside the same shadow tree: the event stops at the host.
    log.borrow_mut().clear();
    let mut event = Event::mouse(
        "x",
        EventInit {
            bubbles: true,
            composed: true,
            cancelable: false,
        },
        MouseEventData::default(),
        Some(node(b)),
    );
    dispatch(&mut dom, &mut host, node(a), &mut event);
    assert_eq!(host.entries(), vec!["a:b"]);
}

// ----- shadow-dom/Element-interface-attachShadow.html --------------------------------------

#[test]
fn attach_shadow_validity() {
    let mut dom = page("<body>");
    let doc = dom.document();
    for name in [
        "article",
        "aside",
        "blockquote",
        "body",
        "div",
        "footer",
        "h1",
        "h6",
        "header",
        "main",
        "nav",
        "p",
        "section",
        "span",
        "my-element",
    ] {
        let e = el(&mut dom, name);
        assert!(
            dom.attach_shadow(e, AttachShadowInit::default()).is_ok(),
            "{name}"
        );
    }
    for name in [
        "a",
        "img",
        "input",
        "button",
        "template",
        "html",
        "font-face",
    ] {
        let e = el(&mut dom, name);
        assert_eq!(
            dom.attach_shadow(e, AttachShadowInit::default()),
            Err(DomError::NotSupported),
            "{name}"
        );
    }
    let svg = dom
        .create_element_ns(doc, Some(bmux_dom::node::SVG_NS), "div")
        .unwrap();
    assert_eq!(
        dom.attach_shadow(svg, AttachShadowInit::default()),
        Err(DomError::NotSupported)
    );
    let host = el(&mut dom, "div");
    dom.attach_shadow(host, AttachShadowInit::default())
        .unwrap();
    assert_eq!(
        dom.attach_shadow(host, AttachShadowInit::default()),
        Err(DomError::NotSupported)
    );
}

#[test]
fn shadow_root_is_not_a_child_and_hides_from_queries() {
    let (dom, [host_el, child, shadow, slot, _]) = slotted_tree(ShadowRootMode::Open);
    let doc = dom.document();
    assert_eq!(dom.children(host_el).collect::<Vec<_>>(), vec![child]);
    assert_eq!(dom.parent(shadow), None);
    assert_eq!(dom.root(slot), shadow);
    assert_eq!(dom.shadow_including_root(slot), doc);
    assert!(dom.is_connected(slot));
    assert!(dom.query_selector(doc, "slot").unwrap().is_none());
    assert_eq!(dom.query_selector(shadow, "slot").unwrap(), Some(slot));
    assert!(!dom.contains(host_el, Some(slot)));
    assert_eq!(dom.get_root_node(slot, false), shadow);
    assert_eq!(dom.get_root_node(slot, true), doc);
}

// ----- shadow-dom/slots.html / HTMLSlotElement-interface.html / Slottable-mixin.html -------

#[test]
fn slot_assignment_named_fallback_and_flatten() {
    let mut dom = page("<body><div id=host><p slot=a id=pa></p><p id=pd></p>text</div>");
    let host_el = by_id(&dom, "host");
    let (pa, pd) = (by_id(&dom, "pa"), by_id(&dom, "pd"));
    let text = dom.last_child(host_el).unwrap();
    let shadow = dom
        .attach_shadow(host_el, AttachShadowInit::default())
        .unwrap();
    dom.set_inner_html(
        shadow,
        "<slot name=a id=sa></slot><slot id=sd>fallback</slot><slot name=unused id=su><b>fb</b></slot>",
    )
    .unwrap();
    let sa = dom.get_element_by_id(shadow, "sa").unwrap();
    let sd = dom.get_element_by_id(shadow, "sd").unwrap();
    let su = dom.get_element_by_id(shadow, "su").unwrap();
    assert_eq!(dom.assigned_nodes(sa, false), vec![pa]);
    assert_eq!(dom.assigned_nodes(sd, false), vec![pd, text]);
    assert_eq!(dom.assigned_elements(sd, false), vec![pd]);
    assert!(dom.assigned_nodes(su, false).is_empty());
    let fallback = dom.first_child(su).unwrap();
    assert_eq!(dom.assigned_nodes(su, true), vec![fallback]);
    assert_eq!(dom.assigned_slot(pa), Some(sa));
    // Renaming a slot reassigns.
    dom.set_attribute(su, "name", "a").unwrap();
    assert_eq!(
        dom.assigned_nodes(sa, false),
        vec![pa],
        "the first slot in tree order wins"
    );
    dom.remove(sa);
    assert_eq!(dom.assigned_nodes(su, false), vec![pa]);
    // Nested slots flatten.
    let nested_host = el(&mut dom, "div");
    let outer_slot = el(&mut dom, "slot");
    dom.append_child(nested_host, outer_slot).unwrap();
    dom.append_child(shadow, nested_host).unwrap();
    let inner_shadow = dom
        .attach_shadow(nested_host, AttachShadowInit::default())
        .unwrap();
    let inner_slot = el(&mut dom, "slot");
    dom.append_child(inner_shadow, inner_slot).unwrap();
    assert_eq!(dom.assigned_nodes(inner_slot, false), vec![outer_slot]);
    assert_eq!(dom.assigned_nodes(inner_slot, true), vec![]);
}

#[test]
fn closed_shadow_root_hides_assigned_slot() {
    let (dom, [_, child, _, slot, _]) = slotted_tree(ShadowRootMode::Closed);
    assert_eq!(dom.assigned_slot(child), None);
    assert_eq!(dom.find_a_slot(child, false), Some(slot));
    assert_eq!(dom.assigned_nodes(slot, false), vec![child]);
}

#[test]
fn manual_slot_assignment() {
    let mut dom = page("<body><div id=host><i id=a></i><i id=b></i></div>");
    let host_el = by_id(&dom, "host");
    let (a, b) = (by_id(&dom, "a"), by_id(&dom, "b"));
    let shadow = dom
        .attach_shadow(
            host_el,
            AttachShadowInit {
                slot_assignment: SlotAssignmentMode::Manual,
                ..AttachShadowInit::default()
            },
        )
        .unwrap();
    let s1 = el(&mut dom, "slot");
    let s2 = el(&mut dom, "slot");
    dom.append_child(shadow, s1).unwrap();
    dom.append_child(shadow, s2).unwrap();
    assert!(
        dom.assigned_nodes(s1, false).is_empty(),
        "names are ignored"
    );
    dom.slot_assign(s1, &[b, a, b]);
    assert_eq!(dom.assigned_nodes(s1, false), vec![b, a]);
    dom.slot_assign(s2, &[a]);
    assert_eq!(dom.assigned_nodes(s1, false), vec![b]);
    assert_eq!(dom.assigned_nodes(s2, false), vec![a]);
    // A manually assigned node that is not a host child is ignored until it becomes one.
    let stray = el(&mut dom, "u");
    dom.slot_assign(s2, &[stray, a]);
    assert_eq!(dom.assigned_nodes(s2, false), vec![a]);
    dom.append_child(host_el, stray).unwrap();
    assert_eq!(dom.assigned_nodes(s2, false), vec![stray, a]);
    let notification = dom.notify_mutation_observers();
    assert!(notification.slot_changes.contains(&s2));
}

#[test]
fn slotchange_is_signalled_once_per_slot() {
    let (mut dom, [host_el, _, _, slot, _]) = slotted_tree(ShadowRootMode::Open);
    let _ = dom.notify_mutation_observers();
    let (x, y) = (el(&mut dom, "x"), el(&mut dom, "y"));
    dom.append_child(host_el, x).unwrap();
    dom.append_child(host_el, y).unwrap();
    assert!(dom.mutation_observer_microtask_queued());
    let notification = dom.notify_mutation_observers();
    assert_eq!(notification.slot_changes, vec![slot]);
    assert!(!dom.mutation_observer_microtask_queued());
}

#[test]
fn declarative_shadow_dom_round_trip() {
    // shadow-dom/declarative/*.html (getHTML and parsing).
    let dom = page(
        "<body><div id=h><template shadowrootmode=closed shadowrootdelegatesfocus shadowrootclonable><span>s</span></template></div>",
    );
    let h = by_id(&dom, "h");
    assert_eq!(dom.open_shadow_root(h), None);
    let shadow = dom.shadow_root(h).unwrap();
    let data = dom.shadow_data(shadow).unwrap();
    assert_eq!(data.mode, ShadowRootMode::Closed);
    assert!(data.delegates_focus && data.clonable && !data.serializable);
    assert_eq!(dom.get_html(h, bmux_dom::SerializeOptions::default()), "");
    let roots = [shadow];
    assert_eq!(
        dom.get_html(
            h,
            bmux_dom::SerializeOptions {
                shadow_roots: &roots,
                ..bmux_dom::SerializeOptions::default()
            }
        ),
        "<template shadowrootmode=\"closed\" shadowrootdelegatesfocus=\"\" shadowrootclonable=\"\"><span>s</span></template>"
    );
    // Clonable shadow roots are cloned with their host.
    let mut dom = dom;
    let copy = dom.clone_node(h, true).unwrap();
    let copied = dom.shadow_root(copy).unwrap();
    assert_eq!(dom.inner_html(copied), "<span>s</span>");
    // A second declarative template for the same host is kept as a template.
    let dom = page(
        "<body><div id=h><template shadowrootmode=open></template><template shadowrootmode=open>2</template></div>",
    );
    let h = by_id(&dom, "h");
    assert_eq!(
        dom.inner_html(h),
        "<template shadowrootmode=\"open\">2</template>"
    );
}
