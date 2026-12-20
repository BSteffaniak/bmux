//! Font directories from fontconfig configuration files, without libfontconfig: `<dir>`
//! entries (with `prefix="xdg"`, `"relative"`, `"cwd"` and `~`) and `<include>` files or
//! directories, followed recursively.

use std::path::{Path, PathBuf};

const MAX_DEPTH: usize = 8;
const MAX_FILE: u64 = 1 << 20;

/// Environment used to resolve prefixes.
#[derive(Debug, Clone, Default)]
pub struct Env {
    /// `$HOME`.
    pub home: Option<PathBuf>,
    /// `$XDG_DATA_HOME` (default `~/.local/share`).
    pub xdg_data_home: Option<PathBuf>,
    /// `$XDG_CONFIG_HOME` (default `~/.config`).
    pub xdg_config_home: Option<PathBuf>,
}

impl Env {
    /// Read the process environment.
    #[must_use]
    pub fn from_process() -> Self {
        let home = std::env::var_os("HOME").map(PathBuf::from);
        let var = |name: &str, fallback: &str| {
            std::env::var_os(name)
                .map(PathBuf::from)
                .filter(|p| p.is_absolute())
                .or_else(|| home.as_ref().map(|h| h.join(fallback)))
        };
        Self {
            xdg_data_home: var("XDG_DATA_HOME", ".local/share"),
            xdg_config_home: var("XDG_CONFIG_HOME", ".config"),
            home,
        }
    }
}

fn decode_entities(text: &str) -> String {
    text.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

/// One element found by the scanner: (name, attributes, text).
fn elements<'t>(xml: &'t str, name: &str) -> Vec<(&'t str, String)> {
    let mut out = Vec::new();
    let open = format!("<{name}");
    let close = format!("</{name}>");
    let mut rest = xml;
    while let Some(start) = rest.find(&open) {
        let after = &rest[start + open.len()..];
        // Require a delimiter so `<dirx>` does not match `<dir`.
        if !after.starts_with(['>', ' ', '\t', '\n', '\r', '/']) {
            rest = after;
            continue;
        }
        let Some(gt) = after.find('>') else {
            break;
        };
        let attrs = &after[..gt];
        if attrs.ends_with('/') {
            rest = &after[gt + 1..];
            continue;
        }
        let body = &after[gt + 1..];
        let Some(end) = body.find(&close) else {
            break;
        };
        out.push((attrs, decode_entities(body[..end].trim())));
        rest = &body[end + close.len()..];
    }
    out
}

fn attr<'a>(attrs: &'a str, key: &str) -> Option<&'a str> {
    let pat = format!("{key}=");
    let at = attrs.find(&pat)? + pat.len();
    let rest = &attrs[at..];
    let quote = rest.chars().next()?;
    if quote != '"' && quote != '\'' {
        return None;
    }
    let rest = &rest[1..];
    Some(&rest[..rest.find(quote)?])
}

fn strip_comments(xml: &str) -> String {
    let mut out = String::with_capacity(xml.len());
    let mut rest = xml;
    while let Some(start) = rest.find("<!--") {
        out.push_str(&rest[..start]);
        match rest[start..].find("-->") {
            Some(end) => rest = &rest[start + end + 3..],
            None => return out,
        }
    }
    out.push_str(rest);
    out
}

fn resolve(
    text: &str,
    prefix: Option<&str>,
    base: &Path,
    xdg: Option<&Path>,
    env: &Env,
) -> Option<PathBuf> {
    if text.is_empty() {
        return None;
    }
    if let Some(rest) = text.strip_prefix('~') {
        let home = env.home.as_ref()?;
        return Some(home.join(rest.trim_start_matches('/')));
    }
    let path = Path::new(text);
    match prefix {
        Some("xdg") => Some(xdg?.join(text)),
        Some("relative") if !path.is_absolute() => Some(base.join(text)),
        _ if path.is_absolute() => Some(path.to_path_buf()),
        _ => Some(base.join(text)),
    }
}

