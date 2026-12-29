//! The interactive prompt.

use std::io::{self, Write as _};
use std::time::Duration;

use bmux_js_host::{Host, Stop};
use bmux_tui::geometry::Size;
use bmux_tui::inline::InlineTerminal;
use bmux_tui::terminal_io::{poll_event, terminal_size};

use crate::editor::{Action, CONTINUED, Editor, PROMPT};
use crate::history::History;

/// How long to wait for a key when no timer is due.
const NO_TIMER: Duration = Duration::from_secs(3600);

const HELP: &str = "\
Enter runs an input, or starts another line when it is not whole yet; Alt-Enter always does.
Up and Down bring back earlier inputs, and Ctrl-R searches them. Tab completes a name.
`_` is the last value. `await` works anywhere.
Ctrl-C stops what runs or drops what is typed, Ctrl-L clears the screen, Ctrl-D leaves.
";

/// Why the prompt ends early.
enum End {
    Stop(Stop),
    Terminal(io::Error),
}

impl From<Stop> for End {
    fn from(stop: Stop) -> Self {
        Self::Stop(stop)
    }
}

impl From<io::Error> for End {
    fn from(error: io::Error) -> Self {
        Self::Terminal(error)
    }
}

/// Runs inputs until the user leaves or the script ends the program.
pub fn run(host: &mut Host, env: &[(String, String)]) -> Result<(), Stop> {
    match read_and_run(host, History::load(env)) {
        Ok(()) => Ok(()),
        Err(End::Stop(stop)) => Err(stop),
        Err(End::Terminal(error)) => Err(Stop::Error(format!("Cannot use the terminal: {error}"))),
    }
}

fn read_and_run(host: &mut Host, mut history: History) -> Result<(), End> {
    say(concat!(
        "bmux js ",
        env!("CARGO_PKG_VERSION"),
        " (.help, Ctrl-D leaves)\n"
    ))?;
    while let Some(input) = read_input(host, &history)? {
        say(&(echo(&input) + "\n"))?;
        history.add(&input);
        match input.trim() {
            "" => {}
            ".exit" => break,
            ".help" => say(HELP)?,
            _ => {
                host.run_input(&input)?;
                host.end_line()?;
            }
        }
    }
    Ok(())
}

/// Ends the process by a signal, with the terminal as an open prompt found it.
pub fn end_prompt(signal: i32) {
    restore_terminal();
    // The script's thread waits for keys, which nothing else can end.
    std::process::exit(128 + signal);
}

fn restore_terminal() {
    let _ = bmux_terminal::terminal::disable_raw_mode();
    // Bracketed paste off, the cursor shown. Not through `stdout`, which the prompt's thread may
    // have locked.
    if let Ok(mut terminal) = std::fs::File::options().write(true).open("/dev/tty") {
        let _ = terminal.write_all(b"\x1b[?2004l\x1b[?25h\r\n");
    }
}

fn say(text: &str) -> io::Result<()> {
    let mut out = io::stdout().lock();
    out.write_all(text.as_bytes())?;
    out.flush()
}

/// Lets the user type an input, and timers run meanwhile; `None` to leave. The terminal is as
/// programs expect it whenever script runs.
fn read_input(host: &mut Host, history: &History) -> Result<Option<String>, End> {
    let mut editor = Editor::new(history.inputs());
    let mut hint = false;
    loop {
        let mut terminal = InlineTerminal::enter(io::stdout())?;
        let action = edit(host, &mut editor, &mut terminal);
        terminal.finish()?;
        drop(terminal);
        match action? {
            Some(Action::Enter) => return Ok(Some(editor.text())),
            Some(Action::Leave) => return Ok(None),
            Some(Action::ClearScreen) => say("\x1b[H\x1b[2J")?,
            Some(Action::Interrupt) if !hint => {
                say("Ctrl-D leaves\n")?;
                hint = true;
            }
            Some(_) => {}
            // A timer.
            None => {
                host.run_due()?;
                host.end_line()?;
            }
        }
    }
}

/// Handles keys until one ends the input or needs the terminal back; `None` when a timer is due.
fn edit(
    host: &mut Host,
    editor: &mut Editor,
    terminal: &mut InlineTerminal<io::Stdout>,
) -> io::Result<Option<Action>> {
    let mut redraw = true;
    loop {
        if redraw {
            draw(editor, terminal)?;
        }
        let due = host.next_due();
        if due.is_some_and(|due| due.is_zero()) {
            return Ok(None);
        }
        let event = poll_event(due.unwrap_or(NO_TIMER))?;
        let action = event.map_or(Action::None, |event| editor.handle(&event));
        redraw = action == Action::Redraw;
        match action {
            Action::Redraw | Action::None => {}
            Action::Enter if host.is_unfinished(&editor.text()) => {
                editor.insert_line_break();
                redraw = true;
            }
            Action::Complete => {
                let found = host.complete(&editor.before_cursor());
                redraw = editor.offer(&found) == Action::Redraw;
            }
            action => return Ok(Some(action)),
        }
    }
}

fn draw(editor: &Editor, terminal: &mut InlineTerminal<io::Stdout>) -> io::Result<()> {
    let Size { width, height } = terminal_size()?;
    if width < 4 || height < 2 {
        // No room; a resize draws again.
        return Ok(());
    }
    let (buffer, cursor) = editor.draw(Size::new(width, height));
    terminal.draw_with_cursor(&buffer, cursor)
}

/// The input as it stays on the screen.
fn echo(input: &str) -> String {
    let rows = format!("{PROMPT}{}", input.replace('\n', &format!("\n{CONTINUED}")));
    rows.lines()
        .map(str::trim_end)
        .collect::<Vec<_>>()
        .join("\n")
}
