//! `uniffi-bindgen` built from this workspace's `uniffi`, so generated bindings always
//! match the library's UniFFI version (`apps/android` runs it to write Kotlin bindings).

fn main() {
    uniffi::uniffi_bindgen_main();
}
