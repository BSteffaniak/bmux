//! Ctrl-C for a program of its own.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// Sets `flag` each time Ctrl-C is pressed, for as long as the process runs. Without it (no
/// thread or handler can be had) Ctrl-C ends the process.
pub fn watch(flag: Arc<AtomicBool>) {
    let wait = move || {
        let runtime = switchy_async::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        runtime.block_on(async {
            loop {
                switchy_async::signal::ctrl_c().await?;
                flag.store(true, Ordering::Relaxed);
            }
        })
    };
    let _ = std::thread::Builder::new()
        .name("bmux-js-interrupt".to_string())
        .spawn(move || -> std::io::Result<()> { wait() });
}
