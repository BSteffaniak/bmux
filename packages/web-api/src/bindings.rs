//! Native bindings of the hot DOM surface: accessors and methods the prelude installs over its
//! own script implementations when the engine has host object wrappers (which carry their node
//! in an internal slot, see [`JsRuntime::host_data`]).
//!
//! Each binding is declared once in [`install`] with its receiver and typed arguments. A
//! binding does the common case in one native call; whenever script state matters (mutation
//! observers, Trusted Types, custom elements, or a receiver that is not a node wrapper) it
//! calls the prelude's script implementation instead, so both always agree. Engines without
//! host objects keep the script implementations.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;
use std::sync::Arc;

use bmux_html_models::{
    DispatchFlags, DomEvent, EventDetail, EventTargetId, ListenOptions, Modifiers, NodeId,
    PointerButton,
};

use crate::natives::{Js, ToJs, number, wrapper_key};
use crate::platform::{State, engine_call};
use crate::runtime::{BoundState, Call, JsError, JsResult, JsRuntime, ListSpec, ValueKind};

/// What the bindings know of the prelude's state.
#[derive(Debug, Default)]
pub struct Bindings {
    /// Script paths are needed: a mutation observer observes, Trusted Types are enforced or
    /// custom elements are defined.
    slow: Cell<bool>,
    /// Scripts made a document of XML, whose elements have other names.
    xml: Cell<bool>,
    /// Nodes whose wrappers have listeners (the prelude's `listened`, a superset).
    listened: RefCell<BTreeSet<NodeId>>,
    /// The event handlers (`onclick`) of nodes and the window by event type: whether the
    /// handler is registered with the document, as a listener with callback 0, or was set to
    /// `null`. (One only given by an attribute is not here until something depends on its place.)
    handlers: RefCell<BTreeMap<EventTargetId, BTreeMap<String, bool>>>,
    /// Node listeners by callback handle (their functions are in their wrapper's hidden
    /// array, so they live and die with it, as script-kept listeners do).
    listeners: RefCell<BTreeMap<u64, Listener>>,
    /// Each node's listener handles, in the order they were added.
    by_node: RefCell<BTreeMap<NodeId, Vec<u64>>>,
    /// The next listener handle (above the prelude's own, which count from 1).
    next_listener: Cell<u64>,
    /// The symbol keying a wrapper's listener functions (an engine persistent handle).
    functions_key: Hidden,
    /// The symbol keying a wrapper's node id (the prelude's `ID`).
    id_key: Hidden,
    /// The wrapper classes (`html` / `svg`: tag to class, and the node kinds' classes).
    classes: Hidden,
    /// Each reflected attribute accessor's attribute and whether it is a presence attribute
    /// (its bound functions' datum indexes this).
    reflected: RefCell<Vec<(String, bool)>>,
    /// The script getter and setter each `accessors` call delegates to.
    accessor_pairs: RefCell<Vec<(Hidden, Hidden)>>,
    /// Each delegating accessor's pair and the name it passes (its datum indexes this).
    accessor_kinds: RefCell<Arc<Vec<(usize, String)>>>,
}

/// The bindings' state behind a bound function's [`BoundState`].
fn state_of(state: &BoundState) -> JsResult<&State> {
    state
        .downcast_ref::<State>()
        .ok_or_else(|| JsError::Message("a binding has no document state".into()))
}

/// A listener the bindings keep.
#[derive(Debug)]
struct Listener {
    node: NodeId,
    kind: String,
    capture: bool,
    once: bool,
    /// Its function's index in the wrapper's hidden array.
    slot: usize,
}

/// An engine value the bindings keep (a `JsRuntime::Persistent`).
#[derive(Default)]
struct Hidden(RefCell<Option<Box<dyn std::any::Any>>>);

impl std::fmt::Debug for Hidden {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Hidden")
    }
}

impl Hidden {
    /// The kept handle as `V` (`None`: none kept; `Err`: one of another type than `P`).
    fn export<P: 'static, V>(&self, value: &impl Fn(&P) -> V) -> Result<Option<V>, ()> {
        self.0
            .borrow()
            .as_ref()
            .map(|b| b.downcast_ref::<P>().map(value).ok_or(()))
            .transpose()
    }

    fn import<P: 'static, V>(v: Option<&V>, persist: &impl Fn(&V) -> P) -> Self {
        Self(RefCell::new(
            v.map(|v| Box::new(persist(v)) as Box<dyn std::any::Any>),
        ))
    }
}

/// What the bindings record while the prelude's definitions run, as a realm image of them
/// keeps it: their tables, with each kept engine handle as a value `V` (see
/// [`Bindings::export`]). A document restored from the image starts its bindings from it.
#[derive(Debug, Clone)]
pub struct BindingsImage<V> {
    slow: bool,
    next_listener: u64,
    functions_key: Option<V>,
    id_key: Option<V>,
    classes: Option<V>,
    reflected: Vec<(String, bool)>,
    accessor_pairs: Vec<(Option<V>, Option<V>)>,
    accessor_kinds: Arc<Vec<(usize, String)>>,
}

impl Bindings {
    /// The bindings' state as a realm image of the prelude's definitions keeps it, each kept
    /// handle (an engine persistent `P`) as `value` gives it. `None` when they hold anything
    /// of a document (listeners, handlers: never there after the definitions alone) or a
    /// handle of another type.
    pub fn export<P: 'static, V>(&self, value: impl Fn(&P) -> V) -> Option<BindingsImage<V>> {
        let Self {
            slow,
            xml: _,
            listened,
            handlers,
            listeners,
            by_node,
            next_listener,
            functions_key,
            id_key,
            classes,
            reflected,
            accessor_pairs,
            accessor_kinds,
        } = self;
        let documents = !listened.borrow().is_empty()
            || !handlers.borrow().is_empty()
            || !listeners.borrow().is_empty()
            || !by_node.borrow().is_empty();
        if documents {
            return None;
        }
        let pairs = accessor_pairs
            .borrow()
            .iter()
            .map(|(get, set)| Ok((get.export(&value)?, set.export(&value)?)))
            .collect::<Result<Vec<_>, ()>>()
            .ok()?;
        Some(BindingsImage {
            slow: slow.get(),
            next_listener: next_listener.get(),
            functions_key: functions_key.export(&value).ok()?,
            id_key: id_key.export(&value).ok()?,
            classes: classes.export(&value).ok()?,
            reflected: reflected.borrow().clone(),
            accessor_pairs: pairs,
            accessor_kinds: Arc::clone(&accessor_kinds.borrow()),
        })
    }

    /// Starts a restored document's bindings from `image` ([`Bindings::export`] of the
    /// document captured), each kept value kept again as `persist` makes it.
    pub fn import<P: 'static, V>(&self, image: &BindingsImage<V>, persist: impl Fn(&V) -> P) {
        self.slow.set(image.slow);
        self.next_listener.set(image.next_listener);
        let _ = self.functions_key.0.replace(
            Hidden::import(image.functions_key.as_ref(), &persist)
                .0
                .into_inner(),
        );
        let _ = self.id_key.0.replace(
            Hidden::import(image.id_key.as_ref(), &persist)
                .0
                .into_inner(),
        );
        let _ = self.classes.0.replace(
            Hidden::import(image.classes.as_ref(), &persist)
                .0
                .into_inner(),
        );
        self.reflected.replace(image.reflected.clone());
        self.accessor_pairs.replace(
            image
                .accessor_pairs
                .iter()
                .map(|(get, set)| {
                    (
                        Hidden::import(get.as_ref(), &persist),
                        Hidden::import(set.as_ref(), &persist),
                    )
                })
                .collect(),
        );
        self.accessor_kinds
            .replace(Arc::clone(&image.accessor_kinds));
    }
}

/// The first listener handle the bindings give out.
const FIRST_LISTENER: u64 = 1 << 40;

impl Bindings {
    /// Forgets the listeners of `node` (its wrapper, which held their functions, is gone).
    pub fn drop_listeners(&self, node: NodeId) {
        if let Some(ids) = self.by_node.borrow_mut().remove(&node) {
            let mut listeners = self.listeners.borrow_mut();
            for id in ids {
                listeners.remove(&id);
            }
        }
    }

    /// Forgets the subtree at `root`, about to be released.
    pub fn forget_tree(&self, host: &dyn crate::host::WebHost, root: NodeId) {
        if self.listened.borrow().is_empty() && self.handlers.borrow().is_empty() {
            return;
        }
        let mut stack = vec![root];
        while let Some(node) = stack.pop() {
            self.forget(node);
            stack.extend(host.owned(node));
        }
    }

    /// Forgets a released node.
    fn forget(&self, node: NodeId) {
        self.drop_listeners(node);
        self.listened.borrow_mut().remove(&node);
        self.handlers
            .borrow_mut()
            .remove(&EventTargetId::Node(node));
    }

    /// Whether the event handler of `target` for `kind` is registered (`None`: not known).
    fn handler(&self, target: EventTargetId, kind: &str) -> Option<bool> {
        self.handlers.borrow().get(&target)?.get(kind).copied()
    }
}

/// Registers the event handler of `target` for `kind` as its last listener, unless it is one
/// (`Some(true)`), or removes it: it was set to `null` (`Some(false)`) or its attribute is
/// gone (`None`).
pub fn set_handler(s: &State, target: EventTargetId, kind: &str, on: Option<bool>) {
    let was = {
        let mut handlers = s.bindings.handlers.borrow_mut();
        match on {
            Some(on) => handlers
                .entry(target)
                .or_default()
                .insert(kind.to_owned(), on),
            None => handlers
                .get_mut(&target)
                .and_then(|kinds| kinds.remove(kind)),
        }
    };
    let (was, on) = (was == Some(true), on == Some(true));
    if on && !was {
        s.host.listen(target, kind, 0, ListenOptions::default());
    } else if was && !on {
        s.host.unlisten(target, kind, 0, false);
    }
}

