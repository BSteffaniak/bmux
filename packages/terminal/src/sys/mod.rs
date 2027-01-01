//! Platform implementations of terminal modes and queries.

#[cfg(feature = "simulator")]
pub mod simulated;
#[cfg(unix)]
pub mod unix;
#[cfg(windows)]
pub mod windows;

#[cfg(unix)]
use unix as native;
#[cfg(windows)]
use windows as native;

#[cfg(not(feature = "simulator"))]
pub use native::{
    disable_raw_mode, discard_input, enable_raw_mode, is_raw_mode_enabled, size, window_size,
};
// It asks through the functions here, so a simulated process asks the terminal it was given.
pub use native::supports_keyboard_enhancement;
#[cfg(all(unix, not(feature = "simulator")))]
pub use native::{raw_mode_enabled, write_terminal};

/// Each function for whoever calls it: a simulated process has the terminal the simulation gave
/// it, and what runs the simulation has the real one.
#[cfg(feature = "simulator")]
macro_rules! by_caller {
    ($(fn $name:ident() -> $result:ty;)*) => {$(
        pub fn $name() -> $result {
            if in_run() {
                simulated::$name()
            } else {
                native::$name()
            }
        }
    )*};
}

#[cfg(feature = "simulator")]
by_caller! {
    fn disable_raw_mode() -> std::io::Result<()>;
    fn discard_input() -> std::io::Result<()>;
    fn enable_raw_mode() -> std::io::Result<()>;
    fn is_raw_mode_enabled() -> std::io::Result<bool>;
    fn size() -> std::io::Result<(u16, u16)>;
    fn window_size() -> std::io::Result<crate::terminal::WindowSize>;
}

#[cfg(all(unix, feature = "simulator"))]
by_caller! {
    fn raw_mode_enabled() -> bool;
}

/// Write `bytes` to the terminal itself, as to `/dev/tty`.
#[cfg(all(unix, feature = "simulator"))]
pub fn write_terminal(bytes: &[u8]) -> std::io::Result<()> {
    if in_run() {
        switchy_process::simulator::host::Terminal::open()?.write(bytes)
    } else {
        native::write_terminal(bytes)
    }
}

/// Whether the caller is a simulated process.
#[cfg(feature = "simulator")]
pub fn in_run() -> bool {
    switchy_process::simulator::current().is_some()
}
