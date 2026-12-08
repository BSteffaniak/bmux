//! The plugin's side of the QUIC transport (plug-rt's `rt::quic`): the host's listener, and bmux
//! streams over QUIC streams. Everything else is
//! [`bmux_remote_transport::transport`].
pub mod listener;

pub use bmux_remote_transport::transport::{
    FORWARD_ALPN, PAIR_ALPN, PathInfo, SESSION_ALPN, SESSION_V2_ALPN, close, config, delegation,
    describe_paths, endpoint_addr, manager, path_of, paths_of,
};

use bmux_error::Result;
use manager::{ConnectionManager, HostRoute};
use std::time::Duration;

/// One QUIC bidirectional stream as an `ErasedIpcStream`.
pub fn erased(
    send: bmux_plugin_sdk::rt::quic::SendStream,
    recv: bmux_plugin_sdk::rt::quic::RecvStream,
) -> bmux_ipc::transport::ErasedIpcStream {
    bmux_ipc::transport::ErasedIpcStream::new(Box::new(switchy_async::io::join(recv, send)))
}

/// One new bmux stream to `route`, plus the path in use.
pub async fn open_stream(
    manager: &ConnectionManager,
    route: &HostRoute,
    timeout: Duration,
) -> Result<(bmux_ipc::transport::ErasedIpcStream, &'static str)> {
    let (stream, path) = manager.open_stream(route, timeout).await?;
    Ok((
        bmux_ipc::transport::ErasedIpcStream::new(Box::new(stream)),
        path,
    ))
}
