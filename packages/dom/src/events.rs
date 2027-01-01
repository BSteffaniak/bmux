//! Events (DOM §2).
//!
//! The `Event` data model with its UI Events subclasses, listener lists, and the dispatch
//! algorithm with shadow-tree retargeting, composed paths, activation behaviour and passive /
//! once listeners.
//!
//! Listener callbacks are opaque [`ListenerCallback`] handles; an [`EventHost`] invokes them,
//! so a script engine maps handles to its functions and receives `&mut Dom` while a listener
//! runs.

use crate::dom::{Activation, Dom};
use crate::memory::listener_bytes;
use crate::node::{NodeData, NodeId, ShadowRootMode};

/// Something events are dispatched to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum EventTarget {
    /// A node.
    Node(NodeId),
    /// The window of the arena's main document (the event parent of a document with a
    /// browsing context).
    Window,
    /// Any other host object (`AbortSignal`, `XMLHttpRequest`, ...), by host id. These have no
    /// event parent.
    Host(u64),
}

impl EventTarget {
    /// The node, if this is one.
    #[must_use]
    pub const fn node(self) -> Option<NodeId> {
        match self {
            Self::Node(node) => Some(node),
            _ => None,
        }
    }
}

/// An opaque listener callback handle. Equal handles name the same callback (the duplicate
/// check of `addEventListener` compares them).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ListenerCallback(pub u64);

/// A registered listener's identity (for removal through an `AbortSignal`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ListenerId(pub u64);

/// `AddEventListenerOptions`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ListenerOptions {
    /// `capture`.
    pub capture: bool,
    /// `passive` (`None` takes the default passive value).
    pub passive: Option<bool>,
    /// `once`.
    pub once: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct Listener {
    pub(crate) id: ListenerId,
    pub(crate) event_type: String,
    pub(crate) callback: ListenerCallback,
    pub(crate) capture: bool,
    pub(crate) passive: bool,
    pub(crate) once: bool,
}

/// `EventInit`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct EventInit {
    /// `bubbles`.
    pub bubbles: bool,
    /// `cancelable`.
    pub cancelable: bool,
    /// `composed`.
    pub composed: bool,
}

/// `eventPhase`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u16)]
pub enum EventPhase {
    /// `NONE`
    #[default]
    None = 0,
    /// `CAPTURING_PHASE`
    Capturing = 1,
    /// `AT_TARGET`
    AtTarget = 2,
    /// `BUBBLING_PHASE`
    Bubbling = 3,
}

/// Modifier keys (`EventModifierInit`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[allow(clippy::struct_excessive_bools)]
// Mirrors the boolean members of EventModifierInit.
pub struct Modifiers {
    /// Control.
    pub ctrl: bool,
    /// Shift.
    pub shift: bool,
    /// Alt.
    pub alt: bool,
    /// Meta.
    pub meta: bool,
    /// `AltGraph`.
    pub alt_graph: bool,
    /// `CapsLock`.
    pub caps_lock: bool,
    /// `NumLock`.
    pub num_lock: bool,
}

impl Modifiers {
    /// `getModifierState(key)`.
    #[must_use]
    pub fn get(&self, key: &str) -> bool {
        match key {
            "Control" => self.ctrl,
            "Shift" => self.shift,
            "Alt" => self.alt,
            "Meta" => self.meta,
            "AltGraph" => self.alt_graph,
            "CapsLock" => self.caps_lock,
            "NumLock" => self.num_lock,
            _ => false,
        }
    }
}

/// `UIEventInit` members.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct UiEventData {
    /// Whether `view` is the window (else `null`).
    pub view: bool,
    /// `detail`.
    pub detail: i32,
}

/// `MouseEvent` members (the related target is [`Event::related_target`]).
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct MouseEventData {
    /// The UI event members.
    pub ui: UiEventData,
    /// `screenX`.
    pub screen_x: f64,
    /// `screenY`.
    pub screen_y: f64,
    /// `clientX`.
    pub client_x: f64,
    /// `clientY`.
    pub client_y: f64,
    /// Modifiers.
    pub modifiers: Modifiers,
    /// `button`.
    pub button: i16,
    /// `buttons`.
    pub buttons: u16,
}

/// `KeyboardEvent` members.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct KeyboardEventData {
    /// The UI event members.
    pub ui: UiEventData,
    /// `key`.
    pub key: String,
    /// `code`.
    pub code: String,
    /// `location`.
    pub location: u32,
    /// Modifiers.
    pub modifiers: Modifiers,
    /// `repeat`.
    pub repeat: bool,
    /// `isComposing`.
    pub is_composing: bool,
    /// Legacy `charCode`.
    pub char_code: u32,
    /// Legacy `keyCode`.
    pub key_code: u32,
}

/// `InputEvent` members.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct InputEventData {
    /// The UI event members.
    pub ui: UiEventData,
    /// `data`.
    pub data: Option<String>,
    /// `isComposing`.
    pub is_composing: bool,
    /// `inputType`.
    pub input_type: String,
}

/// What interface an event has, with its interface-specific members.
#[derive(Debug, Clone, PartialEq, Default)]
pub enum EventData {
    /// `Event`.
    #[default]
    Plain,
    /// `CustomEvent`; `detail` is an opaque host value handle.
    Custom {
        /// `detail`.
        detail: Option<u64>,
    },
    /// `UIEvent`.
    Ui(UiEventData),
    /// `MouseEvent` (also `click`, `PointerEvent`-like host events).
    Mouse(MouseEventData),
    /// `KeyboardEvent`.
    Keyboard(KeyboardEventData),
    /// `FocusEvent` (the related target is [`Event::related_target`]).
    Focus(UiEventData),
    /// `InputEvent`.
    Input(InputEventData),
}

impl EventData {
    /// The interface name.
    #[must_use]
    pub const fn interface(&self) -> &'static str {
        match self {
            Self::Plain => "Event",
            Self::Custom { .. } => "CustomEvent",
            Self::Ui(_) => "UIEvent",
            Self::Mouse(_) => "MouseEvent",
            Self::Keyboard(_) => "KeyboardEvent",
            Self::Focus(_) => "FocusEvent",
            Self::Input(_) => "InputEvent",
        }
    }
}

/// One step of an event path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PathEntry {
    /// The invocation target.
    pub invocation_target: EventTarget,
    /// Whether the invocation target is in a shadow tree.
    pub invocation_target_in_shadow_tree: bool,
    /// The shadow-adjusted target (set for targets, `None` for ancestors).
    pub shadow_adjusted_target: Option<EventTarget>,
    /// The retargeted related target.
    pub related_target: Option<EventTarget>,
    /// The invocation target is a closed shadow root.
    pub root_of_closed_tree: bool,
    /// The step entered a slot in a closed shadow tree.
    pub slot_in_closed_tree: bool,
}

