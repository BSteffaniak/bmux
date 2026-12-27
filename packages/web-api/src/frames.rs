//! Nested browsing contexts: each `<iframe>` document gets its own realm in the page's engine
//! heap (its own global object, builtins and prelude), linked to its parent through
//! `contentWindow` / `contentDocument`, `parent` / `top` / `frames` / `frameElement`, and
//! `postMessage`.
//!
//! A frame is created the first time a script reaches it (`contentWindow`, `frames[i]`) or when
//! its parent document finishes loading, whichever is first: documents without frames pay
//! nothing. Its scripts run then, and `load` fires at the `<iframe>`. Same-origin windows are
//! the frame's global object itself; a cross-origin one is a restricted window object made by
//! the viewing realm (`postMessage`, `location` assignment, `closed`, `frames`, `length`,
//! `parent`, `top`, `self` / `window`, `focus` / `blur` / `close`). Engines with a single realm
//! (`JsRuntime::create_realm` returning `None`) have no frames: `contentWindow` stays `null`.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::rc::{Rc, Weak};

use bmux_html_models::{ConsoleLevel, NodeId};

use crate::host::FrameDocument;
use crate::natives::{self, number};
use crate::platform::{self, State};
use crate::runtime::{Call, JsResult, JsRuntime, RealmId, in_realm};

/// Every browsing context of a page, by frame id (0 is the top-level document).
#[derive(Default)]
pub struct Frames {
    states: RefCell<Vec<Weak<State>>>,
    /// The next opaque origin's number.
    opaque: Cell<u64>,
}

impl Frames {
    /// A fresh frame id.
    fn allocate(&self) -> usize {
        let mut states = self.states.borrow_mut();
        states.push(Weak::new());
        states.len() - 1
    }

    /// Records `state` under its id.
    pub fn register(&self, state: &Rc<State>) {
        if let Some(slot) = self.states.borrow_mut().get_mut(state.frame.id) {
            *slot = Rc::downgrade(state);
        }
    }

    fn get(&self, id: usize) -> Option<Rc<State>> {
        self.states.borrow().get(id).and_then(Weak::upgrade)
    }

    /// The browsing context whose realm is `realm`.
    fn by_realm(&self, realm: RealmId) -> Option<Rc<State>> {
        self.states
            .borrow()
            .iter()
            .filter_map(Weak::upgrade)
            .find(|state| state.frame.realm == realm)
    }

    /// The shown frame whose layout id is `frame`.
    pub fn by_layout(&self, frame: bmux_html_models::FrameId) -> Option<Rc<State>> {
        if frame == bmux_html_models::FrameId::TOP {
            return None;
        }
        self.states
            .borrow()
            .iter()
            .filter_map(Weak::upgrade)
            .find(|state| state.frame.layout == frame)
    }

    /// Every live browsing context below the top-level one, in creation order.
    pub fn nested(&self) -> Vec<Rc<State>> {
        self.states
            .borrow()
            .iter()
            .skip(1)
            .filter_map(Weak::upgrade)
            .collect()
    }

    /// A new opaque origin (it is same-origin only with itself and what inherits it).
    fn opaque_origin(&self) -> String {
        let n = self.opaque.get() + 1;
        self.opaque.set(n);
        format!("null#{n}")
    }

    /// The origin of a document at `url`: `scheme://host[:port]`, `file://` for every local
    /// file, otherwise a new opaque origin.
    pub fn origin_of(&self, url: &str) -> String {
        switchy_url::Url::parse(url)
            .ok()
            .and_then(|url| {
                let scheme = url.scheme().to_string();
                if scheme == "file" {
                    return Some("file://".to_string());
                }
                let host = url.hostname().to_string();
                if host.is_empty()
                    || !matches!(
                        scheme.as_str(),
                        "http" | "https" | "ws" | "wss" | "ftp" | "bmux-page"
                    )
                {
                    return None;
                }
                Some(url.port().map_or_else(
                    || format!("{scheme}://{host}"),
                    |port| format!("{scheme}://{host}:{port}"),
                ))
            })
            .unwrap_or_else(|| self.opaque_origin())
    }
}

/// The engine's module loader: each realm resolves and loads through its own document's
/// modules (import maps, fetch policy).
pub struct FrameModules {
    frames: Rc<Frames>,
    top: Rc<crate::modules::PageModules>,
}

