#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Release build flavours of one cargo executable, chosen at build time:
//!
//! * [`Flavour::Speed`] (the default): profile-guided optimization. An instrumented build, a
//!   training run, `llvm-profdata merge`, then a build that uses the profile, with the
//!   profile's hot and cold code kept in their own sections (`-z keep-text-section-prefix`).
//! * [`Flavour::Lean`]: hot-code ordering for a smaller resident executable. A build with
//!   symbols, a training run under callgrind, then a relink of just the final target with the
//!   executed functions first (`lld --symbol-ordering-file`), and the symbols stripped.
//! * [`Flavour::Plain`]: an ordinary build, and the fallback.
//!
//! Every missing or failed piece (no `llvm-profdata` of rustc's LLVM, no valgrind, a linker
//! other than lld, failed training, an empty profile, a profile the build did not apply)
//! falls back to a plain build with a warning, or fails the build with
//! [`Options::strict`]. A build never ships a binary whose flavour it did not check.
//!
//! The flavour is passed to every compilation in an environment variable
//! ([`Options::label_env`]) for the program to report (`option_env!`): `speed`, `lean`,
//! `plain`, or `plain (fallback from speed: <reason>)`.
//!
//! Both builds of a flavour see the same cargo arguments, cargo profile and environment;
//! only `RUSTFLAGS` differ, and those do not change symbol hashes. A `CARGO_PROFILE_*`
//! override between the two builds would: then no function finds its profile. Builds go to
//! `<target>/flavour/{gen,use,lean}`; a plain build uses the regular target directory.

pub mod elf;
pub mod hot;
pub mod tools;

use std::fmt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
// simulation-safe: a build tool's stage timings; nothing here runs under a simulation.
use std::time::Instant;

/// A release build flavour.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
pub enum Flavour {
    /// Profile-guided optimization.
    #[default]
    Speed,
    /// Hot-code ordering.
    Lean,
    /// An ordinary build.
    Plain,
}

impl Flavour {
    /// Its name: `speed`, `lean` or `plain`.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Speed => "speed",
            Self::Lean => "lean",
            Self::Plain => "plain",
        }
    }

    /// The flavour called `name`.
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "speed" => Some(Self::Speed),
            "lean" => Some(Self::Lean),
            "plain" => Some(Self::Plain),
            _ => None,
        }
    }
}

impl fmt::Display for Flavour {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// What to build and how.
#[derive(Debug, Clone)]
pub struct Options {
    /// The flavour asked for.
    pub flavour: Flavour,
    /// Cargo arguments building exactly one executable, starting with the subcommand
    /// (`build ...`, or `test ... --test NAME`, to which `--no-run` is added).
    pub cargo_args: Vec<String>,
    /// Training commands, each run with `sh -c` and `$BIN` set to the executable under
    /// training. One that fails is reported and skipped; all failing is a fallback.
    pub train: Vec<String>,
    /// Fail instead of falling back to `plain`.
    pub strict: bool,
    /// An existing indexed profile for `speed` instead of training one. One that cannot be read
    /// falls back, and so does a stale or foreign one the build does not apply, where the
    /// executable tells ([`check_speed`]).
    pub profile: Option<PathBuf>,
    /// The environment variable carrying the flavour's label into the build.
    pub label_env: String,
    /// The `llvm-profdata` to use (`$LLVM_PROFDATA`) before the toolchain's own and `PATH`'s.
    pub profdata: Option<PathBuf>,
    /// Keep the symbol table of a `lean` build (it is stripped by default).
    pub keep_symbols: bool,
    /// The directory cargo runs in.
    pub dir: PathBuf,
    /// The flavour builds' base directory (default: `$CARGO_TARGET_DIR` or `<dir>/target`,
    /// then `flavour/`).
    pub target_dir: Option<PathBuf>,
    /// The plain build's target directory (default: cargo's own).
    pub plain_target_dir: Option<PathBuf>,
}

impl Options {
    /// Options for `cargo_args` run in the current directory, with the defaults: `speed`,
    /// no training, not strict, the label in `BMUX_BUILD_FLAVOUR`.
    #[must_use]
    pub fn new(cargo_args: Vec<String>) -> Self {
        Self {
            flavour: Flavour::Speed,
            cargo_args,
            train: Vec::new(),
            strict: false,
            profile: None,
            label_env: "BMUX_BUILD_FLAVOUR".to_string(),
            profdata: None,
            keep_symbols: false,
            dir: PathBuf::from("."),
            target_dir: None,
            plain_target_dir: None,
        }
    }

