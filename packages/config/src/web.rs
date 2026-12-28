//! Shared browser configuration precedence and asset location resolution.
use std::path::PathBuf;

use std::env::VarError;
use std::fmt;
use std::net::AddrParseError;
use std::num::ParseIntError;

use crate::{WebAuth, WebConfig};

/// A browser setting from the environment that cannot be used.
#[derive(Debug)]
pub enum WebSettingsError {
    /// An address variable (named) that does not parse.
    InvalidAddress {
        name: String,
        source: AddrParseError,
    },
    /// `BMUX_WEB_PORT` is not a port number.
    InvalidPort(ParseIntError),
    /// `BMUX_WEB_AUTH` is neither `none` nor `token`.
    InvalidAuth,
    /// No bind host from any source.
    MissingHost,
    /// A variable that is set but not Unicode.
    Environment(VarError),
}

impl fmt::Display for WebSettingsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidAddress { name, .. } => {
                write!(f, "{name} must be an IPv4 or IPv6 address")
            }
            Self::InvalidPort(_) => f.write_str("BMUX_WEB_PORT must be a port from 0 to 65535"),
            Self::InvalidAuth => f.write_str("web authentication must be none or token"),
            Self::MissingHost => f.write_str("missing browser bind host"),
            Self::Environment(error) => fmt::Display::fmt(error, f),
        }
    }
}

impl std::error::Error for WebSettingsError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::InvalidAddress { source, .. } => Some(source),
            Self::InvalidPort(source) => Some(source),
            Self::InvalidAuth | Self::MissingHost => None,
            // Shown as the variable error itself, so its causes follow directly.
            Self::Environment(error) => error.source(),
        }
    }
}

impl From<VarError> for WebSettingsError {
    fn from(error: VarError) -> Self {
        Self::Environment(error)
    }
}

type Result<T, E = WebSettingsError> = std::result::Result<T, E>;

/// Explicit command-line overrides; absent values inherit environment/configuration.
#[derive(Clone, Copy, Default)]
pub struct WebOptions<'a> {
    pub port: Option<u16>,
    pub auth: Option<&'a str>,
    pub host: Option<std::net::IpAddr>,
    pub public_host: Option<std::net::IpAddr>,
    pub allowed_hosts: Option<&'a [String]>,
}

fn select_ip(
    cli: Option<std::net::IpAddr>,
    env: std::result::Result<String, std::env::VarError>,
    configured: Option<std::net::IpAddr>,
    name: &str,
) -> Result<Option<std::net::IpAddr>> {
    match (cli, env) {
        (Some(ip), _) => Ok(Some(ip)),
        (None, Ok(value)) => Ok(Some(value.parse().map_err(|source| {
            WebSettingsError::InvalidAddress {
                name: name.to_owned(),
                source,
            }
        })?)),
        (None, Err(std::env::VarError::NotPresent)) => Ok(configured),
        (None, Err(error)) => Err(error.into()),
    }
}

/// Resolves every setting using CLI > environment > configured defaults.
///
/// A listener bound beyond loopback requires token authentication unless the
/// command line, `BMUX_WEB_AUTH` or the configuration file names the mode: an
/// explicit `none` is kept, with a warning on stderr.
/// # Errors
/// Rejects invalid environment settings unless the corresponding CLI override is present.
pub fn resolve(config: WebConfig, options: WebOptions<'_>) -> Result<WebConfig> {
    let auth_configured = config.auth_configured();
    let mut settings = select_web_settings(
        config.clone(),
        (options.port, options.auth),
        std::env::var("BMUX_WEB_PORT"),
        std::env::var("BMUX_WEB_AUTH"),
    )?;
    settings.host = select_ip(
        options.host,
        std::env::var("BMUX_WEB_HOST"),
        Some(config.host),
        "BMUX_WEB_HOST",
    )?
    .ok_or(WebSettingsError::MissingHost)?;
    settings.public_host = select_ip(
        options.public_host,
        std::env::var("BMUX_WEB_PUBLIC_HOST"),
        config.public_host,
        "BMUX_WEB_PUBLIC_HOST",
    )?;
    settings.allowed_hosts = select_allowed_hosts(
        options.allowed_hosts,
        std::env::var("BMUX_WEB_ALLOWED_HOSTS"),
        config.allowed_hosts,
    )?;
    let auth_named =
        options.auth.is_some() || std::env::var_os("BMUX_WEB_AUTH").is_some() || auth_configured;
    if let Some(warning) = require_token_beyond_loopback(&mut settings, auth_named) {
        switchy_process::eprintln!("bmux warning: {warning}");
    }
    Ok(settings)
}

