//! `LoadLibraryExW` backend.
use std::{
    ffi::{CString, c_void},
    os::windows::ffi::OsStrExt,
    path::Path,
    ptr::NonNull,
};
use windows_sys::Win32::{
    Foundation::{FreeLibrary, GetLastError},
    System::{
        Diagnostics::Debug::{SEM_FAILCRITICALERRORS, SetThreadErrorMode},
        LibraryLoader::{GetProcAddress, LoadLibraryExW},
    },
};

pub(super) const OPEN: &str = "LoadLibraryExW";
pub(super) const LOOKUP: &str = "GetProcAddress";

pub(super) struct Handle(NonNull<c_void>);
// SAFETY: module handles are process-wide and GetProcAddress is thread-safe.
// Drop requires exclusive ownership of this one LoadLibrary reference.
unsafe impl Send for Handle {}
unsafe impl Sync for Handle {}

impl Handle {
    /// # Safety
    /// Runs the library's `DllMain` and initializers.
    pub(super) unsafe fn open(path: &Path) -> Result<Self, String> {
        // UTF-16 straight from the OS string, so any file name Windows accepts
        // (including unpaired surrogates) reaches the loader unchanged.
        let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
        if wide.contains(&0) {
            return Err("path contains a NUL byte".to_owned());
        }
        // LoadLibrary appends ".dll" to a file name without an extension; a
        // trailing dot makes it open the file exactly as named.
        if path.extension().is_none() {
            wide.push(u16::from(b'.'));
        }
        wide.push(0);
        let mut previous = 0;
        // A bad image or missing dependency must come back as an error, not a
        // modal system dialog. The mode is per thread and restored below.
        let quiet = unsafe { SetThreadErrorMode(SEM_FAILCRITICALERRORS, &raw mut previous) } != 0;
        // The path is absolute, so no search order applies to the plugin itself.
        // Flags stay 0: its dependencies resolve exactly as they always have.
        let handle = unsafe { LoadLibraryExW(wide.as_ptr(), std::ptr::null_mut(), 0) };
        // Read before restoring the error mode, which may overwrite it.
        let error = unsafe { GetLastError() };
        if quiet {
            unsafe { SetThreadErrorMode(previous, std::ptr::null_mut()) };
        }
        NonNull::new(handle)
            .map(Self)
            .ok_or_else(|| os_error(error))
    }

    pub(super) fn lookup(&self, name: &str) -> Result<NonNull<c_void>, String> {
        let name = CString::new(name).map_err(|_| "symbol name contains a NUL byte".to_owned())?;
        let address = unsafe { GetProcAddress(self.0.as_ptr(), name.as_ptr().cast()) };
        let error = unsafe { GetLastError() };
        address
            .and_then(|function| NonNull::new(function as *mut c_void))
            .ok_or_else(|| os_error(error))
    }
}

/// The system's text for a `GetLastError` code, with the code itself.
fn os_error(code: u32) -> String {
    std::io::Error::from_raw_os_error(code.cast_signed()).to_string()
}

impl Drop for Handle {
    fn drop(&mut self) {
        // Rejected before adoption: release our open. Adopted artifacts keep
        // their handle in ManuallyDrop, including after execution retirement.
        unsafe { FreeLibrary(self.0.as_ptr()) };
    }
}
