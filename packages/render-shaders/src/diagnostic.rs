//! What is wrong with a shader, and where.

use std::fmt;

use switchy_error_derive::Error;

/// Whether a finding stops the shader from being used.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Severity {
    Error,
    Warning,
}

/// One finding, at a place in a file of the shader when it has one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Diagnostic {
    pub severity: Severity,
    /// The file as the package names it.
    pub file: String,
    /// Line and column, both from 1.
    pub place: Option<(u32, u32)>,
    pub message: String,
}

impl Diagnostic {
    pub(crate) fn error(
        file: impl Into<String>,
        place: Option<(u32, u32)>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            severity: Severity::Error,
            file: file.into(),
            place,
            message: message.into(),
        }
    }

    pub(crate) fn warning(file: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            severity: Severity::Warning,
            file: file.into(),
            place: None,
            message: message.into(),
        }
    }
}

impl fmt::Display for Diagnostic {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.file)?;
        if let Some((line, column)) = self.place {
            write!(formatter, ":{line}:{column}")?;
        }
        let kind = match self.severity {
            Severity::Error => "error",
            Severity::Warning => "warning",
        };
        write!(formatter, ": {kind}: {}", self.message)
    }
}

/// Why a shader cannot be used.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ShaderError {
    #[error("{0}: {1}")]
    Read(String, String),
    #[error("{}", list(.0))]
    Invalid(Vec<Diagnostic>),
}

impl ShaderError {
    /// There is no shader `name` here. A theme may name one of a plugin that is only on the
    /// machine it came from.
    #[must_use]
    pub fn missing(name: &str) -> Self {
        let plugin = name
            .split_once('/')
            .map(|(plugin, _)| plugin)
            .filter(|plugin| plugin.contains('.') && !plugin.starts_with(['.', '~']));
        let what = plugin.map_or_else(
            || "there is no such shader".to_owned(),
            |id| {
                format!(
                    "it is not on this machine; it comes with the plugin {id}, which \
                     `bmux plugin install {id}` installs"
                )
            },
        );
        Self::Read(name.to_owned(), what)
    }

    /// Every finding, a failure to read included.
    #[must_use]
    pub fn diagnostics(&self) -> Vec<Diagnostic> {
        match self {
            Self::Read(file, message) => vec![Diagnostic::error(file, None, message)],
            Self::Invalid(diagnostics) => diagnostics.clone(),
        }
    }
}

impl From<Diagnostic> for ShaderError {
    fn from(diagnostic: Diagnostic) -> Self {
        Self::Invalid(vec![diagnostic])
    }
}

fn list(diagnostics: &[Diagnostic]) -> String {
    diagnostics
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("\n")
}
