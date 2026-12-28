#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

#[cfg(target_env = "musl")]
mod musl;

/// mimalloc returns freed pages to the system; glibc's malloc keeps them in
/// per-thread arenas, so a server running hundreds of pane and runtime threads
/// for days grows to gigabytes it no longer uses.
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

fn main() -> std::process::ExitCode {
    // Before anything else: a process that only holds copied text stays small.
    if let Some(code) = bmux_clipboard::run_or_register_keeper() {
        return code.into();
    }
    bmux_cli::program::main().into()
}