impl FrameModules {
    /// A loader for the page's frames, `top` for the top-level document.
    #[must_use]
    pub const fn new(frames: Rc<Frames>, top: Rc<crate::modules::PageModules>) -> Self {
        Self { frames, top }
    }

    fn modules(&self, realm: RealmId) -> Rc<crate::modules::PageModules> {
        self.frames
            .by_realm(realm)
            .map_or_else(|| Rc::clone(&self.top), |state| Rc::clone(&state.modules))
    }
}

impl crate::runtime::ModuleLoader for FrameModules {
    fn resolve(&self, base: &str, specifier: &str) -> Result<String, String> {
        self.top.resolve(base, specifier)
    }

    fn load(&self, url: &str) -> Result<String, String> {
        self.top.load(url)
    }

    fn resolve_in(&self, realm: RealmId, base: &str, specifier: &str) -> Result<String, String> {
        self.modules(realm).resolve(base, specifier)
    }

    fn load_in(&self, realm: RealmId, url: &str) -> Result<String, String> {
        self.modules(realm).load(url)
    }
}

/// Where a browsing context sits among the page's frames.
pub struct FrameInfo {
    /// Its id in [`Frames`].
    pub id: usize,
    /// Its realm.
    pub realm: RealmId,
    /// The parent context's id and the `<iframe>` in the parent document.
    pub parent: Option<(usize, NodeId)>,
    /// Its origin (`null#n` for an opaque one; see [`Frames::origin_of`]).
    pub origin: String,
    /// Whether its scripts run.
    pub scripts: bool,
    /// Its base URL is its parent's (`srcdoc`, `about:blank`), not its own URL.
    pub inherits_base: bool,
    /// Its id in the page's layout (`FrameId::TOP` for the top-level document, or a frame
    /// that is not shown): host events at its nodes carry it.
    pub layout: bmux_html_models::FrameId,
    /// Child contexts by `<iframe>` element (`None`: the host has no frame for it).
    pub children: RefCell<BTreeMap<NodeId, Option<Rc<State>>>>,
    /// All contexts of the page.
    pub frames: Rc<Frames>,
}

impl FrameInfo {
    /// The top-level document's frame record.
    #[must_use]
    pub fn top(frames: Rc<Frames>, url: &str) -> Self {
        let id = frames.allocate();
        let origin = frames.origin_of(url);
        Self {
            id,
            realm: RealmId::MAIN,
            parent: None,
            origin,
            scripts: true,
            inherits_base: false,
            layout: bmux_html_models::FrameId::TOP,
            children: RefCell::new(BTreeMap::new()),
            frames,
        }
    }

    /// The origin as `MessageEvent.origin` and `location.origin` show it.
    #[must_use]
    pub fn serialized_origin(&self) -> &str {
        if self.origin.starts_with("null") {
            "null"
        } else {
            &self.origin
        }
    }
}

/// Releases the nodes whose wrappers collections freed from the engine's wrapper table (and
/// nothing else wraps), each in its own frame's realm.
///
/// # Errors
///
/// * A realm's release throws.
pub fn release_wrappers<'js, R: JsRuntime<'js>>(rt: &R, state: &State) -> JsResult<()> {
    let freed = rt.take_freed_wrappers();
    if freed.is_empty() {
        return Ok(());
    }
    let mut by_realm: BTreeMap<u32, Vec<NodeId>> = BTreeMap::new();
    for key in freed {
        let (realm, node) = natives::wrapper_node(key);
        by_realm.entry(realm.0).or_default().push(node);
    }
    for (realm, nodes) in by_realm {
        let realm = RealmId(realm);
        // A removed frame's nodes went with its document.
        let owner = if realm == state.frame.realm {
            None
        } else {
            match state.frame.frames.by_realm(realm) {
                Some(owner) => Some(owner),
                None => continue,
            }
        };
        // The listener functions the bindings kept went with the wrappers.
        let bindings = &owner.as_deref().unwrap_or(state).bindings;
        for &node in &nodes {
            bindings.drop_listeners(node);
        }
        let ids = rt.new_array(nodes.into_iter().map(|n| rt.number(number(n))).collect())?;
        in_realm(rt, realm, || {
            platform::engine_call(rt, "releaseWrappers", vec![ids])
        })?;
    }
    Ok(())
}

