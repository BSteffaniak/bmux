use std::ffi::OsString;
use std::time::Duration;

use bmux_cli_args::{Args as _, Command, Error, Parser};
use bmux_js_host::{Access, Limits, Place, Ports, Watch};

use crate::node;
use crate::settings::{Around, Settings};

/// The value of `--allow-listen` without a port.
const ANY: &str = "*";

bmux_cli_args::args! {
#[derive(Debug)]
pub struct Cli {
    /// Run CODE instead of a file.
    pub eval: Option<String> [.long().short().value_name("CODE").allow_hyphen_values(true).conflicts_with("print")],
    /// Run CODE and print its value.
    pub print: Option<String> [.long().short().value_name("CODE").allow_hyphen_values(true)],
    /// Memory the script may use, in megabytes; 0 for no bound.
    pub max_heap: u32 [.long().value_name("MB").default_value("1024")],
    /// Stop the script after this long, waiting included.
    pub time_limit: Option<f64> [.long().value_name("SECONDS")],
    /// Stop the script when it runs this long without returning to the event loop.
    pub turn_limit: Option<f64> [.long().value_name("SECONDS")],
    /// Restrict what the script may reach: no files but its own, no network, no servers, no other processes, unless allowed below or by `access` in the settings.
    pub permission: bool [.long()],
    /// Let a restricted script read PATH and what is in it; '*' for everything. Can be repeated, as the next.
    pub allow_fs_read: Vec<String> [.long().value_name("PATH").allow_hyphen_values(true)],
    /// Let a restricted script change, create and delete PATH and what is in it; '*' for everything.
    pub allow_fs_write: Vec<String> [.long().value_name("PATH").allow_hyphen_values(true)],
    /// Let a restricted script use the network.
    pub allow_net: bool [.long()],
    /// Let a restricted script be a server on PORT, or without one, on any. Can be repeated.
    pub allow_listen: Vec<String> [.long().value_name("PORT").num_args(0, 1).require_equals(true).default_missing_value(ANY)],
    /// Let a restricted script run programs and act on other processes.
    pub allow_child_process: bool [.long()],
    /// Let a restricted script run others on threads, which may do what it may.
    pub allow_worker: bool [.long()],
    /// Show in the stacks of errors where code comes from that has a source map.
    pub enable_source_maps: bool [.long()],
    /// Let NAME hold, too, where a `package.json` chooses files by conditions, in `exports` and `imports`. Can be repeated.
    pub conditions: Vec<String> [.long().short_named('C').value_name("NAME")],
    /// Run FILE again whenever a file changes that it loads, or `run NAME` for those that `bmux js` loads in it.
    pub watch: bool [.long()],
    /// Run it again whenever PATH changes, or what is in it. Can be repeated.
    pub watch_path: Vec<String> [.long().value_name("PATH").allow_hyphen_values(true)],
    /// With one of these two: do not clear the terminal before that.
    pub watch_preserve_output: bool [.long()],
    /// With `run NAME`: let `node` be the installed Node in the script, not `bmux js`.
    pub installed_node: bool [.long()],
    /// With `run NAME`: let it be `bmux js`, also if `run_installed_node` in the settings says otherwise.
    pub no_installed_node: bool [.long().conflicts_with("installed_node")],
    /// With `run NAME`: run it in the workspace of this name, or in those in this directory. Can be repeated.
    pub workspace: Vec<String> [.long().short_named('w').value_name("NAME")],
    /// With `run NAME`: run it in all workspaces, one after the other.
    pub workspaces: bool [.long()],
    /// With one of these two: also in the package that has the workspaces, first.
    pub include_workspace_root: bool [.long()],
    /// With `run NAME`: it is no error if there is no script of that name.
    pub if_present: bool [.long()],
    /// The script file (.js, .mjs, .cjs, .jsx, or TypeScript: .ts, .mts, .cts, .tsx) and its arguments.
    pub script: Vec<OsString> [.value_name("FILE [ARGS]").num_args(0, usize::MAX).trailing_var_arg(true).allow_hyphen_values(true)],
}
}

