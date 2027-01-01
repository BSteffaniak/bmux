//! The `__host` natives the prelude builds the web platform on, written once
//! against [`JsRuntime`]. Each one calls the page through [`WebHost`]; none
//! names a DOM, layout, or JavaScript engine type.

use std::collections::BTreeSet;
use std::rc::Rc;

use bmux_html_models::{
    ColorScheme, ConsoleLevel, DispatchFlags, DispatchInit, EventTargetId, ListenOptions, NodeId,
    NodeInit, QualifiedAttribute,
};

use crate::compression::Failure;
use crate::host::{StorageKind, UrlChange};
use crate::platform::{self, State};
use crate::requests::{BodyRead, FetchAnswer, SocketMessage};
use crate::runtime::{Call, JsResult, JsRuntime, ValueKind};

const fn storage_kind(is_session: bool) -> StorageKind {
    if is_session {
        StorageKind::Session
    } else {
        StorageKind::Local
    }
}

/// A node id as a script number. Ids are below 2^53 for every backend.
#[allow(clippy::cast_precision_loss)]
#[must_use]
pub const fn number(node: NodeId) -> f64 {
    node.0 as f64
}

/// A script number as a node id.
#[must_use]
pub fn node(id: f64) -> Option<NodeId> {
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    // Checked to be a non-negative integer below 2^53 first.
    (id.is_finite() && id >= 0.0 && id.fract() == 0.0 && id < 9_007_199_254_740_992.0)
        .then_some(NodeId(id as u64))
}

fn ids(nodes: impl IntoIterator<Item = NodeId>) -> Vec<f64> {
    nodes.into_iter().map(number).collect()
}

/// The DOM `code` for a key value (best effort for US layouts).
#[must_use]
pub fn key_code(key: &str) -> String {
    let mut chars = key.chars();
    match (chars.next(), chars.next()) {
        (Some(ch), None) if ch.is_ascii_alphabetic() => format!("Key{}", ch.to_ascii_uppercase()),
        (Some(ch), None) if ch.is_ascii_digit() => format!("Digit{ch}"),
        (Some(' '), None) => "Space".to_string(),
        (Some(_), None) => String::new(),
        _ => key.to_string(),
    }
}

/// The `Content-Type` scripts see for a fetched URL, from its extension.
#[must_use]
pub fn content_type(url: &str) -> &'static str {
    let path = url
        .split(['?', '#'])
        .next()
        .unwrap_or(url)
        .to_ascii_lowercase();
    let extension = path.rsplit('.').next().unwrap_or("");
    match extension {
        "json" => "application/json",
        "js" | "mjs" => "text/javascript",
        "html" | "htm" => "text/html",
        "css" => "text/css",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "csv" => "text/csv",
        "xml" => "application/xml",
        _ => "text/plain",
    }
}

/// A script event target number (a node id, or -2 for the window).
fn event_target(value: f64) -> Option<EventTargetId> {
    if (value - -2.0).abs() < f64::EPSILON {
        return Some(EventTargetId::Window);
    }
    node(value).map(EventTargetId::Node)
}

/// The script number of an event target.
const fn target_number(target: EventTargetId) -> f64 {
    match target {
        EventTargetId::Window => -2.0,
        EventTargetId::Node(id) => number(id),
    }
}

/// A listener or dispatch handle from a script number.
fn callback(value: f64) -> u64 {
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    // Handles are non-negative integers below 2^53 (checked first).
    let handle = if (0.0..9_007_199_254_740_992.0).contains(&value) {
        value as u64
    } else {
        0
    };
    handle
}

/// Propagation flags from a dispatch native's arguments 1..=3.
fn dispatch_flags<'js, R: JsRuntime<'js>>(a: &Args<'_, 'js, R>) -> DispatchFlags {
    DispatchFlags {
        stop: a.boolean(1),
        stop_immediate: a.boolean(2),
        canceled: a.boolean(3),
    }
}

/// Converts a native's result into a script value.
pub trait ToJs<'js, R: JsRuntime<'js>> {
    /// The script value.
    ///
    /// # Errors
    ///
    /// * The engine cannot allocate it.
    fn to_js(self, rt: &R) -> JsResult<R::Value>;
}

impl<'js, R: JsRuntime<'js>> ToJs<'js, R> for () {
    fn to_js(self, rt: &R) -> JsResult<R::Value> {
        Ok(rt.undefined())
    }
}

impl<'js, R: JsRuntime<'js>> ToJs<'js, R> for bool {
    fn to_js(self, rt: &R) -> JsResult<R::Value> {
        Ok(rt.boolean(self))
    }
}

impl<'js, R: JsRuntime<'js>> ToJs<'js, R> for f64 {
    fn to_js(self, rt: &R) -> JsResult<R::Value> {
        Ok(rt.number(self))
    }
}

impl<'js, R: JsRuntime<'js>> ToJs<'js, R> for i32 {
    fn to_js(self, rt: &R) -> JsResult<R::Value> {
        Ok(rt.number(f64::from(self)))
    }
}

impl<'js, R: JsRuntime<'js>> ToJs<'js, R> for u8 {
    fn to_js(self, rt: &R) -> JsResult<R::Value> {
        Ok(rt.number(f64::from(self)))
    }
}

impl<'js, R: JsRuntime<'js>> ToJs<'js, R> for String {
    fn to_js(self, rt: &R) -> JsResult<R::Value> {
        rt.string(&self)
    }
}

impl<'js, R: JsRuntime<'js>> ToJs<'js, R> for &str {
    fn to_js(self, rt: &R) -> JsResult<R::Value> {
        rt.string(self)
    }
}

impl<'js, R: JsRuntime<'js>, T: ToJs<'js, R>> ToJs<'js, R> for Option<T> {
    fn to_js(self, rt: &R) -> JsResult<R::Value> {
        self.map_or_else(|| Ok(rt.undefined()), |value| value.to_js(rt))
    }
}

impl<'js, R: JsRuntime<'js>, T: ToJs<'js, R>> ToJs<'js, R> for Vec<T> {
    fn to_js(self, rt: &R) -> JsResult<R::Value> {
        let items = self
            .into_iter()
            .map(|item| item.to_js(rt))
            .collect::<JsResult<Vec<_>>>()?;
        rt.new_array(items)
    }
}

/// A script value a native returns as is.
pub struct Js<V>(pub V);

impl<'js, R: JsRuntime<'js>> ToJs<'js, R> for Js<R::Value> {
    fn to_js(self, _rt: &R) -> JsResult<R::Value> {
        Ok(self.0)
    }
}

/// The wrapper table key of `node` in `state`'s realm (realms number their nodes alike).
#[must_use]
pub fn wrapper_key(state: &State, node: NodeId) -> u64 {
    (u64::from(state.frame.realm.0) << 53) | node.0
}

/// The realm and node of a wrapper table key.
#[must_use]
pub const fn wrapper_node(key: u64) -> (crate::runtime::RealmId, NodeId) {
    #[allow(clippy::cast_possible_truncation)]
    // Keys hold a `u32` realm above 53 node bits.
    (
        crate::runtime::RealmId((key >> 53) as u32),
        NodeId(key & ((1 << 53) - 1)),
    )
}

/// Bytes a native returns as a `Uint8Array`.
struct Bytes(Vec<u8>);

impl<'js, R: JsRuntime<'js>> ToJs<'js, R> for Bytes {
    fn to_js(self, rt: &R) -> JsResult<R::Value> {
        rt.new_bytes(&self.0)
    }
}

/// One field of a native's mixed result list.
enum Field {
    Text(String),
    Bytes(Vec<u8>),
}

impl<'js, R: JsRuntime<'js>> ToJs<'js, R> for Field {
    fn to_js(self, rt: &R) -> JsResult<R::Value> {
        match self {
            Self::Text(text) => rt.string(&text),
            Self::Bytes(bytes) => rt.new_bytes(&bytes),
        }
    }
}

/// A `fetch()` or `XMLHttpRequest` request from the arguments of `fetchRequest`.
fn fetch_request<'js, R: JsRuntime<'js>>(
    s: &State,
    a: &Args<'_, 'js, R>,
) -> JsResult<crate::FetchRequest> {
    let url = s.resolve(&a.string(1)?);
    let pairs = a.strings(2)?;
    Ok(crate::FetchRequest {
        method: a.string(0)?,
        url,
        headers: pairs
            .as_chunks::<2>()
            .0
            .iter()
            .map(|[name, value]| (name.clone(), value.clone()))
            .collect(),
        body: a.opt_body(3)?,
        mode: a.string(4)?,
        credentials: a.string(5)?,
        integrity: a.string(6)?,
    })
}

/// `[type, url, redirected, status, statusText, body, name, value, ...]`
fn response_fields(response: crate::FetchResponse) -> Vec<Field> {
    let mut out = vec![
        Field::Text(response.response_type),
        Field::Text(response.url),
        Field::Text(if response.redirected { "1" } else { "0" }.to_string()),
        Field::Text(response.status.to_string()),
        Field::Text(response.status_text),
        Field::Bytes(response.body),
    ];
    for (name, value) in response.headers {
        out.push(Field::Text(name));
        out.push(Field::Text(value));
    }
    out
}

