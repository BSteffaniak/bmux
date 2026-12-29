//! npm, npx, yarn and pnpm where there are none.
//!
//! Scripts of a `package.json` often call them only to run another script or an installed command.
//! `bmux js run NAME` can do that itself, so it is called by their names, too: in a directory at the
//! end of `PATH`, which only counts if none is installed. What needs more ends with one line that
//! says so.

use std::ffi::{OsStr, OsString};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use bmux_cli_output::{printable, printable_line};
use bmux_js_host::Signals;
use bmux_js_install::{Project, Workspaces};

use crate::run_script::{self, How, Run};
use crate::settings::{Around, Settings};
use crate::workspaces::{Which, found, in_each, unknown};
use crate::{install, is_file};

/// A name by which this program is called.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Manager {
    Npm,
    Npx,
    Yarn,
    Pnpm,
}

/// Commands of yarn and pnpm that a script of the same name does not replace.
const COMMANDS: [&str; 75] = [
    "add",
    "approve-builds",
    "audit",
    "autoclean",
    "bin",
    "cache",
    "cat-file",
    "cat-index",
    "check",
    "ci",
    "completion",
    "config",
    "constraints",
    "create",
    "dedupe",
    "deploy",
    "dlx",
    "doctor",
    "env",
    "explain",
    "fetch",
    "generate-lock-entry",
    "global",
    "help",
    "i",
    "import",
    "info",
    "init",
    "install",
    "la",
    "licenses",
    "link",
    "list",
    "ll",
    "ln",
    "login",
    "logout",
    "ls",
    "multi",
    "node",
    "npm",
    "outdated",
    "owner",
    "pack",
    "patch",
    "patch-commit",
    "plugin",
    "policies",
    "prune",
    "publish",
    "rb",
    "rebuild",
    "recursive",
    "remove",
    "rm",
    "root",
    "self-update",
    "server",
    "set",
    "setup",
    "store",
    "tag",
    "team",
    "un",
    "uninstall",
    "unlink",
    "unplug",
    "up",
    "update",
    "upgrade",
    "upgrade-interactive",
    "version",
    "why",
    "workspace",
    "workspaces",
];

/// What it is asked for.
#[derive(Debug, PartialEq, Eq)]
enum Wish {
    /// The names of all scripts.
    List,
    Script(String, Vec<OsString>),
    /// A command that a package brought.
    Command(String, Vec<OsString>),
    /// A script, or such a command.
    Either(String, Vec<OsString>),
    /// What the lock file lists, with these options.
    Install(Vec<OsString>),
}

/// Which packages it is for.
#[derive(Debug, PartialEq, Eq)]
enum Place {
    /// As the options of npm say.
    Npm(Which),
    /// The workspace of this name, for yarn.
    YarnOne(String),
    YarnAll,
    /// The packages of these names in `pnpm-workspace.yaml`, or without one, all but the root.
    Pnpm(Vec<String>),
    PnpmRoot,
}

impl Default for Place {
    /// The nearest.
    fn default() -> Self {
        Self::Npm(Which::default())
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Call {
    wish: Wish,
    place: Place,
    silent: bool,
    /// A script that is not there is no error.
    if_present: bool,
}

impl Manager {
    pub const ALL: [Self; 4] = [Self::Npm, Self::Npx, Self::Yarn, Self::Pnpm];

    pub const fn name(self) -> &'static str {
        match self {
            Self::Npm => "npm",
            Self::Npx => "npx",
            Self::Yarn => "yarn",
            Self::Pnpm => "pnpm",
        }
    }

    /// The first argument that stands for the name.
    pub const fn option(self) -> &'static str {
        match self {
            Self::Npm => "--as-npm",
            Self::Npx => "--as-npx",
            Self::Yarn => "--as-yarn",
            Self::Pnpm => "--as-pnpm",
        }
    }

