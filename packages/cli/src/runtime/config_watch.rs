//! A running configuration hears of its files from the system.

use bmux_config::live::BmuxConfigSource;
use bmux_config_composition::{Reloader, Watcher};

/// Keep `files` current, looking at them when the system tells of a change, and by the clock where
/// it does not.
///
/// # Errors
/// There is no thread for it.
#[cfg(not(feature = "simulator"))]
pub fn watch(files: Reloader<BmuxConfigSource>) -> std::io::Result<Watcher> {
    files.watch_told(|wake| {
        let mut watcher =
            bmux_path_watch::PathWatcher::new(move || wake.wake()).inspect_err(|error| {
                switchy_log::info!(%error, "configuration files are looked at by the clock");
            })?;
        let mut said = false;
        Ok(Box::new(move |paths| {
            let told = watcher.follow(paths.aspects());
            // One of another machine, say, or more than the system watches for one person.
            if !told && !std::mem::replace(&mut said, true) {
                switchy_log::info!(
                    "the system does not tell of all changes to configuration files; \
                     they are looked at by the clock"
                );
            }
            told
        }))
    })
}

/// Keep `files` current by the clock of the simulation run.
///
/// # Errors
/// There is no thread for it.
#[cfg(feature = "simulator")]
pub fn watch(files: Reloader<BmuxConfigSource>) -> std::io::Result<Watcher> {
    files.watch()
}
