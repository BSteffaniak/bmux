//! The `bmux drive` command line, shared by scripts (a script line is a
//! command without `bmux drive`).

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use bmux_cli_args::Parser;
use bmux_error::{Context as _, Result, bail};

use super::keys::Mods;
use super::{
    DEFAULT_ACTION_TIMEOUT, DEFAULT_QUIET, DEFAULT_START_TIMEOUT, Driver, Expect, Input, Report,
    ScreenDetail, StartOptions, WaitFor,
};

const ABOUT: &str = "Drive a terminal program (TUI or CLI) the way you would test it by hand, with \
feedback after every action";

const LONG_ABOUT: &str = "\
Drive a terminal program (TUI or CLI) the way you would test it by hand, with feedback after \
every action.

`start` runs the program in a private bmux server. Every action (type, press, click, scroll, \
resize) then waits until the program has settled (no output and no CPU use for a moment, or it \
exited), so you never guess with sleep. Each action reports:
  - the screen, with rows numbered from 1 and changed rows marked with *
  - cells styled differently from the rest (selection bars, focus, errors)
  - cursor, alternate screen, mouse mode and window title
  - how much the program wrote to draw the change, and whether it EXITED
  - new terminal protocol problems (modes left on at exit, flicker, bad UTF-8)

Sessions persist between commands. With one session running, -s is not needed. Every action is \
recorded: `script` prints it as a replayable test and `run FILE --size 80x24,40x12` replays it.

Typical loop:
  bmux drive start -- ./target/debug/my-tui
  bmux drive press Down Down Enter
  bmux drive type 'hello' --enter
  bmux drive wait --text 'Saved'
  bmux drive stop                # quits, then lint: did it restore the terminal?

Keys: Enter Esc Tab S-Tab Backspace Space Up Down Left Right Home End PgUp PgDn Insert Delete \
F1-F20, KP0-KP9 KPEnter (keypad), single characters (q Q / :), C-x (ctrl), M-x (alt), S-x \
(shift), repeats like Down*5.

Run `bmux drive guide` for a fuller guide, or `bmux drive mcp` to serve these tools over MCP.";

bmux_cli_args::args! {
#[derive(Debug)]
pub struct DriveCli {
    pub global: GlobalArgs [flatten],
    pub command: Command [subcommand],
}
}

impl Parser for DriveCli {
    fn command() -> bmux_cli_args::Command {
        <Self as bmux_cli_args::Args>::augment_args(
            bmux_cli_args::Command::new("bmux drive")
                .about(ABOUT)
                .long_about(LONG_ABOUT)
                .disable_help_subcommand(true),
        )
    }
}

bmux_cli_args::args! {
#[derive(Debug, Clone)]
pub struct GlobalArgs {
    /// Session to act on (needed only when several are running)
    pub session: Option<String> [.short().long().global(true).value_name("NAME")],
    /// Print the report as JSON
    pub json: bool [.long().global(true)],
    /// Show only the rows that changed, not the whole screen
    pub changes: bool [.long().global(true).conflicts_with("no_screen")],
    /// Do not print the screen (summary line only)
    pub no_screen: bool [.long().global(true)],
    /// List every styled span instead of the first 24
    pub styles: bool [.long().global(true)],
    /// Milliseconds of no output and no CPU use that count as settled
    pub settle_ms: Option<u64> [.long().global(true).value_name("MS")],
}
}

impl GlobalArgs {
    fn detail(&self) -> ScreenDetail {
        if self.no_screen {
            ScreenDetail::None
        } else if self.changes {
            ScreenDetail::Changes
        } else {
            ScreenDetail::Full
        }
    }

    fn quiet(&self) -> Duration {
        self.settle_ms.map_or(DEFAULT_QUIET, Duration::from_millis)
    }
}

