//! Nested browsing contexts: each `<iframe>` document gets its own realm in the page's engine
//! heap (its own global object, builtins and prelude), linked to its parent through
//! `contentWindow` / `contentDocument`, `parent` / `top` / `frames` / `frameElement`, and
//! `postMessage`.
//!
//! A frame is created the first time a script reaches it (`contentWindow`, `frames[i]`), or
//! after its parent document's `DOMContentLoaded`, or, for one put in later, in the next tick:
//! documents without frames pay nothing. Its scripts run then, and `load` fires at the
//! `<iframe>`, in a task of its own if a script's use made the frame. It fires for a document
//! that could not be loaded or shown, too. Same-origin windows are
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

/// The most frames of a page that are open at once, those in frames included. More stay empty.
const MAX_FRAMES: usize = 1000;

/// How deep frames may be in frames. Deeper ones stay empty.
const MAX_DEPTH: usize = 10;

/// How often `load` of a page waits for frames that came while it waited for others.
pub const ROUNDS_BEFORE_LOAD: usize = 8;

/// Every browsing context of a page, by frame id (0 is the top-level document).
#[derive(Default)]
pub struct Frames {
    states: RefCell<BTreeMap<usize, Weak<State>>>,
    /// The next id.
    next: Cell<usize>,
    /// Whether frames wait for the next tick, to load or to have their `load` told.
    work: Cell<bool>,
    /// Whether the `load` of a document waits for scripts (see [`FrameInfo::load_due`]).
    loads_due: Cell<bool>,
    /// The next opaque origin's number.
    opaque: Cell<u64>,
}

impl Frames {
    /// A fresh frame id.
    fn allocate(&self) -> usize {
        let id = self.next.get();
        self.next.set(id + 1);
        id
    }

    /// Records `state` under its id.
    pub fn register(&self, state: &Rc<State>) {
        let mut states = self.states.borrow_mut();
        // (Now and then, those that are gone.)
        if state.frame.id.is_multiple_of(64) {
            states.retain(|_, state| state.strong_count() > 0);
        }
        states.insert(state.frame.id, Rc::downgrade(state));
    }

    /// Whether frames wait for the next tick.
    #[must_use]
    pub const fn has_work(&self) -> bool {
        self.work.get()
    }

    /// Whether frames waited for this tick.
    #[must_use]
    pub const fn take_work(&self) -> bool {
        self.work.replace(false)
    }

    /// Whether the `load` of a document waits for scripts.
    #[must_use]
    pub const fn has_loads_due(&self) -> bool {
        self.loads_due.get()
    }

    /// Notes whether some still do.
    pub fn set_loads_due(&self, are_due: bool) {
        self.loads_due.set(are_due);
    }

    fn get(&self, id: usize) -> Option<Rc<State>> {
        self.states.borrow().get(&id).and_then(Weak::upgrade)
    }

    /// The browsing context whose realm is `realm`.
    fn by_realm(&self, realm: RealmId) -> Option<Rc<State>> {
        self.states
            .borrow()
            .values()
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
            .values()
            .filter_map(Weak::upgrade)
            .find(|state| state.frame.layout == frame)
    }

