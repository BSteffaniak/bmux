use bmux_error::{Context, Result};
use std::io::{Read as _, Write as _};

use super::{ConnectionContext, ConnectionPolicyScope, connect_with_context};

pub(super) async fn run_device_seal_broker(
    connection_context: ConnectionContext<'_>,
) -> Result<u8> {
    let read = switchy_async::task::spawn_blocking(|| {
        let mut input = Vec::new();
        switchy_process::stdin()
            .read_to_end(&mut input)
            .map(|_| input)
    });
    let input = read
        .await?
        .context("failed to read device-seal broker request from stdin")?;
    let mut client = connect_with_context(
        ConnectionPolicyScope::Normal,
        "bmux-device-seal-broker",
        connection_context,
    )
    .await?;
    let output = client.device_seal_broker(input).await?;
    let mut stdout = switchy_process::stdout();
    stdout
        .write_all(&output)
        .and_then(|()| stdout.flush())
        .context("failed to write device-seal broker response")?;
    Ok(0)
}
