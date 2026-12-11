#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Windows named pipes private to the current user.
//!
//! A named pipe's name is global to the machine, so whoever creates the first
//! instance owns it, and its security descriptor decides who may connect or
//! add instances. Every server instance BMUX creates (local IPC and plug-rt's
//! named pipes, bundled or on a dynamic plugin's behalf) passes the attributes
//! [`with_private_attributes`] builds: the current user is the owner and the
//! sole grantee of a protected DACL, so other accounts can neither connect nor
//! add instances, and nothing is inherited. Servers also reject remote
//! clients.
//!
//! A client checks the opened pipe's owner before speaking
//! ([`verify_owned_by_current_user`]): only the account that created a pipe
//! (or an administrator) can own it, so a pipe another user created first
//! under a predictable name is refused.
//!
//! A server that expects one particular process (a child it spawned) checks
//! the connected client's process id ([`client_process_id`]).
//!
//! The crate is empty on other platforms.

#[cfg(windows)]
mod windows;

#[cfg(windows)]
pub use windows::{client_process_id, verify_owned_by_current_user, with_private_attributes};
