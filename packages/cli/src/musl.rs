//! C library functions that dependencies link but musl lacks.

use std::ffi::{c_char, c_int, c_uint};

/// Linux's `renameat2`, which musl has no function for (as of 1.2.5) although the
/// `libc` crate declares one.
///
/// # Safety
///
/// As for the system call: both paths must be NUL-terminated strings.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn renameat2(
    old_directory: c_int,
    old_path: *const c_char,
    new_directory: c_int,
    new_path: *const c_char,
    flags: c_uint,
) -> c_int {
    // SAFETY: the caller's arguments, unchanged; `syscall` sets errno as the C
    // function would.
    let result = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            old_directory,
            old_path,
            new_directory,
            new_path,
            flags,
        )
    };
    // Zero, or -1 with errno set.
    if result == 0 { 0 } else { -1 }
}