/// Token authentication for a listener reachable beyond loopback, unless the
/// mode was named (`auth_named`). Returns the warning for an unauthenticated
/// one that was named.
fn require_token_beyond_loopback(settings: &mut WebConfig, auth_named: bool) -> Option<String> {
    if settings.host.is_loopback() || settings.auth == WebAuth::Token {
        return None;
    }
    if auth_named {
        return Some(format!(
            "the browser view listens on {} without authentication; anyone who can reach it can watch",
            settings.host
        ));
    }
    settings.auth = WebAuth::Token;
    None
}

fn select_allowed_hosts(
    cli: Option<&[String]>,
    env: std::result::Result<String, std::env::VarError>,
    configured: Vec<String>,
) -> Result<Vec<String>> {
    match (cli, env) {
        (Some(hosts), _) => Ok(hosts.to_vec()),
        (None, Ok(value)) => Ok(if value.is_empty() {
            Vec::new()
        } else {
            value
                .split(',')
                .map(|host| host.trim().to_owned())
                .collect()
        }),
        (None, Err(std::env::VarError::NotPresent)) => Ok(configured),
        (None, Err(error)) => Err(error.into()),
    }
}

fn select_web_settings(
    config: WebConfig,
    options: (Option<u16>, Option<&str>),
    port_env: std::result::Result<String, std::env::VarError>,
    auth_env: std::result::Result<String, std::env::VarError>,
) -> Result<WebConfig> {
    let port = match options.0 {
        Some(port) => port,
        None => match port_env {
            Ok(value) => value.parse().map_err(WebSettingsError::InvalidPort)?,
            Err(std::env::VarError::NotPresent) => config.port,
            Err(error) => return Err(error.into()),
        },
    };
    let auth_value = match options.1 {
        Some(value) => Some(value.to_owned()),
        None => match auth_env {
            Ok(value) => Some(value),
            Err(std::env::VarError::NotPresent) => None,
            Err(error) => return Err(error.into()),
        },
    };
    let auth = match auth_value.as_deref() {
        None => config.auth,
        Some("none") => WebAuth::None,
        Some("token") => WebAuth::Token,
        Some(_) => return Err(WebSettingsError::InvalidAuth),
    };
    Ok(WebConfig {
        port,
        auth,
        ..config
    })
}

/// Selects only an advanced override: CLI > environment > configured path.
///
/// Absence remains absence, requesting lazy setup only after the caller enables web output.
/// Merely setting an override does not implicitly enable output except for CLI policy.
#[must_use]
pub fn assets(cli: Option<PathBuf>, configured: Option<PathBuf>) -> Option<PathBuf> {
    select_assets(cli, std::env::var_os("BMUX_WEB_ASSETS"), configured)
}

/// Durable ancillary browser cache root: explicit environment override, otherwise
/// the caller's selected state root. Never infer ordinary paths here.
#[must_use]
pub fn cache_root(paths: &crate::ConfigPaths) -> PathBuf {
    select_cache_root(std::env::var_os("BMUX_CACHE_DIR"), paths)
}

fn select_cache_root(explicit: Option<std::ffi::OsString>, paths: &crate::ConfigPaths) -> PathBuf {
    explicit.map_or_else(|| paths.state_dir.join("cache"), PathBuf::from)
}

