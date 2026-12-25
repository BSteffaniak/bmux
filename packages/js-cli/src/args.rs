use std::ffi::OsString;
use std::time::Duration;

use bmux_cli_args::{Args as _, Command, Error, Parser};
use bmux_js_host::Limits;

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
    /// The script file (.js, .mjs, .cjs, or TypeScript: .ts, .mts, .cts) and its arguments.
    pub script: Vec<OsString> [.value_name("FILE [ARGS]").num_args(0, usize::MAX).trailing_var_arg(true).allow_hyphen_values(true)],
}
}

impl Parser for Cli {
    fn command() -> Command {
        Self::augment_args(
            Command::new("bmux js")
                .version(env!("CARGO_PKG_VERSION"))
                .about("Run JavaScript or TypeScript on bmux's own engine: `bmux js FILE`, `bmux js run FILE` or `bmux js -e CODE`; without either, a prompt (or standard input, also as `-`). TypeScript's types are erased, not checked."),
        )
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
    Stdin { arguments: Vec<OsString> },
}

impl Cli {
    /// Parses a full argument list; `run` as the first argument is optional.
    pub fn parse(arguments: impl IntoIterator<Item = OsString>) -> Result<Self, Error> {
        let mut arguments: Vec<OsString> = arguments.into_iter().collect();
        if arguments.get(1).is_some_and(|a| a == "run") {
            arguments.remove(1);
        }
        Self::try_parse_from(arguments)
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
                Program::Stdin { arguments: script }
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
        assert_eq!(parse(&["-", "-e"]).unwrap().0, Program::Stdin { arguments });
    }

    #[test]
    fn unknown_options_are_errors() {
        assert!(parse(&["--nope", "a.js"]).is_err());
    }
}
