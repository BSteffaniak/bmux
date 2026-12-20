//! Helpers shared by the WPT translations: a document like WPT's test pages and a scripted
//! event host whose listeners are Rust closures.

#![allow(dead_code)]

use std::cell::RefCell;
use std::rc::Rc;

use bmux_dom::{Dom, Event, EventHost, EventTarget, ListenerCallback, ListenerOptions, NodeId};
use bmux_html_parser::ParseOpts;

/// Parse `html` as the arena's main document.
pub fn page(html: &str) -> Dom {
    Dom::parse_html(html.as_bytes(), ParseOpts::default())
}

/// The element with `id` in the main document.
pub fn by_id(dom: &Dom, id: &str) -> NodeId {
    dom.get_element_by_id(dom.document(), id)
        .unwrap_or_else(|| panic!("no #{id}"))
}

/// `document.body`.
pub fn body(dom: &Dom) -> NodeId {
    dom.body(dom.document()).expect("body")
}

/// Create an HTML element in the main document.
pub fn el(dom: &mut Dom, name: &str) -> NodeId {
    let doc = dom.document();
    dom.create_element(doc, name).unwrap()
}

/// Create a text node in the main document.
pub fn text(dom: &mut Dom, data: &str) -> NodeId {
    let doc = dom.document();
    dom.create_text(doc, data)
}

/// A listener body: receives the DOM, the host (for nested dispatch) and the event.
pub type Body = Box<dyn FnMut(&mut Dom, &mut Scripted, &mut Event)>;

/// An event host whose callbacks are closures, with a shared log.
#[derive(Default)]
pub struct Scripted {
    bodies: Vec<Option<Body>>,
    /// Every invocation, by callback id, in order.
    pub calls: Vec<u64>,
    /// Free-form log the closures write to.
    pub log: Rc<RefCell<Vec<String>>>,
}

impl Scripted {
    /// Register a closure and return its callback handle.
    pub fn callback(
        &mut self,
        body: impl FnMut(&mut Dom, &mut Self, &mut Event) + 'static,
    ) -> ListenerCallback {
        self.bodies.push(Some(Box::new(body)));
        ListenerCallback(self.bodies.len() as u64 - 1)
    }

    /// Register a closure and add it as a listener.
    pub fn listen(
        &mut self,
        dom: &mut Dom,
        target: EventTarget,
        event_type: &str,
        options: ListenerOptions,
        body: impl FnMut(&mut Dom, &mut Self, &mut Event) + 'static,
    ) -> ListenerCallback {
        let callback = self.callback(body);
        dom.add_event_listener(target, event_type, callback, options);
        callback
    }

    /// A listener that logs `label`.
    pub fn logger(
        &mut self,
        dom: &mut Dom,
        target: EventTarget,
        event_type: &str,
        options: ListenerOptions,
        label: &str,
    ) -> ListenerCallback {
        let log = self.log.clone();
        let label = label.to_string();
        self.listen(dom, target, event_type, options, move |_, _, _| {
            log.borrow_mut().push(label.clone());
        })
    }

    /// The log so far.
    pub fn entries(&self) -> Vec<String> {
        self.log.borrow().clone()
    }
}

impl EventHost for Scripted {
    fn call_listener(&mut self, dom: &mut Dom, callback: ListenerCallback, event: &mut Event) {
        self.calls.push(callback.0);
        let index = usize::try_from(callback.0).unwrap();
        let Some(mut body) = self.bodies[index].take() else {
            return;
        };
        body(dom, self, event);
        self.bodies[index] = Some(body);
    }
}

/// Capture-phase options.
pub const CAPTURE: ListenerOptions = ListenerOptions {
    capture: true,
    passive: None,
    once: false,
};

/// Default options.
pub const BUBBLE: ListenerOptions = ListenerOptions {
    capture: false,
    passive: None,
    once: false,
};

/// `EventTarget::Node`.
pub const fn node(id: NodeId) -> EventTarget {
    EventTarget::Node(id)
}
