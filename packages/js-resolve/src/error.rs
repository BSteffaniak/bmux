//! Why a specifier names nothing.

use std::fmt;

use switchy_url::Url;

/// The kind of an [`Error`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Code {
    /// `import` names a file or package that is not there.
    ModuleNotFound,
    /// `require` names a file or package that is not there.
    RequiredNotFound,
    /// `import` names a directory.
    DirectoryImport,
    /// The specifier has a form that can name nothing.
    InvalidSpecifier,
    /// `exports` or `imports` lead out of the package, or are no paths.
    InvalidTarget,
    /// The package does not offer this file.
    NotExported,
    /// The package has no such entry in `imports`.
    ImportNotDefined,
    /// A `package.json` is no JSON, or means nothing.
    InvalidPackage,
    /// A `package.json` is there but cannot be read.
    UnreadablePackage,
    /// A `tsconfig.json` cannot be read, or means nothing.
    InvalidSettings,
    /// `node:` with a name that Node has not.
    UnknownBuiltin,
    /// A URL that does not name a file here.
    UnsupportedUrl,
    /// A module that is in no place names one by its place.
    UnsupportedResolveRequest,
    /// It may be there, but the program may not look. A [`Resolver`](crate::Resolver) never says
    /// so: its [`Files`](crate::Files) know.
    AccessDenied,
}

impl Code {
    /// Node's name for it: the `code` of its error objects.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ModuleNotFound => "ERR_MODULE_NOT_FOUND",
            Self::RequiredNotFound => "MODULE_NOT_FOUND",
            Self::DirectoryImport => "ERR_UNSUPPORTED_DIR_IMPORT",
            Self::InvalidSpecifier => "ERR_INVALID_MODULE_SPECIFIER",
            Self::InvalidTarget => "ERR_INVALID_PACKAGE_TARGET",
            Self::NotExported => "ERR_PACKAGE_PATH_NOT_EXPORTED",
            Self::ImportNotDefined => "ERR_PACKAGE_IMPORT_NOT_DEFINED",
            Self::InvalidPackage | Self::UnreadablePackage => "ERR_INVALID_PACKAGE_CONFIG",
            Self::InvalidSettings => "ERR_INVALID_TSCONFIG",
            Self::UnknownBuiltin => "ERR_UNKNOWN_BUILTIN_MODULE",
            Self::UnsupportedUrl => "ERR_UNSUPPORTED_ESM_URL_SCHEME",
            Self::UnsupportedResolveRequest => "ERR_UNSUPPORTED_RESOLVE_REQUEST",
            Self::AccessDenied => "ERR_ACCESS_DENIED",
        }
    }

    /// Whether Node throws a `TypeError` for it, not a plain `Error`.
    #[must_use]
    pub const fn is_type_error(self) -> bool {
        matches!(
            self,
            Self::InvalidSpecifier | Self::ImportNotDefined | Self::UnsupportedResolveRequest
        )
    }
}

/// Why a specifier names nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error {
    /// Its kind.
    pub code: Code,
    /// What to tell people. It holds names from scripts and files as they are, control
    /// characters included.
    pub message: String,
    /// What the specifier of an `import` leads to, if that is no file here.
    pub url: Option<Box<Url>>,
}

impl Error {
    pub(crate) const fn new(code: Code, message: String) -> Self {
        Self {
            code,
            message,
            url: None,
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Error {}
