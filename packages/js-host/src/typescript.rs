//! TypeScript, whose types are erased before the engine sees it, and elements (JSX), which
//! become calls.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use bmux_js::lexer::SyntaxError;
use bmux_js_resolve::{CompilerSettings, Kind, is_in_node_modules};
use bmux_ts::{Decorators, ElementRuntime, Elements, JavaScript, Options};

use crate::commonjs::kind_of;
use crate::host::State;

/// Native stack for reading TypeScript, of what a script thread has.
const STACK_BYTES: usize = 16 << 20;

/// What is run: JavaScript as it was written, or made from TypeScript.
#[derive(Debug)]
pub struct Code {
    source: Arc<str>,
    erased: Option<JavaScript>,
    /// The host wrote it: it is not what is in the file of its name.
    is_ours: bool,
    /// Its file starts with a byte order mark, which is not in `source`.
    has_mark: bool,
}

impl Default for Code {
    fn default() -> Self {
        Self::plain(String::new())
    }
}

/// Why a file cannot be read.
pub enum Unread {
    /// Its `tsconfig.json` is at fault.
    Settings(String),
    Syntax(SyntaxError),
}

impl Code {
    pub fn plain(source: String) -> Self {
        Self {
            source: source.into(),
            erased: None,
            is_ours: false,
            has_mark: false,
        }
    }

    /// JavaScript of the host's that stands for the file of its name.
    pub fn ours(source: String) -> Self {
        Self {
            is_ours: true,
            ..Self::plain(source)
        }
    }

    pub fn marked(self, has_mark: bool) -> Self {
        Self { has_mark, ..self }
    }

    pub const fn has_mark(&self) -> bool {
        self.has_mark
    }

    /// Its JavaScript was made here.
    pub const fn is_typescript(&self) -> bool {
        self.erased.is_some()
    }

    pub const fn is_ours(&self) -> bool {
        self.is_ours
    }

    /// TypeScript that is in no file, whose imports stay where they may be of values that are
    /// used `later`. Its decorators are those of JavaScript.
    pub fn typescript(source: String, later: bool) -> Result<Self, SyntaxError> {
        let options = Options {
            keep_unused_imports: later,
            decorators: Some(Decorators::default()),
            ..options()
        };
        Self::made(source.into(), &options).map_err(engine_error)
    }

    fn made(source: Arc<str>, options: &Options) -> Result<Self, bmux_ts::SyntaxError> {
        let erased = Some(bmux_ts::to_javascript(&source, options)?);
        Ok(Self {
            source,
            erased,
            is_ours: false,
            has_mark: false,
        })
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

    /// The source, and the offset in it of what is at `offset` in the JavaScript.
    pub fn origin(&self, offset: u32) -> (Arc<str>, u32) {
        let at = self.erased.as_ref().map_or(offset, |erased| {
            u32::try_from(erased.source_offset(offset as usize)).unwrap_or(u32::MAX)
        });
        (Arc::clone(&self.source), at)
    }

    /// Whether [`Self::origin`] is any other than the JavaScript itself.
    pub fn has_generated_code(&self) -> bool {
        let erased = self.erased.as_ref();
        erased.is_some_and(JavaScript::has_generated_code)
    }

    /// It is TypeScript with imports or exports, if only of types.
    pub fn is_typescript_module(&self) -> bool {
        self.erased.as_ref().is_some_and(|erased| erased.is_module)
    }

    /// An error in the JavaScript as one in the source.
    pub fn error_in_source(&self, mut error: SyntaxError) -> SyntaxError {
        error.offset = self.origin(error.offset).1;
        error
    }
}

fn options() -> Options {
    Options {
        stack_bytes: STACK_BYTES,
        ..Options::default()
    }
}

/// The error as the engine says it.
fn engine_error(error: bmux_ts::SyntaxError) -> SyntaxError {
    let offset = u32::try_from(error.offset).unwrap_or(u32::MAX);
    SyntaxError {
        too_deep: error.too_deep,
        ..SyntaxError::new(error.message, offset)
    }
}

fn has_extension(path: &Path, extensions: &[&str]) -> bool {
    let extension = path.extension().and_then(|e| e.to_str());
    extension.is_some_and(|extension| extensions.contains(&extension))
}

pub fn is_typescript(path: &Path) -> bool {
    has_extension(path, &["ts", "tsx", "mts", "cts"])
}

/// A file with syntax for elements.
pub fn has_elements(path: &Path) -> bool {
    has_extension(path, &["tsx", "jsx"])
}

/// Whether `path` is a file whose imports bundlers and compilers read, not Node.
pub fn is_compiled(path: &Path) -> bool {
    is_typescript(path) || has_elements(path)
}

/// What `settings` make of elements.
fn elements(settings: &CompilerSettings) -> Result<Elements, String> {
    let jsx = settings.jsx.as_deref().unwrap_or("react");
    let runtime = match jsx.to_ascii_lowercase().as_str() {
        "react" => ElementRuntime::Classic,
        "react-jsx" => ElementRuntime::Automatic,
        "react-jsxdev" => ElementRuntime::Development,
        value => {
            let file = settings.file.as_deref().unwrap_or_else(|| Path::new(""));
            let why = match value {
                "preserve" | "react-native" => "leaves JSX as it is, which cannot be run",
                _ => "is no value for it",
            };
            return Err(format!(
                "\"jsx\": \"{jsx}\" in {} {why}: use \"react-jsx\" or \"react\"",
                file.display()
            ));
        }
    };
    Ok(Elements {
        runtime,
        factory: settings.factory.clone(),
        fragment: settings.fragment.clone(),
        import_source: settings.import_source.clone(),
        ..Elements::default()
    })
}

/// What `settings` make of decorators, and of fields in files that have some.
fn decorators(settings: &CompilerSettings) -> Result<Decorators, String> {
    let is_set = |option| option == Some(true);
    let defines_fields = settings.defines_fields();
    Ok(Decorators {
        legacy: is_set(settings.experimental_decorators),
        metadata: is_set(settings.decorator_metadata),
        strict_null_checks: settings.has_strict_nulls(),
        assign_fields: !defines_fields.map_err(|error| error.message)?,
    })
}

impl State {
    fn settings(&self, path: &Path) -> Result<CompilerSettings, Unread> {
        // Packages bring no settings.
        let directory = path.parent().filter(|_| !is_in_node_modules(path));
        let settings = directory.map_or_else(
            || Ok(CompilerSettings::default()),
            |directory| self.resolver.compiler_settings(directory),
        );
        settings.map_err(|error| Unread::Settings(error.message))
    }

