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

use bmux_html_models::NodeId;

use crate::natives::{Js, ToJs, number, wrapper_key};
use crate::platform::{State, engine_call};
use crate::runtime::{Call, JsResult, JsRuntime, ValueKind};

/// What the bindings know of the prelude's state.
#[derive(Debug, Default)]
pub struct Bindings {
    /// Script paths are needed: a mutation observer observes, Trusted Types are enforced or
    /// custom elements are defined.
    slow: Cell<bool>,
    /// Nodes whose wrappers have listeners (the prelude's `listened`, a superset).
    listened: RefCell<BTreeSet<NodeId>>,
    /// The event types each node was given a handler property for (a superset).
    handlers: RefCell<BTreeMap<NodeId, BTreeSet<String>>>,
    /// The event types each node's handler is registered with the document for.
    registered: RefCell<BTreeMap<NodeId, BTreeSet<String>>>,
}

impl Bindings {
    /// Forgets the subtree at `root`, about to be released.
    pub fn forget_tree(&self, host: &dyn crate::host::WebHost, root: NodeId) {
        if self.listened.borrow().is_empty()
            && self.handlers.borrow().is_empty()
            && self.registered.borrow().is_empty()
        {
            return;
        }
        let mut stack = vec![root];
        while let Some(node) = stack.pop() {
            self.forget(node);
            stack.extend(host.children(node));
        }
    }

    /// Forgets a released node.
    fn forget(&self, node: NodeId) {
        self.listened.borrow_mut().remove(&node);
        self.handlers.borrow_mut().remove(&node);
        self.registered.borrow_mut().remove(&node);
    }
}

/// Records `node`'s `type` in `table`.
fn mark(table: &RefCell<BTreeMap<NodeId, BTreeSet<String>>>, node: NodeId, kind: String) {
    table.borrow_mut().entry(node).or_default().insert(kind);
}