/// An event.
#[derive(Debug, Clone, PartialEq)]
#[allow(clippy::struct_excessive_bools)]
// The event flags of the DOM Standard.
pub struct Event {
    /// `type`.
    pub event_type: String,
    /// The interface and its members.
    pub data: EventData,
    /// `bubbles`.
    pub bubbles: bool,
    /// `cancelable`.
    pub cancelable: bool,
    /// `composed`.
    pub composed: bool,
    /// `isTrusted`.
    pub is_trusted: bool,
    /// `timeStamp` (the host sets it).
    pub time_stamp: f64,
    target: Option<EventTarget>,
    related_target: Option<EventTarget>,
    current_target: Option<EventTarget>,
    phase: EventPhase,
    stop_propagation: bool,
    stop_immediate_propagation: bool,
    canceled: bool,
    in_passive_listener: bool,
    initialized: bool,
    dispatching: bool,
    path: Vec<PathEntry>,
}

impl Event {
    /// `new Event(type, init)`.
    #[must_use]
    pub fn new(event_type: &str, init: EventInit) -> Self {
        Self::with_data(event_type, init, EventData::Plain)
    }

    /// An event with interface-specific data (`new MouseEvent(...)` and so on).
    #[must_use]
    pub fn with_data(event_type: &str, init: EventInit, data: EventData) -> Self {
        Self {
            event_type: event_type.to_string(),
            data,
            bubbles: init.bubbles,
            cancelable: init.cancelable,
            composed: init.composed,
            is_trusted: false,
            time_stamp: 0.0,
            target: None,
            related_target: None,
            current_target: None,
            phase: EventPhase::None,
            stop_propagation: false,
            stop_immediate_propagation: false,
            canceled: false,
            in_passive_listener: false,
            initialized: true,
            dispatching: false,
            path: Vec::new(),
        }
    }

    /// `new CustomEvent(type, { detail })`.
    #[must_use]
    pub fn custom(event_type: &str, init: EventInit, detail: Option<u64>) -> Self {
        Self::with_data(event_type, init, EventData::Custom { detail })
    }

    /// A `MouseEvent` with a related target.
    #[must_use]
    pub fn mouse(
        event_type: &str,
        init: EventInit,
        data: MouseEventData,
        related_target: Option<EventTarget>,
    ) -> Self {
        let mut event = Self::with_data(event_type, init, EventData::Mouse(data));
        event.related_target = related_target;
        event
    }

    /// A `FocusEvent` with a related target.
    #[must_use]
    pub fn focus(
        event_type: &str,
        init: EventInit,
        ui: UiEventData,
        related_target: Option<EventTarget>,
    ) -> Self {
        let mut event = Self::with_data(event_type, init, EventData::Focus(ui));
        event.related_target = related_target;
        event
    }

    /// `document.createEvent(interface)`: an uninitialized event (`initEvent` initializes it).
    #[must_use]
    pub fn uninitialized(data: EventData) -> Self {
        let mut event = Self::with_data("", EventInit::default(), data);
        event.initialized = false;
        event
    }

    /// `initEvent(type, bubbles, cancelable)` (ignored while dispatching).
    pub fn init_event(&mut self, event_type: &str, bubbles: bool, cancelable: bool) {
        if self.dispatching {
            return;
        }
        self.initialized = true;
        self.stop_propagation = false;
        self.stop_immediate_propagation = false;
        self.canceled = false;
        self.is_trusted = false;
        self.target = None;
        self.event_type = event_type.to_string();
        self.bubbles = bubbles;
        self.cancelable = cancelable;
    }

    /// `target`.
    #[must_use]
    pub const fn target(&self) -> Option<EventTarget> {
        self.target
    }

    /// `relatedTarget` (mouse and focus events).
    #[must_use]
    pub const fn related_target(&self) -> Option<EventTarget> {
        self.related_target
    }

    /// Set the related target before dispatch.
    pub const fn set_related_target(&mut self, target: Option<EventTarget>) {
        self.related_target = target;
    }

    /// `currentTarget`.
    #[must_use]
    pub const fn current_target(&self) -> Option<EventTarget> {
        self.current_target
    }

    /// `eventPhase`.
    #[must_use]
    pub const fn event_phase(&self) -> EventPhase {
        self.phase
    }

    /// `stopPropagation()`.
    pub const fn stop_propagation(&mut self) {
        self.stop_propagation = true;
    }

    /// `cancelBubble` getter.
    #[must_use]
    pub const fn cancel_bubble(&self) -> bool {
        self.stop_propagation
    }

    /// `cancelBubble = true` stops propagation; `false` does nothing.
    pub const fn set_cancel_bubble(&mut self, value: bool) {
        if value {
            self.stop_propagation = true;
        }
    }

    /// `stopImmediatePropagation()`.
    pub const fn stop_immediate_propagation(&mut self) {
        self.stop_propagation = true;
        self.stop_immediate_propagation = true;
    }

    /// `preventDefault()`: cancels a cancelable event outside passive listeners.
    pub const fn prevent_default(&mut self) {
        if self.cancelable && !self.in_passive_listener {
            self.canceled = true;
        }
    }

    /// `returnValue` getter.
    #[must_use]
    pub const fn return_value(&self) -> bool {
        !self.canceled
    }

    /// `returnValue = false` cancels the event.
    pub const fn set_return_value(&mut self, value: bool) {
        if !value {
            self.prevent_default();
        }
    }

    /// Whether the listener being called is passive.
    #[must_use]
    pub const fn in_passive_listener(&self) -> bool {
        self.in_passive_listener
    }

    /// Set the canceled flag as reported by a host that applied the `cancelable` and passive
    /// listener rules itself (between [`Dispatcher::next_listener`] calls).
    pub const fn set_canceled(&mut self) {
        self.canceled = true;
    }

    /// `defaultPrevented`.
    #[must_use]
    pub const fn default_prevented(&self) -> bool {
        self.canceled
    }

    /// Whether the event is being dispatched.
    #[must_use]
    pub const fn is_dispatching(&self) -> bool {
        self.dispatching
    }

    /// Whether the event is initialized.
    #[must_use]
    pub const fn is_initialized(&self) -> bool {
        self.initialized
    }

    /// The event path (empty outside dispatch).
    #[must_use]
    pub fn path(&self) -> &[PathEntry] {
        &self.path
    }

    /// `composedPath()`.
    #[must_use]
    pub fn composed_path(&self) -> Vec<EventTarget> {
        let path = &self.path;
        let Some(current) = self.current_target else {
            return Vec::new();
        };
        if path.is_empty() {
            return Vec::new();
        }
        let mut composed = std::collections::VecDeque::from([current]);
        let mut current_index = 0;
        let mut hidden_level: i64 = 0;
        for index in (0..path.len()).rev() {
            if path[index].root_of_closed_tree {
                hidden_level += 1;
            }
            if path[index].invocation_target == current {
                current_index = index;
                break;
            }
            if path[index].slot_in_closed_tree {
                hidden_level -= 1;
            }
        }
        let (mut level, mut max_level) = (hidden_level, hidden_level);
        for entry in path[..current_index].iter().rev() {
            if entry.root_of_closed_tree {
                level += 1;
            }
            if level <= max_level {
                composed.push_front(entry.invocation_target);
            }
            if entry.slot_in_closed_tree {
                level -= 1;
                if level < max_level {
                    max_level = level;
                }
            }
        }
        let (mut level, mut max_level) = (hidden_level, hidden_level);
        for entry in &path[current_index + 1..] {
            if entry.slot_in_closed_tree {
                level += 1;
            }
            if level <= max_level {
                composed.push_back(entry.invocation_target);
            }
            if entry.root_of_closed_tree {
                level -= 1;
                if level < max_level {
                    max_level = level;
                }
            }
        }
        composed.into()
    }

