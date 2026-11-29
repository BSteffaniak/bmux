//! macOS handles for the two exports used by the trusted artifact loader.
use super::{NativePluginDescriptor, abi};
use bmux_plugin_runtime::rt::abi::{INSTALL_SYMBOL, PlugRtInstallV1};
use std::{
    ffi::{CString, c_char, c_void},
    os::unix::ffi::OsStrExt,
    path::Path,
    ptr::NonNull,
};

pub(super) struct Library(NonNull<c_void>);
// SAFETY: dyld handles may move between threads and support concurrent lookup.
// Drop requires exclusive ownership of this dlopen reference.
unsafe impl Send for Library {}
unsafe impl Sync for Library {}

impl Library {
    pub(super) unsafe fn new(path: &Path) -> Result<Self, &'static str> {
        let bytes = path.as_os_str().as_bytes();
        let path = CString::new(bytes.strip_suffix(&[0]).unwrap_or(bytes))
            .map_err(|_| "interior zero element in parameter")?;
        unsafe { Self::open(path.as_ptr()) }
    }

    unsafe fn open(path: *const c_char) -> Result<Self, &'static str> {
        let handle = unsafe { libc::dlopen(path, libc::RTLD_LAZY | libc::RTLD_LOCAL) };
        NonNull::new(handle).map(Self).ok_or_else(|| {
            if unsafe { libc::dlerror() }.is_null() {
                "dlopen failed, but system did not report the error"
            } else {
                "dlopen failed"
            }
        })
    }

    #[cfg(test)]
    pub(super) fn this() -> Self {
        unsafe { Self::open(std::ptr::null()) }.expect("open current process")
    }

    fn lookup(&self, name: &str) -> Result<NonNull<c_void>, &'static str> {
        let name = CString::new(name).expect("fixed ABI symbol");
        unsafe { libc::dlerror() };
        let address = unsafe { libc::dlsym(self.0.as_ptr(), name.as_ptr()) };
        NonNull::new(address).ok_or_else(|| {
            if unsafe { libc::dlerror() }.is_null() {
                "dlsym failed, but system did not report the error"
            } else {
                "dlsym failed"
            }
        })
    }

    pub(super) unsafe fn descriptor(&self) -> Result<*const NativePluginDescriptor, &'static str> {
        let address = self.lookup(abi::ENTRY_SYMBOL)?;
        // SAFETY: load's trusted-ABI contract fixes the signature at this name.
        let entry = unsafe {
            std::mem::transmute::<
                *mut c_void,
                unsafe extern "C" fn() -> *const NativePluginDescriptor,
            >(address.as_ptr())
        };
        Ok(unsafe { entry() })
    }

    pub(super) unsafe fn install_symbol(&self) -> Option<PlugRtInstallV1> {
        let address = self.lookup(INSTALL_SYMBOL).ok()?;
        // SAFETY: same trusted-ABI contract; the caller retains this library.
        Some(unsafe { std::mem::transmute::<*mut c_void, PlugRtInstallV1>(address.as_ptr()) })
    }
}

impl Drop for Library {
    fn drop(&mut self) {
        // Rejected before adoption: release our open. Adopted artifacts keep
        // their handle in ManuallyDrop, including after execution retirement.
        unsafe { libc::dlclose(self.0.as_ptr()) };
    }
}
