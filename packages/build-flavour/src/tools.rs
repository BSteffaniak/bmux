//! The external tools a flavour needs: rustc's own description, `llvm-profdata` of the same
//! LLVM, valgrind and a strip tool.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// What `rustc -vV` says about the compiler.
#[derive(Debug, Clone, Default)]
pub struct Rustc {
    /// The compiler command (`$RUSTC` or `rustc`).
    pub command: String,
    /// `release:`, for example `1.99.1`.
    pub release: String,
    /// `host:`, for example `x86_64-unknown-linux-gnu`.
    pub host: String,
    /// `LLVM version:`, for example `23.1.1`.
    pub llvm: String,
    /// `rustc --print sysroot`.
    pub sysroot: PathBuf,
}

/// Runs `command args` and returns its stdout when it succeeds.
fn output(command: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new(command)
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// The value after `key` on the line that starts with it.
fn field<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    text.lines()
        .find_map(|line| line.trim().strip_prefix(key))
        .map(str::trim)
}

/// The compiler cargo will use.
///
/// # Errors
///
/// * The compiler does not run or does not describe itself.
pub fn rustc() -> Result<Rustc, String> {
    let command = std::env::var("RUSTC").unwrap_or_else(|_| "rustc".to_string());
    let path = PathBuf::from(&command);
    let text = output(&path, &["-vV"]).ok_or_else(|| format!("`{command} -vV` failed"))?;
    let sysroot = output(&path, &["--print", "sysroot"])
        .map(|s| PathBuf::from(s.trim()))
        .unwrap_or_default();
    Ok(Rustc {
        release: field(&text, "release:").unwrap_or_default().to_string(),
        host: field(&text, "host:").unwrap_or_default().to_string(),
        llvm: field(&text, "LLVM version:")
            .unwrap_or_default()
            .to_string(),
        sysroot,
        command,
    })
}

/// The LLVM version a tool's `--version` prints (`LLVM version 23.1.1`).
#[must_use]
pub fn llvm_version(text: &str) -> Option<&str> {
    text.lines().find_map(|line| {
        let (_, rest) = line.split_once("LLVM version")?;
        rest.trim_start_matches(':').split_whitespace().next()
    })
}

/// The major version of an LLVM version string.
fn major(version: &str) -> &str {
    version.split('.').next().unwrap_or(version)
}

/// A tool from the toolchain's own `llvm-tools` component, if it is installed.
fn sysroot_tool(rustc: &Rustc, name: &str) -> Option<PathBuf> {
    let path = rustc
        .sysroot
        .join("lib/rustlib")
        .join(&rustc.host)
        .join("bin")
        .join(name);
    path.is_file().then_some(path)
}

/// `llvm-profdata` of the compiler's LLVM.
///
/// The first of `explicit` (`$LLVM_PROFDATA`), the toolchain's `llvm-tools` component, or
/// `PATH`. Its LLVM major version must be the
/// compiler's (a profile written by another major version is refused or misread).
///
/// # Errors
///
/// * None is found, or the one found belongs to another LLVM.
pub fn profdata(rustc: &Rustc, explicit: Option<&Path>) -> Result<(PathBuf, String), String> {
    let candidate = explicit
        .map(Path::to_path_buf)
        .or_else(|| sysroot_tool(rustc, "llvm-profdata"))
        .unwrap_or_else(|| PathBuf::from("llvm-profdata"));
    let text = output(&candidate, &["--version"]).ok_or_else(|| {
        format!(
            "llvm-profdata not found ({}; install rustup's llvm-tools component or set \
             LLVM_PROFDATA)",
            candidate.display()
        )
    })?;
    let version = llvm_version(&text).unwrap_or_default().to_string();
    if rustc.llvm.is_empty() || major(&version) != major(&rustc.llvm) {
        return Err(format!(
            "{} is LLVM {version:?} but rustc {} uses LLVM {:?}",
            candidate.display(),
            rustc.release,
            rustc.llvm
        ));
    }
    Ok((candidate, version))
}

/// The number of functions with counts in an indexed profile (`llvm-profdata show`).
///
/// # Errors
///
/// * `llvm-profdata show` fails or prints no total.
pub fn profile_functions(profdata: &Path, profile: &Path) -> Result<u64, String> {
    let profile = profile.to_string_lossy();
    let text = output(profdata, &["show", &profile])
        .ok_or_else(|| format!("`llvm-profdata show {profile}` failed"))?;
    field(&text, "Total functions:")
        .and_then(|n| n.parse().ok())
        .ok_or_else(|| format!("`llvm-profdata show {profile}` printed no function total"))
}

/// valgrind: `$BMUX_FLAVOUR_VALGRIND`, `$BMUX_BENCH_VALGRIND` or `PATH`.
///
/// # Errors
///
/// * It does not run.
pub fn valgrind() -> Result<PathBuf, String> {
    let candidate = std::env::var_os("BMUX_FLAVOUR_VALGRIND")
        .or_else(|| std::env::var_os("BMUX_BENCH_VALGRIND"))
        .map_or_else(|| PathBuf::from("valgrind"), PathBuf::from);
    output(&candidate, &["--version"])
        .map(|_| candidate.clone())
        .ok_or_else(|| {
            format!(
                "valgrind not found ({}; set BMUX_FLAVOUR_VALGRIND)",
                candidate.display()
            )
        })
}

/// Strips every symbol from `exe` in place, as `strip = "symbols"` would have: the toolchain's
/// `llvm-strip`, or `llvm-strip` or `strip` from `PATH`.
///
/// # Errors
///
/// * No strip tool runs, or it fails.
pub fn strip(rustc: &Rustc, exe: &Path) -> Result<(), String> {
    let tool = sysroot_tool(rustc, "llvm-strip")
        .into_iter()
        .chain([PathBuf::from("llvm-strip"), PathBuf::from("strip")])
        .find(|tool| output(tool, &["--version"]).is_some())
        .ok_or("no llvm-strip or strip")?;
    let status = Command::new(&tool)
        .arg("--strip-all")
        .arg(exe)
        .status()
        .map_err(|e| format!("{}: {e}", tool.display()))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("{} --strip-all failed: {status}", tool.display()))
    }
}

#[cfg(test)]
mod tests {
    use super::{field, llvm_version, major};

    #[test]
    fn reads_versions() {
        let rustc = "rustc 1.99.1 (58cf8f9c3 2026-10-13)\nbinary: rustc\nhost: \
                     x86_64-unknown-linux-gnu\nrelease: 1.99.1\nLLVM version: 23.1.1\n";
        assert_eq!(field(rustc, "LLVM version:"), Some("23.1.1"));
        assert_eq!(llvm_version(rustc), Some("23.1.1"));
        let profdata = "LLVM (http://llvm.org/):\n  LLVM version 23.1.5-rust-1.100.1-stable\n  \
                        Optimized build.\n";
        assert_eq!(llvm_version(profdata), Some("23.1.5-rust-1.100.1-stable"));
        assert_eq!(major("23.1.5-rust-1.100.1-stable"), "23");
    }
}
