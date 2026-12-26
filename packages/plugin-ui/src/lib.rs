#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Declarative UI for bmux plugins.
//!
//! A plugin implements [`PluginUi`]: a `view` of its state and an `update` for
//! its messages. The runtime does the rest:
//!
//! - paints the view into keyed items and publishes only the items that
//!   changed, as change sets (no snapshots, ids or revisions to manage);
//! - turns clicks, double clicks (counted by the host), wheel steps and keys on
//!   an element into that element's message;
//! - has the host paint hover, press and focus styles and tooltips, so hover
//!   never costs the plugin anything;
//! - makes every piece of text a view shows copyable;
//! - lays out rows, columns and stacks in cells, with fixed, natural and fill
//!   sizes, and follows the size the host gives the surface.
//!
//! For demanding UIs: [`Element::lazy`] reuses what a subtree painted while its
//! inputs are unchanged, [`LiveHandle`] updates content many times a second
//! without running the view, [`Element::canvas`] draws anything with render
//! ops, and colors can be theme tokens ([`bmux_presentation_scene::ThemeToken`])
//! the host resolves, so a theme change needs no republish.
//!
//! ```
//! use bmux_plugin_ui::{Effects, Element, PluginUi, ViewCx};
//! use bmux_plugin::RenderStyle;
//!
//! struct Counter(u32);
//!
//! #[derive(Clone)]
//! enum Msg { Increment }
//!
//! impl PluginUi for Counter {
//!     type Msg = Msg;
//!     fn view(&self, _cx: &ViewCx) -> Element<Msg> {
//!         Element::text(format!(" clicked {} times ", self.0), RenderStyle::new())
//!             .on_click(Msg::Increment)
//!     }
//!     fn update(&mut self, msg: Msg, _fx: &mut Effects) {
//!         match msg { Msg::Increment => self.0 += 1 }
//!     }
//! }
//! ```
//!
//! In process, [`MountedUi::mount`] shows a UI in an attach presentation.
//! Elsewhere, [`UiRuntime`] returns the change sets to publish and takes the
//! input events the host delivers.

mod attach;
pub mod described;
mod element;
mod published;
mod runtime;
mod streamed;
pub mod tui;
pub mod widgets;

pub use attach::{MountedUi, UiHandle};
pub use element::{Element, Insets, Layer, Length, LiveHandle, Placement, Pointer};
pub use published::PublishedUi;
pub use runtime::{Capture, Effects, Mount, PluginUi, UiRuntime, ViewCx};
pub use streamed::StreamedUi;

/// A frame of output for the terminal `content` a plugin drives
/// ([`Element::terminal`]): publish it on the plugin's
/// [`terminal_output_kind`](bmux_plugin::surface::terminal_output_kind)
/// stream. `data` is what the terminal's program would write to its tty.
#[must_use]
pub fn terminal_output(content: switchy_uuid::Uuid, data: impl Into<Vec<u8>>) -> Vec<u8> {
    let frame = bmux_plugin::surface::TerminalBytes {
        content,
        data: data.into(),
    };
    // A frame is plain data: encoding it cannot fail.
    bmux_plugin_sdk::encode_service_message(&frame).unwrap_or_default()
}

#[cfg(test)]
mod link_tests;
#[cfg(test)]
mod picture_tests;
#[cfg(test)]
mod tests;
