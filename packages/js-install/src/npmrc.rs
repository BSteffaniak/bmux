//! `.npmrc`: the person's own, which is trusted, and the project's, which is not.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use switchy_url::Url;

use crate::base64;
use crate::error::{Result, wrong};
use crate::files::read_text;

/// The registry that addresses in lock files stand for.
pub const DEFAULT_HOST: &str = "registry.npmjs.org";
const MOST_BYTES: u64 = 1 << 20;

/// The person's environment, by name.
pub type Environment = BTreeMap<String, String>;

#[derive(Debug, Clone)]
pub struct Registry {
    pub url: Url,
    /// The project's file names it.
    pub by_project: bool,
}

/// What both files say.
#[derive(Debug, Default)]
pub struct Npmrc {
    /// By scope (`@name`), and `""` for all others.
    registries: BTreeMap<String, Registry>,
    /// Those of the person's file alone.
    own: BTreeMap<String, Url>,
    /// Variables that the person's file uses, mostly for tokens.
    secrets: BTreeSet<String>,
    /// Kinds of packages to leave out; those of the project's file instead of the person's.
    pub omit: BTreeSet<String>,
    /// The value of `Authorization`, by `//host/path/` as the person's file has it.
    credentials: BTreeMap<String, String>,
    /// The project's file has a token, which is not used.
    pub ignored_token: bool,
}

impl Npmrc {
    /// Reads the file in the person's `home` and that of the `project`, which goes first.
    ///
    /// # Errors
    ///
    /// * A file cannot be read or names a registry that cannot be used.
    pub fn read(home: Option<&Path>, project: &Path, env: &Environment) -> Result<Self> {
        let mut settings = Self::default();
        if let Some(path) = home.map(|home| home.join(".npmrc"))
            && let Some(text) = read_text(&path, MOST_BYTES)?
        {
            settings.add_own(&text, env)?;
        }
        if home != Some(project)
            && let Some(text) = read_text(&project.join(".npmrc"), MOST_BYTES)?
        {
            settings.add_projects(&text)?;
        }
        Ok(settings)
    }

    fn add_own(&mut self, text: &str, env: &Environment) -> Result<()> {
        let mut auth: BTreeMap<String, BTreeMap<&str, String>> = BTreeMap::new();
        for (key, value) in entries(text) {
            self.secrets
                .extend(variables(&key).chain(variables(&value)));
            let (key, value) = (replaced(&key, env), replaced(&value, env));
            if let Some(scope) = registry_key(&key) {
                let url = registry(&value, "~/.npmrc")?;
                self.own.insert(scope.to_string(), url.clone());
                let by_project = false;
                self.registries
                    .insert(scope.to_string(), Registry { url, by_project });
            } else if key == "omit" {
                self.omit.insert(value);
            } else if let Some((place, name)) = credential_key(&key) {
                auth.entry(place.to_string())
                    .or_default()
                    .insert(name, value);
            }
        }
        for (place, mut given) in auth {
            let value = if let Some(token) = given.remove("_authToken") {
                format!("Bearer {token}")
            } else if let Some(basic) = given.remove("_auth") {
                format!("Basic {basic}")
            } else if let (Some(name), Some(password)) =
                (given.remove("username"), given.remove("_password"))
            {
                let Some(password) = base64::decode(&password) else {
                    return wrong(format!("~/.npmrc: _password of {place} is no base64"));
                };
                let mut both = format!("{name}:").into_bytes();
                both.extend(password);
                format!("Basic {}", base64::encode(&both))
            } else {
                continue;
            };
            if value.bytes().any(|b| !(b' '..=b'~').contains(&b)) {
                return wrong(format!(
                    "~/.npmrc: the token of {place} has characters no token has"
                ));
            }
            self.credentials.insert(place, value);
        }
        Ok(())
    }

