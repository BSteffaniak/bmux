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

/// Write `bytes` to the terminal itself, as to `/dev/tty`.
#[cfg(unix)]
pub fn write_terminal(bytes: &[u8]) -> io::Result<()> {
    Terminal::open()?.write(bytes)
}

#[cfg(unix)]
pub fn supports_keyboard_enhancement() -> io::Result<bool> {
    crate::event::reader::query_keyboard_enhancement()
}

/// What a terminal answers is not read on a Windows host.
#[cfg(windows)]
// The same signature as the Unix implementation, which can fail.
#[allow(clippy::unnecessary_wraps)]
pub const fn supports_keyboard_enhancement() -> io::Result<bool> {
    Ok(false)
}
