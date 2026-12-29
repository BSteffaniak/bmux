//! The packages that a project has in itself: its workspaces.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Component, Path, PathBuf};

use serde::Deserialize;
use serde_json::Value;

use crate::error::{Result, io, wrong};
use crate::files::read_text;
use crate::project::Project;

/// The most bytes of a list of workspaces.
const MOST: u64 = 1 << 20;

/// The most alternatives that the braces of one pattern make.
const MOST_PATTERNS: usize = 1000;

/// Where pnpm lists them.
const PNPM_LIST: &str = "pnpm-workspace.yaml";

/// A project and its workspaces.
#[derive(Debug, Clone)]
pub struct Workspaces {
    pub root: Project,
    /// Without the root, in the order of the list and of their directories.
    pub members: Vec<Project>,
}

impl Workspaces {
    /// Those of the project that `directory` belongs to, as npm and yarn find them: `workspaces`
    /// of the nearest `package.json`, or of one above that has the nearest among them.
    ///
    /// # Errors
    ///
    /// * A `package.json` cannot be read, or its list is wrong.
    pub fn find(directory: &Path) -> Result<Option<Self>> {
        let Some(nearest) = Project::find(directory)? else {
            return Ok(None);
        };
        let own = nearest.directory.clone();
        let mut at = Some(nearest);
        while let Some(root) = at {
            let above = root.directory.parent();
            let above = above.map(Project::find).transpose()?.flatten();
            if let Some(patterns) = patterns(&root)? {
                let members = members(&root.directory, &patterns)?;
                if root.directory == own || members.iter().any(|one| one.directory == own) {
                    return Ok(Some(Self { root, members }));
                }
            }
            at = above;
        }
        Ok(None)
    }

    /// Those of the nearest `pnpm-workspace.yaml`.
    ///
    /// # Errors
    ///
    /// * That or a `package.json` cannot be read, or the list is wrong.
    pub fn find_for_pnpm(directory: &Path) -> Result<Option<Self>> {
        #[derive(Default, Deserialize)]
        #[serde(default)]
        struct List {
            packages: Option<Vec<String>>,
        }

        for directory in directory.ancestors() {
            let file = directory.join(PNPM_LIST);
            let Some(text) = read_text(&file, MOST)? else {
                continue;
            };
            let list = if text.trim().is_empty() {
                List::default()
            } else {
                serde_yaml::from_str(&text)
                    .or_else(|why| wrong(format!("Cannot read {}: {why}", file.display())))?
            };
            let Some(root) = Project::in_directory(directory)? else {
                return wrong(format!(
                    "There is no package.json next to {}",
                    file.display()
                ));
            };
            // What is left out is so wherever that stands.
            let mut patterns = list.packages.unwrap_or_default();
            patterns.sort_by_key(|pattern| pattern.starts_with('!'));
            let mut members = members(directory, &patterns)?;
            members.sort_by(|a, b| a.directory.cmp(&b.directory));
            return Ok(Some(Self { root, members }));
        }
        Ok(None)
    }

    /// The members that `word` means to npm: by their name, by their directory, or by one that
    /// they are in. `from` is where a relative path starts.
    #[must_use]
    pub fn named(&self, word: &str, from: &Path) -> Vec<&Project> {
        let place = tidy(&from.join(word));
        let members = self.members.iter();
        members
            .filter(|one| one.short_name() == word || one.directory.starts_with(&place))
            .collect()
    }

    /// The member called `name`, which may be without the scope if only one has that name.
    #[must_use]
    pub fn called(&self, name: &str) -> Option<&Project> {
        let is = |one: &&Project| one.name() == Some(name);
        if let Some(found) = self.members.iter().find(is) {
            return Some(found);
        }
        let mut scoped = self.members.iter().filter(|one| {
            let full = one.name().and_then(|full| full.split_once('/'));
            full.is_some_and(|(scope, rest)| scope.starts_with('@') && rest == name)
        });
        scoped.next().filter(|_| scoped.next().is_none())
    }

