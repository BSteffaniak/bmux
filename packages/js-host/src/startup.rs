//! What Node's options before a script ask for: modules that run first, files with variables, and
//! the script itself by a name that is not whole.

use std::path::{Path, PathBuf};

use bmux_js::Value;
use bmux_js::host::{Rooted, SettledState};
use bmux_js_resolve::{Resolved, path_to_url, shown};

use crate::host::{Host, Stop};

/// Something that runs before the program.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Preload {
    /// Sets the variables of a file in `process.env` that are not set (`--env-file`).
    Variables(String),
    /// Requires a module (`--require`).
    Require(String),
    /// Imports a module, and waits for it (`--import`).
    Import(String),
}

impl Host {
    /// Sets a property of `process` to `true`, as some options of Node do: `noDeprecation` for
    /// `--no-deprecation`.
    pub fn set_process_flag(&mut self, name: &str) {
        let process = self.process.value();
        if let Value::Object(process) = process {
            let key = self.rt.key(name);
            // A plain new property of a plain object: it cannot fail.
            let _ = self
                .rt
                .create_data_property(process, key, Value::from(true));
        }
    }

    /// Runs what comes before the program. Names are looked for from the working directory.
    ///
    /// # Errors
    ///
    /// * The run ends early (see [`Stop`]): the program does not run then.
    pub fn preload(&mut self, all: &[Preload]) -> Result<(), Stop> {
        let modules = all.iter();
        let modules = modules.filter(|one| !matches!(one, Preload::Variables(_)));
        self.state
            .threads
            .preload
            .replace(modules.cloned().collect());
        for one in all {
            let done = match one {
                Preload::Variables(path) => self.load_variables(path),
                Preload::Require(name) => self.require_first(name),
                Preload::Import(name) => self.import_first(name),
            };
            match done {
                Ok(()) | Err(Stop::Handled) => {}
                Err(stop) => return Err(stop),
            }
        }
        Ok(())
    }

    fn load_variables(&mut self, path: &str) -> Result<(), Stop> {
        let process = self.process.clone();
        self.guarded(|rt, _| {
            let key = rt.key("loadEnvFile");
            let load = rt.get_v(&process.value(), key)?;
            let path = rt.string_value(path);
            rt.call_function(&load, &process.value(), &[path])?;
            Ok(())
        })
    }

    fn require_first(&mut self, name: &str) -> Result<(), Stop> {
        self.guarded(|rt, state| {
            let file = state.directory.join("[preload]");
            let file = rt.string_value(&file.to_string_lossy());
            let made = state.loader(rt, "evaluated", &[file])?;
            let made = rt.root_table().root(made);
            let key = rt.key("require");
            let require = rt.get_v(&made.value(), key)?;
            let name = rt.string_value(name);
            rt.call_function(&require, &Value::Undefined, &[name])?;
            Ok(())
        })?;
        self.checkpoint()
    }

    fn import_first(&mut self, name: &str) -> Result<(), Stop> {
        let own = self.state.directory.join("[preload]");
        let own = path_to_url(&own).map_or_else(String::new, |url| url.href().to_string());
        let code = format!("import {};", quoted(name));
        let promise = self.guarded(|rt, _| rt.start_module(&code, &own))?;
        self.main = Some(self.rt.root_table().root(promise));
        self.guarded(|rt, _| rt.run_jobs())?;
        loop {
            self.checkpoint()?;
            // Without one, its error was handled.
            let main = self.main.as_ref().map(Rooted::value);
            let state = main.and_then(|main| self.rt.promise_state_of(&main));
            if !matches!(state, Some(SettledState::Pending)) {
                self.main = None;
                return Ok(());
            }
            let Some(due) = self.next_round() else {
                return Err(Stop::Unsettled);
            };
            self.wait(due)?;
            self.run_round()?;
        }
    }

    /// The file that Node runs for `path` if that is no file itself: with an extension, or in the
    /// directory it is.
    ///
    /// # Errors
    ///
    /// * There is none, or a restricted run may not look for it. The report is Node's.
    pub fn program_of(&self, path: &Path) -> Result<PathBuf, Stop> {
        let path = self.state.directory.join(path);
        let from = self.state.directory.join("[preload]");
        match self.state.resolver.require(&path.to_string_lossy(), &from) {
            Ok(Resolved::File { path, .. }) => Ok(path),
            _ => Err(Stop::Error(format!(
                "Error: Cannot find module '{}'",
                shown(&path.to_string_lossy())
            ))),
        }
    }
}

/// `text` as a string literal.
fn quoted(text: &str) -> String {
    let mut out = String::from("\"");
    for c in text.chars() {
        match c {
            '"' | '\\' => out.extend(['\\', c]),
            c if c.is_control() || matches!(c, '\u{2028}' | '\u{2029}') => {
                out.extend(c.escape_unicode());
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}