    fn base(&self) -> PathBuf {
        let target = self.target_dir.clone().unwrap_or_else(|| {
            std::env::var_os("CARGO_TARGET_DIR")
                .map_or_else(|| self.dir.join("target"), PathBuf::from)
                .join("flavour")
        });
        if target.is_absolute() {
            target
        } else {
            std::env::current_dir().unwrap_or_default().join(target)
        }
    }
}

/// A finished build.
#[derive(Debug, Clone)]
pub struct Outcome {
    /// The flavour it is.
    pub flavour: Flavour,
    /// The label the build was given.
    pub label: String,
    /// Why it fell back to `plain`, if it did.
    pub fallback: Option<String>,
    /// The executable.
    pub executable: PathBuf,
    /// What the check found (hot text size, ordered functions).
    pub check: String,
}

/// A profile for a later build (`bmux-flavour profile`, for CI pipelines whose own step
/// builds the release).
#[derive(Debug, Clone)]
pub struct Profile {
    /// The merged indexed profile.
    pub path: PathBuf,
    /// Functions it has counts for.
    pub functions: u64,
    /// The extra rustc flags that use it.
    pub rustflags: Vec<String>,
}

/// A build that could not be made.
#[derive(Debug)]
pub enum Error {
    /// The flavour did not apply and [`Options::strict`] is set.
    NotApplied {
        /// The flavour asked for.
        flavour: Flavour,
        /// Why.
        reason: String,
    },
    /// The plain build itself failed.
    Build(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotApplied { flavour, reason } => {
                write!(f, "the {flavour} flavour did not apply: {reason}")
            }
            Self::Build(reason) => write!(f, "build failed: {reason}"),
        }
    }
}

impl std::error::Error for Error {}

/// Where progress and warnings go.
pub type Log<'a> = &'a mut dyn FnMut(&str);

/// Builds the flavour `options` ask for, falling back to `plain` with a warning (or failing
/// with [`Options::strict`]) when it cannot be made or checked.
///
/// # Errors
///
/// * [`Error::NotApplied`] when the flavour did not apply and the build is strict.
/// * [`Error::Build`] when the plain build fails.
pub fn build(options: &Options, log: Log<'_>) -> Result<Outcome, Error> {
    let attempt = match options.flavour {
        Flavour::Plain => return plain(options, None, log),
        Flavour::Speed => speed(options, log),
        Flavour::Lean => lean(options, log),
    };
    match attempt {
        Ok(outcome) => Ok(outcome),
        Err(reason) => fall_back(options, &reason, log),
    }
}

/// Trains a `speed` profile without making the final build.
///
/// It makes the instrumented build, runs the training and merges. The caller's own release build then passes
/// [`Profile::rustflags`] with the same cargo arguments and checks the result with
/// [`check_speed`].
///
/// # Errors
///
/// * [`Error::NotApplied`] when no usable profile came out of it.
pub fn profile(options: &Options, log: Log<'_>) -> Result<Profile, Error> {
    train_profile(options, log).map_err(|reason| Error::NotApplied {
        flavour: Flavour::Speed,
        reason,
    })
}

fn fall_back(options: &Options, reason: &str, log: Log<'_>) -> Result<Outcome, Error> {
    if options.strict {
        return Err(Error::NotApplied {
            flavour: options.flavour,
            reason: reason.to_string(),
        });
    }
    log(&format!(
        "warning: the {} flavour did not apply ({reason}); building plain instead",
        options.flavour
    ));
    plain(options, Some(reason), log)
}

/// The first line of a reason, short enough for a version string.
fn short(reason: &str) -> String {
    let line = reason.lines().next().unwrap_or_default();
    let mut out: String = line.chars().take(120).collect();
    if out.len() < line.len() {
        out.push('…');
    }
    out
}

fn plain(options: &Options, fallback: Option<&str>, log: Log<'_>) -> Result<Outcome, Error> {
    let label = fallback.map_or_else(
        || "plain".to_string(),
        |reason| {
            format!(
                "plain (fallback from {}: {})",
                options.flavour,
                short(reason)
            )
        },
    );
    let started = Instant::now();
    let executable = cargo(
        options,
        options.plain_target_dir.as_deref(),
        None,
        &label,
        &[],
    )
    .map_err(Error::Build)?;
    log(&format!(
        "plain build: {} s, {}",
        started.elapsed().as_secs(),
        executable.display()
    ));
    Ok(Outcome {
        flavour: Flavour::Plain,
        label,
        fallback: fallback.map(str::to_string),
        executable,
        check: String::new(),
    })
}

