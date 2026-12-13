//! Plugin benchmarks: what crossing into a dynamic library costs.
//!
//! One plugin (`bmux_example_bench_plugin`) runs under `bmux_plugin_test`'s
//! `TestHost` twice: bundled (in process, from its `plugin_definition()`) and
//! as a real dynamic library the shared packager builds from the same crate,
//! in the same profile as this binary. Every case measures both on the same
//! host routes, one after the other in each iteration, so the `bundled_*` and
//! `dylib_*` metrics of a case differ only by the packaging mode:
//!
//! - `service-call`: typed service round trips (`echo`) through the host's
//!   checked route (`TestHost::remote`), plus the bundled direct handle
//!   (`TestHost::client`, no serialization) as `bundled_direct_*`;
//! - `command`: plugin command invocations (`noop`), each in its own callback
//!   entry;
//! - `event-publish`: ticks a plugin call publishes, from the call until the
//!   last one reaches a host bus subscriber;
//! - `service-stream`: a streaming service call's frames through the host's
//!   credit window to the caller's sink;
//! - `host-io-tcp`: bytes echoed through plug-rt TCP sockets the plugin opens
//!   (host IO streams; a dylib's reads and writes cross the plug-rt table);
//! - `timers`: how late `rt::time` sleeps wake, past their deadline;
//! - `lifecycle`: loading (instance creation and activation) and shutting
//!   down (deactivation and teardown) a fresh host's plugin.
//!
//! Each sample is the mean over a batch of operations, so the analysis's
//! medians and bootstrap intervals describe batches. Records are ordinary
//! [`RunRecord`]s: `bmux-bench report` and `bmux-bench compare` read them.
#![cfg(feature = "plugin")]

use crate::model::{
    BenchResult, CaseOutcome, CaseSpec, RunConfig, RunRecord, SCHEMA_VERSION, Sample, Status,
};
use bmux_example_bench_plugin::PLUGIN_ID;
use bmux_example_bench_plugin::declaration::provides::{bench_events, bench_service};
use bmux_plugin_sdk::ServiceCancellation;
use bmux_plugin_sdk::author::Subscription;
use bmux_plugin_sdk::typed_dispatch::TypedServiceEventSink;
use bmux_plugin_test::{Mode, TestHost};
use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use switchy_digest::Sha256;

/// Case ids are `plugin-v<ADAPTER_REVISION>/<case>` ([`CASE_PREFIX`]).
const ADAPTER_REVISION: u32 = 1;
pub use crate::model::PLUGIN_CASE_PREFIX as CASE_PREFIX;

const CALLS: u64 = 200;
const COMMANDS: u64 = 50;
const TICKS: u64 = 256;
// One streaming invocation may emit at most 1024 events and 1 MiB of payload
// of encoded payload (the loader's per-invocation budget): stay well inside both.
const STREAM_FRAMES: u64 = 256;
const STREAM_FRAME_BYTES: u32 = 1024;
const TCP_BYTES: u64 = 4 * 1024 * 1024;
const WAKEUPS: u64 = 20;
const WAKEUP_MICROS: u64 = 1000;

static NEXT_RUN: AtomicU64 = AtomicU64::new(0);

/// The plugin cases, in run order: (id, title, description).
const CASES: [(&str, &str, &str); 7] = [
    (
        "service-call",
        "Typed service round trip",
        "Sequential `echo(u64) -> u64` calls through the host's checked route in each mode, and through the bundled direct handle; ns per call.",
    ),
    (
        "command",
        "Plugin command invocation",
        "Sequential `noop` plugin commands, each in its own callback entry; ns per command.",
    ),
    (
        "event-publish",
        "Event bus publish to subscriber",
        "One call publishes 256 ticks; ns from the call until the last tick reaches a host bus subscriber, per tick.",
    ),
    (
        "service-stream",
        "Streaming service call throughput",
        "A streaming call of 256 frames of 1 KiB (one invocation may emit at most 1024 events and 1 MiB of encoded payload) through the host's credit window to the caller's sink; bytes per second.",
    ),
    (
        "host-io-tcp",
        "Host IO stream throughput",
        "4 MiB written and echoed back through plug-rt TCP sockets the plugin opens, timed by the plugin; bytes per second.",
    ),
    (
        "timers",
        "rt::time timer wakeups",
        "20 sequential 1 ms `rt::time` sleeps, timed by the plugin; ns each wakeup came after its deadline.",
    ),
    (
        "lifecycle",
        "Activation and deactivation",
        "A fresh host loads the plugin (instance creation and activation) and shuts it down (deactivation and teardown); ns each.",
    ),
];