fn select_assets(
    cli: Option<PathBuf>,
    env: Option<std::ffi::OsString>,
    configured: Option<PathBuf>,
) -> Option<PathBuf> {
    cli.or_else(|| env.map(PathBuf::from)).or(configured)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The error and its causes joined as the CLI reports them (`{:#}`).
    fn reported(error: &dyn std::error::Error) -> String {
        let mut text = error.to_string();
        let mut cause = error.source();
        while let Some(next) = cause {
            text = format!("{text}: {next}");
            cause = next.source();
        }
        text
    }

    #[test]
    fn invalid_environment_settings_report_the_variable_and_cause() {
        let port = select_web_settings(
            WebConfig::default(),
            (None, None),
            Ok("70000".to_owned()),
            Err(VarError::NotPresent),
        )
        .unwrap_err();
        assert_eq!(
            reported(&port),
            "BMUX_WEB_PORT must be a port from 0 to 65535: number too large to fit in target type"
        );
        let auth = select_web_settings(
            WebConfig::default(),
            (None, None),
            Err(VarError::NotPresent),
            Ok("basic".to_owned()),
        )
        .unwrap_err();
        assert_eq!(reported(&auth), "web authentication must be none or token");
        let host = select_ip(None, Ok("nowhere".to_owned()), None, "BMUX_WEB_HOST").unwrap_err();
        assert_eq!(
            reported(&host),
            "BMUX_WEB_HOST must be an IPv4 or IPv6 address: invalid IP address syntax"
        );
        let unicode = select_ip(
            None,
            Err(VarError::NotUnicode("\u{fffd}".into())),
            None,
            "BMUX_WEB_HOST",
        )
        .unwrap_err();
        assert_eq!(
            reported(&unicode),
            VarError::NotUnicode("\u{fffd}".into()).to_string()
        );
        assert_eq!(
            WebSettingsError::MissingHost.to_string(),
            "missing browser bind host"
        );
    }

    #[test]
    fn a_configured_auth_counts_as_named_and_an_unset_one_does_not() {
        let unset: WebConfig = bmux_toml::from_str("host = '0.0.0.0'").unwrap();
        assert!(!unset.auth_configured());
        let mut unset_lan = unset;
        assert_eq!(require_token_beyond_loopback(&mut unset_lan, false), None);
        assert_eq!(
            unset_lan.auth,
            WebAuth::Token,
            "unset + LAN switches to token"
        );

        let none: WebConfig = bmux_toml::from_str("host = '0.0.0.0'\nauth = 'none'").unwrap();
        assert!(none.auth_configured());
        let mut none_lan = none.clone();
        let warning = require_token_beyond_loopback(&mut none_lan, none.auth_configured());
        assert!(warning.is_some(), "config none + LAN warns");
        assert_eq!(
            none_lan.auth,
            WebAuth::None,
            "config none + LAN stays unauthenticated"
        );

        // A configured mode survives the default merge the loader does, and an
        // unset one stays unset through it.
        let round_trip: WebConfig =
            bmux_toml::from_str(&bmux_toml::to_string(&none).unwrap()).unwrap();
        assert!(round_trip.auth_configured());
        let default_round_trip: WebConfig =
            bmux_toml::from_str(&bmux_toml::to_string(&WebConfig::default()).unwrap()).unwrap();
        assert!(!default_round_trip.auth_configured());
    }

    #[test]
    fn cli_none_beyond_loopback_is_kept_with_a_warning() {
        let mut lan = select_web_settings(
            WebConfig {
                host: "0.0.0.0".parse().unwrap(),
                ..WebConfig::default()
            },
            (None, Some("none")),
            Err(VarError::NotPresent),
            Err(VarError::NotPresent),
        )
        .unwrap();
        assert!(require_token_beyond_loopback(&mut lan, true).is_some());
        assert_eq!(lan.auth, WebAuth::None);
    }

    #[test]
    fn listeners_beyond_loopback_need_a_token_unless_none_is_named() {
        let mut loopback = WebConfig::default();
        assert_eq!(require_token_beyond_loopback(&mut loopback, false), None);
        assert_eq!(loopback.auth, WebAuth::None);
        for host in ["0.0.0.0", "::", "192.168.1.188"] {
            let mut lan = WebConfig {
                host: host.parse().unwrap(),
                ..WebConfig::default()
            };
            assert_eq!(require_token_beyond_loopback(&mut lan, false), None);
            assert_eq!(lan.auth, WebAuth::Token, "{host}");
            let mut named = WebConfig {
                host: host.parse().unwrap(),
                ..WebConfig::default()
            };
            assert!(require_token_beyond_loopback(&mut named, true).is_some());
            assert_eq!(named.auth, WebAuth::None, "{host}");
        }
    }

    #[test]
    fn browser_cache_honors_selected_state_and_explicit_override() {
        for state in [
            "ordinary/state",
            "slot/state",
            "runtime/state",
            "sandbox/state",
        ] {
            let paths = crate::ConfigPaths::new(
                "config".into(),
                "ephemeral/runtime".into(),
                "data".into(),
                state.into(),
            );
            assert_eq!(
                select_cache_root(None, &paths),
                PathBuf::from(state).join("cache")
            );
            assert_eq!(
                select_cache_root(Some("/isolated/cache".into()), &paths),
                PathBuf::from("/isolated/cache")
            );
        }
    }

    #[test]
    fn assets_precedence_does_not_imply_enablement() {
        assert_eq!(select_assets(None, None, None), None);
        assert_eq!(
            select_assets(None, None, Some("config".into())),
            Some("config".into())
        );
        assert_eq!(
            select_assets(None, Some("env".into()), Some("config".into())),
            Some("env".into())
        );
        assert_eq!(
            select_assets(
                Some("cli".into()),
                Some("env".into()),
                Some("config".into())
            ),
            Some("cli".into())
        );
    }

    #[test]
    fn presenter_defaults_preserve_existing_serialization_and_modes_round_trip() {
        let defaults: crate::BmuxConfig = bmux_toml::from_str("").unwrap();
        assert_eq!(defaults.presenter.web.mode, crate::PresenterWebMode::Off);
        assert!(defaults.presenter.web.assets.is_none());
        assert!(
            !bmux_toml::to_string(&defaults)
                .unwrap()
                .contains("[presenter")
        );
        for (mode, expected) in [
            ("off", crate::PresenterWebMode::Off),
            ("mirror", crate::PresenterWebMode::Mirror),
            ("only", crate::PresenterWebMode::Only),
        ] {
            let config: crate::BmuxConfig = bmux_toml::from_str(&format!(
                "[presenter.web]\nmode = '{mode}'\nassets = '/browser/assets'\n"
            ))
            .unwrap();
            assert_eq!(config.presenter.web.mode, expected);
            assert_eq!(
                config.presenter.web.assets,
                Some(PathBuf::from("/browser/assets"))
            );
            let round_trip: crate::BmuxConfig =
                bmux_toml::from_str(&bmux_toml::to_string(&config).unwrap()).unwrap();
            assert_eq!(round_trip.presenter, config.presenter);
        }
        assert!(
            bmux_toml::from_str::<crate::BmuxConfig>("[presenter.web]\nmode = 'invalid'\n")
                .is_err()
        );
    }

    #[test]
    fn allowed_host_precedence_and_explicit_empty_override() {
        let configured = vec!["configured.example:8080".into()];
        let cli = vec!["cli.example:8080".into()];
        assert_eq!(
            select_allowed_hosts(
                Some(&cli),
                Ok("env.example:8080".into()),
                configured.clone()
            )
            .unwrap(),
            cli
        );
        assert_eq!(
            select_allowed_hosts(Some(&[]), Ok("env.example:8080".into()), configured.clone())
                .unwrap(),
            [] as [std::string::String; 0]
        );
        assert_eq!(
            select_allowed_hosts(
                None,
                Ok(" a.example:8080, b.example:8080 ".into()),
                configured.clone()
            )
            .unwrap(),
            vec!["a.example:8080", "b.example:8080"]
        );
        assert_eq!(
            select_allowed_hosts(None, Ok(String::new()), configured.clone()).unwrap(),
            [] as [std::string::String; 0]
        );
        assert_eq!(
            select_allowed_hosts(
                None,
                Err(std::env::VarError::NotPresent),
                configured.clone()
            )
            .unwrap(),
            configured
        );
    }

    #[test]
    fn web_ip_settings_precedence_and_validation() {
        let absent = || Err(std::env::VarError::NotPresent);
        let local = "127.0.0.1".parse().unwrap();
        let lan = "192.0.2.10".parse().unwrap();
        let wildcard = "0.0.0.0".parse().unwrap();
        assert_eq!(
            select_ip(None, absent(), Some(local), "host").unwrap(),
            Some(local)
        );
        assert_eq!(
            select_ip(None, Ok("192.0.2.10".into()), Some(local), "host").unwrap(),
            Some(lan)
        );
        assert_eq!(
            select_ip(Some(wildcard), Ok("invalid".into()), Some(local), "host").unwrap(),
            Some(wildcard)
        );
        assert_eq!(
            select_ip(None, absent(), None, "public_host").unwrap(),
            None
        );
        assert!(select_ip(None, Ok("hostname.example".into()), None, "host").is_err());
        assert!(select_ip(None, Ok(String::new()), None, "public_host").is_err());
        assert_eq!(
            select_ip(None, Ok("::1".into()), None, "host").unwrap(),
            Some("::1".parse().unwrap())
        );
        let config: WebConfig =
            bmux_toml::from_str("host = '0.0.0.0'\npublic_host = '192.0.2.10'\nauth = 'token'")
                .unwrap();
        assert_eq!(config.host, wildcard);
        assert_eq!(config.public_host, Some(lan));
        assert_eq!(config.port, 8080);
        assert_eq!(config.auth, WebAuth::Token);
        assert!(bmux_toml::from_str::<WebConfig>("host = 'bad'").is_err());
    }

    #[test]
    fn web_settings_precedence_and_invalid_environment() {
        let absent = || Err(std::env::VarError::NotPresent);
        let defaults =
            select_web_settings(WebConfig::default(), (None, None), absent(), absent()).unwrap();
        assert_eq!(defaults.port, 8080);
        assert_eq!(defaults.auth, WebAuth::None);
        let configured = WebConfig {
            port: 9090,
            auth: WebAuth::Token,
            ..WebConfig::default()
        };
        let env = select_web_settings(
            configured.clone(),
            (None, None),
            Ok("8081".into()),
            Ok("none".into()),
        )
        .unwrap();
        assert_eq!(env.port, 8081);
        assert_eq!(env.auth, WebAuth::None);
        let cli = select_web_settings(
            configured.clone(),
            (Some(0), Some("token")),
            Ok("bad".into()),
            Ok("bad".into()),
        )
        .unwrap();
        assert_eq!(cli.port, 0);
        assert_eq!(cli.auth, WebAuth::Token);
        assert!(
            select_web_settings(
                configured.clone(),
                (None, None),
                Ok("65536".into()),
                absent()
            )
            .is_err()
        );
        assert!(
            select_web_settings(configured.clone(), (None, None), absent(), Ok("bad".into()))
                .is_err()
        );
        let inherited = select_web_settings(configured, (None, None), absent(), absent()).unwrap();
        assert_eq!(inherited.port, 9090);
        assert_eq!(inherited.auth, WebAuth::Token);
    }
}