    /// `chosen` with what they need before them, as far as that is among them.
    #[must_use]
    pub fn sorted<'a>(chosen: &[&'a Project]) -> Vec<&'a Project> {
        let mut rest = chosen.to_vec();
        let mut done = Vec::with_capacity(rest.len());
        while !rest.is_empty() {
            let names: BTreeSet<&str> = rest.iter().filter_map(|one| one.name()).collect();
            let is_ready = |one: &&Project| {
                !one.needs()
                    .any(|needed| Some(needed) != one.name() && names.contains(needed))
            };
            let (mut ready, waiting): (Vec<_>, Vec<_>) = rest.iter().copied().partition(is_ready);
            rest = waiting;
            if ready.is_empty() {
                // They need each other.
                ready.append(&mut rest);
            }
            done.append(&mut ready);
        }
        done
    }
}

/// `workspaces` of a `package.json`.
fn patterns(root: &Project) -> Result<Option<Vec<String>>> {
    let place = || root.directory.join("package.json");
    let list = match root.field("workspaces") {
        Value::Null => return Ok(None),
        Value::Object(object) => object.get("packages").unwrap_or(&Value::Null),
        list => list,
    };
    let list = match list {
        Value::Null => return Ok(Some(Vec::new())),
        Value::Array(list) => list
            .iter()
            .map(|one| one.as_str().map(str::to_string))
            .collect(),
        _ => None,
    };
    list.map_or_else(
        || {
            wrong(format!(
                "\"workspaces\" in {} is no list of directories",
                place().display()
            ))
        },
        |list| Ok(Some(list)),
    )
}

/// The packages in the directories that `patterns` mean. One with `!` takes away.
fn members(root: &Path, patterns: &[String]) -> Result<Vec<Project>> {
    let mut found: Vec<PathBuf> = Vec::new();
    for written in patterns {
        let (is_out, pattern) = written
            .strip_prefix('!')
            .map_or((false, written.as_str()), |rest| (true, rest));
        for pattern in alternatives(pattern)? {
            let mut parts = Vec::new();
            for part in pattern.split(['/', '\\']) {
                match part {
                    "" | "." => {}
                    ".." => {
                        return wrong(format!("The workspace '{written}' is not in the project"));
                    }
                    part => parts.push(part),
                }
            }
            if is_out {
                found.retain(|directory| {
                    let inside = directory.strip_prefix(root).unwrap_or(directory);
                    let inside = inside
                        .components()
                        .map(|one| one.as_os_str().to_string_lossy());
                    let inside: Vec<_> = inside.collect();
                    let inside: Vec<&str> = inside.iter().map(AsRef::as_ref).collect();
                    !matches_all(&parts, &inside)
                });
                continue;
            }
            let mut places = BTreeSet::new();
            expand(root, &parts, &mut places)?;
            for place in places {
                if place != root && !found.contains(&place) {
                    found.push(place);
                }
            }
        }
    }
    let mut names: BTreeMap<String, PathBuf> = BTreeMap::new();
    let mut members = Vec::new();
    for directory in found {
        let Some(member) = Project::in_directory(&directory)? else {
            continue;
        };
        if let Some(name) = member.name() {
            let other = names.insert(name.to_string(), directory.clone());
            if let Some(other) = other {
                return wrong(format!(
                    "Two workspaces are called '{name}': {} and {}",
                    other.display(),
                    directory.display()
                ));
            }
        }
        members.push(member);
    }
    Ok(members)
}

/// Puts the directories below `directory` that `parts` lead to into `found`.
fn expand(directory: &Path, parts: &[&str], found: &mut BTreeSet<PathBuf>) -> Result<()> {
    let Some((first, rest)) = parts.split_first() else {
        found.insert(directory.to_path_buf());
        return Ok(());
    };
    if !first.contains(['*', '?']) {
        let next = directory.join(first);
        if next.is_dir() {
            expand(&next, rest, found)?;
        }
        return Ok(());
    }
    let is_deep = *first == "**";
    if is_deep {
        expand(directory, rest, found)?;
    }
    for entry in fs::read_dir(directory).map_err(io("read", directory))? {
        let entry = entry.map_err(io("read", directory))?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name == "node_modules" || name.starts_with('.') {
            continue;
        }
        let kind = entry.file_type().map_err(io("read", directory))?;
        let path = entry.path();
        if is_deep {
            // Links may lead round in circles.
            if kind.is_dir() {
                expand(&path, parts, found)?;
            }
        } else if matches(first, &name) && path.is_dir() {
            expand(&path, rest, found)?;
        }
    }
    Ok(())
}