/// Before a listener for `kind` is added to `node`: a handler its attribute gave it is older.
pub fn place_attribute_handler(s: &State, node: NodeId, kind: &str) {
    let target = EventTargetId::Node(node);
    if s.bindings.handler(target, kind).is_none()
        && s.host.attribute(node, &format!("on{kind}")).is_some()
    {
        set_handler(s, target, kind, Some(true));
    }
}

/// Before a listener for `kind` is added to the window: a handler it has from elsewhere
/// ([`window_handler`]) is older.
pub fn place_window_handler<'js, R: JsRuntime<'js>>(rt: &R, s: &State, kind: &str) -> JsResult<()> {
    if s.bindings.handler(EventTargetId::Window, kind).is_none()
        && window_handler(rt, s, &format!("on{kind}"))?
    {
        engine_call(rt, "registerHandler", vec![rt.global(), rt.string(kind)?])?;
    }
    Ok(())
}

/// Whether the window may have a handler `name` (`onload`) that no property set: a function a
/// script declared by that name, or one of an attribute of the body. (Asked at every event that
/// reaches the window, so it calls no script.)
fn window_handler<'js, R: JsRuntime<'js>>(rt: &R, s: &State, name: &str) -> JsResult<bool> {
    let declared = rt.own_value(&rt.global(), name)?;
    Ok(rt.kind(&declared) == ValueKind::Function || body_with(s, name).is_some())
}

/// The body, if it has attribute `name`.
pub fn body_with(s: &State, name: &str) -> Option<NodeId> {
    top_element(s, s.host.document(), "body frameset")
        .filter(|&body| s.host.attribute(body, name).is_some())
}

/// The first element in `document` or, when that is an `html`, the first of its children that is
/// one of the HTML elements in `names` (separated by spaces; none: the first element itself).
pub fn top_element(s: &State, document: NodeId, names: &str) -> Option<NodeId> {
    let is_html = |n: NodeId| {
        let namespace = s.host.namespace(n);
        namespace.as_deref() == Some("http://www.w3.org/1999/xhtml")
    };
    let mut elements = s.host.children(document).into_iter();
    let root = elements.find(|&n| s.host.node_type(n) == Some(1))?;
    if names.is_empty() {
        return Some(root);
    }
    if s.host.tag_name(root).as_deref() != Some("html") || !is_html(root) {
        return None;
    }
    s.host.children(root).into_iter().find(|&n| {
        let tag = s.host.tag_name(n);
        tag.is_some_and(|tag| names.split(' ').any(|name| name == tag)) && is_html(n)
    })
}

/// Whether attribute `name` gives an event handler.
const fn is_handler_attribute(name: &str) -> bool {
    matches!(name.as_bytes(), [b'o' | b'O', b'n' | b'N', _, ..])
}

/// Whether the prelude hears of each change of the attribute `name`: an image loads, a
/// `<details>` tells.
fn is_watched_attribute(name: &str) -> bool {
    matches!(name.len(), 3 | 4 | 6)
        && ["src", "open", "srcset"]
            .iter()
            .any(|watched| name.eq_ignore_ascii_case(watched))
}

/// Sets attribute `name` of `node`, or removes it, by `change`, and has happen what follows.
///
/// # Errors
///
/// * `change` fails.
pub fn change_attribute<'js, R: JsRuntime<'js>>(
    rt: &R,
    s: &State,
    (node, name, set): (NodeId, &str, bool),
    change: impl FnOnce() -> JsResult<()>,
) -> JsResult<()> {
    if !is_watched_attribute(name) {
        change()?;
        return attribute_changed(rt, node, name, set);
    }
    let had = s.host.attribute(node, name).is_some();
    change()?;
    let args = vec![
        rt.number(number(node)),
        rt.string(&name.to_ascii_lowercase())?,
        rt.boolean(had),
        rt.boolean(set),
    ];
    engine_call(rt, "attributeChanged", args).map(|_| ())
}

/// Attribute `name` of `node` was set, or removed: an event handler attribute (`onclick`)
/// sets the handler. (The prelude's `handlerAttribute` knows the wrapper.)
fn attribute_changed<'js, R: JsRuntime<'js>>(
    rt: &R,
    node: NodeId,
    name: &str,
    set: bool,
) -> JsResult<()> {
    if !is_handler_attribute(name) {
        return Ok(());
    }
    let args = vec![
        rt.number(number(node)),
        rt.string(&name[2..].to_ascii_lowercase())?,
        rt.boolean(set),
    ];
    engine_call(rt, "handlerAttribute", args).map(|_| ())
}

/// The node id argument `index` names.
fn node_arg_at<'js, R: JsRuntime<'js>>(
    rt: &R,
    call: &Call<R::Value>,
    index: usize,
) -> JsResult<Option<NodeId>> {
    match call.arg(index) {
        Some(v) => Ok(crate::natives::node(rt.to_number(v)?)),
        None => Ok(None),
    }
}

/// The node id argument 0 names.
fn node_arg<'js, R: JsRuntime<'js>>(rt: &R, call: &Call<R::Value>) -> JsResult<Option<NodeId>> {
    match call.arg(0) {
        Some(v) => Ok(crate::natives::node(rt.to_number(v)?)),
        None => Ok(None),
    }
}

/// The node a binding's receiver wraps.
fn this_node<'js, R: JsRuntime<'js>>(rt: &R, call: &Call<R::Value>) -> Option<NodeId> {
    rt.host_data(&call.this).map(NodeId)
}

/// The prelude's script implementation `name` of a binding, called as the binding was.
fn script<'js, R: JsRuntime<'js>>(rt: &R, name: &str, call: &Call<R::Value>) -> JsResult<R::Value> {
    let engine = rt.get(&rt.global(), "__bmux")?;
    let scripts = rt.get(&engine, "scripts")?;
    let function = rt.get(&scripts, name)?;
    rt.call(&function, call.this.clone(), call.args.clone())
}

/// `String(value)` of argument `index` (`""` for `undefined` and `null` when `nullable`).
fn text_arg<'js, R: JsRuntime<'js>>(
    rt: &R,
    call: &Call<R::Value>,
    index: usize,
    nullable: bool,
) -> JsResult<String> {
    match call.arg(index) {
        None => Ok(if nullable {
            String::new()
        } else {
            "undefined".into()
        }),
        Some(v) if nullable && matches!(rt.kind(v), ValueKind::Undefined | ValueKind::Null) => {
            Ok(String::new())
        }
        Some(v) => rt.to_string(v),
    }
}

/// The wrapper of `node` (`null` for none): the live one, else the prelude makes it.
fn wrap<'js, R: JsRuntime<'js>>(rt: &R, s: &State, node: Option<NodeId>) -> JsResult<Js<R::Value>> {
    let Some(node) = node else {
        return Ok(Js(rt.null()));
    };
    if let Some(wrapper) = rt.wrapper(wrapper_key(s, node)) {
        return Ok(Js(wrapper));
    }
    if !s.bindings.slow.get()
        && let Some(classes) = restore(rt, &s.bindings.classes)?
    {
        return create_wrapper(rt, s, &classes, node).map(Js);
    }
    engine_call(rt, "wrapScript", vec![rt.number(number(node))]).map(Js)
}

/// A new wrapper for `node` of the class the prelude's `wrap` picks (`null` for no node).
fn create_wrapper<'js, R: JsRuntime<'js>>(
    rt: &R,
    s: &State,
    classes: &R::Value,
    node: NodeId,
) -> JsResult<R::Value> {
    let class = match s.host.node_type(node) {
        None => return Ok(rt.null()),
        Some(9) if node == s.host.document() => rt.get(classes, "Document")?,
        Some(3) => rt.get(classes, "Text")?,
        Some(8) => rt.get(classes, "Comment")?,
        Some(11) => rt.get(classes, "DocumentFragment")?,
        Some(1) => {
            let tag = s.host.tag_name(node).unwrap_or_default();
            if tag == "bmux-fragment" {
                rt.get(classes, "DocumentFragment")?
            } else {
                let svg = s.host.namespace(node).as_deref() == Some("http://www.w3.org/2000/svg");
                let table = rt.get(classes, if svg { "svg" } else { "html" })?;
                let class = rt.get(&table, &tag)?;
                if rt.kind(&class) == ValueKind::Function {
                    class
                } else {
                    rt.get(
                        classes,
                        if svg {
                            "SVGGraphicsElement"
                        } else {
                            "HTMLElement"
                        },
                    )?
                }
            }
        }
        // (Rare: other documents, and what only XML has.)
        Some(_) => return engine_call(rt, "wrapScript", vec![rt.number(number(node))]),
    };
    let proto = rt.get(&class, "prototype")?;
    make_wrapper(rt, s, &proto, node)
}

/// A node wrapper: a host object for `node` with prototype `proto` (its class's), carrying
/// the id as the prelude's constructors do, and remembered as the node's.
fn make_wrapper<'js, R: JsRuntime<'js>>(
    rt: &R,
    s: &State,
    proto: &R::Value,
    node: NodeId,
) -> JsResult<R::Value> {
    let Some(wrapper) = rt.new_host_object(proto, node.0) else {
        return Ok(rt.null());
    };
    if let Some(key) = restore(rt, &s.bindings.id_key)? {
        rt.define_hidden(&wrapper, &key, rt.number(number(node)))?;
    }
    rt.set_wrapper(wrapper_key(s, node), &wrapper);
    Ok(wrapper)
}

/// The first element after `node`, or before it.
fn element_beside(s: &State, node: NodeId, is_next: bool) -> Option<NodeId> {
    let beside = |node| {
        if is_next {
            s.host.next_sibling(node)
        } else {
            s.host.previous_sibling(node)
        }
    };
    std::iter::successors(beside(node), |&node| beside(node)).find(|&node| is_element(s, node))
}