    pub fn of_option(option: &OsStr) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|manager| option == manager.option())
    }

    /// Does what it can of what the program of that name does; returns the exit code.
    pub fn run(
        self,
        arguments: &[OsString],
        settings: &Settings,
        around: &Around,
        watch: impl FnOnce(Arc<AtomicBool>, Signals),
    ) -> u8 {
        let done = self.parse(arguments).and_then(|mut call| {
            // Of the npm around it.
            call.silent |=
                std::env::var_os("npm_config_loglevel").is_some_and(|level| level == "silent");
            self.fulfil(&call, settings, around, watch)
        });
        done.unwrap_or_else(|why| {
            eprintln!("{}: {}", self.name(), printable(&why));
            1
        })
    }

    fn fulfil(
        self,
        call: &Call,
        settings: &Settings,
        around: &Around,
        watch: impl FnOnce(Arc<AtomicBool>, Signals),
    ) -> Result<u8, String> {
        let projects = self.projects(&call.place, around)?;
        let Some(first) = projects.first() else {
            println!("No projects matched the filters");
            return Ok(0);
        };
        let is_here = call.place == Place::default();
        if let Wish::Install(options) = &call.wish {
            return self.install(options, first, settings, watch);
        }
        if call.wish == Wish::List {
            let lists: Vec<String> = projects.iter().map(run_script::listed).collect();
            run_script::say(&lists.join("\n"));
            return Ok(0);
        }
        // pnpm leaves out the packages that have no such script.
        let is_pnpm = matches!(call.place, Place::Pnpm(_));
        if is_pnpm
            && let Wish::Script(name, _) | Wish::Either(name, _) = &call.wish
            && projects.iter().all(|one| one.script(name).is_none())
        {
            if !call.if_present {
                let name = printable_line(name);
                println!("None of the selected packages has a \"{name}\" script");
            }
            return Ok(0);
        }
        run_script::check(&[], settings, around)?;
        let how = How {
            silent: call.silent,
            ..How::default()
        };
        let run = Run::new(first, &how, settings, around)?;
        let script = |project: &Project, name: &str, arguments: &[OsString]| {
            if project.script(name).is_none() {
                if call.if_present || is_pnpm {
                    return Ok(0);
                }
                return Err(run_script::missing(name, project, ""));
            }
            run.of(project)?.all(name, arguments)
        };
        let command = |project: &Project, name: &str, arguments: &[OsString]| {
            if !has_command(project, name) {
                return Err(self.not_there(name));
            }
            let directory = if is_here {
                &around.directory
            } else {
                &project.directory
            };
            run.of(project)?.command(name, arguments, directory)
        };
        let one = |project: &Project| match &call.wish {
            Wish::Script(name, arguments) => script(project, name, arguments),
            Wish::Command(name, arguments) => command(project, name, arguments),
            Wish::Either(name, arguments) => {
                if project.script(name).is_none() && has_command(project, name) {
                    command(project, name, arguments)
                } else {
                    script(project, name, arguments)
                }
            }
            Wish::List | Wish::Install(_) => Ok(0),
        };
        if matches!(call.place, Place::Npm(_)) {
            return Ok(in_each(&projects, self.name(), one));
        }
        // yarn and pnpm end with the first that fails.
        for project in &projects {
            let code = one(project)?;
            if code != 0 {
                return Ok(code);
            }
        }
        Ok(0)
    }

    /// The packages it is for.
    fn projects(self, place: &Place, around: &Around) -> Result<Vec<Project>, String> {
        let from_pnpm = || {
            let found = Workspaces::find_for_pnpm(&around.directory);
            found.map_err(|error| error.to_string())?.ok_or_else(|| {
                format!(
                    "There is no pnpm-workspace.yaml in this directory or above it. Without one, \
                     this needs {}",
                    self.itself()
                )
            })
        };
        match place {
            Place::Npm(which) => which.projects(around),
            Place::YarnOne(name) => {
                let mut all = found(around)?;
                let one = all.members.iter();
                let at = one.clone().position(|one| one.short_name() == *name);
                at.map(|at| vec![all.members.swap_remove(at)])
                    .ok_or_else(|| unknown(name, &all))
            }
            Place::YarnAll => {
                let all = found(around)?.members;
                if all.is_empty() {
                    return Err("There are no workspaces".to_string());
                }
                Ok(all)
            }
            Place::PnpmRoot => Ok(vec![from_pnpm()?.root]),
            Place::Pnpm(names) => {
                let all = from_pnpm()?;
                let chosen: Vec<&Project> = if names.is_empty() {
                    all.members.iter().collect()
                } else {
                    let is_chosen = |one: &&Project| {
                        let mut found = names.iter().filter_map(|name| all.called(name));
                        found.any(|chosen| chosen.directory == one.directory)
                    };
                    all.members.iter().filter(is_chosen).collect()
                };
                Ok(Workspaces::sorted(&chosen).into_iter().cloned().collect())
            }
        }
    }

    fn install(
        self,
        options: &[OsString],
        project: &Project,
        settings: &Settings,
        watch: impl FnOnce(Arc<AtomicBool>, Signals),
    ) -> Result<u8, String> {
        let directory = &project.directory;
        let locks = ["package-lock.json", "npm-shrinkwrap.json"];
        if !locks.iter().any(|lock| is_file(&directory.join(lock))) {
            return Err(format!(
                "There is no package-lock.json in {}, and to choose versions needs {}",
                printable_line(&directory.to_string_lossy()),
                self.itself()
            ));
        }
        let mut arguments = vec![OsString::from(self.name())];
        arguments.extend(options.iter().cloned());
        Ok(install::run(arguments, settings, directory, watch))
    }

    /// What is missing.
    const fn itself(self) -> &'static str {
        match self {
            Self::Npm | Self::Npx => {
                "npm itself, which is not installed (it comes with Node, https://nodejs.org)"
            }
            Self::Yarn => "yarn itself, which is not installed and needs an installed Node",
            Self::Pnpm => "pnpm itself, which is not installed and needs an installed Node",
        }
    }

    fn beyond(self, what: &str) -> String {
        format!(
            "'{} {}' needs {}",
            self.name(),
            printable_line(what),
            self.itself()
        )
    }

    fn not_there(self, name: &str) -> String {
        format!(
            "There is no command '{}' in node_modules/.bin, and to get it needs {}",
            printable_line(name),
            self.itself()
        )
    }

    fn parse(self, arguments: &[OsString]) -> Result<Call, String> {
        match self {
            Self::Npm => self.parse_npm(arguments),
            Self::Npx => self.parse_npx(arguments),
            Self::Yarn | Self::Pnpm => self.parse_other(arguments),
        }
    }

    /// npm takes its options anywhere before `--`.
    fn parse_npm(self, arguments: &[OsString]) -> Result<Call, String> {
        let mut parts = arguments.splitn(2, |argument| argument == "--");
        let before = parts.next().unwrap_or_default();
        let after = parts.next().unwrap_or_default();
        let (mut silent, mut if_present) = (false, false);
        let (mut words, mut others) = (Vec::new(), Vec::new());
        let mut which = Which::default();
        let mut before = before.iter();
        while let Some(argument) = before.next() {
            match argument.to_str() {
                Some("-w" | "--workspace") => which.named.push(text_of(before.next().cloned())),
                Some(option) if option.starts_with("--workspace=") => {
                    let (_, name) = option.split_once('=').unwrap_or_default();
                    which.named.push(name.to_string());
                }
                Some("-ws" | "--workspaces" | "--workspaces=true") => which.all = true,
                Some("--no-workspaces" | "--workspaces=false") => which.all = false,
                Some("--include-workspace-root" | "--include-workspace-root=true") => {
                    which.with_root = true;
                }
                Some("-s" | "--silent" | "--loglevel=silent") => silent = true,
                Some("--if-present") => if_present = true,
                Some(option) if option.starts_with('-') && option != "-" => others.push(option),
                _ => words.push(argument.clone()),
            }
        }
        words.extend(after.iter().cloned());
        let mut words = words.into_iter();
        let command = text_of(words.next());
        let mut rest: Vec<OsString> = words.collect();
        let wish = match command.as_str() {
            "run" | "run-script" if rest.is_empty() => Wish::List,
            "run" | "run-script" => Wish::Script(text_of(Some(rest.remove(0))), rest),
            "test" | "t" | "tst" => Wish::Script("test".into(), rest),
            "start" | "stop" | "restart" => Wish::Script(command, rest),
            "exec" | "x" if !rest.is_empty() => {
                others.retain(|option| !IS_ABOUT_FETCHING.contains(option));
                Wish::Command(text_of(Some(rest.remove(0))), rest)
            }
            "ci" | "install" | "i" if rest.is_empty() => {
                // Nothing is told of these anyway.
                others.retain(|option| !["--no-audit", "--no-fund"].contains(option));
                let is_known =
                    |option: &str| option == "--ignore-scripts" || option.starts_with("--omit=");
                let (known, unknown) = others.into_iter().partition(|option| is_known(option));
                others = unknown;
                let known: Vec<&str> = known;
                Wish::Install(known.into_iter().map(OsString::from).collect())
            }
            _ => {
                let first = others.first().copied().unwrap_or_default();
                let what = if command.is_empty() { first } else { &command };
                return Err(self.beyond(what));
            }
        };
        let place = Place::Npm(which);
        if matches!(wish, Wish::Install(_)) && place != Place::default() {
            others.push("--workspace");
        }
        if let Some(option) = others.first() {
            let mut why = format!("The option {option} needs {}", self.itself());
            if matches!(wish, Wish::Script(..) | Wish::Command(..)) {
                why.push_str(". If it is for the script, it belongs after '--'");
            }
            return Err(why);
        }
        Ok(Call {
            wish,
            place,
            silent,
            if_present,
        })
    }

    /// npx takes its options before the command.
    fn parse_npx(self, arguments: &[OsString]) -> Result<Call, String> {
        let mut rest = arguments.iter();
        let mut name = String::new();
        for argument in rest.by_ref() {
            let word = argument.to_string_lossy();
            if word == "--" || IS_ABOUT_FETCHING.contains(&&*word) {
                continue;
            }
            if word.starts_with('-') {
                return Err(self.beyond(&word));
            }
            name = word.into_owned();
            break;
        }
        if name.is_empty() {
            return Err(self.beyond(""));
        }
        let mut rest: Vec<OsString> = rest.cloned().collect();
        if rest.first().is_some_and(|word| word == "--") {
            rest.remove(0);
        }
        Ok(Call {
            wish: Wish::Command(name, rest),
            place: Place::default(),
            silent: false,
            if_present: false,
        })
    }

    /// Makes `place` all packages of pnpm, or adds that called `name`.
    fn widen(self, place: &mut Place, name: Option<String>) -> Result<(), String> {
        if let Some(name) = &name
            && (name.is_empty()
                || name.starts_with(['.', '/', '!'])
                || name.contains("...")
                || name.contains(['*', '{', '}', '[', ']', '^', '\\']))
        {
            return Err(format!(
                "The filter '{}' needs {}. bmux js only knows names of packages there",
                printable_line(name),
                self.itself()
            ));
        }
        match place {
            Place::Pnpm(names) => names.extend(name),
            Place::PnpmRoot => return Err(self.beyond("--workspace-root --filter")),
            _ => *place = Place::Pnpm(name.into_iter().collect()),
        }
        Ok(())
    }

    /// yarn and pnpm hand on all that follows the name.
    fn parse_other(self, arguments: &[OsString]) -> Result<Call, String> {
        let is_pnpm = self == Self::Pnpm;
        let (mut silent, mut if_present) = (false, false);
        let mut place = Place::default();
        let mut verb = String::new();
        let mut words = arguments.iter();
        let mut name = None;
        while let Some(argument) = words.next() {
            let word = argument.to_string_lossy();
            match &*word {
                "-s" | "--silent" => silent = true,
                "--if-present" => if_present = true,
                "workspace" if !is_pnpm && verb.is_empty() && place == Place::default() => {
                    place = Place::YarnOne(text_of(words.next().cloned()));
                }
                "workspaces" if !is_pnpm && verb.is_empty() && place == Place::default() => {
                    // Of a later yarn there is `foreach`, which has its own options.
                    if words.as_slice().first().is_none_or(|next| next != "run") {
                        return Err(self.beyond(&word));
                    }
                    place = Place::YarnAll;
                }
                "-r" | "--recursive" if is_pnpm => self.widen(&mut place, None)?,
                "recursive" if is_pnpm && verb.is_empty() => self.widen(&mut place, None)?,
                "--filter" | "-F" if is_pnpm => {
                    self.widen(&mut place, Some(text_of(words.next().cloned())))?;
                }
                option if is_pnpm && option.starts_with("--filter=") => {
                    let (_, name) = option.split_once('=').unwrap_or_default();
                    self.widen(&mut place, Some(name.to_string()))?;
                }
                "-w" | "--workspace-root" if is_pnpm && place == Place::default() => {
                    place = Place::PnpmRoot;
                }
                // They run one after the other, and nothing comes in between.
                "--stream" | "--aggregate-output" if is_pnpm => {}
                option if is_pnpm && option.starts_with("--workspace-concurrency=") => {}
                "--parallel" if is_pnpm => {
                    return Err(format!(
                        "bmux js runs one script after the other, so --parallel needs {}",
                        self.itself()
                    ));
                }
                // pnpm also has patterns of names.
                option if option.starts_with(['-', '/']) => return Err(self.beyond(&word)),
                "run" | "run-script" | "exec" if verb.is_empty() => verb = word.into_owned(),
                _ => {
                    name = Some(word.into_owned());
                    break;
                }
            }
        }
        let mut rest: Vec<OsString> = words.cloned().collect();
        // pnpm hands that on, too.
        if self == Self::Yarn && rest.first().is_some_and(|word| word == "--") {
            rest.remove(0);
        }
        let wish = match (verb.as_str(), name) {
            ("run" | "run-script", None) => Wish::List,
            ("exec", Some(name)) => Wish::Command(name, rest),
            (_, None) => return Err(self.beyond(&verb)),
            ("", Some(name)) if COMMANDS.contains(&name.as_str()) => return Err(self.beyond(&name)),
            ("", Some(name)) if self == Self::Pnpm && name == "t" => {
                Wish::Script("test".into(), rest)
            }
            // Only yarn's `run` looks for commands, too.
            ("run" | "run-script", Some(name)) if self == Self::Pnpm => Wish::Script(name, rest),
            (_, Some(name)) => Wish::Either(name, rest),
        };
        Ok(Call {
            wish,
            place,
            silent,
            if_present,
        })
    }
}

