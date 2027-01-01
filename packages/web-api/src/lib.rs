//! Web platform bindings written once against an engine-neutral JavaScript
//! runtime.
//!
//! `bmux_web_api` is the web platform scripts see (the DOM, events, timers
//! and animation frames, observers, `fetch` and `XMLHttpRequest`, storage,
//! `URL`, the console, and the rest of the prelude) on two traits:
//!
//! * [`JsEngine`] / [`JsRuntime`]: the JavaScript engine. Values, objects,
//!   functions, arrays, promises, properties and accessors, native callbacks
//!   with a `this` and arguments, exceptions, microtasks, persistent handles,
//!   class-like interfaces, and classic and module scripts. The `quickjs`
//!   feature implements them on `QuickJS` and the `bmux_js` feature on the
//!   owned `bmux_js` engine; any other engine that implements them runs the
//!   same bindings.
//! * [`WebHost`]: the document. A DOM addressed by node id, layout geometry,
//!   the network and storage under the page policy, and the host's side
//!   effects. HTML hosts such as `bmux_html` implement it over their engine
//!   seams.
//!
//! [`WebPlatform`] joins them: one engine heap per document, driven in
//! turns (scripts, events, timers, layout notifications), each under the
//! page's CPU and memory bounds.

#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

mod bindings;
#[cfg(feature = "bmux_js")]
pub mod bmux_js;
#[cfg(any(feature = "quickjs", feature = "bmux_js"))]
mod code_cache;
mod compression;
mod frames;
mod host;
mod imports;
mod modules;
mod natives;
mod platform;
pub mod probe;
#[cfg(feature = "quickjs")]
pub mod quickjs;
mod requests;
mod runtime;

pub use host::{
    CDATA_SECTION_NODE, COMMENT_NODE, DOCUMENT_FRAGMENT_NODE, DOCUMENT_NODE, DOCUMENT_TYPE_NODE,
    ELEMENT_NODE, FetchRequest, FetchResponse, FrameDocument, LoadedImage,
    PROCESSING_INSTRUCTION_NODE, StorageEvent, StorageKind, TEXT_NODE, TextMetrics, UrlChange,
    WebHost,
};
pub use imports::static_imports;
pub use natives::{content_type, key_code};
pub use platform::{Stopped, WebPlatform, display, exception_text, value_text};
pub use requests::{
    BodyRead, EventsRequest, FetchAnswer, PageRequests, ServerEvent, ServerEvents, SocketEnd,
    SocketMessage, SocketRequest,
};
pub use runtime::{
    AccessorSpec, Call, ClassSpec, EngineLimits, JsEngine, JsError, JsResult, JsRuntime, ListSpec,
    ModuleLoader, NativeFn, PromiseCapability, PromiseState, Property, RealmId, Rejection,
    ValueKind, in_realm,
};
