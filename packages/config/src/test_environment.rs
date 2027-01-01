//! Environment variables for a test.

use std::ffi::{OsStr, OsString};

/// Held by a test while it changes the environment, which every test of a process shares.
pub fn env_lock() -> &'static std::sync::Mutex<()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    &LOCK
}

/// An environment variable with another value, or with none, until this is dropped.
///
/// Use it with [`env_lock`] held.
pub struct EnvVarGuard {
    key: &'static str,
    previous: Option<OsString>,
}

impl EnvVarGuard {
    pub fn set(key: &'static str, value: impl AsRef<OsStr>) -> Self {
        let previous = switchy_env::var_os(key);
        put(key, Some(value.as_ref()));
        Self { key, previous }
    }

    pub fn unset(key: &'static str) -> Self {
        let previous = switchy_env::var_os(key);
        put(key, None);
        Self { key, previous }
    }
}

impl Drop for EnvVarGuard {
    fn drop(&mut self) {
        put(self.key, self.previous.as_deref());
    }
}

#[cfg(not(feature = "simulator"))]
fn put(key: &str, value: Option<&OsStr>) {
    // SAFETY: tests that change the environment hold `env_lock`.
    unsafe {
        match value {
            Some(value) => std::env::set_var(key, value),
            None => std::env::remove_var(key),
        }
    }
}

/// A simulator build reads the environment of the simulation, not that of the process.
#[cfg(feature = "simulator")]
fn put(key: &str, value: Option<&OsStr>) {
    match value {
        Some(value) => switchy_env::simulator::set_var(key, value.to_str().expect("Unicode")),
        None => switchy_env::simulator::remove_var(key),
    }
}