/// Every plugin case, in run order.
#[must_use]
pub fn catalog() -> Vec<CaseSpec> {
    CASES
        .iter()
        .map(|(id, title, description)| CaseSpec {
            id: format!("{CASE_PREFIX}{id}"),
            revision: ADAPTER_REVISION,
            category: "plugin".into(),
            title: format!("Plugin: {title}"),
            description: (*description).into(),
            diagnostic: "Bundled and dylib differ only by packaging mode; both run under bmux_plugin_test's TestHost, not a server.".into(),
            suites: vec!["plugin".into()],
            requires_sync: false,
        })
        .collect()
}

/// One sample of one metric, before it is numbered.
struct Measured {
    metric: String,
    unit: &'static str,
    value: f64,
    elapsed: Duration,
    bytes: u64,
    operations: u64,
}

fn nanos(duration: Duration) -> u64 {
    u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX)
}

fn mode_name(mode: Mode) -> &'static str {
    match mode {
        Mode::Bundled => "bundled",
        Mode::Dylib => "dylib",
    }
}

fn per_operation(metric: String, elapsed: Duration, operations: u64) -> Measured {
    Measured {
        metric,
        unit: "ns",
        value: nanos(elapsed) as f64 / operations as f64,
        elapsed,
        bytes: 0,
        operations,
    }
}

fn throughput(metric: String, elapsed: Duration, bytes: u64) -> Measured {
    Measured {
        metric,
        unit: "bytes/s",
        value: bytes as f64 / elapsed.as_secs_f64().max(1e-9),
        elapsed,
        bytes,
        operations: 1,
    }
}

fn failed(what: &str, error: impl std::fmt::Display) -> String {
    format!("{what}: {error}")
}

/// A loaded host of one mode, with its bench client and tick subscription.
struct Loaded {
    mode: Mode,
    host: TestHost,
    remote: bench_service::v1::Client,
    ticks: Subscription<bench_events::v1::Tick>,
    next_tick: u64,
}

impl Loaded {
    async fn new(mode: Mode) -> BenchResult<Self> {
        let host = TestHost::new(mode)
            .load(bmux_example_bench_plugin::plugin_crate())
            .await
            .map_err(|error| failed(&format!("load the bench plugin ({mode:?})"), error))?;
        let ticks = host
            .subscribe::<bench_events::v1::Tick>()
            .map_err(|error| failed("subscribe to ticks", error))?;
        let remote = host.remote::<bench_service::v1::Client>();
        Ok(Self {
            mode,
            host,
            remote,
            ticks,
            next_tick: 0,
        })
    }

    fn metric(&self, name: &str) -> String {
        format!("{}_{name}", mode_name(self.mode))
    }

