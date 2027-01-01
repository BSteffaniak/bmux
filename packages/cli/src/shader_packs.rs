//! Shaders among the files that plugins bring: in a directory `shaders`, laid out as the user's
//! own. A plugin that is nothing else is a shader pack.
//!
//! bmux itself does not understand shaders: the bterm beside it does, and is asked. Themes beside
//! them are the theme plugin's. Both are checked here before they are published.

use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use bmux_config::{BmuxConfig, ConfigPaths};
use serde::{Deserialize, Serialize};
use switchy_process::{Command, Stdio};

pub const DIRECTORY: &str = "shaders";

/// Files by their path in the package.
pub type Files = BTreeMap<String, Vec<u8>>;

/// The shader directories of the plugins installed in `root` (`ConfigPaths::installed_plugins_dir`),
/// each with its plugin's id. Only of the versions active now, so ask again after a change.
#[must_use]
pub fn installed(root: &Path) -> Vec<(String, PathBuf)> {
    bmux_plugin::installed_resources(root)
        .into_iter()
        .map(|files| (files.plugin_id, files.directory.join(DIRECTORY)))
        .filter(|(_, shaders)| switchy_fs::exists(shaders))
        .collect()
}

/// Where plugins that were not installed from a repository are. None without a configuration
/// that can be read.
#[must_use]
pub fn plugin_roots(paths: &ConfigPaths) -> Vec<PathBuf> {
    BmuxConfig::load().map_or_else(
        |_| Vec::new(),
        |config| crate::runtime::plugin_search_roots(&config, paths),
    )
}

/// What bterm says of the shaders of a package.
#[derive(Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Checked {
    /// All that is wrong with them.
    pub problems: Vec<String>,
    /// What their publisher should know.
    pub notes: Vec<String>,
    /// The shaders that bterm itself has.
    pub built_in: Vec<String>,
}

/// Writes `files` for [`read_files`]: the length of a list of paths and sizes, the list, and
/// their contents in its order.
///
/// # Errors
///
/// When `out` does not take them.
pub fn write_files(files: &Files, out: &mut impl Write) -> io::Result<()> {
    let list: Vec<(&String, usize)> = files.iter().map(|(path, it)| (path, it.len())).collect();
    let list = serde_json::to_vec(&list)?;
    out.write_all(&(list.len() as u64).to_le_bytes())?;
    out.write_all(&list)?;
    files.values().try_for_each(|bytes| out.write_all(bytes))
}

/// # Errors
///
/// When they are not what [`write_files`] writes.
pub fn read_files(from: &mut impl Read) -> io::Result<Files> {
    fn take(from: &mut impl Read, size: u64) -> io::Result<Vec<u8>> {
        let mut bytes = Vec::new();
        let read = from.take(size).read_to_end(&mut bytes)?;
        if read as u64 == size {
            Ok(bytes)
        } else {
            Err(io::ErrorKind::UnexpectedEof.into())
        }
    }
    let mut size = [0; 8];
    from.read_exact(&mut size)?;
    let list: Vec<(String, u64)> = serde_json::from_slice(&take(from, u64::from_le_bytes(size))?)?;
    list.into_iter()
        .map(|(path, size)| Ok((path, take(from, size)?)))
        .collect()
}

/// The bterm beside this bmux. Never one from `PATH`: it must match this build.
pub(crate) fn bterm() -> Result<PathBuf, String> {
    let executable = switchy_env::current_exe()
        .and_then(switchy_fs::sync::canonicalize)
        .map_err(|error| format!("cannot find this bmux executable: {error}"))?;
    let path = executable.with_file_name(format!("bterm{}", std::env::consts::EXE_SUFFIX));
    if switchy_fs::exists(&path) {
        Ok(path)
    } else {
        Err(format!(
            "shaders are drawn and checked by bterm, which is not here (expected at {}). \
             Use the bmux that came with bterm",
            path.display()
        ))
    }
}

