//! Private connections-plugin settings; never rewrites host configuration.
use bmux_error::{Result, bail};
use serde::Deserialize;

pub use bmux_remote_transport::relay::RelayPolicy;

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Settings {
    remote: RemoteSettings,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RemoteSettings {
    /// `[remote.relay]`: `switchy_connect`'s relay policy, where
    /// `mode = "bmux"` chooses bmux's own relays.
    #[serde(deserialize_with = "bmux_remote_transport::relay::deserialize")]
    pub relay: RelayPolicy,
    pub startup_wait_ms: u64,
    /// None permits an explicit owner CLI opt-in; Some(false) is a hard prohibition.
    pub allow_full_runtime_ingress: Option<bool>,
    /// The only address this process's endpoint binds (host and connecting side).
    pub bind_addr: Option<std::net::SocketAddr>,
    /// Extra addresses the host advertises in pairing links (for example a port forward).
    pub external_addrs: Vec<std::net::SocketAddr>,
    pub auto_start: bool,
    /// Whether devices with the full role may run commands here without a
    /// terminal (`bmux remote exec`). They can type into a shell either way.
    pub commands: bool,
    /// Links (`switchy_connect`): a connection to a host over every route
    /// the relay policy homes (see `RelayPolicy::homes`), moving between
    /// them without breaking session streams. Off, this side dials and
    /// serves only the plain ALPNs, as bmux did before links.
    pub links: bool,
    /// How quickly links measure their routes and move off a throttled
    /// one (`[remote.link_tuning]`). Every value unset keeps the production
    /// default; tests that throttle a relay on purpose shorten them on both
    /// sides.
    pub link_tuning: RoutePolicyOverrides,
}

/// `[remote.link_tuning]`: overrides of the links' route policy timing
/// and throttle meter (`switchy_connect`'s `RoutePolicyOverrides`), of
/// which bmux takes `interval_ms`, `settle_ms`, `plateau_intervals`,
/// `plateau_band` and `throttle_hold_ms`, each within its range
/// ([`check_link_tuning`]).
pub use bmux_remote_transport::transport::links::RoutePolicyOverrides;

/// Whether `tuning`'s values are within the ranges bmux allows: how often
/// routes are measured and scored, 50..=60000 ms; how long a better route
/// must keep winning, 0..=600000 ms; demand intervals whose rates must
/// plateau, 1..=32; how far the plateau's rates may stray, as a fraction
/// of their mean, 0..=1; how long a caught route stays throttled,
/// 1000..=86400000 ms. The overrides' other knobs are refused.
fn check_link_tuning(tuning: &RoutePolicyOverrides) -> Result<()> {
    use std::time::Duration;
    let taken = RoutePolicyOverrides {
        interval: tuning.interval,
        settle: tuning.settle,
        plateau_intervals: tuning.plateau_intervals,
        plateau_band: tuning.plateau_band,
        throttle_hold: tuning.throttle_hold,
        ..RoutePolicyOverrides::default()
    };
    if taken != *tuning {
        bail!(
            "remote.link_tuning takes only interval_ms, settle_ms, plateau_intervals, plateau_band and throttle_hold_ms"
        );
    }
    let within = |value: Option<Duration>, range: std::ops::RangeInclusive<Duration>| {
        value.is_none_or(|value| range.contains(&value))
    };
    if !within(
        tuning.interval,
        Duration::from_millis(50)..=Duration::from_mins(1),
    ) || !within(tuning.settle, Duration::ZERO..=Duration::from_mins(10))
        || !within(
            tuning.throttle_hold,
            Duration::from_secs(1)..=Duration::from_hours(24),
        )
        || tuning
            .plateau_intervals
            .is_some_and(|intervals| !(1..=32).contains(&intervals))
        || tuning
            .plateau_band
            .is_some_and(|band| !(0.0..=1.0).contains(&band))
    {
        bail!(
            "remote.link_tuning: interval_ms takes 50..=60000, settle_ms 0..=600000, plateau_intervals 1..=32, plateau_band 0..=1, throttle_hold_ms 1000..=86400000"
        );
    }
    Ok(())
}

impl Default for RemoteSettings {
    fn default() -> Self {
        Self {
            relay: RelayPolicy::Auto,
            startup_wait_ms: 5_000,
            allow_full_runtime_ingress: None,
            bind_addr: None,
            external_addrs: Vec::new(),
            auto_start: false,
            commands: true,
            links: true,
            link_tuning: RoutePolicyOverrides::default(),
        }
    }
}

impl RemoteSettings {
    /// Resolve declarative policy before persisted owner preferences.
    #[must_use]
    pub fn ingress_enabled(&self, preference: Option<bool>) -> bool {
        self.allow_full_runtime_ingress != Some(false)
            && preference.unwrap_or_else(|| self.allow_full_runtime_ingress == Some(true))
    }

    #[must_use]
    pub fn startup_enabled(&self, preference: Option<bool>) -> bool {
        self.ingress_enabled(preference) && preference.unwrap_or(self.auto_start)
    }
    pub fn load(value: Option<&bmux_toml::Value>) -> Result<Self> {
        if let Some(relay) = value
            .and_then(|value| value.get("remote"))
            .and_then(|remote| remote.get("relay"))
            && relay.get("mode").and_then(bmux_toml::Value::as_str) != Some("custom")
            && (relay.get("urls").is_some() || relay.get("standby").is_some())
        {
            bail!("relay URLs require custom mode");
        }
        let settings: Settings = value.cloned().map_or_else(
            || Ok(Settings::default()),
            |value| {
                bmux_toml::from_value(value)
                    .map_err(|_| bmux_error::err!("invalid connections plugin settings"))
            },
        )?;
        let remote = settings.remote;
        if remote.auto_start
            && (remote.allow_full_runtime_ingress != Some(true)
                || remote.bind_addr.is_none_or(|addr| addr.port() == 0))
        {
            bail!("auto_start requires explicit ingress permission and a fixed bind_addr");
        }
        if remote.external_addrs.len() > 8
            || remote
                .external_addrs
                .iter()
                .any(|addr| addr.port() == 0 || addr.ip().is_unspecified())
        {
            bail!("remote.external_addrs takes at most 8 concrete ip:port addresses");
        }
        if !(1..=60_000).contains(&remote.startup_wait_ms) {
            bail!("remote.startup_wait_ms must be in 1..=60000");
        }
        check_link_tuning(&remote.link_tuning)?;
        if let RelayPolicy::Custom { urls, standby } = &remote.relay {
            if urls.is_empty() || urls.len() > 16 {
                bail!("custom relay policy requires 1..=16 URLs");
            }
            if standby.len() > 16 {
                bail!("custom relay policy takes at most 16 standby URLs");
            }
            let mut unique = std::collections::BTreeSet::new();
            // Standby relays home a second endpoint of the same key, so they
            // must differ from the primary's (one connection per endpoint id
            // per relay).
            for text in urls.iter().chain(standby) {
                let url = switchy_url::Url::parse(text)
                    .map_err(|_| bmux_error::err!("invalid custom relay URL"))?;
                if text.len() > 2048
                    || !relay_scheme_allowed(&url)
                    || url.hostname().is_empty()
                    || !url.username().is_empty()
                    || !url.password().is_empty()
                    || url.query().is_some()
                    || url.fragment().is_some()
                    || url.path() != "/"
                    || !unique.insert(url.to_string())
                {
                    bail!(
                        "custom relay URLs (and standby URLs, which must differ from them) must be unique HTTPS origins without credentials (plain HTTP only for loopback IP literals)"
                    );
                }
                text.parse::<bmux_plugin_sdk::rt::quic::RelayUrl>()
                    .map_err(|_| bmux_error::err!("invalid Iroh relay URL"))?;
            }
        }
        Ok(remote)
    }
}

/// HTTPS everywhere; plain HTTP only for a loopback IP literal (a local test relay).
fn relay_scheme_allowed(url: &switchy_url::Url) -> bool {
    match url.scheme() {
        "https" => true,
        "http" => match url.host() {
            Some(switchy_url::HostRef::Ipv4(ip)) => std::net::Ipv4Addr::from(ip).is_loopback(),
            Some(switchy_url::HostRef::Ipv6(ip)) => std::net::Ipv6Addr::from(ip).is_loopback(),
            _ => false,
        },
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn load(text: &str) -> Result<RemoteSettings> {
        RemoteSettings::load(Some(
            &bmux_toml::from_str::<bmux_toml::Value>(text).unwrap(),
        ))
    }

    #[test]
    fn defaults_and_supported_policies() {
        let defaults = RemoteSettings::load(None).unwrap();
        assert_eq!(defaults.startup_wait_ms, 5_000);
        assert!(matches!(defaults.relay, RelayPolicy::Auto));
        for mode in ["default", "disabled"] {
            assert!(load(&format!("[remote.relay]\nmode = '{mode}'")).is_ok());
        }
        assert!(load("[remote.relay]\nmode = 'custom'\nurls = ['https://relay.example']").is_ok());
        assert!(
            load("[remote.relay]\nmode = 'custom'\nurls = ['https://a.example']\nstandby = ['https://b.example']")
                .is_ok()
        );
        assert!(
            defaults.commands,
            "full devices run commands unless told not to"
        );
        assert!(!load("[remote]\ncommands = false").unwrap().commands);
        assert!(defaults.links, "links are on unless turned off");
        assert!(!load("[remote]\nlinks = false").unwrap().links);
        assert!(
            defaults.link_tuning.is_empty(),
            "links keep production timing unless tuned"
        );
        let tuned = load(
            "[remote.link_tuning]\ninterval_ms = 250\nsettle_ms = 0\nplateau_intervals = 3\nplateau_band = 0.3\nthrottle_hold_ms = 30000",
        )
        .unwrap()
        .link_tuning;
        assert_eq!(tuned.interval, Some(std::time::Duration::from_millis(250)));
        assert_eq!(tuned.settle, Some(std::time::Duration::ZERO));
        assert_eq!(tuned.plateau_intervals, Some(3));
        assert!(
            tuned
                .plateau_band
                .is_some_and(|band| (band - 0.3).abs() < f64::EPSILON)
        );
        assert_eq!(
            tuned.throttle_hold,
            Some(std::time::Duration::from_secs(30))
        );
        assert_eq!(
            load("[remote]\nexternal_addrs = ['192.0.2.1:4433']")
                .unwrap()
                .external_addrs,
            ["192.0.2.1:4433".parse::<std::net::SocketAddr>().unwrap()]
        );
    }

    #[test]
    fn declarative_prohibition_wins_over_persisted_opt_in() {
        for declared in [None, Some(false), Some(true)] {
            for preference in [None, Some(false), Some(true)] {
                for auto_start in [false, true] {
                    let settings = RemoteSettings {
                        allow_full_runtime_ingress: declared,
                        auto_start,
                        ..RemoteSettings::default()
                    };
                    let expected = declared != Some(false)
                        && preference.unwrap_or_else(|| declared == Some(true));
                    assert_eq!(settings.ingress_enabled(preference), expected);
                    assert_eq!(
                        settings.startup_enabled(preference),
                        expected && preference.unwrap_or(auto_start)
                    );
                }
            }
        }
        assert!(
            !load("[remote]\nallow_full_runtime_ingress = false")
                .unwrap()
                .ingress_enabled(Some(true))
        );
        assert!(
            RemoteSettings::load(None)
                .unwrap()
                .ingress_enabled(Some(true))
        );
        assert!(!RemoteSettings::load(None).unwrap().ingress_enabled(None));
    }

    /// Each `mode` bmux's configuration takes, and the name status and
    /// doctor show for it.
    #[test]
    fn relay_modes_parse_under_their_names() {
        for (mode, name) in [
            ("auto", "auto"),
            ("n0", "n0"),
            ("default", "n0"),
            ("bmux", "bmux"),
            ("disabled", "disabled"),
        ] {
            let settings = load(&format!("[remote.relay]\nmode = '{mode}'")).unwrap();
            assert_eq!(
                bmux_remote_transport::relay::name(&settings.relay),
                name,
                "{mode}"
            );
        }
        let custom = load(
            "[remote.relay]\nmode = 'custom'\nurls = ['https://a.example']\nstandby = ['https://b.example']",
        )
        .unwrap();
        assert_eq!(bmux_remote_transport::relay::name(&custom.relay), "custom");
        assert_eq!(
            custom.relay,
            RelayPolicy::Custom {
                urls: vec!["https://a.example".to_owned()],
                standby: vec!["https://b.example".to_owned()],
            }
        );
        assert_eq!(
            bmux_remote_transport::relay::name(&RemoteSettings::load(None).unwrap().relay),
            "auto"
        );
    }

    #[test]
    fn plain_http_relays_only_on_loopback_ip_literals() {
        for url in [
            "http://127.0.0.1:3340",
            "http://127.8.9.10",
            "http://[::1]:3340",
            "https://relay.example",
            "https://127.0.0.1:3340",
        ] {
            assert!(
                load(&format!(
                    "[remote.relay]\nmode = 'custom'\nurls = ['{url}']"
                ))
                .is_ok(),
                "rejected {url}"
            );
        }
        for url in [
            "http://localhost:3340",
            "http://relay.example",
            "http://10.0.0.1:3340",
            "http://192.168.1.2",
            "http://[::2]:3340",
            "http://0.0.0.0:3340",
            "ftp://127.0.0.1",
        ] {
            assert!(
                load(&format!(
                    "[remote.relay]\nmode = 'custom'\nurls = ['{url}']"
                ))
                .is_err(),
                "accepted {url}"
            );
        }
    }

    #[test]
    fn invalid_settings_fail_closed() {
        for text in [
            "[remote]\nauto_start = true",
            "[remote]\nauto_start = true\nallow_full_runtime_ingress = true\nbind_addr = '127.0.0.1:0'",
            "[remote]\nstartup_wait_ms = 0",
            "[remote]\nstartup_wait_ms = 60001",
            "[remote]\nstartup_wait_ms = -1",
            "[remote]\nunknown = true",
            "[remote.link_tuning]\ninterval_ms = 10",
            "[remote.link_tuning]\nplateau_intervals = 0",
            "[remote.link_tuning]\nplateau_intervals = 33",
            "[remote.link_tuning]\nplateau_band = 1.5",
            "[remote.link_tuning]\nthrottle_hold_ms = 0",
            "[remote.link_tuning]\nbogus = 1",
            "[remote.link_tuning]\nmin_improvement = 0.5",
            "[remote.link_tuning]\nreconnect_window_ms = 0",
            "[remote]\nexternal_addrs = ['0.0.0.0:1']",
            "[remote]\nexternal_addrs = ['192.0.2.1:0']",
            "[remote.relay]\nmode = 'bogus'",
            "[remote.relay]",
            "[remote.relay]\nmode = 'bmux'\nurls = ['https://relay.example']",
            "[remote.relay]\nmode = 'custom'\nurls = []",
            "[remote.relay]\nmode = 'disabled'\nurls = ['https://relay.example']",
            "[remote.relay]\nmode = 'auto'\nstandby = ['https://relay.example']",
            "[remote.relay]\nmode = 'custom'\nurls = ['https://a.example']\nstandby = ['https://a.example']",
        ] {
            assert!(load(text).is_err(), "accepted {text}");
        }
        for url in [
            "http://relay.example",
            "https://user:secret@relay.example",
            "https://relay.example/?token=secret",
            "https://relay.example/#secret",
            "https://relay.example/path",
        ] {
            assert!(
                load(&format!(
                    "[remote.relay]\nmode = 'custom'\nurls = ['{url}']"
                ))
                .is_err()
            );
        }
    }
}
