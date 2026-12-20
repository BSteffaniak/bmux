#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Layered (Sugiyama-style) arrangement of linked items.
//!
//! Give [`arrange`] a set of *items* (each with a stable caller id and a
//! size), the *links* between them, and optionally a *zone* path per item
//! (nested areas such as "location / group", any depth). It places every
//! item in a *layer* (a column when flowing left to right, a row when
//! flowing top to bottom) one step after its furthest upstream item, routes
//! each link as a *connector* polyline that never crosses an item, keeps
//! zones contiguous, and reports each zone's *region*. Pure: no I/O, no
//! terminal types, and deterministic (ordered collections only, and no
//! platform math library calls).
//!
//! # Pipeline
//!
//! Items are first sorted by id (the first item wins for a repeated id) and
//! folded zones are collapsed (see [`Input::folded`]). Then, per connected
//! component:
//!
//! 1. Break cycles: a depth-first walk in sort-key order reverses each link
//!    that closes a cycle.
//! 2. Assign layers ([`Options::ranking`]): by default by longest path, then
//!    pull each source right next to its first dependent so it does not
//!    dangle at the start; or by network simplex.
//! 3. Split links spanning several layers into chains of *dummy* points.
//! 4. Order each layer to reduce crossings ([`Options::ordering`]): start
//!    grouped by zone (when [`Options::contiguous_zones`] is set) and in
//!    sort-key order within a zone, then alternate median (or barycenter,
//!    plus adjacent transposition) sweeps, keeping every zone, at every
//!    depth, contiguous in each layer, and keep the ordering with the fewest
//!    crossings seen.
//! 5. Place items across the flow ([`Options::coordinates`]): by default,
//!    repeated sweeps pull each item toward the mean position of its
//!    neighbors, and a weighted isotonic regression keeps the layer order
//!    and minimum gaps while moving items as little as possible; or by
//!    Brandes–Köpf. [`Options::refined`] picks the refined stages.
//!
//! Layers advance along [`Input::direction`], or against it with
//! [`Input::reversed`] (see [`Flow`]). A zone in [`Input::zone_flows`] that
//! no link crosses is arranged on its own in its flow, as one block.
//! Components are then packed onto shelves, biggest first, aiming for a
//! wide overall shape (see [`Options::aspect`]); items with no links at all
//! share one grid. Coordinates are abstract world units; the caller decides
//! how big a unit is.
//!
//! [`layered`] is the layered engine for graphs with clusters and edge
//! labels (what Mermaid's graph diagrams use); it shares network simplex,
//! crossing counting, transposition and Brandes–Köpf with the pipeline
//! above.
//!
//! # Arranging a changing input
//!
//! [`arrange`] lays out from scratch, so adding one item can reorder
//! layers and repack components. For an input that grows over time (a
//! live task graph), [`arrange_with`] takes [`Hints`]: the previous
//! [`Arrangement`] and items pinned at positions chosen by hand. Items
//! placed before keep their layer (unless a new link needs it further
//! along) and their order within each layer, components stay where they
//! were, new components are appended below, and pinned items stand where
//! they are pinned. [`Arranger`] keeps the history and the pins for you;
//! [`Arranger::rearrange`] (or [`arrange`]) is the full re-arrange.
//!
//! # Connector routes
//!
//! [`Connector::points`] runs from the upstream item's far side to the
//! downstream item's near side. Consecutive point pairs alternate: the
//! first pair crosses the gap between two layers (draw a curve), the next
//! pair runs along a layer (draw straight), and so on, ending with a gap
//! pair. A link between adjacent layers is therefore two points; each layer
//! it passes through adds two more. A link that closes a cycle (inputs need
//! not be acyclic) still starts at its upstream item's far side and ends at
//! its downstream item's near side, so it runs against the flow; each of
//! its layer pairs is still listed in flow order.
//!
//! # Example
//!
//! ```
//! use bmux_arrange::{Input, Item, arrange};
//!
//! let mut input: Input<&str, &str> = Input::default();
//! input.items.push(Item::new("raw", 30.0, 4.0).in_zones(vec!["ingest"]));
//! input.items.push(Item::new("clean", 30.0, 4.0).in_zones(vec!["ingest"]));
//! input.items.push(Item::new("report", 30.0, 4.0).in_zones(vec!["serve"]));
//! input.links.push(("raw", "clean"));
//! input.links.push(("clean", "report"));
//!
//! let key = input.key();
//! let arrangement = arrange(&input);
//! let report = arrangement.placement(&"report").unwrap();
//! assert_eq!(report.layer, 2);
//! assert_eq!(arrangement.connectors.len(), 2);
//! assert_eq!(arrangement.regions.len(), 2);
//! assert_eq!(key, input.key());
//! ```

mod arrange;
mod hints;
mod input;
mod labels;
pub mod layered;
mod layers;
mod output;

pub use arrange::{arrange, arrange_with};
pub use hints::{Arranger, Hints};
pub use input::{
    Coordinates, Direction, Flow, Input, InputKey, Item, LayerOrdering, Options, Ranking, Size,
};
pub use labels::unique_suffix_labels;
pub use output::{Arrangement, Connector, Fold, Placement, Reach, Rect, Region};