fn same_origin(a: &State, b: &State) -> bool {
    a.frame.origin == b.frame.origin
}

/// The browsing context `element` hosts, creating it (and running its scripts) on first use.
///
/// # Errors
///
/// * A script it runs hit a resource bound (other script errors are reported).
pub fn open<'js, R: JsRuntime<'js>>(
    rt: &R,
    parent: &Rc<State>,
    element: NodeId,
) -> JsResult<Option<Rc<State>>> {
    if let Some(known) = parent.frame.children.borrow().get(&element) {
        return Ok(known.clone());
    }
    // Recorded first: a frame its own scripts reach again while loading is not opened twice.
    parent.frame.children.borrow_mut().insert(element, None);
    let Some(document) = parent.host.open_frame(element) else {
        return Ok(None);
    };
    let Some(realm) = rt.create_realm() else {
        return Ok(None);
    };
    let child = new_state(parent, document, realm, element);
    let installed = in_realm(rt, realm, || platform::install_platform(rt, &child));
    if let Err(error) = installed {
        let text = platform::exception_text(rt, error);
        parent
            .host
            .log(ConsoleLevel::Error, format!("cannot start a frame: {text}"));
        return Ok(None);
    }
    parent
        .frame
        .children
        .borrow_mut()
        .insert(element, Some(Rc::clone(&child)));
    in_realm(rt, realm, || run_document(rt, &child))?;
    in_realm(rt, parent.frame.realm, || {
        platform::engine_call(rt, "frameLoaded", vec![rt.number(number(element))]).map(|_| ())
    })?;
    Ok(Some(child))
}

fn new_state(
    parent: &Rc<State>,
    document: FrameDocument,
    realm: RealmId,
    element: NodeId,
) -> Rc<State> {
    let frames = Rc::clone(&parent.frame.frames);
    let id = frames.allocate();
    // A frame that inherits its parent's origin shares it, opaque ones included.
    let origin = if document.opaque_origin {
        frames.opaque_origin()
    } else if document.inherits_origin {
        parent.frame.origin.clone()
    } else {
        frames.origin_of(&document.url)
    };
    let host = Rc::clone(&document.host);
    let inherits_base = document.url.starts_with("about:");
    let state = Rc::new(State {
        bindings: crate::bindings::Bindings::default(),
        compressions: Rc::clone(&parent.compressions),
        modules: Rc::new(crate::modules::PageModules::new(Rc::clone(&document.host))),
        fault: Rc::clone(&parent.fault),
        // `srcdoc` and `about:blank` documents report their own URL and resolve against their
        // parent's base URL (`inherits_base`).
        document_url: RefCell::new(Some(document.url)),
        compile_hooked: parent.compile_hooked,
        compile_active: Rc::clone(&parent.compile_active),
        frame: FrameInfo {
            id,
            realm,
            parent: Some((parent.frame.id, element)),
            origin,
            scripts: document.scripts,
            inherits_base,
            layout: document.frame,
            children: RefCell::new(BTreeMap::new()),
            frames: Rc::clone(&frames),
        },
        host,
    });
    frames.register(&state);
    state
}

/// Runs a frame document's scripts as a parser would (in the frame's realm, within the turn
/// that opened it), opens its own frames, then fires `DOMContentLoaded` and `load`.
fn run_document<'js, R: JsRuntime<'js>>(rt: &R, state: &Rc<State>) -> JsResult<()> {
    if state.frame.scripts {
        platform::run_scripts_in(rt, state)?;
    } else {
        platform::engine_call(rt, "interactive", Vec::new())?;
    }
    open_all(rt, state)?;
    platform::engine_call(rt, "loaded", Vec::new()).map(|_| ())
}

/// Opens the browsing context of every `<iframe>` in `state`'s document.
///
/// # Errors
///
/// * A frame's script hit a resource bound.
pub fn open_all<'js, R: JsRuntime<'js>>(rt: &R, state: &Rc<State>) -> JsResult<()> {
    let host = &state.host;
    let iframes = host
        .query_selector_all(host.document(), "iframe")
        .unwrap_or_default();
    for element in iframes {
        open(rt, state, element)?;
    }
    Ok(())
}

