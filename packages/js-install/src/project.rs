//! The scripts of a project's own `package.json`, and what `npm run` tells them.

use std::borrow::Cow;
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use serde::de::{Deserialize, Deserializer, IgnoredAny, MapAccess, Visitor};
use serde_json::Value;

use crate::error::{Error, Result, io, wrong};
use crate::scripts::{package_variables, read_package};

/// The nearest `package.json`.
#[derive(Debug, Clone)]
pub struct Project {
    /// The directory it is in.
    pub directory: PathBuf,
    package: Value,
    /// In the order of the file.
    scripts: Vec<(String, String)>,
}

impl Project {
    /// The project that `directory` belongs to: the nearest one, as `npm run` takes it.
    ///
    /// # Errors
    ///
    /// * Its `package.json` cannot be read.
    pub fn find(directory: &Path) -> Result<Option<Self>> {
        for directory in directory.ancestors() {
            let found = Self::in_directory(directory)?;
            if found.is_some() {
                return Ok(found);
            }
        }
        Ok(None)
    }

    /// The project of the `package.json` in `directory` itself.
    pub(crate) fn in_directory(directory: &Path) -> Result<Option<Self>> {
        let file = directory.join("package.json");
        let text = match fs::read_to_string(&file) {
            // (Something above is no directory.)
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) =>
            {
                return Ok(None);
            }
            text => text.map_err(io("read", &file))?,
        };
        Self::parse(directory, &text)
            .map(Some)
            .map_err(|why| Error::Message(format!("Cannot read {}: {why}", file.display())))
    }

    /// The directory of the nearest `package.json`, whatever is in it.
    #[must_use]
    pub fn nearest(directory: &Path) -> Option<PathBuf> {
        let mut directories = directory.ancestors();
        directories
            .find(|directory| directory.join("package.json").exists())
            .map(Path::to_path_buf)
    }

    /// The name of the package in `directory`, if there is one.
    #[must_use]
    pub fn name_of(directory: &Path) -> Option<String> {
        let package = read_package(directory);
        package["name"].as_str().map(str::to_string)
    }

    fn parse(directory: &Path, text: &str) -> std::result::Result<Self, serde_json::Error> {
        let text = text.strip_prefix('\u{feff}').unwrap_or(text);
        let package: Value = serde_json::from_str(text)?;
        let scripts = if package.is_object() {
            serde_json::from_str::<Scripts>(text)?.0
        } else {
            Vec::new()
        };
        Ok(Self {
            directory: directory.to_path_buf(),
            package,
            scripts,
        })
    }

    pub(crate) fn field(&self, name: &str) -> &Value {
        &self.package[name]
    }

    /// The name of its package.
    #[must_use]
    pub fn name(&self) -> Option<&str> {
        let name = self.package["name"].as_str();
        name.filter(|name| !name.is_empty())
    }

    /// Its name, or without one, that of its directory, as npm calls a workspace.
    #[must_use]
    pub fn short_name(&self) -> Cow<'_, str> {
        self.name().map_or_else(
            || {
                let last = self.directory.file_name();
                last.unwrap_or_default().to_string_lossy()
            },
            Cow::Borrowed,
        )
    }

    /// The names of the packages it depends on, also to be built.
    pub(crate) fn needs(&self) -> impl Iterator<Item = &str> {
        let lists = ["dependencies", "devDependencies", "optionalDependencies"];
        let lists = lists.into_iter();
        let lists = lists.filter_map(|list| self.package[list].as_object());
        lists.flat_map(|list| list.keys().map(String::as_str))
    }

    /// All scripts by name.
    #[must_use]
    pub fn scripts(&self) -> &[(String, String)] {
        &self.scripts
    }

    #[must_use]
    pub fn script(&self, name: &str) -> Option<&str> {
        let mut scripts = self.scripts.iter();
        scripts
            .find(|(other, _)| other == name)
            .map(|(_, script)| script.as_str())
    }

    /// `NAME@VERSION`, if it has both.
    #[must_use]
    pub fn label(&self) -> Option<String> {
        let text = |field: &str| {
            let text = self.package[field].as_str();
            text.filter(|text| !text.is_empty())
        };
        Some(format!("{}@{}", text("name")?, text("version")?))
    }

    /// The names of scripts that are close to `name`, best first.
    #[must_use]
    pub fn suggestions(&self, name: &str) -> Vec<&str> {
        let length = name.chars().count();
        let mut close: Vec<(usize, &str)> = self
            .scripts
            .iter()
            .map(|(other, _)| (distance(name, other), other.as_str()))
            // As npm.
            .filter(|(distance, _)| distance * 10 < length * 4)
            .collect();
        close.sort_by_key(|(distance, _)| *distance);
        close.into_iter().take(3).map(|(_, name)| name).collect()
    }

    /// What npm tells `script`, which runs for `event`, of itself and its package.
    #[must_use]
    pub fn variables(&self, event: &str, script: &str) -> Vec<(OsString, OsString)> {
        let own = [
            ("npm_lifecycle_event", OsString::from(event)),
            ("npm_lifecycle_script", OsString::from(script)),
            (
                "npm_package_json",
                self.directory.join("package.json").into(),
            ),
        ];
        let own = own.map(|(name, value)| (OsString::from(name), value));
        package_variables(&self.package)
            .into_iter()
            .map(|(name, value)| (name.into(), value.into()))
            .chain(own)
            .collect()
    }

    /// `PATH` for its scripts: `first`, the commands of packages from its directory upward, and
    /// `rest`.
    ///
    /// # Errors
    ///
    /// * One of these directories has a character that separates them.
    pub fn path(&self, first: Option<&Path>, rest: &[PathBuf]) -> Result<OsString> {
        let commands = self.directory.ancestors();
        let commands = commands.map(|above| above.join("node_modules").join(".bin"));
        let first = first.map(Path::to_path_buf).into_iter();
        std::env::join_paths(first.chain(commands).chain(rest.iter().cloned())).or_else(|_| {
            wrong(format!(
                "{} has a character that no directory in PATH may have, so scripts cannot run in it",
                self.directory.display()
            ))
        })
    }
}