bmux_cli_args::subcommands! {
#[derive(Debug, Clone)]
pub enum Command {
    /// Start a program in a new session and show its first screen
    Start(StartArgs) [.after_help("Example: bmux drive start --size 100x30 -- htop -d 10")],
    /// Type text (newlines are sent as Enter)
    Type {
        text: String [],
        /// Press Enter after the text
        enter: bool [.long()],
        wait: ActionWait [flatten],
    } [.after_help("Example: bmux drive type 'git status' --enter")],
    /// Press keys: Enter Esc Tab Up Down PgDn F5 C-c M-x S-Tab q Down*3 ...
    Press {
        keys: Vec<String> [.required(true).num_args(1, usize::MAX)],
        wait: ActionWait [flatten],
    } [.after_help("Example: bmux drive press Down Down Enter\n         bmux drive press C-c")],
    /// Paste text (bracketed paste when the program enabled it)
    Paste {
        text: String [],
        wait: ActionWait [flatten],
    } [],
    /// Click a cell (rows and columns start at 1, as numbered in the screen)
    Click {
        row: u16 [],
        col: u16 [],
        /// left, right or middle
        button: String [.long().default_value("left")],
        /// Double-click
        double: bool [.long()],
        mods: MouseMods [flatten],
        wait: ActionWait [flatten],
    } [.after_help("Example: bmux drive click 5 12 --double\n         bmux drive click 5 12 --ctrl")],
    /// Move the mouse over a cell without a button (for programs that ask for all motion)
    Hover {
        row: u16 [],
        col: u16 [],
        mods: MouseMods [flatten],
        wait: ActionWait [flatten],
    } [.after_help("Example: bmux drive hover 5 12")],
    /// Scroll the mouse wheel
    Scroll {
        /// up or down
        direction: String [],
        /// Wheel steps
        count: u16 [.default_value("1")],
        /// Cell to scroll over (default: the middle of the screen)
        at: Option<Vec<u16>> [.long().num_args(2, 2).value_names(["ROW", "COL"])],
        mods: MouseMods [flatten],
        wait: ActionWait [flatten],
    } [.after_help("Example: bmux drive scroll down 3 --at 10 40")],
    /// Drag with the left button from one cell to another
    Drag {
        from_row: u16 [],
        from_col: u16 [],
        to_row: u16 [],
        to_col: u16 [],
        mods: MouseMods [flatten],
        wait: ActionWait [flatten],
    } [],
    /// Resize the terminal (the program gets SIGWINCH)
    Resize {
        /// COLSxROWS
        size: String [],
        wait: ActionWait [flatten],
    } [.after_help("Example: bmux drive resize 40x12")],
    /// Show the current screen without acting (--history: output that scrolled off)
    Look {
        /// Print the last N lines of output instead, including lines that
        /// scrolled off the screen (default 200)
        history: Option<usize> [.long().value_name("N").num_args(0, 1).default_missing_value("200")],
    } [.after_help("Example: bmux drive look --history 300")],
    /// Wait for text to appear or disappear, the program to go idle, or exit
    Wait {
        /// Regular expression that must appear on screen
        text: Option<String> [.long().value_name("REGEX").group("condition")],
        /// Regular expression that must disappear from the screen
        gone: Option<String> [.long().value_name("REGEX").group("condition")],
        /// No output and no CPU use for the settle window
        idle: bool [.long().group("condition")],
        /// The program exits
        exit: bool [.long().group("condition")],
        /// The screen changes at all
        change: bool [.long().group("condition")],
        /// Seconds to wait (default 30)
        timeout: f64 [.long().default_value("30")],
    } [.after_help("Example: bmux drive wait --text 'Build (finished|failed)' --timeout 120")],
    /// Check the screen now; exits 1 when the check fails
    Expect {
        /// Text that must be on screen
        text: Option<String> [.long().group("check")],
        /// Text that must not be on screen
        no_text: Option<String> [.long().group("check")],
        /// Cursor position: ROW COL
        cursor: Option<Vec<u16>> [.long().num_args(2, 2).value_names(["ROW", "COL"]).group("check")],
        /// The program is still running
        running: bool [.long().group("check")],
        /// The program has exited
        exited: bool [.long().group("check")],
        /// The program exited with this code
        exit_code: Option<u32> [.long().group("check").value_name("CODE")],
        /// Text that must be styled as --style says
        styled: Option<String> [.long().group("check").requires("style").value_name("TEXT")],
        /// Style words, as reports print them: inverse, bold, fg=red, bg=#303030
        style: Option<String> [.long().requires("styled")],
    } [.after_help("Example: bmux drive expect --styled 'Save' --style inverse")],
    /// Save a PNG screenshot of the terminal (read it if you can see images)
    Screenshot {
        /// Where to write it (default: a temporary file)
        path: Option<PathBuf> [],
    } [],
    /// Check what the program did to the terminal: modes left on, flicker, bad UTF-8
    Lint [],
    /// Stop the program (if running) and the session; reports its exit and lint
    Stop {
        /// Seconds the program gets to exit after being signalled, before it is killed
        grace: f64 [.long().default_value("2")],
    } [],
    /// List sessions, those whose server has died marked DEAD
    List [],
    /// Print the recorded script of this session (a replayable test)
    Script {
        /// Also write it to this file
        output: Option<PathBuf> [.long().short()],
    } [],
    /// Replay a script, optionally at several sizes; exits 1 if any run fails
    Run {
        file: PathBuf [],
        /// Comma-separated sizes to replay at, overriding the script's
        size: Vec<String> [.long().value_delimiter(',')],
    } [.after_help("Example: bmux drive run tests/menu.drive --size 80x24,40x12,200x60")],
    /// Mirror a session's screen live in your terminal, read-only (for a human)
    Watch [],
    /// Serve the drive tools over the Model Context Protocol on stdio
    Mcp [],
    /// Print a guide for agents (suitable as a skill or AGENTS.md section)
    Guide [],
}
}

