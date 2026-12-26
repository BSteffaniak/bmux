#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Reusable BMUX TUI components.
//!
//! This crate intentionally layers higher-level controls on top of raw
//! [`bmux_tui`] primitives instead of replacing them. Component state is kept
//! separate from component policy so applications can opt into behavior one
//! feature at a time.
//!
//! Keyboard focus is presentation, not selection: callers retain indices while
//! clearing `interaction.focused` when a control loses focus. Lists, menus, radio
//! groups, and action rows keep a separate remembered keyboard cursor. Tabs,
//! tables, trees, and breadcrumbs paint focus on their selected/current item.
//! Table, tree, and breadcrumbs component `focus_style` builders accept an
//! overlay (for example `ComponentTheme::opaque_dark().focused`); `Style::new()`
//! disables it without changing geometry. Other controls expose focused fields
//! in their existing style structures. Built-in themes use a non-color cue.
//!
//! Every public component is opt-in. Composed component features enable their
//! implementation prerequisites, and the additive `all` feature exists for
//! galleries, documentation, and comprehensive validation.

#[cfg(feature = "action-row")]
pub mod action_row;
#[cfg(feature = "badge")]
pub mod badge;
#[cfg(feature = "bar-chart")]
pub mod bar_chart;
#[cfg(feature = "breadcrumbs")]
pub mod breadcrumbs;
#[cfg(feature = "button")]
pub mod button;
#[cfg(feature = "canvas")]
pub mod canvas;
#[cfg(feature = "card")]
pub mod card;
#[cfg(feature = "chart")]
pub mod chart;
#[cfg(feature = "checkbox")]
pub mod checkbox;
pub mod common;
#[cfg(feature = "compact")]
pub mod compact;
#[cfg(feature = "completion")]
pub mod completion;
#[cfg(all(test, feature = "all"))]
mod component_bench;
#[cfg(feature = "date-picker")]
pub mod date_picker;
#[cfg(feature = "dialog")]
pub mod dialog;
#[cfg(feature = "diff-viewer")]
pub mod diff_viewer;
#[cfg(feature = "disclosure")]
pub mod disclosure;
#[cfg(feature = "empty-state")]
pub mod empty_state;
#[cfg(feature = "form")]
pub mod form;
#[cfg(feature = "form-field")]
pub mod form_field;
pub mod hit_test;
#[cfg(feature = "key-hint-bar")]
pub mod key_hint_bar;
#[cfg(feature = "labeled-details")]
pub mod labeled_details;
#[cfg(feature = "menu")]
pub mod menu;
#[cfg(feature = "modal-frame")]
pub mod modal_frame;
#[cfg(feature = "pane")]
pub mod pane;
#[cfg(feature = "panel-chrome")]
pub mod panel_chrome;
#[cfg(feature = "panel-group")]
pub mod panel_group;
#[cfg(feature = "panel-layout")]
pub mod panel_layout;
#[cfg(feature = "picker-frame")]
pub mod picker_frame;
#[cfg(feature = "plane")]
pub mod plane;
#[cfg(all(test, feature = "all"))]
mod plane_bench;
#[cfg(feature = "progress-bar")]
pub mod progress_bar;
#[cfg(feature = "radio-group")]
pub mod radio_group;
#[cfg(feature = "raster3d")]
pub mod raster3d;
#[cfg(all(test, feature = "all"))]
mod raster3d_bench;
#[cfg(feature = "resident-window")]
pub mod resident_window;
#[cfg(any(feature = "selectable-list", feature = "table", feature = "tree-view"))]
mod row_navigation;
#[cfg(feature = "scroll-view")]
pub mod scroll_view;
#[cfg(feature = "scrollbar")]
pub mod scrollbar;
#[cfg(feature = "scrollbar")]
pub mod scrollbar_layout;
#[cfg(feature = "select-dropdown")]
pub mod select_dropdown;
#[cfg(feature = "selectable-list")]
pub mod selectable_list;
pub mod selection;
#[cfg(feature = "source-viewer")]
pub mod source_viewer;
#[cfg(feature = "sparkline")]
pub mod sparkline;
#[cfg(feature = "spinner")]
pub mod spinner;
#[cfg(feature = "split-button")]
pub mod split_button;
#[cfg(feature = "status-bar")]
pub mod status_bar;
#[cfg(feature = "stepper")]
pub mod stepper;
#[cfg(feature = "tab-bar")]
pub mod tab_bar;
#[cfg(feature = "table")]
pub mod table;
#[cfg(any(feature = "terminal-view", feature = "terminal-viewer"))]
mod terminal_style;
#[cfg(feature = "terminal-view")]
pub mod terminal_view;
#[cfg(feature = "terminal-viewer")]
pub mod terminal_viewer;
#[cfg(feature = "text-input")]
pub mod text_input;
#[cfg(feature = "text-input-box")]
pub mod text_input_box;
#[cfg(feature = "text-view")]
pub mod text_view;
pub mod theme;
#[cfg(feature = "toast-stack")]
pub mod toast_stack;
#[cfg(feature = "tree-view")]
pub mod tree_view;
#[cfg(feature = "type-to-find")]
pub mod type_to_find;
#[cfg(feature = "uniform-list")]
pub mod uniform_list;
#[cfg(feature = "virtual-list")]
pub mod virtual_list;
#[cfg(feature = "world")]
pub mod world;
#[cfg(all(test, feature = "all"))]
mod world_bench;
