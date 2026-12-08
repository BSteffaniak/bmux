//! Declaring a small command line once and parsing, decoding and describing it.

use bmux_cli_args::{Arg, Command, ErrorKind, Parser};

bmux_cli_args::value_enum! {
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub enum Format {
        /// Plain text
        PlainText,
        Json,
    }
}

bmux_cli_args::subcommands! {
    #[derive(Debug, Eq, PartialEq)]
    pub enum Action {
        /// Show one item.
        ///
        /// Prints every field of the item.
        Show {
            /// Item name
            name: String [],
            /// Output format
            format: Format [.long().default_value("json")],
            /// Lines to print
            lines: Option<u16> [.long().short()],
        } [],
        /// Run a command
        Run {
            command: Vec<String> [.required(true).trailing_var_arg(true).allow_hyphen_values(true).value_name("ARGS")],
        } [],
        Hidden [.hide(true)],
        External(Vec<String>) [external],
    }
}

bmux_cli_args::args! {
    #[derive(Debug)]
    pub struct Cli {
        /// Config file
        pub config: Option<String> [.long().global(true).value_name("PATH")],
        /// Be chatty
        pub verbose: bool [.short().long()],
        /// Tags
        pub tag: Vec<String> [.long().value_delimiter(',')],
        pub action: Option<Action> [subcommand],
    }
}

impl Parser for Cli {
    fn command() -> Command {
        <Self as bmux_cli_args::Args>::augment_args(
            Command::new("tool").version("1.2.3").about("A tool"),
        )
    }
}

fn parse(args: &[&str]) -> Result<Cli, bmux_cli_args::Error> {
    Cli::try_parse_from(std::iter::once("tool").chain(args.iter().copied()))
}

#[test]
fn decodes_values_defaults_and_globals() {
    let cli = parse(&[
        "--tag", "a,b", "show", "item", "--config", "c.toml", "-l", "5",
    ])
    .unwrap();
    assert_eq!(cli.config.as_deref(), Some("c.toml"));
    assert_eq!(cli.tag, ["a", "b"]);
    assert_eq!(
        cli.action,
        Some(Action::Show {
            name: "item".into(),
            format: Format::Json,
            lines: Some(5),
        })
    );
    let cli = parse(&["show", "x", "--format", "plain-text"]).unwrap();
    assert!(matches!(
        cli.action,
        Some(Action::Show {
            format: Format::PlainText,
            ..
        })
    ));
}

#[test]
fn trailing_and_external_subcommands_keep_arguments() {
    let cli = parse(&["run", "ls", "-la", "--", "x"]).unwrap();
    assert_eq!(
        cli.action,
        Some(Action::Run {
            command: vec!["ls".into(), "-la".into(), "--".into(), "x".into()]
        })
    );
    let cli = parse(&["other", "--flag", "v"]).unwrap();
    assert_eq!(
        cli.action,
        Some(Action::External(vec![
            "other".into(),
            "--flag".into(),
            "v".into()
        ]))
    );
}

#[test]
fn help_lists_visible_commands_and_options() {
    let error = parse(&["--help"]).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::DisplayHelp);
    assert_eq!(error.exit_code(), 0);
    assert_eq!(
        error.to_string(),
        "A tool\n\nUsage: tool [OPTIONS] [COMMAND]\n\nCommands:\n  show  Show one item\n  run   Run a command\n  help  Print this message or the help of the given subcommand(s)\n\nOptions:\n      --config <PATH>  Config file\n  -v, --verbose        Be chatty\n      --tag <TAG>      Tags\n  -h, --help           Print help\n  -V, --version        Print version\n"
    );
    let show = parse(&["help", "show"]).unwrap_err().to_string();
    assert!(show.starts_with("Show one item.\n\nPrints every field of the item.\n\nUsage: tool show [OPTIONS] <NAME>\n"), "{show}");
    assert!(
        show.contains("Possible values:\n          - plain-text: Plain text\n          - json"),
        "{show}"
    );
    assert_eq!(parse(&["-V"]).unwrap_err().to_string(), "tool 1.2.3\n");
}

#[test]
fn errors_name_the_problem_with_usage_and_suggestions() {
    let error = parse(&["--verbos"]).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::UnknownArgument);
    assert_eq!(error.exit_code(), 2);
    assert_eq!(
        error.to_string(),
        "error: unexpected argument '--verbos' found\n\n  tip: a similar argument exists: '--verbose'\n\nUsage: tool --verbose\n\nFor more information, try '--help'.\n"
    );
    assert_eq!(
        parse(&["help", "sho"]).unwrap_err().to_string(),
        "error: unrecognized subcommand 'sho'\n\nUsage: tool [OPTIONS] [COMMAND]\n\nFor more information, try '--help'.\n"
    );
    assert_eq!(
        parse(&["show"]).unwrap_err().to_string(),
        "error: the following required arguments were not provided:\n  <NAME>\n\nUsage: tool show <NAME>\n\nFor more information, try '--help'.\n"
    );
    assert_eq!(
        parse(&["show", "x", "--format", "jsn"])
            .unwrap_err()
            .to_string(),
        "error: invalid value 'jsn' for '--format <FORMAT>'\n  [possible values: plain-text, json]\n\n  tip: a similar value exists: 'json'\n\nFor more information, try '--help'.\n"
    );
    assert_eq!(
        parse(&["show", "x", "-l", "70000"])
            .unwrap_err()
            .to_string(),
        "error: invalid value '70000' for '--lines <LINES>': 70000 is not in 0..=65535\n\nFor more information, try '--help'.\n"
    );
    assert_eq!(
        parse(&["-v", "-v"]).unwrap_err().to_string(),
        "error: the argument '--verbose' cannot be used multiple times\n\nUsage: tool [OPTIONS] [COMMAND]\n\nFor more information, try '--help'.\n"
    );
}