/// The flags that build with `profile`.
fn use_flags(profile: &Path) -> Vec<String> {
    let mut flags = vec![format!("-Cprofile-use={}", profile.display())];
    if cfg!(target_os = "linux") {
        flags.push("-Clink-arg=-Wl,-z,keep-text-section-prefix".to_string());
    }
    flags
}

/// The raw profiles (`*.profraw`) in `dir`, which need not exist.
fn raw_profiles(dir: &Path) -> Result<Vec<PathBuf>, String> {
    let failed = |e: std::io::Error| format!("{}: {e}", dir.display());
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(failed(e)),
    };
    let mut profiles = Vec::new();
    for entry in entries {
        let path = entry.map_err(failed)?.path();
        if path.extension().is_some_and(|x| x == "profraw") {
            profiles.push(path);
        }
    }
    Ok(profiles)
}

fn train_profile(options: &Options, log: Log<'_>) -> Result<Profile, String> {
    let rustc = tools::rustc()?;
    let (profdata, version) = tools::profdata(&rustc, options.profdata.as_deref())?;
    log(&format!(
        "llvm-profdata {} (LLVM {version}) for rustc {} (LLVM {})",
        profdata.display(),
        rustc.release,
        rustc.llvm
    ));
    let base = options.base();
    let raw = base.join("raw");
    let _ = std::fs::remove_dir_all(&raw);
    let started = Instant::now();
    let gen_flags = [format!("-Cprofile-generate={}", raw.display())];
    let instrumented = cargo(
        options,
        Some(&base.join("gen")),
        Some(&gen_flags),
        Flavour::Speed.name(),
        &[],
    )
    .map_err(|e| format!("the instrumented build failed: {e}"))?;
    log(&format!(
        "instrumented build: {} s, {}",
        started.elapsed().as_secs(),
        instrumented.display()
    ));
    // Cargo passes the flags to build scripts and proc macros too (no `--target`), and each
    // that ran in the build wrote a profile: only the training's profiles count.
    for profile in raw_profiles(&raw)? {
        std::fs::remove_file(&profile).map_err(|e| format!("{}: {e}", profile.display()))?;
    }
    let started = Instant::now();
    train(options, &instrumented, log)?;
    let raws = raw_profiles(&raw)?;
    if raws.is_empty() {
        return Err("training wrote no raw profile (did every process exit normally?)".to_string());
    }
    let merged = base.join("speed.profdata");
    let status = Command::new(&profdata)
        .arg("merge")
        .arg("-o")
        .arg(&merged)
        .args(&raws)
        .status()
        .map_err(|e| format!("{}: {e}", profdata.display()))?;
    if !status.success() {
        return Err(format!("llvm-profdata merge failed: {status}"));
    }
    let functions = tools::profile_functions(&profdata, &merged)?;
    if functions == 0 {
        return Err("the merged profile has no functions".to_string());
    }
    log(&format!(
        "training and merge: {} s, {} raw profiles, {functions} functions, {}",
        started.elapsed().as_secs(),
        raws.len(),
        merged.display()
    ));
    Ok(Profile {
        rustflags: use_flags(&merged),
        path: merged,
        functions,
    })
}

/// How an indexed profile (`llvm-profdata merge`) starts: a number that is written in little endian
/// on every system.
const PROFILE_MAGIC: [u8; 8] = *b"\xfflprofi\x81";

/// Checks that rustc can read a given profile. It only warns about one it cannot, and builds
/// without it, which the finished executable does not show on every system ([`check_speed`]).
/// What follows the start of the file is checked where there is an `llvm-profdata` to read it.
fn readable_profile(options: &Options, path: &Path) -> Result<(), String> {
    use std::io::Read as _;
    let mut start = Vec::new();
    std::fs::File::open(path)
        .and_then(|file| file.take(8).read_to_end(&mut start))
        .map_err(|e| format!("{}: {e}", path.display()))?;
    if start != PROFILE_MAGIC {
        return Err(format!("not an indexed profile: {}", path.display()));
    }
    let tool =
        tools::rustc().and_then(|rustc| tools::profdata(&rustc, options.profdata.as_deref()));
    if let Ok((profdata, _)) = tool
        && tools::profile_functions(&profdata, path)? == 0
    {
        return Err(format!("no functions in the profile {}", path.display()));
    }
    Ok(())
}

