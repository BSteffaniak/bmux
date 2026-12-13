//! The watcher's contract test, run in both packaging modes by `TestHost`.
//!
//! Bundled: the counter and watcher load in process; the test's clients call
//! the counter's registered providers directly. Dylib: both crates are
//! packaged as real dynamic libraries and every call crosses as checked
//! frames. The watcher's activation calls the counter and follows its change
//! events through the generated `subscribe_changed()` in both.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use bmux_example_counter_plugin_api::{counter_commands, counter_events, counter_state};
use bmux_example_watcher_plugin::declaration::commands::WatchArgs;
use bmux_example_watcher_plugin::declaration::provides::watcher_state;
use bmux_plugin_sdk::author::{self, Call, CommandArgs};
use bmux_plugin_test::{CallRecord, Mode, TestHost, both_modes};

/// Wait (bounded) until the watcher's subscription delivered `value`.
async fn observed(host: &TestHost, value: u64) -> author::Result<()> {
    let watcher = host.client::<watcher_state::v1::Client>();
    for _ in 0..200 {
        if watcher.observed().await? == value {
            return Ok(());
        }
        switchy_async::time::sleep(Duration::from_millis(25)).await;
    }
    Err(author::Error::failed(format!(
        "the watcher never observed {value} (last: {})",
        watcher.observed().await?
    )))
}

async fn contract(mode: Mode) -> author::Result<()> {
    let host = TestHost::new(mode)
        .load(bmux_example_counter_plugin::plugin_crate())
        .await?;
    // The counter declared `emits::<Changed>()`: its state channel exists
    // before anyone publishes, so the test can follow it too.
    let mut changes = host.subscribe::<counter_events::v1::Changed>()?;
    let host = host
        .load(bmux_example_watcher_plugin::plugin_crate())
        .await?;

    // The watcher's activation bumped by 2 and 3 through the host, then
    // streamed the counter up to 7.
    let state = host.client::<counter_state::v1::Client>();
    assert_eq!(state.get().await?, 7);
    // The activation's deadline read reached the host with its deadline, and
    // its other calls with none: deadlines cross the packaging boundary
    // intact (in process bundled, the native ABI as a dylib).
    let deadlines: Vec<_> = host
        .host_call_deadlines()
        .into_iter()
        .filter(|call| call.caller == "example.watcher" && call.interface.contains("counter-state"))
        .map(|call| call.timeout)
        .collect();
    assert!(
        deadlines.contains(&Some(bmux_example_watcher_plugin::PATIENT_READ)),
        "{mode:?}: {deadlines:?}"
    );
    assert!(deadlines.contains(&None), "{mode:?}: {deadlines:?}");
    observed(&host, 7).await?;
    let latest = loop {
        let change = changes.next().await.expect("counter channel stays open")?;
        if change.value == 7 {
            break change.value;
        }
    };
    assert_eq!(latest, 7);

    // A command body reaches the counter through the host as well.
    assert_eq!(
        host.command("example.watcher", "watch", &["--by", "4"])
            .await?,
        0
    );
    observed(&host, 11).await?;

    // The fast path (bundled direct handle) and the codec agree.
    let direct = host.client::<counter_commands::v1::Client>();
    let remote = host.remote::<counter_commands::v1::Client>();
    assert_eq!(direct.incr(1).await?, 12);
    assert_eq!(remote.incr(1).await?, 13);
    assert_eq!(host.remote::<counter_state::v1::Client>().get().await?, 13);
    observed(&host, 13).await?;

    // A plugin streams from another plugin through the host: the watcher's
    // command calls the counter's streaming `count` (as a dylib, through the
    // plug-rt streaming route) and checks the frames it received.
    assert_eq!(
        host.command("example.watcher", "tally", &["--to", "15"])
            .await?,
        0
    );
    observed(&host, 15).await?;
    assert_eq!(
        bmux_example_watcher_plugin::follow(&remote, 18).await?,
        vec![16, 17, 18]
    );
    // A stream past what one call could once emit (1024 frames) and past
    // the plug-rt consumer's window: the counter waits on the watcher's
    // credit (as a dylib, the plug-rt window) instead of failing.
    assert_eq!(
        host.command("example.watcher", "tally", &["--to", "3018"])
            .await?,
        0
    );
    assert_eq!(
        bmux_example_watcher_plugin::follow(&remote, 4518)
            .await?
            .len(),
        1500
    );

    // Provider failures reach consumers on either path.
    direct.incr(u64::MAX - 4518).await?;
    for client in [&direct, &remote] {
        let error = client.incr(1).await.unwrap_err();
        assert!(error.message.contains("counter overflow"), "{error:?}");
    }
    host.shutdown().await
}

#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn watcher_contract_holds_bundled_and_as_dylibs() {
    both_modes(contract).await.unwrap();
}

fn call(caller: &str, interface: &str, operation: &str) -> CallRecord {
    CallRecord {
        caller: caller.to_owned(),
        interface: interface.to_owned(),
        operation: operation.to_owned(),
        entered: true,
    }
}

