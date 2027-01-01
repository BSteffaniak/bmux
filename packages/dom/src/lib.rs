//! An owned DOM for the BMUX web engine, following the DOM Standard.
//!
//! [`Dom`] is an arena of nodes addressed by generational [`NodeId`]s (stale ids are
//! detected). It can hold several documents (template contents owners, documents created by
//! scripts), and owns the side tables the standard's algorithms need:
//!
//! * tree mutation with pre-insertion validity checks and [`DomError`]s that map to
//!   `DOMException` names ([`mutation`]), attributes with namespaces, `DOMTokenList`, the id
//!   index ([`attributes`]);
//! * `MutationObserver` records with transient registered observers ([`observer`]);
//! * event dispatch with shadow-tree retargeting, composed paths, activation behaviour and
//!   the UI Events data model ([`events`]);
//! * shadow roots, slots and the flat tree ([`shadow`]); ranges and the selection
//!   ([`range`]); `NodeIterator` / `TreeWalker` ([`traversal`]);
//! * focus ([`focus`]) and form control state ([`forms`]);
//! * the bridge to `bmux_css` (selector matching, element state, restyle invalidation and
//!   dirty bits) ([`style`], [`query`]);
//! * building from `bmux_html_parser` and HTML serialization ([`parse`]).
//!
//! ```
//! use bmux_dom::Dom;
//! use bmux_html_parser::ParseOpts;
//!
//! let mut dom = Dom::parse_html(b"<ul><li>One<li>Two</ul>", ParseOpts::default());
//! let doc = dom.document();
//! let items = dom.query_selector_all(doc, "li").unwrap();
//! assert_eq!(items.len(), 2);
//! dom.set_text_content(items[1], "Deux");
//! let ul = dom.query_selector(doc, "ul").unwrap().unwrap();
//! assert_eq!(dom.inner_html(ul), "<li>One</li><li>Deux</li>");
//! ```

#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

pub mod attributes;
mod dom;
pub mod error;
pub mod events;
pub mod focus;
pub mod forms;
mod memory;
pub mod mutation;
pub mod names;
pub mod node;
pub mod observer;
pub mod parse;
pub mod query;
pub mod range;
mod selector_cache;
pub mod shadow;
pub mod style;
pub mod top_layer;
pub mod traversal;

pub use dom::{Activation, Dom};
pub use error::{DomError, DomResult};
pub use events::{
    Dispatcher, Event, EventData, EventHost, EventInit, EventPhase, EventTarget, ListenerCallback,
    ListenerId, ListenerOptions, dispatch, dispatch_event, fire_event,
};
pub use mutation::{AdjacentPosition, NodeOrText};
pub use node::{
    Atom, Attr, Node, NodeData, NodeFlags, NodeId, NodeType, Ns, QualName, ShadowRootMode,
    SlotAssignmentMode,
};
pub use observer::{MutationNotification, MutationRecord, MutationType, ObserverId, ObserverInit};
pub use parse::{DomSink, SerializeOptions, SerializeView};
pub use query::{CollectionFilter, LiveCollection};
pub use range::{BoundaryPoint, RangeId, StaticRange};
pub use shadow::AttachShadowInit;
pub use style::{ConservativeHints, ElementRef, Invalidation, InvalidationHints};
pub use traversal::{FilterResult, IteratorId, TreeWalker};
