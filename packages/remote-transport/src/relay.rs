//! bmux's relays, under `switchy_connect`'s relay policy.
//!
//! [`switchy_connect::relays`] chooses the relays; bmux's own are
//! [`BMUX_RELAYS`], homed as `bmux`, and configuration's `mode = "bmux"`
//! chooses them alone ([`RelayPolicy::Own`]).
use bmux_plugin_runtime::rt::quic::RelayMode;
use serde::Deserialize as _;

use switchy_connect::relays::{CUSTOM_HOME, DIRECT_HOME, N0_HOME, OWN_HOME, STANDBY_HOME};
pub use switchy_connect::relays::{HomeRelays, RelayHome, RelayPolicy, Relays};

/// bmux's own relays (`infra/iroh-relay`): open to every endpoint, run by
/// the bmux project.
pub const BMUX_RELAYS: &[&str] = &["https://use1.relay.bmux.io"];

/// The name of the home on bmux's relays, and of [`RelayPolicy::Own`] in
/// configuration.
pub const BMUX: &str = "bmux";

/// `policy` with bmux's own relays ([`BMUX_RELAYS`], homed as `bmux`).
///
/// Under `auto`, n0's relays and address lookup, then bmux's relays on an
/// endpoint of their own; a single endpoint takes bmux's relays as
/// fallback relays instead (see [`Relays`]).
#[must_use]
pub fn relays(policy: &RelayPolicy) -> Relays {
    Relays::new(policy.clone())
        .own(BMUX_RELAYS.iter().copied())
        .own_name(BMUX)
}

/// The policy a name chooses: `auto`, `n0` (or `default`), `bmux` or
/// `disabled` (or `none`); `None` for any other.
#[must_use]
pub fn named(name: &str) -> Option<RelayPolicy> {
    match name {
        BMUX => Some(RelayPolicy::Own),
        name => RelayPolicy::named(name),
    }
}

/// The policy's name, as bmux's configuration writes it (`bmux` for its
/// own relays).
#[must_use]
pub const fn name(policy: &RelayPolicy) -> &'static str {
    match policy {
        RelayPolicy::Own => BMUX,
        policy => policy.name(),
    }
}

/// A relay policy from configuration, where `mode = "bmux"` names bmux's
/// own relays (`#[serde(deserialize_with = "...")]`).
///
/// # Errors
///
/// What the policy's own deserialization refuses.
pub fn deserialize<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<RelayPolicy, D::Error> {
    let mut value = serde_json::Value::deserialize(deserializer)?;
    if let Some(mode) = value.get_mut("mode")
        && mode.as_str() == Some(BMUX)
    {
        *mode = serde_json::Value::from("own");
    }
    RelayPolicy::deserialize(value).map_err(serde::de::Error::custom)
}

/// The relays of `home`'s endpoint (relay URLs are checked when it binds).
/// Its address lookup is the one its relays imply, as every home of a
/// bmux policy's is.
#[must_use]
pub fn mode(home: &RelayHome) -> RelayMode {
    match &home.relays {
        HomeRelays::N0 { fallback, .. } if fallback.is_empty() => RelayMode::Default,
        HomeRelays::N0 { fallback, .. } => RelayMode::Fallback {
            urls: fallback.clone(),
        },
        HomeRelays::Listed(urls) => RelayMode::Custom { urls: urls.clone() },
        HomeRelays::Disabled => RelayMode::Disabled,
    }
}

/// `home`'s name for the reports and tasks that keep it: `n0`, `bmux`,
/// `custom`, `standby` or `direct` (every home of a bmux policy is one).
#[must_use]
pub fn home_name(home: &RelayHome) -> &'static str {
    [
        N0_HOME,
        BMUX,
        CUSTOM_HOME,
        STANDBY_HOME,
        DIRECT_HOME,
        OWN_HOME,
    ]
    .into_iter()
    .find(|name| *name == home.name)
    .unwrap_or(OWN_HOME)
}

