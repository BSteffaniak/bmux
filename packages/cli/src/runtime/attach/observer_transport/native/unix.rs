use std::path::Path;

use bmux_error::{Context, Result, ensure};

pub(in super::super) async fn connect(path: &Path) -> Result<switchy_async::net::UnixStream> {
    ensure!(
        switchy_fs::is_absolute(path),
        "observer socket path must be absolute"
    );
    let address = bmux_socket_path::address(path).context("address private observer socket")?;
    switchy_async::net::UnixStream::connect(address)
        .await
        .context("connect private observer socket")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[switchy_async::test]
    async fn relative_endpoint_is_rejected() {
        assert!(connect(Path::new("relative.sock")).await.is_err());
    }
}
