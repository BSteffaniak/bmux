//! What a script may reach on the machine: everything, unless a run is restricted.

use std::fmt::{self, Write as _};
use std::path::{Path, PathBuf};

/// What a script may reach on the machine.
#[derive(Debug, Clone, Default)]
pub enum Access {
    /// Whatever the person who runs it may.
    #[default]
    Open,
    /// Only what is listed.
    Restricted(Permissions),
}

/// What a restricted script may reach. Nothing, by default.
#[derive(Debug, Clone, Default)]
#[allow(clippy::struct_excessive_bools)] // Each is one permission.
pub struct Permissions {
    /// What it may read.
    pub read: Vec<Place>,
    /// What it may change, create and delete.
    pub write: Vec<Place>,
    /// Whether it may use the network.
    pub network: bool,
    /// The ports it may serve on.
    pub listen: Ports,
    /// Whether it may run programs and act on other processes.
    pub child_process: bool,
    /// Whether it may run scripts on threads, which may do what it may.
    pub worker: bool,
    /// The person's settings restrict it, not only options of this run: errors then name the
    /// line there too.
    pub by_settings: bool,
    /// The person's home directory, which no error proposes to open as a whole.
    pub home: Option<PathBuf>,
}

impl Permissions {
    /// The options that restrict another run as this one, as `NODE_OPTIONS` has them, and those
    /// that Node 24 does not know, which it would take for an error.
    pub(crate) fn options(&self) -> [String; 2] {
        let mut options = vec!["--permission".to_string()];
        for (name, places) in [
            ("--allow-fs-read", &self.read),
            ("--allow-fs-write", &self.write),
        ] {
            for place in places {
                let path = match place {
                    Place::Everywhere => "*".to_string(),
                    Place::Under(path) => match path.to_str() {
                        // No option can name one with a `*`.
                        Some(path) if !path.contains('*') => path.to_string(),
                        _ => continue,
                    },
                };
                options.push(quoted(&format!("{name}={path}")));
            }
        }
        if self.child_process {
            options.push("--allow-child-process".to_string());
        }
        if self.worker {
            options.push("--allow-worker".to_string());
        }
        let mut own = Vec::new();
        if self.network {
            own.push("--allow-net".to_string());
        }
        match &self.listen {
            Ports::Every => own.push("--allow-listen".to_string()),
            Ports::Only(ports) => {
                own.extend(ports.iter().map(|port| format!("--allow-listen={port}")));
            }
        }
        [options, own].map(|all| all.join(" "))
    }
}

/// `word` as one of `NODE_OPTIONS`, which spaces separate.
fn quoted(word: &str) -> String {
    if !word.contains([' ', '"', '\\']) {
        return word.to_string();
    }
    let escaped = word.replace('\\', r"\\").replace('"', "\\\"");
    format!("\"{escaped}\"")
}

/// Ports a script may serve on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ports {
    /// All, and any that is free.
    Every,
    /// These.
    Only(Vec<u16>),
}

impl Default for Ports {
    fn default() -> Self {
        Self::Only(Vec::new())
    }
}

impl Ports {
    /// The port that `text` names.
    ///
    /// # Errors
    ///
    /// * `text` is no port, or 0; the error says so.
    pub fn parse(text: &str) -> Result<u16, String> {
        let is_number = !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit());
        match text.parse() {
            Ok(0) => Err("0 is any free port, which only opening every port allows".to_string()),
            Ok(port) if is_number => Ok(port),
            _ if text.contains(':') || text.contains('.') => Err(format!(
                "'{text}': an address cannot be named, only its port, which is then open on all"
            )),
            _ => Err(format!("'{text}' is no port (1 to 65535)")),
        }
    }

    /// Whether `port` is open, or without one, every port.
    pub(crate) fn holds(&self, port: Option<u16>) -> bool {
        match self {
            Self::Every => true,
            Self::Only(ports) => port.is_some_and(|port| ports.contains(&port)),
        }
    }

    /// Opens `more` as well.
    pub fn open(&mut self, more: Self) {
        match (&mut *self, more) {
            (Self::Only(ports), Self::Only(more)) => ports.extend(more),
            (_, Self::Every) => *self = Self::Every,
            (Self::Every, _) => {}
        }
    }
}

/// Files a script may reach.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Place {
    /// All.
    Everywhere,
    /// This file, or this directory and everything in it.
    Under(PathBuf),
}

