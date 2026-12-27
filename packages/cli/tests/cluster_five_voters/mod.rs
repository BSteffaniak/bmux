//! Gate 4 of ADR-0015 with real processes: five voters, each its own `bmux` server, over the
//! real paired transport, with their own disks. Clients write and read through every node all
//! the while. After each fault the voters must agree, and `history` checks that one correct
//! cluster could have given every answer the clients got.
//!
//! `scripts/cluster-qualification.sh` runs it for as long as asked, from a seed. The seed decides
//! the faults, their order and their nodes, not the timing of the processes.
mod budgets;
mod clients;
mod faults;
mod history;
mod nodes;
mod panes;

use clients::{Clients, Draw, REGISTERS, Shared, served_alone};
use history::{Operation, Verified};
use nodes::Cluster;
use serial_test::serial;
use std::sync::Arc;
use std::time::{Duration, Instant};

const VOTERS: u8 = 5;
/// How many writes clients must get acknowledged to show that the cluster serves them.
const PROGRESS: usize = 5;
/// The most entries a node applies between two compactions (the driver's interval) and then some:
/// a voter that missed as many can only catch up by a snapshot.
const PAST_COMPACTION: usize = 160;
/// Longer than the longest election timeout: a leader cut off has lost its lead elsewhere.
const ELECTED: Duration = Duration::from_secs(4);
/// How long a node without a quorum is asked in vain.
const IN_VAIN: Duration = Duration::from_secs(3);
/// What a voter logs when it installed a snapshot, and when its storage failed.
const INSTALLED: &str = "consensus snapshot installed";
const STORAGE_FAILED: &str = "consensus storage failed";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fault {
    /// Kills each voter in turn; the others go on.
    KillEach,
    KillLeader,
    /// The leader and another.
    KillTwo,
    /// Three: nobody may answer until one is back.
    LoseQuorum,
    /// The leader and another on the smaller side of a cut in both directions.
    SplitWithLeader,
    /// The leader on the larger side.
    SplitWithoutLeader,
    /// The leader is heard, but hears nobody.
    DeafLeader,
    /// The leader hears everyone, but nobody hears it.
    MuteLeader,
    /// A follower that is heard, but hears nobody: it must not stop the others.
    DeafFollower,
    /// The leader stops for a while and goes on, believing that it leads.
    PauseLeader,
    /// A voter leaves, and a new machine joins.
    ReplaceLiving,
    /// A voter dies for good, and a new machine takes its place.
    ReplaceDead,
    /// A voter misses more than the others' logs keep.
    CatchUpBySnapshot,
    FullDiskLeader,
    FullDiskFollower,
    SlowDisks,
}

const FAULTS: [Fault; 16] = [
    Fault::KillEach,
    Fault::KillLeader,
    Fault::KillTwo,
    Fault::LoseQuorum,
    Fault::SplitWithLeader,
    Fault::SplitWithoutLeader,
    Fault::DeafLeader,
    Fault::MuteLeader,
    Fault::DeafFollower,
    Fault::PauseLeader,
    Fault::ReplaceLiving,
    Fault::ReplaceDead,
    Fault::CatchUpBySnapshot,
    Fault::FullDiskLeader,
    Fault::FullDiskFollower,
    Fault::SlowDisks,
];

/// One of each kind, for the test that runs with all others.
const ONE_OF_EACH_KIND: [Fault; 7] = [
    Fault::KillTwo,
    Fault::SplitWithLeader,
    Fault::DeafLeader,
    Fault::ReplaceDead,
    Fault::CatchUpBySnapshot,
    Fault::FullDiskLeader,
    Fault::SlowDisks,
];

/// Five voters under faults, and the clients' history so far.
struct Trial {
    cluster: Cluster,
    shared: Arc<Shared>,
    draw: Draw,
    seed: u64,
    rounds: u64,
    /// Writes of earlier rounds that may still be applied.
    open: Vec<Operation>,
    verified: Verified,
}

impl Trial {
    fn new(label: &str, seed: u64) -> Self {
        let cluster = Cluster::form(label, VOTERS);
        let shared = Shared::create(&cluster.nodes[0].door());
        Self {
            cluster,
            shared,
            draw: Draw::new(seed, 0),
            seed,
            rounds: 0,
            open: Vec::new(),
            verified: Verified::default(),
        }
    }

