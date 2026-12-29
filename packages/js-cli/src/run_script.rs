//! `bmux js run NAME`: a script of the nearest `package.json`, as `npm run` runs it, but with
//! `bmux js` as its `node`.

use std::ffi::{OsStr, OsString};
use std::fmt::Write as _;
use std::io::{IsTerminal as _, Write as _};
use std::path::{Path, PathBuf};

use bmux_cli_output::{printable, printable_line};
use bmux_js_host::{Signals, Watch, usual_path};
use bmux_js_install::{Exit, Foreground, Project, command_line, shell_in_foreground};

use crate::args::Cli;
use crate::job::{self, Job};
use crate::settings::{Around, Settings, wrong};
use crate::workspaces::{self, Which};
use crate::{INTERRUPT, NODE_VERSION, USAGE, data_directory, installed, is_file, second_name};

const OPTION: &str = "--installed-node";
const OPPOSITE: &str = "--no-installed-node";
/// The setting that is as [`OPTION`].
const SETTING: &str = "run_installed_node";

/// The endings of files that are scripts. A name that has one means a file first.
const ENDINGS: [&str; 8] = ["js", "mjs", "cjs", "jsx", "ts", "mts", "cts", "tsx"];

/// What `run` means.
pub enum Instead {
    /// It was no file; the exit code.
    Done(u8),
    /// A file, or something that is wrong in the way it is for files.
    File,
    /// This code from standard input.
    Input(String),
    /// A script of `package.json`, again and again.
    Watch(Watch),
}

/// Runs or lists scripts, if that is what `run` with these arguments means.
pub fn instead_of_file(
    cli: &Cli,
    options: &[String],
    settings: &Settings,
    around: &Around,
) -> Instead {
    let which = Which {
        named: cli.workspace.clone(),
        all: cli.workspaces,
        with_root: cli.include_workspace_root,
    };
    let Some(name) = cli.script.first() else {
        if which.is_here() {
            return list_instead(options, around);
        }
        return match which.projects(around) {
            Err(message) => failed(&message),
            Ok(projects) => {
                let lists: Vec<String> = projects.iter().map(listed).collect();
                say(&lists.join("\n"));
                Instead::Done(0)
            }
        };
    };
    if name.to_string_lossy().starts_with('-') {
        return Instead::File;
    }
    let (projects, script) = if which.is_here() && !cli.if_present {
        match choose(name, around) {
            Ok(Choice::File) => return Instead::File,
            Ok(Choice::Script(project, script)) => (vec![project], script),
            Err(message) => return failed(&message),
        }
    } else {
        match which.projects(around) {
            Ok(projects) => (projects, name.to_string_lossy().into_owned()),
            Err(message) => return failed(&message),
        }
    };
    let mut arguments = cli.script[1..].to_vec();
    // As npm, which takes the first for itself.
    if let Some(at) = arguments.iter().position(|argument| argument == "--") {
        arguments.remove(at);
    }
    let how = How {
        installed: is_installed_wanted(cli, settings),
        ..How::default()
    };
    let watch = check(options, settings, around)
        .and_then(|()| watched(cli, options, &how))
        .map_err(|message| (USAGE, message));
    if let Ok(Some(watch)) = watch {
        return Instead::Watch(watch);
    }
    let result = watch
        .and_then(|_| {
            Run::new(&projects[0], &how, settings, around).map_err(|message| (1, message))
        })
        .map(|run| {
            workspaces::in_each(&projects, "error", |project| {
                if project.script(&script).is_none() {
                    return if cli.if_present {
                        Ok(0)
                    } else {
                        Err(missing(&script, project, ""))
                    };
                }
                run.of(project)?.all(&script, &arguments)
            })
        });
    Instead::Done(result.unwrap_or_else(|(code, message)| {
        eprintln!("error: {}", printable(&message));
        code
    }))
}

/// Whether `node` is the installed one in scripts.
fn is_installed_wanted(cli: &Cli, settings: &Settings) -> bool {
    // A script that runs others by this program keeps the `node` it has.
    let is_in_ours = || {
        let node = std::env::var_os("npm_node_execpath").map(PathBuf::from);
        node.is_some_and(|node| node.parent().is_some_and(second_name::is_own_place))
    };
    cli.installed_node || settings.run_installed_node && !cli.no_installed_node && !is_in_ours()
}