/// `scripts` of a `package.json` in its order. What is no text is left out, as npm does.
struct Scripts(Vec<(String, String)>);

impl<'de> Deserialize<'de> for Scripts {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        struct Package;

        impl<'de> Visitor<'de> for Package {
            type Value = Scripts;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("an object")
            }

            fn visit_map<A: MapAccess<'de>>(
                self,
                mut map: A,
            ) -> std::result::Result<Scripts, A::Error> {
                let mut scripts = Scripts(Vec::new());
                while let Some(key) = map.next_key::<String>()? {
                    if key == "scripts" {
                        scripts.0 = map.next_value::<Entries>()?.0;
                    } else {
                        map.next_value::<IgnoredAny>()?;
                    }
                }
                Ok(scripts)
            }
        }

        deserializer.deserialize_map(Package)
    }
}

/// The texts of an object; nothing if it is something else.
struct Entries(Vec<(String, String)>);

impl<'de> Deserialize<'de> for Entries {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        struct Any;

        impl<'de> Visitor<'de> for Any {
            type Value = Entries;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("scripts")
            }

            fn visit_map<A: MapAccess<'de>>(
                self,
                mut map: A,
            ) -> std::result::Result<Entries, A::Error> {
                let mut all: Vec<(String, String)> = Vec::new();
                while let Some((name, value)) = map.next_entry::<String, Value>()? {
                    all.retain(|(other, _)| *other != name);
                    if let Value::String(script) = value {
                        all.push((name, script));
                    }
                }
                Ok(Entries(all))
            }

            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut all: A,
            ) -> std::result::Result<Entries, A::Error> {
                while all.next_element::<IgnoredAny>()?.is_some() {}
                Ok(Entries(Vec::new()))
            }

            fn visit_unit<E>(self) -> std::result::Result<Entries, E> {
                Ok(Entries(Vec::new()))
            }

            fn visit_bool<E>(self, _: bool) -> std::result::Result<Entries, E> {
                Ok(Entries(Vec::new()))
            }

            fn visit_i64<E>(self, _: i64) -> std::result::Result<Entries, E> {
                Ok(Entries(Vec::new()))
            }

            fn visit_u64<E>(self, _: u64) -> std::result::Result<Entries, E> {
                Ok(Entries(Vec::new()))
            }

            fn visit_f64<E>(self, _: f64) -> std::result::Result<Entries, E> {
                Ok(Entries(Vec::new()))
            }

            fn visit_str<E>(self, _: &str) -> std::result::Result<Entries, E> {
                Ok(Entries(Vec::new()))
            }
        }

        deserializer.deserialize_any(Any)
    }
}

