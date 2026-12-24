//! Playbook system for headless scripted bmux execution.
//!
//! Supports two input formats:
//! - TOML playbook files (`.playbook.toml`)
//! - Line-oriented DSL (pipeable from stdin)
//!
//! Both formats parse into the same internal representation and are executed
//! by the same engine against an ephemeral sandbox server (or a live server).
//! The engine is `bmux_playbook`, which the playbook plugin runs; what it
//! borrows from this program is in [`engine`].

#[cfg(feature = "bundled-plugin-playbook")]
pub use bmux_playbook::{diff, parse_dsl, parse_toml, subst, types};
#[cfg(feature = "bundled-plugin-playbook")]
pub mod display_track;
pub mod engine;
#[cfg(feature = "bundled-plugin-playbook")]
pub mod sandbox;
#[cfg(feature = "bundled-plugin-playbook")]
pub mod screen;

#[cfg(feature = "bundled-plugin-playbook")]
use bmux_error::Result;

#[cfg(feature = "bundled-plugin-playbook")]
use self::engine::run_playbook;
#[cfg(feature = "bundled-plugin-playbook")]
use self::types::{Playbook, PlaybookResult};

/// Execution options for playbook runs.
#[cfg(feature = "bundled-plugin-playbook")]
pub use bmux_playbook::RunOptions;

#[cfg(feature = "bundled-plugin-playbook")]
pub use bmux_playbook::parser::{parse_file, parse_stdin};

/// Run a playbook and return the result.
/// # Errors
///
/// Returns an error if the playbook execution fails.
#[cfg(feature = "bundled-plugin-playbook")]
pub async fn run(playbook: Playbook, target_server: bool) -> Result<PlaybookResult> {
    // The run future is large (notably on Windows); keep it off the caller's stack.
    Box::pin(run_with_options(
        playbook,
        target_server,
        RunOptions::default(),
    ))
    .await
}

/// Run a playbook with explicit execution options.
/// # Errors
///
/// Returns an error if the playbook execution fails.
#[cfg(feature = "bundled-plugin-playbook")]
pub async fn run_with_options(
    playbook: Playbook,
    target_server: bool,
    options: RunOptions,
) -> Result<PlaybookResult> {
    Box::pin(run_playbook(playbook, target_server, options)).await
}

#[cfg(feature = "bundled-plugin-playbook")]
pub use bmux_playbook::validation::validate;