/// Whether `table` records `node`'s `type`.
fn marked(table: &RefCell<BTreeMap<NodeId, BTreeSet<String>>>, node: NodeId, kind: &str) -> bool {
    table
        .borrow()
        .get(&node)
        .is_some_and(|kinds| kinds.contains(kind))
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
fn script<'js, R: JsRuntime<'js>>(rt: &R, name: &str, call: Call<R::Value>) -> JsResult<R::Value> {
    let engine = rt.get(&rt.global(), "__bmux")?;
    let scripts = rt.get(&engine, "scripts")?;
    let function = rt.get(&scripts, name)?;
    rt.call(&function, call.this, call.args)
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
    engine_call(rt, "wrap", vec![rt.number(number(node))]).map(Js)
}

/// The sibling `step` places from `node` that `keep` accepts.
fn sibling(s: &State, node: NodeId, step: isize, keep: impl Fn(NodeId) -> bool) -> Option<NodeId> {
    let children = s.host.children(s.host.parent(node)?);
    let at = children.iter().position(|&c| c == node)?;
    let mut i = at.checked_add_signed(step)?;
    while let Some(&c) = children.get(i) {
        if keep(c) {
            return Some(c);
        }
        i = i.checked_add_signed(step)?;
    }
    None
}

/// `text` as a script string, `null` for none.
fn string_or_null<'js, R: JsRuntime<'js>>(rt: &R, text: Option<String>) -> JsResult<Js<R::Value>> {
    text.map_or_else(|| Ok(rt.null()), |text| rt.string(&text))
        .map(Js)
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
    s.host
        .set_attribute(node, name, value)
        .map_err(|message| rt.throw_dom_exception("NotFoundError", &message))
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
                nodes.extend(s.host.children(nodes[at]));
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
    // `binding!(name, |s, rt, call| body)`: `body` gives a `JsResult` of something `ToJs`.
    // `bound!(name, script, |s, rt, call, node| body)`: a binding on a node wrapper, which
    // falls back to the prelude's `script` implementation on slow paths.
    macro_rules! binding {
        ($name:literal, |$s:ident, $rt:ident, $call:ident| $body:expr) => {{
            let $s = Rc::clone(state);
            let function = rt.new_function(
                $name,
                0,
                Box::new(move |$rt: &R, $call: Call<R::Value>| {
                    let _ = &$s;
                    #[allow(clippy::redundant_closure_call)]
                    // The closure lets a body `return` early.
                    let value = (|| $body)();
                    ToJs::to_js(value?, $rt)
                }),
            )?;
            rt.set(&bind, $name, function)?;
        }};
    }
    macro_rules! bound {
        ($name:literal, slow: $slow:literal, |$s:ident, $rt:ident, $call:ident, $node:ident| $body:expr) => {{
            let $s = Rc::clone(state);
            let function = rt.new_function(
                $name,
                0,
                Box::new(move |$rt: &R, $call: Call<R::Value>| {
                    let node = this_node($rt, &$call);
                    let Some($node) = node.filter(|_| !($slow && $s.bindings.slow.get())) else {
                        return script($rt, $name, $call);
                    };
                    #[allow(clippy::redundant_closure_call)]
                    // The closure lets a body `return` early.
                    let value = (|| $body)();
                    ToJs::to_js(value?, $rt)
                }),
            )?;
            rt.set(&bind, $name, function)?;
        }};
    }

    // ---- the prelude's state ----
    binding!("slow", |s, rt, call| {
        s.bindings
            .slow
            .set(call.arg(0).is_some_and(|v| rt.to_bool(v)));
        JsResult::Ok(())
    });
    binding!("listened", |s, rt, call| {
        if let Some(node) = node_arg(rt, &call)? {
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
    // A node was given a handler property for an event type / its handler was registered.
    binding!("handler", |s, rt, call| {
        if let Some(node) = node_arg(rt, &call)? {
            mark(&s.bindings.handlers, node, text_arg(rt, &call, 1, false)?);
        }
        JsResult::Ok(())
    });
    binding!("registered", |s, rt, call| {
        if let Some(node) = node_arg(rt, &call)? {
            mark(&s.bindings.registered, node, text_arg(rt, &call, 1, false)?);
        }
        JsResult::Ok(())
    });
    // The nodes among a dispatch path's `ids` whose event handler for `type` may still need
    // registering (`idl`: the platform defines that handler property, so only wrappers given
    // one can hold it): nodes given a handler property, nodes with the handler attribute,
    // and (for other types) wrappers with a function under the handler's name.
    binding!("handlerPath", |s, rt, call| {
        let ids = match call.arg(0) {
            Some(list) => rt.array_items(list)?,
            None => Vec::new(),
        };
        let kind = text_arg(rt, &call, 1, false)?;
        let name = format!("on{kind}");
        let idl = call.arg(2).is_some_and(|v| rt.to_bool(v));
        let mut out = Vec::new();
        for id in ids {
            let Some(node) = crate::natives::node(rt.to_number(&id)?) else {
                // The window: the prelude looks itself.
                out.push(id);
                continue;
            };
            if marked(&s.bindings.registered, node, &kind) {
                continue;
            }
            let candidate = marked(&s.bindings.handlers, node, &kind)
                || s.host.attribute(node, &name).is_some()
                || (!idl
                    && match rt.wrapper(wrapper_key(&s, node)) {
                        Some(wrapper) => rt.kind(&rt.get(&wrapper, &name)?) == ValueKind::Function,
                        None => false,
                    });
            if candidate {
                out.push(id);
            }
        }
        JsResult::Ok(Js(rt.new_array(out)?))
    });

    // ---- Node ----
    bound!("textContent.get", slow: false, |s, rt, call, node| {
        let text = match s.host.node_type(node) {
            Some(9) | None => None,
            _ => Some(s.host.text_content(node)),
        };
        string_or_null(rt, text)
    });
    bound!("textContent.set", slow: true, |s, rt, call, node| {
        match s.host.node_type(node) {
            Some(3 | 8) => {
                let text = text_arg(rt, &call, 0, true)?;
                s.host.set_text_content(node, &text);
            }
            Some(1) => {
                let text = text_arg(rt, &call, 0, true)?;
                let children = s.host.children(node);
                if text.is_empty() {
                    for &child in &children {
                        s.host.remove(child);
                    }
                } else {
                    s.host.set_text_content(node, &text);
                }
                removed(rt, &s, children)?;
            }
            _ => return script(rt, "textContent.set", call).map(Js),
        }
        JsResult::Ok(Js(rt.undefined()))
    });
    bound!("nodeValue.get", slow: false, |s, rt, call, node| {
        let text = match s.host.node_type(node) {
            Some(3 | 8) => Some(s.host.text_content(node)),
            _ => None,
        };
        string_or_null(rt, text)
    });
    bound!("data.get", slow: false, |s, rt, call, node| {
        JsResult::Ok(s.host.text_content(node))
    });

    // ---- tree ----
    bound!("parentNode.get", slow: false, |s, rt, call, node| {
        wrap(rt, &s, s.host.parent(node))
    });
    bound!("parentElement.get", slow: false, |s, rt, call, node| {
        wrap(rt, &s, s.host.parent(node).filter(|&p| is_element(&s, p)))
    });
    bound!("firstChild.get", slow: false, |s, rt, call, node| {
        wrap(rt, &s, s.host.children(node).first().copied())
    });
    bound!("lastChild.get", slow: false, |s, rt, call, node| {
        wrap(rt, &s, s.host.children(node).last().copied())
    });
    bound!("nextSibling.get", slow: false, |s, rt, call, node| {
        wrap(rt, &s, sibling(&s, node, 1, |_| true))
    });
    bound!("previousSibling.get", slow: false, |s, rt, call, node| {
        wrap(rt, &s, sibling(&s, node, -1, |_| true))
    });
    bound!("nextElementSibling.get", slow: false, |s, rt, call, node| {
        wrap(rt, &s, sibling(&s, node, 1, |c| is_element(&s, c)))
    });
    bound!("previousElementSibling.get", slow: false, |s, rt, call, node| {
        wrap(rt, &s, sibling(&s, node, -1, |c| is_element(&s, c)))
    });
    bound!("firstElementChild.get", slow: false, |s, rt, call, node| {
        let first = s.host.children(node).into_iter().find(|&c| is_element(&s, c));
        wrap(rt, &s, first)
    });
    bound!("lastElementChild.get", slow: false, |s, rt, call, node| {
        let last = s.host.children(node).into_iter().rev().find(|&c| is_element(&s, c));
        wrap(rt, &s, last)
    });
    bound!("childElementCount.get", slow: false, |s, rt, call, node| {
        #[allow(clippy::cast_precision_loss)]
        // Child counts are far below 2^53.
        let count = s.host.children(node).into_iter().filter(|&c| is_element(&s, c)).count() as f64;
        JsResult::Ok(count)
    });
    bound!("isConnected.get", slow: false, |s, rt, call, node| {
        JsResult::Ok(s.host.is_connected(node))
    });

    // ---- Element attributes ----
    bound!("getAttribute", slow: false, |s, rt, call, node| {
        let name = text_arg(rt, &call, 0, false)?;
        string_or_null(rt, s.host.attribute(node, &name))
    });
    bound!("hasAttribute", slow: false, |s, rt, call, node| {
        let name = text_arg(rt, &call, 0, false)?;
        JsResult::Ok(s.host.attribute(node, &name).is_some())
    });
    bound!("setAttribute", slow: true, |s, rt, call, node| {
        let name = text_arg(rt, &call, 0, false)?;
        let value = text_arg(rt, &call, 1, false)?;
        set_attribute(rt, &s, node, &name, &value)
    });
    bound!("removeAttribute", slow: true, |s, rt, call, node| {
        let name = text_arg(rt, &call, 0, false)?;
        s.host.remove_attribute(node, &name);
        JsResult::Ok(())
    });
    bound!("className.get", slow: false, |s, rt, call, node| {
        JsResult::Ok(s.host.attribute(node, "class").unwrap_or_default())
    });
    bound!("className.set", slow: true, |s, rt, call, node| {
        let value = text_arg(rt, &call, 0, false)?;
        set_attribute(rt, &s, node, "class", &value)
    });
    bound!("id.get", slow: false, |s, rt, call, node| {
        JsResult::Ok(s.host.attribute(node, "id").unwrap_or_default())
    });
    bound!("id.set", slow: true, |s, rt, call, node| {
        let value = text_arg(rt, &call, 0, false)?;
        set_attribute(rt, &s, node, "id", &value)
    });

    rt.set(table, "bind", bind)
}
