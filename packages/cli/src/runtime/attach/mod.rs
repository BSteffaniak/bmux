pub mod adapters;
mod attach_plugins;
mod background_call;
mod committed_source;
pub mod connection_banner;
mod described_uis;
mod device_seal;
mod display_capture;
mod embeds;
pub(super) mod ending;
pub mod events;
pub mod frontend_bindings;
pub mod headless;
#[cfg(any(
    feature = "image-sixel",
    feature = "image-kitty",
    feature = "image-iterm2"
))]
pub mod held_images;
mod history_copy;
mod history_search;
mod host_views;
#[cfg(any(
    feature = "image-sixel",
    feature = "image-kitty",
    feature = "image-iterm2"
))]
mod image_fetch;
#[cfg(any(
    feature = "image-sixel",
    feature = "image-kitty",
    feature = "image-iterm2"
))]
mod image_pace;
#[cfg(feature = "image-kitty")]
mod image_parts;
pub mod input;
pub mod ipc_policy;
mod kept_presentations;
pub mod layout;
pub mod live_config;
mod local_presentation;
mod metadata;
mod native_clipboard;
mod native_input_metrics;
pub mod observer;
mod pane_images;
mod pane_transfers;
mod pane_zoom;
mod pane_zoom_native;
mod pane_zoom_receipt;
mod pointer_admission;
mod pointer_shape;
mod presentation_hold;
mod presenter;
mod producer_barriers;
mod prompt_search;
pub mod prompt_ui;
pub mod provider;
mod published_presentations;
mod published_streams;
pub mod reconnect;
mod regions;
pub mod render;
mod replay_log;
pub mod runtime;
pub mod scrollback_cache;
pub mod scrollback_fetch;
mod scrollback_modes;
#[cfg(any(test, feature = "playbook-host"))]
pub mod sim;
pub mod state;
mod terminal_colors;
mod terminal_copy;
mod terminal_outputs;
mod theme_tokens;
mod tui_surface;
mod view_visibility;
mod viewport_owner;
mod word_motion;