impl Parser for Cli {
    fn command() -> Command {
        Self::augment_args(
            Command::new("bmux js")
                .version(env!("CARGO_PKG_VERSION"))
                .about("Run JavaScript or TypeScript on bmux's own engine: `bmux js FILE`, `bmux js run FILE` or `bmux js -e CODE`; without either, a prompt (or standard input, also as `-`). `bmux js run NAME` runs that script of the nearest package.json, with `bmux js` as its `node`, and `bmux js run` lists them. `bmux js install` installs the npm packages that a package-lock.json lists. TypeScript's types are erased, not checked."),
        )
    }
}

/// `-ws` is `--workspaces`, among the options before the name of a script.
fn as_npm_says(arguments: &mut [OsString]) {
    let mut words = arguments.iter_mut().skip(1);
    while let Some(word) = words.next() {
        if word == "-ws" {
            *word = "--workspaces".into();
        } else if word == "-w" || word == "--workspace" {
            words.next();
        } else if word == "--" || !word.as_encoded_bytes().starts_with(b"-") {
            break;
        }
    }
}

/// What to run.
#[derive(Debug, PartialEq, Eq)]
pub enum Program {
    File {
        path: OsString,
        arguments: Vec<OsString>,
    },
    Code {
        code: String,
        /// Print the value of the code's last expression.
        print: bool,
        arguments: Vec<OsString>,
    },
    /// A prompt, or what standard input holds when it is not a terminal.
    Inputs,
    /// What standard input holds.
    Stdin {
        /// Print the value of its last expression.
        print: bool,
        arguments: Vec<OsString>,
    },
    /// Files of tests: patterns for their names.
    Tests(Vec<OsString>),
    /// Another program, again and again.
    Watch(Watch),
}

impl Program {
    /// This, run again as `watch` says.
    ///
    /// # Errors
    ///
    /// * It is no file.
    pub fn watched(self, mut watch: Watch) -> Result<Self, String> {
        let Self::File { path, arguments } = self else {
            return Err("--watch and --watch-path need a file: `bmux js --watch FILE`".to_string());
        };
        // The file may be called `run`.
        watch.arguments.push("--".to_string());
        watch.options = watch.arguments.len();
        let words = std::iter::once(path).chain(arguments);
        watch
            .arguments
            .extend(words.map(|word| word.to_string_lossy().into_owned()));
        Ok(Self::Watch(watch))
    }
}

/// The `options` as they are, but for those about watching.
fn not_about_watching(options: &[String]) -> Vec<String> {
    let command = Cli::command();
    let has_value = |name: &str| {
        let mut all = command.get_arguments();
        all.any(|one| {
            one.get_long()
                .is_some_and(|long| name.strip_prefix("--") == Some(long))
                && !one.is_flag()
                && one.value_count_range().0 > 0
        })
    };
    let mut kept = Vec::new();
    let mut words = options.iter();
    while let Some(word) = words.next() {
        let name = word.split('=').next().unwrap_or(word);
        let value = (name == word && has_value(name)).then(|| words.next());
        if !matches!(name, "--watch" | "--watch-path" | "--watch-preserve-output") {
            kept.push(word.clone());
            kept.extend(value.flatten().cloned());
        }
    }
    kept
}

impl Cli {
    /// Whether the first argument is `run`.
    pub fn is_run(arguments: &[OsString]) -> bool {
        arguments.get(1).is_some_and(|word| word == "run")
    }

    /// Parses a full argument list; `run` as the first argument is optional.
    pub fn parse(arguments: impl IntoIterator<Item = OsString>) -> Result<Self, Error> {
        let mut arguments: Vec<OsString> = arguments.into_iter().collect();
        if Self::is_run(&arguments) {
            arguments.remove(1);
            as_npm_says(&mut arguments);
        }
        loop {
            let cli = Self::try_parse_from(arguments.clone())?;
            // The parser takes an option that it does not know for the script.
            let at = arguments.len() - cli.script.len();
            let is_ignored = cli.script.first().is_some_and(|first| {
                arguments[at - 1] != "--" && node::changes_nothing(&first.to_string_lossy())
            });
            if !is_ignored {
                return Ok(cli);
            }
            arguments.remove(at);
        }
    }

    /// The options before the script in the `arguments` this was parsed from.
    pub fn options(&self, arguments: &[OsString]) -> Vec<OsString> {
        let end = arguments.len() - self.script.len();
        let mut options = arguments.get(1..end).unwrap_or_default();
        if let [first, rest @ ..] = options
            && first == "run"
        {
            options = rest;
        }
        if let [rest @ .., last] = options
            && last == "--"
        {
            options = rest;
        }
        options.to_vec()
    }