    /// The modifier state of a mouse or keyboard event.
    #[must_use]
    pub fn get_modifier_state(&self, key: &str) -> bool {
        match &self.data {
            EventData::Mouse(m) => m.modifiers.get(key),
            EventData::Keyboard(k) => k.modifiers.get(key),
            _ => false,
        }
    }
}

/// The state a legacy-pre-activation behaviour saves for its legacy-canceled-activation
/// behaviour.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LegacyActivationState {
    /// Nothing saved.
    None,
    /// A checkbox's previous checkedness and indeterminate flag.
    Checkbox {
        /// Previous checkedness.
        checked: bool,
        /// Previous indeterminate flag.
        indeterminate: bool,
    },
    /// A radio button's previous checkedness and the previously checked radio of its group.
    Radio {
        /// Previous checkedness.
        checked: bool,
        /// The radio that was checked before.
        previous: Option<NodeId>,
    },
}

/// The host side of event dispatch: invokes listener callbacks and may override activation
/// behaviour.
pub trait EventHost {
    /// Invoke a listener callback. The host reports exceptions itself.
    fn call_listener(&mut self, dom: &mut Dom, callback: ListenerCallback, event: &mut Event);

    /// Whether `target` has activation behaviour.
    fn has_activation_behavior(&self, dom: &Dom, target: NodeId) -> bool {
        dom.has_builtin_activation_behavior(target)
    }

    /// The legacy-pre-activation behaviour.
    fn legacy_pre_activation(&mut self, dom: &mut Dom, target: NodeId) -> LegacyActivationState {
        dom.builtin_legacy_pre_activation(target)
    }

    /// The legacy-canceled-activation behaviour.
    fn legacy_canceled_activation(
        &mut self,
        dom: &mut Dom,
        target: NodeId,
        state: LegacyActivationState,
    ) {
        dom.builtin_legacy_canceled_activation(target, state);
    }

    /// The activation behaviour.
    fn activation_behavior(&mut self, dom: &mut Dom, target: NodeId, event: &Event) {
        builtin_activation_behavior(dom, self, target, event);
    }
}

impl Dom {
    // ----- Listener lists ---------------------------------------------------------------

    /// The *default passive value* for `event_type` on `target`.
    #[must_use]
    pub fn default_passive_value(&self, event_type: &str, target: EventTarget) -> bool {
        if !matches!(
            event_type,
            "touchstart" | "touchmove" | "wheel" | "mousewheel"
        ) {
            return false;
        }
        match target {
            EventTarget::Window => true,
            EventTarget::Node(node) => {
                let Some(n) = self.get(node) else {
                    return false;
                };
                let document = n.owner;
                node == document
                    || self.document_element(document) == Some(node)
                    || self.body(document) == Some(node)
            }
            EventTarget::Host(_) => false,
        }
    }

    /// `addEventListener(type, callback, options)`. Returns `None` for a duplicate.
    pub fn add_event_listener(
        &mut self,
        target: EventTarget,
        event_type: &str,
        callback: ListenerCallback,
        options: ListenerOptions,
    ) -> Option<ListenerId> {
        let passive = options
            .passive
            .unwrap_or_else(|| self.default_passive_value(event_type, target));
        let list = self.listeners.entry(target).or_default();
        if list.iter().any(|l| {
            l.event_type == event_type && l.callback == callback && l.capture == options.capture
        }) {
            return None;
        }
        let id = ListenerId(self.next_listener);
        self.next_listener += 1;
        let listener = Listener {
            id,
            event_type: event_type.to_string(),
            callback,
            capture: options.capture,
            passive,
            once: options.once,
        };
        let bytes = listener_bytes(&listener);
        list.push(listener);
        self.note_bytes(0, bytes);
        Some(id)
    }

    /// `removeEventListener(type, callback, { capture })`.
    pub fn remove_event_listener(
        &mut self,
        target: EventTarget,
        event_type: &str,
        callback: ListenerCallback,
        capture: bool,
    ) {
        self.remove_listeners(target, |l| {
            l.event_type == event_type && l.callback == callback && l.capture == capture
        });
    }

    /// Remove a listener by id (an aborted `AbortSignal`).
    pub fn remove_listener_by_id(&mut self, target: EventTarget, id: ListenerId) {
        self.remove_listeners(target, |l| l.id == id);
    }

    fn remove_listeners(&mut self, target: EventTarget, which: impl Fn(&Listener) -> bool) {
        if let Some(list) = self.listeners.get_mut(&target) {
            let mut bytes = 0;
            list.retain(|l| {
                let removed = which(l);
                if removed {
                    bytes += listener_bytes(l);
                }
                !removed
            });
            self.note_bytes(bytes, 0);
        }
    }

    /// Whether `target` has a listener for `event_type`.
    #[must_use]
    pub fn has_listener(&self, target: EventTarget, event_type: &str) -> bool {
        self.listeners
            .get(&target)
            .is_some_and(|list| list.iter().any(|l| l.event_type == event_type))
    }

    fn listener_alive(&self, target: EventTarget, id: ListenerId) -> bool {
        self.listeners
            .get(&target)
            .is_some_and(|list| list.iter().any(|l| l.id == id))
    }

    // ----- Path helpers -------------------------------------------------------------------

    /// *Retarget* `a` against `b`.
    #[must_use]
    pub fn retarget(&self, a: Option<EventTarget>, b: EventTarget) -> Option<EventTarget> {
        let mut a = a?;
        loop {
            let EventTarget::Node(node) = a else {
                return Some(a);
            };
            if !self.is_alive(node) {
                return Some(a);
            }
            let root = self.root(node);
            let Some(host) = self.shadow_host(root) else {
                return Some(a);
            };
            if let EventTarget::Node(b) = b
                && self.is_alive(b)
                && self.is_shadow_including_inclusive_ancestor(root, b)
            {
                return Some(a);
            }
            a = EventTarget::Node(host);
        }
    }

    fn event_parent(&self, target: EventTarget, event: &Event) -> Option<EventTarget> {
        let EventTarget::Node(node) = target else {
            return None;
        };
        let n = self.get(node)?;
        match &n.data {
            NodeData::ShadowRoot(data) => {
                let first_is_inside = event.path.first().is_some_and(|first| {
                    first
                        .invocation_target
                        .node()
                        .is_some_and(|t| self.is_alive(t) && self.root(t) == node)
                });
                if !event.composed && first_is_inside {
                    None
                } else {
                    Some(EventTarget::Node(data.host))
                }
            }
            NodeData::Document(data) => {
                if event.event_type == "load"
                    || !data.has_browsing_context
                    || node != self.document()
                {
                    None
                } else {
                    Some(EventTarget::Window)
                }
            }
            _ => self
                .assigned_slot_of(node)
                .or(n.parent)
                .map(EventTarget::Node),
        }
    }