    async fn measure(&mut self, case: &str) -> BenchResult<Vec<Measured>> {
        match case {
            "service-call" => {
                let mut measured = vec![self.calls(&self.remote, "ns_per_call").await?];
                if self.mode == Mode::Bundled {
                    let direct = self.host.client::<bench_service::v1::Client>();
                    let mut direct = self.calls(&direct, "ns_per_call").await?;
                    direct.metric = "bundled_direct_ns_per_call".into();
                    measured.push(direct);
                }
                Ok(measured)
            }
            "command" => {
                let started = Instant::now();
                for _ in 0..COMMANDS {
                    let code = self
                        .host
                        .command(PLUGIN_ID, "noop", &[])
                        .await
                        .map_err(|error| failed("noop", error))?;
                    if code != 0 {
                        return Err(format!("noop exited {code}"));
                    }
                }
                Ok(vec![per_operation(
                    self.metric("ns_per_command"),
                    started.elapsed(),
                    COMMANDS,
                )])
            }
            "event-publish" => {
                let first = self.next_tick;
                self.next_tick += TICKS;
                let started = Instant::now();
                self.remote
                    .publish(first, TICKS)
                    .await
                    .map_err(|error| failed("publish", error))?;
                for seq in first..first + TICKS {
                    let tick = self
                        .ticks
                        .next()
                        .await
                        .ok_or("the tick subscription ended")?
                        .map_err(|error| failed("tick", error))?;
                    if tick.seq != seq {
                        return Err(format!("tick {} arrived for {seq}", tick.seq));
                    }
                }
                Ok(vec![per_operation(
                    self.metric("ns_per_event"),
                    started.elapsed(),
                    TICKS,
                )])
            }
            "service-stream" => {
                let received = Arc::new(AtomicU64::new(0));
                let sink = {
                    let received = Arc::clone(&received);
                    TypedServiceEventSink::new(move |frame: Vec<u8>| {
                        received.fetch_add(frame.len() as u64, Ordering::Relaxed);
                        Ok(())
                    })
                };
                let started = Instant::now();
                let sent = self
                    .remote
                    .stream(
                        STREAM_FRAMES,
                        STREAM_FRAME_BYTES,
                        sink,
                        ServiceCancellation::new(),
                    )
                    .await
                    .map_err(|error| failed("stream", error))?;
                let elapsed = started.elapsed();
                let received = received.load(Ordering::Relaxed);
                if sent != received {
                    return Err(format!("streamed {sent} bytes, received {received}"));
                }
                Ok(vec![throughput(
                    self.metric("bytes_per_second"),
                    elapsed,
                    received,
                )])
            }
            "host-io-tcp" => {
                let took = self
                    .remote
                    .tcp(TCP_BYTES)
                    .await
                    .map_err(|error| failed("tcp", error))?;
                Ok(vec![throughput(
                    self.metric("bytes_per_second"),
                    Duration::from_nanos(took.max(1)),
                    TCP_BYTES,
                )])
            }
            "timers" => {
                let took = self
                    .remote
                    .timers(WAKEUPS, WAKEUP_MICROS)
                    .await
                    .map_err(|error| failed("timers", error))?;
                let deadlines = WAKEUPS * WAKEUP_MICROS * 1000;
                // Timers never fire before their deadline: what is left is
                // how late they woke, and the time between the sleeps.
                let late = took
                    .checked_sub(deadlines)
                    .filter(|late| *late > 0)
                    .ok_or_else(|| format!("{WAKEUPS} sleeps took {took} ns, under {deadlines}"))?;
                Ok(vec![Measured {
                    metric: self.metric("wakeup_late_ns"),
                    unit: "ns",
                    value: late as f64 / WAKEUPS as f64,
                    elapsed: Duration::from_nanos(took),
                    bytes: 0,
                    operations: WAKEUPS,
                }])
            }
            other => Err(format!("unknown plugin case {other}")),
        }
    }

    async fn calls(&self, client: &bench_service::v1::Client, name: &str) -> BenchResult<Measured> {
        let started = Instant::now();
        for value in 0..CALLS {
            let echoed = client
                .echo(value)
                .await
                .map_err(|error| failed("echo", error))?;
            if echoed != value {
                return Err(format!("echo returned {echoed} for {value}"));
            }
        }
        Ok(per_operation(self.metric(name), started.elapsed(), CALLS))
    }

    async fn shutdown(self) -> BenchResult<()> {
        drop(self.ticks);
        self.host
            .shutdown()
            .await
            .map_err(|error| failed("shut the bench host down", error))
    }
}

/// Load and shut down a fresh host's plugin, timing each.
async fn lifecycle(mode: Mode) -> BenchResult<Vec<Measured>> {
    let host = TestHost::new(mode);
    let started = Instant::now();
    let host = host
        .load(bmux_example_bench_plugin::plugin_crate())
        .await
        .map_err(|error| failed("load", error))?;
    let activation = started.elapsed();
    let started = Instant::now();
    host.shutdown()
        .await
        .map_err(|error| failed("shutdown", error))?;
    let deactivation = started.elapsed();
    let name = mode_name(mode);
    Ok(vec![
        per_operation(format!("{name}_activation_ns"), activation, 1),
        per_operation(format!("{name}_deactivation_ns"), deactivation, 1),
    ])
}

/// Why a case stopped early.
struct Stop {
    status: Status,
    reason: String,
}

async fn bounded<T>(
    limit: Duration,
    what: &str,
    work: impl Future<Output = BenchResult<T>>,
) -> Result<T, Stop> {
    match switchy_async::time::timeout(limit, work).await {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(reason)) => Err(Stop {
            status: Status::Failed,
            reason,
        }),
        Err(_) => Err(Stop {
            status: Status::Partial,
            reason: format!("{what} exceeded max_case_ms ({limit:?}); interrupted sample omitted"),
        }),
    }
}