fn speed(options: &Options, log: Log<'_>) -> Result<Outcome, String> {
    let profile = match &options.profile {
        Some(path) if path.is_file() => {
            readable_profile(options, path)?;
            path.clone()
        }
        Some(path) => return Err(format!("no profile at {}", path.display())),
        None => train_profile(options, log)?.path,
    };
    let started = Instant::now();
    let executable = cargo(
        options,
        Some(&options.base().join("use")),
        Some(&use_flags(&profile)),
        Flavour::Speed.name(),
        &[],
    )
    .map_err(|e| format!("the profile-use build failed: {e}"))?;
    log(&format!(
        "optimized build: {} s, {}",
        started.elapsed().as_secs(),
        executable.display()
    ));
    let bytes = std::fs::read(&executable).map_err(|e| e.to_string())?;
    let check = check_speed(&bytes)?;
    log(&format!("profile check: {check}"));
    Ok(Outcome {
        flavour: Flavour::Speed,
        label: Flavour::Speed.name().to_string(),
        fallback: None,
        executable,
        check,
    })
}

/// The least hot text (bytes) of a build that applied its profile.
///
/// Only profile counts make
/// functions hot: `#[cold]` and functions a profile has no counts for go to
/// `.text.unlikely` at most, so a build that matched nothing of its profile (a foreign one,
/// or a cargo profile setting that differs from the training build's) has no `.text.hot`.
/// A tiny program trained on its hot loop has about 700 bytes of it.
pub const MIN_HOT_BYTES: u64 = 256;

/// Checks that a `speed` executable applied its profile.
///
/// Its `.text.hot` section (kept apart by `-z keep-text-section-prefix`) holds at least
/// [`MIN_HOT_BYTES`]. Files that are not ELF (macOS, Windows) are not checked: their formats
/// have no such section, so nothing in them tells whether a profile applied.
///
/// # Errors
///
/// * The executable has no or too little hot text.
pub fn check_speed(bytes: &[u8]) -> Result<String, String> {
    let Some(elf) = elf::Elf::parse(bytes) else {
        return Ok("not checked (not an ELF executable)".to_string());
    };
    let size = |name: &str| elf.section(name).map_or(0, |s| s.size);
    let (hot, unlikely, text) = (size(".text.hot"), size(".text.unlikely"), size(".text"));
    let all = hot + unlikely + text;
    let summary = format!(
        "{hot} bytes hot, {} KiB unlikely of {} KiB text",
        unlikely / 1024,
        all / 1024
    );
    if hot < MIN_HOT_BYTES {
        return Err(format!(
            "the profile was not applied ({summary}; a stale or foreign profile, or a cargo \
             profile setting that differs from the training build)"
        ));
    }
    Ok(summary)
}

/// Checks that a `lean` executable (before stripping) starts its `.text` with the hottest
/// functions of `order` (the ordering file's names, hottest first).
///
/// # Errors
///
/// * Too few of the hottest functions are found, or they are not at the start of `.text`.
pub fn check_lean(bytes: &[u8], order: &[(String, u64)]) -> Result<String, String> {
    let elf = elf::Elf::parse(bytes).ok_or("not an ELF executable")?;
    let text = elf.section(".text").ok_or("no .text section")?;
    let functions = elf.functions();
    let ordered: u64 = order.iter().map(|(_, bytes)| *bytes).sum();
    // Room for alignment padding between the ordered functions and what precedes them.
    let window = text.address + ordered + ordered / 4 + 64 * 1024;
    let top = &order[..order.len().min(256)];
    let found: Vec<u64> = top
        .iter()
        .filter_map(|(name, _)| functions.get(name.as_str()).copied())
        .collect();
    let inside = found
        .iter()
        .filter(|&&a| a >= text.address && a < window)
        .count();
    let summary = format!(
        "{} functions ({} KiB) ordered; {inside} of the {} hottest found at the start of .text",
        order.len(),
        ordered / 1024,
        top.len()
    );
    if found.len() * 2 < top.len() || inside * 10 < found.len() * 9 {
        return Err(format!("the ordering was not applied ({summary})"));
    }
    Ok(summary)
}

