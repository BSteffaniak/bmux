#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! A host for running JavaScript and TypeScript files on `bmux_js`, without a document.
//!
//! [`Host`] gives scripts a console, timers, `queueMicrotask`, modules from files, `process`,
//! `URL`, text encoding and `structuredClone`, runs their event loop to its end, and says how
//! they ended ([`Stop`], [`Host::finish`]). Scripts reach the operating system only through a
//! [`System`], as far as [`Access`] says, and run under the bounds of [`Limits`].

mod access;
mod builtins;
mod ciphers;
mod colors;
mod commonjs;
mod completion;
mod console;
mod context;
mod copies;
mod coverage;
mod data;
mod digests;
mod held;
mod hooks;
mod host;
pub mod inspect;
mod keys;
mod machine;
mod modules;
mod node_options;
mod packing;
mod process;
mod program;
mod prompt;
mod schedule;
mod source_maps;
mod startup;
mod system;
mod testing;
mod timers;
mod typescript;
mod watching;
mod workers;
mod works;

pub use access::{Access, Permissions, Place, Ports};
pub use bmux_js_resolve::FileKind;
pub use completion::Completion;
pub use coverage::{
    VARIABLE as COVERAGE_VARIABLE, coverage_directory, is_variable as is_coverage_variable,
};
pub use host::{Host, HostOptions, Limits, SCRIPT_STACK_BYTES, Stop, on_script_thread};
pub use machine::channel::Channel;
pub use machine::signals::Signals;
pub use node_options::option_words;
pub use program::Runner;
pub use startup::Preload;
pub use system::{NativeSystem, Stream, System, usual_path};
pub use testing::inherited_test_options;
pub use watching::{Watch, inherited_watch, inherited_watch_file};
