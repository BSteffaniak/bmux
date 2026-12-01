//! Parse outcomes that end the program: help, version and usage errors.

use std::fmt::{self, Display, Formatter, Write as _};

use crate::command::Command;

/// Why parsing stopped.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ErrorKind {
    /// Help was requested; the message is the help text.
    DisplayHelp,
    /// A command that needs arguments was given none; the message is its help.
    DisplayHelpOnMissingArgumentOrSubcommand,
    /// The version was requested.
    DisplayVersion,
    UnknownArgument,
    InvalidSubcommand,
    InvalidValue,
    ValueValidation,
    MissingRequiredArgument,
    MissingSubcommand,
    ArgumentConflict,
    NoEquals,
    TooManyValues,
    TooFewValues,
    WrongNumberOfValues,
    InvalidUtf8,
}

/// A parse outcome to print instead of running: help, the version, or a
/// usage error, already rendered.
#[derive(Clone, Debug)]
pub struct Error {
    kind: ErrorKind,
    message: String,
}

impl Error {
    pub(crate) const fn display(kind: ErrorKind, message: String) -> Self {
        Self { kind, message }
    }

    #[must_use]
    pub const fn kind(&self) -> ErrorKind {
        self.kind
    }

    /// Whether the message belongs on standard error.
    #[must_use]
    pub const fn use_stderr(&self) -> bool {
        !matches!(
            self.kind,
            ErrorKind::DisplayHelp | ErrorKind::DisplayVersion
        )
    }

    /// The exit status for this outcome: 0 for help and version, else 2.
    #[must_use]
    pub const fn exit_code(&self) -> u8 {
        if self.use_stderr() { 2 } else { 0 }
    }

    /// Prints the message to the stream it belongs on.
    ///
    /// # Errors
    /// Returns an error when the stream cannot be written.
    pub fn print(&self) -> std::io::Result<()> {
        use std::io::Write as _;
        if self.use_stderr() {
            std::io::stderr().write_all(self.message.as_bytes())
        } else {
            std::io::stdout().write_all(self.message.as_bytes())
        }
    }

    /// Prints the message and exits with [`Self::exit_code`].
    pub fn exit(&self) -> ! {
        let _ = self.print();
        std::process::exit(i32::from(self.exit_code()))
    }
}

impl Display for Error {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Error {}

/// Assembles a usage error: the problem, tips, the usage line and where to
/// find more help.
pub struct Report<'cmd> {
    cmd: &'cmd Command,
    kind: ErrorKind,
    text: String,
    similar: Option<(&'static str, Vec<String>)>,
    tips: Vec<String>,
    usage: Option<String>,
}

impl<'cmd> Report<'cmd> {
    pub(crate) fn new(cmd: &'cmd Command, kind: ErrorKind, text: impl Into<String>) -> Self {
        Self {
            cmd,
            kind,
            text: text.into(),
            similar: None,
            tips: Vec::new(),
            usage: None,
        }
    }

    /// Names similar to what was given, of a kind such as "argument".
    pub(crate) fn similar(mut self, what: &'static str, names: Vec<String>) -> Self {
        if !names.is_empty() {
            self.similar = Some((what, names));
        }
        self
    }

    pub(crate) fn tip(mut self, tip: String) -> Self {
        self.tips.push(tip);
        self
    }

    pub(crate) fn usage(mut self, usage: String) -> Self {
        self.usage = Some(usage);
        self
    }

    pub(crate) fn finish(self) -> Error {
        let mut out = String::from("error: ");
        out.push_str(&self.text);
        let mut suggested = false;
        if let Some((what, names)) = &self.similar {
            out.push_str("\n\n");
            suggested = true;
            let _ = write!(out, "  tip:");
            if names.len() == 1 {
                let _ = write!(out, " a similar {what} exists: ");
            } else {
                let _ = write!(out, " some similar {what}s exist: ");
            }
            let quoted = names
                .iter()
                .map(|name| format!("'{name}'"))
                .collect::<Vec<_>>();
            out.push_str(&quoted.join(", "));
        }
        if !self.tips.is_empty() {
            if !suggested {
                out.push('\n');
            }
            for tip in &self.tips {
                let _ = write!(out, "\n  tip: {tip}");
            }
        }
        if let Some(usage) = &self.usage {
            out.push_str("\n\n");
            out.push_str(usage);
        }
        match self.cmd.help_hint() {
            Some(hint) => {
                let _ = write!(out, "\n\nFor more information, try '{hint}'.\n");
            }
            None => out.push('\n'),
        }
        Error::display(self.kind, out)
    }
}

/// Appends `\n  [name: a, b]` when there are values to list.
pub fn values_list(text: &mut String, name: &str, values: &[String]) {
    if !values.is_empty() {
        let _ = write!(text, "\n  [{name}: {}]", values.join(", "));
    }
}