fn lean(options: &Options, log: Log<'_>) -> Result<Outcome, String> {
    if !cfg!(target_os = "linux") {
        return Err("hot-code ordering needs Linux (callgrind and lld)".to_string());
    }
    let rustc = tools::rustc()?;
    tools::valgrind()?;
    let dir = options.base().join("lean");
    let flags = ["-Cstrip=none".to_string()];
    let started = Instant::now();
    let executable = cargo(options, Some(&dir), Some(&flags), Flavour::Lean.name(), &[])
        .map_err(|e| format!("the build failed: {e}"))?;
    log(&format!(
        "build: {} s, {}",
        started.elapsed().as_secs(),
        executable.display()
    ));
    let bytes = std::fs::read(&executable).map_err(|e| e.to_string())?;
    let elf = elf::Elf::parse(&bytes).ok_or("not an ELF executable")?;
    if !elf.linked_by_lld() {
        return Err("the linker is not lld (no --symbol-ordering-file)".to_string());
    }
    let started = Instant::now();
    let order = callgrind_order(options, &dir, &executable, &bytes, log)?;
    let order_file = dir.join("order.txt");
    let mut text = String::new();
    for (name, _) in &order {
        text.push_str(name);
        text.push('\n');
    }
    std::fs::write(&order_file, text).map_err(|e| e.to_string())?;
    log(&format!(
        "callgrind training: {} s, {} functions executed",
        started.elapsed().as_secs(),
        order.len()
    ));
    let started = Instant::now();
    let link = [
        format!(
            "-Clink-arg=-Wl,--symbol-ordering-file={}",
            order_file.display()
        ),
        "-Clink-arg=-Wl,--no-warn-symbol-ordering".to_string(),
    ];
    let executable = cargo(
        options,
        Some(&dir),
        Some(&flags),
        Flavour::Lean.name(),
        &link,
    )
    .map_err(|e| format!("the relink failed: {e}"))?;
    log(&format!("relink: {} s", started.elapsed().as_secs()));
    let bytes = std::fs::read(&executable).map_err(|e| e.to_string())?;
    let check = check_lean(&bytes, &order)?;
    log(&format!("ordering applied: {check}"));
    if !options.keep_symbols
        && let Err(e) = tools::strip(&rustc, &executable)
    {
        log(&format!("warning: keeping the symbols: {e}"));
    }
    Ok(Outcome {
        flavour: Flavour::Lean,
        label: Flavour::Lean.name().to_string(),
        fallback: None,
        executable,
        check,
    })
}

/// Runs the training under callgrind and returns the executed functions of `executable`,
/// hottest first, with their sizes.
fn callgrind_order(
    options: &Options,
    dir: &Path,
    executable: &Path,
    bytes: &[u8],
    log: Log<'_>,
) -> Result<Vec<(String, u64)>, String> {
    use hot::{Costs, Functions};
    let valgrind = tools::valgrind()?;
    let elf = elf::Elf::parse(bytes).ok_or("not an ELF executable")?;
    let functions = Functions::of(&elf);
    if functions.is_empty() {
        return Err("the build has no symbol table".to_string());
    }
    let profiles = dir.join("callgrind");
    let _ = std::fs::remove_dir_all(&profiles);
    std::fs::create_dir_all(&profiles).map_err(|e| e.to_string())?;
    let wrapper = profiles.join("bin.sh");
    std::fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\nexec '{}' --tool=callgrind --dump-instr=yes --compress-strings=no \
             --compress-pos=no -q --trace-children=yes '--callgrind-out-file={}/cg.%p' '{}' \
             \"$@\"\n",
            valgrind.display(),
            profiles.display(),
            executable.display()
        ),
    )
    .map_err(|e| e.to_string())?;
    make_executable(&wrapper)?;
    train(options, &wrapper, log)?;
    let object = executable
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default()
        .to_string();
    let mut costs = Costs::default();
    for entry in std::fs::read_dir(&profiles).map_err(|e| e.to_string())? {
        let path = entry.map_err(|e| e.to_string())?.path();
        if path.file_name().is_some_and(|n| n != "bin.sh") {
            let text = std::fs::read_to_string(&path).map_err(|e| e.to_string())?;
            costs.add_callgrind(&functions, &text, &object);
        }
    }
    let order = costs.order(&functions);
    if order.is_empty() {
        return Err("training executed none of the executable's functions".to_string());
    }
    Ok(order)
}