    /// A voter other than `than`, as the leader.
    fn follower(&mut self, than: usize) -> usize {
        let others = self.others(&[than]);
        others[self.draw.below(others.len())]
    }

    fn others(&self, than: &[usize]) -> Vec<usize> {
        (0..self.cluster.nodes.len())
            .filter(|node| !than.contains(node))
            .collect()
    }

    /// Waits for `count` acknowledged writes that begin from now on.
    fn progress(&self, count: usize) {
        self.wait_for(count, "acknowledged", |shared, since| {
            shared.acknowledged_since(since).len()
        });
    }

    /// Waits until `counted`, of writes that begin from now on, is `count`.
    fn wait_for(&self, count: usize, what: &str, counted: impl Fn(&Shared, u64) -> usize) {
        let since = self.shared.now();
        // As long as writes go on, however slow this machine is.
        let (mut most, mut moved) = (0, Instant::now());
        while most < count {
            let now = counted(&self.shared, since);
            if now > most {
                (most, moved) = (now, Instant::now());
            }
            assert!(
                moved.elapsed() < crate::support::HANG_GUARD,
                "clients got {most} of {count} writes {what}\n{}",
                self.cluster.diagnosis()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// The nodes of `cut_off`, asked one by one, answer nothing that needs a quorum.
    fn assert_unserved(&self, cut_off: &[usize]) {
        std::thread::scope(|scope| {
            for node in cut_off {
                let node = &self.cluster.nodes[*node];
                scope.spawn(move || {
                    let served = served_alone(&self.shared, &node.door(), IN_VAIN);
                    assert_eq!(
                        served,
                        (false, false),
                        "{} has no quorum, but decided a write or served a linearizable read",
                        node.name
                    );
                });
            }
        });
    }

    fn kill(&mut self, nodes: &[usize]) {
        for node in nodes {
            self.cluster.nodes[*node].kill();
        }
        self.shared.open(self.cluster.doors());
    }

    fn restart(&mut self, nodes: &[usize]) {
        for node in nodes {
            self.cluster.nodes[*node].restart();
        }
        self.shared.open(self.cluster.doors());
    }

    /// Cuts the links from `from` to `to`, which must lose something, until `during` is done.
    fn while_cut(&self, links: &[(&[usize], &[usize])], during: impl FnOnce()) {
        let dropped = |node: &usize| self.cluster.nodes[*node].faults.struck().dropped;
        let before = links
            .iter()
            .flat_map(|(from, _)| from.iter().map(dropped))
            .sum::<u32>();
        for (from, to) in links {
            self.cluster.cut(from, to);
        }
        std::thread::sleep(ELECTED);
        during();
        let after = links
            .iter()
            .flat_map(|(from, _)| from.iter().map(dropped))
            .sum::<u32>();
        assert!(after > before, "nothing used the links that were cut");
        self.cluster.heal();
    }

    fn split(&self, smaller: &[usize]) {
        let larger = self.others(smaller);
        self.while_cut(&[(smaller, &larger), (&larger, smaller)], || {
            self.assert_unserved(smaller);
            self.progress(PROGRESS);
        });
    }

    fn full_disk(&self, node: usize) {
        let voter = &self.cluster.nodes[node];
        let failures = voter.logged(&[STORAGE_FAILED]);
        voter.faults.disk_full(true);
        let deadline = Instant::now() + crate::support::HANG_GUARD;
        while voter.faults.struck().refused == 0 {
            assert!(Instant::now() < deadline, "{} wrote nothing", voter.name);
            std::thread::sleep(Duration::from_millis(20));
        }
        self.progress(PROGRESS);
        voter.faults.disk_full(false);
        // It says why it stopped, once there is room to say it.
        while voter.logged(&[STORAGE_FAILED]) == failures {
            assert!(
                Instant::now() < deadline,
                "{} does not say that its disk was full\n{}",
                voter.name,
                self.cluster.diagnosis()
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    fn strike(&mut self, fault: Fault) {
        let leader = self.cluster.await_leader();
        match fault {
            Fault::KillEach => {
                for node in 0..self.cluster.nodes.len() {
                    self.kill(&[node]);
                    self.progress(PROGRESS);
                    self.restart(&[node]);
                }
            }
            Fault::KillLeader => {
                self.kill(&[leader]);
                self.progress(PROGRESS);
                let next = self.cluster.await_leader();
                assert_ne!(next, leader, "a dead node leads");
                self.restart(&[leader]);
            }
            Fault::KillTwo => {
                let two = [leader, self.follower(leader)];
                self.kill(&two);
                self.progress(PROGRESS);
                self.restart(&two);
            }
            Fault::LoseQuorum => {
                let mut others = self.others(&[leader]);
                self.draw.shuffle(&mut others);
                let dead = &others[..3];
                self.kill(dead);
                std::thread::sleep(ELECTED);
                self.assert_unserved(&[leader, others[3]]);
                self.restart(&dead[..1]);
                self.progress(PROGRESS);
                self.restart(&dead[1..]);
            }
            Fault::SplitWithLeader => {
                let with = self.follower(leader);
                self.split(&[leader, with]);
            }
            Fault::SplitWithoutLeader => {
                let mut others = self.others(&[leader]);
                self.draw.shuffle(&mut others);
                self.split(&others[..2]);
            }
            Fault::DeafLeader => {
                let others = self.others(&[leader]);
                self.while_cut(&[(&others, &[leader])], || {
                    self.assert_unserved(&[leader]);
                    self.progress(PROGRESS);
                });
            }
            Fault::MuteLeader => {
                let others = self.others(&[leader]);
                self.while_cut(&[(&[leader], &others)], || {
                    self.assert_unserved(&[leader]);
                    self.progress(PROGRESS);
                });
            }
            Fault::DeafFollower => {
                let deaf = self.follower(leader);
                let others = self.others(&[deaf]);
                self.while_cut(&[(&others, &[deaf])], || self.progress(PROGRESS));
            }
            Fault::PauseLeader => {
                self.cluster.nodes[leader].pause(true);
                std::thread::sleep(ELECTED);
                self.progress(PROGRESS);
                self.cluster.nodes[leader].pause(false);
            }
            Fault::ReplaceLiving => {
                if self.cluster.free_to_leave().is_empty() {
                    // One who joins now can.
                    self.replace_dead();
                }
                let free = self.cluster.free_to_leave();
                let gone = free[self.draw.below(free.len())];
                self.replace(gone);
            }
            Fault::ReplaceDead => self.replace_dead(),
            Fault::CatchUpBySnapshot => {
                let behind = self.follower(leader);
                self.kill(&[behind]);
                let installed = self.cluster.nodes[behind].logged(&[INSTALLED]);
                self.wait_for(PAST_COMPACTION, "decided", Shared::decided_since);
                self.restart(&[behind]);
                let deadline = Instant::now() + crate::support::HANG_GUARD;
                while self.cluster.nodes[behind].logged(&[INSTALLED]) == installed {
                    assert!(
                        Instant::now() < deadline,
                        "the voter that was away installed no snapshot\n{}",
                        self.cluster.diagnosis()
                    );
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
            Fault::FullDiskLeader => self.full_disk(leader),
            Fault::FullDiskFollower => {
                let full = self.follower(leader);
                self.full_disk(full);
            }
            Fault::SlowDisks => {
                let mut nodes = self.others(&[]);
                self.draw.shuffle(&mut nodes);
                let slow = 1 + self.draw.below(nodes.len());
                for node in &nodes[..slow] {
                    let delay = 20 + self.draw.below(80);
                    let delay = u32::try_from(delay).expect("a short delay");
                    self.cluster.nodes[*node].faults.sync_delay_ms(delay);
                }
                self.progress(PROGRESS);
                for node in &nodes[..slow] {
                    let voter = &self.cluster.nodes[*node];
                    assert!(voter.faults.struck().slowed > 0, "{} is fast", voter.name);
                }
                self.cluster.heal();
            }
        }
    }

    fn replace_dead(&mut self) {
        let gone = self.draw.below(self.cluster.nodes.len());
        self.kill(&[gone]);
        self.progress(PROGRESS);
        self.replace(gone);
    }

    fn replace(&mut self, gone: usize) {
        let leaving = self.cluster.nodes[gone].door();
        let mut doors = self.cluster.doors();
        doors.retain(|door| *door != leaving);
        self.shared.open(doors);
        let another = self.follower(gone);
        self.cluster.replace(gone, another);
        self.shared.open(self.cluster.doors());
    }

    /// One fault, from a settled cluster to a settled cluster, and the check of what clients saw.
    fn round(&mut self, fault: Fault) {
        let began = Instant::now();
        let initial = self.shared.settled(&self.cluster.converge());
        self.rounds += 1;
        self.shared.open(self.cluster.doors());
        let seed = self.seed ^ self.rounds.rotate_left(17);
        let clients = Clients::start(&self.shared, usize::from(VOTERS), seed);
        self.progress(PROGRESS);
        self.strike(fault);
        // All is well again, also for clients.
        self.progress(PROGRESS);
        let silence = self.shared.longest_silence();
        clients.finish();
        let state = self.cluster.converge();
        let voters = state.members.iter().filter(|member| {
            member.state == bmux_cluster_plugin_api::cluster_types::ClusterMemberState::Active
        });
        assert_eq!(voters.count(), usize::from(VOTERS), "{:?}", state.members);
        let mut history = std::mem::take(&mut self.open);
        history.extend(self.shared.take_history().expect("right answers"));
        history.push(Operation {
            invoked: self.shared.now(),
            completed: self.shared.now(),
            action: history::Action::Read {
                revision: state.revision,
                registers: self.shared.settled(&state),
                linearizable: true,
            },
        });
        let (verified, open) = history::check(&initial, &history).unwrap_or_else(|error| {
            panic!(
                "{fault:?}, seed {}, round {}: no correct cluster gives these answers: {error}\n{}",
                self.seed,
                self.rounds,
                self.cluster.diagnosis()
            )
        });
        self.open = open;
        self.verified += verified;
        println!(
            "round {} {fault:?}: {:.1} s, at most {:.1} s without an acknowledged write, {verified:?}",
            self.rounds,
            began.elapsed().as_secs_f64(),
            silence.as_secs_f64()
        );
    }

    fn finish(self) {
        println!(
            "seed {}, {} rounds: {:?}",
            self.seed, self.rounds, self.verified
        );
        assert!(
            self.verified.acknowledged > REGISTERS,
            "nothing was written"
        );
        self.cluster.finish();
    }
}

fn number(variable: &str) -> Option<u64> {
    let text = std::env::var(variable).ok()?;
    let number = text.parse();
    Some(number.unwrap_or_else(|_| panic!("{variable}={text} is not a number")))
}

/// The faults that `BMUX_FIVE_VOTERS_FAULTS` names, as `KillTwo,SlowDisks`, or else `usual`.
fn faults(usual: &[Fault]) -> Vec<Fault> {
    let Ok(chosen) = std::env::var("BMUX_FIVE_VOTERS_FAULTS") else {
        return usual.to_vec();
    };
    chosen
        .split(',')
        .map(|name| {
            let named = |fault: &Fault| format!("{fault:?}") == name;
            let fault = FAULTS.into_iter().find(named);
            fault.unwrap_or_else(|| panic!("no fault {name}; there are {FAULTS:?}"))
        })
        .collect()
}

/// One fault of each kind, in an order the seed decides.
#[test]
#[serial]
fn five_voters_keep_every_acknowledged_write() {
    // CI tests each set of features in turn, and this in a job of its own.
    if std::env::var("BMUX_FIVE_VOTERS").is_ok_and(|choice| choice == "skip") {
        println!("skipped: BMUX_FIVE_VOTERS=skip");
        return;
    }
    let mut trial = Trial::new("five", number("BMUX_FIVE_VOTERS_SEED").unwrap_or(1));
    let mut faults = faults(&ONE_OF_EACH_KIND);
    trial.draw.shuffle(&mut faults);
    for fault in faults {
        trial.round(fault);
    }
    trial.finish();
}

/// All faults, for `BMUX_FIVE_VOTERS_SECONDS`, in orders the seed decides: every one before any
/// again.
#[test]
#[serial]
#[ignore = "runs for as long as asked: scripts/cluster-qualification.sh long"]
fn five_voters_for_a_long_time() {
    let seed = number("BMUX_FIVE_VOTERS_SEED").unwrap_or(1);
    let length = Duration::from_secs(number("BMUX_FIVE_VOTERS_SECONDS").unwrap_or(3_600));
    let began = Instant::now();
    let mut trial = Trial::new("five-long", seed);
    while began.elapsed() < length {
        let mut faults = faults(&FAULTS);
        trial.draw.shuffle(&mut faults);
        for fault in faults {
            if began.elapsed() < length {
                trial.round(fault);
            }
        }
    }
    trial.finish();
}
