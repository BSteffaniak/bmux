//! Names of packages, folders and commands that a project's files give, and which are safe.

/// The longest name npm takes.
const LONGEST: usize = 214;

/// Whether Windows takes a file called `name` for something else: a device, or another name.
pub fn windows_differs(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or_default().trim_end();
    let numbered = |prefix: &str| {
        let rest = stem
            .get(..3)
            .filter(|start| start.eq_ignore_ascii_case(prefix));
        rest.is_some_and(|_| {
            matches!(
                &stem[3..],
                "0" | "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        })
    };
    let device = ["con", "prn", "aux", "nul", "conin$", "conout$"];
    name.ends_with(['.', ' '])
        || name.contains(|c: char| c < ' ' || r#"<>:"/\|?*"#.contains(c))
        || device
            .iter()
            .any(|device| stem.eq_ignore_ascii_case(device))
        || numbered("com")
        || numbered("lpt")
}

fn is_part(part: &str) -> bool {
    !part.is_empty()
        && !part.starts_with('.')
        && part
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.!~'()".contains(&b))
        && !windows_differs(part)
}

/// Whether `name` can be a package's: `name` or `@scope/name`, also of the kind that only old
/// packages have.
pub fn is_package(name: &str) -> bool {
    if name.len() > LONGEST || name.eq_ignore_ascii_case("node_modules") {
        return false;
    }
    let scoped = name.strip_prefix('@').map(|rest| rest.split_once('/'));
    scoped.map_or_else(
        || is_part(name),
        |parts| parts.is_some_and(|(scope, name)| is_part(scope) && is_part(name)),
    )
}

/// The names of packages that lead to a folder: `["a", "@b/c"]` of
/// `node_modules/a/node_modules/@b/c`. `None` for every other path.
pub fn folder(path: &str) -> Option<Vec<&str>> {
    let mut rest = path;
    let mut names = Vec::new();
    loop {
        rest = rest.strip_prefix("node_modules/")?;
        let (name, more) = rest
            .find("/node_modules/")
            .map_or((rest, None), |at| (&rest[..at], Some(&rest[at + 1..])));
        if !is_package(name) {
            return None;
        }
        names.push(name);
        match more {
            Some(more) => rest = more,
            None => return Some(names),
        }
    }
}

/// Whether `path` stays below where it starts, by names that every system reads the same.
pub fn is_inside(path: &str) -> bool {
    !path.is_empty()
        && path
            .split('/')
            .all(|part| !part.is_empty() && part != "." && part != ".." && !windows_differs(part))
}

#[cfg(test)]
mod tests {
    use super::{folder, is_inside, is_package, windows_differs};

    #[test]
    fn packages_have_names_that_are_safe_everywhere() {
        for good in [
            "a",
            "lodash.merge",
            "@types/node",
            "JSONStream",
            "co",
            "a_b",
            "comma",
            "com10",
        ] {
            assert!(is_package(good), "{good}");
        }
        let long = "a".repeat(215);
        for bad in [
            "",
            ".",
            "..",
            ".bin",
            "a/b",
            "@a",
            "@a/",
            "@/a",
            "@a/b/c",
            "@a/..",
            "a:b",
            "a\\b",
            "a b",
            "con",
            "NUL",
            "aux.js",
            "com1",
            "lpt9.x",
            "a.",
            "node_modules",
            "a\n",
            "é",
            &long,
        ] {
            assert!(!is_package(bad), "{bad}");
        }
    }

    #[test]
    fn folders_are_chains_of_packages() {
        let path = "node_modules/a/node_modules/@b/c";
        assert_eq!(folder(path), Some(vec!["a", "@b/c"]));
        for bad in [
            "",
            "a",
            "node_modules",
            "node_modules/",
            "/node_modules/a",
            "node_modules/../a",
            "node_modules/a/b",
            "node_modules/a/node_modules",
            "node_modules/a/../../x",
            "packages/a",
            "node_modules//a",
            "node_modules/a/",
            "node_modules/.bin",
        ] {
            assert_eq!(folder(bad), None, "{bad}");
        }
    }

    #[test]
    fn paths_stay_inside() {
        assert!(is_inside("packages/a") && is_inside(".hidden/a"));
        for bad in ["", "/a", "../a", "a/..", "a//b", "./a", "c:/a", "a\\..\\b"] {
            assert!(!is_inside(bad), "{bad}");
        }
        assert!(windows_differs("CON.txt") && windows_differs("a ") && !windows_differs("console"));
    }
}