fn identity(case: &str) -> String {
    let mut hash = Sha256::new();
    hash.update(b"bmux-plugin-bench-v1\0");
    hash.update(case.as_bytes());
    hash.update(
        format!(
            "\0calls={CALLS}\0commands={COMMANDS}\0ticks={TICKS}\0stream={STREAM_FRAMES}x{STREAM_FRAME_BYTES}\0tcp={TCP_BYTES}\0wakeups={WAKEUPS}x{WAKEUP_MICROS}us"
        )
        .as_bytes(),
    );
    switchy_digest::hex(&hash.finalize())
}

async fn measure_case(
    spec: CaseSpec,
    config: &RunConfig,
    hosts: &mut [Loaded],
    cancelled: &AtomicBool,
) -> CaseOutcome {
    let case = spec.id.trim_start_matches(CASE_PREFIX).to_owned();
    let mut outcome = CaseOutcome {
        payload_hash: identity(&case),
        spec,
        status: Status::Complete,
        reason: None,
        samples: Vec::new(),
    };
    let limit = Duration::from_millis(config.max_case_ms);
    for iteration in 0..config.warmup + config.samples {
        if cancelled.load(Ordering::Relaxed) {
            outcome.status = Status::Cancelled;
            outcome.reason = Some("plugin benchmark cancelled".into());
            break;
        }
        // Both modes each iteration, alternating which goes first, so drift
        // over the run weighs on both alike.
        let mut measured = Vec::new();
        let order: Vec<usize> = if iteration % 2 == 0 {
            (0..hosts.len()).collect()
        } else {
            (0..hosts.len()).rev().collect()
        };
        let mut stop = None;
        for index in order {
            let result = if case == "lifecycle" {
                bounded(limit, &case, lifecycle(hosts[index].mode)).await
            } else {
                bounded(limit, &case, hosts[index].measure(&case)).await
            };
            match result {
                Ok(values) => measured.extend(values),
                Err(error) => {
                    stop = Some(error);
                    break;
                }
            }
        }
        if let Some(stop) = stop {
            outcome.status = stop.status;
            outcome.reason = Some(stop.reason);
            break;
        }
        if iteration >= config.warmup {
            let index = iteration - config.warmup;
            outcome
                .samples
                .extend(measured.into_iter().map(|measured| Sample {
                    case_id: outcome.spec.id.clone(),
                    index,
                    metric: measured.metric,
                    value: measured.value,
                    unit: measured.unit.into(),
                    elapsed_ns: nanos(measured.elapsed).max(1),
                    bytes: measured.bytes,
                    operations: measured.operations,
                    write_calls: 0,
                    missed_deadlines: 0,
                }));
        }
    }
    outcome
}

/// Select `cases` (ids with or without [`CASE_PREFIX`]; every case when
/// empty) from the catalog, in catalog order.
///
/// # Errors
/// An unknown or duplicate case.
pub fn select(cases: &[String]) -> BenchResult<Vec<CaseSpec>> {
    let catalog = catalog();
    let mut wanted = Vec::new();
    for case in cases {
        let id = if case.starts_with(CASE_PREFIX) {
            case.clone()
        } else {
            format!("{CASE_PREFIX}{case}")
        };
        if !catalog.iter().any(|spec| spec.id == id) {
            return Err(format!("unknown plugin case: {case}"));
        }
        if wanted.contains(&id) {
            return Err(format!("duplicate plugin case: {case}"));
        }
        wanted.push(id);
    }
    Ok(catalog
        .into_iter()
        .filter(|spec| wanted.is_empty() || wanted.contains(&spec.id))
        .collect())
}

async fn run_cases(
    selected: Vec<CaseSpec>,
    config: &RunConfig,
    cancelled: &AtomicBool,
) -> BenchResult<Vec<CaseOutcome>> {
    // Loading the dylib host first packages the plugin (a cargo build), once
    // per process, before anything is timed.
    let mut hosts = vec![
        Loaded::new(Mode::Bundled).await?,
        Loaded::new(Mode::Dylib).await?,
    ];
    let mut outcomes = Vec::with_capacity(selected.len());
    for spec in selected {
        outcomes.push(measure_case(spec, config, &mut hosts, cancelled).await);
    }
    for host in hosts {
        host.shutdown().await?;
    }
    Ok(outcomes)
}

