//! What was wrong with a configuration, in words a user can act on.
use crate::{
    Captured, Codec, DecodeDetail, DecodeFailure, Error, ErrorKind, PathSegment, Source, SourceId,
    TextLocation, ValuePath,
};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

/// Why a configuration was not taken: which file, which line, which key, and what was
/// expected there. It never holds a configuration value or text of the file.
///
/// Display is meant for the user, so unlike [`Error`] it names the file and the key. Debug
/// redacts both.
#[derive(Clone, PartialEq, Eq)]
pub struct Problem {
    /// Category of the failure.
    pub kind: ErrorKind,
    /// The file it is in; None for sources that are not files.
    pub file: Option<PathBuf>,
    /// Name of the layer it is in, when known.
    pub layer: Option<String>,
    /// Where in the file.
    pub location: Option<TextLocation>,
    /// The key it is about; empty when it is about none.
    pub key: ValuePath,
    /// What is wrong, without the rejected value.
    pub reason: String,
}
impl std::fmt::Debug for Problem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Problem")
            .field("kind", &self.kind)
            .field("location", &self.location)
            .finish_non_exhaustive()
    }
}
impl std::fmt::Display for Problem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match (&self.file, &self.layer) {
            (Some(file), _) => write!(f, "{}", file.display())?,
            (None, Some(layer)) => f.write_str(layer)?,
            (None, None) => f.write_str("configuration")?,
        }
        if let Some(location) = self.location {
            write!(f, ":{}:{}", location.line, location.column)?;
        }
        f.write_str(": ")?;
        if !self.key.is_empty() {
            write!(f, "{}: ", dotted(&self.key))?;
        }
        f.write_str(&self.reason)
    }
}
impl std::error::Error for Problem {}
impl Problem {
    /// A problem found by the program itself. `reason` must not hold a rejected value.
    pub fn new(kind: ErrorKind, reason: impl Into<String>) -> Self {
        Self {
            kind,
            file: None,
            layer: None,
            location: None,
            key: Vec::new(),
            reason: reason.into(),
        }
    }
    /// The same problem, about the value at `key`.
    #[must_use]
    pub fn about(mut self, key: ValuePath) -> Self {
        self.key = key;
        self
    }
    /// The same problem in `source`, on the line that writes its key if the codec knows it.
    #[must_use]
    pub fn found_in(mut self, captured: &Captured, codec: &impl Codec, source: SourceId) -> Self {
        self.set_source(captured.sources(), source);
        if self.location.is_none() && !self.key.is_empty() {
            self.location = captured.locate(codec, source, &self.key);
        }
        self
    }
    fn set_source(&mut self, sources: &[Source], id: SourceId) {
        if let Some(source) = sources.iter().find(|source| source.id == id) {
            self.file.clone_from(&source.path);
            self.layer = Some(source.layer.clone());
        }
    }
    /// The problem of a failed capture, with the file it was reading.
    pub fn from_capture(error: Error, file: Option<&Path>) -> Self {
        Self {
            file: file.map(Path::to_owned),
            location: error.location,
            ..Self::new(error.kind, reason(error.kind))
        }
    }
    /// The problem of an optional file that a symbolic link promises and that is not there.
    pub fn dangling(file: &Path) -> Self {
        Self {
            file: Some(file.to_owned()),
            ..Self::new(ErrorKind::Missing, "it is a link that leads nowhere")
        }
    }
    /// The problem of a failed parse or composition of `captured`.
    pub fn from_error(error: Error, captured: &Captured) -> Self {
        let mut problem = Self {
            location: error.location,
            ..Self::new(error.kind, reason(error.kind))
        };
        if let Some(source) = error.source {
            problem.set_source(captured.sources(), source);
        }
        problem
    }
    /// The problem of a failed decode of what was composed from `captured`.
    pub fn from_decode(failure: &DecodeFailure, captured: &Captured, codec: &impl Codec) -> Self {
        let mut key = failure.path.clone();
        let reason = match &failure.detail {
            DecodeDetail::UnknownField { field, .. } => {
                let last = PathSegment::Key(field.clone());
                if key.last() != Some(&last) {
                    key.push(last);
                }
                "no such setting".to_owned()
            }
            DecodeDetail::MissingField { field } => format!("`{field}` is missing"),
            DecodeDetail::InvalidType { expected }
            | DecodeDetail::InvalidValue { expected }
            | DecodeDetail::InvalidLength { expected } => format!("expected {expected}"),
            DecodeDetail::UnknownVariant { expected } if !expected.is_empty() => {
                format!("expected one of {}", expected.join(", "))
            }
            _ => "the value is not valid".to_owned(),
        };
        let problem = Self::new(failure.error.kind, reason).about(key);
        match failure.error.source {
            Some(source) => problem.found_in(captured, codec, source),
            None => problem,
        }
    }
}
fn reason(kind: ErrorKind) -> &'static str {
    match kind {
        ErrorKind::InvalidContext => "the working directory or environment is not usable",
        ErrorKind::InvalidPolicy => "the way sources are configured is not valid",
        ErrorKind::Missing => "the file does not exist",
        ErrorKind::Io => "the file cannot be read",
        ErrorKind::NotRegular => "it is not a regular file",
        ErrorKind::Symlink => "symbolic links are not allowed here",
        ErrorKind::Boundary => "the file is outside the allowed directory",
        ErrorKind::Duplicate => "the file is used twice",
        ErrorKind::Limit => "the configuration is too large or nested too deeply",
        ErrorKind::Parse => "the text is not valid",
        ErrorKind::Decode => "the value is not valid",
        ErrorKind::TypeMismatch => "the value's type differs between sources",
        ErrorKind::UnknownProfile => "the profile does not exist",
        ErrorKind::ProfileCycle => "the profiles extend each other in a circle",
    }
}
/// `path` as it is written in a TOML document: `a.b."c.d"[2]`.
pub fn dotted(path: &[PathSegment]) -> String {
    let mut out = String::new();
    for segment in path {
        match segment {
            PathSegment::Index(index) => {
                let _ = write!(out, "[{index}]");
            }
            PathSegment::Key(key) => {
                if !out.is_empty() {
                    out.push('.');
                }
                let bare = !key.is_empty()
                    && key
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'));
                if bare {
                    out.push_str(key);
                } else {
                    let _ = write!(out, "{key:?}");
                }
            }
        }
    }
    out
}