/// Forgets `element`'s browsing context (its `src` or `srcdoc` changed, or it left the
/// document); the next use opens a new one.
fn close(state: &State, element: NodeId) {
    let closed = state.frame.children.borrow_mut().remove(&element);
    if let Some(child) = closed {
        if let Some(child) = child {
            close_requests(&child);
        }
        state.host.close_frame(element);
    }
}

/// Closes the open requests of `state`'s document and of those in its frames.
pub fn close_requests(state: &State) {
    if let Some(requests) = state.host.requests() {
        requests.close_all();
    }
    for child in state.frame.children.borrow().values().flatten() {
        close_requests(child);
    }
}

/// Closes the browsing contexts of `<iframe>`s that left `state`'s document, and of those in
/// its frames.
pub fn close_removed(state: &State) {
    let mut removed = Vec::new();
    let mut open = Vec::new();
    for (&element, child) in state.frame.children.borrow().iter() {
        if state.host.is_connected(element) {
            open.extend(child.clone());
        } else {
            removed.push(element);
        }
    }
    for element in removed {
        close(state, element);
    }
    for child in open {
        close_removed(&child);
    }
}

/// `target`'s window as `viewer` sees it: its global object when they are same-origin, else
/// the viewer's restricted window object for it.
fn window_for<'js, R: JsRuntime<'js>>(
    rt: &R,
    viewer: &State,
    target: &State,
) -> JsResult<R::Value> {
    if same_origin(viewer, target) {
        Ok(in_realm(rt, target.frame.realm, || rt.global()))
    } else {
        in_realm(rt, viewer.frame.realm, || {
            platform::engine_call(
                rt,
                "remoteWindow",
                vec![rt.number(id_number(target.frame.id))],
            )
        })
    }
}

#[allow(clippy::cast_precision_loss)] // Frame ids are small.
const fn id_number(id: usize) -> f64 {
    id as f64
}

fn parent_of(state: &State) -> Option<(Rc<State>, NodeId)> {
    let (id, element) = state.frame.parent?;
    state.frame.frames.get(id).map(|parent| (parent, element))
}

fn top_of(state: &Rc<State>) -> Rc<State> {
    let mut current = Rc::clone(state);
    while let Some((parent, _)) = parent_of(&current) {
        current = parent;
    }
    current
}

/// The child contexts of `state`'s document in document order.
fn child_frames(state: &State) -> Vec<Rc<State>> {
    let host = &state.host;
    let order = host
        .query_selector_all(host.document(), "iframe")
        .unwrap_or_default();
    let children = state.frame.children.borrow();
    order
        .into_iter()
        .filter_map(|element| children.get(&element).cloned().flatten())
        .collect()
}

/// `postMessage(message, targetOrigin)` from `source` to `target`: the message is cloned into
/// the target's realm now and delivered as a `message` event in a task, unless
/// `target_origin` does not match the target's origin.
fn post<'js, R: JsRuntime<'js>>(
    rt: &R,
    source: &Rc<State>,
    target: &Rc<State>,
    message: R::Value,
    target_origin: &str,
) -> JsResult<()> {
    let matches = match target_origin {
        "*" => true,
        "/" => same_origin(source, target),
        other => {
            let Ok(url) = switchy_url::Url::parse(other) else {
                return Err(rt.throw_dom_exception(
                    "SyntaxError",
                    &format!("invalid target origin '{other}'"),
                ));
            };
            let wanted = source.frame.frames.origin_of(url.href());
            wanted == target.frame.origin
        }
    };
    if !matches {
        return Ok(());
    }
    let origin = rt.string(source.frame.serialized_origin())?;
    let source_window = window_for(rt, target, source)?;
    in_realm(rt, target.frame.realm, || {
        platform::engine_call(rt, "receiveMessage", vec![message, origin, source_window])
            .map(|_| ())
    })
}

