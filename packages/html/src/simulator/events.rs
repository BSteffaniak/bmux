//! The simulator's event listener lists and dispatch: the DOM standard's algorithms without
//! shadow trees, so scripts see the same order of listeners and handlers as natively.

use std::collections::BTreeMap;

use crate::models::{
    DispatchFlags, DispatchInit, DispatchStep, EventTargetId, ListenOptions, NodeId,
};
use crate::seams::Dom as _;

use super::{DOCUMENT, SimulatorPage};

/// `Event.CAPTURING_PHASE`, `Event.AT_TARGET` and `Event.BUBBLING_PHASE`.
const CAPTURING: u8 = 1;
const AT_TARGET: u8 = 2;
const BUBBLING: u8 = 3;

/// A registered listener.
#[derive(Debug, Clone)]
struct Listener {
    /// Never used again, so that a listener added anew is another one.
    id: u64,
    event_type: String,
    callback: u64,
    capture: bool,
    once: bool,
    passive: bool,
}

/// An event on its way.
#[derive(Debug)]
struct Dispatch {
    event_type: String,
    /// The target first, then its ancestors.
    path: Vec<EventTargetId>,
    related: Option<EventTargetId>,
    /// The visits left, last first: a place in the path and whether it captures.
    visits: Vec<(usize, bool)>,
    /// The visit going on.
    current: Option<(EventTargetId, u8)>,
    /// Its listeners left to call, last first (as they were when it began).
    listeners: Vec<Listener>,
}

/// The listeners and dispatches of a document.
#[derive(Debug, Default)]
pub(super) struct Events {
    listeners: BTreeMap<EventTargetId, Vec<Listener>>,
    next_listener: u64,
    dispatches: BTreeMap<u64, Dispatch>,
    next_dispatch: u64,
}

impl Events {
    /// Forgets the listeners of a freed node.
    pub(super) fn forget(&mut self, node: u64) {
        self.listeners.remove(&EventTargetId::Node(NodeId(node)));
    }

    fn remove(&mut self, target: EventTargetId, which: impl Fn(&Listener) -> bool) {
        if let Some(list) = self.listeners.get_mut(&target) {
            list.retain(|listener| !which(listener));
        }
    }

    fn is_registered(&self, target: EventTargetId, id: u64) -> bool {
        self.listeners
            .get(&target)
            .is_some_and(|list| list.iter().any(|listener| listener.id == id))
    }
}

impl SimulatorPage {
    pub(super) fn add_listener(
        &mut self,
        target: EventTargetId,
        event_type: &str,
        callback: u64,
        options: ListenOptions,
    ) -> bool {
        if !self.is_target(target) {
            return false;
        }
        let passive = options
            .passive
            .unwrap_or_else(|| self.is_passive_by_default(target, event_type));
        let events = &mut self.events;
        let list = events.listeners.entry(target).or_default();
        if list.iter().any(|listener| {
            listener.event_type == event_type
                && listener.callback == callback
                && listener.capture == options.capture
        }) {
            return false;
        }
        list.push(Listener {
            id: events.next_listener,
            event_type: event_type.to_string(),
            callback,
            capture: options.capture,
            once: options.once,
            passive,
        });
        events.next_listener += 1;
        true
    }

    pub(super) fn remove_listener(
        &mut self,
        target: EventTargetId,
        event_type: &str,
        callback: u64,
        capture: bool,
    ) {
        self.events.remove(target, |listener| {
            listener.event_type == event_type
                && listener.callback == callback
                && listener.capture == capture
        });
    }

