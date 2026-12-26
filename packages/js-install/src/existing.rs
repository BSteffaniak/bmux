//! The packages that are in a `node_modules`.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use serde_json::Value;

use crate::error::{Result, io, wrong};
use crate::files::read_text;
use crate::swap::LIST;

/// What is in the folder of a package.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Folder,
    Link,
}

/// All packages in the `node_modules` at `directory`, nested ones too, by path from the project.
/// Names with a dot are none.
pub fn packages(directory: &Path) -> Result<BTreeMap<String, Kind>> {
    let mut found = BTreeMap::new();
    let mut open = vec![(directory.to_path_buf(), "node_modules".to_string())];
    while let Some((directory, path)) = open.pop() {
        for file in fs::read_dir(&directory).map_err(io("read", &directory))? {
            let file = file.map_err(io("read", &directory))?;
            let name = file.file_name().to_string_lossy().into_owned();
            let kind = file.file_type().map_err(io("read", &file.path()))?;
            if name.starts_with('.') {
                continue;
            }
            let path = format!("{path}/{name}");
            if name.starts_with('@') && kind.is_dir() && !path.ends_with(&format!("/{name}/{name}"))
            {
                open.push((file.path(), path));
                continue;
            }
            let inner = file.path().join("node_modules");
            if kind.is_dir() && inner.symlink_metadata().is_ok_and(|inner| inner.is_dir()) {
                open.push((inner, format!("{path}/node_modules")));
            }
            let kind = if kind.is_symlink() {
                Kind::Link
            } else {
                Kind::Folder
            };
            found.insert(path, kind);
        }
    }
    Ok(found)
}

/// What is in the `node_modules` at `directory` that neither npm nor this command says it put
/// there. `None` if nobody says anything of it, and it is not empty.
pub fn foreign(directory: &Path) -> Result<Option<Vec<String>>> {
    let found = packages(directory)?;
    let list = directory.join(LIST);
    // A link could lead anywhere.
    let is_file = list.symlink_metadata().is_ok_and(|list| list.is_file());
    let text = if is_file {
        read_text(&list, 64 << 20)?
    } else {
        None
    };
    let list = text.and_then(|text| serde_json::from_str::<Value>(&text).ok());
    let Some(list) = list.as_ref().and_then(|list| list["packages"].as_object()) else {
        return Ok(found.is_empty().then(Vec::new));
    };
    let is_foreign = |(path, kind): &(String, Kind)| {
        let is_link = |entry: &Value| entry["link"] == Value::Bool(true);
        list.get(path)
            .is_none_or(|entry| is_link(entry) != (*kind == Kind::Link))
    };
    let foreign = found.into_iter().filter(is_foreign).map(|(path, _)| path);
    Ok(Some(foreign.collect()))
}

/// Whether a `node_modules` that is there has to be kept. An error unless that is wanted, or if
/// there is something else of that name.
pub fn check(directory: &Path, replace: bool) -> Result<bool> {
    match directory.symlink_metadata() {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(io("read", directory)(error)),
        Ok(metadata) if !metadata.is_dir() => {
            return wrong(format!(
                "{} is no directory but a link or a file, which is not replaced",
                directory.display()
            ));
        }
        Ok(_) => {}
    }
    let what = match foreign(directory)? {
        Some(foreign) if foreign.is_empty() => return Ok(false),
        _ if replace => return Ok(true),
        Some(foreign) => {
            let more = match foreign.len() {
                0..=10 => String::new(),
                count => format!(" and {} more", count - 10),
            };
            let first = &foreign[..foreign.len().min(10)];
            format!(
                "has packages that no install put there: {}{more}",
                first.join(", ")
            )
        }
        None => "was not made by npm or bmux js install".to_string(),
    };
    wrong(format!(
        "{} {what}. With --replace it is kept as node_modules.old, and a new one is made",
        directory.display()
    ))
}

#[cfg(test)]
mod tests {
    use super::{Kind, check, foreign, packages};
    use crate::testing::Directory;

    #[test]
    fn only_what_is_listed_may_go() {
        let directory = Directory::new();
        directory.write(&[
            ("node_modules/a/index.js", ""),
            ("node_modules/a/node_modules/@s/b/index.js", ""),
            ("node_modules/a/lib/node_modules/x/y", ""),
            ("node_modules/.cache/c/x", ""),
        ]);
        let at = directory.path("node_modules");
        let found: Vec<_> = packages(&at).unwrap().into_iter().collect();
        let expected = ["node_modules/a", "node_modules/a/node_modules/@s/b"];
        assert_eq!(found, expected.map(|path| (path.to_string(), Kind::Folder)));
        assert_eq!(foreign(&at), Ok(None));
        assert!(
            check(&at, false)
                .unwrap_err()
                .to_string()
                .contains("--replace")
        );
        assert_eq!(check(&at, true), Ok(true));

        let list = r#"{"packages": {"node_modules/a": {}, "node_modules/a/node_modules/@s/b": {}, "node_modules/gone": {}}}"#;
        directory.write(&[("node_modules/.package-lock.json", list)]);
        assert_eq!(check(&at, false), Ok(false));
        directory.write(&[("node_modules/mine/x", ""), ("node_modules/file", "")]);
        let error = check(&at, false).unwrap_err().to_string();
        assert!(
            error.contains("there: node_modules/file, node_modules/mine. "),
            "{error}"
        );
        assert_eq!(check(&at, true), Ok(true));
        assert_eq!(check(&directory.path("none"), false), Ok(false));
        assert!(check(&at.join("file"), true).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn a_link_in_place_of_a_package_is_the_persons() {
        let directory = Directory::new();
        directory.write(&[
            ("own/x", ""),
            (
                "node_modules/.package-lock.json",
                r#"{"packages": {"node_modules/a": {}}}"#,
            ),
        ]);
        let at = directory.path("node_modules");
        std::os::unix::fs::symlink("../own", at.join("a")).unwrap();
        assert_eq!(foreign(&at), Ok(Some(vec!["node_modules/a".to_string()])));
        assert!(check(&directory.path("node_modules/a"), true).is_err());
    }
}