    /// How to watch the program, if that is wanted. `options` are those before the script.
    ///
    /// # Errors
    ///
    /// * It is not possible.
    pub fn watching(&self, options: &[String]) -> Result<Option<Watch>, String> {
        let is_wanted = self.watch || !self.watch_path.is_empty();
        if !is_wanted {
            return if self.watch_preserve_output {
                Err("--watch-preserve-output needs --watch or --watch-path".to_string())
            } else {
                Ok(None)
            };
        }
        if self.watch_path.iter().any(String::is_empty) {
            return Err("--watch-path needs a path".to_string());
        }
        Ok(Some(Watch {
            arguments: not_about_watching(options),
            paths: self.watch_path.clone(),
            keeps_output: self.watch_preserve_output,
            trusts_no_script: true,
            ..Watch::default()
        }))
    }

    /// An option that is only for scripts of `package.json`.
    pub fn of_scripts(&self) -> Option<&'static str> {
        [
            ("--installed-node", self.installed_node),
            ("--no-installed-node", self.no_installed_node),
            ("--workspace", !self.workspace.is_empty()),
            ("--workspaces", self.workspaces),
            ("--include-workspace-root", self.include_workspace_root),
            ("--if-present", self.if_present),
        ]
        .into_iter()
        .find_map(|(option, given)| given.then_some(option))
    }

    /// Restricts it as the program that started this one asks (`access` are options for that),
    /// and opens what either opens, as in Node.
    ///
    /// # Errors
    ///
    /// * An option in `access` is wrong.
    pub fn restrict(&mut self, access: Vec<OsString>) -> Result<(), String> {
        if access.is_empty() {
            return Ok(());
        }
        let more = std::iter::once(OsString::from("bmux js")).chain(access);
        let more = Self::parse(more).map_err(|error| error.to_string())?;
        self.permission |= more.permission;
        self.allow_fs_read.extend(more.allow_fs_read);
        self.allow_fs_write.extend(more.allow_fs_write);
        self.allow_net |= more.allow_net;
        self.allow_listen.extend(more.allow_listen);
        self.allow_child_process |= more.allow_child_process;
        self.allow_worker |= more.allow_worker;
        Ok(())
    }

    /// What the script may reach: what the `settings` say, and what options add to that.
    pub fn access(&self, settings: &Settings, around: &Around) -> Result<Access, String> {
        let flags = [
            ("--allow-fs-read", !self.allow_fs_read.is_empty()),
            ("--allow-fs-write", !self.allow_fs_write.is_empty()),
            ("--allow-net", self.allow_net),
            ("--allow-listen", !self.allow_listen.is_empty()),
            ("--allow-child-process", self.allow_child_process),
            ("--allow-worker", self.allow_worker),
        ];
        let settings = settings.permissions(around)?;
        let by_settings = settings.is_some();
        if !self.permission && !by_settings {
            // Somebody who allows one thing expects that the rest is not.
            return match flags.iter().find(|(_, given)| *given) {
                Some((flag, _)) => Err(format!(
                    "{flag} needs --permission, which restricts the rest"
                )),
                None => Ok(Access::Open),
            };
        }
        let mut all = settings.unwrap_or_default();
        let places = |flag: &str, texts: &[String]| {
            let place = |text: &String| {
                Place::parse(text, around.home.as_deref(), Some(&around.directory))
                    .map_err(|why| format!("{flag}: {why}"))
            };
            texts.iter().map(place).collect::<Result<Vec<_>, _>>()
        };
        all.read
            .extend(places("--allow-fs-read", &self.allow_fs_read)?);
        all.write
            .extend(places("--allow-fs-write", &self.allow_fs_write)?);
        all.network |= self.allow_net;
        for text in &self.allow_listen {
            all.listen.open(if text == ANY {
                Ports::Every
            } else {
                let port = Ports::parse(text).map_err(|why| format!("--allow-listen: {why}"))?;
                Ports::Only(vec![port])
            });
        }
        all.child_process |= self.allow_child_process;
        all.worker |= self.allow_worker;
        all.by_settings = by_settings;
        all.home.clone_from(&around.home);
        Ok(Access::Restricted(all))
    }

    /// The program and its bounds.
    pub fn program(self) -> Result<(Program, Limits), String> {
        let limits = Limits {
            heap_bytes: (self.max_heap > 0)
                .then_some((self.max_heap as usize).saturating_mul(1 << 20)),
            run_time: seconds("--time-limit", self.time_limit)?,
            turn_time: seconds("--turn-limit", self.turn_limit)?,
        };
        let mut script = self.script;
        let program = match (self.eval, self.print) {
            (Some(code), _) => Program::Code {
                code,
                print: false,
                arguments: script,
            },
            (None, Some(code)) => Program::Code {
                code,
                print: true,
                arguments: script,
            },
            (None, None) if script.is_empty() => Program::Inputs,
            (None, None) if script[0] == "-" => {
                script.remove(0);
                Program::Stdin {
                    print: false,
                    arguments: script,
                }
            }
            (None, None) => Program::File {
                path: script.remove(0),
                arguments: script,
            },
        };
        if let Program::File { path, .. } = &program
            && path.to_string_lossy().starts_with('-')
        {
            return Err(format!(
                "unknown option '{}' (a file of that name is './{0}')",
                path.to_string_lossy()
            ));
        }
        Ok((program, limits))
    }
}