/// How to watch the script, if that is wanted.
fn watched(cli: &Cli, options: &[String], how: &How) -> Result<Option<Watch>, String> {
    let Some(mut watch) = cli.watching(options)? else {
        return Ok(None);
    };
    if cfg!(not(unix)) {
        return Err(
            "Scripts of package.json cannot be watched on Windows. Write `node --watch-path=PATH \
             FILE` into the script"
                .to_string(),
        );
    }
    if how.installed && watch.paths.is_empty() {
        return Err(format!(
            "--watch needs `bmux js` as the `node` of the script: the installed one does not tell \
             which files it loads. --watch-path=PATH names them, and {OPPOSITE} runs `bmux js`"
        ));
    }
    watch.arguments.insert(0, "run".to_string());
    watch.options = watch.arguments.len();
    let words = cli.script.iter();
    let words = words.map(|word| word.to_string_lossy().into_owned());
    watch.arguments.extend(words);
    watch.is_package_script = true;
    watch.trusts_no_script = false;
    Ok(Some(watch))
}

fn failed(message: &str) -> Instead {
    eprintln!("error: {}", printable(message));
    Instead::Done(1)
}

enum Choice {
    File,
    Script(Project, String),
}

/// What `name` is: a script before a file of that name, unless it looks like a file.
fn choose(name: &OsStr, around: &Around) -> Result<Choice, String> {
    let path = Path::new(name);
    let text = name.to_str();
    let has_directory =
        text.is_none_or(|text| text.contains('/') || cfg!(windows) && text.contains('\\'));
    let ending = path.extension().and_then(OsStr::to_str);
    let looks_like_file = has_directory || ending.is_some_and(|ending| ENDINGS.contains(&ending));
    let is_there = is_file(&around.directory.join(path));
    if looks_like_file && is_there {
        return Ok(Choice::File);
    }
    let project = match Project::find(&around.directory) {
        // It does not matter for a file.
        Err(_) if is_there || looks_like_file => return Ok(Choice::File),
        found => found.map_err(|error| error.to_string())?,
    };
    if let Some(project) = &project
        && let Some(name) = text
        && project.script(name).is_some()
    {
        return Ok(Choice::Script(project.clone(), name.to_string()));
    }
    // That a file is not there is said where it is read.
    if is_there || looks_like_file {
        return Ok(Choice::File);
    }
    let name = name.to_string_lossy();
    Err(project.map_or_else(
        || {
            format!(
                "There is no file '{}', and no package.json with scripts in this directory or \
                 above it",
                printable_line(&name)
            )
        },
        |project| missing(&name, &project, ", and no file of that name"),
    ))
}

/// Says that there is no script called `name`, and `more`.
pub fn missing(name: &str, project: &Project, more: &str) -> String {
    let name = printable_line(name);
    let place = project.directory.join("package.json");
    let mut text = format!(
        "There is no script '{name}' in {}{more}",
        printable_line(&place.to_string_lossy())
    );
    let close = project.suggestions(&name);
    if !close.is_empty() {
        let close: Vec<String> = close
            .iter()
            .map(|name| format!("'{}'", printable_line(name)))
            .collect();
        let _ = write!(text, ". Did you mean {}?", close.join(" or "));
    }
    let all = project.scripts().iter();
    let all: Vec<_> = all.map(|(name, _)| printable_line(name)).collect();
    if all.is_empty() {
        text.push_str("\nIt has no scripts");
    } else {
        let _ = write!(text, "\nIts scripts: {}", all.join(", "));
    }
    text
}

/// `run` alone: the scripts there are, unless standard input has a program.
fn list_instead(options: &[String], around: &Around) -> Instead {
    if !options.is_empty() {
        return Instead::File;
    }
    if !std::io::stdin().is_terminal() {
        match crate::read_input() {
            Ok(code) if code.trim().is_empty() => {}
            Ok(code) => return Instead::Input(code),
            Err(error) => return failed(&format!("Cannot read standard input: {error}")),
        }
    }
    match Project::find(&around.directory) {
        Err(error) => failed(&error.to_string()),
        Ok(None) => failed(
            "There is no package.json in this directory or above it. `bmux js` without `run` \
             opens a prompt",
        ),
        Ok(Some(project)) => {
            say(&listed(&project));
            Instead::Done(0)
        }
    }
}

pub fn listed(project: &Project) -> String {
    let name = project.label().unwrap_or_else(|| {
        let place = project.directory.join("package.json");
        place.to_string_lossy().into_owned()
    });
    let name = printable_line(&name);
    if project.scripts().is_empty() {
        return format!("There are no scripts in {name}\n");
    }
    let mut text = format!("Scripts in {name}, for `bmux js run NAME`:\n");
    for (name, script) in project.scripts() {
        let script = printable(script.trim());
        let script = script.replace('\n', "\n    ");
        let _ = write!(text, "  {}\n    {script}\n", printable_line(name));
    }
    text
}

