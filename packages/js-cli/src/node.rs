//! The arguments of Node, for when this program is called `node`: the scripts of a `package.json`
//! find it by that name.
//!
//! What changes nothing here is accepted. What asks for something that is not there is an error,
//! which names the option.

use std::collections::VecDeque;
use std::ffi::OsString;

use bmux_js_host::{Preload, Watch};

use crate::args::Program;
use crate::lossy;

/// Node's exit code for wrong options.
pub const USAGE: u8 = 9;

/// What to run, and how.
#[derive(Debug, PartialEq, Eq)]
pub struct Call {
    pub what: What,
    /// The options that said so, without those of `NODE_OPTIONS`: `process.execArgv`.
    pub options: Vec<String>,
    /// What runs first, in this order.
    pub preload: Vec<Preload>,
    /// Properties of `process` that are true.
    pub flags: Vec<&'static str>,
    /// The least that the bound for memory has to be, in megabytes.
    pub heap_mb: u32,
    /// Options for tests, whichever file runs: names and values in turn.
    pub tests: Vec<String>,
    pub features: Features,
    /// `--permission` and what belongs to it, which `bmux js` understands as they are.
    pub access: Vec<OsString>,
}

/// What is only there if an option says so.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Features {
    /// `vm` has its classes for modules.
    pub vm_modules: bool,
    /// Stacks show the source of code that has a source map.
    pub source_maps: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub enum What {
    Version,
    Help,
    Run(Program),
}

pub const HELP: &str = "\
Usage: node [options] [ script.js ] [arguments]
       node [options] -e CODE [arguments]

This `node` is `bmux js`, which runs the scripts of a package.json with
`bmux js run NAME`. It takes the options of Node that it can do something about,
or that change nothing. `bmux js run --installed-node NAME` runs a script with
the installed Node instead, and so does run_installed_node = true in bmux.toml.
";