    fn append_to_path(
        &self,
        event: &mut Event,
        invocation_target: EventTarget,
        shadow_adjusted_target: Option<EventTarget>,
        related_target: Option<EventTarget>,
        slot_in_closed_tree: bool,
    ) {
        let (in_shadow, closed_root) = match invocation_target {
            EventTarget::Node(node) => (
                self.in_shadow_tree(node),
                self.shadow_data(node)
                    .is_some_and(|d| d.mode == ShadowRootMode::Closed),
            ),
            _ => (false, false),
        };
        event.path.push(PathEntry {
            invocation_target,
            invocation_target_in_shadow_tree: in_shadow,
            shadow_adjusted_target,
            related_target,
            root_of_closed_tree: closed_root,
            slot_in_closed_tree,
        });
    }

    fn is_assigned_slottable(&self, target: EventTarget) -> bool {
        target
            .node()
            .is_some_and(|n| self.is_slottable(n) && self.assigned_slot_of(n).is_some())
    }

    fn root_is_shadow(&self, target: Option<EventTarget>) -> bool {
        target
            .and_then(EventTarget::node)
            .is_some_and(|n| self.is_alive(n) && self.in_shadow_tree(n))
    }
}

/// *Dispatch* `event` to `target`. Returns `false` when the event was canceled.
pub fn dispatch<H: EventHost + ?Sized>(
    dom: &mut Dom,
    host: &mut H,
    target: EventTarget,
    event: &mut Event,
) -> bool {
    let mut dispatcher = Dispatcher::begin(dom, host, target, event);
    while let Some(callback) = dispatcher.next_listener(dom, event) {
        host.call_listener(dom, callback, event);
    }
    dispatcher.finish(dom, host, event)
}

/// Where a dispatch is in its capture and bubble passes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stage {
    /// Capturing: the next path index to visit is `index - 1` (counting down).
    Capture(usize),
    /// Bubbling: the next path index to visit (counting up).
    Bubble(usize),
    /// Every path entry was visited.
    Done,
}

/// A dispatch in progress, for hosts whose listener callbacks need the DOM themselves.
///
/// A script engine calling back into the document cannot run inside [`dispatch`], which
/// holds the DOM: [`Dispatcher::begin`] builds the event
/// path, [`Dispatcher::next_listener`] hands out the listeners to call one at a time (the
/// host calls each without holding the DOM, updating the event's propagation and
/// cancelation flags), and [`Dispatcher::finish`] runs the cleanup and activation behaviour.
/// [`dispatch`] is these three steps with an [`EventHost`].
#[derive(Debug, Clone)]
pub struct Dispatcher {
    activation_target: Option<NodeId>,
    legacy_state: LegacyActivationState,
    clear_targets: bool,
    built: bool,
    stage: Stage,
    /// The listeners of the path entry being visited (cloned when it was reached).
    listeners: Vec<Listener>,
    position: usize,
    current: Option<EventTarget>,
    /// The path entry with the target last given to the event (`usize::MAX`: none yet).
    target_entry: usize,
    /// The phase listeners of the current entry are filtered by.
    invoke_phase: EventPhase,
    /// Whether a listener of the event type was found for the current entry.
    found: bool,
    /// While running the legacy `webkit` type fallback: the original type.
    legacy: Option<String>,
}

impl Dispatcher {
    /// Steps 1 to 5 of *dispatch*: build the event path of `event` at `target` (with shadow
    /// retargeting and related-target adjustment) and find the activation target.
    #[allow(clippy::too_many_lines)]
    // One function mirrors the standard's path-building steps.
    pub fn begin<H: EventHost + ?Sized>(
        dom: &mut Dom,
        host: &mut H,
        target: EventTarget,
        event: &mut Event,
    ) -> Self {
        event.dispatching = true;
        let mut activation_target: Option<NodeId> = None;
        let original_related = event.related_target;
        let related = dom.retarget(original_related, target);
        let mut clear_targets = false;
        if Some(target) != related || Some(target) == original_related {
            dom.append_to_path(event, target, Some(target), related, false);
            let is_activation =
                matches!(event.data, EventData::Mouse(_)) && event.event_type == "click";
            if is_activation
                && let Some(node) = target.node()
                && host.has_activation_behavior(dom, node)
            {
                activation_target = Some(node);
            }
            let mut slottable = dom.is_assigned_slottable(target).then_some(target);
            let mut slot_in_closed_tree = false;
            let mut current_target = target;
            let mut parent = dom.event_parent(target, event);
            while let Some(p) = parent {
                if slottable.is_some() {
                    slottable = None;
                    if let Some(pn) = p.node()
                        && dom
                            .shadow_data(dom.root(pn))
                            .is_some_and(|d| d.mode == ShadowRootMode::Closed)
                    {
                        slot_in_closed_tree = true;
                    }
                }
                if dom.is_assigned_slottable(p) {
                    slottable = Some(p);
                }
                let related = dom.retarget(original_related, p);
                let target_root_contains_parent = match (current_target.node(), p) {
                    (Some(t), EventTarget::Node(pn)) => {
                        let root = dom.root(t);
                        dom.is_shadow_including_inclusive_ancestor(root, pn)
                    }
                    _ => false,
                };
                if p == EventTarget::Window || target_root_contains_parent {
                    if is_activation
                        && event.bubbles
                        && activation_target.is_none()
                        && let Some(pn) = p.node()
                        && host.has_activation_behavior(dom, pn)
                    {
                        activation_target = Some(pn);
                    }
                    dom.append_to_path(event, p, None, related, slot_in_closed_tree);
                } else if Some(p) == related {
                    parent = None;
                } else {
                    current_target = p;
                    if is_activation
                        && activation_target.is_none()
                        && let Some(pn) = p.node()
                        && host.has_activation_behavior(dom, pn)
                    {
                        activation_target = Some(pn);
                    }
                    dom.append_to_path(event, p, Some(p), related, slot_in_closed_tree);
                }
                if parent.is_some() {
                    parent = dom.event_parent(p, event);
                }
                slot_in_closed_tree = false;
            }
            if let Some(clear) = event
                .path
                .iter()
                .rev()
                .find(|e| e.shadow_adjusted_target.is_some())
            {
                clear_targets = dom.root_is_shadow(clear.shadow_adjusted_target)
                    || dom.root_is_shadow(clear.related_target);
            }
            let legacy_state = activation_target.map_or(LegacyActivationState::None, |at| {
                host.legacy_pre_activation(dom, at)
            });
            let len = event.path.len();
            return Self {
                activation_target,
                legacy_state,
                clear_targets,
                built: true,
                stage: Stage::Capture(len),
                listeners: Vec::new(),
                position: 0,
                current: None,
                target_entry: usize::MAX,
                invoke_phase: EventPhase::Capturing,
                found: false,
                legacy: None,
            };
        }
        Self {
            activation_target: None,
            legacy_state: LegacyActivationState::None,
            clear_targets: false,
            built: false,
            stage: Stage::Done,
            listeners: Vec::new(),
            position: 0,
            current: None,
            target_entry: usize::MAX,
            invoke_phase: EventPhase::None,
            found: false,
            legacy: None,
        }
    }