/// How many characters have to be put in, left out or changed to make `b` of `a`.
fn distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, a) in a.chars().enumerate() {
        let mut before = row[0];
        row[0] = i + 1;
        for (j, b) in b.iter().enumerate() {
            let changed = before + usize::from(a != *b);
            before = row[j + 1];
            row[j + 1] = changed.min(before + 1).min(row[j] + 1);
        }
    }
    row[b.len()]
}

/// `script` with `arguments` behind it, for the shell that runs it. It gets each of them as it is.
/// `path` and `directory` are where the shell finds the script's command.
#[must_use]
pub fn command_line(
    script: &str,
    arguments: &[OsString],
    path: &OsStr,
    directory: &Path,
) -> OsString {
    let mut line = OsString::from(script);
    #[cfg(windows)]
    let is_batch = is_batch(script, path, directory);
    #[cfg(not(windows))]
    let _ = (path, directory);
    for argument in arguments {
        line.push(" ");
        #[cfg(windows)]
        line.push(for_cmd(&argument.to_string_lossy(), is_batch));
        #[cfg(not(windows))]
        line.push(for_sh(argument));
    }
    line
}

/// `argument` for `sh`.
#[cfg(unix)]
fn for_sh(argument: &OsStr) -> OsString {
    use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
    let bytes = argument.as_bytes();
    let is_plain = |b: &u8| b.is_ascii_alphanumeric() || b"_@%+=:,./-".contains(b);
    if !bytes.is_empty() && bytes.iter().all(is_plain) {
        return argument.to_os_string();
    }
    let mut out = vec![b'\''];
    for byte in bytes {
        match byte {
            b'\'' => out.extend(b"'\\''"),
            byte => out.push(*byte),
        }
    }
    out.push(b'\'');
    OsString::from_vec(out)
}

/// `argument` for `cmd.exe` and the program it starts, as npm quotes it. One that is a batch file
/// reads its line once more.
#[cfg(any(windows, test))]
fn for_cmd(argument: &str, is_batch: bool) -> String {
    if argument.is_empty() {
        return "\"\"".to_string();
    }
    let mut quoted = String::new();
    if argument.contains([' ', '\t', '\n', '\u{b}', '"']) {
        quoted.push('"');
        let mut slashes = 0;
        for c in argument.chars() {
            match c {
                '\\' => {
                    slashes += 1;
                    continue;
                }
                // Backslashes mean something only before a quotation mark.
                '"' => quoted.extend(std::iter::repeat_n('\\', slashes * 2 + 1)),
                _ => quoted.extend(std::iter::repeat_n('\\', slashes)),
            }
            slashes = 0;
            quoted.push(c);
        }
        quoted.extend(std::iter::repeat_n('\\', slashes * 2));
        quoted.push('"');
    } else {
        quoted.push_str(argument);
    }
    for _ in 0..=usize::from(is_batch) {
        let mut escaped = String::new();
        for c in quoted.chars() {
            if " !%^&()<>|\"".contains(c) {
                escaped.push('^');
            }
            escaped.push(c);
        }
        quoted = escaped;
    }
    quoted
}

