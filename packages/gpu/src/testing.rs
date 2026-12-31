//! The adapter that tests draw on: here, and in the packages that draw with this one.
//!
//! A test fails without it, so that none passes by not running. A machine that cannot have one
//! leaves these tests out by name, which nextest reports: `cargo nextest run --profile no-gpu`.

use crate::{ContextOptions, GpuContext};
use bmux_render_policy::{AdapterRequest, AdapterSelector};

/// Names the adapter, as `rendering.adapter` does.
///
/// It is a software one (Mesa's lavapipe, or WARP), so that a run does the same whatever GPU a
/// machine has, and never waits for one. Metal has none: on Apple's systems it is the system's
/// own adapter, whose driver is always there.
pub const ADAPTER: &str = if cfg!(target_vendor = "apple") {
    "metal"
} else {
    "software"
};

/// What to say when there is no such adapter.
pub const NEEDED: &str = "these tests need a software Vulkan driver (Mesa's lavapipe: \
    mesa-vulkan-drivers), or Metal on a Mac; `cargo nextest run --profile no-gpu` leaves them out";

/// Selects [`ADAPTER`].
///
/// # Panics
///
/// * Never: the name selects something.
#[must_use]
pub fn selector() -> AdapterSelector {
    AdapterSelector::parse(ADAPTER).expect("a name")
}

/// Asks for [`ADAPTER`] and no other.
#[must_use]
pub fn request() -> AdapterRequest {
    AdapterRequest {
        adapter: Some(selector()),
        ..AdapterRequest::default()
    }
}

/// A context of its own on the adapter `request` picks.
///
/// # Panics
///
/// * There is none: see [`NEEDED`].
#[must_use]
pub fn context(request: &AdapterRequest) -> GpuContext {
    GpuContext::create(request, &ContextOptions::default(), None)
        .expect(NEEDED)
        .context
}