    /// Only a few keys, no tokens and no variables: it was written by whoever made the project.
    fn add_projects(&mut self, text: &str) -> Result<()> {
        let mut omit = BTreeSet::new();
        for (key, value) in entries(text) {
            let is_read = registry_key(&key).is_some() || key == "omit";
            if is_read && value.contains("${") {
                return wrong(format!(
                    "The project's .npmrc puts a variable into '{key}', which would give it away. \
                     Set it in ~/.npmrc instead"
                ));
            }
            if let Some(scope) = registry_key(&key) {
                let url = registry(&value, "the project's .npmrc")?;
                if url.scheme() == "http" && !self.own.values().any(|own| *own == url) {
                    return wrong(format!(
                        "The project's .npmrc names a registry without https: {}",
                        url.as_str()
                    ));
                }
                let by_project = true;
                self.registries
                    .insert(scope.to_string(), Registry { url, by_project });
            } else if key == "omit" {
                omit.insert(value);
            } else if credential_key(&key).is_some() || key == "_authToken" || key == "_auth" {
                self.ignored_token = true;
            }
        }
        if !omit.is_empty() {
            self.omit = omit;
        }
        Ok(())
    }

    /// The registry of the package `name`, if one is set.
    pub fn registry(&self, name: &str) -> Option<&Registry> {
        let scope = name.split_once('/').map(|(scope, _)| scope);
        scope
            .and_then(|scope| self.registries.get(scope))
            .or_else(|| self.registries.get(""))
    }

    /// Where the package `name` of this version is in the person's own registry, or npm's:
    /// whatever the project says.
    pub fn own_address(&self, name: &str, version: &str) -> Option<Url> {
        let (scope, last) = name.split_once('/').unwrap_or(("", name));
        let own = self.own.get(scope).or_else(|| self.own.get(""));
        let mut address = match own {
            Some(own) => own.clone(),
            None => Url::parse(&format!("https://{DEFAULT_HOST}/")).ok()?,
        };
        address.set_pathname(&format!(
            "{}{name}/-/{last}-{version}.tgz",
            with_slash(address.path())
        ));
        address.set_search("");
        address.set_hash("");
        Some(address)
    }

    /// Whether the person's file uses the variable `name`.
    pub fn is_secret(&self, name: &str) -> bool {
        let is_it =
            |secret: &String| secret == name || cfg!(windows) && secret.eq_ignore_ascii_case(name);
        self.secrets.iter().any(is_it)
    }

    /// The registries that the project's file names.
    pub fn by_project(&self) -> impl Iterator<Item = &str> {
        let registries = self.registries.values().filter(|r| r.by_project);
        registries.map(|registry| registry.url.as_str())
    }

    /// Whether the person's own file names a registry without https that `address` is below.
    pub fn allows_http(&self, address: &Url) -> bool {
        self.own.values().any(|own| {
            own.scheme() == "http"
                && own.host_str() == address.host_str()
                && address.path().starts_with(&with_slash(own.path()))
        })
    }

    /// The value of `Authorization` for `address`: that of the longest `//host/path/` it is below.
    pub fn authorization(&self, address: &Url) -> Option<&str> {
        // The host has its port with it.
        let whole = format!("//{}{}", address.host_str(), address.path());
        let mut place = whole.as_str();
        while let Some(end) = place.rfind('/').filter(|end| *end > 1) {
            place = &place[..end];
            let found = self.credentials.get(place);
            let found = found.or_else(|| self.credentials.get(&whole[..=end]));
            if let Some(value) = found {
                return Some(value);
            }
        }
        None
    }
}

pub fn with_slash(path: &str) -> String {
    format!("{}/", path.trim_end_matches('/'))
}

/// `""` for `registry` and `@scope` for `@scope:registry`.
fn registry_key(key: &str) -> Option<&str> {
    if key == "registry" {
        return Some("");
    }
    key.strip_suffix(":registry")
        .filter(|scope| scope.starts_with('@'))
}

fn credential_key(key: &str) -> Option<(&str, &'static str)> {
    if !key.starts_with("//") {
        return None;
    }
    let known = ["_authToken", "_auth", "username", "_password"];
    let (place, name) = key.rsplit_once(':')?;
    known
        .iter()
        .find(|k| **k == name)
        .map(|name| (place, *name))
}

fn registry(value: &str, file: &str) -> Result<Url> {
    match Url::parse(value) {
        Ok(url) if !url.username().is_empty() || !url.password().is_empty() => {
            // Without the address: it holds a password.
            wrong(format!(
                "The registry in {file} has a password in its address"
            ))
        }
        Ok(url) if matches!(url.scheme(), "http" | "https") => Ok(url),
        _ => wrong(format!("The registry in {file} is no address: '{value}'")),
    }
}

