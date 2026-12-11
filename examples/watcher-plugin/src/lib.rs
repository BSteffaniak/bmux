//! Reference consumer for the plugin author API.
//!
//! The watcher reaches the counter only through `declaration::requires`,
//! which re-exports exactly the interfaces its BPDL world requires, and
//! declares those requirements in [`Plugin::declare`]: a call to an
//! undeclared dependency does not compile, and a `require` the world does not
//! state is rejected when the definition is built.
#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]

/// Bindings and manifest generated from `bpdl/watcher.bpdl`.
pub mod declaration {
    bmux_plugin_schema_macros::schema! {
        source: "bpdl/watcher.bpdl",
        manifest: true,
        imports: {
            counter: {
                schema: ::bmux_example_counter_plugin_api::export_schema,
                crate_path: ::bmux_example_counter_plugin_api,
            },
        },
    }
}

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use bmux_plugin_sdk::author::{self, Activation, Call, Declarations, Plugin};
use bmux_plugin_sdk::{PluginCommandError, PluginHostServices, TypedDispatchClient};
use declaration::commands::{RELAY, RelayArgs, TALLY, TallyArgs, WATCH, WatchArgs};
use declaration::provides::watcher_state;
use declaration::requires::{counter_commands, counter_events, counter_state};

/// Bump the counter by `by` and read it back through the generated clients.
///
/// Works over any transport: a bundled direct client or the host's codec.
///
/// # Errors
/// Returns the counter's failure or a transport failure.
pub async fn watch<T: TypedDispatchClient + Clone + Sync>(
    commands: &counter_commands::v1::Client<T>,
    state: &counter_state::v1::Client<T>,
    by: u64,
) -> author::Result<(u64, u64)> {
    let bumped = commands.incr(by).await?;
    let read = state.get().await?;
    Ok((bumped, read))
}

/// The generated clients over the host's services: a typed dispatch
/// transport in both packaging modes; inside a dylib, calls run as host
/// tasks awaited with real wakers.
fn clients(
    host: &PluginHostServices,
) -> (
    counter_commands::v1::Client<PluginHostServices>,
    counter_state::v1::Client<PluginHostServices>,
) {
    (
        counter_commands::v1::Client::remote(host.clone()),
        counter_state::v1::Client::remote(host.clone()),
    )
}

/// Subscribe to the counter's retained changes and record each one from a
/// task the activation owns: the host cancels it and releases the
/// subscription when the activation ends, in both packaging modes.
async fn observe_changes(cx: &Activation, observed: Arc<AtomicU64>) -> author::Result<()> {
    let mut changes = cx
        .events::<counter_events::v1::Client>()?
        .subscribe_changed()
        .await?;
    cx.spawn("observe-changes", async move {
        while let Some(change) = changes.next().await {
            match change {
                Ok(change) => {
                    observed.store(change.value, Ordering::SeqCst);
                    eprintln!("watcher: observed {}", change.value);
                }
                Err(error) => eprintln!("watcher: unreadable change: {}", error.message),
            }
        }
    })
}

/// The deadline of the watcher's activation read of the counter, longer than
/// a host's default wait for a nested call.
pub const PATIENT_READ: std::time::Duration = std::time::Duration::from_secs(60);

/// The watcher plugin.
#[derive(Default)]
pub struct Watcher {
    observed: Arc<AtomicU64>,
}

impl watcher_state::v1::WatcherState for Watcher {
    async fn observed(&self, _cx: &Call) -> author::Result<u64> {
        Ok(self.observed.load(Ordering::SeqCst))
    }
}

async fn watch_command(cx: &Call, args: WatchArgs) -> author::Result<()> {
    let host = cx
        .host()
        .ok_or_else(|| PluginCommandError::unavailable("watch needs host services"))?;
    let (commands, state) = clients(host);
    let (bumped, read) = watch(&commands, &state, args.by.unwrap_or(1)).await?;
    println!("watcher: bumped to {bumped}, read back {read}");
    Ok(())
}

/// Stream the counter up to `to` and check the frames: consecutive values
/// from the starting point, all delivered before the final value.
///
/// # Errors
/// The call failed, or the frames are not what the counter streamed.
pub async fn follow<T: TypedDispatchClient + Clone + Sync>(
    commands: &counter_commands::v1::Client<T>,
    to: u64,
) -> author::Result<Vec<u64>> {
    let frames = Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink = {
        let frames = Arc::clone(&frames);
        bmux_plugin_sdk::typed_dispatch::TypedServiceEventSink::new(move |value: u64| {
            frames
                .lock()
                .map_err(|_| bmux_plugin_sdk::PluginError::ServiceProtocol {
                    details: "frames poisoned".into(),
                })?
                .push(value);
            Ok(())
        })
    };
    let last = commands
        .count(to, sink, bmux_plugin_sdk::ServiceCancellation::new())
        .await?;
    let frames = std::mem::take(
        &mut *frames
            .lock()
            .map_err(|_| author::Error::failed("frames poisoned"))?,
    );
    let consecutive = frames.windows(2).all(|pair| pair[1] == pair[0] + 1);
    if !consecutive || frames.last().is_some_and(|value| *value != last) || last < to {
        return Err(author::Error::failed(format!(
            "streamed {frames:?} then {last} (to {to})"
        )));
    }
    Ok(frames)
}