    /// The next listener callback to call, with the event's phase, target, current target
    /// and passive flag set for it; `None` when every listener ran (or propagation
    /// stopped). Listeners registered with `once` are removed before they are handed out.
    pub fn next_listener(&mut self, dom: &mut Dom, event: &mut Event) -> Option<ListenerCallback> {
        event.in_passive_listener = false;
        loop {
            if event.stop_immediate_propagation {
                self.position = self.listeners.len();
            }
            while let Some(listener) = self.listeners.get(self.position) {
                self.position += 1;
                let Some(current) = self.current else {
                    break;
                };
                if !dom.listener_alive(current, listener.id)
                    || listener.event_type != event.event_type
                {
                    continue;
                }
                self.found = true;
                if (self.invoke_phase == EventPhase::Capturing && !listener.capture)
                    || (self.invoke_phase == EventPhase::Bubbling && listener.capture)
                {
                    continue;
                }
                if listener.once {
                    dom.remove_listener_by_id(current, listener.id);
                }
                event.in_passive_listener = listener.passive;
                return Some(listener.callback);
            }
            // The current entry's listeners are done: try the legacy type once, then move
            // on to the next entry.
            if let Some(original) = self.legacy.take() {
                event.event_type = original;
            } else if !self.found
                && event.is_trusted
                && self.current.is_some()
                && let Some(legacy) = legacy_type(&event.event_type)
            {
                self.legacy = Some(std::mem::replace(&mut event.event_type, legacy.to_string()));
                self.position = 0;
                continue;
            }
            if !self.advance(dom, event) {
                return None;
            }
        }
    }

    /// Move to the next path entry that is visited, loading its listeners. Returns `false`
    /// when the passes are over.
    fn advance(&mut self, dom: &Dom, event: &mut Event) -> bool {
        self.listeners.clear();
        self.position = 0;
        self.found = false;
        self.current = None;
        loop {
            let (index, phase) = match self.stage {
                Stage::Done => return false,
                Stage::Capture(0) => {
                    self.stage = Stage::Bubble(0);
                    continue;
                }
                Stage::Capture(next) => {
                    let index = next - 1;
                    self.stage = Stage::Capture(index);
                    event.phase = if event.path[index].shadow_adjusted_target.is_some() {
                        EventPhase::AtTarget
                    } else {
                        EventPhase::Capturing
                    };
                    (index, EventPhase::Capturing)
                }
                Stage::Bubble(index) => {
                    if index >= event.path.len() {
                        self.stage = Stage::Done;
                        return false;
                    }
                    self.stage = Stage::Bubble(index + 1);
                    if event.path[index].shadow_adjusted_target.is_some() {
                        event.phase = EventPhase::AtTarget;
                    } else {
                        if !event.bubbles {
                            continue;
                        }
                        event.phase = EventPhase::Bubbling;
                    }
                    (index, EventPhase::Bubbling)
                }
            };
            // The last entry up to this one with a target: the same as for the entry before
            // (each with a target is visited), unless that one came after this one.
            if event.path[index].shadow_adjusted_target.is_some() {
                self.target_entry = index;
            } else if self.target_entry > index {
                self.target_entry = event.path[..=index]
                    .iter()
                    .rposition(|e| e.shadow_adjusted_target.is_some())
                    .unwrap_or(usize::MAX);
            }
            event.target = event
                .path
                .get(self.target_entry)
                .and_then(|e| e.shadow_adjusted_target);
            event.related_target = event.path[index].related_target;
            if event.stop_propagation {
                continue;
            }
            let current = event.path[index].invocation_target;
            event.current_target = Some(current);
            self.current = Some(current);
            self.invoke_phase = phase;
            // (Most of those of a document are for other events.)
            let (name, legacy) = (&*event.event_type, legacy_type(&event.event_type));
            let is_for_it = |listener: &&Listener| {
                listener.event_type == name || Some(&*listener.event_type) == legacy
            };
            if let Some(listeners) = dom.listeners.get(&current) {
                self.listeners
                    .extend(listeners.iter().filter(is_for_it).cloned());
            }
            return true;
        }
    }

    /// The last steps of *dispatch*: reset the event's dispatch state and run the
    /// activation behaviour (or the legacy-canceled-activation behaviour). Returns `false`
    /// when the event was canceled.
    pub fn finish<H: EventHost + ?Sized>(
        self,
        dom: &mut Dom,
        host: &mut H,
        event: &mut Event,
    ) -> bool {
        if let Some(original) = self.legacy {
            event.event_type = original;
        }
        event.phase = EventPhase::None;
        event.current_target = None;
        event.path.clear();
        event.dispatching = false;
        event.stop_propagation = false;
        event.stop_immediate_propagation = false;
        event.in_passive_listener = false;
        if !self.built {
            return !event.canceled;
        }
        if self.clear_targets {
            event.target = None;
            event.related_target = None;
        }
        if let Some(at) = self.activation_target
            && dom.is_alive(at)
        {
            if event.canceled {
                host.legacy_canceled_activation(dom, at, self.legacy_state);
            } else {
                host.activation_behavior(dom, at, event);
            }
        }
        !event.canceled
    }
}

/// The legacy type a trusted animation or transition event falls back to when nothing
/// listens for its own type.
fn legacy_type(event_type: &str) -> Option<&'static str> {
    match event_type {
        "animationend" => Some("webkitAnimationEnd"),
        "animationiteration" => Some("webkitAnimationIteration"),
        "animationstart" => Some("webkitAnimationStart"),
        "transitionend" => Some("webkitTransitionEnd"),
        _ => None,
    }
}

/// `dispatchEvent(event)` as scripts call it: the event becomes untrusted, and dispatching
/// an event that is being dispatched or was never initialized throws.
///
/// # Errors
///
/// * [`DomError::InvalidState`] when the event's dispatch flag is set or its initialized
///   flag is not.
pub fn dispatch_event<H: EventHost + ?Sized>(
    dom: &mut Dom,
    host: &mut H,
    target: EventTarget,
    event: &mut Event,
) -> Result<bool, crate::error::DomError> {
    if event.dispatching || !event.initialized {
        return Err(crate::error::DomError::InvalidState);
    }
    event.is_trusted = false;
    Ok(dispatch(dom, host, target, event))
}

/// *Fire an event* named `event_type` at `target` (an untrusted-flag-free, trusted event with
/// the given init). Returns `false` when canceled.
pub fn fire_event<H: EventHost + ?Sized>(
    dom: &mut Dom,
    host: &mut H,
    target: EventTarget,
    event_type: &str,
    init: EventInit,
) -> bool {
    let mut event = Event::new(event_type, init);
    event.is_trusted = true;
    dispatch(dom, host, target, &mut event)
}

/// The built-in HTML activation behaviours.
///
/// They follow hyperlinks, toggle checkboxes and radio buttons (firing `input` and
/// `change`), submit and reset forms, toggle `details` from its `summary`, and forward label
/// clicks.
pub fn builtin_activation_behavior<H: EventHost + ?Sized>(
    dom: &mut Dom,
    host: &mut H,
    target: NodeId,
    event: &Event,
) {
    if dom.is_html_element(target, "input") {
        input_activation_behavior(dom, host, target);
    } else if dom.is_html_element(target, "button") {
        button_activation_behavior(dom, target);
    } else {
        other_activation_behavior(dom, host, target, event);
    }
}

