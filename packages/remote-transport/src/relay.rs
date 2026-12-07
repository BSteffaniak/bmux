//! Relay policy for Iroh endpoints.
use bmux_plugin_runtime::rt::quic::RelayMode;
use serde::Deserialize;

/// bmux's own relays (`infra/iroh-relay`): open to every endpoint, run by
/// the bmux project.
pub const BMUX_RELAYS: &[&str] = &["https://use1.relay.bmux.io"];

/// Which relays an endpoint may use. Direct paths are always tried first; a
/// relay carries traffic only until (or unless) a direct path works.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(tag = "mode", rename_all = "kebab-case", deny_unknown_fields)]
pub enum RelayPolicy {
    /// iroh's public relays and address lookup (run by n0), moving to
    /// bmux's relays ([`BMUX_RELAYS`]) when n0's fail: when the endpoint
    /// has had no relay for a while, or one refuses it.
    #[default]
    Auto,
    /// iroh's public relays and address lookup only (`default` before
    /// `auto` was).
    #[serde(alias = "default")]
    N0,
    /// bmux's relays only, without address lookup.
    Bmux,
    /// Direct paths only: no relays, no address lookup.
    Disabled,
    /// Only these relays, without address lookup.
    Custom { urls: Vec<String> },
}

impl RelayPolicy {
    /// The policy a name chooses: `auto`, `n0` (or `default`), `bmux` or
    /// `disabled` (or `none`); `None` for any other.
    #[must_use]
    pub fn named(name: &str) -> Option<Self> {
        match name {
            "auto" => Some(Self::Auto),
            "n0" | "default" => Some(Self::N0),
            "bmux" => Some(Self::Bmux),
            "disabled" | "none" => Some(Self::Disabled),
            _ => None,
        }
    }

    /// The policy's name, as configuration writes it.
    #[must_use]
    pub const fn name(&self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::N0 => "n0",
            Self::Bmux => "bmux",
            Self::Disabled => "disabled",
            Self::Custom { .. } => "custom",
        }
    }

    /// The relays this policy names outright (for a relay hint before the
    /// endpoint has a home relay): the custom ones, or bmux's.
    #[must_use]
    pub fn fixed_relays(&self) -> Vec<String> {
        match self {
            Self::Bmux => bmux_relays(),
            Self::Custom { urls } => urls.clone(),
            Self::Auto | Self::N0 | Self::Disabled => Vec::new(),
        }
    }

    /// The endpoint relay mode for this policy (relay URLs are checked when
    /// the endpoint binds).
    #[must_use]
    pub fn mode(&self) -> RelayMode {
        match self {
            Self::Auto => RelayMode::Fallback {
                urls: bmux_relays(),
            },
            Self::N0 => RelayMode::Default,
            Self::Bmux => RelayMode::Custom {
                urls: bmux_relays(),
            },
            Self::Disabled => RelayMode::Disabled,
            Self::Custom { urls } => RelayMode::Custom { urls: urls.clone() },
        }
    }
}

fn bmux_relays() -> Vec<String> {
    BMUX_RELAYS.iter().map(|&url| url.to_owned()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Deserialize)]
    struct Holder {
        relay: RelayPolicy,
    }

    fn parse(text: &str) -> RelayPolicy {
        serde_json::from_str::<Holder>(text).unwrap().relay
    }

    #[test]
    fn auto_prefers_n0_and_falls_back_to_bmux() {
        assert_eq!(RelayPolicy::default(), RelayPolicy::Auto);
        assert_eq!(
            RelayPolicy::Auto.mode(),
            RelayMode::Fallback {
                urls: vec!["https://use1.relay.bmux.io".to_owned()]
            }
        );
        assert_eq!(RelayPolicy::N0.mode(), RelayMode::Default);
        assert_eq!(
            RelayPolicy::Bmux.mode(),
            RelayMode::Custom {
                urls: vec!["https://use1.relay.bmux.io".to_owned()]
            }
        );
    }

    #[test]
    fn policies_parse_by_name_and_default_still_means_n0() {
        assert_eq!(parse(r#"{"relay":{"mode":"auto"}}"#), RelayPolicy::Auto);
        assert_eq!(parse(r#"{"relay":{"mode":"default"}}"#), RelayPolicy::N0);
        assert_eq!(parse(r#"{"relay":{"mode":"n0"}}"#), RelayPolicy::N0);
        assert_eq!(parse(r#"{"relay":{"mode":"bmux"}}"#), RelayPolicy::Bmux);
        assert_eq!(
            parse(r#"{"relay":{"mode":"custom","urls":["https://r.example"]}}"#),
            RelayPolicy::Custom {
                urls: vec!["https://r.example".to_owned()]
            }
        );
        for name in ["auto", "n0", "bmux", "disabled"] {
            assert_eq!(RelayPolicy::named(name).unwrap().name(), name);
        }
        assert_eq!(RelayPolicy::named("default"), Some(RelayPolicy::N0));
        assert_eq!(RelayPolicy::named("elsewhere"), None);
    }
}