    /// Every open browsing context below the top-level one, in creation order. (A script may
    /// hold the window of one that is closed.)
    pub fn nested(&self) -> Vec<Rc<State>> {
        self.states
            .borrow()
            .range(1..)
            .filter_map(|(_, state)| state.upgrade())
            .filter(|state| !state.frame.is_closed.get())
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

    fn is_ready_in(&self, realm: RealmId, url: &str) -> bool {
        self.modules(realm).is_ready(url)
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
    /// The `<iframe>`s whose documents are still to load, in that order.
    waiting: RefCell<Vec<NodeId>>,
    /// The `<iframe>`s that `load` is still to be told at, with their contexts' ids.
    news: RefCell<Vec<(NodeId, Option<usize>)>>,
    /// The document has loaded (its window's `load` is due or was fired).
    pub is_loaded: Cell<bool>,
    /// Its `load` is due, but waits for scripts that scripts inserted, here or in its frames.
    pub load_due: Cell<bool>,
    /// Its `<iframe>` left the document or shows another one.
    is_closed: Cell<bool>,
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
            waiting: RefCell::default(),
            news: RefCell::default(),
            is_loaded: Cell::new(false),
            load_due: Cell::new(false),
            is_closed: Cell::new(false),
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

/// Whether `state`'s document is still shown: it, and those it is in, did not leave.
pub fn is_open(state: &State) -> bool {
    !state.frame.is_closed.get()
        && state.frame.parent.is_none_or(|(parent, element)| {
            state
                .frame
                .frames
                .get(parent)
                .is_some_and(|parent| parent.host.is_connected(element) && is_open(&parent))
        })
}

/// Has the `<iframe>`s put into `state`'s document wait for their turn to load. One that was
/// moved loads again, as in browsers.
pub fn note_inserted(state: &State) {
    let inserted = state.host.take_inserted_frames();
    for element in inserted {
        if state.frame.children.borrow().contains_key(&element) {
            close(state, element);
        }
        wait(state, element);
    }
    let frame = &state.frame;
    if frame.is_loaded.get() && (!frame.waiting.borrow().is_empty() || has_news(state)) {
        frame.frames.work.set(true);
    }
}

/// Has `element`'s document load when it is its turn.
fn wait(state: &State, element: NodeId) {
    let mut waiting = state.frame.waiting.borrow_mut();
    if !waiting.contains(&element) {
        waiting.push(element);
    }
    if state.frame.is_loaded.get() {
        state.frame.frames.work.set(true);
    }
}

/// The `<iframe>`s of `state`'s document that wait for their turn to load.
pub fn take_waiting(state: &State) -> Vec<NodeId> {
    note_inserted(state);
    state.frame.waiting.take()
}

/// Whether there are frames whose `load` is still to be told.
pub fn has_news(state: &State) -> bool {
    !state.frame.news.borrow().is_empty()
}

/// Fires `load` at the `<iframe>`s of `state`'s document whose frames loaded (in its realm).
///
/// # Errors
///
/// * A listener hit a resource bound.
pub fn tell_loads<'js, R: JsRuntime<'js>>(rt: &R, state: &Rc<State>) -> JsResult<()> {
    for (element, id) in state.frame.news.take() {
        let is_shown = state
            .frame
            .children
            .borrow()
            .get(&element)
            .is_some_and(|child| child.as_ref().map(|child| child.frame.id) == id);
        if is_shown && state.host.is_connected(element) && is_open(state) {
            platform::engine_call(rt, "frameLoaded", vec![rt.number(number(element))])?;
        }
    }
    Ok(())
}

/// What became of a frame.
enum Started {
    /// The engine has no frames.
    Unsupported,
    /// It stays without a document.
    Empty,
    Loaded(Rc<State>),
}

/// The browsing context `element` hosts, creating it (and running its scripts) on first use.
/// `load` at the element is left to [`tell_loads`].
///
/// # Errors
///
/// * A script it runs hit a resource bound (other script errors are reported).
pub fn open<'js, R: JsRuntime<'js>>(
    rt: &R,
    parent: &Rc<State>,
    element: NodeId,
) -> JsResult<Option<Rc<State>>> {
    note_inserted(parent);
    if !is_open(parent) {
        return Ok(None);
    }
    if let Some(known) = parent.frame.children.borrow().get(&element) {
        return Ok(known.clone());
    }
    if !parent.host.is_connected(element) {
        return Ok(None);
    }
    parent.frame.waiting.borrow_mut().retain(|&e| e != element);
    // Recorded first: a frame its own scripts reach again while loading is not opened twice.
    parent.frame.children.borrow_mut().insert(element, None);
    let child = match start(rt, parent, element)? {
        Started::Unsupported => return Ok(None),
        Started::Empty => None,
        Started::Loaded(child) => Some(child),
    };
    if !child
        .as_ref()
        .is_some_and(|child| child.frame.load_due.get())
    {
        note_loaded(parent, element, child.as_ref());
    }
    Ok(child)
}

/// Has `load` told at `element`, whose document loaded (or has none).
fn note_loaded(parent: &State, element: NodeId, child: Option<&Rc<State>>) {
    let id = child.map(|child| child.frame.id);
    parent.frame.news.borrow_mut().push((element, id));
    if parent.frame.is_loaded.get() {
        parent.frame.frames.work.set(true);
    }
}

/// Whether the `load` of `state`'s document waits for scripts that scripts inserted, there or in
/// its frames.
pub fn is_load_held(state: &State) -> bool {
    state.waiting_scripts.get() > 0
        || state
            .frame
            .children
            .borrow()
            .values()
            .flatten()
            .any(|child| child.frame.load_due.get() && is_open(child))
}

/// Fires `load` of `state`'s document (in its realm), or has it wait ([`is_load_held`]).
///
/// # Errors
///
/// * A listener hit a resource bound.
pub fn finish_load<'js, R: JsRuntime<'js>>(rt: &R, state: &Rc<State>) -> JsResult<()> {
    if !is_open(state) {
        return Ok(());
    }
    if is_load_held(state) {
        state.frame.load_due.set(true);
        state.frame.frames.loads_due.set(true);
        return Ok(());
    }
    state.frame.is_loaded.set(true);
    note_inserted(state);
    platform::engine_call(rt, "loaded", Vec::new()).map(|_| ())
}

/// [`finish_load`] of a document whose `load` waited and need not wait longer, and has it told
/// at its `<iframe>`.
///
/// # Errors
///
/// * As [`finish_load`].
pub fn finish_held_load<'js, R: JsRuntime<'js>>(rt: &R, state: &Rc<State>) -> JsResult<()> {
    // (First: whatever its listeners do, this ends.)
    state.frame.load_due.set(false);
    tell_loads(rt, state)?;
    finish_load(rt, state)?;
    if !state.frame.load_due.get()
        && is_open(state)
        && let Some((parent, element)) = parent_of(state)
    {
        note_loaded(&parent, element, Some(state));
    }
    Ok(())
}

fn start<'js, R: JsRuntime<'js>>(rt: &R, parent: &Rc<State>, element: NodeId) -> JsResult<Started> {
    let mut within = vec![address(parent)];
    let mut outer = Rc::clone(parent);
    while let Some((next, _)) = parent_of(&outer) {
        within.push(address(&next));
        outer = next;
    }
    let refused = if within.len() > MAX_DEPTH {
        Some(format!("frames may be only {MAX_DEPTH} deep in frames"))
    } else if parent.frame.frames.nested().len() >= MAX_FRAMES {
        Some(format!("a page may have only {MAX_FRAMES} frames"))
    } else {
        None
    };
    if let Some(why) = refused {
        parent
            .host
            .log(ConsoleLevel::Error, format!("a frame stays empty: {why}"));
        return Ok(Started::Empty);
    }
    let Some(document) = parent.host.open_frame(element, &within) else {
        return Ok(Started::Empty);
    };
    let Some(realm) = rt.create_realm() else {
        finish_parsing(&*document.host);
        return Ok(Started::Unsupported);
    };
    let child = new_state(parent, document, realm, element);
    let installed = in_realm(rt, realm, || platform::install_platform(rt, &child));
    if let Err(error) = installed {
        let text = platform::exception_text(rt, error);
        parent
            .host
            .log(ConsoleLevel::Error, format!("cannot start a frame: {text}"));
        finish_parsing(&*child.host);
        return Ok(Started::Empty);
    }
    parent
        .frame
        .children
        .borrow_mut()
        .insert(element, Some(Rc::clone(&child)));
    let ran = in_realm(rt, realm, || run_document(rt, &child));
    if is_open(&child) {
        finish_parsing(&*child.host);
    }
    ran?;
    Ok(Started::Loaded(child))
}

/// Parses a document whose scripts do not run, or were stopped, to the end.
fn finish_parsing(host: &dyn crate::WebHost) {
    while host.next_parser_script().is_some() {}
}

/// The URL of `state`'s document without its fragment.
fn address(state: &State) -> String {
    let url = state.url();
    url.split('#').next().unwrap_or_default().to_string()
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
        waiting_scripts: std::cell::Cell::new(0),
        waiting_images: std::cell::Cell::new(0),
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
            waiting: RefCell::default(),
            news: RefCell::default(),
            is_loaded: Cell::new(false),
            load_due: Cell::new(false),
            is_closed: Cell::new(false),
            frames: Rc::clone(&frames),
        },
        host,
    });
    frames.register(&state);
    state
}

