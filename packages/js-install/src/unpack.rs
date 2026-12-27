//! Puts the files of an archive into a new folder.

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{self, Read};
use std::path::Path;

use crate::error::{Error, Result, io, wrong};
use crate::files::Same;
use crate::names::windows_differs;
use crate::tar::{Kind, Tar, Unzipped};

/// The most of what a package may hold.
#[derive(Debug, Clone, Copy)]
pub struct Bounds {
    pub archive_bytes: u64,
    pub bytes: u64,
    pub files: usize,
}

impl Default for Bounds {
    fn default() -> Self {
        Self {
            archive_bytes: 256 << 20,
            bytes: 1 << 30,
            files: 100_000,
        }
    }
}

/// How names are judged.
#[derive(Debug, Clone, Copy)]
pub struct Rules {
    pub same: Same,
    /// Names that Windows reads differently are refused.
    pub windows: bool,
}

/// Unpacks `archive`, of the package `label`, into `folder`, which has to be empty.
///
/// # Errors
///
/// * The archive is broken, goes beyond the bounds, or has a path that is refused.
/// * A file cannot be written.
pub fn unpack(
    archive: impl Read,
    label: &str,
    folder: &Path,
    bounds: Bounds,
    rules: Rules,
) -> Result<()> {
    let in_archive = |error: io::Error| Error::Message(format!("The archive of {label}: {error}"));
    // Headers and padding count as well, so there is room for them.
    let around = (1 << 20) + 2048 * bounds.files as u64;
    let most = bounds.bytes.saturating_add(around);
    let mut tar = Tar::new(Unzipped::new(archive, most));
    // The path of every file and directory so far, by what the file system tells apart.
    let mut taken: BTreeMap<String, (String, bool)> = BTreeMap::new();
    let mut ignores = Vec::new();
    let mut bytes = 0u64;
    while let Some(entry) = tar.next().map_err(in_archive)? {
        if entry.kind == Kind::Other {
            continue;
        }
        let is_file = entry.kind != Kind::Directory;
        let Some(path) = inner_path(&entry.path, label, rules.windows)? else {
            continue;
        };
        bytes = bytes.saturating_add(entry.size);
        if bytes > bounds.bytes {
            return wrong(format!(
                "{label} unpacks to more than {} bytes",
                bounds.bytes
            ));
        }
        take(&mut taken, &path, is_file, label, rules.same)?;
        if taken.len() > bounds.files {
            return wrong(format!("{label} has more than {} files", bounds.files));
        }
        let to = folder.join(&path);
        let directory = if is_file {
            to.parent().unwrap_or(folder)
        } else {
            &to
        };
        fs::create_dir_all(directory).map_err(io("create", directory))?;
        if let Kind::File { executable } = entry.kind {
            let mut options = OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            std::os::unix::fs::OpenOptionsExt::mode(
                &mut options,
                if executable { 0o777 } else { 0o666 },
            );
            #[cfg(not(unix))]
            let _ = executable;
            let mut file = options.open(&to).map_err(io("create", &to))?;
            io::copy(&mut tar, &mut file).map_err(in_archive)?;
            if to.file_name().is_some_and(|name| name == ".gitignore") {
                ignores.push(path);
            }
        }
    }
    // npm installs a `.gitignore` as `.npmignore`, unless there is one.
    for path in ignores {
        let renamed = format!("{}.npmignore", path.trim_end_matches(".gitignore"));
        let from = folder.join(&path);
        if taken.contains_key(&*rules.same.key(&renamed)) {
            fs::remove_file(&from).map_err(io("delete", &from))?;
        } else {
            fs::rename(&from, folder.join(renamed)).map_err(io("rename", &from))?;
        }
    }
    if taken.is_empty() {
        return wrong(format!("The archive of {label} is empty"));
    }
    Ok(())
}

/// The path without its first folder; `None` for that folder itself.
fn inner_path(path: &str, label: &str, windows: bool) -> Result<Option<String>> {
    let refused = |why: &str| wrong(format!("The archive of {label} has {why}: '{path}'"));
    if path.starts_with('/') {
        return refused("an absolute path");
    }
    let mut parts = Vec::new();
    for (i, part) in path.split('/').enumerate() {
        if part == ".." || windows && part.split('\\').any(|part| part == "..") {
            return refused("a path that leads out of it");
        }
        if i == 0 || part.is_empty() || part == "." {
            continue;
        }
        if windows && windows_differs(part) {
            return refused("a name that Windows cannot have");
        }
        parts.push(part);
    }
    if windows
        && path
            .split('/')
            .next()
            .is_some_and(|first| first.contains(':'))
    {
        return refused("an absolute path");
    }
    Ok((!parts.is_empty()).then(|| parts.join("/")))
}

