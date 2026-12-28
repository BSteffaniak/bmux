//! Parse outcomes that end the program: help, version and usage errors.

use std::fmt::{self, Display, Formatter, Write as _};

use crate::command::Command;
use crate::style::Paint;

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
/// usage error, rendered plain and with terminal styling.
#[derive(Clone, Debug)]
pub struct Error {
    kind: ErrorKind,
    plain: String,
    styled: String,
}

impl Error {
    /// An outcome whose text `render` paints.
    pub(crate) fn render(kind: ErrorKind, render: impl Fn(Paint) -> String) -> Self {
        Self {
            kind,
            plain: render(Paint::PLAIN),
            styled: render(Paint::STYLED),
        }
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

    /// The message with terminal styling.
    #[must_use]
    pub fn styled(&self) -> &str {
        &self.styled
    }

    /// Prints the message to the stream it belongs on, styled when that
    /// stream wants colour (see [`colour_wanted`](crate::colour_wanted)).
    ///
    /// # Errors
    /// Returns an error when the stream cannot be written.
    pub fn print(&self) -> std::io::Result<()> {
        use std::io::Write as _;
        use switchy_process::IsTerminal as _;
        if self.use_stderr() {
            let stream = switchy_process::stderr();
            let text = self.text_for(stream.is_terminal());
            stream.lock().write_all(text.as_bytes())
        } else {
            let stream = switchy_process::stdout();
            let text = self.text_for(stream.is_terminal());
            stream.lock().write_all(text.as_bytes())
        }
    }

    fn text_for(&self, is_terminal: bool) -> &str {
        if crate::style::colour_wanted(is_terminal, switchy_env::var_os)
            && crate::style::terminal_accepts_styling(is_terminal)
        {
            &self.styled
        } else {
            &self.plain
        }
    }

    /// Prints the message and exits with [`Self::exit_code`].
    pub fn exit(&self) -> ! {
        use std::io::Write as _;
        let _ = self.print();
        let _ = switchy_process::stdout().flush();
        let _ = switchy_process::stderr().flush();
        switchy_process::exit(i32::from(self.exit_code()))
    }
}

impl Display for Error {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str(&self.plain)
    }
}

impl std::error::Error for Error {}

type Render<'cmd> = Box<dyn Fn(Paint) -> String + 'cmd>;

/// Assembles a usage error: the problem, tips, the usage line and where to
/// find more help.
pub struct Report<'cmd> {
    cmd: &'cmd Command,
    kind: ErrorKind,
    text: Render<'cmd>,
    similar: Option<(&'static str, Vec<String>)>,
    tips: Vec<Render<'cmd>>,
    usage: Option<Render<'cmd>>,
}

impl<'cmd> Report<'cmd> {
    pub fn new(cmd: &'cmd Command, kind: ErrorKind, text: impl Fn(Paint) -> String + 'cmd) -> Self {
        Self {
            cmd,
            kind,
            text: Box::new(text),
            similar: None,
            tips: Vec::new(),
            usage: None,
        }
    }

    /// Names similar to what was given, of a kind such as "argument".
    pub fn similar(mut self, what: &'static str, names: Vec<String>) -> Self {
        if !names.is_empty() {
            self.similar = Some((what, names));
        }
        self
    }

    pub fn tip(mut self, tip: impl Fn(Paint) -> String + 'cmd) -> Self {
        self.tips.push(Box::new(tip));
        self
    }

    /// The usage line, painted by `usage`.
    pub fn usage(mut self, usage: impl Fn(Paint) -> String + 'cmd) -> Self {
        self.usage = Some(Box::new(usage));
        self
    }

    pub fn finish(self) -> Error {
        Error::render(self.kind, |paint| self.render(paint))
    }

    fn render(&self, paint: Paint) -> String {
        let mut out = paint.error("error:");
        out.push(' ');
        out.push_str(&(self.text)(paint));
        let mut suggested = false;
        if let Some((what, names)) = &self.similar {
            out.push_str("\n\n");
            suggested = true;
            let _ = write!(out, "  {}", paint.valid("tip:"));
            if names.len() == 1 {
                let _ = write!(out, " a similar {what} exists: ");
            } else {
                let _ = write!(out, " some similar {what}s exist: ");
            }
            let quoted = names
                .iter()
                .map(|name| format!("'{}'", paint.valid(name)))
                .collect::<Vec<_>>();
            out.push_str(&quoted.join(", "));
        }
        if !self.tips.is_empty() {
            if !suggested {
                out.push('\n');
            }
            for tip in &self.tips {
                let _ = write!(out, "\n  {} {}", paint.valid("tip:"), tip(paint));
            }
        }
        if let Some(usage) = &self.usage {
            out.push_str("\n\n");
            out.push_str(&usage(paint));
        }
        match self.cmd.help_hint() {
            Some(hint) => {
                let _ = write!(
                    out,
                    "\n\nFor more information, try '{}'.\n",
                    paint.literal(hint)
                );
            }
            None => out.push('\n'),
        }
        out
    }
}

/// Appends `\n  [name: a, b]`, each value painted as valid, when there are
/// values to list.
pub fn values_list(text: &mut String, name: &str, values: &[String], paint: Paint) {
    if !values.is_empty() {
        let listed = values
            .iter()
            .map(|value| paint.valid(value))
            .collect::<Vec<_>>();
        let _ = write!(text, "\n  [{name}: {}]", listed.join(", "));
    }
}
