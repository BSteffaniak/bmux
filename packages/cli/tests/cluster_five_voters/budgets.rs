//! Measures the budgets of `docs/federation/adr-0008-reliability-and-performance-budgets.md` on
//! real servers, links and terminals, and says of each whether it is met.
//!
//! A budget this harness cannot measure is reported as such, with the reason: never as met.
use super::nodes::{Cluster, Door, Node, block_on, command, connect, mutate, read};
use super::panes::{ECHO, Pane, Panes};
use crate::harness::Term;
use crate::support::HANG_GUARD;
use bmux_cluster_plugin_api::cluster_types::{
    ControlCommandRequest, ControlServiceError, PaneAvailability, WorkspaceId,
};
use serial_test::serial;
use std::fmt::Write as _;
use std::time::{Duration, Instant};

const NODES: u8 = 3;
/// How long processors, links and stores are watched.
const WATCHED: Duration = Duration::from_secs(30);
/// How long to look for something that has a budget of a few seconds.
const GIVE_UP: Duration = Duration::from_secs(30);
/// How long a client waits for one answer before it asks again.
const PATIENCE: Duration = Duration::from_secs(5);

const fn ms(milliseconds: u64) -> Duration {
    Duration::from_millis(milliseconds)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Verdict {
    Pass,
    Fail,
    NotMeasured,
}

/// What was measured, against what.
#[derive(Default)]
struct Report(Vec<(String, String, String, Verdict)>);

impl Report {
    fn row(&mut self, budget: &str, limit: &str, measured: String, met: bool) {
        let verdict = if met { Verdict::Pass } else { Verdict::Fail };
        println!("{verdict:?}: {budget}: {measured} (limit: {limit})");
        self.0
            .push((budget.into(), limit.into(), measured, verdict));
    }

    fn unmeasured(&mut self, budget: &str, reason: &str) {
        self.0.push((
            budget.into(),
            "see ADR-0008".into(),
            reason.into(),
            Verdict::NotMeasured,
        ));
    }

    /// `samples` against a limit for each of some percentiles.
    fn percentiles(
        &mut self,
        budget: &str,
        mut samples: Vec<Duration>,
        limits: &[(usize, Duration)],
    ) {
        samples.sort_unstable();
        let at = |percent| percentile(&samples, percent);
        let limit = limits
            .iter()
            .map(|(percent, limit)| format!("p{percent} <= {}", show(*limit)))
            .collect::<Vec<_>>()
            .join(", ");
        let measured = if samples.is_empty() {
            "no sample".to_owned()
        } else {
            format!(
                "p50 {}, p95 {}, p99 {}, most {} of {}",
                show(at(50)),
                show(at(95)),
                show(at(99)),
                show(at(100)),
                samples.len()
            )
        };
        let met =
            !samples.is_empty() && limits.iter().all(|(percent, limit)| at(*percent) <= *limit);
        self.row(budget, &limit, measured, met);
    }

    fn table(&self) -> String {
        let mut table = "| Budget | Limit | Measured | Verdict |\n|---|---|---|---|\n".to_owned();
        for (budget, limit, measured, verdict) in &self.0 {
            let verdict = match verdict {
                Verdict::Pass => "PASS",
                Verdict::Fail => "**FAIL**",
                Verdict::NotMeasured => "NOT MEASURED",
            };
            let _ = writeln!(table, "| {budget} | {limit} | {measured} | {verdict} |");
        }
        table
    }
}

/// The smallest of the sorted `samples` that `percent` of them do not exceed.
fn percentile(samples: &[Duration], percent: usize) -> Duration {
    let rank = (samples.len() * percent).div_ceil(100).max(1);
    samples.get(rank - 1).copied().unwrap_or_default()
}

fn show(duration: Duration) -> String {
    let milliseconds = duration.as_secs_f64() * 1e3;
    if milliseconds < 1_000.0 {
        format!("{milliseconds:.1} ms")
    } else {
        format!("{:.2} s", milliseconds / 1e3)
    }
}

/// Links as one of the ADR's reference environments has them, and its limits.
struct Environment {
    name: &'static str,
    one_way: Duration,
    loss_per_million: u32,
    failover: [(usize, Duration); 2],
    worker_returns: Duration,
    input: &'static [(usize, Duration)],
    output: &'static [(usize, Duration)],
    resize: Duration,
    control: Duration,
    attach: Duration,
    repair: Duration,
}

const LAN: Environment = Environment {
    name: "LAN",
    one_way: ms(1),
    loss_per_million: 0,
    failover: [(95, ms(2_000)), (99, ms(5_000))],
    worker_returns: ms(5_000),
    input: &[(50, ms(5)), (95, ms(15)), (99, ms(30))],
    output: &[(50, ms(10)), (95, ms(30)), (99, ms(75))],
    resize: ms(100),
    control: ms(100),
    attach: ms(750),
    repair: ms(500),
};

const WAN: Environment = Environment {
    name: "WAN",
    one_way: ms(25),
    loss_per_million: 1_000,
    failover: [(95, ms(5_000)), (99, ms(10_000))],
    worker_returns: ms(15_000),
    // One way there, one avoidable round trip more, and 10 ms of processing.
    input: &[(95, ms(25 + 50 + 10))],
    output: &[],
    resize: ms(300),
    control: ms(500),
    attach: ms(2_000),
    repair: ms(2_000),
};

/// How often to repeat what takes seconds, and what takes milliseconds.
struct Repeat {
    failures: usize,
    quick: usize,
    attaches: usize,
}

fn repeat() -> Repeat {
    let failures = super::number("BMUX_BUDGET_FAILURES").unwrap_or(20);
    let quick = super::number("BMUX_BUDGET_SAMPLES").unwrap_or(300);
    Repeat {
        failures: usize::try_from(failures).expect("a small number"),
        quick: usize::try_from(quick).expect("a small number"),
        attaches: usize::try_from(quick / 10).expect("a small number").max(5),
    }
}

/// Renames a workspace through `door` until a node acknowledges it; `None` after [`GIVE_UP`].
fn acknowledged(door: &Door, workspace: switchy_uuid::Uuid) -> Option<Duration> {
    let began = Instant::now();
    block_on(async {
        while began.elapsed() < GIVE_UP {
            let attempt = async {
                let mut client = connect(door, PATIENCE).await.ok()?;
                let state = read(&mut client, true).await.ok()?.ok()?;
                let record = state
                    .workspaces
                    .iter()
                    .find(|record| record.workspace_id.value == workspace)?;
                let rename = ControlCommandRequest::RenameWorkspace {
                    workspace_id: record.workspace_id.clone(),
                    expected_revision: record.revision,
                    name: Some(format!("at-{}", record.revision)),
                };
                mutate(&mut client, command(switchy_uuid::Uuid::new_v4(), rename))
                    .await
                    .ok()?
                    .ok()
            };
            if switchy_async::time::timeout(GIVE_UP, attempt)
                .await
                .is_ok_and(|done| done.is_some())
            {
                return Some(began.elapsed());
            }
            switchy_async::time::sleep(ms(20)).await;
        }
        None
    })
}

fn resumed(door: &Door) -> Option<Duration> {
    let began = Instant::now();
    block_on(async {
        while began.elapsed() < GIVE_UP {
            if let Ok(mut client) = connect(door, PATIENCE).await
                && matches!(read(&mut client, true).await, Ok(Ok(_)))
            {
                return Some(began.elapsed());
            }
            switchy_async::time::sleep(ms(20)).await;
        }
        None
    })
}

/// The cluster of one environment.
struct Bench<'a> {
    cluster: Cluster,
    environment: &'a Environment,
    /// For each node, a workspace with one pane on it.
    panes: Vec<Panes>,
    /// A workspace without panes, to write to.
    register: switchy_uuid::Uuid,
    report: &'a mut Report,
}