impl Place {
    /// The place that `text` names: `*`, a path, or a path that ends in `/*`, which means the
    /// same as without. `~` is `home`. Relative paths start from `base`.
    ///
    /// # Errors
    ///
    /// * `text` is empty, has another `*`, or is relative without a `base`; the error says so.
    pub fn parse(text: &str, home: Option<&Path>, base: Option<&Path>) -> Result<Self, String> {
        if text.is_empty() {
            return Err("an empty path names nothing".to_string());
        }
        if text == "*" {
            return Ok(Self::Everywhere);
        }
        let path = match everything_in(text) {
            Some("") => "/",
            // `C:` alone is where that drive's working directory is.
            Some(drive) if cfg!(windows) && drive.len() == 2 && drive.ends_with(':') => {
                &text[..=drive.len()]
            }
            Some(path) => path,
            None => text,
        };
        if path.contains('*') {
            return Err(format!(
                "'{text}': '*' can only stand alone or for everything in a directory ('/path/*')"
            ));
        }
        let in_home = match path.strip_prefix('~') {
            Some("") => Some(""),
            Some(rest) => rest.strip_prefix(['/', std::path::MAIN_SEPARATOR]),
            None => None,
        };
        if let Some(rest) = in_home {
            let home = home.ok_or_else(|| format!("'{text}': there is no home directory"))?;
            return Ok(Self::Under(home.join(rest)));
        }
        if Path::new(path).is_absolute() {
            return Ok(Self::Under(path.into()));
        }
        base.map_or_else(
            || {
                Err(format!(
                    "'{text}' is relative; start it with '/' or '~' (or a drive)"
                ))
            },
            |base| Ok(Self::Under(base.join(path))),
        )
    }

    /// Whether `path`, which has no links, is there.
    pub(crate) fn holds(&self, path: &Path) -> bool {
        match self {
            Self::Everywhere => true,
            Self::Under(place) => path.starts_with(place),
        }
    }
}

/// The directory in `directory/*`.
fn everything_in(text: &str) -> Option<&str> {
    let directory = text.strip_suffix('*')?;
    let whole = directory.strip_suffix('/');
    if cfg!(windows) {
        return whole.or_else(|| directory.strip_suffix('\\'));
    }
    whole
}

/// What a script needs a permission for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Need {
    /// Reading files and directories, and learning about them.
    Read,
    /// Changing, creating and deleting them.
    Write,
    /// The network.
    Network,
    /// Serving on a port.
    Listen,
    /// Running programs, and acting on other processes.
    ChildProcess,
    /// Running scripts on threads.
    Worker,
}

impl Need {
    /// Node's name for it: the `permission` of its errors.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Read => "FileSystemRead",
            Self::Write => "FileSystemWrite",
            Self::Network => "Net",
            Self::Listen => "Listen",
            Self::ChildProcess => "ChildProcess",
            Self::Worker => "WorkerThreads",
        }
    }

    /// The option that opens it, and the setting.
    const fn opened_by(self) -> (&'static str, &'static str) {
        match self {
            Self::Read => ("--allow-fs-read", "allow_fs_read"),
            Self::Write => ("--allow-fs-write", "allow_fs_write"),
            Self::Network => ("--allow-net", "allow_net"),
            Self::Listen => ("--allow-listen", "allow_listen"),
            Self::ChildProcess => ("--allow-child-process", "allow_child_process"),
            Self::Worker => ("--allow-worker", "allow_worker"),
        }
    }
}

/// Something a restricted script may not reach. Its text says what would open it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Denied {
    pub need: Need,
    /// The file, as it was asked for.
    pub path: Option<PathBuf>,
    /// The file or directory to open for it.
    pub opening: Option<PathBuf>,
    /// The port to serve on, if it is not any that is free.
    pub port: Option<u16>,
    pub by_settings: bool,
}

impl fmt::Display for Denied {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (option, setting) = self.need.opened_by();
        match (self.need, &self.path) {
            (Need::Read, Some(path)) => write!(f, "'{}' may not be read", path.display())?,
            (Need::Listen, Some(path)) => {
                write!(f, "'{}' may not be served on", path.display())?;
            }
            (_, Some(path)) => write!(f, "'{}' may not be changed", path.display())?,
            (Need::Network, None) => f.write_str("The network may not be used")?,
            (Need::Listen, None) => match self.port {
                Some(port) => write!(f, "Port {port} may not be served on")?,
                None => f.write_str("A port may not be served on")?,
            },
            (Need::Worker, None) => f.write_str("Threads may not be started")?,
            (_, None) => f.write_str("Other processes may not be started or changed")?,
        }
        write!(f, " in this restricted run. To open it: {option}")?;
        let opening = self.opening.as_ref().map(|path| path.to_string_lossy());
        if let Some(path) = &opening {
            write!(f, "={}", for_shell(path))?;
        } else if let Some(port) = self.port {
            write!(f, "={port}")?;
        }
        if self.by_settings {
            let value = match (opening, self.port) {
                (Some(path), _) => for_toml(&path),
                (None, Some(port)) => format!("[{port}]"),
                (None, None) => "true".to_string(),
            };
            write!(
                f,
                ", or {setting} = {value} under [plugins.settings.\"bmux.js\"] in bmux.toml"
            )?;
        }
        Ok(())
    }
}

/// `text` as one word of a command.
fn for_shell(text: &str) -> String {
    let is_plain =
        |c: char| c.is_alphanumeric() || matches!(c, '/' | '.' | '_' | '-' | '+' | ':' | '@' | ',');
    if text.chars().all(is_plain) {
        return text.to_string();
    }
    format!("'{}'", text.replace('\'', r"'\''"))
}