/// Prints to standard output. Somebody who does not read it still gets the script.
pub fn say(text: &str) {
    let mut out = std::io::stdout().lock();
    let _ = out.write_all(text.as_bytes()).and_then(|()| out.flush());
}

/// Whether a script may run: it is started by a shell, which nothing restricts.
pub fn check(options: &[String], settings: &Settings, around: &Around) -> Result<(), String> {
    if let Some(option) = foreign(options) {
        let option = option.split('=').next().unwrap_or(option);
        let mut why = format!(
            "{option} cannot be used with a script of package.json, which runs in a shell that \
             does not know it. Give it to a file: `bmux js {option} … FILE`"
        );
        if option == "--max-heap" {
            why.push_str(", or set NODE_OPTIONS=--max-old-space-size=MB");
        }
        return Err(why);
    }
    settings.permissions(around)?;
    if settings.restricted && !settings.allow_child_process {
        return Err(wrong(
            "Scripts of package.json run in a shell, and access = \"restricted\" forbids to start \
             programs. allow_child_process = true allows it",
        ));
    }
    Ok(())
}

/// The first of `options` that is not for scripts.
fn foreign(options: &[String]) -> Option<&String> {
    let mut words = options.iter();
    while let Some(word) = words.next() {
        match word.as_str() {
            OPTION
            | OPPOSITE
            | "-ws"
            | "--workspaces"
            | "--include-workspace-root"
            | "--if-present"
            | "--watch"
            | "--watch-preserve-output" => {}
            "-w" | "--workspace" | "--watch-path" => {
                words.next();
            }
            joined
                if joined.starts_with("-w")
                    || joined.starts_with("--workspace=")
                    || joined.starts_with("--watch-path=") => {}
            _ => return Some(word),
        }
    }
    None
}

/// How scripts run.
#[derive(Default)]
pub struct How {
    /// `node` is the installed one.
    pub installed: bool,
    /// Nothing is printed before a script.
    pub silent: bool,
}

/// What the scripts of one run share.
pub struct Run<'a> {
    project: &'a Project,
    /// What the commands of the scripts are looked for in: this, those of the project, the rest.
    first: Option<PathBuf>,
    rest: Vec<PathBuf>,
    path: OsString,
    variables: Vec<(OsString, OsString)>,
    foreground: Foreground,
    signals: Signals,
    /// The script is watched.
    job: Option<Job>,
    silent: bool,
}

impl<'a> Run<'a> {
    pub fn new(
        project: &'a Project,
        how: &How,
        settings: &Settings,
        around: &Around,
    ) -> Result<Self, String> {
        let (node, first) = if how.installed {
            let node = installed::find(around);
            let node = node.ok_or_else(|| {
                format!("There is no `node` in PATH, which {OPTION} or {SETTING} = true asks for")
            })?;
            (node, None)
        } else {
            let node = own_node(settings)?;
            let first = node.parent().map(Path::to_path_buf);
            (node, first)
        };
        let mut rest = installed::path_without_ours();
        if !how.installed
            && let Some(data) = data_directory(settings)
        {
            rest.extend(second_name::find_managers(&data));
        }
        // It runs scripts by their names, too: what looks here for npm does that.
        let own = settings.data.as_deref().and_then(second_name::find);
        let own = own.map_or_else(std::env::current_exe, Ok);
        let own = own.map_or_else(|_| PathBuf::from("bmux-js"), usual_path);
        let system = match std::env::consts::OS {
            "macos" => "darwin",
            "windows" => "win32",
            system => system,
        };
        let machine = match std::env::consts::ARCH {
            "x86_64" => "x64",
            "aarch64" => "arm64",
            machine => machine,
        };
        let agent = format!(
            "bmux/{} npm/? node/{NODE_VERSION} {system} {machine}",
            env!("CARGO_PKG_VERSION")
        );
        let mut variables: Vec<(OsString, OsString)> = [
            ("INIT_CWD", around.directory.clone().into()),
            ("NODE", node.clone().into()),
            ("npm_node_execpath", node.into()),
            ("npm_execpath", own.into()),
            ("npm_config_user_agent", agent.into()),
        ]
        .map(|(name, value)| (name.into(), value))
        .into();
        if how.silent {
            // For npm in the script, as npm tells it.
            variables.push(("npm_config_loglevel".into(), "silent".into()));
        }
        let foreground = Foreground::default();
        let job = Job::asked_for();
        Self {
            project,
            first,
            rest,
            path: OsString::new(),
            variables,
            signals: relay(&foreground, job.clone()),
            foreground,
            job,
            silent: how.silent,
        }
        .of(project)
    }

