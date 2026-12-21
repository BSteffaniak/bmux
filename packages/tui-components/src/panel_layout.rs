//! Panels that resize, minimize, maximize, close, reorder, dock and stack, out of the box.
//!
//! [`PanelLayout`] is a keyed tree of panels ([`row`], [`column`], [`stack`], [`panel`]) with
//! sizes, window state (minimized, maximized, closed, absent) and focus, and every operation
//! on them: plain data that never paints. [`PanelLayoutComponent`] draws it as bordered panes
//! with window controls, tabs and dividers, and drives it from the pointer and keys. Each
//! behaviour can be turned off ([`PanelFeatures`]) or limited per panel ([`PanelSpec`]).
//!
//! ```
//! use std::cell::RefCell;
//! use bmux_tui::composition::TextBlock;
//! use bmux_tui_components::panel_layout::{
//!     PanelContent, PanelLayout, PanelLayoutComponent, PanelSpec, Size, column, panel, row,
//!     stack,
//! };
//!
//! let layout = RefCell::new(
//!     PanelLayout::new(row([
//!         panel("files").size(Size::cells(30)),
//!         column([panel("editor").fill(), stack(["terminal", "log"])]).fill(),
//!     ]))
//!     .with_spec(&"editor", PanelSpec::new().closable(false)),
//! );
//! let component = PanelLayoutComponent::new("workspace", &layout)
//!     .contents(|key| PanelContent::new(*key, TextBlock::new(format!("{key} body"))));
//! # let _ = component;
//! // After routing events: save when the layout changed.
//! let changed = layout.borrow().has_layout_changes();
//! let _events = layout.borrow_mut().drain_events();
//! # let _ = changed;
//! ```

mod arrange;
mod command;
mod component;
mod layout;
mod relocate;
mod spec;
mod tree;

#[cfg(test)]
mod tests;

pub use arrange::{Arrangement, PlacedDivider, PlacedGroup, PlacedMember, PlacedPanel};
pub use command::{KeymapOutcome, PanelCommand, PanelKeymap};
pub use component::{
    ControlsShown, PanelChrome, PanelContent, PanelFeatures, PanelFrame, PanelHit,
    PanelLayoutComponent, PanelRouted,
};
pub use layout::{LayoutMenuEntry, PanelLayout, PanelLayoutOptions, PanelSave, PanelSnapshot};
pub use spec::{
    CloseBehavior, Direction, Fallback, PanelEvent, PanelMode, PanelRefusal, PanelSpec, Relocation,
    Target,
};
pub use tree::{Group, Member, Node, SHARE_SCALE, Size, Stack, column, group, panel, row, stack};