/// Runs a frame document's scripts as a parser would (in the frame's realm, within the turn
/// that opened it), fires `DOMContentLoaded`, loads its own frames, then fires `load`. All of
/// that ends when the frame leaves its page.
fn run_document<'js, R: JsRuntime<'js>>(rt: &R, state: &Rc<State>) -> JsResult<()> {
    if state.frame.scripts {
        platform::run_scripts_in(rt, state)?;
    } else {
        platform::engine_call(rt, "interactive", Vec::new())?;
    }
    if !is_open(state) {
        return Ok(());
    }
    platform::engine_call(rt, "contentLoaded", Vec::new())?;
    for _ in 0..ROUNDS_BEFORE_LOAD {
        tell_loads(rt, state)?;
        let elements = take_waiting(state);
        if elements.is_empty() {
            break;
        }
        for element in elements {
            open(rt, state, element)?;
            tell_loads(rt, state)?;
        }
    }
    finish_load(rt, state)
}

/// Opens the browsing context of every `<iframe>` in `state`'s document.
///
/// # Errors
///
/// * A frame's script hit a resource bound.
fn open_all<'js, R: JsRuntime<'js>>(rt: &R, state: &Rc<State>) -> JsResult<()> {
    for element in take_waiting(state) {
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
            mark_closed(&child);
        }
        state.host.close_frame(element);
    }
}

