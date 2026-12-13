//! Host IO and timers through plug-rt, bundled and as a real dylib, under
//! `TestHost`.

use std::time::Duration;

use bmux_plugin_sdk::author;
use bmux_plugin_test::{Mode, TestHost, both_modes};
use bmux_test_support::wait::HANG_GUARD;

const PLUGIN: &str = "example.io-probe";

async fn contract(mode: Mode) -> author::Result<()> {
    let host = TestHost::new(mode)
        .load(bmux_example_io_probe_plugin::plugin_crate())
        .await?;
    assert_eq!(host.command(PLUGIN, "tcp", &[]).await?, 0);
    assert_eq!(host.command(PLUGIN, "process", &[]).await?, 0);
    let path = std::env::temp_dir().join(format!("io-probe-{}.sock", std::process::id()));
    let path = path.to_string_lossy();
    assert_eq!(
        host.command(PLUGIN, "refused", &["--path", &path]).await?,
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

/// On the real clock, the probe's timers fire on their own.
async fn real_timers(mode: Mode) -> author::Result<()> {
    let host = TestHost::new(mode)
        .load(bmux_example_io_probe_plugin::plugin_crate())
        .await?;
    let slack = HANG_GUARD.as_millis().to_string();
    assert_eq!(
        host.command(PLUGIN, "timers", &["--delay", "5", "--slack", &slack])
            .await?,
        0
    );
    host.shutdown().await
}

/// On the test host's virtual clock, each of the probe's four timers (a
/// sleep, a timeout, an interval tick, a spawned task's sleep) waits until
/// the test moves the clock, and the plugin sees exactly the time moved: a
/// minute per timer, in no real time.
async fn virtual_timers(mode: Mode) -> author::Result<()> {
    const DELAY: Duration = Duration::from_secs(60);
    let host = TestHost::new(mode)
        .virtual_clock()
        .load(bmux_example_io_probe_plugin::plugin_crate())
        .await?;
    let run = host.command(PLUGIN, "timers", &["--delay", "60000", "--slack", "0"]);
    let drive = async {
        for _ in 0..4 {
            switchy_async::time::timeout(HANG_GUARD, host.wait_for_timers(1))
                .await
                .map_err(|_| author::Error::failed(format!("{mode:?}: no timer waits")))??;
            assert_eq!(host.advance_to_next_timer()?, DELAY, "{mode:?}");
        }
        Ok::<_, author::Error>(())
    };
    let (exit, driven) = switchy_async::join!(run, drive);
    driven?;
    assert_eq!(exit?, 0, "{mode:?}");
    assert_eq!(
        host.clock().map(bmux_plugin_test::VirtualClock::elapsed),
        Some(4 * DELAY)
    );
    host.shutdown().await
}

#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn timers_run_on_the_real_clock_bundled_and_as_a_dylib() {
    both_modes(real_timers).await.unwrap();
}

#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_test_hosts_virtual_clock_drives_timers_bundled_and_as_a_dylib() {
    both_modes(virtual_timers).await.unwrap();
}