impl Bench<'_> {
    /// The workspace whose pane runs on `node`.
    fn on(&self, node: usize) -> Panes {
        let id = &self.cluster.nodes[node].id;
        let on = self.panes.iter().find(|panes| panes.on[0].node == *id);
        on.expect("a pane on each node").clone()
    }

    fn named(&self, budget: &str) -> String {
        format!("{}: {budget}", self.environment.name)
    }

    /// Kills the leader, again and again: how long until its successor accepts a write, and until
    /// a client that was connected to it reads through another node.
    fn leader_failures(&mut self, times: usize) {
        let (mut writes, mut reads) = (Vec::new(), Vec::new());
        let workspace = self.register;
        for _ in 0..times {
            let leader = self.cluster.await_leader();
            self.cluster.nodes[leader].kill();
            let other = self.cluster.running().next().expect("a survivor").door();
            std::thread::scope(|scope| {
                let write = scope.spawn(|| acknowledged(&other, workspace));
                let read = scope.spawn(|| resumed(&other));
                writes.push(write.join().expect("write").unwrap_or(GIVE_UP));
                reads.push(read.join().expect("read").unwrap_or(GIVE_UP));
            });
            self.cluster.nodes[leader].restart();
            self.settle(leader);
            let _ = self.cluster.converge();
        }
        let limits = self.environment.failover;
        let name = self.named("leader lost: a write is accepted again");
        self.report.percentiles(&name, writes, &limits);
        let name = self.named("ingress lost: a client resumes at another");
        self.report.percentiles(&name, reads, &limits);
    }

    /// The links of a node that started, which its faults file keeps.
    fn settle(&self, node: usize) {
        self.cluster.nodes[node].faults.link(
            u32::try_from(self.environment.one_way.as_micros()).expect("a short link"),
            self.environment.loss_per_million,
        );
    }

    /// Only a node that is not killed keeps its processes: the panes of the others must be the
    /// same after every failure of a leader.
    fn restarts(&mut self) {
        let leader = self.cluster.await_leader();
        let workers = (0..self.cluster.nodes.len())
            .filter(|node| *node != leader)
            .map(|node| self.on(node).on[0].clone())
            .collect::<Vec<_>>();
        let before = workers.iter().map(Pane::process).collect::<Vec<_>>();
        self.cluster.nodes[leader].kill();
        let _ = self.cluster.await_leader();
        std::thread::sleep(Duration::from_secs(5));
        let after = workers.iter().map(Pane::process).collect::<Vec<_>>();
        self.cluster.nodes[leader].restart();
        let _ = self.cluster.converge();
        let name = self.named("healthy worker processes restarted when the leader is lost");
        let restarted = before.iter().zip(&after).filter(|(a, b)| a != b).count();
        let measured = format!("{restarted} of {}", workers.len());
        let met = restarted == 0 && before.iter().all(Option::is_some);
        self.report.row(&name, "0", measured, met);
    }

    /// Cuts a worker off, watches what the others say of its pane, and lets it return.
    fn worker_loss(&mut self) {
        let leader = self.cluster.await_leader();
        let worker = (0..self.cluster.nodes.len())
            .find(|node| *node != leader)
            .expect("a follower");
        let others = (0..self.cluster.nodes.len())
            .filter(|node| *node != worker)
            .collect::<Vec<_>>();
        let panes = self.on(worker);
        let pane = panes.on[0].clone();
        let process = pane.process();
        let door = self.cluster.nodes[leader].door();
        self.cluster.cut(&[worker], &others);
        self.cluster.cut(&others, &[worker]);
        let began = Instant::now();
        let (mut suspect, mut unavailable) = (None, None);
        while began.elapsed() < ms(20_000) && unavailable.is_none() {
            match availability(&door, &pane) {
                Some(PaneAvailability::Suspect) => {
                    suspect.get_or_insert_with(|| began.elapsed());
                }
                Some(PaneAvailability::Unavailable) => {
                    unavailable.get_or_insert_with(|| began.elapsed());
                }
                _ => {}
            }
            std::thread::sleep(ms(50));
        }
        self.cluster.heal();
        for node in 0..self.cluster.nodes.len() {
            self.settle(node);
        }
        let began = Instant::now();
        let mut attach = panes.attach(&self.cluster.nodes[leader]);
        let returned = pane.answers(&mut attach, GIVE_UP).then(|| began.elapsed());
        for (what, limit, seen) in [
            (
                "a lost worker's pane is suspect",
                ms(4_000),
                suspect.or(unavailable),
            ),
            (
                "a lost worker's pane is unavailable",
                ms(8_000),
                unavailable,
            ),
            (
                "a worker that returns can be used again",
                self.environment.worker_returns,
                returned,
            ),
        ] {
            let name = self.named(what);
            let measured = seen.map_or_else(|| "not seen".to_owned(), show);
            let met = seen.is_some_and(|seen| seen <= limit);
            self.report
                .row(&name, &format!("<= {}", show(limit)), measured, met);
        }
        let name = self.named("replacements launched for a lost worker's pane");
        let met = process.is_some() && process == pane.process();
        let measured = if met { "0" } else { "its process changed" };
        self.report.row(&name, "0", measured.into(), met);
    }

    /// Takes the quorum away: a write must be refused in time, and typing must end with the lease.
    fn quorum_loss(&mut self) {
        let alone = self.cluster.await_leader();
        let others = (0..self.cluster.nodes.len())
            .filter(|node| *node != alone)
            .collect::<Vec<_>>();
        let door = self.cluster.nodes[alone].door();
        let panes = self.on(alone);
        let pane = panes.on[0].clone();
        let mut attach = panes.attach(&self.cluster.nodes[alone]);
        assert!(pane.answers(&mut attach, HANG_GUARD), "the pane answers");
        self.cluster.cut(&[alone], &others);
        self.cluster.cut(&others, &[alone]);
        let began = Instant::now();
        let workspace = self.register;
        let (typed, refusal) = std::thread::scope(|scope| {
            let refusal = scope.spawn(move || refused(&door, workspace));
            let mut last = Duration::ZERO;
            while began.elapsed() < ms(12_000) {
                let sent = began.elapsed();
                if pane.answers(&mut attach, ms(300)) {
                    last = sent;
                }
            }
            (last, refusal.join().expect("refusal"))
        });
        self.cluster.heal();
        for node in 0..self.cluster.nodes.len() {
            self.settle(node);
        }
        let _ = self.cluster.converge();
        let name = self.named("no quorum: a write is refused");
        let (measured, met) = match refusal {
            Ok(took) => (show(took), took <= ms(6_000)),
            Err(wrong) => (wrong, false),
        };
        self.report
            .row(&name, "<= 5 s of lease + 1 s", measured, met);
        let name = self.named("no quorum: the last input a pane accepted");
        self.report
            .row(&name, "<= 5 s of lease", show(typed), typed <= ms(5_000));
    }

    /// Types numbers at a pane on another node, through `bmux attach` on a terminal.
    fn typing(&mut self, samples: usize) {
        let ingress = self.cluster.await_leader();
        let panes = self.on((ingress + 1) % self.cluster.nodes.len());
        let pane = panes.on[0].clone();
        let mut attach = panes.attach(&self.cluster.nodes[ingress]);
        assert!(pane.answers(&mut attach, HANG_GUARD), "the pane answers");
        let (mut inputs, mut outputs) = (Vec::new(), Vec::new());
        for _ in 0..samples {
            let (input, output) = answered(pane.round_trip(&mut attach, HANG_GUARD));
            inputs.push(input);
            outputs.push(output);
            std::thread::sleep(ms(20));
        }
        let name = self.named("input, from the keyboard to the pane's program");
        self.report
            .percentiles(&name, inputs, self.environment.input);
        if self.environment.output.is_empty() {
            outputs.sort_unstable();
            println!(
                "{}: output has no limit: p50 {}, p95 {}",
                self.environment.name,
                show(percentile(&outputs, 50)),
                show(percentile(&outputs, 95))
            );
        } else {
            let name = self.named("output, from the pane's program to the screen");
            self.report
                .percentiles(&name, outputs, self.environment.output);
        }
        let mut resizes = Vec::new();
        for turn in 0..samples / 5 {
            let columns = if turn % 2 == 0 { 90 } else { 100 };
            let took = pane.resized(&mut attach, columns, HANG_GUARD);
            resizes.push(took.unwrap_or(HANG_GUARD));
        }
        let name = self.named("a resize reaches the pane's program");
        self.report
            .percentiles(&name, resizes, &[(95, self.environment.resize)]);
    }

    fn control(&mut self, samples: usize) {
        let leader = self.cluster.await_leader();
        let took = renames(&self.cluster.nodes[leader].door(), self.register, samples);
        let name = self.named("a control action on the leader");
        self.report
            .percentiles(&name, took, &[(95, self.environment.control)]);
    }

    /// Attaches to a workspace of 24 panes, all of which must be seen.
    fn attaches(&mut self, samples: usize) {
        let ingress = self.cluster.await_leader();
        let node = &self.cluster.nodes[ingress];
        let panes = Panes::place(node, "many", &self.cluster.ids(), 24, ECHO);
        let (mut firsts, mut alls) = (Vec::new(), Vec::new());
        for _ in 0..samples {
            let began = Instant::now();
            let mut attach = panes.attach(node);
            let mut first = None;
            let all = loop {
                let shown = attach.text().matches("ready").count();
                if shown > 0 {
                    first.get_or_insert_with(|| began.elapsed());
                }
                if shown >= panes.on.len() {
                    break Some(began.elapsed());
                }
                if began.elapsed() > GIVE_UP {
                    break None;
                }
                attach.pump(ms(5));
            };
            firsts.push(first.unwrap_or(GIVE_UP));
            alls.push(all.unwrap_or(GIVE_UP));
        }
        let name = self.named("attach to 24 panes, from starting bmux to the first pane's text");
        self.report
            .percentiles(&name, firsts, &[(95, self.environment.attach)]);
        // Attaching anew repairs every pane from a snapshot, none waiting for another.
        let name = self.named("snapshots of all 24 panes, from starting bmux");
        let limit = self.environment.attach + self.environment.repair;
        self.report.percentiles(&name, alls, &[(95, limit)]);
    }

    /// What the cluster does when nobody uses it.
    fn idle(&mut self) {
        let _ = self.cluster.converge();
        let (cpu, bytes, _) = self.usage(WATCHED);
        let name = self.named("idle: CPU of each node");
        self.report.row(
            &name,
            "<= 2% of a core",
            format!("{:.2}%", cpu * 100.0),
            cpu <= 0.02,
        );
        let name = self.named("idle: traffic each node sends, with encryption and keepalive");
        self.report.row(
            &name,
            "<= 10 KiB/s",
            format!("{:.1} KiB/s", bytes / 1024.0),
            bytes <= 10.0 * 1024.0,
        );
    }

    /// What the cluster does with 24 panes that print.
    fn load(&mut self) {
        let ingress = self.cluster.await_leader();
        // Ten times a second, a tenth of 10 KiB in lines as wide as a pane is, until it was watched.
        let noise = "line=$(printf '%063d' 7); while ((SECONDS < 90)); do for i in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16; do echo \"$line\"; done; sleep 0.1; done; sleep infinity";
        let panes = Panes::place(
            &self.cluster.nodes[ingress],
            "noise",
            &self.cluster.ids(),
            24,
            noise,
        );
        let mut attach = panes.attach(&self.cluster.nodes[ingress]);
        attach.wait_text("0007", HANG_GUARD);
        let before = self.cluster.converge().revision;
        let watching = std::sync::atomic::AtomicBool::new(true);
        let (cpu, _, stores) = std::thread::scope(|scope| {
            scope.spawn(|| {
                while watching.load(std::sync::atomic::Ordering::SeqCst) {
                    attach.pump(ms(20));
                }
            });
            let usage = self.usage(WATCHED);
            watching.store(false, std::sync::atomic::Ordering::SeqCst);
            usage
        });
        let name = self.named("24 panes of 10 KiB/s: CPU of the busiest node, all told");
        self.report.row(
            &name,
            "<= 1 core",
            format!("{:.0}%", cpu * 100.0),
            cpu <= 1.0,
        );
        let commits = self.cluster.converge().revision - before;
        let name = self.named("24 panes of 10 KiB/s: consensus writes and store growth");
        self.report.row(
            &name,
            "0",
            format!("{commits} writes, {stores} bytes"),
            commits == 0 && stores == 0,
        );
    }

    /// Over `time`: the most CPU (cores) and the most sent bytes a second of any node, and how
    /// much all their stores grew.
    fn usage(&self, time: Duration) -> (f64, f64, i64) {
        let sample = || {
            self.cluster
                .running()
                .map(|node| (cpu(node), node.faults.sent_bytes(), store_bytes(node)))
                .collect::<Vec<_>>()
        };
        let before = sample();
        std::thread::sleep(time);
        let after = sample();
        let mut most = (0.0_f64, 0.0_f64, 0);
        for (before, after) in before.iter().zip(&after) {
            let sent = u32::try_from(after.1 - before.1).expect("less than 4 GiB");
            most.0 = most.0.max((after.0 - before.0) / time.as_secs_f64());
            most.1 = most.1.max(f64::from(sent) / time.as_secs_f64());
            most.2 += after.2 - before.2;
        }
        most
    }

    /// Many writes leave the store bounded, and none makes typing wait.
    fn compaction(&mut self) {
        // The log is compacted after every 128 writes: this sees several snapshots.
        const WRITES: usize = 512;
        let ingress = self.cluster.await_leader();
        let door = self.cluster.nodes[ingress].door();
        let largest = || {
            let _ = self.cluster.converge();
            self.cluster.running().map(store_bytes).max().unwrap_or(0)
        };
        renames(&door, self.register, WRITES);
        let early = largest();
        let panes = self.on((ingress + 1) % self.cluster.nodes.len());
        let pane = panes.on[0].clone();
        let mut attach = panes.attach(&self.cluster.nodes[ingress]);
        assert!(pane.answers(&mut attach, HANG_GUARD), "the pane answers");
        let mut typed = |more: &dyn Fn(usize) -> bool| {
            let mut samples = Vec::new();
            while more(samples.len()) {
                let (input, output) = answered(pane.round_trip(&mut attach, HANG_GUARD));
                samples.push((input + output).min(HANG_GUARD));
            }
            samples.sort_unstable();
            percentile(&samples, 99)
        };
        let still = typed(&|samples| samples < 500);
        let busy = std::thread::scope(|scope| {
            let writes = scope.spawn(|| renames(&door, self.register, WRITES));
            typed(&|_| !writes.is_finished())
        });
        let more = busy.saturating_sub(still);
        let name =
            self.named("p99 of typing while the log is written and compacted, over when not");
        let measured = format!("{} over {}", show(more), show(still));
        let late = largest();
        self.report.row(&name, "<= 50 ms", measured, more <= ms(50));
        println!(
            "{}: the largest store has {early} bytes after {WRITES} writes, {late} after as many more",
            self.environment.name
        );
    }
}

