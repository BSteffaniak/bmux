//! Draws shader packages over a picture. See the README.

#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

pub mod bench;
mod blit;
mod compiler;
mod graph;
mod plan;
mod program;
mod region;
mod textures;
mod timing;
mod tuned;

pub use compiler::{Build, Compiler};
pub use graph::{Chain, Effect, EffectKey, Frame, Graph, Shown, Target};
pub use program::Program;
pub use region::{Rect, Region};
pub use timing::Budget;
