//! Starting a program on Windows that outlives its starter, and knowing which file runs.
//!
//! - [`detached`] starts it outside the caller's job and console, with exactly the handles
//!   it is given;
//! - [`files`] opens files so that nobody can take or change them meanwhile, and tells
//!   whether two open files, or an open file and this process's program, are the same;
//! - [`process`] says how much processor time another process has used.
//!
//! It knows nothing of what is started. Empty on other systems, which have their own ways.
#![cfg(windows)]

pub mod detached;
pub mod files;
pub mod process;