/// `text` as a script string, `null` for none.
fn string_or_null<'js, R: JsRuntime<'js>>(rt: &R, text: Option<String>) -> JsResult<Js<R::Value>> {
    text.map_or_else(|| Ok(rt.null()), |text| rt.string(&text))
        .map(Js)
}

/// An array index as a property key, formatted without allocating.
struct Index {
    digits: [u8; 20],
    start: usize,
}

impl Index {
    const fn new(mut value: usize) -> Self {
        let mut digits = [0; 20];
        let mut start = digits.len();
        loop {
            start -= 1;
            #[allow(clippy::cast_possible_truncation)]
            // A decimal digit.
            let digit = (value % 10) as u8;
            digits[start] = b'0' + digit;
            value /= 10;
            if value == 0 {
                break;
            }
        }
        Self { digits, start }
    }

    fn as_str(&self) -> &str {
        // ASCII digits.
        std::str::from_utf8(&self.digits[self.start..]).unwrap_or("0")
    }
}

/// The script value `hidden` keeps.
fn restore<'js, R: JsRuntime<'js>>(rt: &R, hidden: &Hidden) -> JsResult<Option<R::Value>> {
    let store = hidden.0.borrow();
    store
        .as_ref()
        .and_then(|b| b.downcast_ref::<R::Persistent>())
        .map(|handle| rt.restore(handle))
        .transpose()
}

/// An element's `tagName`: its local name, upper-cased in the HTML namespace.
fn tag_name(s: &State, node: NodeId) -> String {
    let tag = s.host.tag_name(node).unwrap_or_default();
    if s.host.namespace(node).as_deref() == Some("http://www.w3.org/1999/xhtml") {
        tag.to_ascii_uppercase()
    } else {
        match s.host.names(node).first() {
            Some(prefix) if !prefix.is_empty() => format!("{prefix}:{tag}"),
            _ => tag,
        }
    }
}

/// The array of `wrapper`'s listener functions (made when `create`), keyed by the
/// prelude's hidden symbol.
fn functions<'js, R: JsRuntime<'js>>(
    rt: &R,
    s: &State,
    wrapper: &R::Value,
    create: bool,
) -> JsResult<Option<R::Value>> {
    let Some(key) = restore(rt, &s.bindings.functions_key)? else {
        return Ok(None);
    };
    let list = rt.get_by(wrapper, &key)?;
    if rt.kind(&list) == ValueKind::Array {
        return Ok(Some(list));
    }
    if !create {
        return Ok(None);
    }
    let list = rt.new_array(Vec::new())?;
    rt.define_hidden(wrapper, &key, list.clone())?;
    Ok(Some(list))
}

/// Listener `id`'s function and record fields, if the bindings keep it.
fn listener_function<'js, R: JsRuntime<'js>>(
    rt: &R,
    s: &State,
    wrapper: &R::Value,
    id: u64,
) -> JsResult<Option<(R::Value, bool)>> {
    let (slot, once) = match s.bindings.listeners.borrow().get(&id) {
        Some(l) => (l.slot, l.once),
        None => return Ok(None),
    };
    let Some(list) = functions(rt, s, wrapper, false)? else {
        return Ok(None);
    };
    Ok(Some((rt.get(&list, Index::new(slot).as_str())?, once)))
}

/// Removes listener `id` of the node `wrapper` wraps: the document stops calling it and its
/// function is let go. Tells the prelude when the node has no listeners left.
fn remove_listener<'js, R: JsRuntime<'js>>(
    rt: &R,
    s: &State,
    wrapper: &R::Value,
    id: u64,
) -> JsResult<()> {
    let Some(l) = s.bindings.listeners.borrow_mut().remove(&id) else {
        return Ok(());
    };
    let empty = {
        let mut by_node = s.bindings.by_node.borrow_mut();
        let ids = by_node.entry(l.node).or_default();
        ids.retain(|&other| other != id);
        let empty = ids.is_empty();
        if empty {
            by_node.remove(&l.node);
        }
        empty
    };
    s.host
        .unlisten(EventTargetId::Node(l.node), &l.kind, id, l.capture);
    if let Some(list) = functions(rt, s, wrapper, false)? {
        rt.set(&list, Index::new(l.slot).as_str(), rt.undefined())?;
    }
    if empty {
        engine_call(rt, "listenersGone", vec![wrapper.clone()])?;
    }
    Ok(())
}

/// The `capture` of a listener options argument (`addEventListener`'s third).
fn capture_of<'js, R: JsRuntime<'js>>(rt: &R, options: Option<&R::Value>) -> JsResult<bool> {
    match options {
        None => Ok(false),
        Some(v) => match rt.kind(v) {
            ValueKind::Boolean => Ok(rt.to_bool(v)),
            ValueKind::Object | ValueKind::Array | ValueKind::Function => {
                Ok(rt.to_bool(&rt.get(v, "capture")?))
            }
            _ => Ok(false),
        },
    }
}

/// The script number of an event target (-2 for the window).
const fn target_number(target: EventTargetId) -> f64 {
    match target {
        EventTargetId::Window => -2.0,
        EventTargetId::Node(node) => number(node),
    }
}

/// The script object of an event target: the window, or the node's wrapper.
fn target_value<'js, R: JsRuntime<'js>>(
    rt: &R,
    s: &State,
    id: EventTargetId,
) -> JsResult<R::Value> {
    match id {
        EventTargetId::Window => Ok(rt.global()),
        EventTargetId::Node(node) => Ok(wrap(rt, s, Some(node))?.0),
    }
}

/// The targets on a dispatch `path` whose event handler for `kind` may still need registering
/// (`idl`: the platform defines that handler property, so only wrappers given one can hold
/// it): the window with a function under the handler's name, nodes with the handler attribute,
/// and (for other types) wrappers with such a function.
fn handler_candidates<'js, R: JsRuntime<'js>>(
    rt: &R,
    s: &State,
    path: &[EventTargetId],
    kind: &str,
    idl: bool,
) -> JsResult<Vec<EventTargetId>> {
    let name = format!("on{kind}");
    let mut out = Vec::new();
    for &id in path {
        if s.bindings.handler(id, kind).is_some() {
            continue;
        }
        let EventTargetId::Node(node) = id else {
            if window_handler(rt, s, &name)? {
                out.push(id);
            }
            continue;
        };
        let candidate = s.host.attribute(node, &name).is_some()
            || (!idl
                && match rt.wrapper(wrapper_key(s, node)) {
                    Some(wrapper) => rt.kind(&rt.get(&wrapper, &name)?) == ValueKind::Function,
                    None => false,
                });
        if candidate {
            out.push(id);
        }
    }
    Ok(out)
}

/// The listeners of a hosted dispatch, one step at a time: the document picks each listener;
/// the prelude calls it.
fn run_dispatch<'js, R: JsRuntime<'js>>(
    rt: &R,
    s: &State,
    engine: &R::Value,
    handle: u64,
    ev: &R::Value,
) -> JsResult<()> {
    let flag = |key: &str| -> JsResult<bool> { Ok(rt.to_bool(&rt.get(ev, key)?)) };
    loop {
        let flags = DispatchFlags {
            stop: flag("_stop")?,
            stop_immediate: flag("_stopNow")?,
            canceled: flag("defaultPrevented")?,
        };
        let Some(step) = s.host.dispatch_next(handle, flags) else {
            break;
        };
        let node = target_value(rt, s, step.current)?;
        if matches!(rt.kind(&node), ValueKind::Null | ValueKind::Undefined) {
            continue;
        }
        rt.set(ev, "currentTarget", node.clone())?;
        let at = match step.target {
            Some(id) => target_value(rt, s, id)?,
            None => rt.null(),
        };
        rt.set(ev, "target", at)?;
        if let Some(related) = step.related
            && rt.kind(&rt.get(ev, "relatedTarget")?) != ValueKind::Undefined
        {
            rt.set(ev, "relatedTarget", target_value(rt, s, related)?)?;
        }
        rt.set(ev, "eventPhase", rt.number(f64::from(step.phase)))?;
        // Capturing handlers do not run (event handlers listen in the other phases).
        if step.callback == 0 && step.phase == 1 {
            continue;
        }
        let passive = rt.boolean(step.passive);
        if let Some((function, once)) = listener_function(rt, s, &node, step.callback)? {
            if once {
                remove_listener(rt, s, &node, step.callback)?;
            }
            let call_function = rt.get(engine, "callFunction")?;
            rt.call(
                &call_function,
                engine.clone(),
                vec![node, function, ev.clone(), passive],
            )?;
            continue;
        }
        #[allow(clippy::cast_precision_loss)]
        // Callback handles count listeners, far below 2^53.
        let callback = rt.number(step.callback as f64);
        let run = rt.get(engine, "runStep")?;
        rt.call(
            &run,
            engine.clone(),
            vec![node, callback, ev.clone(), passive],
        )?;
    }
    Ok(())
}

/// Whether `node` is an element.
fn is_element(s: &State, node: NodeId) -> bool {
    s.host.node_type(node) == Some(1)
}

/// Whether `name` is an attribute name `setAttribute` accepts.
#[must_use]
pub fn valid_attribute_name(name: &str) -> bool {
    !name.is_empty() && !name.contains(|c: char| c.is_whitespace() || "\"'>/=".contains(c))
}

/// Sets attribute `name` of `node`, as `setAttribute` does.
fn set_attribute<'js, R: JsRuntime<'js>>(
    rt: &R,
    s: &State,
    node: NodeId,
    name: &str,
    value: &str,
) -> JsResult<()> {
    if !valid_attribute_name(name) {
        return Err(rt.throw_dom_exception("InvalidCharacterError", "invalid attribute name"));
    }
    change_attribute(rt, s, (node, name, true), || {
        (s.host.set_attribute(node, name, value))
            .map_err(|message| rt.throw_dom_exception("NotFoundError", &message))
    })
}