/// The target origin argument of `postMessage` (a string, or `options.targetOrigin`).
fn target_origin<'js, R: JsRuntime<'js>>(rt: &R, call: &Call<R::Value>) -> JsResult<String> {
    let Some(options) = call.arg(1) else {
        return Ok("/".to_string());
    };
    match rt.kind(options) {
        crate::runtime::ValueKind::Undefined => Ok("/".to_string()),
        crate::runtime::ValueKind::Object => {
            let value = rt.get(options, "targetOrigin")?;
            if rt.kind(&value) == crate::runtime::ValueKind::Undefined {
                Ok("/".to_string())
            } else {
                rt.to_string(&value)
            }
        }
        _ => rt.to_string(options),
    }
}

fn element_arg<'js, R: JsRuntime<'js>>(rt: &R, call: &Call<R::Value>) -> JsResult<Option<NodeId>> {
    Ok(match call.arg(0) {
        Some(v) => natives::node(rt.to_number(v)?),
        None => None,
    })
}

fn frame_arg<'js, R: JsRuntime<'js>>(
    rt: &R,
    s: &State,
    call: &Call<R::Value>,
) -> JsResult<Option<Rc<State>>> {
    let id = match call.arg(0) {
        Some(v) => rt.to_number(v)?,
        None => return Ok(None),
    };
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // A small id.
    let id = id.max(0.0) as usize;
    Ok(s.frame.frames.get(id))
}

