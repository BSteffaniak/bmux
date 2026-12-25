//! Paths and the `file:` URLs that name modules.

use std::path::{Component, Path, PathBuf};

use switchy_url::Url;

/// The `file:` URL of an absolute path; `None` for a path that is not Unicode.
#[must_use]
pub fn path_to_url(path: &Path) -> Option<Url> {
    let path = path.to_str()?;
    let path = if cfg!(windows) {
        format!("/{}", path.replace('\\', "/"))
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
        return Err(format!(
            "Only file: URLs can be imported, not '{}'",
            url.href()
        ));
    }
    if !url.hostname().is_empty() {
        return Err(format!("'{}' names another machine's file", url.href()));
    }
    let bytes = switchy_url::percent::decode(url.pathname().as_bytes());
    let path =
        std::str::from_utf8(&bytes).map_err(|_| format!("'{}' is not a UTF-8 path", url.href()))?;
    let path = if cfg!(windows) {
        path.trim_start_matches('/')
    } else {
        path
    };
    if path.contains('\0') {
        return Err(format!("'{}' is not a path", url.href()));
    }
    Ok(PathBuf::from(path))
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

#[cfg(all(test, unix))]
mod tests {
    use super::{normalized, path_to_url, shown, url_to_path};
    use std::path::Path;

    #[test]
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
    fn names_are_shown_as_paths() {
        assert_eq!(shown("file:///a%20b.js"), "/a b.js");
        assert_eq!(shown("[eval]"), "[eval]");
    }

    #[test]
    fn dots_go_by_name() {
        for (path, normal) in [("/a/./b/../c", "/a/c"), ("/../a", "/a"), ("/a/..", "/")] {
            assert_eq!(normalized(Path::new(path)), Path::new(normal));
        }
    }
}
