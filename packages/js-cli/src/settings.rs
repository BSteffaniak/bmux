//! The person's settings: what scripts may reach, and what may be installed.

use std::path::PathBuf;

use bmux_js_host::{Permissions, Place, Ports};

/// What the settings of the `bmux.js` plugin say. By default, scripts may reach whatever the
/// person who runs them may.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)] // Each is one setting.
pub struct Settings {
    /// `access = "restricted"`: scripts may only reach what is allowed below or by options.
    pub restricted: bool,
    /// `allow_fs_read`: files and directories they may read. Absolute, or in `~`.
    pub allow_fs_read: Vec<String>,
    /// `allow_fs_write`: those they may change.
    pub allow_fs_write: Vec<String>,
    /// `allow_net`: whether they may use the network.
    pub allow_net: bool,
    /// `allow_listen`: the ports they may be servers on.
    pub allow_listen: Ports,
    /// `allow_child_process`: whether they may run programs and act on other processes.
    pub allow_child_process: bool,
    /// `allow_worker`: whether they may run others on threads.
    pub allow_worker: bool,
    /// `run_installed_node`: `node` is the installed one in scripts of `package.json`.
    pub run_installed_node: bool,
    pub install: InstallSettings,
    /// The data directory of `bmux`, if that runs the command: a link in it is what scripts start
    /// to run others. No setting.
    pub data: Option<PathBuf>,
}

/// What they say of `bmux js install`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InstallSettings {
    /// `install_allow_sha1`: take packages whose lock file entry has only a SHA-1 hash.
    pub allow_sha1: bool,
    /// `install_allow_scripts`: packages (`NAME@VERSION`) whose install scripts run in every
    /// project.
    pub allow_scripts: Vec<String>,
}

/// Where the person and the process are.
pub struct Around {
    pub home: Option<PathBuf>,
    pub directory: PathBuf,
}

impl Settings {
    /// What a restricted script may reach; `None` if scripts are not restricted.
    pub(crate) fn permissions(&self, around: &Around) -> Result<Option<Permissions>, String> {
        let allowed = [
            ("allow_fs_read", !self.allow_fs_read.is_empty()),
            ("allow_fs_write", !self.allow_fs_write.is_empty()),
            ("allow_net", self.allow_net),
            ("allow_listen", self.allow_listen != Ports::default()),
            ("allow_child_process", self.allow_child_process),
            ("allow_worker", self.allow_worker),
        ];
        if !self.restricted {
            // Somebody who allows one thing expects that the rest is not.
            return match allowed.iter().find(|(_, given)| *given) {
                Some((name, _)) => Err(wrong(&format!(
                    "{name} needs access = \"restricted\", which restricts the rest"
                ))),
                None => Ok(None),
            };
        }
        let places = |name: &str, texts: &[String]| {
            let place = |text: &String| {
                Place::parse(text, around.home.as_deref(), None)
                    .map_err(|why| wrong(&format!("{name}: {why}")))
            };
            texts.iter().map(place).collect::<Result<Vec<_>, _>>()
        };
        Ok(Some(Permissions {
            read: places("allow_fs_read", &self.allow_fs_read)?,
            write: places("allow_fs_write", &self.allow_fs_write)?,
            network: self.allow_net,
            listen: self.allow_listen.clone(),
            child_process: self.allow_child_process,
            worker: self.allow_worker,
            ..Permissions::default()
        }))
    }
}

/// `why` the settings cannot be used, and where they are.
#[must_use]
pub fn wrong(why: &str) -> String {
    format!("{why} (in [plugins.settings.\"bmux.js\"] of bmux.toml)")
}

#[cfg(test)]
mod tests {
    use super::{Around, Settings};
    #[cfg(unix)]
    use bmux_js_host::Place;
    use bmux_js_host::Ports;

    fn around() -> Around {
        Around {
            home: Some("/home/me".into()),
            directory: "/work".into(),
        }
    }

    #[test]
    fn nothing_is_restricted_by_default() {
        assert!(matches!(
            Settings::default().permissions(&around()),
            Ok(None)
        ));
    }

    #[test]
    fn what_would_do_nothing_is_an_error() {
        for settings in [
            Settings {
                allow_fs_read: vec!["/x".to_string()],
                ..Settings::default()
            },
            Settings {
                allow_net: true,
                ..Settings::default()
            },
            Settings {
                allow_listen: Ports::Every,
                ..Settings::default()
            },
        ] {
            let error = settings.permissions(&around()).unwrap_err();
            assert!(error.contains("needs access = \"restricted\""), "{error}");
        }
    }

    #[test]
    #[cfg(unix)]
    fn paths_are_absolute() {
        let with = |path: &str| Settings {
            restricted: true,
            allow_fs_write: vec![path.to_string()],
            ..Settings::default()
        };
        let permissions = with("~/x").permissions(&around()).unwrap().unwrap();
        assert_eq!(permissions.write, [Place::Under("/home/me/x".into())]);
        assert_eq!(permissions.read, []);
        let error = with("x").permissions(&around()).unwrap_err();
        assert!(
            error.starts_with("allow_fs_write: 'x' is relative"),
            "{error}"
        );
        assert!(error.contains("bmux.toml"), "{error}");
    }
}
