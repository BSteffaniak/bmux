//! Terminal input as a BPDL contract: `bpdl/tui-input.bpdl`, package
//! `bmux.tui_input`.
//!
//! Key strokes, terminal events, event outcomes and text edit commands cross
//! process boundaries as the types [`bpdl`] generates from that schema. The
//! Rust types they mirror stay hand-written, since they are `Copy`, hashable
//! and carry methods; each converts to and from its generated counterpart
//! with `From`, without loss except for a
//! [`bmux_text_edit::TextMotion::Absolute`] index beyond `u64` (or, decoded,
//! beyond `usize`), which saturates and so still moves to the end of the text.
//!
//! Another package's schema imports this one (`import tui_input =
//! bmux.tui_input;`), compiled from [`BPDL`], with [`bpdl`]'s Rust path as
//! the import's crate path. A dependent's build script finds the schema file
//! at the path this crate publishes as `links` metadata,
//! `DEP_BMUX_TUI_TUI_INPUT_BPDL`.

/// The schema's BPDL source, for packages that import it.
pub const BPDL: &str = include_str!("../bpdl/tui-input.bpdl");

/// The schema's package id.
pub const PACKAGE: &str = "bmux.tui_input";

/// Types generated from [`BPDL`]: the data types and their identity.
// The modifier records mirror `bmux_keyboard::Modifiers` and
// `event::MouseModifiers`: one flag per key, as bools.
#[allow(clippy::struct_excessive_bools)]
pub mod bpdl {
    include!(concat!(env!("OUT_DIR"), "/tui_input.rs"));
}

mod convert;