/// Font directories named by the fontconfig file `config` and everything it includes.
#[must_use]
pub fn font_dirs(config: &Path, env: &Env) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    visit(config, env, 0, &mut dirs, &mut seen);
    dirs
}

/// Parse fontconfig XML from memory (used by tests and callers with their own IO).
#[must_use]
pub fn parse_dirs(xml: &str, base: &Path, env: &Env) -> (Vec<PathBuf>, Vec<(PathBuf, bool)>) {
    let xml = strip_comments(xml);
    let mut dirs = Vec::new();
    for (attrs, text) in elements(&xml, "dir") {
        if let Some(p) = resolve(
            &text,
            attr(attrs, "prefix"),
            base,
            env.xdg_data_home.as_deref(),
            env,
        ) {
            dirs.push(p);
        }
    }
    let mut includes = Vec::new();
    for (attrs, text) in elements(&xml, "include") {
        let ignore_missing = attr(attrs, "ignore_missing") == Some("yes");
        if let Some(p) = resolve(
            &text,
            attr(attrs, "prefix"),
            base,
            env.xdg_config_home.as_deref(),
            env,
        ) {
            includes.push((p, ignore_missing));
        }
    }
    (dirs, includes)
}

fn visit(
    path: &Path,
    env: &Env,
    depth: usize,
    dirs: &mut Vec<PathBuf>,
    seen: &mut std::collections::BTreeSet<PathBuf>,
) {
    if depth > MAX_DEPTH || !seen.insert(path.to_path_buf()) {
        return;
    }
    let Ok(meta) = std::fs::metadata(path) else {
        return;
    };
    if meta.is_dir() {
        let Ok(entries) = std::fs::read_dir(path) else {
            return;
        };
        let mut files: Vec<PathBuf> = entries
            .filter_map(Result::ok)
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|e| e == "conf"))
            .collect();
        files.sort();
        for f in files {
            visit(&f, env, depth + 1, dirs, seen);
        }
        return;
    }
    if meta.len() > MAX_FILE {
        return;
    }
    let Ok(xml) = std::fs::read_to_string(path) else {
        return;
    };
    let base = path.parent().unwrap_or_else(|| Path::new("/"));
    let (found, includes) = parse_dirs(&xml, base, env);
    for d in found {
        if !dirs.contains(&d) {
            dirs.push(d);
        }
    }
    for (inc, _) in includes {
        visit(&inc, env, depth + 1, dirs, seen);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_dirs_prefixes_and_includes() {
        let env = Env {
            home: Some(PathBuf::from("/home/u")),
            xdg_data_home: Some(PathBuf::from("/home/u/.local/share")),
            xdg_config_home: Some(PathBuf::from("/home/u/.config")),
        };
        let xml = r#"<?xml version="1.0"?>
            <fontconfig>
              <!-- <dir>/commented/out</dir> -->
              <dir>/usr/share/fonts</dir>
              <dir prefix="xdg">fonts</dir>
              <dir>~/.fonts</dir>
              <dir prefix="relative">local</dir>
              <dirx>/nope</dirx>
              <include ignore_missing="yes">conf.d</include>
              <include prefix="xdg">fontconfig/fonts.conf</include>
              <cachedir>/var/cache/fontconfig</cachedir>
            </fontconfig>"#;
        let (dirs, includes) = parse_dirs(xml, Path::new("/etc/fonts"), &env);
        assert_eq!(
            dirs,
            vec![
                PathBuf::from("/usr/share/fonts"),
                PathBuf::from("/home/u/.local/share/fonts"),
                PathBuf::from("/home/u/.fonts"),
                PathBuf::from("/etc/fonts/local"),
            ]
        );
        assert_eq!(
            includes,
            vec![
                (PathBuf::from("/etc/fonts/conf.d"), true),
                (
                    PathBuf::from("/home/u/.config/fontconfig/fonts.conf"),
                    false
                ),
            ]
        );
    }
}
