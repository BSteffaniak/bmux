//! Relay policy for Iroh endpoints.
use bmux_error::Result;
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
    /// Configure `builder` for this policy.
    ///
    /// # Errors
    ///
    /// Fails when a custom relay URL does not parse.
    pub fn apply(&self, builder: iroh::endpoint::Builder) -> Result<iroh::endpoint::Builder> {
        Ok(match self {
            Self::Default => builder,
            Self::Disabled => builder.clear_address_lookup().clear_relay_transports(),
            Self::Custom { urls } => {
                let urls = urls
                    .iter()
                    .map(|url| url.parse())
                    .collect::<Result<Vec<iroh::RelayUrl>, _>>()?;
                builder
                    .clear_address_lookup()
                    .relay_mode(iroh::RelayMode::Custom(iroh::RelayMap::from_iter(urls)))
            }
        })
    }
}