/// What was typed and never answered took all the time there was, both ways: which way it was
/// lost, nobody knows.
fn answered(round_trip: Option<(Duration, Duration)>) -> (Duration, Duration) {
    round_trip.unwrap_or((HANG_GUARD, HANG_GUARD))
}

/// How long each of `samples` writes to `workspace` took at the leader behind `door`.
fn renames(door: &Door, workspace: switchy_uuid::Uuid, samples: usize) -> Vec<Duration> {
    let workspace = WorkspaceId { value: workspace };
    block_on(async {
        let mut client = connect(door, HANG_GUARD).await.expect("connect");
        let state = read(&mut client, true)
            .await
            .expect("ask")
            .expect("the state");
        let mut revision = state
            .workspaces
            .iter()
            .find(|record| record.workspace_id == workspace)
            .expect("the workspace")
            .revision;
        let mut took = Vec::new();
        for _ in 0..samples {
            let rename = ControlCommandRequest::RenameWorkspace {
                workspace_id: workspace.clone(),
                expected_revision: revision,
                name: Some(format!("at-{revision}")),
            };
            let began = Instant::now();
            let done = mutate(&mut client, command(switchy_uuid::Uuid::new_v4(), rename)).await;
            took.push(began.elapsed());
            revision = done.expect("ask").expect("renamed").control_revision;
        }
        took
    })
}