fn seconds(option: &str, seconds: Option<f64>) -> Result<Option<Duration>, String> {
    seconds
        .map(|s| {
            Duration::try_from_secs_f64(s)
                .ok()
                .filter(|d| !d.is_zero())
                .ok_or_else(|| format!("{option} takes a number of seconds above 0"))
        })
        .transpose()
}

#[cfg(test)]
mod tests {
    use super::{Cli, Program};
    use crate::settings::{Around, Settings};
    #[cfg(unix)]
    use bmux_js_host::Place;
    use bmux_js_host::{Access, Permissions, Ports};
    use std::ffi::OsString;
    use std::time::Duration;

    fn parse(arguments: &[&str]) -> Result<(Program, bmux_js_host::Limits), String> {
        let arguments = std::iter::once("bmux js").chain(arguments.iter().copied());
        Cli::parse(arguments.map(OsString::from))
            .map_err(|e| e.to_string())?
            .program()
    }

    fn file(path: &str, arguments: &[&str]) -> Program {
        Program::File {
            path: path.into(),
            arguments: arguments.iter().map(OsString::from).collect(),
        }
    }

    #[test]
    fn arguments_after_the_file_are_the_scripts() {
        let same = file("a.js", &["-e", "--max-heap", "x", "--", "--help"]);
        let given = ["a.js", "-e", "--max-heap", "x", "--", "--help"];
        assert_eq!(parse(&given).unwrap().0, same);
        assert_eq!(parse(&[&["run"][..], &given].concat()).unwrap().0, same);
        assert_eq!(parse(&["run", "run"]).unwrap().0, file("run", &[]));
    }

    #[test]
    fn limits_come_before_the_file() {
        let (program, limits) =
            parse(&["--max-heap", "64", "--turn-limit=0.5", "a.js", "1"]).unwrap();
        assert_eq!(program, file("a.js", &["1"]));
        assert_eq!(limits.heap_bytes, Some(64 << 20));
        assert_eq!(limits.turn_time, Some(Duration::from_millis(500)));
        assert_eq!(limits.run_time, None);
        assert_eq!(parse(&["a.js"]).unwrap().1.heap_bytes, Some(1 << 30));
        assert_eq!(parse(&["--max-heap=0", "a.js"]).unwrap().1.heap_bytes, None);
        for bad in ["0", "-1", "nan", "inf"] {
            assert!(parse(&[&format!("--time-limit={bad}"), "a.js"]).is_err());
        }
    }

    #[test]
    fn options_come_before_the_script() {
        let options = |arguments: &[&str]| {
            let arguments: Vec<_> = arguments.iter().map(OsString::from).collect();
            let cli = Cli::parse(arguments.clone()).unwrap();
            cli.options(&arguments)
        };
        assert_eq!(options(&["bmux js"]), [""; 0]);
        assert_eq!(options(&["bmux js", "a.js", "--max-heap", "1"]), [""; 0]);
        let given = [
            "bmux js",
            "run",
            "--max-heap",
            "64",
            "--",
            "a.js",
            "--",
            "-x",
        ];
        assert_eq!(options(&given), ["--max-heap", "64"]);
        assert_eq!(options(&["bmux js", "-e", "1", "x"]), ["-e", "1"]);
        assert_eq!(
            options(&["bmux js", "--permission", "run"]),
            ["--permission"]
        );
    }

