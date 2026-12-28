//! The terminal of a simulated process, which shows what is typed again however a prompt ends.
use bmux_error::{Result, Context as _};
use switchy_process::simulator::host::Terminal;

pub(super) struct Echo {
    terminal: Terminal,
    shown: bool,
}

impl Echo {
    pub(super) fn hide() -> Result<Self> {
        let terminal = Terminal::open().context("cannot protect secret input")?;
        let shown = terminal
            .set_echo(false)
            .context("cannot protect secret input")?;
        Ok(Self { terminal, shown })
    }
}

impl Drop for Echo {
    fn drop(&mut self) {
        let _ = self.terminal.set_echo(self.shown);
    }
}