    /// Reads TypeScript without elements. Only for files with decorators, settings are looked for.
    pub fn read_typescript(&self, path: &Path, source: &str) -> Result<Code, Unread> {
        let source: Arc<str> = source.into();
        let mut options = options();
        let read = Code::made(Arc::clone(&source), &options);
        let read = match read {
            Err(error) if error.has_decorators => {
                let settings = self.settings(path)?;
                options.decorators = Some(decorators(&settings).map_err(Unread::Settings)?);
                Code::made(source, &options)
            }
            read => read,
        };
        read.map_err(|error| Unread::Syntax(engine_error(error)))
    }

    /// Reads the source of a file that [has elements](has_elements); what kind of module it is,
    /// if `kind` does not say so.
    pub fn read_elements(
        &self,
        path: &Path,
        source: &str,
        kind: Option<Kind>,
    ) -> Result<(Code, Kind), Unread> {
        let settings = self.settings(path)?;
        let mut elements = elements(&settings).map_err(Unread::Settings)?;
        elements.javascript = !is_typescript(path);
        elements.file_name = path.to_string_lossy().into_owned();
        elements.is_module = kind.map(|kind| kind == Kind::Module);
        let source: Arc<str> = source.into();
        let read = |elements| {
            let mut options = Options {
                elements: Some(elements),
                ..options()
            };
            let mut read = Code::made(Arc::clone(&source), &options);
            if read.as_ref().is_err_and(|error| error.has_decorators) {
                options.decorators = Some(decorators(&settings).map_err(Unread::Settings)?);
                read = Code::made(Arc::clone(&source), &options);
            }
            read.map_err(|error| Unread::Syntax(engine_error(error)))
        };
        let code = read(elements.clone())?;
        if let Some(kind) = kind {
            return Ok((code, kind));
        }
        let kind = kind_of(&code);
        if kind == Kind::Module && !code.is_typescript_module() {
            // It has an `await` but no imports, so what was added has to be one.
            elements.is_module = Some(true);
            return Ok((read(elements)?, kind));
        }
        Ok((code, kind))
    }
}

/// The files that TypeScript may mean when it imports `path`, if that is not there itself: the
/// source of a `.js` file that a compiler would make, or a name without its extension.
pub fn other_files(path: &Path) -> Vec<PathBuf> {
    const ENDS: [&str; 4] = ["ts", "tsx", "js", "jsx"];
    let sources: [(&str, &[&str]); 4] = [
        ("js", &["ts", "tsx"]),
        ("jsx", &["tsx"]),
        ("mjs", &["mts"]),
        ("cjs", &["cts"]),
    ];
    for (compiled, sources) in sources {
        if has_extension(path, &[compiled]) {
            let sources = sources.iter();
            return sources.map(|end| path.with_extension(end)).collect();
        }
    }
    let with = |extension: &str| {
        let mut name = OsString::from(path);
        name.push(extension);
        PathBuf::from(name)
    };
    let files = ENDS.map(|end| with(&format!(".{end}")));
    let indexes = ENDS.map(|end| path.join(format!("index.{end}")));
    files.into_iter().chain(indexes).collect()
}
