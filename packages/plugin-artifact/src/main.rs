#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! `bmux-plugin-artifact`: the plugin packager's view of a built library.
//!
//! ```text
//! bmux-plugin-artifact inspect LIBRARY   # the embedded record; never loads LIBRARY
//! bmux-plugin-artifact observe LIBRARY   # load LIBRARY and ask its descriptor (build time only)
//! ```
//!
//! Both print `{"version", "capabilities", "metadata"}` as JSON. `observe`
//! runs the library's initializers and its metadata operation, in this
//! process (compiled by the same toolchain as the plugin, so it shares the
//! plugin's C library); the packager uses it once per build to evaluate the
//! metadata it compiles into the record. Everything else uses `inspect`.

use std::process::ExitCode;

use bmux_plugin_artifact::{observation_json, observe, read_record};

fn main() -> ExitCode {
    let arguments = std::env::args_os().skip(1).collect::<Vec<_>>();
    let result = match arguments.as_slice() {
        [command, library] if command == "inspect" => inspect(library.as_ref()),
        [command, library] if command == "observe" => load_and_observe(library.as_ref()),
        _ => Err("usage: bmux-plugin-artifact (inspect|observe) LIBRARY".to_owned()),
    };
    match result {
        Ok(json) => {
            println!("{json}");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("bmux-plugin-artifact: {error}");
            ExitCode::FAILURE
        }
    }
}

fn inspect(library: &std::path::Path) -> Result<String, String> {
    let bytes =
        std::fs::read(library).map_err(|error| format!("{}: {error}", library.display()))?;
    let record = read_record(&bytes).map_err(|error| format!("{}: {error}", library.display()))?;
    if !observe::supported_profile(record.abi_version, record.capabilities) {
        return Err(format!(
            "{}: unsupported shared ABI version {} / capabilities {}",
            library.display(),
            record.abi_version,
            record.capabilities
        ));
    }
    observation_json(record.abi_version, record.capabilities, &record.metadata)
        .map_err(|error| format!("{}: {error}", library.display()))
}

fn load_and_observe(library: &std::path::Path) -> Result<String, String> {
    let library = library
        .canonicalize()
        .map_err(|error| format!("{}: {error}", library.display()))?;
    let entry = native::entry(&library)?;
    // SAFETY: `entry` is the SDK's exported `bmux_plugin_entry_v2`, which takes
    // no arguments and returns a pointer to a static descriptor (or null).
    let descriptor = unsafe { entry() };
    // SAFETY: the descriptor follows the SDK's frozen layout; it is validated
    // field by field before any operation is called.
    let observed = unsafe { observe::observe_descriptor(descriptor) }?;
    observation_json(
        observed.abi_version,
        observed.capabilities,
        &observed.metadata,
    )
    .map_err(|error| error.to_string())
}

/// `bmux_plugin_entry_v2`, as the SDK exports it.
type Entry = unsafe extern "C" fn() -> *const std::ffi::c_void;

const ENTRY_SYMBOL: &[u8] = b"bmux_plugin_entry_v2\0";

#[cfg(unix)]
mod native {
    use std::ffi::{CStr, CString, c_char, c_int, c_void};
    use std::os::unix::ffi::OsStrExt;

    use super::{ENTRY_SYMBOL, Entry};

    const RTLD_NOW: c_int = 2;

    unsafe extern "C" {
        fn dlopen(filename: *const c_char, flags: c_int) -> *mut c_void;
        fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
        fn dlerror() -> *const c_char;
    }

    fn last_error() -> String {
        // SAFETY: dlerror returns null or a NUL-terminated message.
        let message = unsafe { dlerror() };
        if message.is_null() {
            "unknown dynamic loader error".to_owned()
        } else {
            // SAFETY: non-null dlerror results are NUL-terminated strings.
            unsafe { CStr::from_ptr(message) }
                .to_string_lossy()
                .into_owned()
        }
    }

    /// Load `library` (kept loaded until exit) and find its entry symbol.
    pub fn entry(library: &std::path::Path) -> Result<Entry, String> {
        let path = CString::new(library.as_os_str().as_bytes())
            .map_err(|_| format!("{}: path contains NUL", library.display()))?;
        // SAFETY: loading the trusted library the packager just built.
        let handle = unsafe { dlopen(path.as_ptr(), RTLD_NOW) };
        if handle.is_null() {
            return Err(format!(
                "cannot load {}: {}",
                library.display(),
                last_error()
            ));
        }
        // SAFETY: the symbol name is NUL-terminated.
        let symbol = unsafe { dlsym(handle, ENTRY_SYMBOL.as_ptr().cast()) };
        if symbol.is_null() {
            return Err(format!(
                "{} exports no bmux_plugin_entry_v2: {}",
                library.display(),
                last_error()
            ));
        }
        // SAFETY: the exported symbol has the SDK's `Entry` signature.
        Ok(unsafe { std::mem::transmute::<*mut c_void, Entry>(symbol) })
    }
}

#[cfg(windows)]
mod native {
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt;

    use super::{ENTRY_SYMBOL, Entry};

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn LoadLibraryW(name: *const u16) -> *mut c_void;
        fn GetProcAddress(module: *mut c_void, name: *const u8) -> *mut c_void;
    }

    /// Load `library` (kept loaded until exit) and find its entry symbol.
    pub fn entry(library: &std::path::Path) -> Result<Entry, String> {
        let wide = library
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect::<Vec<u16>>();
        // SAFETY: loading the trusted library the packager just built.
        let module = unsafe { LoadLibraryW(wide.as_ptr()) };
        if module.is_null() {
            return Err(format!(
                "cannot load {}: {}",
                library.display(),
                std::io::Error::last_os_error()
            ));
        }
        // SAFETY: the symbol name is NUL-terminated.
        let symbol = unsafe { GetProcAddress(module, ENTRY_SYMBOL.as_ptr()) };
        if symbol.is_null() {
            return Err(format!(
                "{} exports no bmux_plugin_entry_v2",
                library.display()
            ));
        }
        // SAFETY: the exported symbol has the SDK's `Entry` signature.
        Ok(unsafe { std::mem::transmute::<*mut c_void, Entry>(symbol) })
    }
}
