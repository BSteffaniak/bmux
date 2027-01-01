//! The terminal of a simulated process.

use std::io;

use switchy_process::simulator::host::Terminal;
use switchy_thread::sync::atomic::{AtomicBool, Ordering};

/// Whether the process put its terminal into raw mode.
#[derive(Default)]
struct RawMode(AtomicBool);

pub fn enable_raw_mode() -> io::Result<()> {
    set_raw_mode(true)
}

pub fn disable_raw_mode() -> io::Result<()> {
    set_raw_mode(false)
}

/// Does nothing: no simulated program reads the terminal after this one.
// The same signature as the real implementations, which can fail.
#[allow(clippy::unnecessary_wraps)]
pub const fn discard_input() -> io::Result<()> {
    Ok(())
}

fn set_raw_mode(raw: bool) -> io::Result<()> {
    if raw_mode_enabled() != raw {
        Terminal::open()?.set_raw(raw)?;
        switchy_simulation::process::state::<RawMode>()
            .0
            .store(raw, Ordering::SeqCst);
    }
    Ok(())
}

// The same signature as the Windows implementation, which can fail.
#[allow(clippy::unnecessary_wraps)]
pub fn is_raw_mode_enabled() -> io::Result<bool> {
    Ok(raw_mode_enabled())
}

pub fn raw_mode_enabled() -> bool {
    switchy_simulation::process::state::<RawMode>()
        .0
        .load(Ordering::SeqCst)
}

pub fn window_size() -> io::Result<crate::terminal::WindowSize> {
    let size = Terminal::open()?.size()?;
    Ok(crate::terminal::WindowSize {
        rows: size.rows,
        columns: size.cols,
        width: 0,
        height: 0,
    })
}

pub fn size() -> io::Result<(u16, u16)> {
    let size = window_size()?;
    Ok((size.columns, size.rows))
}