/// Measure the selected plugin `cases` (every case when empty) bundled and as
/// a dylib, with `config`'s sampling (`samples`, `warmup`, and `max_case_ms`
/// bounding each mode's sample). Its suites, cases and terminal settings do
/// not apply.
///
/// The dylib is packaged by `scripts/package-plugin.py` of the bmux checkout
/// this crate was built from (python3 3.11+ and cargo), in the profile of the
/// running binary: benchmark release builds.
///
/// # Errors
/// Invalid configuration or cases, a runtime that cannot start, or a plugin
/// that cannot be loaded or shut down. Failures of one case are recorded in
/// its outcome instead.
pub fn run(
    config: RunConfig,
    cases: &[String],
    label: String,
    cancelled: &AtomicBool,
) -> BenchResult<RunRecord> {
    crate::config::validate(&config)?;
    if label.len() > 256 || label.chars().any(char::is_control) {
        return Err("label must be at most 256 bytes without control characters".into());
    }
    let selected = select(cases)?;
    let started_unix_ms = u64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|e| e.to_string())?
            .as_millis(),
    )
    .map_err(|e| e.to_string())?;
    let runtime = switchy_async::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("bmux-plugin-bench")
        .enable_all()
        .build()
        .map_err(|error| failed("start the benchmark runtime", error))?;
    let outcomes = runtime.block_on(run_cases(selected, &config, cancelled))?;
    let environment = BTreeMap::from([
        ("os".into(), std::env::consts::OS.into()),
        ("arch".into(), std::env::consts::ARCH.into()),
        ("backend".into(), "bmux-plugin-test-host-v1".into()),
        (
            "build".into(),
            if cfg!(debug_assertions) {
                "debug"
            } else {
                "release"
            }
            .into(),
        ),
        ("harness_source_sha256".into(), crate::SOURCE_SHA256.into()),
        ("harness_git_revision".into(), crate::GIT_REVISION.into()),
    ]);
    let capabilities = BTreeMap::from([
        ("backend".into(), "bmux_plugin_test::TestHost: the real scoped loader, one host event bus and a service router standing in for a server's".into()),
        ("modes".into(), "bundled: plugin_definition() in process; dylib: the same crate packaged with scripts/package-plugin.py (cargo rustc --crate-type cdylib) in this binary's profile".into()),
        ("ns_per_call".into(), "ns; lower better; mean over a batch of sequential calls".into()),
        ("bytes_per_second".into(), "bytes/s; higher better; one transfer".into()),
        ("wakeup_late_ns".into(), "ns; lower better; (plugin-timed sleeps - their deadlines) / sleeps".into()),
        ("activation_ns".into(), "ns; lower better; TestHost::load of a fresh host (the dylib's library stays loaded across hosts)".into()),
        ("deactivation_ns".into(), "ns; lower better; TestHost::shutdown".into()),
    ]);
    Ok(RunRecord {
        schema_version: SCHEMA_VERSION,
        run_id: format!(
            "plugin-{started_unix_ms}-{}-{}",
            std::process::id(),
            NEXT_RUN.fetch_add(1, Ordering::Relaxed)
        ),
        harness_version: env!("CARGO_PKG_VERSION").into(),
        label,
        started_unix_ms,
        status: crate::runner::overall(&outcomes),
        case_order: outcomes.iter().map(|o| o.spec.id.clone()).collect(),
        config,
        environment,
        capabilities,
        outcomes,
        warnings: vec![
            "Plugin cases run under TestHost, not a server; compare bundled with dylib within a run, and runs only with the same build profile.".into(),
            "Samples are batch means; the configuration's suites, cases, geometry, byte budget and probe settings do not apply.".into(),
        ],
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selection_accepts_short_and_full_ids_in_catalog_order() {
        let all = select(&[]).unwrap();
        assert_eq!(all.len(), CASES.len());
        assert!(all.iter().all(|spec| spec.id.starts_with(CASE_PREFIX)));
        let picked = select(&["timers".into(), "plugin-v1/command".into()]).unwrap();
        let ids: Vec<_> = picked.iter().map(|spec| spec.id.as_str()).collect();
        assert_eq!(ids, ["plugin-v1/command", "plugin-v1/timers"]);
        assert!(select(&["nope".into()]).is_err());
        assert!(select(&["timers".into(), "timers".into()]).is_err());
    }

    #[test]
    fn identities_are_distinct_sha256_hashes() {
        let a = identity("command");
        assert_eq!(a.len(), 64);
        assert_ne!(a, identity("timers"));
    }
}