/// Keys and values, as npm's `ini` reads them. What is in a `[section]` is no setting of npm's.
fn entries(text: &str) -> Vec<(String, String)> {
    let mut entries = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with([';', '#']) {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            break;
        }
        let (key, value) = line.split_once('=').unwrap_or((line, "true"));
        let key = plain(key);
        let key = key.strip_suffix("[]").unwrap_or(&key).to_string();
        entries.push((key, plain(value)));
    }
    entries
}

/// Without quotes, escapes and what follows a `;` or `#`.
fn plain(text: &str) -> String {
    let text = text.trim();
    for quote in ['"', '\''] {
        let inner = text.strip_prefix(quote).and_then(|t| t.strip_suffix(quote));
        if let Some(inner) = inner {
            let quoted = format!("\"{inner}\"");
            return serde_json::from_str(&quoted).unwrap_or_else(|_| inner.to_string());
        }
    }
    let mut out = String::new();
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        match c {
            ';' | '#' => break,
            '\\' => match chars.next() {
                Some(c @ ('\\' | ';' | '#')) => out.push(c),
                Some(c) => out.extend(['\\', c]),
                None => out.push('\\'),
            },
            c => out.push(c),
        }
    }
    out.trim().to_string()
}

/// The names in `${NAME}` and `${NAME?}`, also if they are escaped.
fn variables(text: &str) -> impl Iterator<Item = String> {
    let parts = text.split("${").skip(1);
    let names = parts.filter_map(|part| Some(part.split_once('}')?.0));
    names.map(|name| name.strip_suffix('?').unwrap_or(name).to_string())
}

/// `text` with the values of variables for `${NAME}` and `${NAME?}`. One that is not set stays as
/// it is, or is empty with the question mark.
fn replaced(text: &str, env: &Environment) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(at) = rest.find("${") {
        let Some(end) = rest[at..].find('}').map(|end| at + end) else {
            break;
        };
        let (before, name) = (&rest[..at], &rest[at + 2..end]);
        let slashes = before.len() - before.trim_end_matches('\\').len();
        out.push_str(&before[..before.len() - slashes.div_ceil(2)]);
        let bare = name.strip_suffix('?');
        if slashes % 2 == 1 {
            out.push_str(&rest[at..=end]);
        } else if let Some(value) = env.get(bare.unwrap_or(name)) {
            out.push_str(value);
        } else if bare.is_none() {
            out.push_str(&rest[at..=end]);
        }
        rest = &rest[end + 1..];
    }
    out + rest
}

#[cfg(test)]
mod tests {
    use super::{Environment, Npmrc, entries, replaced};
    use switchy_url::Url;

    fn npmrc(own: &str, project: &str) -> Result<Npmrc, String> {
        let env = Environment::from([("TOKEN".to_string(), "secret".to_string())]);
        let mut settings = Npmrc::default();
        settings.add_own(own, &env).map_err(|e| e.to_string())?;
        settings.add_projects(project).map_err(|e| e.to_string())?;
        Ok(settings)
    }

    fn authorization(settings: &Npmrc, address: &str) -> Option<String> {
        let address = Url::parse(address).unwrap();
        settings.authorization(&address).map(str::to_string)
    }

    #[test]
    fn lines_are_read_as_npm_does() {
        let text =
            "a = 1 ; no\n# no\n;no\nb=\"x;y\"\nc = 'q'\nd\ne = x\\;y\\z\nomit[] = dev\n[s]\nf=1";
        let found = entries(text);
        let found: Vec<_> = found
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        let expected = [
            ("a", "1"),
            ("b", "x;y"),
            ("c", "q"),
            ("d", "true"),
            ("e", "x;y\\z"),
            ("omit", "dev"),
        ];
        assert_eq!(found, expected);
    }

    #[test]
    fn variables_are_replaced() {
        let env = Environment::from([("A".to_string(), "1".to_string())]);
        for (text, expected) in [
            ("x${A}y${A}", "x1y1"),
            ("${B}", "${B}"),
            ("a${B?}b", "ab"),
            ("\\${A}", "${A}"),
            ("\\\\${A}", "\\1"),
            ("${A", "${A"),
        ] {
            assert_eq!(replaced(text, &env), expected, "{text}");
        }
    }