/// The children `removed` left their parent: release the ones nothing wraps (no wrapper's
/// collection will) and hand the ones with listened wrappers to the prelude to unpin.
fn removed<'js, R: JsRuntime<'js>>(rt: &R, s: &State, removed: Vec<NodeId>) -> JsResult<()> {
    let mut listened = Vec::new();
    let mut freed = Vec::new();
    {
        let listening = s.bindings.listened.borrow();
        for child in removed {
            let mut nodes = vec![child];
            let mut at = 0;
            while at < nodes.len() {
                nodes.extend(s.host.owned(nodes[at]));
                at += 1;
            }
            if !listening.is_empty() && nodes.iter().any(|n| listening.contains(n)) {
                listened.push(rt.number(number(child)));
            } else if !nodes
                .iter()
                .any(|&n| rt.wrapper(wrapper_key(s, n)).is_some())
            {
                freed.push((child, nodes));
            }
        }
    }
    for (child, nodes) in freed {
        for node in nodes {
            s.bindings.forget(node);
        }
        s.host.release(child);
    }
    if !listened.is_empty() {
        let ids = rt.new_array(listened)?;
        engine_call(rt, "repinRemoved", vec![ids])?;
    }
    Ok(())
}

/// The members the bindings replace: prototype (0 `Node`, 1 `Element`, 2 `CharacterData`,
/// 3 `Document`),
/// name, and whether it is a method (else an accessor, with `name.get` / `name.set`).
const BOUND: &[(usize, &str, bool)] = &[
    (0, "nodeType", false),
    (0, "nodeName", false),
    (1, "tagName", false),
    (1, "localName", false),
    (0, "textContent", false),
    (0, "nodeValue", false),
    (2, "data", false),
    (1, "getAttribute", true),
    (1, "hasAttribute", true),
    (1, "setAttribute", true),
    (1, "removeAttribute", true),
    (1, "className", false),
    (1, "id", false),
    (0, "parentNode", false),
    (0, "parentElement", false),
    (0, "firstChild", false),
    (0, "lastChild", false),
    (0, "nextSibling", false),
    (0, "previousSibling", false),
    (0, "isConnected", false),
    (1, "nextElementSibling", false),
    (2, "nextElementSibling", false),
    (1, "previousElementSibling", false),
    (2, "previousElementSibling", false),
    (1, "firstElementChild", false),
    (1, "lastElementChild", false),
    (1, "childElementCount", false),
    (3, "createElement", true),
    (3, "createElementNS", true),
    (3, "createTextNode", true),
    (3, "createComment", true),
];

/// The members bound only when the document dispatches events (node listeners).
const BOUND_HOSTED: &[(usize, &str, bool)] = &[
    (0, "addEventListener", true),
    (0, "removeEventListener", true),
];

/// An own property's getter, setter and value (each `undefined` when it has none) and whether
/// it is enumerable.
struct OwnProperty<V> {
    get: V,
    set: V,
    value: V,
    enumerable: bool,
}

/// `Object.getOwnPropertyDescriptor(object, key)`.
fn own_property<'js, R: JsRuntime<'js>>(
    rt: &R,
    object: &R::Value,
    key: &str,
) -> JsResult<OwnProperty<R::Value>> {
    let reflect = rt.get(&rt.global(), "Reflect")?;
    let describe = rt.get(&reflect, "getOwnPropertyDescriptor")?;
    let d = rt.call(&describe, reflect, vec![object.clone(), rt.string(key)?])?;
    if matches!(rt.kind(&d), ValueKind::Undefined) {
        return Ok(OwnProperty {
            get: rt.undefined(),
            set: rt.undefined(),
            value: rt.undefined(),
            enumerable: false,
        });
    }
    Ok(OwnProperty {
        get: rt.get(&d, "get")?,
        set: rt.get(&d, "set")?,
        value: rt.get(&d, "value")?,
        enumerable: rt.to_bool(&rt.get(&d, "enumerable")?),
    })
}

/// A function value, if `value` is one.
fn function_or_none<'js, R: JsRuntime<'js>>(rt: &R, value: R::Value) -> Option<R::Value> {
    (rt.kind(&value) == ValueKind::Function).then_some(value)
}

/// Calls `this[method](args)` (a script path of a reflected attribute).
fn call_method<'js, R: JsRuntime<'js>>(
    rt: &R,
    this: &R::Value,
    method: &str,
    args: Vec<R::Value>,
) -> JsResult<R::Value> {
    let function = rt.get(this, method)?;
    rt.call(&function, this.clone(), args)
}

/// Defines reflected content attributes `names` on `proto` as native accessors (`boolean`:
/// presence attributes): the prelude's `reflect` / `reflectBool`.
fn reflect<'js, R: JsRuntime<'js>>(
    rt: &R,
    (state, bound): (&State, &BoundState),
    proto: &R::Value,
    names: &[String],
    boolean: bool,
) -> JsResult<()> {
    for name in names {
        let datum = {
            let mut reflected = state.bindings.reflected.borrow_mut();
            reflected.push((name.to_ascii_lowercase(), boolean));
            u32::try_from(reflected.len() - 1).unwrap_or(u32::MAX)
        };
        rt.define_bound_accessor(
            proto,
            name,
            (reflect_get::<R>, reflect_set::<R>),
            bound,
            datum,
        )?;
    }
    Ok(())
}

/// A reflected attribute's entry (see [`Bindings::reflected`]).
fn reflected(s: &State, datum: u32) -> (String, bool) {
    s.bindings
        .reflected
        .borrow()
        .get(datum as usize)
        .cloned()
        .unwrap_or_default()
}

#[allow(clippy::needless_pass_by_value)] // `BoundFn`'s signature.
fn reflect_get<'js, R: JsRuntime<'js>>(
    rt: &R,
    state: &BoundState,
    call: &Call<R::Value>,
    datum: u32,
) -> JsResult<R::Value> {
    let gs = state_of(state)?;
    let (attr, boolean) = reflected(gs, datum);
    let attr = attr.as_str();
    match this_node(rt, call) {
        Some(node) if boolean => Ok(rt.boolean(gs.host.attribute(node, attr).is_some())),
        Some(node) => rt.string(&gs.host.attribute(node, attr).unwrap_or_default()),
        None if boolean => call_method(rt, &call.this, "hasAttribute", vec![rt.string(attr)?]),
        None => {
            let v = call_method(rt, &call.this, "getAttribute", vec![rt.string(attr)?])?;
            if rt.to_bool(&v) { Ok(v) } else { rt.string("") }
        }
    }
}

#[allow(clippy::needless_pass_by_value)] // `BoundFn`'s signature.
fn reflect_set<'js, R: JsRuntime<'js>>(
    rt: &R,
    state: &BoundState,
    call: &Call<R::Value>,
    datum: u32,
) -> JsResult<R::Value> {
    let ss = state_of(state)?;
    let (attr, boolean) = reflected(ss, datum);
    let attr = attr.as_str();
    let value = call.arg(0).cloned().unwrap_or_else(|| rt.undefined());
    let node = this_node(rt, call).filter(|_| !ss.bindings.slow.get());
    match node {
        Some(node) if boolean => {
            let has = ss.host.attribute(node, attr).is_some();
            let want = rt.to_bool(&value);
            if want && !has {
                set_attribute(rt, ss, node, attr, "")?;
            } else if !want && has {
                ss.host.remove_attribute(node, attr);
            }
        }
        Some(node) => {
            let text = rt.to_string(&value)?;
            set_attribute(rt, ss, node, attr, &text)?;
        }
        None if boolean => {
            let want = rt.boolean(rt.to_bool(&value));
            call_method(
                rt,
                &call.this,
                "toggleAttribute",
                vec![rt.string(attr)?, want],
            )?;
        }
        None => {
            call_method(
                rt,
                &call.this,
                "setAttribute",
                vec![rt.string(attr)?, value],
            )?;
        }
    }
    Ok(rt.undefined())
}

/// A delegating accessor's script function and the name it passes (see
/// [`Bindings::accessor_kinds`]); `setter` picks the pair's setter.
fn delegate<'js, R: JsRuntime<'js>>(
    rt: &R,
    s: &State,
    datum: u32,
    setter: bool,
) -> JsResult<(R::Value, R::Value)> {
    let (pair, kind) = s
        .bindings
        .accessor_kinds
        .borrow()
        .get(datum as usize)
        .cloned()
        .unwrap_or_default();
    let pairs = s.bindings.accessor_pairs.borrow();
    let function = pairs
        .get(pair)
        .map(|(get, set)| restore(rt, if setter { set } else { get }))
        .transpose()?
        .flatten()
        .unwrap_or_else(|| rt.undefined());
    Ok((function, rt.string(&kind)?))
}

fn delegate_get<'js, R: JsRuntime<'js>>(
    rt: &R,
    state: &BoundState,
    call: &Call<R::Value>,
    datum: u32,
) -> JsResult<R::Value> {
    let s = state_of(state)?;
    let (get, kind) = delegate(rt, s, datum, false)?;
    rt.call(&get, call.this.clone(), vec![kind])
}

fn delegate_set<'js, R: JsRuntime<'js>>(
    rt: &R,
    state: &BoundState,
    call: &Call<R::Value>,
    datum: u32,
) -> JsResult<R::Value> {
    let s = state_of(state)?;
    let (set, kind) = delegate(rt, s, datum, true)?;
    let value = call.arg(0).cloned().unwrap_or_else(|| rt.undefined());
    rt.call(&set, call.this.clone(), vec![kind, value])
}

