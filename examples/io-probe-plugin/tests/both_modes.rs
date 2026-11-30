//! Host IO through plug-rt, bundled and as a real dylib, under `TestHost`.

use bmux_plugin_sdk::author;
use bmux_plugin_test::{Mode, TestHost, both_modes};

async fn contract(mode: Mode) -> author::Result<()> {
    let host = TestHost::new(mode)
        .load(bmux_example_io_probe_plugin::plugin_crate())
        .await?;
    assert_eq!(host.command("example.io-probe", "tcp", &[]).await?, 0);
    assert_eq!(host.command("example.io-probe", "process", &[]).await?, 0);
    let path = std::env::temp_dir().join(format!("io-probe-{}.sock", std::process::id()));
    let path = path.to_string_lossy();
    assert_eq!(
        host.command("example.io-probe", "refused", &["--path", &path])
            .await?,
        0
    );
    assert!(
        !std::path::Path::new(&*path).exists(),
        "a refused bind creates nothing"
    );
    host.shutdown().await
}

#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn host_io_works_bundled_and_as_a_dylib() {
    both_modes(contract).await.unwrap();
}
