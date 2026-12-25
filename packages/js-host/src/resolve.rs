//! Module names, and which files are modules.
//!
//! A module's name is its `file:` URL, as in browsers and Node: `import.meta.url` and stack
//! traces show it, and relative specifiers resolve against it by URL rules (so
//! `./a.mjs?one` and `./a.mjs?two` are two modules of one file).

use std::path::{Path, PathBuf};

use switchy_url::Url;

/// How a file is run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// A classic script.
    Script,
    /// An ES module.
    Module,
    /// Nothing says which: a script, unless only a module can contain what it does.
    Either,
}

/// The kind a file name says, if it says one.
pub fn kind_by_extension(path: &Path) -> Option<Kind> {
    match path.extension()?.to_str()? {
        "mjs" | "mts" | "json" => Some(Kind::Module),
        "cjs" | "cts" => Some(Kind::Script),
        _ => None,
    }
}

/// The `file:` URL of an absolute path; `None` for a path that is not Unicode.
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

/// The URL `specifier` names when imported from `referrer` (a module's URL or a script's path).
pub fn resolve(specifier: &str, referrer: &str) -> Result<Url, String> {
    let relative = specifier.starts_with("./")
        || specifier.starts_with("../")
        || specifier.starts_with('/')
        || matches!(specifier, "." | "..");
    if relative {
        return base(referrer)
            .and_then(|base| base.join(specifier).ok())
            .ok_or_else(|| format!("Cannot resolve '{specifier}' from '{referrer}'"));
    }
    if let Some(name) = specifier.strip_prefix("node:") {
        return Err(format!("Node's '{name}' module is not available"));
    }
    Url::parse(specifier).map_err(|_| {
        format!(
            "Cannot find package '{specifier}' imported from {}: only files can be imported \
             ('./name.js', '/path/name.js'), not packages",
            shown(referrer)
        )
    })
}

fn base(referrer: &str) -> Option<Url> {
    let path = Path::new(referrer);
    if path.is_absolute() {
        return path_to_url(path);
    }
    Url::parse(referrer).ok()
}

/// A module or script name as people read it: a path rather than a `file:` URL.
pub fn shown(name: &str) -> String {
    Url::parse(name)
        .ok()
        .filter(|url| url.protocol() == "file:")
        .and_then(|url| url_to_path(&url).ok())
        .and_then(|path| path.to_str().map(str::to_string))
        .unwrap_or_else(|| name.to_string())
}

#[cfg(all(test, unix))]
mod tests {
    use super::{path_to_url, resolve, shown, url_to_path};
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
    fn specifiers_resolve_against_urls_and_paths() {
        let from = |spec: &str, referrer: &str| resolve(spec, referrer).unwrap().href().to_string();
        assert_eq!(from("./b.mjs?x", "file:///a/a.mjs?y"), "file:///a/b.mjs?x");
        assert_eq!(from("../b.mjs", "/a/c/a.js"), "file:///a/b.mjs");
        assert_eq!(from("/b.mjs", "file:///a/a.mjs"), "file:///b.mjs");
        assert_eq!(from("file:///x.js", "/a.js"), "file:///x.js");
        assert!(
            resolve("lodash", "/a.js")
                .unwrap_err()
                .contains("package 'lodash'")
        );
        assert!(resolve("node:fs", "/a.js").unwrap_err().contains("'fs'"));
    }

    #[test]
    fn names_are_shown_as_paths() {
        assert_eq!(shown("file:///a%20b.js"), "/a b.js");
        assert_eq!(shown("[eval]"), "[eval]");
    }
}