/// Installs the bindings as `table.bind`.
///
/// # Errors
///
/// * A function cannot be created.
#[allow(clippy::too_many_lines)]
// One table keeps the bound surface reviewable in one place.
pub fn install<'js, R: JsRuntime<'js>>(
    rt: &R,
    state: &Rc<State>,
    table: &R::Value,
) -> JsResult<()> {
    let bind = rt.new_object()?;
    // Every binding is a bound function of the document's state (no closure each).
    let bound: BoundState = Rc::clone(state) as BoundState;
    // `binding!(name, |s, rt, call| body)`: `body` gives a `JsResult` of something `ToJs`.
    // `bound!(name, script, |s, rt, call, node| body)`: a binding on a node wrapper, which
    // falls back to the prelude's `script` implementation on slow paths.
    macro_rules! binding {
        ($name:literal, |$s:ident, $bs:ident, $rt:ident, $call:ident| $body:expr) => {{
            fn native<'js, R: JsRuntime<'js>>(
                $rt: &R,
                $bs: &BoundState,
                $call: &Call<R::Value>,
                _: u32,
            ) -> JsResult<R::Value> {
                let $s = state_of($bs)?;
                crate::probe::native_called($name);
                #[allow(clippy::redundant_closure_call)]
                // The closure lets a body `return` early.
                let value = (|| $body)();
                ToJs::to_js(value?, $rt)
            }
            rt.define_bound_method(&bind, $name, 0, native::<R>, &bound, 0)?;
        }};
        ($name:literal, |$s:ident, $rt:ident, $call:ident| $body:expr) => {{
            fn native<'js, R: JsRuntime<'js>>(
                $rt: &R,
                state: &BoundState,
                $call: &Call<R::Value>,
                _: u32,
            ) -> JsResult<R::Value> {
                let $s = state_of(state)?;
                crate::probe::native_called($name);
                let _ = &$s;
                #[allow(clippy::redundant_closure_call)]
                // The closure lets a body `return` early.
                let value = (|| $body)();
                ToJs::to_js(value?, $rt)
            }
            rt.define_bound_method(&bind, $name, 0, native::<R>, &bound, 0)?;
        }};
    }
    macro_rules! bound {
        ($name:literal, slow: $slow:literal, |$s:ident, $rt:ident, $call:ident, $node:ident| $body:expr) => {{
            fn native<'js, R: JsRuntime<'js>>(
                $rt: &R,
                state: &BoundState,
                $call: &Call<R::Value>,
                _: u32,
            ) -> JsResult<R::Value> {
                let $s = state_of(state)?;
                crate::probe::native_called($name);
                let node = this_node($rt, &$call);
                let Some($node) = node.filter(|_| !($slow && $s.bindings.slow.get())) else {
                    return script($rt, $name, $call);
                };
                #[allow(clippy::redundant_closure_call)]
                // The closure lets a body `return` early.
                let value = (|| $body)();
                ToJs::to_js(value?, $rt)
            }
            rt.define_bound_method(&bind, $name, 0, native::<R>, &bound, 0)?;
        }};
    }

    // ---- installation ----
    // Replaces the bound members of the prototypes `Node`, `Element` and `CharacterData`
    // (and, with `hosted`, node listeners), keeping the script ones in `scripts` as their
    // slow paths.
    binding!("install", |s, rt, call| {
        let protos: Vec<R::Value> = (0..4)
            .map(|i| call.arg(i).cloned().unwrap_or_else(|| rt.undefined()))
            .collect();
        let scripts = call.arg(4).cloned().unwrap_or_else(|| rt.undefined());
        let hosted = call.arg(5).is_some_and(|v| rt.to_bool(v));
        let bind = call.this.clone();
        let members = BOUND.iter().chain(if hosted { BOUND_HOSTED } else { &[] });
        for &(at, name, method) in members {
            let proto = &protos[at];
            let OwnProperty {
                get,
                set,
                value,
                enumerable,
            } = own_property(rt, proto, name)?;
            if method {
                rt.set(&scripts, name, value)?;
                let native = rt.get(&bind, name)?;
                rt.define(
                    proto,
                    name,
                    crate::runtime::Property::value(native).hidden(),
                )?;
                continue;
            }
            let native_get = function_or_none(rt, rt.get(&bind, &format!("{name}.get"))?);
            let native_set = function_or_none(rt, rt.get(&bind, &format!("{name}.set"))?);
            if native_get.is_some() {
                rt.set(&scripts, &format!("{name}.get"), get.clone())?;
            }
            if native_set.is_some() {
                rt.set(&scripts, &format!("{name}.set"), set.clone())?;
            }
            let mut property = crate::runtime::Property::accessor(
                native_get.or_else(|| function_or_none(rt, get)),
                native_set.or_else(|| function_or_none(rt, set)),
            );
            property.enumerable = enumerable;
            rt.define(proto, name, property)?;
        }
        JsResult::Ok(())
    });
    // `accessors(proto, names, prefix, get, set)`: accessors `<prefix><name>` calling
    // `get.call(this, name)` / `set.call(this, name, value)` (event handler properties, a
    // link's URL parts), defined in one call.
    binding!("accessors", |s, bs, rt, call| {
        let (Some(proto), Some(types), Some(get), Some(set)) =
            (call.arg(0), call.arg(1), call.arg(3), call.arg(4))
        else {
            return JsResult::Ok(());
        };
        let prefix = text_arg(rt, call, 2, true)?;
        let pair = {
            let keep = |v: &R::Value| {
                let handle: Box<dyn std::any::Any> = Box::new(rt.persist(v.clone()));
                Hidden(RefCell::new(Some(handle)))
            };
            let mut pairs = s.bindings.accessor_pairs.borrow_mut();
            pairs.push((keep(get), keep(set)));
            pairs.len() - 1
        };
        for kind in rt.array_items(types)? {
            let kind = rt.to_string(&kind)?;
            let name = format!("{prefix}{kind}");
            let datum = {
                let mut kinds = s.bindings.accessor_kinds.borrow_mut();
                Arc::make_mut(&mut kinds).push((pair, kind));
                u32::try_from(kinds.len() - 1).unwrap_or(u32::MAX)
            };
            rt.define_bound_accessor(
                proto,
                &name,
                (delegate_get::<R>, delegate_set::<R>),
                bs,
                datum,
            )?;
        }
        JsResult::Ok(())
    });
    // `htmlClass(table, tags, cls)`: `cls` is the wrapper class of each space-separated tag.
    binding!("htmlClass", |s, rt, call| {
        if let (Some(table), Some(class)) = (call.arg(0), call.arg(2)) {
            for tag in text_arg(rt, call, 1, false)?.split(' ') {
                rt.set(table, tag, class.clone())?;
            }
        }
        JsResult::Ok(())
    });
    // `reflect(proto, names, boolean)`: reflected content attributes as native accessors.
    binding!("reflect", |s, bs, rt, call| {
        let (Some(proto), Some(names)) = (call.arg(0), call.arg(1)) else {
            return JsResult::Ok(());
        };
        let names = rt
            .array_items(names)?
            .iter()
            .map(|n| rt.to_string(n))
            .collect::<JsResult<Vec<String>>>()?;
        let boolean = call.arg(2).is_some_and(|v| rt.to_bool(v));
        reflect(rt, (s, bs), proto, &names, boolean)?;
        JsResult::Ok(())
    });

    // `list(proto, items, source, names, structure)`: see `fixedList` and `liveList` in the prelude.
    binding!("list", |s, rt, call| {
        let Some(proto) = call.arg(0) else {
            return Ok(None);
        };
        let given = |at| {
            call.arg(at)
                .filter(|value| !matches!(rt.kind(value), ValueKind::Null | ValueKind::Undefined))
        };
        let structure = call.arg(4).is_some_and(|value| rt.to_bool(value));
        let is_live = given(2).is_some();
        let clock = (is_live && s.host.tree_version(structure).is_some()).then(|| {
            let host = Rc::clone(&s.host);
            Rc::new(move || host.tree_version(structure).unwrap_or_default()) as Rc<dyn Fn() -> u64>
        });
        let list = ListSpec {
            items: given(1),
            source: given(2),
            names: given(3),
            clock,
        };
        JsResult::Ok(rt.new_list(proto, list).map(Js))
    });
    binding!("isList", |s, rt, call| {
        JsResult::Ok(call.arg(0).is_some_and(|value| rt.is_list(value)))
    });

    // ---- the prelude's state ----
    // There is a document of XML from here on.
    binding!("xml", |s, rt, call| {
        let _ = call;
        s.bindings.xml.set(true);
        JsResult::Ok(())
    });
    binding!("slow", |s, rt, call| {
        s.bindings
            .slow
            .set(call.arg(0).is_some_and(|v| rt.to_bool(v)));
        JsResult::Ok(())
    });
    binding!("listened", |s, rt, call| {
        if let Some(node) = node_arg(rt, call)? {
            let on = call.arg(1).is_some_and(|v| rt.to_bool(v));
            let mut listened = s.bindings.listened.borrow_mut();
            if on {
                listened.insert(node);
            } else {
                listened.remove(&node);
            }
        }
        JsResult::Ok(())
    });

    // ---- events ----
    // A dispatch through the document of `ev` at `target` (the prelude's `fireHosted`; `idl`:
    // the platform defines the handler property of its type): the document builds the path,
    // handlers register on first use, then the document hands out the listeners.
    binding!("fireHosted", |s, rt, call| {
        let (Some(target), Some(ev)) = (call.arg(0), call.arg(1)) else {
            return JsResult::Ok(true);
        };
        let idl = call.arg(2).is_some_and(|v| rt.to_bool(v));
        let global = rt.global();
        let target_id = |v: &R::Value| -> Option<EventTargetId> {
            if rt.same_value(v, &global) {
                Some(EventTargetId::Window)
            } else {
                rt.host_data(v).map(|id| EventTargetId::Node(NodeId(id)))
            }
        };
        let Some(at) = target_id(target) else {
            return script(rt, "fireHosted", call).map(|ok| rt.to_bool(&ok));
        };
        let related = rt.get(ev, "relatedTarget")?;
        let related = if rt.to_bool(&related) {
            target_id(&related)
        } else {
            None
        };
        let flag = |key: &str| -> JsResult<bool> { Ok(rt.to_bool(&rt.get(ev, key)?)) };
        let kind = rt.to_string(&rt.get(ev, "type")?)?;
        let init = bmux_html_models::DispatchInit {
            event_type: kind.clone(),
            bubbles: flag("bubbles")?,
            cancelable: flag("cancelable")?,
            composed: flag("composed")?,
            trusted: flag("isTrusted")?,
            related,
        };
        let Some((handle, path)) = s.host.dispatch_begin(at, &init) else {
            return JsResult::Ok(true);
        };
        // The path's wrappers only when the page asks for it (`composedPath`).
        let ids = path
            .iter()
            .map(|&id| rt.number(target_number(id)))
            .collect();
        rt.set(ev, "_path", rt.null())?;
        rt.set(ev, "_pathIds", rt.new_array(ids)?)?;
        rt.set(ev, "target", target.clone())?;
        let engine = rt.get(&global, "__bmux")?;
        let candidates = handler_candidates(rt, s, &path, &kind, idl)?;
        if !candidates.is_empty() {
            let register = rt.get(&engine, "registerHandler")?;
            let kind_value = rt.string(&kind)?;
            for id in candidates {
                let node = target_value(rt, s, id)?;
                rt.call(&register, engine.clone(), vec![node, kind_value.clone()])?;
            }
        }
        run_dispatch(rt, s, &engine, handle, ev)?;
        rt.set(ev, "currentTarget", rt.null())?;
        rt.set(ev, "eventPhase", rt.number(0.0))?;
        let flags = DispatchFlags {
            stop: flag("_stop")?,
            stop_immediate: flag("_stopNow")?,
            canceled: flag("defaultPrevented")?,
        };
        JsResult::Ok(s.host.dispatch_finish(handle, flags))
    });

    // ---- listeners ----
    // The prelude's hidden symbols: a wrapper's listener functions and its node id.
    binding!("init", |s, rt, call| {
        for (index, hidden) in [&s.bindings.functions_key, &s.bindings.id_key]
            .into_iter()
            .enumerate()
        {
            if let Some(key) = call.arg(index) {
                let handle: Box<dyn std::any::Any> = Box::new(rt.persist(key.clone()));
                *hidden.0.borrow_mut() = Some(handle);
            }
        }
        JsResult::Ok(())
    });
    // A node wrapper: a host object for node `id` with prototype `proto` (its class's),
    // carrying the id as the prelude's constructors do, and remembered as the node's.
    binding!("make", |s, rt, call| {
        let (Some(proto), Some(id)) = (call.arg(0), node_arg_at(rt, call, 1)?) else {
            return JsResult::Ok(Js(rt.null()));
        };
        make_wrapper(rt, s, proto, id).map(Js)
    });
    // The wrapper classes `wrap` picks from (see `create_wrapper`).
    binding!("classes", |s, rt, call| {
        if let Some(classes) = call.arg(0) {
            let handle: Box<dyn std::any::Any> = Box::new(rt.persist(classes.clone()));
            *s.bindings.classes.0.borrow_mut() = Some(handle);
        }
        JsResult::Ok(())
    });
    // The wrapper of node `id` (`null` for none): the prelude's `wrap`.
    binding!("wrap", |s, rt, call| {
        let id = match call.arg(0) {
            Some(v) if rt.kind(v) == ValueKind::Number => crate::natives::node(rt.to_number(v)?),
            _ => None,
        };
        wrap(rt, s, id)
    });
    // The link (`<a>` / `<area>` with an `href`) at or above node `id`, or -1.
    binding!("linkOf", |s, rt, call| {
        let mut at = node_arg(rt, call)?;
        while let Some(node) = at {
            if s.host.node_type(node) == Some(1)
                && matches!(s.host.tag_name(node).as_deref(), Some("a" | "area"))
                && s.host.attribute(node, "href").is_some()
            {
                return JsResult::Ok(number(node));
            }
            at = s
                .host
                .parent(node)
                .filter(|&p| s.host.node_type(p) == Some(1));
        }
        JsResult::Ok(-1.0)
    });
    binding!("hasListeners", |s, rt, call| {
        JsResult::Ok(
            node_arg(rt, call)?.is_some_and(|node| s.bindings.by_node.borrow().contains_key(&node)),
        )
    });
    bound!("addEventListener", slow: false, |s, rt, call, node| {
        let Some(function) = call.arg(1).filter(|f| rt.to_bool(f)).cloned() else {
            return JsResult::Ok(());
        };
        let kind = text_arg(rt, call, 0, false)?;
        let options = call.arg(2);
        let capture = capture_of(rt, options)?;
        let (mut once, mut passive, mut signal) = (false, None, None);
        if let Some(v) = options.filter(|v| matches!(rt.kind(v), ValueKind::Object | ValueKind::Array)) {
            once = rt.to_bool(&rt.get(v, "once")?);
            let p = rt.get(v, "passive")?;
            // `"passive" in options` (an explicit choice), approximated by its presence.
            if rt.kind(&p) != ValueKind::Undefined {
                passive = Some(rt.to_bool(&p));
            }
            let sig = rt.get(v, "signal")?;
            if rt.to_bool(&sig) {
                signal = Some(sig);
            }
        }
        // A listener is added once per type, function and capture.
        let existing: Vec<usize> = {
            let listeners = s.bindings.listeners.borrow();
            s.bindings.by_node.borrow().get(&node).map_or_else(Vec::new, |ids| {
                ids.iter()
                    .filter_map(|id| listeners.get(id))
                    .filter(|l| l.kind == kind && l.capture == capture)
                    .map(|l| l.slot)
                    .collect()
            })
        };
        let list = functions(rt, s, &call.this, true)?;
        let Some(list) = list else {
            return script(rt, "addEventListener", call).map(|_| ());
        };
        for slot in existing {
            if rt.same_value(&rt.get(&list, Index::new(slot).as_str())?, &function) {
                return JsResult::Ok(());
            }
        }
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        // An array length.
        let slot = rt.to_number(&rt.get(&list, "length")?)? as usize;
        rt.set(&list, Index::new(slot).as_str(), function)?;
        let id = s.bindings.next_listener.get().max(FIRST_LISTENER);
        s.bindings.next_listener.set(id + 1);
        place_attribute_handler(s, node, &kind);
        let is_load = matches!(kind.as_str(), "load" | "error");
        if is_load && s.host.tag_name(node).as_deref() == Some("img") {
            engine_call(rt, "expectImage", vec![call.this.clone()])?;
        }
        s.host.listen(
            EventTargetId::Node(node),
            &kind,
            id,
            ListenOptions { capture, once, passive },
        );
        s.bindings.listeners.borrow_mut().insert(
            id,
            Listener { node, kind, capture, once, slot },
        );
        let first = {
            let mut by_node = s.bindings.by_node.borrow_mut();
            let ids = by_node.entry(node).or_default();
            ids.push(id);
            ids.len() == 1
        };
        if first {
            engine_call(rt, "listenNode", vec![call.this.clone()])?;
        }
        if let Some(signal) = signal {
            #[allow(clippy::cast_precision_loss)]
            // Listener handles are far below 2^53.
            let handle = rt.number(id as f64);
            engine_call(rt, "removeOnAbort", vec![signal, call.this.clone(), handle])?;
        }
        JsResult::Ok(())
    });
    bound!("removeEventListener", slow: false, |s, rt, call, node| {
        let kind = text_arg(rt, call, 0, false)?;
        let capture = capture_of(rt, call.arg(2))?;
        let function = call.arg(1).cloned().unwrap_or_else(|| rt.undefined());
        let candidates: Vec<(u64, usize)> = {
            let listeners = s.bindings.listeners.borrow();
            s.bindings.by_node.borrow().get(&node).map_or_else(Vec::new, |ids| {
                ids.iter()
                    .filter_map(|id| listeners.get(id).map(|l| (*id, l)))
                    .filter(|(_, l)| l.kind == kind && l.capture == capture)
                    .map(|(id, l)| (id, l.slot))
                    .collect()
            })
        };
        if let Some(list) = functions(rt, s, &call.this, false)? {
            for (id, slot) in candidates {
                if rt.same_value(&rt.get(&list, Index::new(slot).as_str())?, &function) {
                    return remove_listener(rt, s, &call.this, id);
                }
            }
        }
        // A listener the prelude kept itself (added before the bindings were).
        script(rt, "removeEventListener", call).map(|_| ())
    });
    // Removes listener `id` of `node` (a `signal` aborted).
    binding!("removeListener", |s, rt, call| {
        if let (Some(node), Some(id)) = (call.arg(0), call.arg(1)) {
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            // Handles are integers below 2^53.
            let id = rt.to_number(id)? as u64;
            remove_listener(rt, s, node, id)?;
        }
        JsResult::Ok(())
    });

    // ---- Node ----
    bound!("textContent.get", slow: false, |s, rt, call, node| {
        let text = match s.host.node_type(node) {
            Some(9 | 10) | None => None,
            _ => Some(s.host.text_content(node)),
        };
        string_or_null(rt, text)
    });
    bound!("textContent.set", slow: true, |s, rt, call, node| {
        match s.host.node_type(node) {
            Some(3 | 4 | 7 | 8) => {
                let text = text_arg(rt, call, 0, true)?;
                s.host.set_text_content(node, &text);
            }
            Some(1) => {
                let text = text_arg(rt, call, 0, true)?;
                let children = s.host.children(node);
                if text.is_empty() {
                    for &child in &children {
                        s.host.remove(child);
                    }
                } else {
                    s.host.set_text_content(node, &text);
                }
                removed(rt, s, children)?;
            }
            _ => return script(rt, "textContent.set", call).map(Js),
        }
        JsResult::Ok(Js(rt.undefined()))
    });
    bound!("nodeValue.get", slow: false, |s, rt, call, node| {
        let text = match s.host.node_type(node) {
            Some(3 | 4 | 7 | 8) => Some(s.host.text_content(node)),
            _ => None,
        };
        string_or_null(rt, text)
    });
    bound!("data.get", slow: false, |s, rt, call, node| {
        JsResult::Ok(s.host.text_content(node))
    });

    // ---- tree mutation ----
    // Inserts the node `node` wraps into `parent` before `ref` (`null`: last), checking the
    // hierarchy as `insertBefore` does. Returns `false` when it is not connected after, else
    // the scripts in it (an array; empty: `true`).
    binding!("insert", |s, rt, call| {
        let wrapped = |index: usize| call.arg(index).and_then(|v| rt.host_data(v)).map(NodeId);
        let (Some(parent), Some(child)) = (wrapped(0), wrapped(1)) else {
            return Err(rt.throw_type_error("parameter is not a Node"));
        };
        let reference = match call.arg(2) {
            Some(v) if !matches!(rt.kind(v), ValueKind::Null | ValueKind::Undefined) => {
                let Some(r) = rt.host_data(v).map(NodeId) else {
                    return Err(rt.throw_type_error("parameter is not a Node"));
                };
                if s.host.parent(r) != Some(parent) {
                    return Err(rt.throw_dom_exception(
                        "NotFoundError",
                        "The node before which the new node is to be inserted is not a child of this node.",
                    ));
                }
                Some(r)
            }
            _ => None,
        };
        let mut at = Some(parent);
        let mut steps = 0_usize;
        while let Some(a) = at {
            // (Only a node with something inside contains another one: asked in deep trees.)
            steps += 1;
            if steps == 32 && s.host.owned(child).is_empty() {
                break;
            }
            if a == child {
                return Err(rt.throw_dom_exception(
                    "HierarchyRequestError",
                    "The new child element contains the parent.",
                ));
            }
            at = s.host.owner(a);
        }
        s.host
            .insert_before(parent, child, reference)
            .map_err(|message| rt.throw_dom_exception("NotFoundError", &message))?;
        if !s.host.is_connected(child) {
            return JsResult::Ok(Js(rt.boolean(false)));
        }
        let mut scripts = Vec::new();
        let mut stack = vec![child];
        while let Some(node) = stack.pop() {
            if s.host.node_type(node) == Some(1)
                && s.host.tag_name(node).as_deref() == Some("script")
            {
                scripts.push(rt.number(number(node)));
            }
            stack.extend(s.host.children(node).into_iter().rev());
        }
        if scripts.is_empty() {
            return JsResult::Ok(Js(rt.boolean(true)));
        }
        JsResult::Ok(Js(rt.new_array(scripts)?))
    });
    // The listened nodes in the subtree at `id` (`id` included).
    binding!("listenedIn", |s, rt, call| {
        let Some(root) = node_arg(rt, call)? else {
            return JsResult::Ok(Vec::new());
        };
        let listened = s.bindings.listened.borrow();
        let mut out = Vec::new();
        // Many listened nodes, and a subtree smaller than them: look through it.
        if listened.len() > 32 {
            let mut inside = Vec::new();
            let mut stack = vec![root];
            while inside.len() < listened.len()
                && let Some(at) = stack.pop()
            {
                inside.push(at);
                stack.extend(s.host.children(at));
            }
            if stack.is_empty() {
                inside.retain(|node| listened.contains(node));
                inside.sort_unstable();
                return JsResult::Ok(inside.into_iter().map(number).collect());
            }
        }
        for &node in listened.iter() {
            let mut at = Some(node);
            while let Some(a) = at {
                if a == root {
                    out.push(number(node));
                    break;
                }
                at = s.host.parent(a);
            }
        }
        JsResult::Ok(out)
    });

    // ---- Document factories ----
    bound!("createElement", slow: true, |s, rt, call, node| {
        if node != s.host.document() {
            return script(rt, "createElement", call).map(Js);
        }
        let name = text_arg(rt, call, 0, false)?.to_lowercase();
        let element = s.host.create_element(&name);
        let wrapper = wrap(rt, s, Some(element))?;
        if let Some(options) = call.arg(1).filter(|o| rt.kind(o) == ValueKind::Object) {
            let is = rt.get(options, "is")?;
            if rt.to_bool(&is) {
                let is = rt.to_string(&is)?;
                set_attribute(rt, s, element, "is", &is)?;
            }
        }
        JsResult::Ok(wrapper)
    });
    bound!("createElementNS", slow: false, |s, rt, call, node| {
        if node != s.host.document() {
            return script(rt, "createElementNS", call).map(Js);
        }
        let ns = call.arg(0).cloned().unwrap_or_else(|| rt.undefined());
        let tag = text_arg(rt, call, 1, false)?;
        let html = matches!(rt.kind(&ns), ValueKind::Null)
            || (rt.kind(&ns) == ValueKind::String
                && rt.to_string(&ns)? == "http://www.w3.org/1999/xhtml");
        let element = if html {
            let local = tag.split_once(':').map_or(tag.as_str(), |(_, local)| local);
            s.host.create_element(&local.to_lowercase())
        } else {
            s.host.create_element_ns(&rt.to_string(&ns)?, &tag)
        };
        wrap(rt, s, Some(element))
    });
    bound!("createTextNode", slow: false, |s, rt, call, node| {
        if node != s.host.document() {
            return script(rt, "createTextNode", call).map(Js);
        }
        let text = text_arg(rt, call, 0, false)?;
        wrap(rt, s, Some(s.host.create_text(&text)))
    });
    bound!("createComment", slow: false, |s, rt, call, node| {
        if node != s.host.document() {
            return script(rt, "createComment", call).map(Js);
        }
        let text = text_arg(rt, call, 0, false)?;
        wrap(rt, s, Some(s.host.create_comment(&text)))
    });

    // ---- names ----
    bound!("nodeType.get", slow: false, |s, rt, call, node| {
        JsResult::Ok(s.host.node_type(node).map_or(1.0, f64::from))
    });
    bound!("nodeName.get", slow: false, |s, rt, call, node| {
        match s.host.node_type(node) {
            Some(1) if !s.bindings.xml.get() => rt.string(&tag_name(s, node)).map(Js),
            Some(3) => rt.string("#text").map(Js),
            Some(8) => rt.string("#comment").map(Js),
            Some(9) => rt.string("#document").map(Js),
            _ => script(rt, "nodeName.get", call).map(Js),
        }
    });
    bound!("tagName.get", slow: false, |s, rt, call, node| {
        if s.bindings.xml.get() {
            return script(rt, "tagName.get", call).map(Js);
        }
        rt.string(&tag_name(s, node)).map(Js)
    });
    bound!("localName.get", slow: false, |s, rt, call, node| {
        JsResult::Ok(s.host.tag_name(node))
    });

    // ---- tree ----
    bound!("parentNode.get", slow: false, |s, rt, call, node| {
        wrap(rt, s, s.host.parent(node))
    });
    bound!("parentElement.get", slow: false, |s, rt, call, node| {
        wrap(rt, s, s.host.parent(node).filter(|&p| is_element(s, p)))
    });
    bound!("firstChild.get", slow: false, |s, rt, call, node| {
        wrap(rt, s, s.host.first_child(node))
    });
    bound!("lastChild.get", slow: false, |s, rt, call, node| {
        wrap(rt, s, s.host.last_child(node))
    });
    bound!("nextSibling.get", slow: false, |s, rt, call, node| {
        wrap(rt, s, s.host.next_sibling(node))
    });
    bound!("previousSibling.get", slow: false, |s, rt, call, node| {
        wrap(rt, s, s.host.previous_sibling(node))
    });
    bound!("nextElementSibling.get", slow: false, |s, rt, call, node| {
        wrap(rt, s, element_beside(s, node, true))
    });
    bound!("previousElementSibling.get", slow: false, |s, rt, call, node| {
        wrap(rt, s, element_beside(s, node, false))
    });
    bound!("firstElementChild.get", slow: false, |s, rt, call, node| {
        let first = s.host.children(node).into_iter().find(|&c| is_element(s, c));
        wrap(rt, s, first)
    });
    bound!("lastElementChild.get", slow: false, |s, rt, call, node| {
        let last = s.host.children(node).into_iter().rev().find(|&c| is_element(s, c));
        wrap(rt, s, last)
    });
    bound!("childElementCount.get", slow: false, |s, rt, call, node| {
        #[allow(clippy::cast_precision_loss)]
        // Child counts are far below 2^53.
        let count = s.host.children(node).into_iter().filter(|&c| is_element(s, c)).count() as f64;
        JsResult::Ok(count)
    });
    bound!("isConnected.get", slow: false, |s, rt, call, node| {
        JsResult::Ok(s.host.is_connected(node) || s.host.is_in_document(node))
    });

    // ---- Element attributes ----
    bound!("getAttribute", slow: false, |s, rt, call, node| {
        let name = text_arg(rt, call, 0, false)?;
        string_or_null(rt, s.host.attribute(node, &name))
    });
    bound!("hasAttribute", slow: false, |s, rt, call, node| {
        let name = text_arg(rt, call, 0, false)?;
        JsResult::Ok(s.host.attribute(node, &name).is_some())
    });
    bound!("setAttribute", slow: true, |s, rt, call, node| {
        let name = text_arg(rt, call, 0, false)?;
        let value = text_arg(rt, call, 1, false)?;
        set_attribute(rt, s, node, &name, &value)
    });
    bound!("removeAttribute", slow: true, |s, rt, call, node| {
        let name = text_arg(rt, call, 0, false)?;
        // (Without the attribute, a handler is what a property set.)
        let matters = is_watched_attribute(&name)
            || is_handler_attribute(&name) && s.host.attribute(node, &name).is_some();
        if !matters {
            s.host.remove_attribute(node, &name);
            return JsResult::Ok(());
        }
        change_attribute(rt, s, (node, &name, false), || {
            s.host.remove_attribute(node, &name);
            Ok(())
        })
    });
    bound!("className.get", slow: false, |s, rt, call, node| {
        JsResult::Ok(s.host.attribute(node, "class").unwrap_or_default())
    });
    bound!("className.set", slow: true, |s, rt, call, node| {
        let value = text_arg(rt, call, 0, false)?;
        set_attribute(rt, s, node, "class", &value)
    });
    bound!("id.get", slow: false, |s, rt, call, node| {
        JsResult::Ok(s.host.attribute(node, "id").unwrap_or_default())
    });
    bound!("id.set", slow: true, |s, rt, call, node| {
        let value = text_arg(rt, call, 0, false)?;
        set_attribute(rt, s, node, "id", &value)
    });

    rt.set(table, "bind", bind)
}