/// `[last event ID, retry or "", type, data, ID, type, ...]`
fn events_fields(news: crate::ServerEvents) -> Vec<Field> {
    let retry = news.retry.map_or_else(String::new, |ms| ms.to_string());
    let mut out = vec![Field::Text(news.last_event_id), Field::Text(retry)];
    for event in news.events {
        out.extend([event.event_type, event.data, event.last_event_id].map(Field::Text));
    }
    out
}

/// `[code, reason, "1" if it was clean, unsent bytes]`, and what went wrong if something did.
fn socket_end_fields(end: crate::SocketEnd) -> Vec<Field> {
    let was_clean = if end.was_clean { "1" } else { "" };
    let mut out = vec![
        Field::Text(end.code.to_string()),
        Field::Text(end.reason),
        Field::Text(was_clean.to_string()),
        Field::Text(end.unsent.to_string()),
    ];
    out.extend(end.error.map(Field::Text));
    out
}

/// `[id, kind, ...]`: a head goes on as a response does.
fn answer_fields(id: u32, answer: FetchAnswer) -> Vec<Field> {
    let (kind, rest) = match answer {
        FetchAnswer::Head(response, true) => ("body", response_fields(*response)),
        FetchAnswer::Head(response, false) => ("empty", response_fields(*response)),
        FetchAnswer::Piece(bytes) => ("piece", vec![Field::Bytes(bytes)]),
        FetchAnswer::Whole(bytes) => ("whole", vec![Field::Bytes(bytes)]),
        FetchAnswer::Events(news) => ("events", events_fields(news)),
        FetchAnswer::SocketOpen(protocol) => ("socket", vec![Field::Text(protocol)]),
        FetchAnswer::Message(SocketMessage::Text(text)) => ("text", vec![Field::Text(text)]),
        FetchAnswer::Message(SocketMessage::Binary(data)) => ("binary", vec![Field::Bytes(data)]),
        FetchAnswer::SocketEnd(end) => ("closed", socket_end_fields(end)),
        FetchAnswer::End => ("end", Vec::new()),
        FetchAnswer::Failed(message) => ("failed", vec![Field::Text(message)]),
        FetchAnswer::Refused(message) => ("refused", vec![Field::Text(message)]),
    };
    let mut out = vec![Field::Text(id.to_string()), Field::Text(kind.to_string())];
    out.extend(rest);
    out
}

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
// Numbers that `fetchOpen` gave.
const fn request_id(number: f64) -> u32 {
    number as u32
}

/// Why a document that is in the page no more asks for nothing.
const NOT_SHOWN: &str = "the frame was taken out of the page";

/// The number of what `open` opened, or `""` and why it did not.
fn opened(
    s: &State,
    open: impl FnOnce(&dyn crate::PageRequests) -> Result<u32, String>,
) -> Vec<String> {
    let opened = if crate::frames::is_open(s) {
        s.host
            .requests()
            .map_or_else(|| Err("this host has no network".to_string()), open)
    } else {
        Err(NOT_SHOWN.to_string())
    };
    match opened {
        Ok(id) => vec![id.to_string()],
        Err(message) => vec![String::new(), message],
    }
}

/// Argument readers for natives.
pub struct Args<'a, 'js, R: JsRuntime<'js>> {
    rt: &'a R,
    call: &'a Call<R::Value>,
}

impl<'a, 'js, R: JsRuntime<'js>> Args<'a, 'js, R> {
    /// Read the arguments of `call`.
    #[must_use]
    pub const fn new(rt: &'a R, call: &'a Call<R::Value>) -> Self {
        Self { rt, call }
    }

    fn present(&self, index: usize) -> Option<&R::Value> {
        self.call
            .arg(index)
            .filter(|value| !matches!(self.rt.kind(value), ValueKind::Undefined | ValueKind::Null))
    }

    /// The argument as a number (`NaN` when absent).
    ///
    /// # Errors
    ///
    /// * The conversion throws.
    pub fn number(&self, index: usize) -> JsResult<f64> {
        self.call
            .arg(index)
            .map_or(Ok(f64::NAN), |value| self.rt.to_number(value))
    }

    /// The argument as a node id.
    ///
    /// # Errors
    ///
    /// * The conversion throws.
    pub fn node(&self, index: usize) -> JsResult<Option<NodeId>> {
        self.number(index).map(node)
    }

    /// The argument as a string (empty when absent).
    ///
    /// # Errors
    ///
    /// * The conversion throws.
    pub fn string(&self, index: usize) -> JsResult<String> {
        self.call
            .arg(index)
            .map_or_else(|| Ok(String::new()), |value| self.rt.to_string(value))
    }

    /// Calls `f` with the argument as a string (empty when absent), lent by the engine where
    /// it can (see [`JsRuntime::with_str`]).
    ///
    /// # Errors
    ///
    /// * The conversion throws.
    pub fn with_string<T>(&self, index: usize, f: impl FnOnce(&str) -> T) -> JsResult<T> {
        match self.call.arg(index) {
            Some(value) => self.rt.with_str(value, f),
            None => Ok(f("")),
        }
    }

    /// Calls `f` with the argument as a string, `None` when absent, `undefined` or `null`
    /// (lent as by [`Args::with_string`]).
    ///
    /// # Errors
    ///
    /// * The conversion throws.
    pub fn with_opt_string<T>(
        &self,
        index: usize,
        f: impl FnOnce(Option<&str>) -> T,
    ) -> JsResult<T> {
        match self.present(index) {
            Some(value) => self.rt.with_str(value, |text| f(Some(text))),
            None => Ok(f(None)),
        }
    }

    /// The argument as a string, `None` when absent, `undefined` or `null`.
    ///
    /// # Errors
    ///
    /// * The conversion throws.
    pub fn opt_string(&self, index: usize) -> JsResult<Option<String>> {
        self.present(index)
            .map(|value| self.rt.to_string(value))
            .transpose()
    }

    /// The argument as bytes: a string's UTF-8, or the bytes of a typed array or
    /// `ArrayBuffer`; `None` when absent, `undefined` or `null`.
    ///
    /// # Errors
    ///
    /// * It is neither, or a conversion throws.
    pub fn opt_body(&self, index: usize) -> JsResult<Option<Vec<u8>>> {
        let Some(value) = self.present(index) else {
            return Ok(None);
        };
        if self.rt.kind(value) == ValueKind::String {
            return self.rt.to_string(value).map(|text| Some(text.into_bytes()));
        }
        self.bytes(index).map(Some)
    }

    /// The argument's truth value.
    #[must_use]
    pub fn boolean(&self, index: usize) -> bool {
        self.call
            .arg(index)
            .is_some_and(|value| self.rt.to_bool(value))
    }

    /// The argument as a list of numbers.
    ///
    /// # Errors
    ///
    /// * It is not an array, or a conversion throws.
    pub fn numbers(&self, index: usize) -> JsResult<Vec<f64>> {
        let Some(value) = self.present(index) else {
            return Ok(Vec::new());
        };
        self.rt.array_numbers(value)
    }

    /// The argument as a list of strings.
    ///
    /// # Errors
    ///
    /// * It is not an array, or a conversion throws.
    pub fn strings(&self, index: usize) -> JsResult<Vec<String>> {
        let Some(value) = self.present(index) else {
            return Ok(Vec::new());
        };
        self.rt
            .array_items(value)?
            .iter()
            .map(|item| self.rt.to_string(item))
            .collect()
    }

    /// The raw argument (`undefined` when absent).
    #[must_use]
    pub fn value(&self, index: usize) -> R::Value {
        self.call
            .arg(index)
            .cloned()
            .unwrap_or_else(|| self.rt.undefined())
    }

    /// The argument as bytes: a typed array or `ArrayBuffer`, or an array of
    /// numbers (each truncated to a byte).
    ///
    /// # Errors
    ///
    /// * It is neither, or a conversion throws.
    pub fn bytes(&self, index: usize) -> JsResult<Vec<u8>> {
        let Some(value) = self.present(index) else {
            return Ok(Vec::new());
        };
        if let Some(bytes) = self.rt.bytes(value) {
            return Ok(bytes);
        }
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        // Byte values, as a Uint8Array stores them (modulo 256).
        let bytes = self
            .numbers(index)?
            .into_iter()
            .map(|n| n as i64 as u8)
            .collect();
        Ok(bytes)
    }
}

fn url_parts(url: &switchy_url::Url) -> Vec<String> {
    vec![
        url.href().to_string(),
        url.protocol().to_string(),
        url.username().to_string(),
        url.password().to_string(),
        url.host_str().to_string(),
        url.hostname().to_string(),
        url.port_str().to_string(),
        url.pathname().to_string(),
        url.search().to_string(),
        url.hash().to_string(),
        url.origin().ascii_serialization(),
    ]
}

/// `new URL(href, base)`: the parsed URL's parts, `None` when either fails
/// to parse.
fn parse_url(href: &str, base: Option<&str>) -> Option<Vec<String>> {
    let base = match base {
        Some(base) => Some(switchy_url::Url::parse(base).ok()?),
        None => None,
    };
    switchy_url::Url::parse_with_base(href, base.as_ref())
        .ok()
        .map(|url| url_parts(&url))
}