/// Whether the pattern `parts` means the path `names`.
fn matches_all(parts: &[&str], names: &[&str]) -> bool {
    match parts.split_first() {
        None => names.is_empty(),
        Some((&"**", rest)) => (0..=names.len()).any(|at| matches_all(rest, &names[at..])),
        Some((first, rest)) => names
            .split_first()
            .is_some_and(|(name, names)| matches(first, name) && matches_all(rest, names)),
    }
}

/// Whether `pattern`, where `*` is any text and `?` any character, means `name`.
fn matches(pattern: &str, name: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let name: Vec<char> = name.chars().collect();
    let (mut p, mut n) = (0, 0);
    // After the last `*`, and where its text ends so far.
    let mut star = None;
    while n < name.len() {
        match pattern.get(p) {
            Some('*') => {
                p += 1;
                star = Some((p, n));
            }
            Some(&one) if one == '?' || one == name[n] => {
                p += 1;
                n += 1;
            }
            _ => {
                let Some((after, end)) = star else {
                    return false;
                };
                star = Some((after, end + 1));
                (p, n) = (after, end + 1);
            }
        }
    }
    pattern[p..].iter().all(|one| *one == '*')
}

/// The patterns that `a{b,c}` stands for.
fn alternatives(pattern: &str) -> Result<Vec<String>> {
    if pattern.contains(['[', ']', '(', ')']) {
        return wrong(format!(
            "The list of workspaces has '{pattern}'. Of patterns, bmux js knows *, **, ?, {{a,b}} \
             and a ! at the start"
        ));
    }
    let (mut open, mut done) = (vec![pattern.to_string()], Vec::new());
    while let Some(text) = open.pop() {
        let range = text
            .find('}')
            .and_then(|end| Some((text[..end].rfind('{')?, end)));
        let Some((start, end)) = range else {
            if !done.contains(&text) {
                done.push(text);
            }
            continue;
        };
        for one in text[start + 1..end].split(',').rev() {
            open.push(format!("{}{one}{}", &text[..start], &text[end + 1..]));
        }
        if open.len() + done.len() > MOST_PATTERNS {
            return wrong(format!("The pattern '{pattern}' means too many workspaces"));
        }
    }
    Ok(done)
}

