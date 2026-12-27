#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Turns TypeScript into JavaScript by erasing its types. Nothing is checked.
//!
//! [`to_javascript`] replaces what only the type checker reads with blanks, so that everything
//! else stays on its line and in its column, and errors and stack traces are right without a
//! source map. Enums, namespaces, parameter properties and `import x = …` become the code they
//! stand for, on the lines they were on.
//!
//! Elements (JSX) become calls, as `tsc` makes them, where [`Options::elements`] says how.
//!
//! The parser finds where types begin and end. It leaves most rules of JavaScript itself to the
//! engine that runs the result.

mod class;
mod comments;
mod constant;
mod decorators;
mod edit;
mod element_text;
mod elements;
mod entities;
mod enums;
mod expression;
mod function;
mod lexer;
mod metadata;
mod modules;
mod namespace;
mod parser;
mod statement;
mod transform;
mod types;

use std::borrow::Cow;

pub use edit::JavaScript;

/// How to read TypeScript.
#[derive(Debug, Clone)]
pub struct Options {
    /// Native stack the parser may use before it reports source that nests too deeply.
    pub stack_bytes: usize,
    /// Keep imported names that no value uses. Otherwise they are taken for types and dropped,
    /// and with the last name of an import the import itself, as `tsc` does.
    pub keep_unused_imports: bool,
    /// Read elements (JSX), as in `.tsx` and `.jsx` files. Without this `<a>` is a type.
    pub elements: Option<Elements>,
    /// What decorators are. Without this they are an error with
    /// [`SyntaxError::has_decorators`], so that the settings are only looked for if they matter.
    pub decorators: Option<Decorators>,
}

/// The `compilerOptions` of a `tsconfig.json` for sources with decorators.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)] // Each is a setting of its own.
pub struct Decorators {
    /// `experimentalDecorators`: those that TypeScript had before JavaScript did.
    pub legacy: bool,
    /// `emitDecoratorMetadata`: the legacy ones can ask for the types of what they decorate.
    pub metadata: bool,
    /// `strictNullChecks`: then `string | null` is no `String` in the metadata.
    pub strict_null_checks: bool,
    /// `useDefineForClassFields` is false: fields are set as by `this.a = b`, after the
    /// parameters that are properties, and those without a value are not there.
    pub assign_fields: bool,
}

/// What becomes of elements. Comments at the start of the source can say otherwise, as for `tsc`:
/// `@jsx`, `@jsxFrag`, `@jsxImportSource` and `@jsxRuntime`.
#[derive(Debug, Clone, Default)]
pub struct Elements {
    /// The source is JavaScript, as in `.jsx` files: types are errors, and all imports stay.
    pub javascript: bool,
    /// Which functions they call.
    pub runtime: ElementRuntime,
    /// What [`ElementRuntime::Classic`] calls instead of `React.createElement`.
    pub factory: Option<String>,
    /// What a fragment is for it instead of `React.Fragment`.
    pub fragment: Option<String>,
    /// The package that is imported instead of `react`. With one, the runtime is automatic.
    pub import_source: Option<String>,
    /// The name of the file, which [`ElementRuntime::Development`] passes on.
    pub file_name: String,
    /// Whether the source runs as an ES module, so that it gets an `import` and no `require`.
    /// Otherwise that depends on whether it has imports or exports.
    pub is_module: Option<bool>,
}

/// The `jsx` of a `tsconfig.json`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ElementRuntime {
    /// `react`: `React.createElement`, which has to be in scope.
    #[default]
    Classic,
    /// `react-jsx`: functions of `react/jsx-runtime`, which is imported.
    Automatic,
    /// `react-jsxdev`: `react/jsx-dev-runtime`, which gets the place of each element.
    Development,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            stack_bytes: 512 << 10,
            keep_unused_imports: false,
            elements: None,
            decorators: None,
        }
    }
}

/// Why source cannot be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyntaxError {
    /// Human readable description.
    pub message: Cow<'static, str>,
    /// Byte offset into the source.
    pub offset: usize,
    /// The source ends too early: text after it could make it whole.
    pub unfinished: bool,
    /// Not the source's fault: it nests deeper than [`Options::stack_bytes`] allows.
    pub too_deep: bool,
    /// There are decorators, and [`Options::decorators`] does not say what they are.
    pub has_decorators: bool,
}

impl SyntaxError {
    const fn new(message: Cow<'static, str>, offset: usize) -> Self {
        Self {
            message,
            offset,
            unfinished: false,
            too_deep: false,
            has_decorators: false,
        }
    }

    /// The line and column of the error in `source`, from 1. Columns count UTF-16 units, as
    /// JavaScript's do.
    #[must_use]
    pub fn position(&self, source: &str) -> (usize, usize) {
        let mut offset = self.offset.min(source.len());
        while !source.is_char_boundary(offset) {
            offset -= 1;
        }
        let before = &source[..offset];
        let mut line = 1;
        let mut start = 0;
        let mut characters = before.char_indices().peekable();
        while let Some((at, c)) = characters.next() {
            let pair = c == '\r' && characters.peek().is_some_and(|(_, next)| *next == '\n');
            if lexer::is_line_end(c) && !pair {
                line += 1;
                start = at + c.len_utf8();
            }
        }
        (line, before[start..].encode_utf16().count() + 1)
    }
}

impl core::fmt::Display for SyntaxError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{} (at offset {})", self.message, self.offset)
    }
}

impl std::error::Error for SyntaxError {}

/// The JavaScript of a TypeScript source.
///
/// # Errors
///
/// * The source is not TypeScript, has decorators without settings for them, or nests too deeply.
pub fn to_javascript(source: &str, options: &Options) -> Result<JavaScript, SyntaxError> {
    parser::Parser::new(source, options).run()
}