/// A CLI-scoped async command body (`command(decl, free_fn)`) holds its
/// callback entry across its awaits: after suspending, its nested plugin
/// command and its service call both carry the entry (the test host refuses
/// a command body's call made outside it), are attributed to the watcher,
/// and the nested command runs as the entry's child, so a nested command
/// back into the watcher is refused as recursion.
async fn relay(mode: Mode) -> author::Result<()> {
    let host = TestHost::new(mode)
        .load(bmux_example_counter_plugin::plugin_crate())
        .await?
        .load(bmux_example_watcher_plugin::plugin_crate())
        .await?;
    let state = host.client::<counter_state::v1::Client>();
    let before = state.get().await?;
    let recorded = host.calls()?.len();
    assert_eq!(
        host.command(
            "example.watcher",
            "relay",
            &["--target", "example.counter", "--name", "bump", "--by", "2"],
        )
        .await?,
        0
    );
    // The nested `bump` added 1, the watcher's own call 2.
    assert_eq!(state.get().await?, before + 3);
    assert_eq!(
        host.calls()?[recorded..],
        [
            call("example.watcher", "cli-command/v1", "run_plugin"),
            // The nested command's own body holds its (child) entry too.
            call("example.counter", "counter-commands/v1", "incr"),
            call("example.watcher", "counter-commands/v1", "incr"),
        ]
    );

    // The nested command is a child of the relay's entry: entering the
    // watcher again on that call chain is refused, and the relay stops
    // before its counter call.
    let recorded = host.calls()?.len();
    let error = host
        .command(
            "example.watcher",
            "relay",
            &[
                "--target",
                "example.watcher",
                "--name",
                "watch",
                "--by",
                "5",
            ],
        )
        .await
        .expect_err("a nested command back into the watcher is recursion");
    // A dylib reports the refused native entry by status only.
    if mode == Mode::Bundled {
        assert!(
            error
                .message
                .contains("recursive callback dependency rejected"),
            "{error:?}"
        );
    }
    assert_eq!(
        host.calls()?[recorded..],
        [call("example.watcher", "cli-command/v1", "run_plugin")]
    );
    assert_eq!(state.get().await?, before + 3);
    host.shutdown().await
}

#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn command_bodies_hold_their_entry_across_awaits_in_both_modes() {
    both_modes(relay).await.unwrap();
}

/// A fake counter the test serves in place of the counter plugin.
#[derive(Default, Clone)]
struct FakeCounter(Arc<AtomicU64>);

impl counter_commands::v1::CounterCommands for FakeCounter {
    async fn incr(&self, _cx: &Call, by: u64) -> author::Result<u64> {
        Ok(self.0.fetch_add(by, Ordering::SeqCst) + by)
    }

    async fn count(
        &self,
        _cx: &Call,
        to: u64,
        events: bmux_plugin_sdk::typed_dispatch::TypedServiceEventSink<u64>,
        _cancellation: bmux_plugin_sdk::ServiceCancellation,
    ) -> author::Result<u64> {
        while self.0.load(Ordering::SeqCst) < to {
            events
                .emit(self.0.fetch_add(1, Ordering::SeqCst) + 1)
                .await?;
        }
        Ok(self.0.load(Ordering::SeqCst))
    }
}

impl counter_state::v1::CounterState for FakeCounter {
    async fn get(&self, _cx: &Call) -> author::Result<u64> {
        Ok(self.0.load(Ordering::SeqCst))
    }
}

/// The watcher against fake providers: its activation's calls reach the
/// fakes through the host in both modes; with no counter loaded there is no
/// change channel, which the watcher tolerates.
async fn against_fakes(mode: Mode) -> author::Result<()> {
    let fake = FakeCounter::default();
    let host = TestHost::new(mode)
        .fake::<dyn counter_commands::v1::CounterCommands, _>(fake.clone())?
        .fake::<dyn counter_state::v1::CounterState, _>(fake.clone())?
        .load(bmux_example_watcher_plugin::plugin_crate())
        .await?;
    // Activation: 2 + 3, then streamed up to 7.
    assert_eq!(fake.0.load(Ordering::SeqCst), 7);
    // The watcher streams from a fake served by the test, through the host.
    assert_eq!(
        host.command("example.watcher", "tally", &["--to", "8"])
            .await?,
        0
    );
    assert_eq!(fake.0.load(Ordering::SeqCst), 8);
    assert_eq!(
        host.client::<watcher_state::v1::Client>()
            .observed()
            .await?,
        0
    );
    host.shutdown().await
}

#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn watcher_runs_against_fake_providers_in_both_modes() {
    both_modes(against_fakes).await.unwrap();
}

#[test]
fn watcher_declares_only_what_it_requires() {
    let definition = bmux_example_watcher_plugin::plugin_definition();
    definition
        .validate()
        .expect("embedded manifest matches metadata");
    let manifest = definition.metadata.manifest_toml.as_deref().unwrap();
    assert!(manifest.contains("example.counter.write"));
    assert!(manifest.contains("example.counter.read"));
    assert!(manifest.contains("name = \"watch\""));
    let args = WatchArgs::parse(&["--by".to_owned(), "4".to_owned()]).unwrap();
    assert_eq!(args.by, Some(4));
}