/// The interface of the trusted event the host builds for `kind` with `detail` (`None`:
/// the prelude builds it).
fn trusted_class(kind: &str, detail: &EventDetail) -> Option<&'static str> {
    match detail {
        EventDetail::Plain if kind == "submit" => None,
        EventDetail::Plain => Some("Event"),
        EventDetail::Mouse { .. } if kind.starts_with("pointer") => Some("PointerEvent"),
        EventDetail::Mouse { .. } => Some("MouseEvent"),
        EventDetail::Wheel { .. } => Some("WheelEvent"),
        EventDetail::Key { .. } => Some("KeyboardEvent"),
        EventDetail::Input { .. } => Some("InputEvent"),
        EventDetail::Focus { .. } => Some("FocusEvent"),
        // Rare events the prelude builds from their detail.
        EventDetail::SecurityPolicyViolation(_)
        | EventDetail::ContentVisibilityAutoStateChange { .. }
        | EventDetail::Toggle { .. }
        | EventDetail::Command { .. } => None,
    }
}

/// The trusted event the host dispatches as `kind` at `target` with `detail`, built here as
/// the prelude's event constructors would (`None`: one the prelude builds itself). Its
/// `timeStamp` is the prelude's to set.
///
/// # Errors
///
/// * The engine cannot allocate it.
pub fn trusted_event<'js, R: JsRuntime<'js>>(
    rt: &R,
    s: &State,
    event: &DomEvent,
    target: NodeId,
    detail: &EventDetail,
) -> JsResult<Option<R::Value>> {
    let kind = event.kind.as_str();
    let Some(class) = trusted_class(kind, detail) else {
        return Ok(None);
    };
    let global = rt.global();
    let constructor = rt.get(&global, class)?;
    let proto = rt.get(&constructor, "prototype")?;
    let ev = rt.new_object_with_proto(&proto)?;
    let set = |key: &str, value: R::Value| rt.set(&ev, key, value);
    let num = |v: f64| rt.number(v);
    let boolean = |v: bool| rt.boolean(v);
    // Event.
    set("type", rt.string(kind)?)?;
    set("bubbles", boolean(event.bubbles))?;
    set("cancelable", boolean(event.cancelable))?;
    // User-agent UI events cross shadow boundaries (UI Events); form, load and lifecycle
    // events do not.
    let composed =
        !matches!(detail, EventDetail::Plain) || matches!(kind, "click" | "input" | "beforeinput");
    set("composed", boolean(composed))?;
    set("defaultPrevented", boolean(false))?;
    set("isTrusted", boolean(true))?;
    set("target", rt.null())?;
    set("currentTarget", rt.null())?;
    set("eventPhase", num(0.0))?;
    set("timeStamp", num(0.0))?;
    set("_stop", boolean(false))?;
    set("_stopNow", boolean(false))?;
    set("_passive", boolean(false))?;
    if matches!(detail, EventDetail::Plain) {
        return Ok(Some(ev));
    }
    ui_fields(rt, s, &ev, class, target, detail)?;
    Ok(Some(ev))
}