fn submit_or_reset(dom: &mut Dom, control: NodeId, reset: bool) {
    let Some(form) = dom.form_owner(control) else {
        return;
    };
    if reset {
        dom.reset_form(form);
    } else if dom.is_connected(control) {
        dom.activations.push(Activation::SubmitForm {
            form,
            submitter: Some(control),
        });
    }
}

fn input_activation_behavior<H: EventHost + ?Sized>(dom: &mut Dom, host: &mut H, target: NodeId) {
    if dom.is_actually_disabled(target) {
        return;
    }
    match dom.input_type(target).as_str() {
        "checkbox" | "radio" => {
            if !dom.is_connected(target) {
                return;
            }
            let input_init = EventInit {
                bubbles: true,
                composed: true,
                ..EventInit::default()
            };
            fire_event(dom, host, EventTarget::Node(target), "input", input_init);
            let change_init = EventInit {
                bubbles: true,
                ..EventInit::default()
            };
            fire_event(dom, host, EventTarget::Node(target), "change", change_init);
        }
        "submit" | "image" => submit_or_reset(dom, target, false),
        "reset" => submit_or_reset(dom, target, true),
        _ => {}
    }
}

fn button_activation_behavior(dom: &mut Dom, target: NodeId) {
    if dom.is_actually_disabled(target) {
        return;
    }
    let kind = dom
        .attr(target, "type")
        .map_or_default(str::to_ascii_lowercase);
    match kind.as_str() {
        "reset" => submit_or_reset(dom, target, true),
        "button" => {}
        _ => submit_or_reset(dom, target, false),
    }
}

fn other_activation_behavior<H: EventHost + ?Sized>(
    dom: &mut Dom,
    host: &mut H,
    target: NodeId,
    event: &Event,
) {
    if dom.is_html_element(target, "a") || dom.is_html_element(target, "area") {
        if dom.has_attr(target, "href") && dom.is_connected(target) {
            dom.activations.push(Activation::FollowHyperlink(target));
        }
        return;
    }
    if dom.is_html_element(target, "summary") {
        if let Some(details) = dom.summary_details(target) {
            let open = dom.has_attr(details, "open");
            if open {
                dom.remove_attr(details, "open");
            } else {
                dom.set_attr(details, "open", "");
            }
        }
        return;
    }
    if dom.is_html_element(target, "label")
        && let Some(control) = dom.labeled_control(target)
    {
        let inside_control = event
            .target()
            .and_then(EventTarget::node)
            .is_some_and(|t| dom.is_alive(t) && dom.is_inclusive_ancestor(control, t));
        if !inside_control {
            let mut click = Event::mouse(
                "click",
                EventInit {
                    bubbles: true,
                    cancelable: true,
                    composed: true,
                },
                MouseEventData::default(),
                None,
            );
            dispatch(dom, host, EventTarget::Node(control), &mut click);
        }
    }
}

impl Dom {
    /// Whether `target` has a built-in activation behaviour.
    #[must_use]
    pub fn has_builtin_activation_behavior(&self, target: NodeId) -> bool {
        if !self.is_html_namespace(target) {
            return false;
        }
        match self.local_name(target).unwrap_or("") {
            "a" | "area" => self.has_attr(target, "href"),
            "button" | "label" => true,
            "input" => matches!(
                self.input_type(target).as_str(),
                "checkbox" | "radio" | "submit" | "image" | "reset"
            ),
            "summary" => self.summary_details(target).is_some(),
            _ => false,
        }
    }

    /// The built-in legacy-pre-activation behaviour (checkboxes and radio buttons).
    pub fn builtin_legacy_pre_activation(&mut self, target: NodeId) -> LegacyActivationState {
        if !self.is_html_element(target, "input") || self.is_actually_disabled(target) {
            return LegacyActivationState::None;
        }
        match self.input_type(target).as_str() {
            "checkbox" => {
                let checked = self.checkedness(target);
                let indeterminate = self.indeterminate(target);
                self.set_checked(target, !checked);
                self.set_indeterminate(target, false);
                LegacyActivationState::Checkbox {
                    checked,
                    indeterminate,
                }
            }
            "radio" => {
                let checked = self.checkedness(target);
                let previous = self
                    .radio_group(target)
                    .into_iter()
                    .find(|&r| r != target && self.checkedness(r));
                self.set_checked(target, true);
                LegacyActivationState::Radio { checked, previous }
            }
            _ => LegacyActivationState::None,
        }
    }

    /// The built-in legacy-canceled-activation behaviour.
    pub fn builtin_legacy_canceled_activation(
        &mut self,
        target: NodeId,
        state: LegacyActivationState,
    ) {
        match state {
            LegacyActivationState::None => {}
            LegacyActivationState::Checkbox {
                checked,
                indeterminate,
            } => {
                self.set_checked(target, checked);
                self.set_indeterminate(target, indeterminate);
            }
            LegacyActivationState::Radio { checked, previous } => match previous {
                Some(previous)
                    if self.is_alive(previous) && self.radio_group(target).contains(&previous) =>
                {
                    self.set_checked(previous, true);
                }
                _ => self.set_checked(target, checked),
            },
        }
    }

