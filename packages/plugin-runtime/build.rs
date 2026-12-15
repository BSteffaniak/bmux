//! Record the compiler identity that the plug-rt build fingerprint covers.
//!
//! Two images may pass Rust `Waker`s to each other directly only when they were
//! built by the same compiler for the same target with unwinding panics. The
//! fingerprint is derived from exactly those inputs; anything else must use the
//! `extern "C"` waker shim.
use std::process::Command;

fn main() {
    println!("cargo::rustc-check-cfg=cfg(bmux_plugin_dylib)");
    // QUIC runs in this image only with the `quic` feature outside a dynamic
    // plugin; a dynamic plugin reaches its host's QUIC through the table.
    println!("cargo::rustc-check-cfg=cfg(bmux_quic_local)");
    if std::env::var_os("CARGO_FEATURE_QUIC").is_some()
        && std::env::var_os("CARGO_CFG_BMUX_PLUGIN_DYLIB").is_none()
    {
        println!("cargo::rustc-cfg=bmux_quic_local");
    }
    // A dynamic plugin whose image runs `switchy_async` on its own Tokio
    // backend: one built with the `dylib-tokio` feature, and every Windows
    // one, whose named pipes and signals need Tokio's (switchy_async's native
    // Windows driver lacks the security-attribute and handle APIs plug-rt
    // and bmux_ipc use). Only plug-rt's own API then runs on the host's
    // runtime.
    println!("cargo::rustc-check-cfg=cfg(bmux_plugin_own_tokio)");
    if std::env::var_os("CARGO_CFG_BMUX_PLUGIN_DYLIB").is_some()
        && (std::env::var_os("CARGO_FEATURE_DYLIB_TOKIO").is_some()
            || std::env::var_os("CARGO_CFG_WINDOWS").is_some())
    {
        println!("cargo::rustc-cfg=bmux_plugin_own_tokio");
    }
    println!("cargo::rerun-if-env-changed=RUSTC");
    let rustc = std::env::var("RUSTC").unwrap_or_else(|_| "rustc".into());
    let version = Command::new(&rustc)
        .arg("-vV")
        .output()
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| String::from_utf8(output.stdout).ok())
        .unwrap_or_default();
    // Release and commit identify the compiler; host/LLVM lines are covered by
    // the target triple and the compiler identity respectively.
    let identity: Vec<&str> = version
        .lines()
        .filter(|line| line.starts_with("release:") || line.starts_with("commit-hash:"))
        .collect();
    let identity = if identity.is_empty() {
        // An unidentifiable compiler can never claim layout compatibility.
        format!("unknown-rustc-{}", std::process::id())
    } else {
        identity.join(";")
    };
    let target = std::env::var("TARGET").unwrap_or_default();
    println!("cargo::rustc-env=BMUX_PLUG_RT_COMPILER={identity};target={target}");
}
