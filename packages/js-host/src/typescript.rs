//! TypeScript, whose types are erased before the engine sees it, and elements (JSX), which
//! become calls.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use bmux_js::lexer::SyntaxError;
use bmux_js_resolve::{ElementSettings, Kind, is_in_node_modules};
use bmux_ts::{ElementRuntime, Elements, JavaScript, Options};

use crate::commonjs::kind_of;
use crate::host::State;

/// Native stack for reading TypeScript, of what a script thread has.
const STACK_BYTES: usize = 16 << 20;

/// What is run: JavaScript as it was written, or made from TypeScript.
#[derive(Debug)]
pub struct Code {
    source: Arc<str>,
    erased: Option<JavaScript>,
}

impl Default for Code {
    fn default() -> Self {
        Self::plain(String::new())
    }
}

/// Why a file with elements cannot be run.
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
        }
    }

    /// TypeScript, whose imports stay where they may be of values that are used `later`.
    pub fn typescript(source: String, later: bool) -> Result<Self, SyntaxError> {
        Self::made(source.into(), later, None)
    }

    fn made(
        source: Arc<str>,
        later: bool,
        elements: Option<Elements>,
    ) -> Result<Self, SyntaxError> {
        let options = Options {
            stack_bytes: STACK_BYTES,
            keep_unused_imports: later,
            elements,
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
fn elements(settings: &ElementSettings) -> Result<Elements, String> {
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

impl State {
    /// Reads the source of a file that [has elements](has_elements); what kind of module it is,
    /// if `kind` does not say so.
    pub fn read_elements(
        &self,
        path: &Path,
        source: &str,
        kind: Option<Kind>,
    ) -> Result<(Code, Kind), Unread> {
        // Packages bring no settings.
        let directory = path.parent().filter(|_| !is_in_node_modules(path));
        let settings = directory.map_or_else(
            || Ok(ElementSettings::default()),
            |directory| self.resolver.element_settings(directory),
        );
        let settings = settings.map_err(|error| Unread::Settings(error.message))?;
        let mut elements = elements(&settings).map_err(Unread::Settings)?;
        elements.javascript = !is_typescript(path);
        elements.file_name = path.to_string_lossy().into_owned();
        elements.is_module = kind.map(|kind| kind == Kind::Module);
        let source: Arc<str> = source.into();
        let read = |elements| Code::made(Arc::clone(&source), false, Some(elements));
        let code = read(elements.clone()).map_err(Unread::Syntax)?;
        if let Some(kind) = kind {
            return Ok((code, kind));
        }
        let kind = kind_of(&code);
        if kind == Kind::Module && !code.is_typescript_module() {
            // It has an `await` but no imports, so what was added has to be one.
            elements.is_module = Some(true);
            return Ok((read(elements).map_err(Unread::Syntax)?, kind));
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
