use std::path::Path;

use bmux_error::{Context, Result, ensure};

pub(in super::super) async fn connect(path: &Path) -> Result<switchy_async::net::UnixStream> {
    ensure!(path.is_absolute(), "observer socket path must be absolute");
    switchy_async::net::UnixStream::connect(path)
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
