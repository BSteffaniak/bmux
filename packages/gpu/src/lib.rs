//! Neutral GPU context: adapter choice, one shared device, loss and self-check handling,
//! readback and a pipeline cache. See the README for what belongs here and who may link it.

#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

mod adapters;
mod check;
mod context;
pub mod drivers;
#[cfg(all(target_os = "linux", target_env = "gnu"))]
mod exit;
/// Nothing waits for a driver's start here: see `exit.rs`.
#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
mod exit {
    pub fn starting<T>(call: impl FnOnce() -> T) -> T {
        call()
    }
}
mod pass_times;
mod pipeline_cache;
mod readback;
mod shared;
mod surface;
#[cfg(any(test, feature = "testing"))]
pub mod testing;
#[cfg(test)]
mod tests;

pub use adapters::enumerate;
pub use bmux_render_policy as policy;
pub use check::check_device;
pub use context::{
    ContextId, ContextOptions, CreateError, Created, GpuContext, Granted, WindowTarget,
};
pub use pass_times::{PassTimes, Span};
pub use pipeline_cache::PipelineCacheFile;
pub use readback::{Readback, ReadbackError, ReadbackRing, Ticket};
pub use shared::{Health, RetryPolicy, SelfCheck, SharedGpu, SharedTexture, Unavailable};
pub use surface::WindowSurface;
pub use wgpu;