/// Installs the frame natives on the realm's native table.
///
/// # Errors
///
/// * The engine fails to create a function.
#[allow(clippy::too_many_lines)] // One native per arm.
pub fn install<'js, R: JsRuntime<'js>>(
    rt: &R,
    state: &Rc<State>,
    table: &R::Value,
) -> JsResult<()> {
    // Each native is a bound function of the document's state, made on first use.
    let bound: crate::runtime::BoundState = Rc::clone(state) as crate::runtime::BoundState;
    macro_rules! native {
        ($name:literal, |$rt:ident, $s:ident, $call:ident| $body:expr) => {{
            fn native<'js, R: JsRuntime<'js>>(
                $rt: &R,
                state: &crate::runtime::BoundState,
                $call: &Call<R::Value>,
                _: u32,
            ) -> JsResult<R::Value> {
                let owned = Rc::downcast::<State>(Rc::clone(state)).map_err(|_| {
                    crate::runtime::JsError::Message("a native has no document state".into())
                })?;
                crate::probe::native_called($name);
                let $s = &owned;
                let _ = &$call;
                $body
            }
            rt.define_bound_method(table, $name, 0, native::<R>, &bound, 0)?;
        }};
    }
    // `iframe.contentWindow`.
    native!("frameWindow", |rt, s, call| {
        let Some(node) = element_arg(rt, call)? else {
            return Ok(rt.null());
        };
        open(rt, s, node)?.map_or_else(|| Ok(rt.null()), |child| window_for(rt, s, &child))
    });
    // `iframe.contentDocument`.
    native!("frameDocument", |rt, s, call| {
        let Some(node) = element_arg(rt, call)? else {
            return Ok(rt.null());
        };
        match open(rt, s, node)? {
            Some(child) if same_origin(s, &child) => {
                in_realm(rt, child.frame.realm, || rt.get(&rt.global(), "document"))
            }
            _ => Ok(rt.null()),
        }
    });
    // The `src` or `srcdoc` of an `<iframe>` changed, or it left the document.
    native!("frameChanged", |rt, s, call| {
        let Some(node) = element_arg(rt, call)? else {
            return Ok(rt.undefined());
        };
        let had = s.frame.children.borrow().contains_key(&node);
        close(s, node);
        if had && s.host.is_connected(node) {
            open(rt, s, node)?;
        }
        Ok(rt.undefined())
    });
    // `parent`, `top`.
    native!("parentWindow", |rt, s, call| match parent_of(s) {
        Some((parent, _)) => window_for(rt, s, &parent),
        None => Ok(rt.global()),
    });
    native!("topWindow", |rt, s, call| {
        let top = top_of(s);
        if Rc::ptr_eq(&top, s) {
            Ok(rt.global())
        } else {
            window_for(rt, s, &top)
        }
    });
    // `frameElement`: the `<iframe>` in a same-origin parent, else `null`.
    native!("frameElement", |rt, s, call| match parent_of(s) {
        Some((parent, node)) if same_origin(s, &parent) => in_realm(rt, parent.frame.realm, || {
            platform::engine_call(rt, "nodeWrapper", vec![rt.number(number(node))])
        }),
        _ => Ok(rt.null()),
    });
    // `length` and `frames[i]`.
    native!("frameCount", |rt, s, call| {
        open_all(rt, s)?;
        #[allow(clippy::cast_precision_loss)] // A small count.
        Ok(rt.number(child_frames(s).len() as f64))
    });
    native!("frameAt", |rt, s, call| {
        let index = match call.arg(0) {
            Some(v) => rt.to_number(v)?,
            None => -1.0,
        };
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Checked first.
        let child = (index >= 0.0)
            .then(|| child_frames(s).into_iter().nth(index as usize))
            .flatten();
        child.map_or_else(|| Ok(rt.undefined()), |child| window_for(rt, s, &child))
    });
    // `window.postMessage`, called on this realm's window from any realm: the source is the
    // realm that called.
    native!("postMessage", |rt, s, call| {
        let target_origin = target_origin(rt, call)?;
        let source = s
            .frame
            .frames
            .by_realm(rt.caller_realm())
            .unwrap_or_else(|| Rc::clone(s));
        let message = call.arg(0).cloned().unwrap_or_else(|| rt.undefined());
        post(rt, &source, s, message, &target_origin)?;
        Ok(rt.undefined())
    });
    // What this realm's restricted window of frame `id` does.
    native!("remotePost", |rt, s, call| {
        let Some(target) = frame_arg(rt, s, call)? else {
            return Ok(rt.undefined());
        };
        let message = call.arg(1).cloned().unwrap_or_else(|| rt.undefined());
        let shifted = Call {
            this: call.this.clone(),
            args: call.args.iter().skip(1).cloned().collect(),
        };
        let target_origin = target_origin(rt, &shifted)?;
        post(rt, s, &target, message, &target_origin)?;
        Ok(rt.undefined())
    });
    native!("remoteParent", |rt, s, call| {
        let Some(target) = frame_arg(rt, s, call)? else {
            return Ok(rt.null());
        };
        match parent_of(&target) {
            Some((parent, _)) => window_for(rt, s, &parent),
            None => window_for(rt, s, &target),
        }
    });
    native!("remoteTop", |rt, s, call| {
        let Some(target) = frame_arg(rt, s, call)? else {
            return Ok(rt.null());
        };
        let top = top_of(&target);
        window_for(rt, s, &top)
    });
    native!("remoteFrames", |rt, s, call| {
        let Some(target) = frame_arg(rt, s, call)? else {
            return Ok(rt.number(0.0));
        };
        #[allow(clippy::cast_precision_loss)] // A small count.
        Ok(rt.number(child_frames(&target).len() as f64))
    });
    // `location.href = url` on a frame's window: navigate that frame.
    native!("remoteNavigate", |rt, s, call| {
        let Some(target) = frame_arg(rt, s, call)? else {
            return Ok(rt.undefined());
        };
        let href = call.arg(1).map_or(Ok(String::new()), |v| rt.to_string(v))?;
        navigate(rt, &target, &href)?;
        Ok(rt.undefined())
    });
    // The document URL (`location.href`, `document.URL`) and, for a frame whose base URL is
    // its parent's, that base (`null` otherwise: the base follows the document URL).
    native!("documentUrl", |rt, s, call| rt.string(&s.url()));
    native!("inheritedBase", |rt, s, call| if s.frame.inherits_base {
        rt.string(&s.base_url())
    } else {
        Ok(rt.null())
    });
    // This context's own origin as `location.origin` / `window.origin` show it.
    native!("frameOrigin", |rt, s, call| rt
        .string(s.frame.serialized_origin()));
    Ok(())
}

/// Navigates a frame to `href` (resolved against the frame's document): its `<iframe>`'s
/// `src` changes, and a new document and realm replace the old ones.
pub fn navigate<'js, R: JsRuntime<'js>>(rt: &R, target: &Rc<State>, href: &str) -> JsResult<()> {
    let Some((parent, element)) = parent_of(target) else {
        target.host.navigate(href);
        return Ok(());
    };
    let url = target.resolve(href);
    let _ = parent.host.set_attribute(element, "src", &url);
    parent.host.remove_attribute(element, "srcdoc");
    close(&parent, element);
    open(rt, &parent, element).map(|_| ())
}
