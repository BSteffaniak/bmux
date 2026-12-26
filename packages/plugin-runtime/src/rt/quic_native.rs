//! The endpoints `rt::quic` drives in a build: `switchy_p2p`'s iroh backend.
use super::quic_local::endpoint_config;
use super::quic_wire::{BindConfig, RelayMode};
use std::io;
use switchy_p2p::iroh::{IrohConfig, RelayMode as P2pRelayMode};

pub(crate) use switchy_p2p::iroh::{
    IrohConnection as Connection, IrohEndpoint as Endpoint, IrohIncoming as Incoming,
    IrohRecvStream as RecvStream, IrohSendStream as SendStream,
};

fn iroh_config(config: &BindConfig) -> IrohConfig {
    let mut out = IrohConfig::new(endpoint_config(config)).with_relay(match &config.relay {
        RelayMode::Default => P2pRelayMode::Default,
        RelayMode::Disabled => P2pRelayMode::Disabled,
        RelayMode::Custom { urls } => P2pRelayMode::Custom { urls: urls.clone() },
        RelayMode::Fallback { urls } => P2pRelayMode::Fallback { urls: urls.clone() },
    });
    if let Some(addr) = config.bind_addr {
        out = out.with_bind_addr(addr);
    }
    out.external_addrs.clone_from(&config.external_addrs);
    out
}

/// Check `config` without binding.
pub(crate) fn check(config: &BindConfig) -> io::Result<()> {
    iroh_config(config).check()
}

pub(crate) async fn bind(config: &BindConfig) -> io::Result<Endpoint> {
    // Boxed: binding is iroh's largest future (about 10 KiB), and every
    // caller up to a connection would otherwise carry it inline.
    Box::pin(Endpoint::bind(&iroh_config(config))).await
}
