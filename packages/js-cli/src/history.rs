//! The inputs of earlier prompts.

use std::fs::{File, OpenOptions};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};

use bmux_config_composition::{AppDirs, Platform};

/// Inputs kept.
const MOST: usize = 1000;
/// The variable naming another file; empty for none.
const FILE_VARIABLE: &str = "BMUX_JS_HISTORY";

/// Inputs, oldest first, and the file they are kept in: one per line, with line breaks and
/// backslashes escaped.
#[derive(Debug, Default)]
pub struct History {
    inputs: Vec<String>,
    file: Option<PathBuf>,
}

impl History {
    /// The history of the user with this environment.
    pub fn load(env: &[(String, String)]) -> Self {
        let file = match env.iter().find(|(name, _)| name == FILE_VARIABLE) {
            Some((_, path)) => (!path.is_empty()).then(|| PathBuf::from(path)),
            None => AppDirs::resolve("bmux", &env.iter().cloned().collect(), Platform::current())
                .ok()
                .map(|dirs| dirs.state.join("js_history")),
        };
        file.map_or_else(Self::default, Self::from_file)
    }

    fn from_file(file: PathBuf) -> Self {
        let bytes = std::fs::read(&file).unwrap_or_default();
        let text = String::from_utf8_lossy(&bytes);
        let mut inputs: Vec<String> = text.lines().map(unescape).collect();
        // Programs append, so now and then the oldest have to go.
        if inputs.len() > 2 * MOST {
            inputs.drain(..inputs.len() - MOST);
            let _ = replace(&file, &inputs);
        }
        Self {
            inputs,
            file: Some(file),
        }
    }

    /// The inputs, oldest first.
    pub fn inputs(&self) -> &[String] {
        &self.inputs
    }

    /// Adds an input, unless it repeats the last one or starts with a space. That it cannot be
    /// kept in the file is no reason to stop.
    pub fn add(&mut self, input: &str) {
        let again = self.inputs.last().is_some_and(|last| last == input);
        if again || input.trim().is_empty() || input.starts_with(' ') {
            return;
        }
        self.inputs.push(input.to_string());
        if let Some(file) = &self.file {
            let _ = append(file, input);
        }
    }
}

fn append(file: &Path, input: &str) -> io::Result<()> {
    if let Some(directory) = file.parent() {
        std::fs::create_dir_all(directory)?;
    }
    let mut line = escape(input);
    line.push('\n');
    private(OpenOptions::new().append(true).create(true))
        .open(file)?
        .write_all(line.as_bytes())
}

/// Writes the file anew, whole or not at all.
fn replace(file: &Path, inputs: &[String]) -> io::Result<()> {
    let mut beside = file.as_os_str().to_owned();
    beside.push(format!(".{}", std::process::id()));
    let beside = PathBuf::from(beside);
    let write = |mut to: File| {
        let text: String = inputs.iter().map(|input| escape(input) + "\n").collect();
        to.write_all(text.as_bytes())
    };
    private(OpenOptions::new().write(true).create_new(true))
        .open(&beside)
        .and_then(write)
        .and_then(|()| std::fs::rename(&beside, file))
        .inspect_err(|_| {
            let _ = std::fs::remove_file(&beside);
        })
}

/// Makes files only the user can read: inputs may hold secrets.
#[cfg_attr(not(unix), allow(clippy::missing_const_for_fn))]
fn private(options: &mut OpenOptions) -> &mut OpenOptions {
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(options, 0o600);
    options
}

fn escape(input: &str) -> String {
    input
        .replace('\\', "\\\\")
        .replace('\n', "\\n")
        .replace('\r', "\\r")
}

fn unescape(line: &str) -> String {
    let mut input = String::with_capacity(line.len());
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        input.push(match c {
            '\\' => match chars.next() {
                Some('n') => '\n',
                Some('r') => '\r',
                Some(other) => other,
                None => c,
            },
            c => c,
        });
    }
    input
}

#[cfg(test)]
mod tests {
    use super::{History, MOST};
    use std::path::PathBuf;

    fn file(name: &str) -> PathBuf {
        let directory = std::env::temp_dir().join(format!("bmux-js-{name}-{}", std::process::id()));
        let file = directory.join(name);
        let _ = std::fs::remove_file(&file);
        file
    }

    #[test]
    fn inputs_come_back_as_they_were() {
        let file = file("inputs");
        let env = [("BMUX_JS_HISTORY".to_string(), file.display().to_string())];
        let mut history = History::load(&env);
        for input in ["1", "1", " secret", "", "a = `\n\\n\\\\`", "caf\u{e9}\r"] {
            history.add(input);
        }
        let kept = ["1", "a = `\n\\n\\\\`", "caf\u{e9}\r"];
        assert_eq!(history.inputs(), kept);
        assert_eq!(History::load(&env).inputs(), kept);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&file).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        std::fs::remove_dir_all(file.parent().unwrap()).unwrap();
    }

    #[test]
    fn the_oldest_inputs_go() {
        let file = file("oldest");
        let mut history = History::from_file(file.clone());
        for i in 0..=2 * MOST {
            history.add(&i.to_string());
        }
        let kept = History::from_file(file.clone());
        assert_eq!(kept.inputs().len(), MOST);
        assert_eq!(kept.inputs().last(), Some(&(2 * MOST).to_string()));
        assert_eq!(History::from_file(file.clone()).inputs(), kept.inputs());
        std::fs::remove_dir_all(file.parent().unwrap()).unwrap();
    }

    #[test]
    fn no_file_is_needed() {
        let mut history = History::load(&[("BMUX_JS_HISTORY".to_string(), String::new())]);
        history.add("1");
        assert_eq!(history.inputs(), ["1"]);
        assert!(history.file.is_none());
        // Nor a home.
        assert!(History::load(&[]).file.is_none());
    }
}