/// The relays of a single endpoint under `policy` (one not bound per
/// home): [`Relays::single_home`]'s.
#[must_use]
pub fn endpoint_mode(policy: &RelayPolicy) -> RelayMode {
    mode(&relays(policy).single_home())
}

/// The relays a single endpoint under `policy` names outright (for a relay
/// hint before it has a home relay): the custom ones, or bmux's.
#[must_use]
pub fn fixed_relays(policy: &RelayPolicy) -> Vec<String> {
    relays(policy).single_home().urls().to_vec()
}

/// Whether a relay hint a peer supplied may be dialed.
///
/// Hints come from pairing links and saved hosts' or cluster members'
/// relays. Allowed is an `https` URL, or `http` to a loopback host (a local
/// relay), with no credentials, query or fragment. Callers drop a hint that
/// is not, and dial the host's addresses and its address lookup instead.
#[must_use]
pub fn relay_hint_allowed(hint: &str) -> bool {
    let Ok(url) = hint.parse::<bmux_plugin_runtime::rt::quic::RelayUrl>() else {
        return false;
    };
    let Some(host) = url.host_str() else {
        return false;
    };
    let loopback = host.eq_ignore_ascii_case("localhost")
        || host
            .trim_start_matches('[')
            .trim_end_matches(']')
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback());
    let scheme = match url.scheme() {
        "https" => true,
        "http" => loopback,
        _ => false,
    };
    scheme
        && url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none()
        && url.fragment().is_none()
}