/// `path` without `.` and `..`.
fn tidy(path: &Path) -> PathBuf {
    let mut tidy = PathBuf::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                tidy.pop();
            }
            part => tidy.push(part),
        }
    }
    tidy
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::Directory;

    fn project(files: &[(&str, &str)]) -> Directory {
        let place = Directory::new();
        place.write(files);
        place
    }

    fn places<'a>(root: &Path, all: impl IntoIterator<Item = &'a Project>) -> Vec<String> {
        all.into_iter()
            .map(|one| {
                let inside = one.directory.strip_prefix(root).unwrap();
                inside.to_string_lossy().replace('\\', "/")
            })
            .collect()
    }

    #[test]
    fn names_match_patterns() {
        for (pattern, name, expected) in [
            ("*", "a", true),
            ("a*", "abc", true),
            ("*c*", "abcd", true),
            ("a*b*c", "a-b-b-c", true),
            ("a*b", "abc", false),
            ("?", "é", true),
            ("a", "b", false),
        ] {
            assert_eq!(matches(pattern, name), expected, "{pattern} {name}");
        }
        assert_eq!(
            alternatives("{a,b{c,d}}/x").unwrap(),
            ["a/x", "bc/x", "bd/x"]
        );
        assert!(alternatives("[ab]").is_err());
        assert!(alternatives(&"{a,b}".repeat(40)).is_err());
    }

    #[test]
    fn the_members_are_what_the_patterns_mean() {
        let place = project(&[
            (
                "package.json",
                r#"{"workspaces": ["packages/*", "./tools/x/", "packages/a", "deep/**", "!packages/n*"]}"#,
            ),
            ("packages/b/package.json", r#"{"name": "b"}"#),
            ("packages/a/package.json", r#"{"name": "@s/a"}"#),
            ("packages/no/package.json", "{}"),
            ("packages/none/file", ""),
            ("packages/.c/package.json", "{}"),
            ("tools/x/package.json", "{}"),
            ("deep/1/2/package.json", "{}"),
            ("deep/node_modules/y/package.json", "{}"),
            ("other/package.json", "{}"),
        ]);
        let root = &place.path("");
        let all = Workspaces::find(root).unwrap().unwrap();
        let expected = ["packages/a", "packages/b", "tools/x", "deep/1/2"];
        assert_eq!(places(root, &all.members), expected);
        // The same from inside of one, but not from another package.
        let inside = Workspaces::find(&root.join("packages/b")).unwrap().unwrap();
        assert_eq!(inside.root.directory, *root);
        assert!(Workspaces::find(&root.join("other")).unwrap().is_none());

        let named = |word| places(root, all.named(word, root));
        assert_eq!(named("b"), ["packages/b"]);
        assert_eq!(named("@s/a"), ["packages/a"]);
        assert_eq!(named("x"), ["tools/x"]);
        assert_eq!(named("./packages/x/../b/"), ["packages/b"]);
        assert_eq!(named("packages"), ["packages/a", "packages/b"]);
        assert_eq!(named("a"), [""; 0]);
        assert_eq!(all.called("a").unwrap().name(), Some("@s/a"));
        assert!(all.called("x").is_none());
    }

    #[test]
    fn a_list_that_is_wrong_says_so() {
        for list in [r#""a""#, "[1]", r#"["../a"]"#, r#"["a/[b]"]"#] {
            let text = format!(r#"{{"workspaces": {list}}}"#);
            let place = project(&[("package.json", &text)]);
            assert!(Workspaces::find(&place.path("")).is_err(), "{list}");
        }
        let place = project(&[
            ("package.json", r#"{"workspaces": {"packages": ["*"]}}"#),
            ("a/package.json", r#"{"name": "same"}"#),
            ("b/package.json", r#"{"name": "same"}"#),
        ]);
        let why = Workspaces::find(&place.path("")).unwrap_err().to_string();
        assert!(why.starts_with("Two workspaces are called 'same'"), "{why}");
    }

    #[test]
    fn those_of_pnpm_go_in_the_order_they_need() {
        let place = project(&[
            ("package.json", "{}"),
            (PNPM_LIST, "# the list\npackages:\n  - '!x/c'\n  - x/*\n"),
            (
                "x/a/package.json",
                r#"{"name": "a", "dependencies": {"b": "workspace:*"}}"#,
            ),
            (
                "x/b/package.json",
                r#"{"name": "b", "devDependencies": {"d": "1"}}"#,
            ),
            ("x/c/package.json", "{}"),
            (
                "x/d/package.json",
                r#"{"name": "d", "dependencies": {"e": "1"}}"#,
            ),
            (
                "x/e/package.json",
                r#"{"name": "e", "dependencies": {"d": "1"}}"#,
            ),
        ]);
        let root = &place.path("");
        let inside = root.join("x/a");
        let all = Workspaces::find_for_pnpm(&inside).unwrap().unwrap();
        assert_eq!(places(root, &all.members), ["x/a", "x/b", "x/d", "x/e"]);
        let some: Vec<_> = all.members.iter().take(3).collect();
        let sorted = Workspaces::sorted(&some);
        assert_eq!(places(root, sorted), ["x/d", "x/b", "x/a"]);
        let all: Vec<_> = all.members.iter().collect();
        assert_eq!(Workspaces::sorted(&all).len(), 4);
    }
}
