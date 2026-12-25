//! Ctrl-C, and signals that end the process, for a program of its own.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

#[cfg(unix)]
use switchy_async::signal::unix::{SignalKind, signal};

/// Sets `flag` each time Ctrl-C is pressed, for as long as the process runs, and gives the
/// terminal back before `SIGTERM` or `SIGHUP` ends it. Without it (no thread or handler can be
/// had) signals do what they do to any process.
pub fn watch(flag: Arc<AtomicBool>) {
    let wait = move || {
        let runtime = switchy_async::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        #[cfg(unix)]
        for (number, kind) in [(15, SignalKind::terminate()), (1, SignalKind::hangup())] {
            let mut ending = runtime.block_on(async { signal(kind) })?;
            drop(runtime.spawn(async move {
                if ending.recv().await.is_some() {
                    crate::restore_terminal();
                    std::process::exit(128 + number);
                }
            }));
        }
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
