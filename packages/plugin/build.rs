//! Records which plugin libraries the loader takes: their target, and the build
//! of the host they are made for.

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=BMUX_BUILD_ID");
    let target = std::env::var("TARGET").unwrap_or_default();
    println!("cargo:rustc-env=BMUX_PLUGIN_TARGET={target}");
    // Set when published builds are compiled.
    let build = std::env::var("BMUX_BUILD_ID")
        .ok()
        .filter(|build| !build.is_empty())
        .unwrap_or_else(|| "dev".to_string());
    assert!(
        build.len() <= 100 && build.bytes().all(|byte| byte.is_ascii_graphic()),
        "BMUX_BUILD_ID must be a short text without spaces"
    );
    let version = std::env::var("CARGO_PKG_VERSION").unwrap_or_default();
    println!("cargo:rustc-env=BMUX_PLUGIN_COMPATIBILITY={version}+{build}");
}