bmux_cli_args::args! {
#[derive(Debug, Clone)]
pub struct StartArgs {
    /// Session name (default: the program's name)
    pub name: Option<String> [.long()],
    /// Terminal size as COLSxROWS
    pub size: String [.long().default_value("80x24")],
    /// Working directory (default: the current directory)
    pub cwd: Option<PathBuf> [.long()],
    /// Extra environment variable KEY=VALUE (repeatable); the rest is inherited
    pub env: Vec<String> [.long().value_name("KEY=VALUE")],
    /// Output the session keeps for lint, such as 16MiB (64KiB to 256MiB; default 64MiB).
    /// Past it the oldest output is dropped and the program goes on
    pub capture_limit: Option<String> [.long().value_name("SIZE")],
    /// Seconds to wait for the first screen to settle
    pub timeout: f64 [.long().default_value(DEFAULT_START_TIMEOUT.as_secs_f64().to_string())],
    /// End the session when this process exits (a test passes its own id, so
    /// that nothing outlives it when it is killed)
    pub owner_pid: Option<u32> [.long().value_name("PID")],
    /// End the session when no drive command has used it for this many seconds, so that a
    /// forgotten one does not run for ever (default: no limit)
    pub idle_limit: Option<f64> [.long().value_name("SECS")],
    /// The program and its arguments, after --
    pub command: Vec<String> [.last(true).required(true).value_name("PROGRAM")],
}
}

impl StartArgs {
    pub fn start_options(&self, name: Option<String>) -> Result<StartOptions> {
        let (cols, rows) = parse_size(&self.size)?;
        let mut env = BTreeMap::new();
        for entry in &self.env {
            let (key, value) = entry
                .split_once('=')
                .with_context(|| format!("--env {entry}: expected KEY=VALUE"))?;
            bmux_error::ensure!(!key.is_empty(), "--env {entry}: empty variable name");
            env.insert(key.to_owned(), value.to_owned());
        }
        Ok(StartOptions {
            name: name.or_else(|| self.name.clone()),
            name_from: None,
            command: self.command.clone(),
            cwd: self.cwd.clone(),
            env,
            cols,
            rows,
            timeout: seconds(self.timeout)?,
            quiet: DEFAULT_QUIET,
            owner_pid: self.owner_pid,
            idle_limit: self.idle_limit.map(idle_limit).transpose()?,
            capture_limit: self
                .capture_limit
                .as_deref()
                .map(parse_capture_limit)
                .transpose()?,
        })
    }
}