    /// The same for scripts of another project.
    pub fn of<'b>(&self, project: &'b Project) -> Result<Run<'b>, String> {
        let path = project
            .path(self.first.as_deref(), &self.rest)
            .map_err(|error| error.to_string())?;
        Ok(Run {
            project,
            first: self.first.clone(),
            rest: self.rest.clone(),
            path,
            variables: self.variables.clone(),
            foreground: self.foreground.clone(),
            signals: self.signals.clone(),
            job: self.job.clone(),
            silent: self.silent,
        })
    }

    /// Runs the script `name` with those that belong before and after it, until one fails.
    pub fn all(&self, name: &str, arguments: &[OsString]) -> Result<u8, String> {
        let events = [
            (format!("pre{name}"), &[][..]),
            (name.to_string(), arguments),
            (format!("post{name}"), &[]),
        ];
        for (event, arguments) in events {
            let script = self.project.script(&event);
            let Some(script) = script.filter(|script| !script.is_empty()) else {
                continue;
            };
            let exit = self.one(&event, script, arguments)?;
            if exit != Exit::Code(0) {
                return Ok(exit_code(exit, &self.signals));
            }
        }
        Ok(0)
    }

    fn one(&self, event: &str, script: &str, arguments: &[OsString]) -> Result<Exit, String> {
        if !self.silent {
            say(&banner(self.project, event, script, arguments));
        }
        let directory = &self.project.directory;
        self.start(event, script, arguments, directory, "run")
    }

    /// Runs `name`, a command of a package, in `directory`, as `npm exec` does.
    pub fn command(
        &self,
        name: &str,
        arguments: &[OsString],
        directory: &Path,
    ) -> Result<u8, String> {
        let exit = self.start("npx", name, arguments, directory, "exec")?;
        Ok(exit_code(exit, &self.signals))
    }

    fn start(
        &self,
        event: &str,
        script: &str,
        arguments: &[OsString],
        directory: &Path,
        command_of_npm: &str,
    ) -> Result<Exit, String> {
        let line = command_line(script, arguments, &self.path, directory);
        let mut command = shell_in_foreground(&line);
        command.current_dir(directory);
        // Of a script around this one, whose package may be another.
        for (name, _) in std::env::vars_os() {
            let lower = name.to_string_lossy().to_ascii_lowercase();
            if lower.starts_with("npm_package_") || lower.starts_with("npm_lifecycle_") {
                command.env_remove(name);
            }
        }
        command
            .envs(self.project.variables(event, script))
            .envs(self.variables.iter().cloned())
            .env("PATH", &self.path)
            .env("npm_command", command_of_npm)
            .env_remove(job::VARIABLE);
        let mut run = || self.foreground.run(&mut command);
        let exit = match &self.job {
            None => run(),
            Some(job) => match job.run(run) {
                // What watches it ends then, too.
                Ok(_) if job.is_interrupted() => Ok(Exit::Signal(INTERRUPT)),
                exit => exit,
            },
        };
        exit.map_err(|error| format!("The script '{event}' cannot be started: {error}"))
    }
}

/// The link called `node` to this program.
fn own_node(settings: &Settings) -> Result<PathBuf, String> {
    let failed = |why: &str| {
        format!(
            "bmux js cannot stand in for `node`, so no script runs: {why}. With --installed-node \
             it is the installed Node"
        )
    };
    let data = data_directory(settings).ok_or_else(|| failed("there is no home directory"))?;
    let place = data.join("js").join("names");
    let place = place.display();
    match second_name::find_node(&data) {
        Ok(Some(node)) => Ok(usual_path(node)),
        Ok(None) => Err(failed(&format!(
            "others can write to {place}, or something else is in there"
        ))),
        Err(error) => Err(failed(&format!(
            "a link in {place} cannot be made: {error}"
        ))),
    }
}

/// What npm prints before a script.
fn banner(project: &Project, event: &str, script: &str, arguments: &[OsString]) -> String {
    let mut text = String::from("\n> ");
    if let Some(label) = project.label() {
        let _ = write!(text, "{} ", printable_line(&label));
    }
    let script = printable(script.trim()).replace('\n', "\n> ");
    let _ = write!(text, "{}\n> {script}", printable_line(event));
    for argument in arguments {
        let argument = argument.to_string_lossy();
        let _ = write!(text, " {}", printable(&argument));
    }
    text.push_str("\n\n");
    text
}