    pub(super) fn begin_dispatch(
        &mut self,
        target: EventTargetId,
        init: &DispatchInit,
    ) -> Option<(u64, Vec<EventTargetId>)> {
        if !self.is_target(target) {
            return None;
        }
        let path = self.event_path(target, &init.event_type);
        // The bubbling visits (last first), then the capturing ones before them.
        let bubbling = if init.bubbles { path.len() } else { 1 };
        let visits = (0..bubbling)
            .rev()
            .map(|at| (at, false))
            .chain((0..path.len()).map(|at| (at, true)))
            .collect();
        let handle = self.events.next_dispatch;
        self.events.next_dispatch += 1;
        self.events.dispatches.insert(
            handle,
            Dispatch {
                event_type: init.event_type.clone(),
                path: path.clone(),
                related: init.related,
                visits,
                current: None,
                listeners: Vec::new(),
            },
        );
        Some((handle, path))
    }

    pub(super) fn next_step(&mut self, handle: u64, flags: DispatchFlags) -> Option<DispatchStep> {
        // (Taken out while its listeners are looked up.)
        let mut dispatch = self.events.dispatches.remove(&handle)?;
        let step = self.events.step(&mut dispatch, flags);
        self.events.dispatches.insert(handle, dispatch);
        step
    }

    pub(super) fn end_dispatch(&mut self, handle: u64, flags: DispatchFlags) -> bool {
        self.events.dispatches.remove(&handle);
        !flags.canceled
    }

    fn is_target(&self, target: EventTargetId) -> bool {
        match target {
            EventTargetId::Node(node) => self.nodes.contains_key(&node.0),
            EventTargetId::Window => true,
        }
    }

    /// `target` and its ancestors, with the window after the document (but for `load`).
    fn event_path(&self, target: EventTargetId, event_type: &str) -> Vec<EventTargetId> {
        let mut path = vec![target];
        let EventTargetId::Node(mut node) = target else {
            return path;
        };
        while let Some(parent) = self.parent(node) {
            path.push(EventTargetId::Node(parent));
            node = parent;
        }
        if node.0 == DOCUMENT && event_type != "load" {
            path.push(EventTargetId::Window);
        }
        path
    }

    /// The standard's *default passive value*: events that block scrolling, on the window,
    /// the document, its root element and its body.
    fn is_passive_by_default(&self, target: EventTargetId, event_type: &str) -> bool {
        if !matches!(
            event_type,
            "touchstart" | "touchmove" | "wheel" | "mousewheel"
        ) {
            return false;
        }
        let EventTargetId::Node(node) = target else {
            return true;
        };
        let is = |node: NodeId, tag: &str| self.tag_name(node).as_deref() == Some(tag);
        node.0 == DOCUMENT
            || self.parent(node).is_some_and(|parent| {
                (parent.0 == DOCUMENT && is(node, "html"))
                    || (is(node, "body")
                        && is(parent, "html")
                        && self.parent(parent) == Some(NodeId(DOCUMENT)))
            })
    }
}

impl Events {
    /// The next listener of `dispatch` to call.
    fn step(&mut self, dispatch: &mut Dispatch, flags: DispatchFlags) -> Option<DispatchStep> {
        if flags.stop_immediate {
            dispatch.listeners.clear();
        }
        loop {
            while let Some(listener) = dispatch.listeners.pop() {
                let (current, phase) = dispatch.current?;
                // (Removed since the visit began.)
                if !self.is_registered(current, listener.id) {
                    continue;
                }
                if listener.once {
                    self.remove(current, |other| other.id == listener.id);
                }
                return Some(DispatchStep {
                    current,
                    target: dispatch.path.first().copied(),
                    related: dispatch.related,
                    phase,
                    callback: listener.callback,
                    passive: listener.passive,
                });
            }
            if flags.stop || flags.stop_immediate {
                return None;
            }
            let (at, captures) = dispatch.visits.pop()?;
            let current = *dispatch.path.get(at)?;
            let phase = match (at, captures) {
                (0, _) => AT_TARGET,
                (_, true) => CAPTURING,
                (_, false) => BUBBLING,
            };
            dispatch.current = Some((current, phase));
            dispatch.listeners = self
                .listeners
                .get(&current)
                .into_iter()
                .flatten()
                .rev()
                .filter(|listener| {
                    listener.event_type == dispatch.event_type && listener.capture == captures
                })
                .cloned()
                .collect();
        }
    }
}
