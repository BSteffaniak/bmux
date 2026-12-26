//! Paths and the `file:` URLs that name modules.

use std::path::{Component, Path, PathBuf};

use switchy_url::Url;

/// The `file:` URL of an absolute path; `None` for a path that is not Unicode, or that no URL can
/// name: one of Windows without a drive or server, or that starts with `\\?\` or `\\.\`.
#[must_use]
pub fn path_to_url(path: &Path) -> Option<Url> {
    let path = path.to_str()?;
    let path = if cfg!(windows) {
        after_scheme(path)?
    } else {
        path.to_string()
    };
    // What the URL parser would read as syntax or drop; it encodes the rest itself.
    let mut encoded = String::with_capacity(path.len());
    for c in path.chars() {
        match c {
            '%' => encoded.push_str("%25"),
            '\\' => encoded.push_str("%5C"),
            '\n' => encoded.push_str("%0A"),
            '\r' => encoded.push_str("%0D"),
            '\t' => encoded.push_str("%09"),
            '?' => encoded.push_str("%3F"),
            '#' => encoded.push_str("%23"),
            _ => encoded.push(c),
        }
    }
    Url::parse(&format!("file://{encoded}")).ok()
}

/// The path a `file:` URL names.
///
/// # Errors
///
/// * It is another kind of URL, or names no file of this machine: what to tell people.
pub fn url_to_path(url: &Url) -> Result<PathBuf, String> {
    if url.protocol() != "file:" {
        // The drive of a path reads as a scheme.
        let hint = if url.scheme().len() == 1 {
            ": the path of a file on a drive is written file:///C:/..."
        } else {
            ""
        };
        return Err(format!(
            "Only file: URLs can be imported, not '{}'{hint}",
            url.href()
        ));
    }
    if !cfg!(windows) && !url.hostname().is_empty() {
        return Err(format!("'{}' names another machine's file", url.href()));
    }
    let bytes = switchy_url::percent::decode(url.pathname().as_bytes());
    let path =
        std::str::from_utf8(&bytes).map_err(|_| format!("'{}' is not a UTF-8 path", url.href()))?;
    let path = if cfg!(windows) {
        windows_path(url.hostname(), path)
            .ok_or_else(|| format!("'{}' names no drive or server", url.href()))?
    } else {
        path.to_string()
    };
    if path.contains('\0') {
        return Err(format!("'{}' is not a path", url.href()));
    }
    Ok(PathBuf::from(path))
}

/// Makes `url` name the file that `file` names; the rest of it stays.
pub fn set_file(url: &mut Url, file: &Url) {
    if url.hostname() != file.hostname() {
        url.set_hostname(file.hostname());
    }
    url.set_pathname(file.pathname());
}

/// What comes after `file://` for an absolute path of Windows: `/C:/a`, or `server/share/a`.
fn after_scheme(path: &str) -> Option<String> {
    let path = path.replace('\\', "/");
    if starts_with_drive(&path) {
        return Some(format!("/{path}"));
    }
    let share = path.strip_prefix("//")?;
    let is_server = !share.is_empty() && !share.starts_with(['?', '.', '/']);
    is_server.then(|| share.to_string())
}

/// The path of Windows that a URL with this host and decoded path names.
fn windows_path(host: &str, path: &str) -> Option<String> {
    let path = path.replace('/', "\\");
    if !host.is_empty() {
        return (host != ".").then(|| format!(r"\\{host}{path}"));
    }
    let path = path.strip_prefix('\\')?;
    starts_with_drive(path).then(|| path.to_string())
}

const fn starts_with_drive(path: &str) -> bool {
    matches!(path.as_bytes(), [drive, b':', b'/' | b'\\', ..] if drive.is_ascii_alphabetic())
}

/// A module or script name as people read it: a path rather than a `file:` URL.
#[must_use]
pub fn shown(name: &str) -> String {
    Url::parse(name)
        .ok()
        .filter(|url| url.protocol() == "file:")
        .and_then(|url| url_to_path(&url).ok())
        .and_then(|path| path.to_str().map(str::to_string))
        .unwrap_or_else(|| name.to_string())
}

