//! Bterm's process boundary: argument selection, native window lifecycle, and
//! wiring to BMUX's existing attach frontend. This crate owns no terminal,
//! plugin resources, layout, or hit-test state. Closing its window detaches the
//! frontend; the explicitly selected companion remains independent.

pub mod alerts;
pub mod app;
mod clipboard_worker;
pub mod compatibility;
pub mod configuration;
mod cursor_blink;
#[cfg(target_os = "linux")]
mod desktop;
pub mod headless;
mod held_lock;
mod links;
mod managed_storage;
pub mod pane_zoom;
mod positioned_zoom_sizing;
mod reconciliation;
pub mod runtime_launch;
pub mod runtime_paths;
pub mod runtime_selection;
pub mod sessions;
pub mod shaders_cli;
mod shared_zoom;
mod startup_timing;
pub mod typography;
pub mod window;
pub mod window_shaders;
mod window_shortcuts;
mod window_size;
pub mod window_title;
mod window_typography;
pub mod zoom;
mod zoom_label;
pub mod zoom_preferences;
