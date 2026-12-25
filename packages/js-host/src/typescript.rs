//! TypeScript, whose types are erased before the engine sees it.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use bmux_js::lexer::SyntaxError;
use bmux_ts::{JavaScript, Options};

/// Native stack for reading TypeScript, of what a script thread has.
const STACK_BYTES: usize = 16 << 20;

/// What is run: JavaScript as it was written, or made from TypeScript.
#[derive(Debug, Default)]
pub struct Code {
    source: String,
    erased: Option<JavaScript>,
}

impl Code {
    pub const fn plain(source: String) -> Self {
        Self {
            source,
            erased: None,
        }
    }

    /// TypeScript, whose imports stay where they may be of values that are used `later`.
    pub fn typescript(source: String, later: bool) -> Result<Self, SyntaxError> {
        let options = Options {
            stack_bytes: STACK_BYTES,
            keep_unused_imports: later,
        };
        match bmux_ts::to_javascript(&source, &options) {
            Ok(erased) => Ok(Self {
                source,
                erased: Some(erased),
            }),
            Err(error) => {
                let offset = u32::try_from(error.offset).unwrap_or(u32::MAX);
                Err(SyntaxError {
                    too_deep: error.too_deep,
                    ..SyntaxError::new(error.message, offset)
                })
            }
        }
    }

    /// As it was written.
    pub fn source(&self) -> &str {
        &self.source
    }

    pub fn javascript(&self) -> &str {
        self.erased
            .as_ref()
            .map_or(&self.source, |erased| &erased.code)
    }

    /// It is TypeScript with imports or exports, if only of types.
    pub fn is_typescript_module(&self) -> bool {
        self.erased.as_ref().is_some_and(|erased| erased.is_module)
    }

    /// An error in the JavaScript as one in the source.
    pub fn error_in_source(&self, mut error: SyntaxError) -> SyntaxError {
        if let Some(erased) = &self.erased {
            let offset = erased.source_offset(error.offset as usize);
            error.offset = u32::try_from(offset).unwrap_or(u32::MAX);
        }
        error
    }
}

fn has_extension(path: &Path, extensions: &[&str]) -> bool {
    let extension = path.extension().and_then(|e| e.to_str());
    extension.is_some_and(|extension| extensions.contains(&extension))
}

pub fn is_typescript(path: &Path) -> bool {
    has_extension(path, &["ts", "mts", "cts"])
}

/// A file with syntax for elements, which nothing here reads.
pub fn has_elements(path: &Path) -> bool {
    has_extension(path, &["tsx", "jsx"])
}

/// The files that TypeScript may mean when it imports `path`, if that is not there itself: the
/// source of a `.js` file that a compiler would make, or a name without its extension.
pub fn other_files(path: &Path) -> Vec<PathBuf> {
    for (compiled, source) in [("js", "ts"), ("mjs", "mts"), ("cjs", "cts")] {
        if has_extension(path, &[compiled]) {
            return vec![path.with_extension(source)];
        }
    }
    let with = |extension: &str| {
        let mut name = OsString::from(path);
        name.push(extension);
        PathBuf::from(name)
    };
    vec![
        with(".ts"),
        with(".js"),
        path.join("index.ts"),
        path.join("index.js"),
    ]
}
