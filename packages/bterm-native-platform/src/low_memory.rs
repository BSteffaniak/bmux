//! What macOS does with this process when the machine runs out of memory and swap.
//!
//! `NSApplication` signs up every application that runs from a bundle to be suspended then.
//! Nothing in the process runs from there on, so it cannot notice, and it may stay so after memory
//! is free again: the window is frozen until something resumes the process. A terminal is also what they would stop the
//! program that took the memory with.

/// Do not suspend this process when memory runs out. Call this once the application has
/// launched: `NSApplication` overwrites what was chosen before it.
///
/// # Errors
/// The system refused.
pub(crate) fn keep_running() -> std::io::Result<()> {
    choose(PROC_SETPC_NONE)
}

// From libproc.h; the libc crate has neither.
const PROC_SETPC_NONE: libc::c_int = 0;
unsafe extern "C" {
    fn proc_setpcontrol(control: libc::c_int) -> libc::c_int;
}

fn choose(control: libc::c_int) -> std::io::Result<()> {
    // SAFETY: it takes a number and changes only how the kernel treats this process.
    match unsafe { proc_setpcontrol(control) } {
        0 => Ok(()),
        _ => Err(std::io::Error::last_os_error()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PROC_SETPC_SUSPEND: libc::c_int = 2;
    /// What the kernel is to do with the process: throttle, suspend or end it.
    const PROC_FLAG_PC_MASK: u32 = 0x600;
    const PROC_FLAG_PC_SUSP: u32 = 0x400;

    fn chosen() -> u32 {
        let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::zeroed();
        let size = libc::c_int::try_from(size_of::<libc::proc_bsdinfo>()).unwrap();
        // SAFETY: the kernel fills at most `size` bytes of a writable local, for which zeroes
        // are a valid value.
        let (info, filled) = unsafe {
            let filled = libc::proc_pidinfo(
                libc::getpid(),
                libc::PROC_PIDTBSDINFO,
                0,
                info.as_mut_ptr().cast(),
                size,
            );
            (info.assume_init(), filled)
        };
        assert_eq!(filled, size);
        info.pbi_flags & PROC_FLAG_PC_MASK
    }

    #[test]
    fn a_process_signed_up_to_be_suspended_is_no_longer() {
        choose(PROC_SETPC_SUSPEND).unwrap();
        assert_eq!(chosen(), PROC_FLAG_PC_SUSP);
        keep_running().unwrap();
        assert_eq!(chosen(), 0);
    }
}
