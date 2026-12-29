//! `[plugins.settings."bmux.js"]` of the person's `bmux.toml`.

use bmux_js_cli::{Ports, Settings, wrong_settings};
use bmux_plugin_sdk::toml::Value;

/// The settings that `table` holds. The command gets them from the files, not from a server.
///
/// # Errors
///
/// * A setting is unknown or has a wrong value. Nothing may run then: somebody meant to restrict
///   something.
pub fn read(table: Option<&Value>) -> Result<Settings, String> {
    let mut settings = Settings::default();
    let entries = match table {
        None => return Ok(settings),
        Some(Value::Table(entries)) => entries,
        Some(_) => return Err(wrong_settings("the settings are no table")),
    };
    for (name, value) in entries {
        let place = match name.as_str() {
            "access" => {
                settings.restricted = match value.as_str() {
                    Some("open") => false,
                    Some("restricted") => true,
                    _ => return Err(expected(name, "\"open\" or \"restricted\"")),
                };
                continue;
            }
            "allow_fs_read" => &mut settings.allow_fs_read,
            "allow_fs_write" => &mut settings.allow_fs_write,
            "allow_net" => {
                settings.allow_net = boolean(name, value)?;
                continue;
            }
            "allow_listen" => {
                settings.allow_listen = ports(value)
                    .ok_or_else(|| expected(name, "true, false or a list of ports (1 to 65535)"))?;
                continue;
            }
            "allow_child_process" => {
                settings.allow_child_process = boolean(name, value)?;
                continue;
            }
            "allow_worker" => {
                settings.allow_worker = boolean(name, value)?;
                continue;
            }
            "run_installed_node" => {
                settings.run_installed_node = boolean(name, value)?;
                continue;
            }
            "install_allow_sha1" => {
                settings.install.allow_sha1 = boolean(name, value)?;
                continue;
            }
            "install_allow_scripts" => {
                let packages = texts(value);
                settings.install.allow_scripts =
                    packages.ok_or_else(|| expected(name, "a list of packages"))?;
                continue;
            }
            _ => return Err(wrong_settings(&format!("unknown setting '{name}'"))),
        };
        *place = texts(value).ok_or_else(|| expected(name, "a list of paths"))?;
    }
    Ok(settings)
}

fn texts(value: &Value) -> Option<Vec<String>> {
    let text = |value: &Value| value.as_str().map(str::to_string);
    value.as_array()?.iter().map(text).collect()
}

fn ports(value: &Value) -> Option<Ports> {
    if let Some(every) = value.as_bool() {
        return Some(if every {
            Ports::Every
        } else {
            Ports::default()
        });
    }
    let port = |value: &Value| {
        let port = u16::try_from(value.as_integer()?).ok()?;
        (port != 0).then_some(port)
    };
    let ports = value.as_array()?.iter().map(port).collect::<Option<_>>()?;
    Some(Ports::Only(ports))
}

fn boolean(name: &str, value: &Value) -> Result<bool, String> {
    value
        .as_bool()
        .ok_or_else(|| expected(name, "true or false"))
}

fn expected(name: &str, what: &str) -> String {
    wrong_settings(&format!("{name} has to be {what}"))
}

#[cfg(test)]
mod tests {
    use super::read;
    use bmux_js_cli::{InstallSettings, Ports, Settings};
    use bmux_plugin_sdk::toml::{self, Value};

    fn from(text: &str) -> Result<Settings, String> {
        read(Some(&toml::from_str::<Value>(text).unwrap()))
    }

    #[test]
    fn scripts_are_not_restricted_unless_it_says_so() {
        assert_eq!(read(None), Ok(Settings::default()));
        assert_eq!(from(""), Ok(Settings::default()));
        assert_eq!(from("access = 'open'"), Ok(Settings::default()));
        assert!(!Settings::default().restricted);
    }

    #[test]
    fn every_setting_is_read() {
        let text = "access = 'restricted'\nallow_fs_read = ['~/a', '/b']\n\
                    allow_fs_write = ['/c']\nallow_net = true\nallow_child_process = true\nallow_worker = true\n\
                    allow_listen = [80, 8443]\nrun_installed_node = true\n\
                    install_allow_sha1 = true\ninstall_allow_scripts = ['a@1.0.0']";
        let all = Settings {
            data: None,
            restricted: true,
            allow_fs_read: vec!["~/a".to_string(), "/b".to_string()],
            allow_fs_write: vec!["/c".to_string()],
            allow_net: true,
            allow_listen: Ports::Only(vec![80, 8443]),
            allow_child_process: true,
            allow_worker: true,
            run_installed_node: true,
            install: InstallSettings {
                allow_sha1: true,
                allow_scripts: vec!["a@1.0.0".to_string()],
            },
        };
        assert_eq!(from(text), Ok(all));
        let listen = |value: &str| {
            from(&format!("allow_listen = {value}"))
                .unwrap()
                .allow_listen
        };
        assert_eq!(listen("true"), Ports::Every);
        assert_eq!(listen("false"), Ports::default());
        assert_eq!(listen("[]"), Ports::default());
    }

    #[test]
    fn what_is_wrong_is_an_error() {
        for (text, why) in [
            ("acces = 'restricted'", "unknown setting 'acces'"),
            ("access = 'closed'", "access has to be"),
            ("access = true", "access has to be"),
            ("allow_fs_read = '/a'", "allow_fs_read has to be a list"),
            ("allow_fs_write = [1]", "allow_fs_write has to be a list"),
            ("allow_net = 'yes'", "allow_net has to be true or false"),
            ("allow_child_process = 1", "allow_child_process has to be"),
            (
                "allow_listen = 80",
                "allow_listen has to be true, false or a list",
            ),
            ("allow_listen = [0]", "allow_listen has to be"),
            ("allow_listen = [65536]", "allow_listen has to be"),
            ("allow_listen = ['80']", "allow_listen has to be"),
            ("run_installed_node = 'no'", "run_installed_node has to be"),
            ("install_allow_sha1 = 1", "install_allow_sha1 has to be"),
            (
                "install_allow_scripts = 'a@1.0.0'",
                "install_allow_scripts has to be a list of packages",
            ),
        ] {
            let error = from(text).unwrap_err();
            assert!(
                error.contains(why) && error.contains("bmux.toml"),
                "{error}"
            );
        }
        assert!(read(Some(&Value::Boolean(true))).is_err());
    }
}