/// The first word of a script: its command.
#[cfg(any(windows, test))]
fn command_of(script: &str) -> String {
    let mut is_quoted = false;
    let ends = |c: char| {
        is_quoted ^= c == '"';
        c == ' ' && !is_quoted
    };
    let command = script.trim_start().split(ends).next().unwrap_or_default();
    command.replace('"', "")
}

/// Whether the command of `script` is a batch file, as those in `node_modules/.bin` are.
#[cfg(windows)]
fn is_batch(script: &str, path: &OsStr, directory: &Path) -> bool {
    let command = command_of(script);
    let endings = std::env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".to_string());
    let has_directory = command.contains(['/', '\\']);
    let around = std::iter::once(directory.to_path_buf());
    let others = std::env::split_paths(path).filter(|_| !has_directory);
    let found = around.chain(others).find_map(|directory| {
        let whole = directory.join(&command);
        if whole.extension().is_some() && whole.is_file() {
            return Some(whole);
        }
        endings
            .split(';')
            .map(|ending| directory.join(format!("{command}{ending}")))
            .find(|file| file.is_file())
    });
    let found = found.unwrap_or_else(|| PathBuf::from(command));
    found.extension().is_some_and(|ending| {
        ending.eq_ignore_ascii_case("cmd") || ending.eq_ignore_ascii_case("bat")
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::Directory;

    fn project(text: &str) -> Project {
        Project::parse(Path::new("/p"), text).unwrap()
    }

    #[test]
    fn scripts_are_those_of_the_nearest_package() {
        let directory = Directory::new();
        directory.write(&[
            ("package.json", r#"{"name": "outer", "version": "1.0.0"}"#),
            (
                "packages/a/package.json",
                "\u{feff}{\"scripts\": {\"z\": \"1\", \"a\": \"2\"}}",
            ),
            ("packages/a/src/x.js", ""),
            ("packages/b/x.js", ""),
            ("broken/package.json", "{\"scripts\": {"),
        ]);
        let found = |name: &str| Project::find(&directory.path(name)).unwrap().unwrap();
        let inner = found("packages/a/src");
        assert_eq!(inner.directory, directory.path("packages/a"));
        assert_eq!(inner.label(), None);
        let names: Vec<_> = inner.scripts().iter().map(|(name, _)| name).collect();
        assert_eq!(names, ["z", "a"]);
        assert_eq!(found("packages/b").label().unwrap(), "outer@1.0.0");
        let error = Project::find(&directory.path("broken")).unwrap_err();
        assert!(
            error.to_string().contains("broken/package.json: EOF")
                || cfg!(windows) && error.to_string().contains("package.json: EOF"),
            "{error}"
        );
    }

    #[test]
    fn what_is_no_script_is_left_out() {
        let odd = project(r#"{"scripts": {"a": 1, "b": null, "c": "x", "c": "y", "d": ["z"]}}"#);
        assert_eq!(odd.scripts(), [("c".to_string(), "y".to_string())]);
        for none in [
            "{}",
            "[]",
            "3",
            r#"{"scripts": null}"#,
            r#"{"scripts": [1, "a"]}"#,
            r#"{"scripts": "a"}"#,
            r#"{"scripts": 1.5}"#,
            r#"{"scripts": -1}"#,
            r#"{"scripts": true}"#,
        ] {
            assert_eq!(project(none).scripts(), [], "{none}");
        }
    }

    #[test]
    fn near_misses_are_suggested() {
        let some =
            project(r#"{"scripts": {"build": "", "build:all": "", "test": "", "lint": ""}}"#);
        assert_eq!(some.suggestions("biuld"), [""; 0]);
        assert_eq!(some.suggestions("buil"), ["build"]);
        assert_eq!(some.suggestions("tests"), ["test"]);
        assert_eq!(some.suggestions("lint"), ["lint"]);
        assert_eq!(some.suggestions(""), [""; 0]);
        assert_eq!(distance("kitten", "sitting"), 3);
    }

    #[test]
    fn a_script_is_told_what_npm_tells() {
        let some = project(
            r#"{"name": "@s/p", "version": "1.2.3", "bin": "x.js", "config": {"a=b": 1, "n": "\u0000"}}"#,
        );
        let told = some.variables("build", "x");
        let told: Vec<_> = told
            .iter()
            .map(|(name, value)| format!("{}={}", name.display(), value.display()))
            .collect();
        let file = Path::new("/p").join("package.json");
        assert_eq!(
            told,
            [
                "npm_package_name=@s/p",
                "npm_package_version=1.2.3",
                "npm_package_bin_p=x.js",
                "npm_lifecycle_event=build",
                "npm_lifecycle_script=x",
                &format!("npm_package_json={}", file.display()),
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn commands_of_packages_come_before_the_rest_of_the_path() {
        let some = Project::parse(Path::new("/a/b"), "{}").unwrap();
        let path = some.path(Some(Path::new("/n")), &["/usr/bin".into()]);
        assert_eq!(
            path.unwrap(),
            "/n:/a/b/node_modules/.bin:/a/node_modules/.bin:/node_modules/.bin:/usr/bin"
        );
        let odd = Project::parse(Path::new("/a:b"), "{}").unwrap();
        assert!(odd.path(None, &[]).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn a_shell_hands_arguments_on_as_they_are() {
        use std::os::unix::ffi::OsStringExt as _;
        let mut all: Vec<OsString> = [
            "", "a b", "it's", "'", "$HOME", "*", "[a]", "{a,b}", "!", "x\"y", "n\nl", "\\", "~",
            "#", "a=b", "-x", "`id`", "ä",
        ]
        .map(OsString::from)
        .into();
        all.push(OsString::from_vec(vec![0xff, b' ']));
        let line = command_line("printf '%s\\0'", &all, OsStr::new(""), Path::new("/"));
        let output = crate::shell_in_foreground(&line).output().unwrap();
        let mut expected = Vec::new();
        for one in all {
            expected.extend(one.into_vec());
            expected.push(0);
        }
        assert_eq!(output.stdout, expected);
    }

    /// What npm's own `escape.js` makes of the same.
    #[test]
    fn arguments_for_windows_are_quoted_as_npm_does() {
        for (argument, once, twice) in [
            ("", "\"\"", "\"\""),
            ("a", "a", "a"),
            ("a b", "^\"a^ b^\"", "^^^\"a^^^ b^^^\""),
            ("%PATH%", "^%PATH^%", "^^^%PATH^^^%"),
            ("a&b", "a^&b", "a^^^&b"),
            ("x\"y", "^\"x\\^\"y^\"", "^^^\"x\\^^^\"y^^^\""),
            ("a b\\", "^\"a^ b\\\\^\"", "^^^\"a^^^ b\\\\^^^\""),
            (
                "a\\\\\" b",
                "^\"a\\\\\\\\\\^\"^ b^\"",
                "^^^\"a\\\\\\\\\\^^^\"^^^ b^^^\"",
            ),
            ("c:\\d", "c:\\d", "c:\\d"),
        ] {
            assert_eq!(for_cmd(argument, false), once, "{argument}");
            assert_eq!(for_cmd(argument, true), twice, "{argument}");
        }
    }

    #[test]
    fn the_command_of_a_script_is_its_first_word() {
        assert_eq!(command_of("tsc -p ."), "tsc");
        assert_eq!(command_of(" \"a b\\c\" d"), "a b\\c");
        assert_eq!(command_of(""), "");
    }
}