    #[test]
    fn code_comes_from_the_command_line() {
        let code = |print| Program::Code {
            code: "-1".to_string(),
            print,
            arguments: vec!["x".into(), "-y".into()],
        };
        assert_eq!(parse(&["-e", "-1", "x", "-y"]).unwrap().0, code(false));
        assert_eq!(parse(&["-p", "-1", "x", "-y"]).unwrap().0, code(true));
        assert!(parse(&["-p", "1", "-e", "1"]).is_err());
    }

    #[test]
    fn code_comes_from_standard_input() {
        assert_eq!(parse(&[]).unwrap().0, Program::Inputs);
        assert_eq!(parse(&["--max-heap=64"]).unwrap().0, Program::Inputs);
        let arguments = vec!["-e".into()];
        let stdin = Program::Stdin {
            print: false,
            arguments,
        };
        assert_eq!(parse(&["-", "-e"]).unwrap().0, stdin);
    }

    #[test]
    #[cfg(unix)]
    fn what_is_watched_gets_the_other_options() {
        let watched = |arguments: &[&str]| -> Result<bmux_js_host::Watch, String> {
            let all = std::iter::once("bmux js").chain(arguments.iter().copied());
            let all: Vec<_> = all.map(OsString::from).collect();
            let cli = Cli::parse(all.clone()).unwrap();
            let options = cli.options(&all);
            let options: Vec<_> = options.iter().map(|o| o.to_str().unwrap().into()).collect();
            let watch = cli.watching(&options)?;
            let program = cli.program()?.0;
            match program.watched(watch.expect("options for that"))? {
                Program::Watch(watch) => Ok(watch),
                other => panic!("{other:?}"),
            }
        };
        let found = watched(&[
            "run",
            "--allow-fs-read",
            "--watch",
            "--watch-path",
            "--max-heap",
            "--watch-path=y",
            "--allow-listen",
            "--watch-preserve-output",
            "--permission",
            "--",
            "a.js",
            "--watch",
        ]);
        let found = found.unwrap();
        let kept = [
            "--allow-fs-read",
            "--watch",
            "--allow-listen",
            "--permission",
        ];
        assert_eq!(found.arguments[..found.options - 1], kept);
        assert_eq!(
            found.arguments[found.options - 1..],
            ["--", "a.js", "--watch"]
        );
        assert_eq!(found.paths, ["--max-heap", "y"]);
        assert!(found.keeps_output && found.trusts_no_script);
        assert!(watched(&["--watch"]).is_err());
        assert!(watched(&["--watch", "-"]).is_err());
    }

    #[test]
    fn unknown_options_are_errors() {
        assert!(parse(&["--nope", "a.js"]).is_err());
        assert!(parse(&["--", "--pending-deprecation", "a.js"]).is_err());
    }

    #[test]
    fn options_of_node_that_change_nothing_are_taken() {
        let given = [
            "--pending-deprecation",
            "--max-heap",
            "64",
            "--no-warnings-x",
            "a.js",
        ];
        assert!(parse(&given).is_err());
        let given = [
            "--pending-deprecation",
            "--max-heap",
            "64",
            "--trace-warnings",
            "a.js",
            "--trace-warnings",
        ];
        let (program, limits) = parse(&given).unwrap();
        assert_eq!(program, file("a.js", &["--trace-warnings"]));
        assert_eq!(limits.heap_bytes, Some(64 << 20));
        assert_eq!(parse(&["--trace-warnings"]).unwrap().0, Program::Inputs);
    }

    fn access(arguments: &[&str], settings: &Settings) -> Result<Access, String> {
        let around = Around {
            home: Some("/home/me".into()),
            directory: "/work".into(),
        };
        let arguments = std::iter::once(&"bmux js")
            .chain(arguments)
            .chain(&["a.js"]);
        Cli::parse(arguments.map(OsString::from))
            .map_err(|e| e.to_string())?
            .access(settings, &around)
    }