/// A `URL` setter applied to `href` (`href` itself fails on invalid input).
fn set_url(href: &str, part: &str, value: &str) -> Option<Vec<String>> {
    let mut url = switchy_url::Url::parse(href).ok()?;
    match part {
        "href" => url.set_href(value).ok()?,
        "protocol" => url.set_protocol(value),
        "username" => url.set_username(value),
        "password" => url.set_password(value),
        "host" => url.set_host(value),
        "hostname" => url.set_hostname(value),
        "port" => url.set_port(value),
        "pathname" => url.set_pathname(value),
        "search" => url.set_search(value),
        "hash" => url.set_hash(value),
        _ => {}
    }
    Some(url_parts(&url))
}

/// `application/x-www-form-urlencoded` pairs, flattened (`[name, value, ...]`).
fn form_parse(input: &str) -> Vec<String> {
    let input = input.strip_prefix('?').unwrap_or(input);
    switchy_url::form_urlencoded_parse(input.as_bytes())
        .into_iter()
        .flat_map(<[String; 2]>::from)
        .collect()
}

/// Serialize flattened pairs (`[name, value, ...]`) as
/// `application/x-www-form-urlencoded`.
fn form_serialize(flat: &[String]) -> String {
    switchy_url::form_urlencoded_serialize(
        flat.chunks(2)
            .map(|pair| (pair[0].as_str(), pair.get(1).map_or("", String::as_str))),
    )
}

/// An offset or a count that a script gives.
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // It saturates.
const fn offset(number: f64) -> usize {
    number as usize
}

/// The exception for a selector that does not parse.
fn bad_selector<'js, R: JsRuntime<'js>>(rt: &R, selector: &str) -> crate::runtime::JsError {
    rt.throw_dom_exception(
        "SyntaxError",
        &format!("'{selector}' is not a valid selector"),
    )
}