/// Has `bterm` look at the shaders of `files`.
///
/// # Errors
///
/// When it cannot. What is wrong with the shaders is in its answer.
pub fn ask(bterm: &Path, files: &Files) -> Result<Checked, String> {
    let failed = |error: &dyn std::fmt::Display| format!("{}: {error}", bterm.display());
    let mut child = Command::new(bterm)
        .args([DIRECTORY, "check-files"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|error| failed(&error))?;
    let written = child
        .stdin
        .take()
        .map_or(Ok(()), |mut input| write_files(files, &mut input));
    let output = child.wait_with_output().map_err(|error| failed(&error))?;
    // One that ended early says more than the pipe it left.
    if !output.status.success() {
        return Err(failed(&output.status));
    }
    written.map_err(|error| failed(&error))?;
    serde_json::from_slice(&output.stdout).map_err(|error| failed(&error))
}

/// Looks at `files`, which are to be published, and returns what their publisher should know.
/// Files of kinds unknown here pass.
///
/// # Errors
///
/// Says what is wrong with them.
#[cfg_attr(
    not(any(test, feature = "bundled-plugin-marketplace")),
    expect(dead_code, reason = "the marketplace publishes them")
)]
pub(crate) fn check(files: &Files) -> Result<Vec<String>, String> {
    check_with(files, &|shaders| ask(&bterm()?, shaders))
}

fn check_with(
    files: &Files,
    ask: &dyn Fn(&Files) -> Result<Checked, String>,
) -> Result<Vec<String>, String> {
    let folder = format!("{DIRECTORY}/");
    // Themes ask for shaders, too.
    if !files
        .keys()
        .any(|path| path.starts_with(&folder) || path.starts_with("themes/"))
    {
        return Ok(Vec::new());
    }
    let asked = files
        .iter()
        .filter(|(path, _)| path.starts_with(&folder) || *path == "plugin.toml")
        .map(|(path, bytes)| (path.clone(), bytes.clone()))
        .collect();
    let checked = ask(&asked)?;
    let mut problems = checked.problems;
    #[cfg(feature = "bundled-plugin-theme")]
    {
        let is_built_in = |shader: &str| checked.built_in.iter().any(|name| name == shader);
        problems.extend(bmux_theme_plugin::check_package(files, &is_built_in).err());
    }
    if problems.is_empty() {
        Ok(checked.notes)
    } else {
        problems.dedup();
        Err(problems.join("\n"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn files(files: &[(&str, &str)]) -> Files {
        files
            .iter()
            .map(|(path, text)| ((*path).to_owned(), text.as_bytes().to_vec()))
            .collect()
    }

    #[test]
    fn files_are_read_as_they_were_written() {
        for some in [
            files(&[]),
            files(&[("a", ""), ("b/c.wgsl", "text"), ("d", "\0\n")]),
        ] {
            let mut written = Vec::new();
            write_files(&some, &mut written).unwrap();
            assert_eq!(read_files(&mut &written[..]).unwrap(), some);
            assert!(read_files(&mut &written[..written.len() - 1]).is_err());
        }
    }

    #[test]
    fn only_packages_with_shaders_or_themes_need_bterm() {
        let missing = |_: &Files| Err("no bterm".to_owned());
        let pack = files(&[("plugin.toml", ""), ("LICENSE", "MIT")]);
        assert_eq!(check_with(&pack, &missing), Ok(Vec::new()));
        for path in ["shaders/one.glsl", "themes/one.toml"] {
            let pack = files(&[("plugin.toml", ""), (path, "")]);
            assert_eq!(check_with(&pack, &missing), Err("no bterm".to_owned()));
        }
    }

    #[test]
    fn what_bterm_says_is_passed_on() {
        let pack = files(&[("plugin.toml", ""), ("LICENSE", "MIT"), ("shaders/a", "")]);
        let said = |problems: &[&str]| {
            let problems = problems.iter().map(|&one| one.to_owned()).collect();
            check_with(&pack, &move |asked| {
                assert_eq!(asked.len(), 2, "nothing else is sent: {asked:?}");
                Ok(Checked {
                    problems: Vec::clone(&problems),
                    notes: vec!["note".to_owned()],
                    built_in: Vec::new(),
                })
            })
        };
        assert_eq!(said(&[]), Ok(vec!["note".to_owned()]));
        assert_eq!(said(&["one", "two"]), Err("one\ntwo".to_owned()));
    }
}
