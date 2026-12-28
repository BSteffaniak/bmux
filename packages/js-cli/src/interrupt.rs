//! Ctrl-C, and signals that end the process, for a program of its own.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::{INTERRUPT, Signals};

#[cfg(unix)]
use switchy_async::signal::unix::{SignalKind, signal};

/// Sets `flag` each time Ctrl-C is pressed, for as long as the process runs, and gives the
/// terminal back before `SIGTERM` or `SIGHUP` ends it, unless the script takes the signal. Without
/// it (no thread or handler can be had) signals do what they do to any process.
pub fn watch(flag: Arc<AtomicBool>, signals: Signals) {
    let wait = move || {
        let runtime = switchy_async::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        #[cfg(unix)]
        for (number, kind) in [(15, SignalKind::terminate()), (1, SignalKind::hangup())] {
            let mut ending = runtime.block_on(async { signal(kind) })?;
            let signals = signals.clone();
            drop(runtime.spawn(async move {
                while ending.recv().await.is_some() {
                    if !signals.takes(number) {
                        crate::end_prompt(number);
                    }
                }
            }));
        }
        runtime.block_on(async {
            loop {
                switchy_async::signal::ctrl_c().await?;
                if !signals.takes(INTERRUPT) {
                    flag.store(true, Ordering::Relaxed);
                }
            }
        })
    };
    let _ = std::thread::Builder::new()
        .name("bmux-js-interrupt".to_string())
        .spawn(move || -> std::io::Result<()> { wait() });
}