/// `hint` when [`relay_hint_allowed`], else `None` (logged at debug).
#[must_use]
pub fn allowed_relay_hint(hint: Option<String>) -> Option<String> {
    hint.filter(|hint| {
        let allowed = relay_hint_allowed(hint);
        if !allowed {
            switchy_log::debug!(hint = %hint.escape_debug(), "remote.relay_hint.dropped");
        }
        allowed
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relay_hints_are_https_or_loopback_http_without_extras() {
        for allowed in [
            "https://use1.relay.bmux.io",
            "https://relay.example:8443/",
            "http://127.0.0.1:3340",
            "http://localhost:3340/",
            "http://[::1]:3340",
        ] {
            assert!(relay_hint_allowed(allowed), "{allowed}");
        }
        for refused in [
            "http://relay.example",
            "http://192.168.1.10:3340",
            "https://user:pass@relay.example",
            "https://relay.example/?x=1",
            "https://relay.example/#frag",
            "ftp://relay.example",
            "file:///etc/passwd",
            "not a url",
            "",
        ] {
            assert!(!relay_hint_allowed(refused), "{refused}");
        }
        assert_eq!(allowed_relay_hint(Some("http://evil.example".into())), None);
    }

    #[derive(serde::Deserialize)]
    struct Holder {
        #[serde(deserialize_with = "deserialize")]
        relay: RelayPolicy,
    }

    fn parse(text: &str) -> RelayPolicy {
        serde_json::from_str::<Holder>(text).unwrap().relay
    }

    /// Everything a policy decides that bmux shows or logs (status and
    /// doctor's mode name, the homes and their backend names in link
    /// reports, endpoint relay modes and relay hints), one block per policy.
    fn snapshot() -> String {
        use std::fmt::Write as _;
        let policies = [
            RelayPolicy::Auto,
            RelayPolicy::N0,
            RelayPolicy::Own,
            RelayPolicy::Disabled,
            RelayPolicy::Custom {
                urls: vec!["https://a.example".to_owned()],
                standby: Vec::new(),
            },
            RelayPolicy::Custom {
                urls: vec!["https://a.example".to_owned()],
                standby: vec!["https://b.example".to_owned()],
            },
        ];
        let mut out = String::new();
        for policy in &policies {
            writeln!(out, "{}", name(policy)).unwrap();
            writeln!(out, "  mode {:?}", endpoint_mode(policy)).unwrap();
            writeln!(out, "  fixed {:?}", fixed_relays(policy)).unwrap();
            let relays = relays(policy);
            for home in relays.relay_homes() {
                writeln!(
                    out,
                    "  home {} {:?} hints {:?}",
                    home.name,
                    mode(&home),
                    home.urls()
                )
                .unwrap();
            }
            let homes = relays.homes();
            for home in &homes {
                writeln!(
                    out,
                    "  connect {} {:?} {:?}",
                    home.name,
                    home.relays,
                    homes.hints(&home.name)
                )
                .unwrap();
            }
        }
        for name_ in [
            "auto",
            "n0",
            "default",
            "bmux",
            "disabled",
            "none",
            "custom",
            "elsewhere",
        ] {
            writeln!(out, "named {name_} {:?}", named(name_).as_ref().map(name)).unwrap();
        }
        out
    }

    #[test]
    fn what_each_policy_decides_is_pinned() {
        assert_eq!(snapshot(), PINNED, "{}", snapshot());
    }

    const PINNED: &str = r#"auto
  mode Fallback { urls: ["https://use1.relay.bmux.io"] }
  fixed []
  home n0 Default hints []
  home bmux Custom { urls: ["https://use1.relay.bmux.io"] } hints ["https://use1.relay.bmux.io"]
  connect n0 [] Except(["https://use1.relay.bmux.io"])
  connect bmux ["https://use1.relay.bmux.io"] Only(["https://use1.relay.bmux.io"])
n0
  mode Default
  fixed []
  home n0 Default hints []
  connect n0 [] Except([])
bmux
  mode Custom { urls: ["https://use1.relay.bmux.io"] }
  fixed ["https://use1.relay.bmux.io"]
  home bmux Custom { urls: ["https://use1.relay.bmux.io"] } hints ["https://use1.relay.bmux.io"]
  connect bmux ["https://use1.relay.bmux.io"] Only(["https://use1.relay.bmux.io"])
disabled
  mode Disabled
  fixed []
  home direct Disabled hints []
  connect direct [] Except([])
custom
  mode Custom { urls: ["https://a.example"] }
  fixed ["https://a.example"]
  home custom Custom { urls: ["https://a.example"] } hints ["https://a.example"]
  connect custom ["https://a.example"] Only(["https://a.example"])
custom
  mode Custom { urls: ["https://a.example"] }
  fixed ["https://a.example"]
  home custom Custom { urls: ["https://a.example"] } hints ["https://a.example"]
  home standby Custom { urls: ["https://b.example"] } hints ["https://b.example"]
  connect custom ["https://a.example"] Only(["https://a.example"])
  connect standby ["https://b.example"] Only(["https://b.example"])
named auto Some("auto")
named n0 Some("n0")
named default Some("n0")
named bmux Some("bmux")
named disabled Some("disabled")
named none Some("disabled")
named custom None
named elsewhere None
"#;

    #[test]
    fn policies_parse_by_name_and_bmux_means_bmuxs_relays() {
        assert_eq!(parse(r#"{"relay":{"mode":"auto"}}"#), RelayPolicy::Auto);
        assert_eq!(parse(r#"{"relay":{"mode":"default"}}"#), RelayPolicy::N0);
        assert_eq!(parse(r#"{"relay":{"mode":"n0"}}"#), RelayPolicy::N0);
        assert_eq!(parse(r#"{"relay":{"mode":"bmux"}}"#), RelayPolicy::Own);
        assert_eq!(
            parse(r#"{"relay":{"mode":"disabled"}}"#),
            RelayPolicy::Disabled
        );
        assert_eq!(
            parse(
                r#"{"relay":{"mode":"custom","urls":["https://a.example"],"standby":["https://b.example"]}}"#
            ),
            RelayPolicy::Custom {
                urls: vec!["https://a.example".to_owned()],
                standby: vec!["https://b.example".to_owned()],
            }
        );
        assert!(serde_json::from_str::<Holder>(r#"{"relay":{"mode":"bmux","urls":[]}}"#).is_err());
        assert_eq!(named("own"), Some(RelayPolicy::Own));
    }
}