fn mark_closed(state: &State) {
    state.frame.is_closed.set(true);
    for child in state.frame.children.borrow().values().flatten() {
        mark_closed(child);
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
/// its frames, and has those that came wait for their turn to load.
pub fn close_removed(state: &State) {
    note_inserted(state);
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

/// The document that `state`'s is in, with the `<iframe>`; none once it was taken out.
fn parent_of(state: &State) -> Option<(Rc<State>, NodeId)> {
    if !is_open(state) {
        return None;
    }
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
    if !is_open(state) {
        return Vec::new();
    }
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
    if !is_open(target) {
        return Ok(());
    }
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
        close(s, node);
        if s.host.is_connected(node) {
            wait(s, node);
        }
        Ok(rt.undefined())
    });
    // `parent`, `top`.
    native!("parentWindow", |rt, s, call| match parent_of(s) {
        Some((parent, _)) => window_for(rt, s, &parent),
        None if is_open(s) => Ok(rt.global()),
        None => Ok(rt.null()),
    });
    // `closed`: the frame was taken out, or shows another document.
    native!("frameClosed", |rt, s, call| Ok(rt.boolean(!is_open(s))));
    native!("topWindow", |rt, s, call| {
        if !is_open(s) {
            return Ok(rt.null());
        }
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
            None if is_open(&target) => window_for(rt, s, &target),
            None => Ok(rt.null()),
        }
    });
    native!("remoteClosed", |rt, s, call| {
        let target = frame_arg(rt, s, call)?;
        Ok(rt.boolean(target.is_none_or(|target| !is_open(&target))))
    });
    native!("remoteTop", |rt, s, call| {
        let Some(target) = frame_arg(rt, s, call)? else {
            return Ok(rt.null());
        };
        if !is_open(&target) {
            return Ok(rt.null());
        }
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
        navigate(&target, &href);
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
/// `src` changes, and a new document and realm take the place of the old ones, at the first use
/// or in the next tick. A document that is shown no more navigates nothing.
pub fn navigate(target: &State, href: &str) {
    if !is_open(target) {
        return;
    }
    let Some((parent, element)) = parent_of(target) else {
        target.host.navigate(href, false);
        return;
    };
    let url = target.resolve(href);
    let _ = parent.host.set_attribute(element, "src", &url);
    parent.host.remove_attribute(element, "srcdoc");
    close(&parent, element);
    wait(&parent, element);
}
