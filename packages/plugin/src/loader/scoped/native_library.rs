//! Owned handles for the two exports the trusted artifact loader resolves.
//!
//! The loader opens exactly the file it was given, resolves the fixed BMUX
//! entry points, and keeps the image mapped for as long as the handle lives.
//! Registry policy, discovery and ABI negotiation belong to the callers. Each
//! operating system's open/lookup/close calls live in one backend module.
use super::{NativePluginDescriptor, abi};
use bmux_plugin_runtime::rt::abi::{INSTALL_SYMBOL, PlugRtInstallV1};
use std::{
    ffi::c_void,
    path::{Path, PathBuf},
    ptr::NonNull,
};

#[cfg(unix)]
#[path = "native_library/unix.rs"]
mod os;
#[cfg(windows)]
#[path = "native_library/windows.rs"]
mod os;

pub(super) struct Library {
    handle: os::Handle,
    // Named in lookup failures, so a missing export says which artifact lacked it.
    path: PathBuf,
}

impl Library {
    /// Open exactly `path`.
    ///
    /// The path is made absolute first, so neither the dynamic linker's search
    /// path (a bare `plugin.so`) nor Windows' DLL search order can substitute
    /// another library of the same name.
    ///
    /// # Safety
    /// Opening runs the library's initializers: it must be trusted native code.
    pub(super) unsafe fn new(path: &Path) -> Result<Self, String> {
        let path = exact_path(path)?;
        let handle = unsafe { os::Handle::open(&path) }
            .map_err(|detail| format!("{} failed for {}: {detail}", os::OPEN, path.display()))?;
        Ok(Self { handle, path })
    }

    /// This process's own image, for tests that adopt in-process descriptors.
    #[cfg(all(test, unix))]
    pub(super) fn this() -> Self {
        Self {
            handle: os::Handle::this().expect("open current process"),
            path: PathBuf::new(),
        }
    }

    fn lookup(&self, name: &str) -> Result<NonNull<c_void>, String> {
        self.handle.lookup(name).map_err(|detail| {
            format!(
                "{} failed for {name} in {}: {detail}",
                os::LOOKUP,
                self.path.display()
            )
        })
    }

    pub(super) unsafe fn descriptor(&self) -> Result<*const NativePluginDescriptor, String> {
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

/// The absolute path the OS opens, rejecting what no file name can contain.
fn exact_path(path: &Path) -> Result<PathBuf, String> {
    if path.as_os_str().is_empty() {
        return Err("native library path is empty".to_owned());
    }
    if path.as_os_str().as_encoded_bytes().contains(&0) {
        return Err(format!(
            "native library path contains a NUL byte: {}",
            path.display()
        ));
    }
    std::path::absolute(path).map_err(|error| {
        format!(
            "cannot resolve native library path {}: {error}",
            path.display()
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bare_file_names_resolve_against_the_working_directory_not_a_search_path() {
        let name = format!("libbmux-exact-path{}", std::env::consts::DLL_SUFFIX);
        let resolved = exact_path(Path::new(&name)).unwrap();
        assert!(resolved.is_absolute());
        assert_eq!(resolved, std::env::current_dir().unwrap().join(&name));
        let nested = exact_path(Path::new("plugins/ünïcödé/plugin")).unwrap();
        assert!(nested.is_absolute());
        assert!(nested.ends_with("plugins/ünïcödé/plugin"));
    }

    #[test]
    fn unusable_paths_are_refused_before_the_os_is_asked() {
        assert_eq!(
            exact_path(Path::new("")).unwrap_err(),
            "native library path is empty"
        );
        assert!(
            exact_path(Path::new("interior\0nul"))
                .unwrap_err()
                .starts_with("native library path contains a NUL byte")
        );
        let Err(error) = (unsafe { Library::new(Path::new("trailing\0")) }) else {
            panic!("NUL path opened")
        };
        assert!(error.starts_with("native library path contains a NUL byte"));
    }

    #[test]
    fn missing_and_wrong_artifacts_name_the_path_and_the_os_reason() {
        let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let directory = root.path().join("plügïn-日本");
        std::fs::create_dir(&directory).unwrap();
        let absent = directory.join(format!("absent{}", std::env::consts::DLL_SUFFIX));
        let Err(error) = (unsafe { Library::new(&absent) }) else {
            panic!("absent library opened")
        };
        let prefix = format!("{} failed for {}: ", os::OPEN, absent.display());
        assert!(error.starts_with(&prefix), "{error}");
        assert!(error.len() > prefix.len(), "{error}");

        let wrong = directory.join(format!("wrong{}", std::env::consts::DLL_SUFFIX));
        std::fs::write(&wrong, b"not an executable image").unwrap();
        let Err(error) = (unsafe { Library::new(&wrong) }) else {
            panic!("text file opened as a library")
        };
        let prefix = format!("{} failed for {}: ", os::OPEN, wrong.display());
        assert!(error.starts_with(&prefix), "{error}");
        assert!(error.len() > prefix.len(), "{error}");

        // A directory is not an artifact either.
        let Err(error) = (unsafe { Library::new(&directory) }) else {
            panic!("directory opened as a library")
        };
        assert!(error.starts_with(os::OPEN), "{error}");
    }

    #[cfg(unix)]
    #[test]
    fn missing_exports_name_the_symbol_and_repeated_opens_share_one_image() {
        let first = Library::this();
        let second = Library::this();
        let error = first.lookup("bmux_no_such_export_v0").unwrap_err();
        assert!(
            error.starts_with(&format!("{} failed for bmux_no_such_export_v0", os::LOOKUP)),
            "{error}"
        );
        // A real export resolves to the same address through either handle,
        // and dropping one handle leaves the other usable.
        let address = first.lookup("malloc").unwrap();
        drop(first);
        assert_eq!(second.lookup("malloc").unwrap(), address);
    }
}
