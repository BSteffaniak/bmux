//! Programs with the same output in every run, for playbooks to test terminals
//! with: a process viewer, a pager, an editor and others, and programs an
//! author describes in a file. See the chapter in `docs/playbooks.md`.
//!
//! A program runs here, in the engine: its clock, random numbers and data come
//! from the playbook and it cannot reach any other. Its pane runs `relay`, a
//! private mode of the bmux executable, so that everything a program writes and
//! reads still goes through a real pseudo terminal and the pane runtime. The
//! two talk over a private socket (`wire`), and `actor` keeps them in step.
//!
//! A helper binary would be one more file to build, sign, ship and find; a
//! plugin's command does not exist in a playbook's sandbox, which turns the
//! playbook plugin off. This way bmux carries only the relay, which it reaches
//! by comparing its first argument, and the programs live in the playbook
//! plugin, which is loaded only for playbooks.

#[cfg(feature = "host")]
pub mod relay;
pub mod step;
#[cfg(feature = "host")]
pub mod wire;

#[cfg(feature = "runtime")]
mod actor;
#[cfg(feature = "runtime")]
mod builtin;
#[cfg(feature = "runtime")]
mod canvas;
#[cfg(feature = "runtime")]
mod input;
#[cfg(feature = "runtime")]
mod machine;
#[cfg(feature = "runtime")]
mod model;
#[cfg(feature = "runtime")]
mod running;
#[cfg(feature = "runtime")]
pub(crate) mod screen_file;
#[cfg(feature = "runtime")]
mod script;

#[cfg(feature = "runtime")]
pub(crate) use running::{Programs, execute, settle};

/// Whether a file describes a program that can be started.
///
/// # Errors
/// It cannot be read, or says something it cannot.
#[cfg(feature = "runtime")]
pub(crate) fn check_file(path: &std::path::Path) -> bmux_error::Result<()> {
    script::load(&std::fs::read_to_string(path)?).map(drop)
}