bmux_cli_args::args! {
#[derive(Debug, Clone)]
pub struct ActionWait {
    /// Seconds to wait for the program to settle (default 5)
    pub timeout: Option<f64> [.long().value_name("SECS")],
}
}

impl ActionWait {
    fn timeout(&self) -> Result<Duration> {
        self.timeout.map_or(Ok(DEFAULT_ACTION_TIMEOUT), seconds)
    }
}

bmux_cli_args::args! {
#[derive(Debug, Clone)]
#[allow(clippy::struct_excessive_bools)] // Independent modifier keys.
pub struct MouseMods {
    /// Hold Ctrl
    pub ctrl: bool [.long()],
    /// Hold Alt
    pub alt: bool [.long()],
    /// Hold Shift
    pub shift: bool [.long()],
}
}

impl MouseMods {
    pub const fn held(&self) -> Mods {
        Mods {
            ctrl: self.ctrl,
            alt: self.alt,
            shift: self.shift,
        }
    }
}

/// An idle limit in whole seconds, which is how the session's server counts.
fn idle_limit(value: f64) -> Result<Duration> {
    let limit = seconds(value)?;
    bmux_error::ensure!(
        limit >= Duration::from_secs(1),
        "an idle limit is at least 1 second"
    );
    Ok(limit)
}

fn seconds(value: f64) -> Result<Duration> {
    Duration::try_from_secs_f64(value)
        .ok()
        .filter(|duration| *duration <= Duration::from_secs(24 * 3600))
        .with_context(|| format!("invalid number of seconds: {value}"))
}

/// Bytes from a number with an optional binary unit: `65536`, `64KiB`, `16MiB`.
fn parse_capture_limit(size: &str) -> Result<u64> {
    let digits = size.trim_end_matches(|c: char| c.is_ascii_alphabetic());
    let unit: u64 = match size[digits.len()..].to_ascii_lowercase().as_str() {
        "" | "b" => 1,
        "k" | "kib" => 1024,
        "m" | "mib" => 1024 * 1024,
        _ => bail!("invalid size '{size}': expected bytes, KiB or MiB, such as 16MiB"),
    };
    let bytes = digits
        .trim()
        .parse::<u64>()
        .ok()
        .and_then(|count| count.checked_mul(unit))
        .with_context(|| format!("invalid size '{size}': expected a number such as 16MiB"))?;
    bmux_error::ensure!(
        (64 * 1024..=256 * 1024 * 1024).contains(&bytes),
        "capture limit {size} must be between 64KiB and 256MiB"
    );
    Ok(bytes)
}

pub fn parse_size(size: &str) -> Result<(u16, u16)> {
    let (cols, rows) = size
        .split_once(['x', 'X'])
        .with_context(|| format!("invalid size '{size}': expected COLSxROWS such as 80x24"))?;
    let cols: u16 = cols
        .trim()
        .parse()
        .with_context(|| format!("invalid size '{size}'"))?;
    let rows: u16 = rows
        .trim()
        .parse()
        .with_context(|| format!("invalid size '{size}'"))?;
    bmux_error::ensure!(
        (2..=1000).contains(&cols) && (2..=1000).contains(&rows),
        "size {size} must be between 2x2 and 1000x1000"
    );
    Ok((cols, rows))
}

/// Parse one script line (a command without `bmux drive`).
pub fn parse_script_command(words: &[String]) -> Result<Command> {
    bmux_cli_args::args! {
    struct Line {
        command: Command [subcommand],
    }
    }
    impl Parser for Line {
        fn command() -> bmux_cli_args::Command {
            <Self as bmux_cli_args::Args>::augment_args(
                bmux_cli_args::Command::new("")
                    .no_binary_name(true)
                    .disable_help_flag(true),
            )
        }
    }
    Line::try_parse_from(words)
        .map(|line| line.command)
        .map_err(|error| bmux_error::err!("{}", error.to_string().trim()))
}

