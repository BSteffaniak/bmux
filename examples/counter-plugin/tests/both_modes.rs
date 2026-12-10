//! The counter's contract, bundled and as a real dylib, under `TestHost`.

use bmux_example_counter_plugin_api::{counter_commands, counter_events, counter_state};
use std::sync::{Arc, Mutex};

use bmux_plugin_sdk::author::{self, Subscription};
use bmux_plugin_sdk::typed_dispatch::TypedServiceEventSink;
use bmux_plugin_sdk::{PluginError, ServiceCancellation};
use bmux_plugin_test::{Mode, TestHost, both_modes};

/// Follow the retained channel until it reports `value` (state channels
/// deliver the latest value, so intermediate ones may be skipped).
async fn until(
    changes: &mut Subscription<counter_events::v1::Changed>,
    value: u64,
) -> author::Result<()> {
    while let Some(change) = changes.next().await {
        if change?.value == value {
            return Ok(());
        }
    }
    Err(author::Error::failed(format!(
        "the channel ended before {value}"
    )))
}

async fn contract(mode: Mode) -> author::Result<()> {
    let host = TestHost::new(mode)
        .load(bmux_example_counter_plugin::plugin_crate())
        .await?;
    let mut changes = host.subscribe::<counter_events::v1::Changed>()?;
    let commands = host.client::<counter_commands::v1::Client>();
    let state = host.client::<counter_state::v1::Client>();

    assert_eq!(commands.incr(4).await?, 4);
    until(&mut changes, 4).await?;

    // `bump` reaches the counter through the host, like any consumer.
    assert_eq!(
        host.command("example.counter", "bump", &["--by", "3"])
            .await?,
        0
    );
    assert_eq!(state.get().await?, 7);
    until(&mut changes, 7).await?;
    assert!(
        host.command("example.counter", "bump", &["--nope", "1"])
            .await
            .is_err()
    );

    // A streaming operation: every new value arrives as an event frame of
    // the call, in order, before the final value. `client` is the bundled
    // direct handle (or the codec as a dylib); `remote` always crosses the
    // host's streaming route as checked frames.
    let remote = host.remote::<counter_commands::v1::Client>();
    assert_eq!(stream(&commands, 10).await?, ((8..=10).collect(), 10));
    assert_eq!(stream(&remote, 13).await?, ((11..=13).collect(), 13));
    // Nothing to count: no frames, just the final value.
    assert_eq!(stream(&remote, 5).await?, (vec![], 13));
    until(&mut changes, 13).await?;

    // A consumer that refuses a frame fails the call; it never succeeds.
    // The provider's instance survives it, bundled and as a dylib: the
    // stream ends for that consumer only.
    for client in [&commands, &remote] {
        client
            .count(
                100,
                TypedServiceEventSink::new(|_: u64| {
                    Err(PluginError::ServiceProtocol {
                        details: "consumer refused".into(),
                    })
                }),
                ServiceCancellation::new(),
            )
            .await
            .expect_err("a refused frame fails the call");
    }
    let after = state.get().await?;
    assert!(
        after < 100,
        "the refused stream stopped the provider: {after}"
    );

    // A failed increment leaves the counter (and its channel) unchanged.
    let error = commands.incr(u64::MAX).await.unwrap_err();
    assert!(error.message.contains("counter overflow"), "{error:?}");
    assert_eq!(state.get().await?, after);

    // The same instance keeps serving after the refusals: plain calls, a
    // command through the host, and a stream every frame of which arrives.
    assert_eq!(commands.incr(1).await?, after + 1);
    until(&mut changes, after + 1).await?;
    assert_eq!(
        stream(&remote, after + 3).await?,
        ((after + 2..=after + 3).collect(), after + 3)
    );
    assert_eq!(state.get().await?, after + 3);
    host.shutdown().await
}

/// Stream the counter up to `to`: the frames received and the final value.
async fn stream(client: &counter_commands::v1::Client, to: u64) -> author::Result<(Vec<u64>, u64)> {
    let frames = Arc::new(Mutex::new(Vec::new()));
    let sink = {
        let frames = Arc::clone(&frames);
        TypedServiceEventSink::new(move |value: u64| {
            frames.lock().unwrap().push(value);
            Ok(())
        })
    };
    let last = client.count(to, sink, ServiceCancellation::new()).await?;
    let frames = std::mem::take(&mut *frames.lock().unwrap());
    Ok((frames, last))
}

#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn counter_contract_holds_bundled_and_as_a_dylib() {
    both_modes(contract).await.unwrap();
}
