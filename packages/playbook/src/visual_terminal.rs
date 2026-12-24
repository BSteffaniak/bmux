//! This process's terminal, as `playbook run --visual` and `--interactive` use it.
use bmux_error::{Context as _, Result};
use bmux_terminal::cursor::{Hide, MoveTo, Show};
use bmux_terminal::event::Event;
use bmux_terminal::style::Print;
use bmux_terminal::terminal::{
    self, Clear, ClearType, EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode,
    enable_raw_mode,
};
use bmux_terminal::{execute, queue};
use std::io::Write as _;
use std::time::Duration;

/// Whether a person is at this process's terminal.
pub(crate) fn is_interactive() -> bool {
    use std::io::IsTerminal as _;
    std::io::stdin().is_terminal() && std::io::stdout().is_terminal()
}

/// The next line of standard input; empty once it ended.
pub(crate) fn read_line() -> Result<String> {
    let mut line = String::new();
    std::io::stdin()
        .read_line(&mut line)
        .context("failed reading playbook control input")?;
    Ok(line)
}

/// The acquired terminal, in raw mode on the alternate screen. Dropping it
/// restores the terminal.
#[derive(Debug)]
pub(crate) struct VisualTerminal {
    active: bool,
}

impl VisualTerminal {
    pub(crate) fn enter() -> Result<Self> {
        enable_raw_mode().context("failed enabling raw mode for visual playbook mode")?;
        if let Err(error) = execute!(std::io::stdout(), EnterAlternateScreen, Hide) {
            let _ = disable_raw_mode();
            return Err(bmux_error::err!(
                "failed entering alternate screen for visual playbook mode: {error}"
            ));
        }
        Ok(Self { active: true })
    }

    pub(crate) fn suspend_for_line_input(&mut self) -> Result<()> {
        if !self.active {
            return Ok(());
        }
        execute!(std::io::stdout(), Show, LeaveAlternateScreen)
            .context("failed leaving alternate screen for DSL prompt")?;
        disable_raw_mode().context("failed disabling raw mode for DSL prompt")?;
        self.active = false;
        Ok(())
    }

    pub(crate) fn resume_after_line_input(&mut self) -> Result<()> {
        if self.active {
            return Ok(());
        }
        enable_raw_mode().context("failed re-enabling raw mode for visual mode")?;
        execute!(std::io::stdout(), EnterAlternateScreen, Hide)
            .context("failed restoring alternate screen for visual mode")?;
        self.active = true;
        Ok(())
    }

    pub(crate) fn size(&self) -> Result<(u16, u16)> {
        Ok(terminal::size()?)
    }
    pub(crate) fn poll_event(&self) -> Result<Option<Event>> {
        if bmux_terminal::event::poll(Duration::ZERO)? {
            Ok(Some(bmux_terminal::event::read()?))
        } else {
            Ok(None)
        }
    }
    pub(crate) fn paint_lines(&mut self, lines: &[String]) -> Result<()> {
        let mut stdout = std::io::stdout().lock();
        queue!(stdout, MoveTo(0, 0), Clear(ClearType::All))?;
        for (row, line) in lines.iter().enumerate() {
            queue!(
                stdout,
                MoveTo(0, u16::try_from(row).unwrap_or(u16::MAX)),
                Print(line)
            )?;
        }
        stdout.flush()?;
        Ok(())
    }
}

impl Drop for VisualTerminal {
    fn drop(&mut self) {
        if self.active {
            let _ = execute!(std::io::stdout(), Show, LeaveAlternateScreen);
            let _ = disable_raw_mode();
        }
    }
}