/// Whether a command can appear in a script.
pub const fn scriptable(command: &Command) -> bool {
    !matches!(
        command,
        Command::List
            | Command::Script { .. }
            | Command::Run { .. }
            | Command::Watch
            | Command::Mcp
            | Command::Guide
            | Command::Stop { .. }
            | Command::Look { .. }
            | Command::Lint
            | Command::Screenshot { .. }
    )
}

/// Run a session command (anything but start/list/run/mcp/guide/watch).
pub async fn execute_in_session(
    driver: &Driver,
    command: &Command,
    session: Option<&str>,
) -> Result<Report> {
    execute_with(driver, command, session, DEFAULT_QUIET).await
}

async fn execute_with(
    driver: &Driver,
    command: &Command,
    session: Option<&str>,
    quiet: Duration,
) -> Result<Report> {
    let input = |input: Input, wait: &ActionWait| -> Result<(Input, Duration)> {
        Ok((input, wait.timeout()?))
    };
    let (input, timeout) = match command {
        Command::Type { text, enter, wait } => input(
            Input::Type {
                text: text.clone(),
                enter: *enter,
            },
            wait,
        )?,
        Command::Press { keys, wait } => input(Input::Press(keys.clone()), wait)?,
        Command::Paste { text, wait } => input(Input::Paste(text.clone()), wait)?,
        Command::Click {
            row,
            col,
            button,
            double,
            mods,
            wait,
        } => input(
            Input::Click {
                row: *row,
                col: *col,
                button: button.clone(),
                double: *double,
                mods: mods.held(),
            },
            wait,
        )?,
        Command::Hover {
            row,
            col,
            mods,
            wait,
        } => input(
            Input::Hover {
                row: *row,
                col: *col,
                mods: mods.held(),
            },
            wait,
        )?,
        Command::Scroll {
            direction,
            count,
            at,
            mods,
            wait,
        } => {
            let up = match direction.as_str() {
                "up" => true,
                "down" => false,
                other => bail!("scroll direction must be up or down, not '{other}'"),
            };
            let (row, col) = match at.as_deref() {
                Some([row, col]) => (Some(*row), Some(*col)),
                _ => (None, None),
            };
            input(
                Input::Scroll {
                    up,
                    count: *count,
                    row,
                    col,
                    mods: mods.held(),
                },
                wait,
            )?
        }
        Command::Drag {
            from_row,
            from_col,
            to_row,
            to_col,
            mods,
            wait,
        } => input(
            Input::Drag {
                from: (*from_row, *from_col),
                to: (*to_row, *to_col),
                mods: mods.held(),
            },
            wait,
        )?,
        Command::Resize { size, wait } => {
            let (cols, rows) = parse_size(size)?;
            return driver
                .resize(session, cols, rows, quiet, wait.timeout()?)
                .await;
        }
        Command::Look { history: None } => return driver.look(session).await,
        Command::Look {
            history: Some(lines),
        } => return driver.history(session, (*lines).max(1)).await,
        Command::Wait {
            text,
            gone,
            idle,
            exit,
            change,
            timeout,
        } => {
            let condition = if let Some(text) = text {
                WaitFor::Text(text.clone())
            } else if let Some(gone) = gone {
                WaitFor::Gone(gone.clone())
            } else if *exit {
                WaitFor::Exit
            } else if *change {
                WaitFor::Change
            } else if *idle {
                WaitFor::Idle
            } else {
                bail!("wait for what? use --text REGEX, --gone REGEX, --idle, --exit or --change")
            };
            return driver
                .wait(session, condition, quiet, seconds(*timeout)?)
                .await;
        }
        Command::Expect {
            text,
            no_text,
            cursor,
            running,
            exited,
            exit_code,
            styled,
            style,
        } => {
            let expectation = if let Some(text) = text {
                Expect::Text(text.clone())
            } else if let Some(text) = no_text {
                Expect::NoText(text.clone())
            } else if let Some([row, col]) = cursor.as_deref() {
                Expect::Cursor {
                    row: *row,
                    col: *col,
                }
            } else if *running {
                Expect::Running
            } else if let Some(code) = exit_code {
                Expect::Exited(Some(*code))
            } else if *exited {
                Expect::Exited(None)
            } else if let (Some(text), Some(style)) = (styled, style) {
                Expect::Style {
                    text: text.clone(),
                    style: style.clone(),
                }
            } else {
                bail!(
                    "expect what? use --text, --no-text, --cursor ROW COL, --running, --exited, \
                     --exit-code N or --styled TEXT --style STYLE"
                )
            };
            return driver.expect(session, expectation).await;
        }
        Command::Screenshot { path } => return driver.screenshot(session, path.clone()).await,
        Command::Lint => return driver.lint(session).await,
        Command::Stop { grace } => return driver.stop(session, seconds(*grace)?).await,
        Command::Script { output } => {
            let report = driver.script(session)?;
            if let (Some(path), Some(script)) = (output, &report.script) {
                std::fs::write(path, script)
                    .with_context(|| format!("failed writing {}", path.display()))?;
            }
            return Ok(report);
        }
        Command::Start(_)
        | Command::List
        | Command::Run { .. }
        | Command::Watch
        | Command::Mcp
        | Command::Guide => bail!("not a session command"),
    };
    driver.input(session, input, quiet, timeout).await
}