/// Options of npx that say whether to ask, and that nothing is fetched. Here nothing ever is.
const IS_ABOUT_FETCHING: [&str; 6] = ["-y", "--yes", "--no", "--no-install", "-q", "--quiet"];

fn text_of(word: Option<OsString>) -> String {
    word.unwrap_or_default().to_string_lossy().into_owned()
}

/// Whether a package brought the command `name`, which has nothing in it that a shell would mind.
fn has_command(project: &Project, name: &str) -> bool {
    let is_plain = name.starts_with(|first: char| first.is_ascii_alphanumeric())
        && name
            .chars()
            .all(|one| one.is_ascii_alphanumeric() || "-_.".contains(one));
    let file = if cfg!(windows) {
        format!("{name}.cmd")
    } else {
        name.to_string()
    };
    let place = Path::new("node_modules").join(".bin").join(file);
    is_plain
        && project
            .directory
            .ancestors()
            .any(|above| is_file(&above.join(&place)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(line: &str) -> Result<Call, String> {
        let mut words = line.split_whitespace();
        let name = words.next().unwrap();
        let mut all = Manager::ALL.into_iter();
        let manager = all.find(|manager| manager.name() == name).unwrap();
        manager.parse(&words.map(OsString::from).collect::<Vec<_>>())
    }

    fn words(line: &str) -> Vec<OsString> {
        line.split_whitespace().map(OsString::from).collect()
    }

    #[test]
    fn scripts_and_commands_are_found_in_the_arguments() {
        let script = |name: &str, rest| Wish::Script(name.into(), words(rest));
        let command = |name: &str, rest| Wish::Command(name.into(), words(rest));
        let either = |name: &str, rest| Wish::Either(name.into(), words(rest));
        for (line, wish) in [
            ("npm run", Wish::List),
            ("npm run a", script("a", "")),
            ("npm run-script a b -- -c -- d", script("a", "b -c -- d")),
            ("npm t -- -u", script("test", "-u")),
            ("npm test", script("test", "")),
            ("npm start x", script("start", "x")),
            ("npm stop", script("stop", "")),
            ("npm exec -- tsc -p x", command("tsc", "-p x")),
            ("npm x --no tsc", command("tsc", "")),
            ("npm ci", Wish::Install(words(""))),
            (
                "npm i --no-audit --omit=dev --ignore-scripts",
                Wish::Install(words("--omit=dev --ignore-scripts")),
            ),
            ("npx tsc -p x", command("tsc", "-p x")),
            ("npx --no-install tsc -- --y", command("tsc", "--y")),
            ("yarn a --b -s", either("a", "--b -s")),
            ("yarn run a -- --b", either("a", "--b")),
            ("yarn exec tsc x", command("tsc", "x")),
            ("yarn run", Wish::List),
            ("pnpm a -- --b", either("a", "-- --b")),
            ("pnpm run a --b", script("a", "--b")),
            ("pnpm t", script("test", "")),
        ] {
            assert_eq!(parse(line).map(|call| call.wish), Ok(wish), "{line}");
        }
        for line in ["npm run -s a", "npm --silent run a", "yarn -s a"] {
            assert!(parse(line).unwrap().silent, "{line}");
        }
        assert!(!parse("npm run a -- -s").unwrap().silent);
        assert!(parse("npm run a --if-present").unwrap().if_present);
    }

    #[test]
    fn workspaces_are_named_as_each_program_does() {
        let which = |named: &str, all, with_root| {
            let named = named.split_whitespace().map(str::to_string).collect();
            Place::Npm(Which {
                named,
                all,
                with_root,
            })
        };
        let pnpm =
            |names: &str| Place::Pnpm(names.split_whitespace().map(str::to_string).collect());
        for (line, place) in [
            ("npm run a", Place::default()),
            ("npm run a -- -w b", Place::default()),
            ("npm run -w a b", which("a", false, false)),
            (
                "npm run b --workspace=a -w ./c",
                which("a ./c", false, false),
            ),
            (
                "npm test -ws --include-workspace-root",
                which("", true, true),
            ),
            ("npm run a --workspaces --no-workspaces", Place::default()),
            ("npm exec -w a -- tool -w b", which("a", false, false)),
            ("yarn workspace a run b", Place::YarnOne("a".into())),
            ("yarn workspace @s/a b", Place::YarnOne("@s/a".into())),
            ("yarn workspaces run b", Place::YarnAll),
            ("yarn b workspace c", Place::default()),
            ("pnpm -r b", pnpm("")),
            ("pnpm -r --workspace-concurrency=1 run b", pnpm("")),
            ("pnpm recursive run b", pnpm("")),
            ("pnpm --filter a -F @s/b run b", pnpm("a @s/b")),
            ("pnpm run --filter=a b --filter c", pnpm("a")),
            ("pnpm -w run b", Place::PnpmRoot),
        ] {
            assert_eq!(parse(line).map(|call| call.place), Ok(place), "{line}");
        }
    }

    #[test]
    fn what_needs_the_program_itself_says_so() {
        for line in [
            "npm",
            "npm publish",
            "npm install a",
            "npm i -g",
            "npm audit",
            "npm --version",
            "npm ci -w a",
            "npm run a --prefix=b",
            "npm exec",
            "npx",
            "npx -p a b",
            "yarn",
            "yarn install",
            "yarn add a",
            "yarn --cwd a b",
            "yarn workspaces foreach run a",
            "pnpm -r publish",
            "pnpm --parallel -r build",
            "pnpm --filter ./a build",
            "pnpm --filter a... build",
            "pnpm --filter=!a build",
            "pnpm --no-bail -r build",
            "pnpm run /a/",
            "pnpm publish",
            "pnpm workspaces",
        ] {
            let why = parse(line).unwrap_err();
            assert!(why.contains("which is not installed"), "{line}: {why}");
            assert_eq!(why.lines().count(), 1, "{line}");
        }
        let why = parse("npm run a --fix").unwrap_err();
        assert!(why.ends_with("it belongs after '--'"), "{why}");
    }
}
