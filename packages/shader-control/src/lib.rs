//! Which shaders a window draws, with which values, and when they move. See the README.

#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

mod answers;
mod command;
mod config;
mod control;
mod files;
mod glass;
mod lateness;
mod library;
mod motion;
mod pace;

pub use answers::{Answer, Look};
pub use command::{Command, CommandError};
pub use config::{ShaderConfiguration, ShaderSettings};
pub use control::{Chosen, Control, Entry, Place, Suspension, selects};
pub use files::FileWatch;
pub use glass::{Glass, Pane};
pub use lateness::{Drawn, Late, Lateness};
pub use library::{Library, Shelved};
pub use motion::{Happened, Moment, Motion, Timeline};
pub use pace::Pace;