#[test]
fn builder_commands_parse_without_declarations() {
    let matches = Command::new("plain")
        .arg(Arg::new("count").long_named("count").default_value("3"))
        .try_get_matches_from(["plain"])
        .unwrap();
    assert_eq!(matches.value("count"), Some("3"));
    assert!(!matches.is_explicit("count"));
}

#[test]
fn declaration_clashes_name_duplicate_flags_names_and_references() {
    let tree = Command::new("tool")
        .arg(Arg::new("target").long_named("target").global(true))
        .arg(Arg::new("verbose").short_named('v'))
        .subcommand(
            Command::new("run")
                .arg(Arg::new("host").short_named('h'))
                .arg(Arg::new("remote").long_named("target"))
                .arg(Arg::new("quiet").long_named("quiet").conflicts_with("loud")),
        )
        .subcommand(Command::new("show").alias("run"));
    assert_eq!(
        tree.declaration_clashes(),
        [
            "tool: subcommand name 'run' is declared twice",
            "tool run: 'quiet' names unknown argument 'loud'",
            "tool run: --target is declared by both 'remote' and 'target'",
            "tool run: -h is declared by both 'host' and 'help'",
        ]
    );
    assert!(Cli::command().declaration_clashes().is_empty());
}

bmux_cli_args::args! {
    #[derive(Debug)]
    pub struct Checks {
        pub text: Option<String> [.long().group("check")],
        pub running: bool [.long().group("check")],
        pub cursor: Option<Vec<u16>> [.long().num_args(2, 2).value_names(["ROW", "COL"]).group("check")],
        pub quiet: bool [.long().conflicts_with("check")],
        pub probe: Option<bool> [.long().num_args(0, 1).default_missing_value("true").require_equals(true)],
        pub ratio: Option<f32> [.long()],
    }
}

impl Parser for Checks {
    fn command() -> Command {
        <Self as bmux_cli_args::Args>::augment_args(Command::new("checks").no_binary_name(true))
    }
}

#[test]
fn groups_allow_one_member_and_can_be_named_in_conflicts() {
    let checks = Checks::try_parse_from(["--cursor", "3", "4"]).unwrap();
    assert_eq!(checks.cursor, Some(vec![3, 4]));
    let error = Checks::try_parse_from(["--text", "a", "--running"]).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::ArgumentConflict);
    let rendered = error.to_string();
    assert!(
        rendered.contains("the argument '--text <TEXT>' cannot be used with '--running'"),
        "{rendered}"
    );
    let error = Checks::try_parse_from(["--quiet", "--running"]).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::ArgumentConflict);
    assert!(Checks::try_parse_from(["--quiet"]).is_ok());
}

#[test]
fn value_names_name_each_value() {
    let help = Checks::command().render_help_at(&[], false).unwrap();
    assert!(help.contains("--cursor <ROW> <COL>"), "{help}");
}

#[test]
fn bool_and_float_values_decode() {
    let checks = Checks::try_parse_from(["--probe"]).unwrap();
    assert_eq!(checks.probe, Some(true));
    let checks = Checks::try_parse_from(["--probe=false", "--ratio", "0.5"]).unwrap();
    assert_eq!(checks.probe, Some(false));
    assert_eq!(checks.ratio, Some(0.5));
    assert!(Checks::try_parse_from(["--probe=maybe"]).is_err());
    assert_eq!(Checks::try_parse_from([] as [&str; 0]).unwrap().probe, None);
}

bmux_cli_args::args! {
    #[derive(Debug)]
    pub struct Tls {
        pub tls_cert: Option<String> [.long().requires("tls_key")],
        pub tls_key: Option<String> [.long().requires("tls_cert")],
    }
}

impl Parser for Tls {
    fn command() -> Command {
        <Self as bmux_cli_args::Args>::augment_args(Command::new("tls"))
    }
}

#[test]
fn arguments_requiring_each_other_report_the_missing_one() {
    let error = Tls::try_parse_from(["tls", "--tls-cert", "a"]).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::MissingRequiredArgument);
    let rendered = error.to_string();
    assert!(rendered.contains("--tls-key <TLS_KEY>"), "{rendered}");
    assert!(Tls::try_parse_from(["tls", "--tls-cert", "a", "--tls-key", "b"]).is_ok());
}
