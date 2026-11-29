//! `dlopen` backend (Linux, macOS and other Unix systems).
use std::{
    ffi::{CStr, CString, c_char, c_void},
    os::unix::ffi::OsStrExt,
    path::Path,
    ptr::NonNull,
};

pub(super) const OPEN: &str = "dlopen";
pub(super) const LOOKUP: &str = "dlsym";

// Bind every reference when the library opens. On Linux a shared object may
// link with undefined symbols; binding now turns them into a load error naming
// the symbol instead of a crash on first call. macOS's linker already rejects
// undefined symbols in a cdylib, so lazy binding there cannot fail later, and it
// keeps the binding behavior the loader has always had on macOS.
#[cfg(target_os = "macos")]
const FLAGS: libc::c_int = libc::RTLD_LAZY | libc::RTLD_LOCAL;
#[cfg(not(target_os = "macos"))]
const FLAGS: libc::c_int = libc::RTLD_NOW | libc::RTLD_LOCAL;

pub(super) struct Handle(NonNull<c_void>);
// SAFETY: dlopen handles may move between threads and support concurrent
// lookup. Drop requires exclusive ownership of this one dlopen reference.
unsafe impl Send for Handle {}
unsafe impl Sync for Handle {}

impl Handle {
    /// # Safety
    /// Runs the library's initializers.
    pub(super) unsafe fn open(path: &Path) -> Result<Self, String> {
        let path = CString::new(path.as_os_str().as_bytes())
            .map_err(|_| "path contains a NUL byte".to_owned())?;
        unsafe { Self::open_raw(path.as_ptr()) }
    }

    #[cfg(test)]
    pub(super) fn this() -> Result<Self, String> {
        // SAFETY: the current process is already initialized.
        unsafe { Self::open_raw(std::ptr::null()) }
    }

    unsafe fn open_raw(path: *const c_char) -> Result<Self, String> {
        // dlerror's message is thread-local (glibc, musl, macOS) and dlopen sets
        // it on failure; read it before any other dl* call on this thread.
        let handle = unsafe { libc::dlopen(path, FLAGS) };
        NonNull::new(handle).map(Self).ok_or_else(|| {
            message().unwrap_or_else(|| "the system did not report the error".into())
        })
    }

    pub(super) fn lookup(&self, name: &str) -> Result<NonNull<c_void>, String> {
        let name = CString::new(name).map_err(|_| "symbol name contains a NUL byte".to_owned())?;
        // A null address is not itself an error, so clear any stale message
        // first and treat a null result without one as an unusable export.
        unsafe { libc::dlerror() };
        let address = unsafe { libc::dlsym(self.0.as_ptr(), name.as_ptr()) };
        NonNull::new(address)
            .ok_or_else(|| message().unwrap_or_else(|| "symbol resolves to a null address".into()))
    }
}

/// This thread's pending dl* error, copied before any other dl* call.
fn message() -> Option<String> {
    let error = unsafe { libc::dlerror() };
    // SAFETY: dlerror returns null or a NUL-terminated string valid until the
    // next dl* call on this thread.
    (!error.is_null()).then(|| {
        unsafe { CStr::from_ptr(error) }
            .to_string_lossy()
            .into_owned()
    })
}

impl Drop for Handle {
    fn drop(&mut self) {
        // Rejected before adoption: release our open. Adopted artifacts keep
        // their handle in ManuallyDrop, including after execution retirement.
        unsafe { libc::dlclose(self.0.as_ptr()) };
    }
}