/// Entry point for `bmux drive ARGS...`. Returns the process exit code:
/// 0 success, 1 a failed check (`expect`, `wait`, `run`), 2 an error.
pub async fn run(bmux: PathBuf, arguments: Vec<String>) -> Result<u8> {
    let cli =
        match DriveCli::try_parse_from(std::iter::once("bmux drive".to_owned()).chain(arguments)) {
            Ok(cli) => cli,
            Err(error) => {
                let _ = error.print();
                return Ok(if error.use_stderr() { 2 } else { 0 });
            }
        };
    let driver = Driver::new(bmux);
    let global = &cli.global;
    let session = global.session.as_deref();
    let report = match &cli.command {
        Command::Start(args) => {
            let mut options = args.start_options(global.session.clone())?;
            options.quiet = global.quiet();
            driver.start(options).await
        }
        Command::List => {
            let sessions = driver.list()?;
            if global.json {
                switchy_process::println!("{}", serde_json::to_string_pretty(&sessions)?);
            } else if sessions.is_empty() {
                switchy_process::println!("no drive sessions running");
            } else {
                for session in sessions {
                    switchy_process::println!("{}", session.render());
                }
            }
            return Ok(0);
        }
        Command::Run { file, size } => {
            let source = std::fs::read_to_string(file)
                .with_context(|| format!("failed reading {}", file.display()))?;
            let sizes = size
                .iter()
                .map(|size| parse_size(size))
                .collect::<Result<Vec<_>>>()?;
            let runs = driver.run_script(&source, &sizes, global.quiet()).await?;
            if global.json {
                switchy_process::println!("{}", serde_json::to_string_pretty(&runs)?);
            } else {
                for run in &runs {
                    switchy_process::print!("{}", run.render());
                }
            }
            return Ok(u8::from(runs.iter().any(|run| !run.passed)));
        }
        Command::Watch => return driver.watch(session).await.map(|()| 0),
        Command::Mcp => return super::mcp::serve(driver).await.map(|()| 0),
        Command::Guide => {
            switchy_process::print!("{}", guide());
            return Ok(0);
        }
        other => execute_with(&driver, other, session, global.quiet()).await,
    };
    match report {
        Ok(report) => {
            if global.json {
                switchy_process::println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                switchy_process::print!("{}", report.render(global.detail(), global.styles));
            }
            Ok(u8::from(!report.ok))
        }
        Err(error) => {
            if global.json {
                switchy_process::println!(
                    "{}",
                    serde_json::json!({ "ok": false, "error": format!("{error:#}") })
                );
            } else {
                switchy_process::eprintln!("bmux drive: {error:#}");
            }
            Ok(2)
        }
    }
}