/// A list of `text` alone.
fn for_toml(text: &str) -> String {
    let mut out = "[\"".to_string();
    for c in text.chars() {
        match c {
            '"' | '\\' => out.extend(['\\', c]),
            c if c.is_control() => {
                let _ = write!(out, "\\u{:04X}", u32::from(c));
            }
            c => out.push(c),
        }
    }
    out.push_str("\"]");
    out
}

#[cfg(test)]
mod tests {
    use super::{Denied, Need, Place};
    use std::path::Path;

    #[test]
    #[cfg(unix)]
    fn places_are_absolute_or_say_why_not() {
        let home = Some(Path::new("/home/me"));
        let base = Some(Path::new("/work"));
        let under = |path: &str| Ok(Place::Under(path.into()));
        assert_eq!(Place::parse("*", home, None), Ok(Place::Everywhere));
        for (text, path) in [
            ("/a/b", "/a/b"),
            ("/a/b/", "/a/b"),
            ("/a/b/*", "/a/b"),
            ("/*", "/"),
            ("~", "/home/me"),
            ("~/x", "/home/me/x"),
            ("~/*", "/home/me"),
        ] {
            assert_eq!(Place::parse(text, home, None), under(path), "{text}");
            assert_eq!(Place::parse(text, home, base), under(path), "{text}");
        }
        assert_eq!(Place::parse("x", home, base), under("/work/x"));
        assert_eq!(Place::parse(".", home, base), under("/work/."));
        // Another user's home is not known.
        assert_eq!(Place::parse("~you", home, base), under("/work/~you"));
        for (text, home) in [
            ("x", home),
            ("./x", home),
            ("~you/x", home),
            ("", home),
            ("/a*", home),
            ("/a/*/b", home),
            ("/a/**", home),
            ("~/x", None),
        ] {
            assert!(Place::parse(text, home, None).is_err(), "{text}");
        }
    }

    #[test]
    #[cfg(windows)]
    fn places_are_absolute_on_windows() {
        let home = Some(Path::new(r"C:\Users\me"));
        for (text, path) in [
            (r"D:\a", r"D:\a"),
            ("D:/a/*", "D:/a"),
            (r"D:\a\*", r"D:\a"),
            ("D:/*", "D:/"),
            (r"D:\*", r"D:\"),
            (r"\\server\share\a", r"\\server\share\a"),
            (r"~\x", r"C:\Users\me\x"),
        ] {
            let under = Ok(Place::Under(path.into()));
            assert_eq!(Place::parse(text, home, None), under, "{text}");
        }
        for text in ["D:", "D:a", r"\a", "/a", "/*", "a"] {
            assert!(Place::parse(text, home, None).is_err(), "{text}");
        }
    }

    #[test]
    #[cfg(unix)]
    fn a_place_holds_what_is_in_it_and_nothing_beside() {
        let place = Place::Under("/a/b".into());
        for (path, held) in [
            ("/a/b", true),
            ("/a/b/c/d", true),
            ("/a/bc", false),
            ("/a", false),
        ] {
            assert_eq!(place.holds(Path::new(path)), held, "{path}");
        }
        assert!(Place::Under("/".into()).holds(Path::new("/x")));
    }

    #[test]
    fn errors_name_what_opens_it() {
        let port = |port, by_settings| {
            Denied {
                need: Need::Listen,
                path: None,
                opening: None,
                port,
                by_settings,
            }
            .to_string()
        };
        assert_eq!(
            port(Some(80), false),
            "Port 80 may not be served on in this restricted run. To open it: --allow-listen=80"
        );
        assert_eq!(
            port(Some(80), true),
            "Port 80 may not be served on in this restricted run. To open it: --allow-listen=80, \
             or allow_listen = [80] under [plugins.settings.\"bmux.js\"] in bmux.toml"
        );
        assert_eq!(
            port(None, true),
            "A port may not be served on in this restricted run. To open it: --allow-listen, \
             or allow_listen = true under [plugins.settings.\"bmux.js\"] in bmux.toml"
        );
        let denied = |need, path: Option<&str>, opening: Option<&str>, by_settings| {
            Denied {
                need,
                path: path.map(Into::into),
                opening: opening.map(Into::into),
                port: None,
                by_settings,
            }
            .to_string()
        };
        assert_eq!(
            denied(Need::Read, Some("/p/a.js"), Some("/p"), false),
            "'/p/a.js' may not be read in this restricted run. To open it: --allow-fs-read=/p"
        );
        assert_eq!(
            denied(Need::Write, Some("/my \"p\""), Some("/my \"p\""), true),
            "'/my \"p\"' may not be changed in this restricted run. To open it: \
             --allow-fs-write='/my \"p\"', or allow_fs_write = [\"/my \\\"p\\\"\"] under \
             [plugins.settings.\"bmux.js\"] in bmux.toml"
        );
        assert_eq!(
            denied(Need::ChildProcess, None, None, true),
            "Other processes may not be started or changed in this restricted run. To open it: \
             --allow-child-process, or allow_child_process = true under \
             [plugins.settings.\"bmux.js\"] in bmux.toml"
        );
        assert_eq!(
            denied(Need::Network, None, None, false),
            "The network may not be used in this restricted run. To open it: --allow-net"
        );
    }
}