async fn tally_command(cx: &Call, args: TallyArgs) -> author::Result<()> {
    let host = cx
        .host()
        .ok_or_else(|| PluginCommandError::unavailable("tally needs host services"))?;
    let (commands, _) = clients(host);
    let frames = follow(&commands, args.to).await?;
    println!(
        "watcher: followed {} streamed values to {}",
        frames.len(),
        args.to
    );
    Ok(())
}

/// A CLI-scoped async body that suspends, then runs another plugin's command
/// as a nested plugin command and calls the counter: the body holds this
/// command's callback entry throughout, so both calls carry it (the nested
/// command runs as its child).
async fn relay_command(cx: &Call, args: RelayArgs) -> author::Result<()> {
    let host = cx
        .host()
        .ok_or_else(|| PluginCommandError::unavailable("relay needs host services"))?;
    bmux_plugin_sdk::rt::time::sleep(std::time::Duration::from_millis(1)).await;
    let nested = bmux_plugin_sdk::cli_bridge::cli_command::v1::Client::remote(host.clone())
        .run_plugin(
            bmux_plugin_sdk::CORE_CLI_BRIDGE_PROTOCOL_V1,
            args.target.clone(),
            args.name.clone(),
            Vec::new(),
        )
        .await?;
    if let Some(error) = nested.error {
        return Err(PluginCommandError::new(nested.exit_code, error));
    }
    let (commands, _) = clients(host);
    let bumped = commands.incr(args.by).await?;
    println!(
        "watcher: ran {} {} (exit {}), then bumped to {bumped}",
        args.target, args.name, nested.exit_code
    );
    Ok(())
}

impl Plugin for Watcher {
    fn declare(d: &mut Declarations<Self>) {
        d.provide::<dyn watcher_state::v1::WatcherState>()
            .require::<counter_commands::v1::Client>()
            .require::<counter_state::v1::Client>()
            .subscribe::<counter_events::v1::Client>()
            .command(WATCH, watch_command)
            .command(TALLY, tally_command)
            .command(RELAY, relay_command);
    }

    /// Follow the counter's changes for the activation's lifetime, then
    /// exercise it on the provider: two increments, then a stream.
    async fn activate(&self, cx: &mut Activation) -> author::Result<()> {
        if let Err(error) = observe_changes(cx, self.observed.clone()).await {
            // The activation host may not provide an event bus.
            eprintln!("watcher: not observing changes: {}", error.message);
        }
        let (commands, state) = clients(&cx.host()?);
        for by in [2, 3] {
            match watch(&commands, &state, by).await {
                Ok((bumped, read)) => {
                    eprintln!("watcher: activation bumped to {bumped}, read back {read}");
                    // A log record reaches the host's logger in either
                    // packaging mode, filtered by the host's directives.
                    switchy_log::info!(bumped, by, "watcher.activation.bumped");
                    switchy_log::trace!(bumped, "watcher.activation.traced");
                    // So do the `log` and `tracing` records (and spans) of
                    // a library the plugin links.
                    bmux_example_traced_library::traced_work(bumped);
                }
                Err(error) => eprintln!("watcher: activation call failed: {}", error.message),
            }
        }
        // A call can carry its own deadline: the host holds it (and the calls
        // it makes) that long, in either packaging mode.
        let patient = counter_state::v1::Client::remote(cx.host()?.with_call_timeout(PATIENT_READ));
        match patient.get().await {
            Ok(value) => eprintln!("watcher: activation read {value} with a deadline"),
            Err(error) => eprintln!("watcher: deadline read failed: {}", error.message),
        }
        // Then stream from it: the counter's `count` sends every new value
        // as an event frame of the call before the final one.
        match follow(&commands, 7).await {
            Ok(frames) => eprintln!(
                "watcher: activation followed {} streamed values to 7",
                frames.len()
            ),
            Err(error) => eprintln!("watcher: activation stream failed: {}", error.message),
        }
        Ok(())
    }
}

bmux_plugin_sdk::plugin!(Watcher);
