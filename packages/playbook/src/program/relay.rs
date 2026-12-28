//! The pane process of a playbook's program: a private mode of the bmux
//! executable that gives the engine a real terminal.
//!
//! It holds no program. It owns the pane's pseudo terminal, tells the engine
//! of input, sizes and signals, and writes, signals itself or ends as told.
//! So bmux carries little more than this file, and pays one comparison of its
//! first argument at start.

use std::ffi::OsString;

/// The first argument that selects this mode; the engine's socket follows.
pub const PROGRAM_MODE: &str = "__playbook-program";

/// Run as a program's pane process if `arguments` (after the program's name)
/// ask for it. It returns only when it could not, or when the engine is gone.
///
/// # Errors
/// The terminal or the engine cannot be reached.
pub fn try_run(
    mut arguments: impl Iterator<Item = OsString>,
) -> Option<bmux_error::Result<std::convert::Infallible>> {
    if arguments.next()? != PROGRAM_MODE {
        return None;
    }
    let socket = arguments.next()?;
    Some(imp::run(&socket))
}

#[cfg(unix)]
#[path = "relay/pane.rs"]
mod imp;
#[cfg(not(unix))]
mod imp {
    pub(super) fn run(_socket: &std::ffi::OsStr) -> bmux_error::Result<std::convert::Infallible> {
        bmux_error::bail!("playbook programs need a Unix host")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_private_argument_selects_the_mode() {
        let run = |arguments: &[&str]| try_run(arguments.iter().map(OsString::from)).is_some();
        assert!(!run(&[]));
        assert!(!run(&["attach"]));
        assert!(!run(&["attach", PROGRAM_MODE]));
        // Without a socket it is left to ordinary parsing, which refuses it.
        assert!(!run(&[PROGRAM_MODE]));
    }
}