fn availability(door: &Door, pane: &Pane) -> Option<PaneAvailability> {
    block_on(async {
        let mut client = connect(door, ms(2_000)).await.ok()?;
        let state = read(&mut client, false).await.ok()?.ok()?;
        let record = state
            .panes
            .into_iter()
            .find(|record| record.pane_id == pane.id)?;
        Some(record.availability)
    })
}

/// How long the node behind `door`, alone, takes to refuse a write.
///
/// # Errors
/// It did not refuse it, or failed in another way, which does not say that nothing was written.
fn refused(door: &Door, workspace: switchy_uuid::Uuid) -> Result<Duration, String> {
    let rename = ControlCommandRequest::RenameWorkspace {
        workspace_id: WorkspaceId { value: workspace },
        expected_revision: 0,
        name: None,
    };
    // A refusal of the revision itself takes a quorum too.
    let began = Instant::now();
    let answer = block_on(async {
        let mut client = connect(door, HANG_GUARD).await?;
        let sent = command(switchy_uuid::Uuid::new_v4(), rename);
        switchy_async::time::timeout(ms(60_000), mutate(&mut client, sent))
            .await
            .map_err(|_| "no answer in 60 s".to_owned())?
    });
    match answer {
        Ok(Ok(_) | Err(ControlServiceError::Rejected { .. })) => {
            Err("the write was decided".into())
        }
        Ok(Err(
            ControlServiceError::QuorumUnavailable { .. } | ControlServiceError::NotLeader { .. },
        )) => Ok(began.elapsed()),
        Ok(Err(other)) => Err(format!("not refused: {other:?}")),
        Err(error) => Err(format!("not refused: {error}")),
    }
}