/// What an option is.
#[derive(Debug, PartialEq, Eq)]
enum Kind {
    Flag(Flag),
    Value(Valued),
    /// It changes nothing here.
    Ignored,
    /// The same, with a value that may be the next argument.
    IgnoredValue,
    /// Why it cannot be done.
    Refused(&'static str),
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Flag {
    Print,
    PrintCode,
    Version,
    Help,
    Interactive,
    /// A property of `process`.
    Set(&'static str),
    /// Of `bmux js`, too.
    Access,
    /// Runs files of tests.
    Tests,
    /// It is about tests.
    Test,
    /// `vm` has modules.
    Modules,
    SourceMaps,
    Watch,
    /// `--watch` clears no terminal.
    KeepOutput,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Valued {
    Eval,
    Require,
    Import,
    Variables,
    VariablesIfThere,
    Heap,
    Rejections,
    /// Of `bmux js`, too.
    Access,
    /// It is about tests.
    Test,
    WatchPath,
    WatchSignal,
}

const NO_DEBUGGER: &str = "it has no debugger";
const NO_PROFILER: &str = "it has no profiler of V8";
const NO_HOOKS: &str = "it has no loader hooks";
const NO_SNAPSHOT: &str = "it makes no snapshots or single programs";
const NOT_RESTRICTED: &str = "it cannot restrict that";
const OTHER_MODULES: &str = "it cannot change how modules are found";

fn kind(name: &str) -> Kind {
    match name {
        "-e" | "--eval" => Kind::Value(Valued::Eval),
        "-p" | "--print" => Kind::Flag(Flag::Print),
        "-pe" => Kind::Flag(Flag::PrintCode),
        "-v" | "--version" => Kind::Flag(Flag::Version),
        "-h" | "--help" => Kind::Flag(Flag::Help),
        "-i" | "--interactive" => Kind::Flag(Flag::Interactive),
        "-r" | "--require" => Kind::Value(Valued::Require),
        "--import" => Kind::Value(Valued::Import),
        "--env-file" => Kind::Value(Valued::Variables),
        "--env-file-if-exists" => Kind::Value(Valued::VariablesIfThere),
        "--max-old-space-size" | "--max-heap-size" => Kind::Value(Valued::Heap),
        "--unhandled-rejections" => Kind::Value(Valued::Rejections),
        "--no-warnings" => Kind::Flag(Flag::Set("noProcessWarnings")),
        "--no-deprecation" => Kind::Flag(Flag::Set("noDeprecation")),
        "--throw-deprecation" => Kind::Flag(Flag::Set("throwDeprecation")),
        "--trace-deprecation" => Kind::Flag(Flag::Set("traceDeprecation")),
        "--trace-warnings" => Kind::Flag(Flag::Set("traceProcessWarnings")),
        "--permission" | "--allow-net" | "--allow-child-process" | "--allow-worker" => {
            Kind::Flag(Flag::Access)
        }
        "--allow-fs-read" | "--allow-fs-write" => Kind::Value(Valued::Access),

        "--test" => Kind::Flag(Flag::Tests),
        "--test-only"
        | "--test-force-exit"
        | "--test-update-snapshots"
        | "--experimental-test-coverage"
        | "--experimental-test-module-mocks" => Kind::Flag(Flag::Test),
        "--test-name-pattern"
        | "--test-skip-pattern"
        | "--test-reporter"
        | "--test-reporter-destination"
        | "--test-timeout"
        | "--test-concurrency"
        | "--test-isolation"
        | "--experimental-test-isolation"
        | "--test-global-setup"
        | "--test-coverage-include"
        | "--test-coverage-exclude"
        | "--test-coverage-lines"
        | "--test-coverage-branches"
        | "--test-coverage-functions"
        | "--test-shard" => Kind::Value(Valued::Test),
        "--experimental-vm-modules" => Kind::Flag(Flag::Modules),
        "--enable-source-maps" => Kind::Flag(Flag::SourceMaps),
        "--watch" => Kind::Flag(Flag::Watch),
        "--watch-preserve-output" => Kind::Flag(Flag::KeepOutput),
        "--watch-path" => Kind::Value(Valued::WatchPath),
        "--watch-kill-signal" => Kind::Value(Valued::WatchSignal),
        "--test-randomize" | "--test-random-seed" => {
            Kind::Refused("it runs tests in the order they have")
        }
        "--test-rerun-failures" => Kind::Refused("it does not keep which tests failed"),

        "-c" | "--check" => Kind::Refused("it does not check a file without running it"),
        "--run" => Kind::Refused("`bmux js run NAME` runs scripts of a package.json"),
        "--expose-gc" => Kind::Refused("it has no `gc`"),
        "-C"
        | "--conditions"
        | "--preserve-symlinks"
        | "--preserve-symlinks-main"
        | "--entry-url" => Kind::Refused(OTHER_MODULES),
        "--loader" | "--experimental-loader" => Kind::Refused(NO_HOOKS),
        "--debug-port" | "--inspect-port" | "--inspect-publish-uid" => Kind::IgnoredValue,
        "--snapshot-blob"
        | "--build-snapshot"
        | "--build-snapshot-config"
        | "--build-sea"
        | "--experimental-sea-config" => Kind::Refused(NO_SNAPSHOT),
        "--disable-proto"
        | "--disallow-code-generation-from-strings"
        | "--frozen-intrinsics"
        | "--enable-fips"
        | "--force-fips"
        | "--secure-heap"
        | "--secure-heap-min" => Kind::Refused(NOT_RESTRICTED),
        "--v8-options" | "--completion-bash" => Kind::Refused("that is about Node itself"),
        "--redirect-warnings" => Kind::Refused("it writes warnings to standard error only"),
        "--use-env-proxy" => Kind::Refused("it does not use proxies"),
        "--jitless" | "--no-watch" => Kind::Ignored,

        _ => kind_by_start(name),
    }
}

/// Options with a value that change nothing here.
const WITH_VALUES: [&str; 19] = [
    "--title",
    "--input-type",
    "--dns-result-order",
    "--max-http-header-size",
    "--network-family-autoselection-attempt-timeout",
    "--disable-warning",
    "--diagnostic-dir",
    "--icu-data-dir",
    "--openssl-config",
    "--localstorage-file",
    "--report-dir",
    "--report-directory",
    "--report-filename",
    "--report-signal",
    "--trace-event-categories",
    "--trace-event-file-pattern",
    "--trace-require-module",
    "--v8-pool-size",
    "--use-largepages",
];

/// Others that change nothing here.
const WITHOUT_EFFECT: [&str; 43] = [
    "--pending-deprecation",
    "--abort-on-uncaught-exception",
    "--insecure-http-parser",
    "--verify-base-objects",
    "--node-memory-debug",
    "--force-context-aware",
    "--interpreted-frames-native-stack",
    "--track-heap-objects",
    "--zero-fill-buffers",
    "--no-addons",
    "--no-global-search-paths",
    "--no-verify-base-objects",
    "--no-extra-info-on-fatal-exception",
    "--no-force-async-hooks-checks",
    "--no-async-context-frame",
    "--allow-addons",
    "--allow-inspector",
    "--allow-wasi",
    "--openssl-legacy-provider",
    "--openssl-shared-config",
    "--strip-types",
    "--no-strip-types",
    "--require-module",
    "--no-require-module",
    "--disable-sigusr1",
    "--disable-wasm-trap-handler",
    "--enable-etw-stack-walking",
    "--enable-network-family-autoselection",
    "--no-network-family-autoselection",
    "--use-bundled-ca",
    "--use-openssl-ca",
    "--use-system-ca",
    "--stack-size",
    "--stack-trace-limit",
    "--max-semi-space-size",
    "--min-semi-space-size",
    "--initial-old-space-size",
    "--max-old-space-size-percentage",
    "--optimize-for-size",
    "--single-threaded",
    "--predictable",
    "--no-opt",
    "--no-compilation-cache",
];

/// Families of options.
fn kind_by_start(name: &str) -> Kind {
    let starts = |all: &[&str]| all.iter().any(|start| name.starts_with(start));
    if starts(&["--inspect"]) {
        return Kind::Refused(NO_DEBUGGER);
    }
    if starts(&["--cpu-prof", "--heap-prof", "--heapsnapshot", "--prof"]) {
        return Kind::Refused(NO_PROFILER);
    }
    if starts(&["--tls-"]) {
        return Kind::Refused("it does not set how TLS works");
    }
    if WITH_VALUES.contains(&name) {
        return Kind::IgnoredValue;
    }
    let is_ignored = WITHOUT_EFFECT.contains(&name)
        || starts(&[
            "--trace-",
            "--no-trace-",
            "--report-",
            "--experimental-",
            "--no-experimental-",
            "--harmony",
            "--no-harmony",
        ]);
    if is_ignored {
        Kind::Ignored
    } else {
        Kind::Unknown
    }
}

/// Whether an option of Node, without a value, changes nothing here. `bmux js` takes those, too:
/// programs give them to the ones they start with `fork` and `process.execPath`.
pub fn changes_nothing(option: &str) -> bool {
    kind_by_start(option) == Kind::Ignored
}

/// Where an option was given.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Place {
    Line,
    /// `NODE_OPTIONS`.
    Variable,
}

#[derive(Default)]
#[allow(clippy::struct_excessive_bools, reason = "one for each flag")]
struct Reader {
    version: bool,
    help: bool,
    interactive: bool,
    print: bool,
    code: Option<String>,
    variables: Vec<Preload>,
    requires: Vec<Preload>,
    imports: Vec<Preload>,
    flags: Vec<&'static str>,
    heap_mb: u32,
    is_tests: bool,
    tests: Vec<String>,
    features: Features,
    access: Vec<OsString>,
    watches: bool,
    /// Its arguments come last.
    watch: Watch,
}

impl Reader {
    /// Reads options up to the first argument that is none.
    fn options(&mut self, left: &mut VecDeque<OsString>, place: Place) -> Result<(), String> {
        let all: Vec<OsString> = left.iter().cloned().collect();
        while let Some(next) = left.front() {
            let text = next.to_string_lossy().into_owned();
            if text == "--" && place == Place::Line {
                left.pop_front();
                return Ok(());
            }
            if text == "-" || !text.starts_with('-') {
                return Ok(());
            }
            left.pop_front();
            let before = left.len();
            let is_watched = (self.watches, self.watch.paths.len());
            self.option(&text, left, place)?;
            // The program that is watched does not watch.
            let is_own = is_watched != (self.watches, self.watch.paths.len())
                || text.starts_with("--watch-kill-signal")
                || text == "--watch";
            if place == Place::Line && !is_own {
                let more = all.len() - before..all.len() - left.len();
                self.watch.arguments.push(text);
                let more = all[more].iter().cloned();
                self.watch.arguments.extend(more.map(lossy));
            }
        }
        Ok(())
    }

    fn option(
        &mut self,
        text: &str,
        left: &mut VecDeque<OsString>,
        place: Place,
    ) -> Result<(), String> {
        let (given, value) = match text.split_once('=') {
            Some((name, value)) if text.starts_with("--") => (name, Some(value.to_string())),
            _ => (text, None),
        };
        // Node takes both.
        let name = given.replace('_', "-");
        let kind = kind(&name);
        if place == Place::Variable
            && matches!(
                kind,
                Kind::Value(Valued::Eval | Valued::Variables | Valued::VariablesIfThere)
                    | Kind::Flag(
                        Flag::Print
                            | Flag::PrintCode
                            | Flag::Version
                            | Flag::Help
                            | Flag::Interactive
                            | Flag::Tests
                    )
            )
        {
            return Err(format!("{given} is not allowed in NODE_OPTIONS"));
        }
        let needs_value = || format!("{given} requires an argument");
        let mut next_value = |value: Option<String>| {
            if value.is_some() {
                return value.filter(|value| !value.is_empty());
            }
            let next = left.front()?.to_string_lossy().into_owned();
            if next.starts_with('-') && next.len() > 1 {
                return None;
            }
            left.pop_front();
            Some(next.strip_prefix('\\').map_or_else(
                || next.clone(),
                |rest| {
                    if rest.starts_with('-') {
                        rest.to_string()
                    } else {
                        next.clone()
                    }
                },
            ))
        };
        match kind {
            Kind::Unknown if place == Place::Variable => {
                return Err(format!("{given} is not allowed in NODE_OPTIONS"));
            }
            Kind::Unknown => return Err(format!("bad option: {text}")),
            Kind::Refused(why) => {
                let place = match place {
                    Place::Line => "",
                    Place::Variable => " (in NODE_OPTIONS)",
                };
                return Err(format!(
                    "this is bmux js, which cannot do {given}{place}: {why}"
                ));
            }
            Kind::Ignored => {}
            Kind::IgnoredValue => {
                next_value(value).ok_or_else(needs_value)?;
            }
            Kind::Flag(flag) => match flag {
                Flag::Print | Flag::PrintCode => {
                    self.print = true;
                    if let Some(code) = next_value(value) {
                        self.code = Some(code);
                    } else if flag == Flag::PrintCode {
                        return Err(needs_value());
                    }
                }
                Flag::Version => self.version = true,
                Flag::Help => self.help = true,
                Flag::Interactive => self.interactive = true,
                Flag::Set(name) => self.flags.push(name),
                Flag::Access => self.access.push(name.into()),
                Flag::Tests => self.is_tests = true,
                Flag::Test => self.tests.extend([name, String::new()]),
                Flag::Modules => self.features.vm_modules = true,
                Flag::SourceMaps => self.features.source_maps = true,
                Flag::Watch => self.watches = true,
                Flag::KeepOutput => self.watch.keeps_output = true,
            },
            Kind::Value(kind) => {
                let value = if kind == Valued::Heap && value.is_none() {
                    None
                } else {
                    next_value(value)
                };
                self.value(kind, &name, value.ok_or_else(needs_value)?)?;
            }
        }
        Ok(())
    }

    fn value(&mut self, kind: Valued, name: &str, value: String) -> Result<(), String> {
        match kind {
            Valued::Eval => self.code = Some(value),
            Valued::Require => self.requires.push(Preload::Require(value)),
            Valued::Import => self.imports.push(Preload::Import(value)),
            Valued::Variables | Valued::VariablesIfThere => {
                if std::path::Path::new(&value).exists() {
                    self.variables.push(Preload::Variables(value));
                } else if kind == Valued::Variables {
                    return Err(format!("{value}: not found"));
                }
            }
            Valued::Heap => {
                let mb: u32 = value
                    .parse()
                    .map_err(|_| format!("{name} takes a number of megabytes"))?;
                self.heap_mb = mb;
            }
            Valued::Rejections => match value.as_str() {
                "throw" | "strict" => {}
                "none" | "warn" | "warn-with-error-codes" => {
                    return Err(format!(
                        "this is bmux js, which cannot do {name}={value}: a rejection that nothing \
                         handles ends the program"
                    ));
                }
                _ => return Err(format!("invalid value for {name}")),
            },
            Valued::WatchPath => {
                self.watches = true;
                self.watch.paths.push(value);
            }
            Valued::WatchSignal => self.watch.signal = Some(value),
            Valued::Access => self.access.push(format!("{name}={value}").into()),
            Valued::Test => {
                let name = name.replace("--experimental-test-isolation", "--test-isolation");
                if name == "--test-isolation" && !matches!(value.as_str(), "process" | "none") {
                    return Err(format!("invalid value for {name}"));
                }
                self.tests.extend([name, value]);
            }
        }
        Ok(())
    }
}

/// Why the program cannot be watched, if so.
fn wrong_watch(reader: &Reader) -> Option<String> {
    let other = if reader.is_tests {
        if !reader.watch.paths.is_empty() {
            return Some("--watch-path cannot be used in combination with --test".to_string());
        }
        let mut names = reader.tests.chunks(2).rev();
        let isolation = names.find(|pair| pair[0] == "--test-isolation");
        if isolation.is_some_and(|pair| pair[1] == "none") {
            return Some(
                "this is bmux js, which cannot do --watch with --test-isolation=none".to_string(),
            );
        }
        None
    } else if reader.code.is_some() || reader.print {
        Some("--eval")
    } else {
        reader.interactive.then_some("--interactive")
    };
    if let Some(other) = other {
        return Some(format!("either --watch or {other} can be used, not both"));
    }
    None
}

/// Reads the `arguments` after the program's name, and `NODE_OPTIONS`.
///
/// # Errors
///
/// * An option is unknown, or cannot be done. The text is for people.
pub fn parse(arguments: &[OsString], variable: Option<&str>) -> Result<Call, String> {
    let mut reader = Reader::default();
    if let Some(text) = variable {
        let mut words = words(text)?;
        reader.options(&mut words, Place::Variable)?;
        if let Some(word) = words.front() {
            let word = word.to_string_lossy();
            return Err(format!("{word} is not allowed in NODE_OPTIONS"));
        }
    }
    let all: Vec<String> = arguments.iter().cloned().map(lossy).collect();
    let mut left = VecDeque::from(arguments.to_vec());
    reader.options(&mut left, Place::Line)?;
    let mut options = all[..all.len() - left.len()].to_vec();
    if options.last().is_some_and(|last| last == "--") {
        options.pop();
        reader.watch.arguments.push("--".to_string());
    }
    let mut arguments: Vec<OsString> = left.into();
    let what = if reader.version {
        What::Version
    } else if reader.help {
        What::Help
    } else if let Some(why) = wrong_watch(&reader).filter(|_| reader.watches) {
        return Err(why);
    } else if reader.watches && !reader.is_tests {
        let mut watch = reader.watch;
        watch.options = watch.arguments.len();
        watch.arguments.extend(arguments.into_iter().map(lossy));
        // Those are for the program that is watched.
        for one in std::mem::take(&mut reader.variables) {
            if let Preload::Variables(path) = one {
                watch.files.push(path);
            }
        }
        reader.requires.clear();
        reader.imports.clear();
        What::Run(Program::Watch(watch))
    } else if reader.is_tests {
        if reader.watches {
            reader.tests.extend(["--watch".to_string(), String::new()]);
        }
        if reader.code.is_some() || reader.print {
            return Err("either --test or --eval can be used, not both".to_string());
        }
        What::Run(Program::Tests(arguments))
    } else if let Some(code) = reader.code {
        What::Run(Program::Code {
            code,
            print: reader.print,
            arguments,
        })
    } else if reader.interactive {
        What::Run(Program::Inputs)
    } else if arguments.is_empty() || arguments[0] == "-" {
        if arguments.is_empty() && !reader.print {
            What::Run(Program::Inputs)
        } else {
            What::Run(Program::Stdin {
                print: reader.print,
                arguments,
            })
        }
    } else {
        What::Run(Program::File {
            path: arguments.remove(0),
            arguments,
        })
    };
    let preload = [reader.variables, reader.requires, reader.imports];
    Ok(Call {
        what,
        options,
        preload: preload.concat(),
        flags: reader.flags,
        heap_mb: reader.heap_mb,
        tests: reader.tests,
        features: reader.features,
        access: reader.access,
    })
}

/// What the program that started this one lets it do, if it restricts it: `--permission` and what
/// belongs to that in `NODE_OPTIONS`, and in `more` (`BMUX_JS_OPTIONS`) what Node does not know.
///
/// # Errors
///
/// * `NODE_OPTIONS` cannot be read. The text is for people.
pub fn restrictions(variable: Option<&str>, more: Option<&str>) -> Result<Vec<OsString>, String> {
    let Some(text) = variable.filter(|text| text.contains("--permission")) else {
        return Ok(Vec::new());
    };
    let mut found = access_of(words(text)?);
    if !found.iter().any(|word| word == "--permission") {
        return Ok(Vec::new());
    }
    for word in words(more.unwrap_or_default())? {
        let is_known = word == "--allow-net"
            || word.to_string_lossy().split('=').next() == Some("--allow-listen");
        if is_known && !found.contains(&word) {
            found.push(word);
        }
    }
    Ok(found)
}

/// The options among `words` that are about access; others are not looked at.
fn access_of(mut words: VecDeque<OsString>) -> Vec<OsString> {
    let mut found = Vec::new();
    while let Some(word) = words.pop_front() {
        let text = word.to_string_lossy();
        let (name, value) = match text.split_once('=') {
            Some((name, value)) => (name, Some(value.to_string())),
            None => (&*text, None),
        };
        let name = name.replace('_', "-");
        let word: OsString = match kind(&name) {
            Kind::Flag(Flag::Access) => name.into(),
            Kind::Value(valued) => {
                let value = value.or_else(|| words.pop_front().map(lossy));
                match value.filter(|_| valued == Valued::Access) {
                    Some(value) => format!("{name}={value}").into(),
                    None => continue,
                }
            }
            Kind::IgnoredValue if value.is_none() => {
                words.pop_front();
                continue;
            }
            _ => continue,
        };
        if !found.contains(&word) {
            found.push(word);
        }
    }
    found
}

/// The words of `NODE_OPTIONS`: spaces separate them, unless they are between quotation marks,
/// where a backslash takes the next character as it is.
fn words(text: &str) -> Result<VecDeque<OsString>, String> {
    let mut words = VecDeque::new();
    let mut word: Option<String> = None;
    let mut is_quoted = false;
    let mut rest = text.chars();
    while let Some(c) = rest.next() {
        match c {
            ' ' if !is_quoted => words.extend(word.take().map(OsString::from)),
            '"' => {
                is_quoted = !is_quoted;
                word.get_or_insert_default();
            }
            '\\' if is_quoted => {
                let next = rest.next();
                let next = next.ok_or("invalid value for NODE_OPTIONS (invalid escape)")?;
                word.get_or_insert_default().push(next);
            }
            c => word.get_or_insert_default().push(c),
        }
    }
    if is_quoted {
        return Err("invalid value for NODE_OPTIONS (unterminated string)".to_string());
    }
    words.extend(word.map(OsString::from));
    Ok(words)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restrictions_come_from_the_program_that_started_this_one() {
        let of = |variable, more| {
            restrictions(variable, more).map(|all| all.into_iter().map(lossy).collect::<Vec<_>>())
        };
        let nothing: Vec<String> = Vec::new();
        assert_eq!(of(None, Some("--allow-net")), Ok(nothing.clone()));
        // Other options are no concern of a program that is not called `node`.
        assert_eq!(of(Some("--bogus \"--x"), None), Ok(nothing.clone()));
        assert_eq!(of(Some("--title --permission"), None), Ok(nothing));
        let variable = r#"--bogus -r x --permission --allow_fs_read /a "--allow-fs-write=/b \"c" --permission"#;
        let more = "--allow-listen=80 --allow-net --allow-listen --allow-child-process -e";
        assert_eq!(
            of(Some(variable), Some(more)).unwrap(),
            [
                "--permission",
                "--allow-fs-read=/a",
                "--allow-fs-write=/b \"c",
                "--allow-listen=80",
                "--allow-net",
                "--allow-listen",
            ]
        );
        assert!(of(Some("--permission \"--x"), None).is_err());
    }

    fn all(arguments: &[&str], variable: Option<&str>) -> Result<Call, String> {
        parse(&some(arguments), variable)
    }

    fn call(arguments: &[&str]) -> Call {
        all(arguments, None).unwrap()
    }

    fn some(arguments: &[&str]) -> Vec<OsString> {
        arguments.iter().map(OsString::from).collect()
    }

    #[test]
    fn a_file_gets_what_is_after_it() {
        for (given, options) in [
            (
                &["--no-warnings", "a.js", "-e", "--", "x"][..],
                &["--no-warnings"][..],
            ),
            (&["--", "a.js", "-e", "--", "x"], &[]),
            (&["a.js", "-e", "--", "x"], &[]),
        ] {
            let call = call(given);
            assert_eq!(
                call.what,
                What::Run(Program::File {
                    path: "a.js".into(),
                    arguments: some(&["-e", "--", "x"]),
                })
            );
            assert_eq!(call.options, options);
        }
    }

    #[test]
    fn code_is_run_or_printed() {
        let code = |code: &str, print, arguments: &[&str]| {
            What::Run(Program::Code {
                code: code.to_string(),
                print,
                arguments: some(arguments),
            })
        };
        assert_eq!(
            call(&["-e", "1", "a", "-b"]).what,
            code("1", false, &["a", "-b"])
        );
        assert_eq!(
            call(&["-p", "1", "--", "-b"]).what,
            code("1", true, &["-b"])
        );
        for print in [
            &["-pe", "1"][..],
            &["-p", "-e", "1"],
            &["--print", "1"],
            &["--eval=1", "-p"],
        ] {
            assert_eq!(call(print).what, code("1", true, &[]), "{print:?}");
        }
        // Options may come after it.
        let late = call(&["-e", "1", "--no-warnings", "--", "-x"]);
        assert_eq!(late.what, code("1", false, &["-x"]));
        assert_eq!(late.options, ["-e", "1", "--no-warnings"]);
        assert_eq!(call(&["-e", "\\-1"]).what, code("-1", false, &[]));
        for wrong in [&["-e"][..], &["-e", "-1"], &["--eval="], &["-pe"]] {
            let error = all(wrong, None).unwrap_err();
            assert!(error.ends_with("requires an argument"), "{error}");
        }
    }

    #[test]
    fn standard_input_can_be_the_program() {
        assert_eq!(call(&[]).what, What::Run(Program::Inputs));
        assert_eq!(call(&["-i"]).what, What::Run(Program::Inputs));
        let stdin = |print, arguments: &[&str]| {
            What::Run(Program::Stdin {
                print,
                arguments: some(arguments),
            })
        };
        assert_eq!(call(&["-", "a"]).what, stdin(false, &["-", "a"]));
        assert_eq!(call(&["-p"]).what, stdin(true, &[]));
        assert_eq!(call(&["-v", "a.js"]).what, What::Version);
        assert_eq!(call(&["--help"]).what, What::Help);
    }

    #[test]
    fn modules_run_first_in_nodes_order() {
        let call = call(&[
            "--import",
            "a",
            "-r",
            "b",
            "--require=c",
            "--import=d",
            "x.js",
        ]);
        let expected = [
            Preload::Require("b".to_string()),
            Preload::Require("c".to_string()),
            Preload::Import("a".to_string()),
            Preload::Import("d".to_string()),
        ];
        assert_eq!(call.preload, expected);
        let error = all(&["--env-file=no/such", "x.js"], None).unwrap_err();
        assert_eq!(error, "no/such: not found");
        assert_eq!(
            super::tests::call(&["--env-file-if-exists=no/such", "x.js"]).preload,
            []
        );
    }

    #[test]
    fn what_changes_nothing_is_accepted() {
        let given = [
            "--trace-uncaught",
            "--experimental-strip-types",
            "--no-experimental-require-module",
            "--stack-size=2000",
            "--title",
            "x",
            "--trace_exit",
            "--unhandled-rejections=strict",
            "x.js",
        ];
        let call = call(&given);
        assert_eq!(call.options, given[..given.len() - 1]);
        assert!(matches!(call.what, What::Run(Program::File { .. })));
        assert_eq!((call.heap_mb, call.flags.len()), (0, 0));
    }

    #[test]
    fn some_options_do_something() {
        let call = call(&[
            "--max_old_space_size=4096",
            "--no-warnings",
            "--trace-deprecation",
            "--permission",
            "--allow-fs-read=/x",
            "--allow-fs-write",
            "/y",
            "x.js",
        ]);
        assert_eq!(call.heap_mb, 4096);
        assert_eq!(call.flags, ["noProcessWarnings", "traceDeprecation"]);
        let access = ["--permission", "--allow-fs-read=/x", "--allow-fs-write=/y"];
        assert_eq!(call.access, access);
        assert!(all(&["--max-old-space-size", "9", "x.js"], None).is_err());
        assert!(all(&["--max-old-space-size=x", "x.js"], None).is_err());
    }

    #[test]
    fn what_cannot_be_done_is_named() {
        for option in [
            "--test-randomize",
            "--inspect",
            "--inspect-brk=9229",
            "--loader=x",
            "--cpu-prof",
            "--check",
            "--conditions=x",
            "--expose-gc",
            "--expose_gc",
            "--frozen-intrinsics",
            "--unhandled-rejections=warn",
        ] {
            let name = option.split('=').next().unwrap();
            let error = all(&[option, "x.js"], None).unwrap_err();
            assert!(
                error.starts_with("this is bmux js, which cannot do") && error.contains(name),
                "{error}"
            );
            assert!(!error.contains('\n'), "{error}");
        }
        assert_eq!(
            all(&["--bogus=1"], None).unwrap_err(),
            "bad option: --bogus=1"
        );
    }

    #[test]
    fn what_is_watched_does_not_watch() {
        let watch = |arguments: &[&str]| match call(arguments).what {
            What::Run(Program::Watch(watch)) => watch,
            other => panic!("{arguments:?}: {other:?}"),
        };
        let found = watch(&[
            "--watch",
            "--watch-preserve-output",
            "-r",
            "b",
            "--watch-kill-signal",
            "SIGINT",
            "a.js",
            "--watch",
        ]);
        let expected = Watch {
            arguments: ["--watch-preserve-output", "-r", "b", "a.js", "--watch"]
                .map(str::to_string)
                .to_vec(),
            options: 3,
            signal: Some("SIGINT".to_string()),
            keeps_output: true,
            ..Watch::default()
        };
        assert_eq!(found, expected);
        let found = watch(&["--watch-path", "x", "--watch-path=y", "--", "-a.js"]);
        assert_eq!(found.paths, ["x", "y"]);
        assert_eq!(
            (found.arguments, found.options),
            (vec!["--".to_string(), "-a.js".to_string()], 1)
        );
        let from_outside = all(&["a.js"], Some("--watch-path=x")).unwrap().what;
        assert!(matches!(from_outside, What::Run(Program::Watch(_))));
        let not_watched = call(&["--no-watch", "a.js"]).what;
        assert!(matches!(not_watched, What::Run(Program::File { .. })));

        let tests = call(&["--test", "--watch", "a.js"]);
        assert!(matches!(tests.what, What::Run(Program::Tests(_))));
        assert_eq!(tests.tests, ["--watch", ""]);
        for (wrong, why) in [
            (
                &["--watch", "-e", "1"][..],
                "either --watch or --eval can be used, not both",
            ),
            (
                &["--watch-path=x", "-i"],
                "either --watch or --interactive can be used, not both",
            ),
            (
                &["--watch-path=x", "--test"],
                "--watch-path cannot be used in combination with --test",
            ),
            (
                &["--watch-path=", "a.js"],
                "--watch-path requires an argument",
            ),
            (
                &["--watch", "--test", "--test-isolation=none"],
                "this is bmux js, which cannot do --watch with --test-isolation=none",
            ),
        ] {
            assert_eq!(all(wrong, None).unwrap_err(), why);
        }
    }

    #[test]
    fn options_come_from_the_environment_too() {
        let given = "--max-old-space-size=100 \"--title=a b\"  -r \"./c \\\"d\\\".js\"";
        let call = all(&["-r", "e", "x.js"], Some(given)).unwrap();
        assert_eq!(call.heap_mb, 100);
        assert_eq!(call.options, ["-r", "e"]);
        let names = ["./c \"d\".js", "e"].map(|name| Preload::Require(name.to_string()));
        assert_eq!(call.preload, names);
        assert_eq!(all(&["x.js"], Some("")).unwrap().options, [""; 0]);
        for (wrong, why) in [
            ("-e 1", "-e is not allowed in NODE_OPTIONS"),
            ("x.js", "x.js is not allowed in NODE_OPTIONS"),
            ("--bogus", "--bogus is not allowed in NODE_OPTIONS"),
            (
                "\"a",
                "invalid value for NODE_OPTIONS (unterminated string)",
            ),
        ] {
            assert_eq!(all(&["x.js"], Some(wrong)).unwrap_err(), why);
        }
        let error = all(&["x.js"], Some("--inspect")).unwrap_err();
        assert!(error.contains("--inspect (in NODE_OPTIONS)"), "{error}");
    }
}
