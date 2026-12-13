//! The bench workloads do what the benchmarks measure, bundled and as a real
//! dylib, under `TestHost`.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use bmux_example_bench_plugin::PLUGIN_ID;
use bmux_example_bench_plugin::declaration::provides::{bench_events, bench_service};
use bmux_plugin_sdk::ServiceCancellation;
use bmux_plugin_sdk::author;
use bmux_plugin_sdk::typed_dispatch::TypedServiceEventSink;
use bmux_plugin_test::{Mode, TestHost, both_modes};

async fn contract(mode: Mode) -> author::Result<()> {
    let host = TestHost::new(mode)
        .load(bmux_example_bench_plugin::plugin_crate())
        .await?;
    let service = host.remote::<bench_service::v1::Client>();
    assert_eq!(service.echo(7).await?, 7);
    assert_eq!(host.command(PLUGIN_ID, "noop", &[]).await?, 0);

    let received = Arc::new(AtomicU64::new(0));
    let sink = {
        let received = Arc::clone(&received);
        TypedServiceEventSink::new(move |frame: Vec<u8>| {
            received.fetch_add(frame.len() as u64, Ordering::Relaxed);
            Ok(())
        })
    };
    let sent = service
        .stream(8, 100, sink, ServiceCancellation::new())
        .await?;
    assert_eq!(sent, 800);
    assert_eq!(received.load(Ordering::Relaxed), 800);

    let mut ticks = host.subscribe::<bench_events::v1::Tick>()?;
    assert_eq!(service.publish(10, 3).await?, 12);
    for seq in 10..13 {
        let tick = ticks
            .next()
            .await
            .ok_or_else(|| author::Error::failed("the tick channel ended"))??;
        assert_eq!(tick.seq, seq);
    }

    assert!(service.tcp(200_000).await? > 0);
    assert!(service.timers(2, 100).await? >= 200_000);
    assert!(
        service
            .stream(
                1,
                2 << 20,
                TypedServiceEventSink::new(|_: Vec<u8>| Ok(())),
                ServiceCancellation::new()
            )
            .await
            .is_err()
    );
    host.shutdown().await
}

#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn bench_workloads_run_bundled_and_as_a_dylib() {
    both_modes(contract).await.unwrap();
}