    fn restricted(arguments: &[&str], settings: &Settings) -> Permissions {
        match access(arguments, settings) {
            Ok(Access::Restricted(permissions)) => permissions,
            other => panic!("{arguments:?}: {other:?}"),
        }
    }

    #[test]
    fn a_run_is_open_unless_something_restricts_it() {
        let open = Settings::default();
        assert!(matches!(access(&[], &open), Ok(Access::Open)));
        let nothing = restricted(&["--permission"], &open);
        assert!(nothing.read.is_empty() && nothing.write.is_empty());
        assert!(!nothing.network && !nothing.child_process && !nothing.worker);
        assert!(!nothing.by_settings);
        for flag in [
            "--allow-fs-read=/x",
            "--allow-fs-write=/x",
            "--allow-net",
            "--allow-listen",
            "--allow-listen=80",
            "--allow-child-process",
            "--allow-worker",
        ] {
            let error = access(&[flag], &open).unwrap_err();
            assert!(error.contains("needs --permission"), "{error}");
        }
    }

    #[test]
    fn ports_are_named_one_by_one_or_all_open() {
        let settings = |listen| Settings {
            restricted: true,
            allow_listen: listen,
            ..Settings::default()
        };
        let closed = settings(Ports::default());
        let ports = |arguments: &[&str]| restricted(arguments, &closed).listen;
        assert_eq!(ports(&[]), Ports::Only(vec![]));
        let two = ["--allow-listen=80", "--allow-listen=8443"];
        assert_eq!(ports(&two), Ports::Only(vec![80, 8443]));
        // The next word is the script.
        assert_eq!(ports(&["--allow-listen"]), Ports::Every);
        assert_eq!(
            ports(&["--allow-listen", "--allow-listen=80"]),
            Ports::Every
        );
        let one = settings(Ports::Only(vec![3000]));
        let more = restricted(&["--allow-listen=80"], &one).listen;
        assert_eq!(more, Ports::Only(vec![3000, 80]));
        assert_eq!(restricted(&["--allow-listen"], &one).listen, Ports::Every);
        let every = settings(Ports::Every);
        let same = restricted(&["--allow-listen=80"], &every).listen;
        assert_eq!(same, Ports::Every);
        assert_eq!(ports(&["--allow-net"]), Ports::default());
        assert!(!restricted(&["--allow-listen"], &closed).network);

        for (text, why) in [
            ("0", "any free port"),
            ("65536", "is no port"),
            ("", "is no port"),
            ("+80", "is no port"),
            ("80,81", "is no port"),
            ("80-90", "is no port"),
            ("127.0.0.1:80", "an address cannot be named"),
            ("::1", "an address cannot be named"),
        ] {
            let error = access(&[&format!("--allow-listen={text}")], &closed).unwrap_err();
            assert!(
                error.starts_with("--allow-listen: ") && error.contains(why),
                "{error}"
            );
        }
    }

    #[test]
    #[cfg(unix)]
    fn options_only_add_to_restricted_settings() {
        let settings = Settings {
            restricted: true,
            allow_fs_read: vec!["~/data".to_string()],
            ..Settings::default()
        };
        let under = |path: &str| Place::Under(path.into());
        for permission in [&["--permission"][..], &[]] {
            let same = restricted(permission, &settings);
            assert!(same.by_settings);
            assert_eq!(same.read, [under("/home/me/data")]);
            assert!(same.write.is_empty() && !same.network && !same.child_process && !same.worker);
        }
        let more = restricted(
            &[
                "--allow-fs-read=here",
                "--allow-fs-read=/there/*",
                "--allow-fs-write",
                "*",
                "--allow-net",
                "--allow-child-process",
                "--allow-worker",
            ],
            &settings,
        );
        assert_eq!(
            more.read,
            [under("/home/me/data"), under("/work/here"), under("/there")]
        );
        assert_eq!(more.write, [Place::Everywhere]);
        assert!(more.network && more.child_process && more.worker);
        let error = access(&["--allow-fs-read=a*"], &settings).unwrap_err();
        assert!(error.starts_with("--allow-fs-read: 'a*'"), "{error}");
        assert!(access(&["--allow-fs-read="], &settings).is_err());
    }
}
