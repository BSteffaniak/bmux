//! Intentionally incomplete trusted libraries for the host's failure paths.
#[cfg(not(no_entry))]
#[unsafe(no_mangle)]
pub extern "C" fn bmux_plugin_entry_v2() -> *const u32 {
    if cfg!(null_descriptor) {
        std::ptr::null()
    } else {
        // Aligned, readable fixed header. No descriptor body may be read.
        static HEADER: [u64; 1] = [0];
        HEADER.as_ptr().cast()
    }
}