/// Passes the signals that end programs on to what runs in `foreground`.
/// A `job` hears of them first.
pub fn relay(foreground: &Foreground, job: Option<Job>) -> Signals {
    /// Ctrl-Break on Windows, `SIGTERM` elsewhere.
    const OTHER: i32 = if cfg!(windows) { 21 } else { 15 };
    let signals = Signals::default();
    let foreground = foreground.clone();
    // Without a thread they do what they do to any program.
    let mut numbers = vec![INTERRUPT, OTHER];
    if job.is_some() {
        numbers.extend(Job::SIGNALS);
    }
    let _ = signals.relay(&numbers, move |number| {
        if job.as_ref().is_none_or(|job| job.heard(number)) {
            foreground.pass_on(number);
        }
    });
    signals
}

/// The exit code for the end of a script. If a signal ended it, that ends this process, too.
pub fn exit_code(exit: Exit, signals: &Signals) -> u8 {
    match exit {
        Exit::Code(code) => match u8::try_from(code & 0xff) {
            // Windows has more, and none of them is success.
            Ok(0) | Err(_) if code != 0 => 1,
            code => code.unwrap_or(1),
        },
        Exit::Signal(number) => {
            // HUP, INT, KILL, PIPE, ALRM, TERM: those that leave no dump.
            if cfg!(unix) && [1, 2, 9, 13, 14, 15].contains(&number) {
                signals.end_by(number);
            }
            u8::try_from(128 + number).unwrap_or(1)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exit_codes_that_do_not_fit_are_no_success() {
        let signals = Signals::default();
        for (code, expected) in [(0, 0), (3, 3), (255, 255), (256, 1), (-1, 255), (0x300, 1)] {
            assert_eq!(exit_code(Exit::Code(code), &signals), expected, "{code}");
        }
        assert_eq!(exit_code(Exit::Signal(11), &signals), 139);
    }

    #[test]
    fn options_go_before_the_setting_for_the_installed_node() {
        let is_wanted = |options: &[&str], setting| {
            let words = ["bmux js", "run"].iter().chain(options).chain(&["dev"]);
            let cli = Cli::parse(words.map(OsString::from))?;
            let settings = Settings {
                run_installed_node: setting,
                ..Settings::default()
            };
            Ok::<_, bmux_cli_args::Error>(is_installed_wanted(&cli, &settings))
        };
        for (options, setting, expected) in [
            (&[][..], false, false),
            (&[], true, true),
            (&[OPTION], false, true),
            (&[OPPOSITE], true, false),
            (&[OPPOSITE], false, false),
        ] {
            assert_eq!(
                is_wanted(options, setting).unwrap(),
                expected,
                "{options:?}"
            );
        }
        assert!(is_wanted(&[OPTION, OPPOSITE], false).is_err());
    }

    #[test]
    fn only_the_option_for_scripts_goes_with_one() {
        let around = Around {
            home: Some("/home/me".into()),
            directory: "/work".into(),
        };
        let check = |options: &[&str], settings: &Settings| {
            let options: Vec<String> = options.iter().map(ToString::to_string).collect();
            check(&options, settings, &around)
        };
        let open = Settings::default();
        assert_eq!(check(&[], &open), Ok(()));
        assert_eq!(check(&[OPTION], &open), Ok(()));
        let watch = ["--watch", OPPOSITE, "--watch-path", "a", "--watch-path=b"];
        assert_eq!(check(&watch, &open), Ok(()));
        for option in [
            "--permission",
            "--allow-net",
            "--time-limit=3",
            "--max-heap",
        ] {
            let error = check(&[OPTION, option], &open).unwrap_err();
            let name = option.split('=').next().unwrap();
            assert!(
                error.starts_with(&format!("{name} cannot be used")),
                "{error}"
            );
        }
        let mut closed = Settings {
            restricted: true,
            ..Settings::default()
        };
        let error = check(&[], &closed).unwrap_err();
        assert!(error.contains("bmux.toml"), "{error}");
        closed.allow_child_process = true;
        assert_eq!(check(&[], &closed), Ok(()));
        let odd = Settings {
            allow_net: true,
            ..Settings::default()
        };
        assert!(check(&[], &odd).is_err());
    }
}