/// The legacy `keyCode` (and `which`) and `charCode` of a key value, as the prelude's
/// `KeyboardEvent` computes them.
fn key_codes(key: &str) -> (f64, f64) {
    let mut units = key.encode_utf16();
    let single = units.next().filter(|_| units.next().is_none());
    let code = if single.is_some() {
        key.to_uppercase()
            .encode_utf16()
            .next()
            .map_or(0.0, f64::from)
    } else {
        match key {
            "Enter" => 13.0,
            "Escape" => 27.0,
            "Backspace" => 8.0,
            "Tab" => 9.0,
            "ArrowLeft" => 37.0,
            "ArrowUp" => 38.0,
            "ArrowRight" => 39.0,
            "ArrowDown" => 40.0,
            "Delete" => 46.0,
            _ => 0.0,
        }
    };
    (code, single.map_or(0.0, f64::from))
}

/// A trusted event's modifier key fields.
fn modifier_fields<'js, R: JsRuntime<'js>>(rt: &R, ev: &R::Value, m: Modifiers) -> JsResult<()> {
    rt.set(ev, "ctrlKey", rt.boolean(m.ctrl))?;
    rt.set(ev, "shiftKey", rt.boolean(m.shift))?;
    rt.set(ev, "altKey", rt.boolean(m.alt))?;
    rt.set(ev, "metaKey", rt.boolean(m.meta))
}

