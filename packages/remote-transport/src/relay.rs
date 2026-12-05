//! Relay policy for Iroh endpoints.
use bmux_plugin_runtime::rt::quic::RelayMode;
use serde::Deserialize;

/// Which relays an endpoint may use. Direct paths are always tried first; a
/// relay carries traffic only until (or unless) a direct path works.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(tag = "mode", rename_all = "kebab-case", deny_unknown_fields)]
pub enum RelayPolicy {
    /// iroh's public relays and address lookup.
    #[default]
    Default,
    /// Direct paths only: no relays, no address lookup.
    Disabled,
    /// Only these relays, without address lookup.
    Custom { urls: Vec<String> },
}

impl RelayPolicy {
    /// The endpoint relay mode for this policy (relay URLs are checked when
    /// the endpoint binds).
    #[must_use]
    pub fn mode(&self) -> RelayMode {
        match self {
            Self::Default => RelayMode::Default,
            Self::Disabled => RelayMode::Disabled,
            Self::Custom { urls } => RelayMode::Custom { urls: urls.clone() },
        }
    }
}