    /// Host requests produced by activation behaviours and connected scripts since the last
    /// call.
    pub fn take_activations(&mut self) -> Vec<Activation> {
        std::mem::take(&mut self.activations)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shadow::AttachShadowInit;

    /// Records (callback, current target, phase) and runs per-callback actions.
    #[derive(Default)]
    struct Recorder {
        log: Vec<(u64, Option<EventTarget>, EventPhase)>,
        stop_at: Option<u64>,
        stop_immediate_at: Option<u64>,
        prevent_at: Option<u64>,
    }

    impl EventHost for Recorder {
        fn call_listener(&mut self, _dom: &mut Dom, callback: ListenerCallback, event: &mut Event) {
            self.log
                .push((callback.0, event.current_target(), event.event_phase()));
            if self.stop_at == Some(callback.0) {
                event.stop_propagation();
            }
            if self.stop_immediate_at == Some(callback.0) {
                event.stop_immediate_propagation();
            }
            if self.prevent_at == Some(callback.0) {
                event.prevent_default();
            }
        }
    }

    type SeenLog =
        std::rc::Rc<std::cell::RefCell<Vec<(u64, Option<EventTarget>, Vec<EventTarget>)>>>;

    struct Seen(SeenLog);

    impl EventHost for Seen {
        fn call_listener(&mut self, _: &mut Dom, cb: ListenerCallback, event: &mut Event) {
            self.0
                .borrow_mut()
                .push((cb.0, event.target(), event.composed_path()));
        }
    }

    struct Paths(Vec<Vec<EventTarget>>);

    impl EventHost for Paths {
        fn call_listener(&mut self, _: &mut Dom, _: ListenerCallback, event: &mut Event) {
            self.0.push(event.composed_path());
        }
    }

    struct Types(Vec<String>, bool);

    impl EventHost for Types {
        fn call_listener(&mut self, _: &mut Dom, _: ListenerCallback, event: &mut Event) {
            self.0.push(event.event_type.clone());
            if self.1 && event.event_type == "click" {
                event.prevent_default();
            }
        }
    }

    fn tree() -> (Dom, NodeId, NodeId, NodeId) {
        let mut dom = Dom::new();
        let doc = dom.document();
        let html = dom.create_element(doc, "html").unwrap();
        dom.append_child(doc, html).unwrap();
        let child = dom.create_element(doc, "div").unwrap();
        dom.append_child(html, child).unwrap();
        (dom, doc, html, child)
    }

    fn listen(dom: &mut Dom, target: NodeId, id: u64, capture: bool) {
        dom.add_event_listener(
            EventTarget::Node(target),
            "x",
            ListenerCallback(id),
            ListenerOptions {
                capture,
                ..ListenerOptions::default()
            },
        );
    }

    #[test]
    fn capture_target_bubble_order() {
        let (mut dom, doc, html, child) = tree();
        dom.add_event_listener(
            EventTarget::Window,
            "x",
            ListenerCallback(0),
            ListenerOptions::default(),
        );
        listen(&mut dom, html, 1, true);
        listen(&mut dom, html, 2, false);
        listen(&mut dom, child, 3, false);
        listen(&mut dom, child, 4, true);
        listen(&mut dom, doc, 5, false);
        let mut host = Recorder::default();
        let mut event = Event::new(
            "x",
            EventInit {
                bubbles: true,
                ..EventInit::default()
            },
        );
        assert!(dispatch(
            &mut dom,
            &mut host,
            EventTarget::Node(child),
            &mut event
        ));
        let order: Vec<u64> = host.log.iter().map(|l| l.0).collect();
        // At the target, capture listeners run in the capturing pass.
        assert_eq!(order, vec![1, 4, 3, 2, 5, 0]);
        assert_eq!(host.log[1].2, EventPhase::AtTarget);
        assert_eq!(host.log[0].2, EventPhase::Capturing);
        assert_eq!(host.log[3].2, EventPhase::Bubbling);
        assert_eq!(event.event_phase(), EventPhase::None);
        assert_eq!(event.current_target(), None);
        assert_eq!(event.target(), Some(EventTarget::Node(child)));
    }

    #[test]
    fn non_bubbling_and_stop_propagation() {
        let (mut dom, _, html, child) = tree();
        listen(&mut dom, html, 1, false);
        listen(&mut dom, child, 2, false);
        listen(&mut dom, child, 3, false);
        let mut host = Recorder::default();
        let mut event = Event::new("x", EventInit::default());
        dispatch(&mut dom, &mut host, EventTarget::Node(child), &mut event);
        assert_eq!(host.log.iter().map(|l| l.0).collect::<Vec<_>>(), vec![2, 3]);
        let mut host = Recorder {
            stop_immediate_at: Some(2),
            ..Recorder::default()
        };
        let mut event = Event::new(
            "x",
            EventInit {
                bubbles: true,
                ..EventInit::default()
            },
        );
        dispatch(&mut dom, &mut host, EventTarget::Node(child), &mut event);
        assert_eq!(host.log.iter().map(|l| l.0).collect::<Vec<_>>(), vec![2]);
        let mut host = Recorder {
            stop_at: Some(2),
            ..Recorder::default()
        };
        let mut event = Event::new(
            "x",
            EventInit {
                bubbles: true,
                ..EventInit::default()
            },
        );
        dispatch(&mut dom, &mut host, EventTarget::Node(child), &mut event);
        assert_eq!(host.log.iter().map(|l| l.0).collect::<Vec<_>>(), vec![2, 3]);
        assert!(!event.cancel_bubble());
    }

    #[test]
    fn prevent_default_and_passive() {
        let (mut dom, _, html, child) = tree();
        listen(&mut dom, child, 1, false);
        dom.add_event_listener(
            EventTarget::Node(html),
            "x",
            ListenerCallback(2),
            ListenerOptions {
                passive: Some(true),
                ..ListenerOptions::default()
            },
        );
        let mut host = Recorder {
            prevent_at: Some(2),
            ..Recorder::default()
        };
        let mut event = Event::new(
            "x",
            EventInit {
                bubbles: true,
                cancelable: true,
                composed: false,
            },
        );
        assert!(dispatch(
            &mut dom,
            &mut host,
            EventTarget::Node(child),
            &mut event
        ));
        let mut host = Recorder {
            prevent_at: Some(1),
            ..Recorder::default()
        };
        let mut event = Event::new(
            "x",
            EventInit {
                bubbles: true,
                cancelable: true,
                composed: false,
            },
        );
        assert!(!dispatch(
            &mut dom,
            &mut host,
            EventTarget::Node(child),
            &mut event
        ));
        assert!(event.default_prevented());
        let mut event = Event::new("x", EventInit::default());
        event.prevent_default();
        assert!(!event.default_prevented());
    }

    #[test]
    fn once_and_duplicates() {
        let (mut dom, _, _, child) = tree();
        let target = EventTarget::Node(child);
        let once = ListenerOptions {
            once: true,
            ..ListenerOptions::default()
        };
        assert!(
            dom.add_event_listener(target, "x", ListenerCallback(1), once)
                .is_some()
        );
        assert!(
            dom.add_event_listener(target, "x", ListenerCallback(1), once)
                .is_none()
        );
        let mut host = Recorder::default();
        dispatch(
            &mut dom,
            &mut host,
            target,
            &mut Event::new("x", EventInit::default()),
        );
        dispatch(
            &mut dom,
            &mut host,
            target,
            &mut Event::new("x", EventInit::default()),
        );
        assert_eq!(host.log.len(), 1);
        assert!(!dom.has_listener(target, "x"));
    }

    #[test]
    fn default_passive_for_wheel_on_document() {
        let (dom, doc, _, child) = tree();
        assert!(dom.default_passive_value("wheel", EventTarget::Node(doc)));
        assert!(dom.default_passive_value("touchstart", EventTarget::Window));
        assert!(!dom.default_passive_value("wheel", EventTarget::Node(child)));
        assert!(!dom.default_passive_value("click", EventTarget::Node(doc)));
    }

    #[test]
    fn shadow_retargeting_and_composed_path() {
        let (mut dom, doc, html, host_el) = tree();
        let shadow = dom
            .attach_shadow(host_el, AttachShadowInit::default())
            .unwrap();
        let inner = dom.create_element(doc, "span").unwrap();
        dom.append_child(shadow, inner).unwrap();
        let target_seen = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        listen(&mut dom, html, 1, false);
        listen(&mut dom, inner, 2, false);
        let mut host = Seen(target_seen.clone());
        let mut event = Event::new(
            "x",
            EventInit {
                bubbles: true,
                composed: true,
                cancelable: false,
            },
        );
        dispatch(&mut dom, &mut host, EventTarget::Node(inner), &mut event);
        let seen = target_seen.borrow();
        assert_eq!(seen[0].1, Some(EventTarget::Node(inner)));
        assert_eq!(seen[1].1, Some(EventTarget::Node(host_el)));
        assert_eq!(
            seen[0].2,
            vec![
                EventTarget::Node(inner),
                EventTarget::Node(shadow),
                EventTarget::Node(host_el),
                EventTarget::Node(html),
                EventTarget::Node(doc),
                EventTarget::Window,
            ]
        );
        drop(seen);
        // Not composed: stops at the shadow root.
        target_seen.borrow_mut().clear();
        let mut event = Event::new(
            "x",
            EventInit {
                bubbles: true,
                ..EventInit::default()
            },
        );
        dispatch(&mut dom, &mut host, EventTarget::Node(inner), &mut event);
        assert_eq!(target_seen.borrow().len(), 1);
        // After dispatch the target is cleared because it was in a shadow tree.
        assert_eq!(event.target(), None);
    }

    #[test]
    fn closed_shadow_root_hidden_from_outer_composed_path() {
        let (mut dom, doc, html, host_el) = tree();
        let shadow = dom
            .attach_shadow(
                host_el,
                AttachShadowInit {
                    mode: ShadowRootMode::Closed,
                    ..AttachShadowInit::default()
                },
            )
            .unwrap();
        let inner = dom.create_element(doc, "span").unwrap();
        dom.append_child(shadow, inner).unwrap();
        listen(&mut dom, html, 1, false);
        let mut host = Paths(Vec::new());
        let mut event = Event::new(
            "x",
            EventInit {
                bubbles: true,
                composed: true,
                cancelable: false,
            },
        );
        dispatch(&mut dom, &mut host, EventTarget::Node(inner), &mut event);
        assert_eq!(
            host.0[0],
            vec![
                EventTarget::Node(host_el),
                EventTarget::Node(html),
                EventTarget::Node(doc),
                EventTarget::Window,
            ]
        );
    }

    #[test]
    fn related_target_retargeting_stops_at_common_root() {
        let (mut dom, doc, _, host_el) = tree();
        let shadow = dom
            .attach_shadow(host_el, AttachShadowInit::default())
            .unwrap();
        let a = dom.create_element(doc, "a").unwrap();
        let b = dom.create_element(doc, "b").unwrap();
        dom.append_child(shadow, a).unwrap();
        dom.append_child(shadow, b).unwrap();
        listen(&mut dom, host_el, 1, false);
        listen(&mut dom, a, 2, false);
        let mut host = Recorder::default();
        let mut event = Event::mouse(
            "x",
            EventInit {
                bubbles: true,
                composed: true,
                cancelable: false,
            },
            MouseEventData::default(),
            Some(EventTarget::Node(b)),
        );
        dispatch(&mut dom, &mut host, EventTarget::Node(a), &mut event);
        // The host sees target == relatedTarget (both retarget to it), so the path stops.
        assert_eq!(host.log.iter().map(|l| l.0).collect::<Vec<_>>(), vec![2]);
    }

    #[test]
    fn checkbox_activation_and_cancel() {
        let (mut dom, doc, html, _) = tree();
        let input = dom.create_element(doc, "input").unwrap();
        dom.set_attribute(input, "type", "checkbox").unwrap();
        dom.append_child(html, input).unwrap();
        for t in ["click", "input", "change"] {
            dom.add_event_listener(
                EventTarget::Node(input),
                t,
                ListenerCallback(1),
                ListenerOptions::default(),
            );
        }
        let mut host = Types(Vec::new(), false);
        let mut click = Event::mouse(
            "click",
            EventInit {
                bubbles: true,
                cancelable: true,
                composed: true,
            },
            MouseEventData::default(),
            None,
        );
        dispatch(&mut dom, &mut host, EventTarget::Node(input), &mut click);
        assert!(dom.checkedness(input));
        assert_eq!(host.0, vec!["click", "input", "change"]);
        let mut host = Types(Vec::new(), true);
        let mut click = Event::mouse(
            "click",
            EventInit {
                bubbles: true,
                cancelable: true,
                composed: true,
            },
            MouseEventData::default(),
            None,
        );
        dispatch(&mut dom, &mut host, EventTarget::Node(input), &mut click);
        assert!(dom.checkedness(input), "canceled click restores the state");
        assert_eq!(host.0, vec!["click"]);
    }

    #[test]
    fn link_activation_is_reported() {
        let (mut dom, doc, html, _) = tree();
        let a = dom.create_element(doc, "a").unwrap();
        dom.set_attribute(a, "href", "/x").unwrap();
        let span = dom.create_element(doc, "span").unwrap();
        dom.append_child(a, span).unwrap();
        dom.append_child(html, a).unwrap();
        let mut host = Recorder::default();
        let mut click = Event::mouse(
            "click",
            EventInit {
                bubbles: true,
                cancelable: true,
                composed: true,
            },
            MouseEventData::default(),
            None,
        );
        dispatch(&mut dom, &mut host, EventTarget::Node(span), &mut click);
        assert_eq!(dom.take_activations(), vec![Activation::FollowHyperlink(a)]);
    }

    #[test]
    fn init_event_and_modifiers() {
        let mut event = Event::uninitialized(EventData::Plain);
        assert!(!event.is_initialized());
        event.init_event("y", true, true);
        assert!(event.is_initialized() && event.bubbles && event.cancelable);
        let key = Event::with_data(
            "keydown",
            EventInit::default(),
            EventData::Keyboard(KeyboardEventData {
                key: "a".into(),
                modifiers: Modifiers {
                    shift: true,
                    ..Modifiers::default()
                },
                ..KeyboardEventData::default()
            }),
        );
        assert!(key.get_modifier_state("Shift"));
        assert!(!key.get_modifier_state("Control"));
        assert_eq!(key.data.interface(), "KeyboardEvent");
    }

    #[test]
    fn dispatcher_steps_let_the_host_mutate_between_listeners() {
        let mut dom = Dom::new();
        let doc = dom.document();
        let html = dom.create_element(doc, "html").unwrap();
        dom.append_child(doc, html).unwrap();
        let div = dom.create_element(doc, "div").unwrap();
        dom.append_child(html, div).unwrap();
        let opts = |capture, once| ListenerOptions {
            capture,
            passive: None,
            once,
        };
        let html_t = EventTarget::Node(html);
        let div_t = EventTarget::Node(div);
        dom.add_event_listener(html_t, "x", ListenerCallback(1), opts(true, false));
        dom.add_event_listener(div_t, "x", ListenerCallback(2), opts(false, true));
        dom.add_event_listener(html_t, "x", ListenerCallback(3), opts(false, false));
        let mut event = Event::new(
            "x",
            EventInit {
                bubbles: true,
                ..EventInit::default()
            },
        );
        let mut dispatcher =
            Dispatcher::begin(&mut dom, &mut Recorder::default(), div_t, &mut event);
        let mut seen = Vec::new();
        while let Some(callback) = dispatcher.next_listener(&mut dom, &mut event) {
            seen.push((callback.0, event.event_phase()));
            if callback.0 == 2 {
                // The host removes a listener later in the path between calls.
                dom.remove_event_listener(html_t, "x", ListenerCallback(3), false);
                event.prevent_default();
            }
        }
        assert!(dispatcher.finish(&mut dom, &mut Recorder::default(), &mut event));
        assert_eq!(
            seen,
            vec![(1, EventPhase::Capturing), (2, EventPhase::AtTarget)]
        );
        // `once` removed the target listener; a second dispatch reaches only the capture one.
        let mut recorder = Recorder::default();
        let mut again = Event::new("x", EventInit::default());
        dispatch(&mut dom, &mut recorder, div_t, &mut again);
        assert_eq!(recorder.log.len(), 1);
    }
}