/// A guide for agents, suitable as a skill file.
pub const fn guide() -> &'static str {
    include_str!("guide.md")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_definition_is_consistent() {
        let clashes = DriveCli::command().declaration_clashes();
        assert!(clashes.is_empty(), "{clashes:#?}");
    }

    #[test]
    fn exclusive_checks_and_value_names_match_the_old_cli() {
        let error =
            DriveCli::try_parse_from(["bmux drive", "wait", "--idle", "--exit"]).unwrap_err();
        assert_eq!(error.kind(), bmux_cli_args::ErrorKind::ArgumentConflict);
        let cli = DriveCli::try_parse_from(["bmux drive", "expect", "--cursor", "3", "4"]).unwrap();
        assert!(
            matches!(cli.command, Command::Expect { cursor: Some(ref at), .. } if at == &[3, 4])
        );
        let help = DriveCli::command()
            .render_help_at(&["expect"], false)
            .unwrap();
        assert!(help.contains("--cursor <ROW> <COL>"), "{help}");
        let cli = DriveCli::try_parse_from(["bmux drive", "look", "--history"]).unwrap();
        assert!(matches!(cli.command, Command::Look { history: Some(200) }));
        let Command::Start(args) = DriveCli::try_parse_from(["bmux drive", "start", "--", "true"])
            .unwrap()
            .command
        else {
            panic!("not start");
        };
        assert!((args.timeout - DEFAULT_START_TIMEOUT.as_secs_f64()).abs() < f64::EPSILON);
    }

    #[test]
    fn a_capture_limit_takes_binary_units_within_what_the_runtime_accepts() {
        assert_eq!(parse_capture_limit("65536").unwrap(), 65536);
        assert_eq!(parse_capture_limit("64KiB").unwrap(), 65536);
        assert_eq!(parse_capture_limit("16m").unwrap(), 16 * 1024 * 1024);
        for refused in [
            "",
            "MiB",
            "-1",
            "1",
            "63KiB",
            "257MiB",
            "1GiB",
            "9999999999999999M",
        ] {
            assert!(parse_capture_limit(refused).is_err(), "{refused}");
        }
    }

    #[test]
    fn script_lines_parse_without_a_program_name() {
        let words = ["press", "Down", "Enter"].map(String::from);
        assert!(matches!(
            parse_script_command(&words).unwrap(),
            Command::Press { .. }
        ));
        assert!(parse_script_command(&["bogus".to_owned()]).is_err());
    }

    #[test]
    fn global_session_flag_goes_anywhere() {
        let cli = DriveCli::try_parse_from(["bmux drive", "press", "Down", "-s", "app"]).unwrap();
        assert_eq!(cli.global.session.as_deref(), Some("app"));
        let cli = DriveCli::try_parse_from(["bmux drive", "-s", "app", "look"]).unwrap();
        assert_eq!(cli.global.session.as_deref(), Some("app"));
    }

    #[test]
    fn start_takes_the_program_after_double_dash() {
        let cli = DriveCli::try_parse_from([
            "bmux drive",
            "start",
            "--size",
            "100x30",
            "--",
            "htop",
            "-d",
            "10",
        ])
        .unwrap();
        let Command::Start(args) = cli.command else {
            panic!("not start");
        };
        assert_eq!(args.command, vec!["htop", "-d", "10"]);
        let options = args.start_options(None).unwrap();
        assert_eq!((options.cols, options.rows), (100, 30));
    }

    #[test]
    fn keys_that_look_like_flags_are_keys() {
        let cli =
            DriveCli::try_parse_from(["bmux drive", "press", "-", "Down", "--changes"]).unwrap();
        assert!(cli.global.changes);
        let Command::Press { keys, .. } = cli.command else {
            panic!("not press");
        };
        assert_eq!(keys, vec!["-", "Down"]);
    }

    #[test]
    fn sizes_parse_with_clear_errors() {
        assert_eq!(parse_size("80x24").unwrap(), (80, 24));
        assert!(
            parse_size("80")
                .unwrap_err()
                .to_string()
                .contains("COLSxROWS")
        );
        assert!(parse_size("1x1").is_err());
    }

    #[test]
    fn the_guide_documents_every_command() {
        let guide = guide();
        for command in DriveCli::command().get_subcommands() {
            let name = command.get_name();
            assert!(
                guide.contains(&format!("drive {name}")),
                "the guide does not mention `drive {name}`"
            );
        }
    }
}
