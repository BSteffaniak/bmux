//! Terminals: which files are some, how large they are, and reading each key as it is pressed.
#![allow(clippy::disallowed_methods, clippy::disallowed_types)] // This is the way to it.

use std::collections::BTreeMap;
use std::io::{self, IsTerminal as _};
use std::sync::Arc;

use super::files::OpenFile;

/// What a terminal was like before.
type Before = system::Settings;

/// The terminals that a script made give each key at once, by the numbers of their files. They
/// are as before when this goes.
#[derive(Default)]
pub struct Raw(BTreeMap<i32, (Arc<OpenFile>, Before)>);

impl Raw {
    /// Whether the terminal gives each key at once from now on, as it is and unshown.
    pub fn set(&mut self, number: i32, open: &Arc<OpenFile>, is_raw: bool) -> io::Result<()> {
        if !open.file().is_terminal() {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        // The number may have been another file's.
        let known = self.0.get(&number);
        if is_raw && known.is_some_and(|(known, _)| Arc::ptr_eq(known, open)) {
            return Ok(());
        }
        if let Some((open, before)) = self.0.remove(&number) {
            let restored = system::restore(open.file(), &before);
            // The other may be gone.
            if !is_raw {
                restored?;
            }
        }
        if is_raw {
            let before = system::set_raw(open.file())?;
            self.0.insert(number, (Arc::clone(open), before));
        }
        Ok(())
    }
}

impl Drop for Raw {
    fn drop(&mut self) {
        for (open, before) in self.0.values() {
            // It may be gone.
            let _ = system::restore(open.file(), before);
        }
    }
}

pub use system::size;

#[cfg(unix)]
mod system {
    use std::fs::File;
    use std::io;

    use rustix::termios::{
        ControlModes, InputModes, LocalModes, OptionalActions, OutputModes, SpecialCodeIndex,
        Termios, tcgetattr, tcgetwinsize, tcsetattr,
    };

    pub type Settings = Termios;

    /// Columns and rows.
    pub fn size(file: &File) -> io::Result<(u16, u16)> {
        let size = tcgetwinsize(file)?;
        Ok((size.ws_col, size.ws_row))
    }

    /// Returns what it was like. What a program prints still starts each line at the left.
    pub fn set_raw(file: &File) -> io::Result<Settings> {
        let before = tcgetattr(file)?;
        let mut raw = before.clone();
        raw.input_modes -= InputModes::BRKINT
            | InputModes::ICRNL
            | InputModes::INPCK
            | InputModes::ISTRIP
            | InputModes::IXON;
        raw.output_modes |= OutputModes::ONLCR;
        raw.control_modes |= ControlModes::CS8;
        raw.local_modes -=
            LocalModes::ECHO | LocalModes::ICANON | LocalModes::IEXTEN | LocalModes::ISIG;
        raw.special_codes[SpecialCodeIndex::VMIN] = 1;
        raw.special_codes[SpecialCodeIndex::VTIME] = 0;
        tcsetattr(file, OptionalActions::Drain, &raw)?;
        Ok(before)
    }

    pub fn restore(file: &File, before: &Settings) -> io::Result<()> {
        Ok(tcsetattr(file, OptionalActions::Now, before)?)
    }
}

/// A console is the only terminal there is.
#[cfg(not(unix))]
mod system {
    use std::fs::File;
    use std::io;

    use bmux_terminal::terminal;

    /// Whether it gave each key at once already.
    pub struct Settings(bool);

    pub fn size(_: &File) -> io::Result<(u16, u16)> {
        terminal::size()
    }

    pub fn set_raw(_: &File) -> io::Result<Settings> {
        let before = Settings(terminal::is_raw_mode_enabled()?);
        terminal::enable_raw_mode()?;
        Ok(before)
    }

    pub fn restore(_: &File, before: &Settings) -> io::Result<()> {
        if before.0 {
            return Ok(());
        }
        terminal::disable_raw_mode()
    }
}