/// The processor time of the server of `node`, in seconds.
fn cpu(node: &Node) -> f64 {
    let pid = node.host.env.server_pid().expect("a running server");
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).expect("the server's times");
    let fields = stat.rsplit(')').next().expect("fields after the name");
    let ticks = fields
        .split_whitespace()
        .skip(11)
        .take(2)
        .map(|field| field.parse::<u32>().expect("ticks"))
        .sum::<u32>();
    // SAFETY: reads a constant of the system.
    let a_second = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    f64::from(ticks) / f64::from(i32::try_from(a_second).expect("a small number"))
}

/// The size of the consensus store of `node`.
fn store_bytes(node: &Node) -> i64 {
    fn owned(directory: &std::path::Path) -> u64 {
        std::fs::read_dir(directory)
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| {
                let path = entry.path();
                if path.is_dir() {
                    owned(&path)
                } else if path.to_string_lossy().contains("consensus") {
                    entry.metadata().map_or(0, |file| file.len())
                } else {
                    0
                }
            })
            .sum()
    }
    i64::try_from(owned(&node.host.env.state_dir)).expect("a small store")
}

/// Typing at a session of one server, with and without the cluster plugin.
fn local_attach(report: &mut Report, samples: usize) {
    let mut plain = LocalEcho::start("without", "[plugins]\ndisabled = [\"bmux.cluster\"]\n");
    let mut with = LocalEcho::start("with", "");
    let (mut without_it, mut with_it) = (Vec::new(), Vec::new());
    // In turns, so that both see the same machine.
    for _ in 0..samples * 5 {
        without_it.push(plain.typed());
        with_it.push(with.typed());
    }
    without_it.sort_unstable();
    with_it.sort_unstable();
    let [before, after] = [&without_it, &with_it].map(|samples| percentile(samples, 50));
    let regression = after.as_secs_f64() / before.as_secs_f64() - 1.0;
    report.row(
        "Local: median of typing with the cluster plugin, over without",
        "<= 2%",
        format!(
            "{:+.1}% ({} and {})",
            regression * 100.0,
            show(after),
            show(before)
        ),
        regression <= 0.02,
    );
    let [before, after] = [&without_it, &with_it].map(|samples| percentile(samples, 95));
    report.row(
        "Local: p95 of typing with the cluster plugin, over without",
        "<= 1 ms",
        format!("{} and {}", show(after), show(before)),
        after.saturating_sub(before) <= ms(1),
    );
}