/// Install the natives as the `__host` global, which the prelude removes
/// after capturing it.
///
/// # Errors
///
/// * A function cannot be created.
#[allow(clippy::too_many_lines)]
// One table of natives keeps the binding surface reviewable in one place.
pub fn install<'js, R: JsRuntime<'js>>(rt: &R, state: &Rc<State>) -> JsResult<()> {
    let table = rt.new_object()?;
    // Every native is a bound function of the document's state, made on first use.
    let bound: crate::runtime::BoundState = Rc::clone(state) as crate::runtime::BoundState;
    macro_rules! native {
        // `rc`: the state as an `Rc` (for the few paths that keep it).
        ($name:literal, |$s:ident, rc $rc:ident, $rt:ident, $a:ident| $body:expr) => {{
            fn native<'js, R: JsRuntime<'js>>(
                $rt: &R,
                state: &crate::runtime::BoundState,
                call: &Call<R::Value>,
                _: u32,
            ) -> JsResult<R::Value> {
                let $rc = Rc::downcast::<State>(Rc::clone(state)).map_err(|_| {
                    crate::runtime::JsError::Message("a native has no document state".into())
                })?;
                crate::probe::native_called($name);
                let $s: &State = &$rc;
                let _ = $s;
                let $a = Args::new($rt, &call);
                #[allow(clippy::redundant_closure_call)]
                // The closure lets a native body `return` early.
                let value = (|| $body)();
                ToJs::to_js(value?, $rt)
            }
            rt.define_bound_method(&table, $name, 0, native::<R>, &bound, 0)?;
        }};
        ($name:literal, |$s:ident, $rt:ident, $a:ident| $body:expr) => {{
            fn native<'js, R: JsRuntime<'js>>(
                $rt: &R,
                state: &crate::runtime::BoundState,
                call: &Call<R::Value>,
                _: u32,
            ) -> JsResult<R::Value> {
                let $s = state.downcast_ref::<State>().ok_or_else(|| {
                    crate::runtime::JsError::Message("a native has no document state".into())
                })?;
                crate::probe::native_called($name);
                let $a = Args::new($rt, &call);
                let _ = &$s;
                let _ = &$a;
                #[allow(clippy::redundant_closure_call)]
                // The closure lets a native body `return` early.
                let value = (|| $body)();
                ToJs::to_js(value?, $rt)
            }
            rt.define_bound_method(&table, $name, 0, native::<R>, &bound, 0)?;
        }};
    }

    // ---- wrappers ----
    native!("wrapperTable", |s, rt, a| JsResult::Ok(
        rt.has_wrapper_table()
    ));
    // The wrapper of a node, unless none is alive.
    native!("wrapper", |s, rt, a| {
        JsResult::Ok(
            a.node(0)?
                .and_then(|n| rt.wrapper(wrapper_key(s, n)))
                .map(Js),
        )
    });
    native!("setWrapper", |s, rt, a| {
        if let Some(n) = a.node(0)? {
            rt.set_wrapper(wrapper_key(s, n), &a.value(1));
        }
        JsResult::Ok(())
    });
    // A host object for node `id` with prototype `proto` (undefined without host objects).
    native!("hostObject", |s, rt, a| {
        let Some(n) = a.node(1)? else {
            return Ok(None);
        };
        JsResult::Ok(rt.new_host_object(&a.value(0), n.0).map(Js))
    });

    // ---- tree ----
    native!("document", |s, rt, a| JsResult::Ok(number(
        s.host.document()
    )));
    native!("kind", |s, rt, a| {
        let kind = a.node(0)?.and_then(|n| s.host.node_type(n));
        JsResult::Ok(kind.map_or(-1, i32::from))
    });
    native!("tag", |s, rt, a| JsResult::Ok(
        a.node(0)?.and_then(|n| s.host.tag_name(n))
    ));
    native!("ns", |s, rt, a| JsResult::Ok(
        a.node(0)?.and_then(|n| s.host.namespace(n))
    ));
    native!("parent", |s, rt, a| JsResult::Ok(
        a.node(0)?
            .and_then(|n| s.host.parent(n))
            .map_or(-1.0, number)
    ));
    native!("children", |s, rt, a| JsResult::Ok(
        a.node(0)?.map_or_default(|n| ids(s.host.children(n)))
    ));
    // contents(id) -> the fragment with the contents of a template, or -1
    native!("contents", |s, rt, a| JsResult::Ok(
        a.node(0)?
            .and_then(|n| s.host.template_contents(n))
            .map_or(-1.0, number)
    ));
    // owner(id) -> the parent, or the template whose contents a fragment holds, or -1
    native!("owner", |s, rt, a| JsResult::Ok(
        a.node(0)?
            .and_then(|n| s.host.owner(n))
            .map_or(-1.0, number)
    ));
    native!("first", |s, rt, a| JsResult::Ok(
        a.node(0)?
            .and_then(|n| s.host.first_child(n))
            .map_or(-1.0, number)
    ));
    native!("last", |s, rt, a| JsResult::Ok(
        a.node(0)?
            .and_then(|n| s.host.last_child(n))
            .map_or(-1.0, number)
    ));
    native!("next", |s, rt, a| JsResult::Ok(
        a.node(0)?
            .and_then(|n| s.host.next_sibling(n))
            .map_or(-1.0, number)
    ));
    native!("previous", |s, rt, a| JsResult::Ok(
        a.node(0)?
            .and_then(|n| s.host.previous_sibling(n))
            .map_or(-1.0, number)
    ));
    // The places of `NodeIterator`s: iterator(root) -> a number, iteratorAt(number) -> the node
    // and whether the place is before it, moveIterator(number, node, is before), dropIterator(number)
    native!("iterator", |s, rt, a| {
        #[allow(clippy::cast_precision_loss)] // Counts up from 1.
        JsResult::Ok(
            a.node(0)?
                .map_or(-1.0, |root| s.host.node_iterator(root) as f64),
        )
    });
    native!("iteratorAt", |s, rt, a| {
        let place = a.node(0)?.and_then(|at| s.host.node_iterator_at(at.0));
        JsResult::Ok(place.map_or_default(|(node, before)| vec![number(node), f64::from(before)]))
    });
    native!("moveIterator", |s, rt, a| {
        if let (Some(at), Some(node)) = (a.node(0)?, a.node(1)?) {
            s.host.move_node_iterator(at.0, node, a.boolean(2));
        }
        JsResult::Ok(())
    });
    native!("dropIterator", |s, rt, a| {
        if let Some(at) = a.node(0)? {
            s.host.drop_node_iterator(at.0);
        }
        JsResult::Ok(())
    });
    native!("index", |s, rt, a| {
        let index = a.node(0)?.and_then(|n| {
            let siblings = s.host.children(s.host.parent(n)?);
            siblings.iter().position(|&sibling| sibling == n)
        });
        #[allow(clippy::cast_precision_loss)] // Far below 2^53.
        JsResult::Ok(index.map_or(-1.0, |index| index as f64))
    });
    // Ranges: range(node) -> its number, rangeAt(number) -> the start, its offset, the end and its
    // offset (nothing: the nodes are gone), setRange(number, …), dropRange(number)
    native!("range", |s, rt, a| {
        #[allow(clippy::cast_precision_loss)] // Counts up from 1.
        JsResult::Ok(a.node(0)?.map_or(-1.0, |n| s.host.create_range(n) as f64))
    });
    native!("rangeAt", |s, rt, a| {
        let ends = a.node(0)?.and_then(|at| s.host.range(at.0));
        #[allow(clippy::cast_precision_loss)] // Offsets are far below 2^53.
        JsResult::Ok(ends.map_or_default(|(start, end)| {
            vec![number(start.0), start.1 as f64, number(end.0), end.1 as f64]
        }))
    });
    native!("setRange", |s, rt, a| {
        if let (Some(at), Some(start), Some(end)) = (a.node(0)?, a.node(1)?, a.node(3)?) {
            let (from, to) = (offset(a.number(2)?), offset(a.number(4)?));
            s.host.set_range(at.0, (start, from), (end, to));
        }
        JsResult::Ok(())
    });
    native!("dropRange", |s, rt, a| {
        if let Some(at) = a.node(0)? {
            s.host.drop_range(at.0);
        }
        JsResult::Ok(())
    });
    // Parts of texts, in UTF-16 units: replaceData(node, offset, count, data),
    // splitText(node, offset) -> the new node, normalize(node)
    native!("replaceData", |s, rt, a| {
        if let Some(n) = a.node(0)? {
            let (from, count) = (offset(a.number(1)?), offset(a.number(2)?));
            s.host.replace_data(n, from, count, &a.string(3)?);
        }
        JsResult::Ok(())
    });
    native!("splitText", |s, rt, a| {
        let at = offset(a.number(1)?);
        JsResult::Ok(
            a.node(0)?
                .and_then(|n| s.host.split_text(n, at))
                .map_or(-1.0, number),
        )
    });
    native!("normalize", |s, rt, a| {
        if let Some(n) = a.node(0)? {
            s.host.normalize(n);
        }
        JsResult::Ok(())
    });
    // subtree(id, all) -> the nodes below, with the contents of templates when `all`
    native!("subtree", |s, rt, a| {
        let all = a.boolean(1);
        let inside = |n| {
            if all {
                s.host.owned(n)
            } else {
                s.host.children(n)
            }
        };
        let mut out = Vec::new();
        let mut stack: Vec<NodeId> = a.node(0)?.map_or_default(inside);
        while let Some(at) = stack.pop() {
            out.push(number(at));
            stack.extend(inside(at));
        }
        JsResult::Ok(out)
    });
    // hyphenated(id) -> the HTML elements at and below it whose name has a hyphen
    native!("hyphenated", |s, rt, a| JsResult::Ok(
        a.node(0)?.map_or_default(|n| ids(s.host.hyphenated(n)))
    ));
    // contains(id, other) -> whether `other` is `id` or below it
    native!("contains", |s, rt, a| {
        let (above, mut at) = (a.node(0)?, a.node(1)?);
        while at.is_some() && at != above {
            at = at.and_then(|n| s.host.parent(n));
        }
        JsResult::Ok(at.is_some())
    });
    // The roots of the trees outside the document that hold the nodes given, each once.
    native!("detachedRoots", |s, rt, a| {
        let mut seen = BTreeSet::new();
        let mut roots = Vec::new();
        for at in a.numbers(0)?.into_iter().filter_map(node) {
            if s.host.node_type(at).is_none() || s.host.is_connected(at) {
                continue;
            }
            let mut root = at;
            let mut steps = 0_usize;
            // (What a node before climbed through leads to its root; remembered past the few
            // levels that most trees have.)
            let new = loop {
                if steps > 32 && !seen.insert(root) {
                    break false;
                }
                steps += 1;
                match s.host.owner(root) {
                    Some(owner) => root = owner,
                    None => break root != s.host.document(),
                }
            };
            if new {
                roots.push(root);
            }
        }
        roots.sort_unstable();
        roots.dedup();
        JsResult::Ok(ids(roots))
    });
    native!("inDocument", |s, rt, a| JsResult::Ok(
        a.node(0)?.is_some_and(|n| s.host.is_in_document(n))
    ));
    // Inert documents: documentOf(node) -> the document it belongs to, newDocument(is HTML),
    // parseDocument(html, may declare shadow roots), adopt(node, document)
    native!("documentOf", |s, rt, a| JsResult::Ok(
        a.node(0)?
            .and_then(|n| s.host.node_document(n))
            .map_or(-1.0, number)
    ));
    native!("newDocument", |s, rt, a| JsResult::Ok(number(
        s.host.create_document(a.boolean(0))
    )));
    native!("parseDocument", |s, rt, a| JsResult::Ok(
        s.host
            .parse_document(&a.string(0)?, a.boolean(1))
            .map_or(-1.0, number)
    ));
    native!("adopt", |s, rt, a| {
        if let (Some(n), Some(document)) = (a.node(0)?, a.node(1)?) {
            s.host.adopt(n, document);
        }
        JsResult::Ok(())
    });
    // createNode(document, nodeType, name or target, data or public id, system id) -> its id,
    // or -1 when the name or the data is not valid
    native!("createNode", |s, rt, a| {
        let (name, data, last) = (a.string(2)?, a.string(3)?, a.string(4)?);
        let init = match a.number(1)? {
            4.0 => NodeInit::CData(&data),
            7.0 => NodeInit::ProcessingInstruction {
                target: &name,
                data: &data,
            },
            _ => NodeInit::Doctype {
                name: &name,
                public_id: &data,
                system_id: &last,
            },
        };
        JsResult::Ok(
            a.node(0)?
                .and_then(|document| s.host.create_node(document, init))
                .map_or(-1.0, number),
        )
    });
    native!("names", |s, rt, a| JsResult::Ok(
        a.node(0)?.map_or_default(|n| s.host.names(n))
    ));
    native!("connected", |s, rt, a| JsResult::Ok(
        a.node(0)?.is_some_and(|n| s.host.is_connected(n))
    ));
    native!("create", |s, rt, a| JsResult::Ok(number(
        s.host.create_element(&a.string(0)?)
    )));
    native!("createNS", |s, rt, a| JsResult::Ok(number(
        s.host.create_element_ns(&a.string(0)?, &a.string(1)?)
    )));
    native!("createText", |s, rt, a| JsResult::Ok(number(
        s.host.create_text(&a.string(0)?)
    )));
    native!("createComment", |s, rt, a| JsResult::Ok(number(
        s.host.create_comment(&a.string(0)?)
    )));
    native!("insert", |s, rt, a| {
        let (Some(parent), Some(child)) = (a.node(0)?, a.node(1)?) else {
            return Err(rt.throw_dom_exception("NotFoundError", "no such node"));
        };
        s.host
            .insert_before(parent, child, a.node(2)?)
            .map_err(|message| rt.throw_dom_exception("NotFoundError", &message))
    });
    native!("remove", |s, rt, a| {
        if let Some(n) = a.node(0)? {
            s.host.remove(n);
        }
        JsResult::Ok(())
    });
    native!("release", |s, rt, a| {
        if let Some(n) = a.node(0)? {
            s.bindings.forget_tree(s.host.as_ref(), n);
            s.host.release(n);
        }
        JsResult::Ok(())
    });

    // ---- attributes and text ----
    native!("allowsInlineHandler", |s, rt, a| {
        let source = a.string(1)?;
        JsResult::Ok(
            a.node(0)?
                .is_none_or(|n| s.host.allows_inline_handler(n, &source)),
        )
    });
    native!("allowsEval", |s, rt, a| {
        // `(report, file, line, column)`: the position, when given, goes into the report.
        let file = a.opt_string(1)?;
        JsResult::Ok(match file {
            Some(file) => {
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                // Script positions: small non-negative integers.
                let position = |i| a.number(i).map(|n| n.max(0.0) as u32);
                s.host
                    .allows_eval_at(Some((&file, position(2)?, position(3)?)))
            }
            None => s.host.allows_eval(a.boolean(0)),
        })
    });
    // A part of the platform that the prelude runs on first use, by its name. It runs in the
    // page's realm, but its text is ours, so its compiled code can be shared by the documents
    // of the process, as the prelude's is.
    native!("module", |s, rt, a| {
        let name = a.string(0)?;
        let source = crate::platform::module_source(&name)
            .ok_or_else(|| crate::runtime::JsError::Message(format!("no module {name}")))?;
        rt.eval_script(source, &format!("bmux:{name}.js")).map(Js)
    });
    // The web's streams: `("classes")` the names of the classes. And what compresses for
    // them: `("open", is compressing, format)` gives a handle or -1, `("run", handle, bytes, is
    // end)` bytes and whether there is more (or what is wrong, or `"memory"`), `("close", handle)`.
    native!("streams", |s, rt, a| {
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        // Handles are of 32 bits.
        let handle = || a.number(1).map(|n| n as u32);
        let text = |text: &str| Field::Text(text.to_string());
        JsResult::Ok(match a.string(0)?.as_str() {
            "classes" => bmux_web_scripts::STREAM_CLASSES
                .iter()
                .map(|name| text(name))
                .collect(),
            "open" => {
                let opened = s.compressions.open(a.boolean(1), &a.string(2)?);
                vec![Field::Text(opened.map_or_else(
                    || "-1".to_string(),
                    |handle| handle.to_string(),
                ))]
            }
            "run" => match s.compressions.run(handle()?, &a.bytes(2)?, a.boolean(3)) {
                Ok((bytes, true)) => vec![Field::Bytes(bytes), text("more")],
                Ok((bytes, false)) => vec![Field::Bytes(bytes)],
                Err(Failure::Data(error)) => vec![text(&error.to_string())],
                Err(Failure::Memory) => vec![text("memory")],
            },
            "close" => {
                s.compressions.close(handle()?);
                Vec::new()
            }
            _ => Vec::new(),
        })
    });
    // Trusted Types and CSP state: `("required")`, `("policy", name)`, `("sink", sink,
    // sample)`; `("csp")` whether any policy applies, `("eval")` whether compiling a
    // string would violate one, `("hook")` route string compilation through the page.
    native!("trustedTypes", |s, rt, a| {
        let op = a.string(0)?;
        JsResult::Ok(match op.as_str() {
            "required" => s.host.trusted_types_required().to_string(),
            "csp" => s.host.has_csp().to_string(),
            "eval" => s.host.eval_violates().to_string(),
            "hook" => {
                s.compile_active.set(true);
                String::new()
            }
            "policy" => s
                .host
                .create_trusted_types_policy(&a.string(1)?)
                .to_string(),
            "sink" => s
                .host
                .trusted_types_sink(&a.string(1)?, &a.string(2)?)
                .to_string(),
            _ => String::new(),
        })
    });
    native!("cssomStyle", |s, rt, a| {
        let text = a.string(1)?;
        if let Some(n) = a.node(0)? {
            s.host.cssom_style(n, &text);
        }
        JsResult::Ok(())
    });
    native!("getAttr", |s, rt, a| {
        let name = a.string(1)?;
        JsResult::Ok(a.node(0)?.and_then(|n| s.host.attribute(n, &name)))
    });
    native!("setAttr", |s, rt, a| {
        let name = a.string(1)?;
        if !crate::bindings::valid_attribute_name(&name) {
            return Err(rt.throw_dom_exception("InvalidCharacterError", "invalid attribute name"));
        }
        let Some(n) = a.node(0)? else {
            return Ok(());
        };
        let value = a.string(2)?;
        crate::bindings::change_attribute(rt, s, (n, &name, true), || {
            (s.host.set_attribute(n, &name, &value))
                .map_err(|message| rt.throw_dom_exception("NotFoundError", &message))
        })
    });
    // The body when it has attribute `name`, or -1.
    native!("bodyWith", |s, rt, a| {
        let name = a.string(0)?;
        JsResult::Ok(crate::bindings::body_with(s, &name).map_or(-1.0, number))
    });
    // The nodes among `ids` that carry attribute `name`.
    native!("withAttr", |s, rt, a| {
        let name = a.string(1)?;
        let ids = a.numbers(0)?;
        JsResult::Ok(
            ids.into_iter()
                .filter(|&id| node(id).is_some_and(|n| s.host.attribute(n, &name).is_some()))
                .collect::<Vec<f64>>(),
        )
    });
    native!("removeAttr", |s, rt, a| {
        if let Some(n) = a.node(0)? {
            let name = a.string(1)?;
            crate::bindings::change_attribute(rt, s, (n, &name, false), || {
                s.host.remove_attribute(n, &name);
                Ok(())
            })?;
        }
        JsResult::Ok(())
    });
    // attributes(id) -> name, namespace and value of each, one after the other
    native!("attributes", |s, rt, a| {
        let all = a.node(0)?.map_or_default(|n| s.host.attributes(n));
        JsResult::Ok(
            all.into_iter()
                .flat_map(|attribute| [attribute.name, attribute.namespace, attribute.value])
                .collect::<Vec<String>>(),
        )
    });
    native!("setAttrNS", |s, rt, a| {
        let Some(n) = a.node(0)? else {
            return Ok(());
        };
        let name = a.string(2)?;
        let (namespace, value) = (a.string(1)?, a.string(3)?);
        crate::bindings::change_attribute(rt, s, (n, &name, true), || {
            (s.host.set_attribute_ns(n, &namespace, &name, &value))
                .map_err(|error| rt.throw_dom_exception(&error, "invalid attribute name"))
        })
    });
    // copyAttrs(from, to)
    native!("copyAttrs", |s, rt, a| {
        let (Some(from), Some(to)) = (a.node(0)?, a.node(1)?) else {
            return Ok(());
        };
        for attribute in s.host.attributes(from) {
            let QualifiedAttribute {
                name,
                namespace,
                value,
            } = &attribute;
            crate::bindings::change_attribute(rt, s, (to, name, true), || {
                let set = if namespace.is_empty() {
                    s.host.set_attribute(to, name, value)
                } else {
                    s.host.set_attribute_ns(to, namespace, name, value)
                };
                set.map_err(|message| rt.throw_dom_exception("NotFoundError", &message))
            })?;
        }
        JsResult::Ok(())
    });
    native!("attrNames", |s, rt, a| JsResult::Ok(
        a.node(0)?.map_or_default(|n| s.host.attribute_names(n))
    ));
    native!("text", |s, rt, a| JsResult::Ok(
        a.node(0)?.map_or_default(|n| s.host.text_content(n))
    ));
    native!("setText", |s, rt, a| {
        if let Some(n) = a.node(0)? {
            s.host.set_text_content(n, &a.string(1)?);
        }
        JsResult::Ok(())
    });
    native!("setInner", |s, rt, a| {
        let Some(n) = a.node(0)? else {
            return Ok(());
        };
        s.host
            .set_inner_html(n, &a.string(1)?)
            .map_err(|message| rt.throw_dom_exception("NotSupportedError", &message))
    });

    // ---- queries ----
    native!("setInnerUnsafe", |s, rt, a| {
        let Some(n) = a.node(0)? else {
            return Ok(());
        };
        s.host
            .set_html_unsafe(n, &a.string(1)?)
            .map_err(|message| rt.throw_dom_exception("NotSupportedError", &message))
    });

    // ---- queries ----
    native!("byId", |s, rt, a| JsResult::Ok(
        s.host.element_by_id(&a.string(0)?).map_or(-1.0, number)
    ));
    native!("named", |s, rt, a| JsResult::Ok(
        s.host
            .named_elements(&a.string(0)?)
            .into_iter()
            .map(number)
            .collect::<Vec<_>>()
    ));
    native!("qsa", |s, rt, a| {
        let selector = a.string(1)?;
        let Some(root) = a.node(0)? else {
            return Ok(Vec::new());
        };
        s.host
            .query_selector_all(root, &selector)
            .map(ids)
            .map_err(|_| bad_selector(rt, &selector))
    });
    // The first of `qsa`, or -1.
    native!("qs", |s, rt, a| {
        let selector = a.string(1)?;
        let Some(root) = a.node(0)? else {
            return Ok(-1.0);
        };
        s.host
            .query_selector(root, &selector)
            .map(|found| found.map_or(-1.0, number))
            .map_err(|_| bad_selector(rt, &selector))
    });
    // What time it is in the document, in milliseconds (to a tenth of one, as scripts may not
    // measure finer), or -1 when only ticks tell.
    native!("time", |s, rt, a| {
        let time = s.host.live_time();
        JsResult::Ok(time.map_or(-1.0, |time| (time.as_secs_f64() * 10_000.0).floor() / 10.0))
    });
    // The first element in a document or, when that is an `html`, the first of its children that
    // is one of the HTML elements named in the list given; or -1.
    native!("topElement", |s, rt, a| {
        let names = a.string(1)?;
        let Some(document) = a.node(0)? else {
            return Ok(-1.0);
        };
        Ok(crate::bindings::top_element(s, document, &names).map_or(-1.0, number))
    });
    native!("assignedNodes", |s, rt, a| {
        let Some(slot) = a.node(0)? else {
            return Ok(Vec::new());
        };
        JsResult::Ok(ids(s.host.assigned_nodes(slot, a.boolean(1))))
    });
    native!("assignedSlot", |s, rt, a| {
        let slot = a.node(0)?.and_then(|node| s.host.assigned_slot(node));
        JsResult::Ok(slot.map_or(-1.0, number))
    });
    native!("matches", |s, rt, a| {
        let selector = a.string(1)?;
        let Some(n) = a.node(0)? else {
            return Ok(false);
        };
        s.host.matches(n, &selector).map_err(|_| {
            rt.throw_dom_exception(
                "SyntaxError",
                &format!("'{selector}' is not a valid selector"),
            )
        })
    });

    // ---- events ----
    // Targets are node ids, with -2 for the window.
    native!("hostsEvents", |s, rt, a| JsResult::Ok(
        s.host.hosts_events()
    ));
    native!("listen", |s, rt, a| {
        let Some(target) = event_target(a.number(0)?) else {
            return Ok(false);
        };
        let options = ListenOptions {
            capture: a.boolean(3),
            once: a.boolean(4),
            passive: a.opt_string(5)?.map(|value| value == "true"),
        };
        let kind = a.string(1)?;
        match target {
            EventTargetId::Node(node) => {
                crate::bindings::place_attribute_handler(s, node, &kind);
            }
            EventTargetId::Window => {
                if kind == "storage" {
                    s.host.watch_storage();
                }
                crate::bindings::place_window_handler(rt, s, &kind)?;
            }
        }
        JsResult::Ok(
            s.host
                .listen(target, &kind, callback(a.number(2)?), options),
        )
    });
    // The event handler of a target for a type was set (`true`), set to `null` (`false`), or
    // its attribute is gone (`null`).
    native!("handler", |s, rt, a| {
        if let Some(target) = event_target(a.number(0)?) {
            let on = a.opt_string(2)?.map(|on| on == "true");
            let kind = a.string(1)?;
            if kind == "storage" && target == EventTargetId::Window && on.is_some() {
                s.host.watch_storage();
            }
            crate::bindings::set_handler(s, target, &kind, on);
        }
        JsResult::Ok(())
    });
    native!("unlisten", |s, rt, a| {
        if let Some(target) = event_target(a.number(0)?) {
            s.host
                .unlisten(target, &a.string(1)?, callback(a.number(2)?), a.boolean(3));
        }
        JsResult::Ok(())
    });
    native!("dispatchBegin", |s, rt, a| {
        let Some(target) = event_target(a.number(0)?) else {
            return Ok(None);
        };
        let init = DispatchInit {
            event_type: a.string(1)?,
            bubbles: a.boolean(2),
            cancelable: a.boolean(3),
            composed: a.boolean(4),
            trusted: a.boolean(5),
            related: event_target(a.number(6)?),
        };
        JsResult::Ok(s.host.dispatch_begin(target, &init).map(|(handle, path)| {
            #[allow(clippy::cast_precision_loss)]
            // Handles count dispatches, far below 2^53.
            let handle = handle as f64;
            std::iter::once(handle)
                .chain(path.into_iter().map(target_number))
                .collect::<Vec<f64>>()
        }))
    });
    native!("dispatchNext", |s, rt, a| {
        let flags = dispatch_flags(&a);
        JsResult::Ok(
            s.host
                .dispatch_next(callback(a.number(0)?), flags)
                .map(|step| {
                    #[allow(clippy::cast_precision_loss)]
                    // Callback handles count listeners, far below 2^53.
                    let callback = step.callback as f64;
                    vec![
                        target_number(step.current),
                        step.target.map_or(-1.0, target_number),
                        step.related.map_or(-1.0, target_number),
                        f64::from(step.phase),
                        callback,
                        f64::from(u8::from(step.passive)),
                    ]
                }),
        )
    });
    native!("dispatchFinish", |s, rt, a| {
        let flags = dispatch_flags(&a);
        JsResult::Ok(s.host.dispatch_finish(callback(a.number(0)?), flags))
    });

    // ---- shadow DOM ----
    native!("attachShadow", |s, rt, a| {
        let mode = a.string(1)?;
        let Some(host) = a.node(0)? else {
            return Err(rt.throw_dom_exception("NotSupportedError", "no such element"));
        };
        s.host
            .attach_shadow(host, &mode, a.boolean(2))
            .map(number)
            .map_err(|name| rt.throw_dom_exception(&name, "cannot attach a shadow root"))
    });
    native!("slotAssign", |s, rt, a| {
        if let Some(slot) = a.node(0)? {
            let nodes = a.numbers(1)?.into_iter().filter_map(node);
            s.host.assign_slot(slot, &nodes.collect::<Vec<_>>());
        }
        JsResult::Ok(())
    });
    native!("shadowRoot", |s, rt, a| JsResult::Ok(
        a.node(0)?
            .and_then(|n| s.host.shadow_root(n))
            .map_or(-1.0, number)
    ));
    native!("adoptSheets", |s, rt, a| {
        let sheets = a.strings(1)?;
        if let Some(root) = a.node(0)? {
            s.host.set_adopted_style_sheets(root, sheets);
        }
        JsResult::Ok(())
    });

    // ---- style and layout ----
    native!("rect", |s, rt, a| JsResult::Ok(
        a.node(0)?.and_then(|n| s.host.node_rect(n)).map(Vec::from)
    ));
    // The box of a node and what its scroll containers show of it (left, top, right, bottom; the
    // right is left of the left if that is nothing), and the box of the root they end at.
    native!("seen", |s, rt, a| JsResult::Ok(
        a.node(0)?
            .map(|node| Ok((node, a.node(1)?)))
            .transpose()?
            .and_then(|(node, root)| s.host.seen_rect(node, root))
    ));
    native!("scrollView", |s, rt, a| {
        let top = a.number(0)?;
        let is_page = s.frame.parent.is_none();
        JsResult::Ok(
            is_page
                .then(|| s.host.scroll_view(top))
                .flatten()
                .map(Vec::from),
        )
    });
    native!("viewSpan", |s, rt, a| JsResult::Ok(Vec::from(
        s.host.view_span()
    )));
    native!("shownY", |s, rt, a| JsResult::Ok(
        s.host.shown_y(a.number(0)?)
    ));
    native!("scrollMetrics", |s, rt, a| JsResult::Ok(
        a.node(0)?
            .and_then(|n| s.host.scroll_metrics(n))
            .map(Vec::from)
    ));
    native!("clientMetrics", |s, rt, a| JsResult::Ok(
        a.node(0)?
            .and_then(|n| s.host.client_metrics(n))
            .map(Vec::from)
    ));
    native!("setScroll", |s, rt, a| {
        let (left, top) = (a.number(1)?, a.number(2)?);
        if let Some(n) = a.node(0)? {
            s.host.set_scroll(n, left, top);
        }
        JsResult::Ok(())
    });
    native!("scrollIntoView", |s, rt, a| {
        let (block, inline) = (a.string(1)?, a.string(2)?);
        if let Some(n) = a.node(0)? {
            s.host.scroll_into_view(n, &block, &inline);
        }
        JsResult::Ok(())
    });
    native!("hitTest", |s, rt, a| {
        let (col, row) = (a.number(0)?, a.number(1)?);
        if !(col.is_finite() && row.is_finite() && col >= 0.0 && row >= 0.0) {
            return Ok(-1.0);
        }
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        // Non-negative and finite; clamped to u32.
        let (col, row) = (
            col.min(f64::from(u32::MAX)) as u32,
            row.min(f64::from(u32::MAX)) as u32,
        );
        JsResult::Ok(s.host.hit_test(col, row).map_or(-1.0, number))
    });
    native!("computed", |s, rt, a| {
        let property = a.string(1)?;
        JsResult::Ok(
            a.node(0)?
                .and_then(|n| s.host.computed_property(n, &property)),
        )
    });
    native!("viewport", |s, rt, a| {
        let viewport = s.host.viewport();
        JsResult::Ok(vec![
            f64::from(viewport.cols),
            f64::from(viewport.rows),
            f64::from(viewport.cell_px.width),
            f64::from(viewport.cell_px.height),
            if viewport.color_scheme == ColorScheme::Dark {
                1.0
            } else {
                0.0
            },
        ])
    });

    // matchesMedia(query) -> 1, 0, or -1 when it is not known
    native!("matchesMedia", |s, rt, a| {
        let matches = s.host.matches_media(&a.string(0)?);
        JsResult::Ok(matches.map_or(-1.0, |matches| if matches { 1.0 } else { 0.0 }))
    });
    // supportsCss(property, value), supportsCss("", condition)
    native!("supportsCss", |s, rt, a| {
        let (property, value) = (a.string(0)?, a.string(1)?);
        let property = Some(property.as_str()).filter(|property| !property.is_empty());
        JsResult::Ok(if s.host.supports_css(property, &value) {
            1.0
        } else {
            0.0
        })
    });

    // ---- window ----
    // scriptPlace(name, line) -> [address, line]
    native!("scriptPlace", |s, rt, a| {
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        // A line from a stack trace.
        let line = a.number(1)? as u32;
        let (url, line) = s.host.script_place(&a.string(0)?, line);
        JsResult::Ok(vec![url, line.to_string()])
    });
    native!("log", |s, rt, a| {
        #[allow(clippy::cast_possible_truncation)]
        // A small level code from the prelude.
        let level = match a.number(0)? as i32 {
            0 => ConsoleLevel::Debug,
            2 => ConsoleLevel::Warn,
            3 => ConsoleLevel::Error,
            _ => ConsoleLevel::Info,
        };
        // (level, text) from where the page called, or (level, text, file, line).
        let place = match a.opt_string(2)? {
            Some(file) if !file.is_empty() => {
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                // A line that `scriptPlace` or a stack trace gave.
                let line = a.number(3)? as u32;
                Some((file, line))
            }
            Some(_) => None,
            None => rt.caller_place(),
        };
        s.host.log_at(level, a.string(1)?, place);
        JsResult::Ok(())
    });
    native!("resolve", |s, rt, a| JsResult::Ok(
        s.host.resolve(&a.string(0)?)
    ));
    native!("parseUrl", |s, rt, a| JsResult::Ok(parse_url(
        &a.string(0)?,
        a.opt_string(1)?.as_deref()
    )));
    native!("setUrl", |s, rt, a| JsResult::Ok(set_url(
        &a.string(0)?,
        &a.string(1)?,
        &a.string(2)?
    )));
    native!("formParse", |s, rt, a| JsResult::Ok(form_parse(
        &a.string(0)?
    )));
    native!("formSerialize", |s, rt, a| JsResult::Ok(form_serialize(
        &a.strings(0)?
    )));
    // `window.open` for a new top-level context.
    native!("openWindow", |s, rt, a| {
        let href = a.string(0)?;
        let href = if href.is_empty() {
            href
        } else {
            s.resolve(&href)
        };
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // A small handle.
        let handle = a.number(3)?.max(0.0) as u64;
        JsResult::Ok(
            s.host
                .open_window(&href, &a.string(1)?, a.boolean(2), handle),
        )
    });
    native!("postToWindow", |s, rt, a| {
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // A small handle.
        let handle = a.number(0)?.max(0.0) as u64;
        s.host.post_to_window(handle, &a.string(1)?, &a.string(2)?);
        JsResult::Ok(())
    });
    native!("closeWindow", |s, rt, a| {
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // A small handle.
        let handle = a.number(0)?.max(0.0) as u64;
        s.host.close_window(handle);
        JsResult::Ok(())
    });
    native!("navigate", |s, rc state, rt, a| {
        let href = s.resolve(&a.string(0)?);
        if s.frame.parent.is_some() {
            // A frame navigates itself, not the page.
            crate::frames::navigate(&state, &href);
            return Ok(());
        }
        s.host.navigate(&href, a.boolean(1));
        JsResult::Ok(())
    });
    native!("traverse", |s, rt, a| {
        // (A frame's history is its own.)
        if s.frame.parent.is_none() {
            #[allow(clippy::cast_possible_truncation)] // (Further than any history goes.)
            s.host.traverse(a.number(0)? as i32);
        }
        JsResult::Ok(())
    });
    native!("setDocumentUrl", |s, rt, a| {
        let href = a.string(0)?;
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        // A small change code and the index of an entry, from the prelude.
        let change = match a.number(1)? as i32 {
            1 => UrlChange::Replace,
            2 => UrlChange::Traverse(a.number(2)? as usize),
            _ => UrlChange::Push,
        };
        *s.document_url.borrow_mut() = Some(href.clone());
        s.host.url_changed(&href, change);
        JsResult::Ok(())
    });
    native!("checkpoint", |s, rt, a| {
        for thrown in rt.perform_microtask_checkpoint() {
            s.report(platform::value_text(rt, &thrown));
        }
        JsResult::Ok(())
    });
    native!("queueMicrotask", |s, rt, a| {
        let callback = a.value(0);
        rt.enqueue_microtask(&callback)
    });
    native!("focus", |s, rt, a| {
        s.host.focus(a.node(0)?);
        JsResult::Ok(())
    });
    // ---- popovers and dialogs ----
    native!("popoverKind", |s, rt, a| JsResult::Ok(
        a.node(0)?
            .and_then(|n| s.host.popover_kind(n))
            .map(|kind| kind.name().to_string())
    ));
    // topLayerKind(id): how it shows over the page now, if it does
    native!("topLayerKind", |s, rt, a| JsResult::Ok(
        a.node(0)?
            .and_then(|n| s.host.top_layer_kind(n))
            .map(|kind| kind.name().to_string())
    ));
    // enterTopLayer(id, kind, from, focused)
    native!("enterTopLayer", |s, rt, a| {
        let kind = bmux_html_models::TopLayerKind::from_name(&a.string(1)?);
        if let (Some(n), Some(kind)) = (a.node(0)?, kind) {
            s.host.enter_top_layer(n, kind, a.node(2)?, a.node(3)?);
        }
        JsResult::Ok(())
    });
    // leaveTopLayer(id): what had the focus when it entered (-1: nothing; -2: it was not there)
    native!("leaveTopLayer", |s, rt, a| JsResult::Ok(
        a.node(0)?
            .and_then(|n| s.host.leave_top_layer(n))
            .map_or(-2.0, |before| before.map_or(-1.0, number))
    ));
    native!("popoversToClose", |s, rt, a| JsResult::Ok(ids(s
        .host
        .popovers_to_close(a.node(0)?, a.node(1)?))));
    native!("popoversOver", |s, rt, a| JsResult::Ok(
        a.node(0)?.map_or_default(|n| ids(s.host.popovers_over(n)))
    ));
    native!("topLayerFocus", |s, rt, a| JsResult::Ok(
        a.node(0)?
            .and_then(|n| s.host.top_layer_focus(n))
            .map_or(-1.0, number)
    ));
    native!("dialogValue", |s, rt, a| JsResult::Ok(
        a.node(0)?.map_or_default(|n| s.host.dialog_value(n))
    ));
    native!("setDialogValue", |s, rt, a| {
        if let Some(n) = a.node(0)? {
            s.host.set_dialog_value(n, &a.string(1)?);
        }
        JsResult::Ok(())
    });
    native!("activate", |s, rt, a| {
        if let Some(n) = a.node(0)? {
            s.host.activate(n, a.boolean(1));
        }
        JsResult::Ok(())
    });
    native!("submit", |s, rt, a| {
        if let Some(form) = a.node(0)? {
            s.host.submit(form, a.node(1)?);
        }
        JsResult::Ok(())
    });
    native!("bridges", |s, rt, a| JsResult::Ok(
        s.host
            .bridges()
            .into_iter()
            .map(|(global, methods)| std::iter::once(global).chain(methods).collect::<Vec<_>>())
            .collect::<Vec<_>>()
    ));
    native!("bridge", |s, rt, a| JsResult::Ok(s.host.bridge_call(
        &a.string(0)?,
        &a.string(1)?,
        &a.string(2)?
    )));
    native!("runScript", |s, rc state, rt, a| JsResult::Ok(
        a.node(0)?
            .is_some_and(|n| platform::run_script_element(rt, &state, n))
    ));

    // scriptReady(node): whether it can run now (see `platform::script_ready`)
    native!("scriptReady", |s, rt, a| JsResult::Ok(
        a.node(0)?.is_none_or(|n| platform::script_ready(s, n))
    ));
    // scriptsWaiting(count): how many inserted scripts wait for their source
    native!("scriptsWaiting", |s, rt, a| {
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // A small count.
        s.waiting_scripts.set(a.number(0)?.max(0.0) as usize);
        JsResult::Ok(())
    });

    // ---- network (policy-gated by the host) ----
    // fetchRequest(method, url, [name, value, ...], body | null, mode, credentials,
    // integrity) -> [type, url, redirected, status, statusText, body, name, value, ...]
    native!("fetchRequest", |s, rt, a| {
        if !crate::frames::is_open(s) {
            return Err(rt.throw_type_error(NOT_SHOWN));
        }
        match s.host.fetch_request(&fetch_request(s, &a)?) {
            Ok(response) => Ok(response_fields(response)),
            Err(message) => Err(rt.throw_type_error(&message)),
        }
    });
    // fetchOpen(as fetchRequest) -> the request's number, or -1 when only fetchRequest can do it
    native!("fetchOpen", |s, rt, a| {
        let request = fetch_request(s, &a)?;
        if !crate::frames::is_open(s) {
            // `fetchRequest` says why not.
            return Ok(-1.0);
        }
        let id = s.host.requests().and_then(|all| all.open(&request));
        JsResult::Ok(id.map_or(-1.0, f64::from))
    });
    // fetchSend(as fetchRequest) -> whether it is on its way, with nothing to come of it
    native!("fetchSend", |s, rt, a| {
        let request = fetch_request(s, &a)?;
        let is_sent =
            crate::frames::is_open(s) && s.host.requests().is_some_and(|all| all.send(&request));
        JsResult::Ok(is_sent)
    });
    // eventsOpen(url, withCredentials, lastEventId) -> [the request's number, or "" and why there
    // is none]
    native!("eventsOpen", |s, rt, a| {
        let request = crate::EventsRequest {
            url: a.string(0)?,
            with_credentials: a.boolean(1),
            last_event_id: a.string(2)?,
        };
        JsResult::Ok(opened(s, |all| all.open_events(&request)))
    });
    // socketOpen(url, protocols) -> as eventsOpen
    native!("socketOpen", |s, rt, a| {
        let request = crate::SocketRequest {
            url: a.string(0)?,
            protocols: a.strings(1)?,
        };
        JsResult::Ok(opened(s, |all| all.open_socket(&request)))
    });
    // socketSend(id, text) or socketSend(id, null, bytes)
    native!("socketSend", |s, rt, a| {
        let id = request_id(a.number(0)?);
        let message = match a.opt_string(1)? {
            Some(text) => SocketMessage::Text(text),
            None => SocketMessage::Binary(a.bytes(2)?),
        };
        if let Some(requests) = s.host.requests() {
            requests.send_message(id, message);
        }
        JsResult::Ok(())
    });
    // socketClose(id, code, reason), with the code 0 for none
    native!("socketClose", |s, rt, a| {
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        // One of the codes that scripts may send, or 0.
        let code = a.number(1)? as u16;
        let reason = a.string(2)?;
        if let Some(requests) = s.host.requests() {
            let reason = (code != 0).then_some((code, reason));
            requests.close_socket(request_id(a.number(0)?), reason);
        }
        JsResult::Ok(())
    });
    // socketUnsent(id) -> bytes
    native!("socketUnsent", |s, rt, a| {
        let id = request_id(a.number(0)?);
        let unsent = s.host.requests().map_or(0, |all| all.unsent(id));
        #[allow(clippy::cast_precision_loss)] // Bounded far below 2^53.
        JsResult::Ok(unsent as f64)
    });
    // fetchRead(id, "piece" | "kept" | "whole" | "events"): asks for a body (see `BodyRead`).
    native!("fetchRead", |s, rt, a| {
        if let Some(requests) = s.host.requests() {
            let how = match a.string(1)?.as_str() {
                "whole" => BodyRead::Whole,
                "kept" => BodyRead::Kept,
                "events" => BodyRead::Events,
                _ => BodyRead::Piece,
            };
            requests.read(request_id(a.number(0)?), how);
        }
        JsResult::Ok(())
    });
    native!("fetchClose", |s, rt, a| {
        if let Some(requests) = s.host.requests() {
            requests.close(request_id(a.number(0)?));
        }
        JsResult::Ok(())
    });
    // fetchAnswer() -> [id, kind, ...] of what came, or []
    native!("fetchAnswer", |s, rt, a| JsResult::Ok(
        s.host
            .requests()
            .and_then(crate::PageRequests::take)
            .map_or_else(Vec::new, |(id, answer)| answer_fields(id, answer))
    ));
    // randomBytes(n) -> Uint8Array of n cryptographically secure bytes (Web Crypto's
    // `getRandomValues` / `randomUUID`; the run's seeded generator in a simulation).
    native!("randomBytes", |s, rt, a| {
        let count = a.number(0)?;
        if !(0.0..=65_536.0).contains(&count) {
            return Err(rt.throw_dom_exception(
                "QuotaExceededError",
                "at most 65536 bytes of entropy at a time",
            ));
        }
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        // Checked to lie in 0..=65536.
        let mut bytes = vec![0; count as usize];
        switchy_random::secure_fill_bytes(&mut bytes).map_err(|error| {
            rt.throw_dom_exception(
                "OperationError",
                &format!("no random source available: {error}"),
            )
        })?;
        JsResult::Ok(Bytes(bytes))
    });
    // utf8Encode(string) -> Uint8Array; utf8Decode(bytes) -> string (U+FFFD for invalid
    // sequences, a leading BOM removed: the Encoding Standard's "UTF-8 decode").
    native!("utf8Encode", |s, rt, a| JsResult::Ok(Bytes(
        a.string(0)?.into_bytes()
    )));
    native!("utf8Decode", |s, rt, a| {
        let bytes = a.bytes(0)?;
        let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes);
        JsResult::Ok(String::from_utf8_lossy(bytes).into_owned())
    });
    // copy(object, own, refuse): see `JsRuntime::copy`.
    native!("copy", |s, rt, a| {
        let copy = rt.copy(&a.value(0), &a.value(1), &a.value(2))?;
        JsResult::Ok(copy.map(Js))
    });
    // blobRegister(url, bytes, type) / blobRevoke(url): the document's blob URL store.
    native!("blobRegister", |s, rt, a| {
        s.host
            .register_blob(&a.string(0)?, a.bytes(1)?, &a.string(2)?);
        JsResult::Ok(())
    });
    native!("blobRevoke", |s, rt, a| {
        s.host.revoke_blob(&a.string(0)?);
        JsResult::Ok(())
    });
    // imageReady(url): whether `loadImage` need not wait for the network; it loads meanwhile
    native!("imageReady", |s, rt, a| JsResult::Ok(
        s.host.load_image_ahead(&s.resolve(&a.string(0)?))
    ));
    // imageKnown(url): whether the document has the image, or knows that there is none
    native!("imageKnown", |s, rt, a| JsResult::Ok(
        s.host.has_image(&s.resolve(&a.string(0)?))
    ));
    // imageSource(id): the URL of the image that an element shows, as the document has it
    native!("imageSource", |s, rt, a| {
        let source = a.node(0)?.and_then(|node| s.host.image_source(node));
        JsResult::Ok(source.map(|(url, _)| url))
    });
    native!("imageDensity", |s, rt, a| {
        let source = a.node(0)?.and_then(|node| s.host.image_source(node));
        JsResult::Ok(source.map_or(1.0, |(_, density)| density))
    });
    // imagesWaiting(count): how many images of scripts did not come yet
    native!("imagesWaiting", |s, rt, a| {
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // A small count.
        s.waiting_images.set(a.number(0)?.max(0.0) as usize);
        JsResult::Ok(())
    });
    native!("loadImage", |s, rt, a| {
        let url = s.resolve(&a.string(0)?);
        let image = s
            .host
            .load_image(&url)
            .map_err(|message| rt.throw_type_error(&message))?;
        JsResult::Ok(vec![
            f64::from(image.handle),
            f64::from(image.width),
            f64::from(image.height),
        ])
    });

    // ---- storage ----
    native!("treeVersion", |s, rt, a| {
        #[allow(clippy::cast_precision_loss)] // (There are far fewer changes.)
        let version = (s.host.tree_version(a.boolean(0))).map_or(-1.0, |version| version as f64);
        JsResult::Ok(version)
    });
    native!("hasStorage", |s, rt, a| JsResult::Ok(s.host.has_storage()));
    native!("storageGet", |s, rt, a| JsResult::Ok(
        s.host
            .storage_get(storage_kind(a.boolean(0)), &a.string(1)?)
    ));
    native!("storageSet", |s, rt, a| JsResult::Ok(s.host.storage_set(
        storage_kind(a.boolean(0)),
        &a.string(1)?,
        &a.string(2)?
    )));
    native!("storageRemove", |s, rt, a| {
        s.host
            .storage_remove(storage_kind(a.boolean(0)), &a.string(1)?);
        JsResult::Ok(())
    });
    native!("storageClear", |s, rt, a| {
        s.host.storage_clear(storage_kind(a.boolean(0)));
        JsResult::Ok(())
    });
    native!("storageKeys", |s, rt, a| JsResult::Ok(
        s.host.storage_keys(storage_kind(a.boolean(0)))
    ));
    native!("storageLength", |s, rt, a| {
        let length = s.host.storage_len(storage_kind(a.boolean(0)));
        JsResult::Ok(f64::from(u32::try_from(length).unwrap_or(u32::MAX)))
    });

    // ---- text and canvas ----
    native!("measure", |s, rt, a| {
        let metrics = a.with_string(0, |font| {
            JsResult::Ok(s.host.measure_text(font, &a.string(1)?))
        })??;
        JsResult::Ok(vec![
            metrics.width,
            metrics.ascent,
            metrics.descent,
            metrics.ascent,
            metrics.descent,
        ])
    });
    native!("canvasResize", |s, rt, a| {
        if let Some(n) = a.node(0)? {
            s.host
                .canvas_resize(n, a.number(1)?, a.number(2)?, a.boolean(3));
        }
        JsResult::Ok(())
    });
    native!("canvasCall", |s, rt, a| {
        let Some(n) = a.node(0)? else {
            return Ok(None);
        };
        // The method name and text are lent rather than copied into `String`s (converted in
        // argument order).
        a.with_string(1, |method| {
            let args = a.numbers(2)?;
            a.with_opt_string(3, |text| s.host.canvas_call(n, method, &args, text))
        })?
    });
    native!("canvasSet", |s, rt, a| {
        if let Some(n) = a.node(0)? {
            // The property name and value are lent (converted in argument order).
            a.with_string(1, |property| {
                a.with_string(2, |value| {
                    s.host.canvas_set(n, property, value, a.number(3)?);
                    JsResult::Ok(())
                })?
            })??;
        }
        JsResult::Ok(())
    });
    native!("canvasGradient", |s, rt, a| {
        let Some(n) = a.node(0)? else {
            return Ok(-1.0);
        };
        let kind = a.string(1)?;
        let args = a.numbers(2)?;
        let stops: Vec<(f64, String)> = a.numbers(3)?.into_iter().zip(a.strings(4)?).collect();
        JsResult::Ok(s.host.canvas_gradient(n, &kind, &args, &stops))
    });
    native!("canvasPattern", |s, rt, a| {
        let (Some(n), Ok(transform)) = (a.node(0)?, <[f64; 6]>::try_from(a.numbers(4)?)) else {
            return Ok(-1.0);
        };
        JsResult::Ok(
            s.host
                .canvas_pattern(n, a.number(1)?, a.boolean(2), &a.string(3)?, transform),
        )
    });
    native!("canvasDataUrl", |s, rt, a| {
        let Some(n) = a.node(0)? else {
            return Ok("data:,".to_owned());
        };
        let quality = a.number(2).ok().filter(|q| (0.0..=1.0).contains(q));
        JsResult::Ok(s.host.canvas_data_url(n, &a.string(1)?, quality))
    });
    native!("canvasDrawImage", |s, rt, a| {
        let (Some(n), Ok(rect)) = (a.node(0)?, <[f64; 8]>::try_from(a.numbers(3)?)) else {
            return Ok(());
        };
        s.host
            .canvas_draw_image(n, a.number(1)?, a.boolean(2), rect);
        JsResult::Ok(())
    });
    native!("getImageData", |s, rt, a| {
        let Some(n) = a.node(0)? else {
            return Ok(Vec::new());
        };
        JsResult::Ok(
            s.host
                .canvas_read(n, a.number(1)?, a.number(2)?, a.number(3)?, a.number(4)?),
        )
    });
    native!("putImageData", |s, rt, a| {
        if let Some(n) = a.node(0)? {
            let data = a.bytes(1)?;
            s.host.canvas_write(
                n,
                &data,
                a.number(2)?,
                a.number(3)?,
                a.number(4)?,
                a.number(5)?,
            );
        }
        JsResult::Ok(())
    });

    rt.set(&table, "compileHooked", rt.boolean(state.compile_hooked))?;
    crate::frames::install(rt, state, &table)?;
    crate::bindings::install(rt, state, &table)?;
    rt.set(&rt.global(), "__host", table)
}
