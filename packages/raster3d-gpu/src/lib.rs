//! [`bmux_tui_components::raster3d`]'s scenes on the GPU. See the README for how it fits
//! together.

#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

mod assets;
mod auto;
mod backend;
mod cells;
mod check;
pub mod compare;
mod layers;
mod pipelines;
mod prepare;
mod projection;
mod provider;
mod renderer;
mod resolve;
mod targets;
mod timings;
mod twins;
mod words;

pub use auto::{AutoBackend, Choice, Report};
pub use backend::GpuBackend;
pub use cells::{CellStream, CellTicket, DrawnSamples, GpuCells};
pub use check::{check, check_scene};
pub use layers::{GpuLayers, PreparedLayers};
pub use projection::DepthScale;
pub use provider::GpuProvider;
pub use renderer::{Drawn, GpuRaster3d};
pub use targets::{Layer, SceneTargets, Wanted};