/// Notes a path and the directories it is in. An error if a file is there already, or if another
/// name is the same one to the file system.
fn take(
    taken: &mut BTreeMap<String, (String, bool)>,
    path: &str,
    is_file: bool,
    label: &str,
    same: Same,
) -> Result<()> {
    let ends = path.match_indices('/').map(|(end, _)| (end, false));
    for (end, is_file) in ends.chain([(path.len(), is_file)]) {
        let path = &path[..end];
        let key = same.key(path);
        if let Some((other, other_is_file)) = taken.get(&*key) {
            if other != path {
                return wrong(format!(
                    "The archive of {label} has '{other}' and '{path}', which are one name here"
                ));
            }
            if is_file || *other_is_file {
                return wrong(format!("The archive of {label} has '{path}' twice"));
            }
        } else {
            taken.insert(key.into_owned(), (path.to_string(), is_file));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{Bounds, Rules, unpack};
    use crate::files::Same;
    use crate::tar::make::{entry, zip};
    use crate::testing::{Directory, tree};

    const RULES: Rules = Rules {
        same: Same {
            ignores_case: false,
            normalizes: false,
        },
        windows: false,
    };

    fn file(path: &str) -> Vec<u8> {
        entry(path, b'0', 0o644, b"x")
    }

    fn unpacked(entries: &[Vec<u8>], bounds: Bounds, rules: Rules) -> Result<Vec<String>, String> {
        let directory = Directory::new();
        let into = directory.path("into");
        std::fs::create_dir(&into).unwrap();
        let result = unpack(&zip(entries)[..], "p@1", &into, bounds, rules);
        // Nothing is beside it, whatever happened.
        assert_eq!(directory.names(), ["into"]);
        result
            .map(|()| tree(&into))
            .map_err(|error| error.to_string())
    }

    #[test]
    fn files_lose_their_first_folder() {
        let entries = [
            entry("package", b'5', 0o755, b""),
            file("package/a"),
            entry("other/./b//c", b'0', 0o755, b"x"),
            entry("package/link", b'2', 0o777, b""),
            entry("package/pipe", b'6', 0o644, b""),
            file("package/.gitignore"),
            file("package/n/.gitignore"),
            file("package/n/.npmignore"),
            file("top"),
        ];
        // Windows has no mark for what can be run.
        let program = if cfg!(windows) { "b/c" } else { "b/c*" };
        let expected = [".npmignore", "a", "b/", program, "n/", "n/.npmignore"];
        assert_eq!(
            unpacked(&entries, Bounds::default(), RULES).unwrap(),
            expected
        );
    }

    #[test]
    fn paths_cannot_lead_out_or_come_twice() {
        let windows = Rules {
            windows: true,
            ..RULES
        };
        let same = Same {
            ignores_case: true,
            normalizes: true,
        };
        let mac = Rules { same, ..RULES };
        for (paths, rules, why) in [
            (&["package/../../x"][..], RULES, "leads out"),
            (&["../x"], RULES, "leads out"),
            (&["/x/y"], RULES, "absolute"),
            (&["package/a", "package/a"], RULES, "twice"),
            (&["package/a", "package/a/b"], RULES, "twice"),
            (&["package/a/b", "package/a"], RULES, "twice"),
            (&["package/a", "other/a"], RULES, "twice"),
            (&["package/a", "package/A"], mac, "one name"),
            (&["package/d/a", "package/D/b"], mac, "one name"),
            (&["package/\u{e9}", "package/e\u{301}"], mac, "one name"),
            (&["package/a\\..\\..\\b"], windows, "leads out"),
            (&["c:/a"], windows, "absolute"),
            (&["package/con"], windows, "Windows"),
            (&["package/a:b"], windows, "Windows"),
            (&["package/a. "], windows, "Windows"),
            (&[], RULES, "empty"),
        ] {
            let entries: Vec<_> = paths.iter().map(|path| file(path)).collect();
            let error = unpacked(&entries, Bounds::default(), rules).unwrap_err();
            assert!(
                error.contains("p@1") && error.contains(why),
                "{paths:?}: {error}"
            );
        }
        for paths in [["package/a", "package/A"], ["package/con", "package/a:b"]] {
            let entries = paths.map(file);
            if Same::default() == RULES.same && cfg!(target_os = "linux") {
                assert_eq!(
                    unpacked(&entries, Bounds::default(), RULES).unwrap().len(),
                    2
                );
            }
        }
    }

    #[test]
    fn bounds_hold_while_reading() {
        let small = Bounds {
            bytes: 1000,
            files: 3,
            ..Bounds::default()
        };
        let large = entry("package/a", b'0', 0o644, &[0; 1001]);
        assert!(
            unpacked(&[large], small, RULES)
                .unwrap_err()
                .contains("more than 1000 bytes")
        );
        let many: Vec<_> = (0..4).map(|i| file(&format!("package/{i}"))).collect();
        assert!(
            unpacked(&many, small, RULES)
                .unwrap_err()
                .contains("more than 3 files")
        );
        // Far more than the bound, packed small.
        let bomb = entry("package/a", b'2', 0, &vec![0; 8 << 20]);
        assert!(unpacked(&[bomb], small, RULES).is_err());
    }
}
