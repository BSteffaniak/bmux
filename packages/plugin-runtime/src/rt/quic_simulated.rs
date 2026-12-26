//! The endpoints `rt::quic` drives in a simulation: `switchy_p2p`'s, on the
//! run's network, of the machine the binding code runs on.
use super::quic_local::endpoint_config;
use super::quic_wire::{BindConfig, RelayMode};
use std::io;
use switchy_p2p::simulator::{DEFAULT_RELAY, SimEndpointConfig, relay_node};

pub(crate) use switchy_p2p::simulator::{
    SimConnection as Connection, SimEndpoint as Endpoint, SimIncoming as Incoming,
    SimRecvStream as RecvStream, SimSendStream as SendStream,
};

fn sim_config(config: &BindConfig) -> io::Result<SimEndpointConfig> {
    let nodes = |urls: &[String]| {
        urls.iter()
            .map(|url| {
                relay_node(url).map(ToOwned::to_owned).ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!("no simulated relay can have the URL {url:?}"),
                    )
                })
            })
            .collect::<io::Result<Vec<_>>>()
    };
    let public = || vec![DEFAULT_RELAY.to_owned()];
    let mut out = SimEndpointConfig::here(endpoint_config(config));
    match &config.relay {
        RelayMode::Default => out.relays = public(),
        RelayMode::Disabled => out.dials_relays = false,
        RelayMode::Custom { urls } => out.relays = nodes(urls)?,
        RelayMode::Fallback { urls } => {
            out.relays = public();
            out.fallback_relays = nodes(urls)?;
        }
    }
    if let Some(addr) = config.bind_addr {
        out = out.with_bind_addr(addr);
    }
    out.external_addrs.clone_from(&config.external_addrs);
    Ok(out)
}

/// Check `config` without binding.
pub(crate) fn check(config: &BindConfig) -> io::Result<()> {
    sim_config(config).map(|_| ())
}

#[allow(clippy::unused_async)] // The native backend's signature
pub(crate) async fn bind(config: &BindConfig) -> io::Result<Endpoint> {
    Ok(Endpoint::bind(sim_config(config)?)?)
}