#[cfg(unix)]
fn make_executable(path: &Path) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))
        .map_err(|e| e.to_string())
}

#[cfg(not(unix))]
#[allow(
    clippy::missing_const_for_fn,
    clippy::unnecessary_wraps,
    reason = "it can fail on Unix"
)]
fn make_executable(_: &Path) -> Result<(), String> {
    Ok(())
}

/// Runs each training command with `$BIN` set to `bin`.
fn train(options: &Options, bin: &Path, log: Log<'_>) -> Result<(), String> {
    if options.train.is_empty() {
        return Err("no training command".to_string());
    }
    let mut passed = 0;
    for command in &options.train {
        let status = Command::new("sh")
            .arg("-c")
            .arg(command)
            .current_dir(&options.dir)
            .env("BIN", bin)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .status()
            .map_err(|e| format!("sh: {e}"))?;
        if status.success() {
            passed += 1;
        } else {
            log(&format!(
                "warning: training command failed ({status}), keeping what it ran: {command}"
            ));
        }
    }
    if passed == 0 {
        return Err("every training command failed".to_string());
    }
    Ok(())
}

/// Runs cargo with `options.cargo_args` (and `--no-run` for tests), returning the executable
/// it built. `rustflags` are added to the caller's `RUSTFLAGS`; `None` leaves the environment
/// alone. A non-empty `link` relinks just the final target (`cargo rustc ... -- link`).
fn cargo(
    options: &Options,
    target_dir: Option<&Path>,
    rustflags: Option<&[String]>,
    label: &str,
    link: &[String],
) -> Result<PathBuf, String> {
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".to_string());
    let (subcommand, rest) = options
        .cargo_args
        .split_first()
        .ok_or("no cargo arguments")?;
    let mut command = Command::new(cargo);
    command.current_dir(&options.dir);
    if link.is_empty() {
        command.arg(subcommand).args(rest);
        if subcommand == "test" {
            command.arg("--no-run");
        }
    } else {
        command.arg("rustc").args(rest);
    }
    command.arg("--message-format=json-render-diagnostics");
    if !link.is_empty() {
        command.arg("--").args(link);
    }
    if let Some(dir) = target_dir {
        command.env("CARGO_TARGET_DIR", dir);
    }
    if let Some(flags) = rustflags {
        // Encoded, so paths with spaces survive; it replaces RUSTFLAGS, so carry those over.
        let mut all: Vec<String> = std::env::var("RUSTFLAGS")
            .unwrap_or_default()
            .split_whitespace()
            .map(str::to_string)
            .collect();
        all.extend(flags.iter().cloned());
        command
            .env_remove("RUSTFLAGS")
            .env("CARGO_ENCODED_RUSTFLAGS", all.join("\u{1f}"));
    }
    command.env(&options.label_env, label);
    command
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .stdin(Stdio::null());
    let out = command.output().map_err(|e| format!("cargo: {e}"))?;
    if !out.status.success() {
        return Err(format!("cargo exited with {}", out.status));
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    stdout
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter(|message| message["reason"] == "compiler-artifact")
        .filter_map(|message| message["executable"].as_str().map(PathBuf::from))
        .next_back()
        .ok_or_else(|| "cargo built no executable".to_string())
}

/// What a program reports as its flavour: the label it was built with, `plain` without one.
#[must_use]
pub fn reported(label: Option<&str>) -> &str {
    label.filter(|l| !l.is_empty()).unwrap_or("plain")
}

#[cfg(test)]
mod tests {
    use super::{Flavour, check_speed, short};

    #[test]
    fn flavours_round_trip() {
        for flavour in [Flavour::Speed, Flavour::Lean, Flavour::Plain] {
            assert_eq!(Flavour::parse(flavour.name()), Some(flavour));
        }
        assert_eq!(Flavour::parse("fast"), None);
        assert_eq!(Flavour::default(), Flavour::Speed);
    }

    #[test]
    fn reasons_are_shortened() {
        assert_eq!(short("a\nb"), "a");
        assert_eq!(short(&"x".repeat(200)).chars().count(), 121);
    }

    #[test]
    fn non_elf_files_are_not_checked() {
        assert!(check_speed(b"MZ").is_ok());
    }
}