    #[test]
    fn a_project_does_not_change_where_a_package_belongs() {
        let own = "registry=https://a.example/npm\n@s:registry=https://b.example/?x#y";
        let project = "registry=https://c.example/\n@t:registry=https://c.example/";
        let settings = npmrc(own, project).unwrap();
        let address = |settings: &Npmrc, name: &str| {
            let address = settings.own_address(name, "1.0.0").unwrap();
            address.as_str().to_string()
        };
        let at = |name| address(&settings, name);
        assert_eq!(at("x"), "https://a.example/npm/x/-/x-1.0.0.tgz");
        assert_eq!(at("@t/x"), "https://a.example/npm/@t/x/-/x-1.0.0.tgz");
        assert_eq!(at("@s/x"), "https://b.example/@s/x/-/x-1.0.0.tgz");
        let settings = npmrc("", project).unwrap();
        let npms = "https://registry.npmjs.org/x/-/x-1.0.0.tgz";
        assert_eq!(address(&settings, "x"), npms);
    }

    #[test]
    fn variables_of_the_persons_file_are_secret() {
        let own = "//a.example/:_authToken=${TOKEN}\n//b.example/:_auth=x${OTHER?}y";
        let settings = npmrc(own, "x=${HARMLESS}").unwrap();
        for (name, expected) in [("TOKEN", true), ("OTHER", true), ("HARMLESS", false)] {
            assert_eq!(settings.is_secret(name), expected, "{name}");
        }
    }

    #[test]
    fn tokens_go_only_where_they_are_for() {
        let settings = npmrc(
            "//a.example/:_authToken=${TOKEN}\n//b.example:8443/npm/:_auth=eDp5\n\
             //c.example/x/:username=me\n//c.example/x/:_password=cHc=\n//d.example:_authToken=d",
            "//e.example/:_authToken=${TOKEN}",
        )
        .unwrap();
        assert!(settings.ignored_token);
        let bearer = |token: &str| Some(format!("Bearer {token}"));
        assert_eq!(
            authorization(&settings, "https://a.example/x/-/x-1.tgz"),
            bearer("secret")
        );
        assert_eq!(authorization(&settings, "https://d.example/x"), bearer("d"));
        assert_eq!(
            authorization(&settings, "https://b.example:8443/npm/x"),
            Some("Basic eDp5".into())
        );
        assert_eq!(
            authorization(&settings, "https://c.example/x/y"),
            Some("Basic bWU6cHc=".into())
        );
        for other in [
            "https://a.example.evil/x",
            "https://a.example:444/x",
            "https://x.a.example/x",
            "https://b.example/npm/x",
            "https://b.example:8443/npmx/x",
            "https://b.example:8443/x",
            "https://c.example/xy",
            "https://e.example/x",
            "https://evil/a.example/x",
        ] {
            assert_eq!(authorization(&settings, other), None, "{other}");
        }
    }

    #[test]
    fn a_project_may_name_registries_and_little_else() {
        let settings = npmrc(
            "registry=http://own.example/npm\n@own:registry=https://o.example/",
            "registry=https://p.example/\nallow-scripts=x\nomit=dev",
        )
        .unwrap();
        let url = |name: &str| settings.registry(name).unwrap().url.as_str().to_string();
        assert_eq!(url("a"), "https://p.example/");
        assert_eq!(url("@own/a"), "https://o.example/");
        assert_eq!(url("@other/a"), "https://p.example/");
        assert_eq!(
            settings.by_project().collect::<Vec<_>>(),
            ["https://p.example/"]
        );
        assert!(settings.omit.contains("dev"));
        let allows = |text| settings.allows_http(&Url::parse(text).unwrap());
        assert!(allows("http://own.example/npm/a.tgz"));
        assert!(!allows("http://own.example/npmx/a") && !allows("http://p.example/npm/a"));

        let error = |project: &str| npmrc("", project).unwrap_err();
        assert!(error("registry=https://evil/${TOKEN}/").contains("variable"));
        assert!(error("registry=http://p.example/").contains("without https"));
        assert!(!error("registry=https://a:hunter2@p.example/").contains("hunter2"));
        assert!(error("registry=nonsense").contains("no address"));
    }
}
