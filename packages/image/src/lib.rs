//! Terminal image protocol support for bmux.
//!
//! This crate is the containment boundary for all image-related logic:
//! sequence interception, per-pane registries, protocol codecs, host
//! capability detection, and the compositor overlay layer.
//!
//! Feature-gated per protocol: `sixel`, `kitty`, `iterm2`.

pub mod bytes;
pub mod codec;
pub mod compositor;
pub mod config;
pub mod content_cache;
mod frozen;
pub mod host_caps;
pub mod intercept;
pub mod ipc_convert;
pub mod model;
pub mod registry;
#[cfg(any(feature = "sixel", feature = "kitty", feature = "iterm2"))]
pub mod stream;
pub mod tui;

pub use bytes::ImageBytes;
pub use config::{DECODED_IMAGE_BYTE_LIMIT, ImageConfig, SixelDither, SixelOptions};
pub use host_caps::HostImageCapabilities;
pub use intercept::{ImageInterceptor, InterceptResult};
pub use model::*;
pub use registry::ImageRegistry;
#[cfg(any(feature = "sixel", feature = "kitty", feature = "iterm2"))]
pub use stream::{ImageCollector, ImageString};