struct LocalEcho {
    _host: crate::harness::Host,
    pane: Pane,
    attach: Term,
}

impl LocalEcho {
    fn start(name: &str, settings: &str) -> Self {
        let host = crate::harness::Host::start_with(
            name,
            crate::harness::RemoteSettings::loopback_host(crate::harness::reserve_udp_port()),
            settings,
        );
        host.new_session("typing");
        let mut attach = host.attach("typing");
        attach.wait_attached();
        attach.send(format!("exec bash -c '{ECHO}'\r").as_bytes());
        attach.wait_text("ready", HANG_GUARD);
        Self {
            _host: host,
            pane: Pane::local(),
            attach,
        }
    }

    /// From the keyboard to the screen.
    fn typed(&mut self) -> Duration {
        let (input, output) = self
            .pane
            .round_trip(&mut self.attach, HANG_GUARD)
            .expect("the shell answers");
        input + output
    }
}

/// Every budget of ADR-0008.
#[test]
#[ignore = "measures a release build for an hour: scripts/cluster-qualification.sh budgets"]
#[serial]
fn budgets_of_adr_0008() {
    let repeat = repeat();
    let mut report = Report::default();
    local_attach(&mut report, repeat.quick);
    for environment in [&LAN, &WAN] {
        let cluster = Cluster::form(environment.name.to_lowercase().as_str(), NODES);
        let ids = cluster.ids();
        let panes = ids
            .iter()
            .zip(["one", "two", "three"])
            .map(|(id, name)| {
                Panes::place(&cluster.nodes[0], name, std::slice::from_ref(id), 1, ECHO)
            })
            .collect();
        let register = Panes::place(&cluster.nodes[0], "register", &ids, 0, ECHO).workspace;
        let mut bench = Bench {
            cluster,
            environment,
            panes,
            register,
            report: &mut report,
        };
        for node in 0..bench.cluster.nodes.len() {
            bench.settle(node);
        }
        if environment.name == LAN.name {
            bench.idle();
        }
        bench.typing(repeat.quick);
        bench.control(repeat.quick);
        bench.attaches(repeat.attaches);
        if environment.name == LAN.name {
            bench.load();
            bench.compaction();
        }
        bench.quorum_loss();
        bench.worker_loss();
        bench.restarts();
        bench.leader_failures(repeat.failures);
        let secrets = bench.cluster.leaked_invites();
        let name = bench.named("invite codes in logs and stores");
        bench
            .report
            .row(&name, "0", secrets.to_string(), secrets == 0);
        bench.cluster.finish();
    }
    for (budget, reason) in [
        (
            "Resume with retained cursors, without output gaps",
            "`bmux attach` resumes inside the program and reports no time or gap",
        ),
        (
            "One slow pane does not delay the others",
            "covered by tests of the attach client, not timed here",
        ),
        (
            "Three voters and five workers; 100 panes and four clients",
            "this machine holds the three-node environments only",
        ),
        (
            "Control metadata is at most 10% of payload",
            "the product does not count payload apart from metadata",
        ),
        (
            "Queues, retained output and their caps",
            "the product reports no depths, evictions or gaps",
        ),
        (
            "Log, snapshots and deduplication stay bounded over 24 hours",
            "needs a day: `scripts/cluster-qualification.sh long 86400`, then the size of the stores",
        ),
    ] {
        report.unmeasured(budget, reason);
    }
    println!("\n{}", report.table());
    if let Some(path) = std::env::var_os("BMUX_BUDGET_REPORT") {
        std::fs::write(path, report.table()).expect("write the report");
    }
    let failed = report
        .0
        .iter()
        .filter(|(.., verdict)| *verdict == Verdict::Fail)
        .count();
    assert_eq!(failed, 0, "budgets are not met");
}