/// `path` without `.` and `..`, taken by name as URLs do (not through symbolic links).
pub fn normalized(path: &Path) -> PathBuf {
    let mut normal = PathBuf::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                normal.pop();
            }
            part => normal.push(part),
        }
    }
    normal
}

/// `path` with `end` at the end of its name.
pub fn with_end(path: &Path, end: &str) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(end);
    PathBuf::from(name)
}

#[cfg(test)]
mod tests {
    use super::{after_scheme, normalized, path_to_url, shown, url_to_path, windows_path};
    use std::path::Path;

    // The rules for Windows are the same wherever they are tested.
    #[test]
    fn paths_of_windows_are_urls_too() {
        for (path, host, decoded) in [
            (r"C:\a b\c.js", "", "/C:/a b/c.js"),
            (r"C:\", "", "/C:/"),
            (r"\\server\share\d\e.js", "server", "/share/d/e.js"),
            (r"\\wsl$\x\e.js", "wsl$", "/x/e.js"),
        ] {
            assert_eq!(after_scheme(path), Some(format!("{host}{decoded}")));
            assert_eq!(windows_path(host, decoded).as_deref(), Some(path));
        }
        assert_eq!(after_scheme("d:/a\\b").as_deref(), Some("/d:/a/b"));
        for path in [
            "",
            "a",
            r"a\b",
            r"\a",
            "C:",
            "C:a",
            r"\\",
            r"\\?\C:\a",
            r"\\?\UNC\server\share",
            r"\\.\COM1",
            "//?/C:/a",
        ] {
            assert_eq!(after_scheme(path), None, "{path}");
        }
        for (host, path) in [
            ("", ""),
            ("", "/"),
            ("", "/a/b"),
            ("", "/C:"),
            ("", "/C:a"),
            ("", "//C:/a"),
            ("", "//server/share"),
            (".", "/COM1"),
        ] {
            assert_eq!(windows_path(host, path), None, "{host} {path}");
        }
    }

    #[test]
    #[cfg(windows)]
    fn paths_survive_the_trip_through_urls_on_windows() {
        for (path, href) in [
            (r"C:\a b\c%20#d.js", "file:///C:/a%20b/c%2520%23d.js"),
            (r"\\server\share\a.js", "file://server/share/a.js"),
        ] {
            let url = path_to_url(Path::new(path)).unwrap();
            assert_eq!(url.href(), href);
            assert_eq!(url_to_path(&url).unwrap().to_str(), Some(path));
            assert_eq!(shown(href), path);
        }
        assert_eq!(
            normalized(Path::new(r"C:/a/./b\..\c")).to_str(),
            Some(r"C:\a\c")
        );
    }

    #[test]
    fn a_drive_is_no_scheme() {
        let url = switchy_url::Url::parse(r"d:\a\b.js").unwrap();
        assert!(url_to_path(&url).unwrap_err().ends_with("file:///C:/..."));
    }

    #[test]
    #[cfg(unix)]
    fn paths_survive_the_trip_through_urls() {
        for path in [
            "/a/b.js",
            "/a b/c%20d.js",
            "/q?x#y.js",
            "/\u{e9}\\t.js",
            "/new\nline",
        ] {
            let url = path_to_url(Path::new(path)).unwrap();
            assert_eq!(
                url_to_path(&url).unwrap(),
                Path::new(path),
                "{}",
                url.href()
            );
        }
    }

    #[test]
    #[cfg(unix)]
    fn names_are_shown_as_paths() {
        assert_eq!(shown("file:///a%20b.js"), "/a b.js");
        assert_eq!(shown("[eval]"), "[eval]");
    }

    #[test]
    #[cfg(unix)]
    fn dots_go_by_name() {
        for (path, normal) in [("/a/./b/../c", "/a/c"), ("/../a", "/a"), ("/a/..", "/")] {
            assert_eq!(normalized(Path::new(path)), Path::new(normal));
        }
    }
}