/// A trusted mouse event's position and button fields (`x`, `y`, `button`, `buttons`).
fn mouse_fields<'js, R: JsRuntime<'js>>(
    rt: &R,
    s: &State,
    ev: &R::Value,
    target: NodeId,
    (x, y, button, buttons): (f64, f64, f64, f64),
) -> JsResult<()> {
    let set = |key: &str, value: f64| rt.set(ev, key, rt.number(value));
    // In the order the prelude's constructor sets them.
    for (key, value) in [
        ("clientX", x),
        ("clientY", y),
        ("screenX", x),
        ("screenY", y),
        ("pageX", x),
        ("pageY", y),
        ("x", x),
        ("y", y),
    ] {
        set(key, value)?;
    }
    // `offsetX` / `offsetY` are computed from these on first read (MouseEvent.prototype).
    set("_ox", x)?;
    set("_oy", y)?;
    rt.set(ev, "_otarget", wrap(rt, s, Some(target))?.0)?;
    set("movementX", 0.0)?;
    set("movementY", 0.0)?;
    set("button", button)?;
    set("buttons", buttons)?;
    rt.set(ev, "relatedTarget", rt.null())
}

/// The `UIEvent` and subclass fields of a trusted event of `class` (see `trusted_event`).
fn ui_fields<'js, R: JsRuntime<'js>>(
    rt: &R,
    s: &State,
    ev: &R::Value,
    class: &str,
    target: NodeId,
    detail: &EventDetail,
) -> JsResult<()> {
    let global = rt.global();
    let set = |key: &str, value: R::Value| rt.set(ev, key, value);
    let num = |v: f64| rt.number(v);
    let boolean = |v: bool| rt.boolean(v);
    // UIEvent.
    set("view", global.clone())?;
    #[allow(clippy::cast_precision_loss)]
    // CSS pixel coordinates and deltas of a terminal document, far below 2^52.
    let px = |v: i64| v as f64;
    let modifiers = |m: &Modifiers| modifier_fields(rt, ev, *m);
    let mouse = |x: i64, y: i64, button: f64, buttons: f64, m: &Modifiers| {
        mouse_fields(rt, s, ev, target, (px(x), px(y), button, buttons))?;
        modifiers(m)
    };
    match detail {
        EventDetail::Mouse {
            client_x,
            client_y,
            button,
            modifiers: m,
        } => {
            set("detail", num(1.0))?;
            let (index, buttons) = match button {
                PointerButton::Primary => (0.0, 1.0),
                PointerButton::Auxiliary => (1.0, 4.0),
                PointerButton::Secondary => (2.0, 2.0),
            };
            mouse(*client_x, *client_y, index, buttons, m)?;
            if class == "PointerEvent" {
                for (key, value) in [
                    ("pointerId", 1.0),
                    ("width", 1.0),
                    ("height", 1.0),
                    ("pressure", 0.0),
                ] {
                    set(key, num(value))?;
                }
                set("pointerType", rt.string("mouse")?)?;
                set("isPrimary", boolean(true))?;
            }
        }
        EventDetail::Wheel {
            client_x,
            client_y,
            delta_x,
            delta_y,
            modifiers: m,
        } => {
            set("detail", num(0.0))?;
            mouse(*client_x, *client_y, 0.0, 0.0, m)?;
            set("deltaX", num(px(*delta_x)))?;
            set("deltaY", num(px(*delta_y)))?;
            for key in ["deltaZ", "deltaMode"] {
                set(key, num(0.0))?;
            }
        }
        EventDetail::Key { key, modifiers: m } => {
            set("detail", num(0.0))?;
            set("key", rt.string(key)?)?;
            set("code", rt.string(&crate::natives::key_code(key))?)?;
            set("location", num(0.0))?;
            set("repeat", boolean(false))?;
            set("isComposing", boolean(false))?;
            modifiers(m)?;
            let (code, char_code) = key_codes(key);
            set("keyCode", num(code))?;
            set("which", num(code))?;
            set("charCode", num(char_code))?;
        }
        EventDetail::Input { data, input_type } => {
            set("detail", num(0.0))?;
            let data = match data {
                Some(data) => rt.string(data)?,
                None => rt.null(),
            };
            set("data", data)?;
            set("inputType", rt.string(input_type)?)?;
            set("isComposing", boolean(false))?;
        }
        EventDetail::Focus { related } => {
            set("detail", num(0.0))?;
            set("relatedTarget", wrap(rt, s, *related)?.0)?;
        }
        EventDetail::Plain
        | EventDetail::SecurityPolicyViolation(_)
        | EventDetail::ContentVisibilityAutoStateChange { .. }
        | EventDetail::Toggle { .. }
        | EventDetail::Command { .. } => {}
    }
    Ok(())
}
