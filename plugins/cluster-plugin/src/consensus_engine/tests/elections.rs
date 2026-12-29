//! How long a cluster is without a leader, and how often it elects one, on a virtual clock:
//! messages and durable writes take time, and deadlines are drawn and brought forward as the
//! driver does it.

use super::*;
use crate::consensus_campaign::RoundTrips;
use crate::consensus_split::SplitVote;

type Range = (Duration, Duration);

/// What the endpoint transport runs with (`consensus_runtime::endpoint_config`).
fn config() -> Config {
    Config {
        election_timeout: (Duration::from_secs(1), Duration::from_secs(2)),
        heartbeat_interval: Duration::from_millis(150),
        max_inflight: 1,
        ..Config::default()
    }
}

fn millis((min, max): (u64, u64)) -> Range {
    (Duration::from_millis(min), Duration::from_millis(max))
}

/// How long a message travels between machines that answer at once.
const QUICK: (u64, u64) = (5, 30);
/// The same between busy ones: a vote is asked for in two rounds, which took up to 0.4 s there.
const BUSY: (u64, u64) = (80, 300);
/// The same if an answer takes longer than the shortest election deadline.
const FAR: (u64, u64) = (600, 700);

enum Event {
    Message(NodeId, NodeId, Message),
    Timer(NodeId, TimerKind, u64),
    Durable(NodeId, u64),
}

/// The election deadline of a node: the one that is set, and the one that the engine asked for.
#[derive(Clone, Copy)]
struct Deadline {
    generation: u64,
    at: Duration,
    latest: Duration,
}

struct Timed {
    engines: BTreeMap<NodeId, Engine>,
    now: Duration,
    events: BTreeMap<(Duration, u64), Event>,
    next: u64,
    random: u64,
    travel: Range,
    write: Range,
    deadlines: BTreeMap<NodeId, Deadline>,
    /// When each node called another last, and how long the answers took.
    called: BTreeMap<(NodeId, NodeId), Duration>,
    round_trips: BTreeMap<NodeId, RoundTrips>,
    /// These wait for their election deadline whomever they refuse.
    patient: BTreeSet<NodeId>,
    /// When each node stood last, and what it learned about that term.
    stood: BTreeMap<NodeId, (Duration, SplitVote)>,
    /// These run a version that knows nothing of split votes.
    old: BTreeSet<NodeId>,
    /// Pairs that do not reach each other.
    cut: BTreeSet<(NodeId, NodeId)>,
    /// These neither get nor send anything, and their time stands still.
    asleep: BTreeSet<NodeId>,
}

impl Timed {
    fn new(nodes: u64, seed: u64, travel: (u64, u64)) -> Self {
        let voters: Vec<_> = (1..=nodes).collect();
        let mut cluster = Self {
            engines: BTreeMap::new(),
            now: Duration::ZERO,
            events: BTreeMap::new(),
            next: 0,
            random: seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1,
            travel: millis(travel),
            write: millis((10, 60)),
            deadlines: BTreeMap::new(),
            called: BTreeMap::new(),
            round_trips: BTreeMap::new(),
            patient: BTreeSet::new(),
            stood: BTreeMap::new(),
            old: BTreeSet::new(),
            cut: BTreeSet::new(),
            asleep: BTreeSet::new(),
        };
        for id in &voters {
            let (engine, effects) =
                Engine::recover(node(*id), config(), founded(&voters, &[])).unwrap();
            cluster.engines.insert(node(*id), engine);
            cluster.perform(node(*id), effects);
        }
        cluster
    }

    fn draw(&mut self, (min, max): Range) -> Duration {
        self.random ^= self.random >> 12;
        self.random ^= self.random << 25;
        self.random ^= self.random >> 27;
        let draw = self.random.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 32;
        let span = u64::try_from(max.saturating_sub(min).as_millis()).unwrap() + 1;
        min + Duration::from_millis(draw % span)
    }

    fn at(&mut self, at: Duration, event: Event) {
        self.next += 1;
        self.events.insert((at, self.next), event);
    }

    fn after(&mut self, range: Range, event: Event) {
        let at = self.now + self.draw(range);
        self.at(at, event);
    }

    fn set_deadline(&mut self, id: NodeId, deadline: Deadline) {
        self.deadlines.insert(id, deadline);
        let event = Event::Timer(id, TimerKind::Election, deadline.generation);
        self.at(deadline.at, event);
    }

    fn perform(&mut self, id: NodeId, effects: Vec<Effect>) {
        for effect in effects {
            match effect {
                Effect::Persist { id: write, .. } => {
                    self.after(self.write, Event::Durable(id, write));
                }
                Effect::Send { to, message } => {
                    if matches!(message, Message::Vote { .. } | Message::Append { .. }) {
                        self.called.insert((id, to), self.now);
                    }
                    self.after(self.travel, Event::Message(id, to, message));
                }
                Effect::SetTimer {
                    kind: TimerKind::Election,
                    generation,
                    min,
                    max,
                } => {
                    let at = self.now + self.draw((min, max));
                    let latest = at;
                    self.set_deadline(
                        id,
                        Deadline {
                            generation,
                            at,
                            latest,
                        },
                    );
                }
                Effect::SetTimer {
                    kind,
                    generation,
                    min,
                    max,
                } => self.after((min, max), Event::Timer(id, kind, generation)),
                Effect::Apply { through } => self.input(id, Input::Applied { through }),
                Effect::Stopped { .. } | Effect::ProtocolViolation { .. } => {
                    panic!("{id} at {:?}: {effect:?}", self.now)
                }
                _ => {}
            }
        }
    }

    fn input(&mut self, id: NodeId, input: Input) {
        let effects = self.engines.get_mut(&id).unwrap().handle(input);
        self.perform(id, effects);
        // At most one leads in a term.
        let leaders = self.engines.values().filter(|engine| engine.is_leader());
        let terms: Vec<_> = leaders.map(Engine::term).collect();
        assert_eq!(terms.iter().collect::<BTreeSet<_>>().len(), terms.len());
    }

    fn step(&mut self) {
        let ((at, _), event) = self.events.pop_first().unwrap();
        self.now = self.now.max(at);
        match event {
            Event::Message(from, to, message) => {
                let reach = !self.cut.contains(&(from, to)) && !self.cut.contains(&(to, from));
                if reach && !self.asleep.contains(&to) {
                    self.message(from, to, message);
                }
            }
            Event::Timer(id, TimerKind::Election, generation) => {
                let set = self.deadlines[&id];
                if (set.generation, set.at) != (generation, at) {
                    // It was set anew, or brought forward.
                } else if self.asleep.contains(&id) {
                    let later = at + Duration::from_millis(100);
                    let deadline = Deadline {
                        at: later,
                        latest: set.latest.max(later),
                        ..set
                    };
                    self.set_deadline(id, deadline);
                } else {
                    let term = self.engines[&id].term();
                    let kind = TimerKind::Election;
                    self.input(id, Input::Timer { kind, generation });
                    let stands = self.engines[&id].term();
                    if stands > term {
                        let (stood, split) = self.stood.entry(id).or_default();
                        *stood = self.now;
                        split.stands(stands);
                    }
                }
            }
            Event::Timer(id, ..) | Event::Durable(id, _) if self.asleep.contains(&id) => {
                // It goes on when it wakes.
                self.at(at + Duration::from_millis(100), event);
            }
            Event::Timer(id, kind, generation) => {
                self.input(id, Input::Timer { kind, generation });
            }
            Event::Durable(id, write) => self.input(id, Input::Persisted { id: write }),
        }
    }

    fn message(&mut self, from: NodeId, to: NodeId, message: Message) {
        let trips = self.round_trips.entry(to).or_default();
        let answer = matches!(
            message,
            Message::VoteReply { .. } | Message::AppendReply { .. }
        );
        if answer && let Some(at) = self.called.remove(&(to, from)) {
            trips.answered(from, self.now.saturating_sub(at));
        }
        let engine = &self.engines[&to];
        let split = match self.stood.get_mut(&to) {
            Some((stood, split)) if !self.old.contains(&to) => {
                split.hears(engine, from, &message, self.now.saturating_sub(*stood))
            }
            _ => None,
        };
        let asked = message.clone();
        self.input(to, Input::Message { from, message });
        let wait = split.or_else(|| {
            let trips = (!self.patient.contains(&to)).then(|| &self.round_trips[&to])?;
            trips.after_refusing(&self.engines[&to], from, &asked)
        });
        if let Some(wait) = wait {
            let set = self.deadlines[&to];
            let at = (self.now + self.draw(wait)).min(set.latest);
            self.set_deadline(to, Deadline { at, ..set });
        }
    }

    /// Runs until `done`, and tells how long that took.
    fn until(&mut self, what: &str, done: impl Fn(&Self) -> bool) -> Duration {
        let began = self.now;
        while !done(self) {
            assert!(
                self.now.saturating_sub(began) < Duration::from_secs(600),
                "never {what}"
            );
            self.step();
        }
        self.now.saturating_sub(began)
    }

    fn run(&mut self, time: Duration) {
        let end = self.now + time;
        while self.events.first_key_value().unwrap().0.0 <= end {
            self.step();
        }
        self.now = end;
    }

    /// The node that leads and that a majority follows.
    fn leader(&self) -> Option<NodeId> {
        let leads = |engine: &&Engine| {
            let id = engine.id();
            let follow = self.engines.values().filter(|other| {
                !self.asleep.contains(&other.id())
                    && other.leader_hint() == Some(id)
                    && other.term() == engine.term()
            });
            engine.is_leader() && follow.count() > self.engines.len() / 2
        };
        let awake = |engine: &&Engine| !self.asleep.contains(&engine.id());
        let led = self.engines.values().filter(awake).find(leads);
        led.map(Engine::id)
    }

    fn until_led(&mut self) -> Duration {
        self.until("led", |cluster| cluster.leader().is_some())
    }

    fn leader_falls_asleep(&mut self) -> NodeId {
        let leader = self.leader().unwrap();
        self.asleep.insert(leader);
        leader
    }

    fn term(&self) -> u64 {
        let terms = self.engines.values().map(|engine| engine.term().0);
        terms.max().unwrap()
    }

    fn old(mut self, old: impl Fn(u64) -> bool) -> Self {
        self.old = (1..=5).filter(|id| old(*id)).map(node).collect();
        self
    }

    /// The nodes that stand in the newest term, if they are two or more.
    fn rivals(&self) -> Option<Vec<NodeId>> {
        let term = self.term();
        let stands = |engine: &&Engine| {
            engine.term().0 == term
                && engine.hard_state().voted_for == Some(engine.id())
                && engine.leader_hint().is_none()
                && !self.asleep.contains(&engine.id())
        };
        let rivals: Vec<_> = self
            .engines
            .values()
            .filter(stands)
            .map(Engine::id)
            .collect();
        (rivals.len() > 1).then_some(rivals)
    }
}

/// Leaders that fell asleep and woke have left the others with wide deadlines. Then the last thing
/// that a leader writes reaches only the one with the widest, and that leader falls asleep.
fn one_voter_has_the_newest_log(nodes: u64, seed: u64, travel: (u64, u64)) -> Timed {
    let mut cluster = Timed::new(nodes, seed, travel);
    cluster.until_led();
    for _ in 0..3 {
        let slept = cluster.leader_falls_asleep();
        cluster.until_led();
        cluster.asleep.remove(&slept);
        cluster.until("known to the one that woke", |cluster| {
            let led = cluster.leader();
            led.is_some() && cluster.engines[&slept].leader_hint() == led
        });
    }
    cluster.run(Duration::from_secs(1));
    cluster.until_led();
    let leader = cluster.leader().unwrap();
    let others = cluster.engines.values().filter(|each| each.id() != leader);
    let newest = others.max_by_key(|each| (each.election_backoff(), each.id()));
    let newest = newest.unwrap().id();
    let from_leader = |event: &Event| matches!(event, Event::Message(from, ..) if *from == leader);
    cluster.events.retain(|_, event| !from_leader(event));
    let payload = b"x".to_vec();
    cluster.input(leader, Input::Propose { token: 9, payload });
    cluster.events.retain(|_, event| {
        !from_leader(event) || matches!(event, Event::Message(_, to, _) if *to == newest)
    });
    cluster.asleep.insert(leader);
    cluster
}

/// Typed input is refused after eight seconds without anybody to take it.
#[test]
fn the_voter_with_the_newest_log_leads_soon() {
    for nodes in [3, 4] {
        let late = |patient: bool| {
            let gap = |seed| {
                let mut cluster = one_voter_has_the_newest_log(nodes, seed, QUICK);
                if patient {
                    cluster.patient = cluster.engines.keys().copied().collect();
                }
                cluster.until_led()
            };
            let gaps = (1..=600).map(gap);
            gaps.filter(|gap| *gap > Duration::from_secs(5)).count()
        };
        let (now, before) = (late(false), late(true));
        println!("{nodes} nodes: {now} longer than 5 s, {before} if none campaigns sooner");
        assert!(
            now * 3 <= before * 2 && before > 10,
            "{nodes} nodes: {now}, {before}"
        );
    }
}

/// An election that nobody needed interrupts everybody. A voter that campaigned before it could
/// hear that the candidate it refused has won took the lead from it, again and again.
#[test]
fn a_winner_far_away_is_not_interrupted() {
    let terms = |patient: bool| -> u64 {
        let terms = |seed| {
            let mut cluster = one_voter_has_the_newest_log(5, seed, FAR);
            if patient {
                cluster.patient = cluster.engines.keys().copied().collect();
            }
            let before = cluster.term();
            cluster.run(Duration::from_mins(2));
            cluster.term() - before
        };
        (1..=300).map(terms).sum()
    };
    let (now, before) = (terms(false), terms(true));
    println!("{now} terms, {before} if none campaigns sooner");
    assert!(now * 10 <= before * 11, "{now} terms, not {before}");
}

/// Machines that are far apart settle on a leader and keep it.
#[test]
fn a_cluster_whose_machines_are_far_apart_keeps_its_leader() {
    for nodes in [3, 5] {
        let mut later = 0;
        for seed in 1..=100 {
            let mut cluster = Timed::new(nodes, seed, FAR);
            cluster.run(Duration::from_mins(2));
            let settled = cluster.term();
            cluster.run(Duration::from_mins(5));
            later += cluster.term() - settled;
        }
        assert_eq!(later, 0, "elections of {nodes} nodes that had settled");
    }
}

/// `clusters` clusters of `nodes`, led for a minute. With `restless`, leaders fell asleep and woke
/// just before, so that one may lack the last entries and deadlines are longer.
fn led(
    clusters: u64,
    nodes: u64,
    travel: (u64, u64),
    restless: bool,
    old: impl Fn(u64) -> bool + Copy,
) -> impl Iterator<Item = Timed> {
    (1..=clusters).map(move |seed| {
        let mut cluster = Timed::new(nodes, seed, travel).old(old);
        cluster.until_led();
        if !restless {
            cluster.run(Duration::from_mins(1));
            cluster.until_led();
            return cluster;
        }
        for _ in 0..3 {
            let slept = cluster.leader_falls_asleep();
            cluster.until_led();
            cluster.asleep.remove(&slept);
            cluster.until("known to the one that woke", |cluster| {
                let led = cluster.leader();
                led.is_some() && cluster.engines[&slept].leader_hint() == led
            });
        }
        cluster
    })
}

fn longer_than(times: &[Duration], seconds: u64) -> usize {
    let limit = Duration::from_secs(seconds);
    times.iter().filter(|time| **time > limit).count()
}

const fn none(_: u64) -> bool {
    false
}

const fn all(_: u64) -> bool {
    true
}

/// Typed input is refused after eight seconds without anybody to take it.
#[test]
fn a_leader_that_falls_asleep_is_soon_replaced() {
    for travel in [QUICK, BUSY] {
        let (mut now, mut before) = (Vec::new(), Vec::new());
        for nodes in [3, 4, 5] {
            for restless in [false, true] {
                let gap = |mut cluster: Timed| {
                    cluster.leader_falls_asleep();
                    cluster.until_led()
                };
                now.extend(led(80, nodes, travel, restless, none).map(gap));
                before.extend(led(80, nodes, travel, restless, all).map(gap));
            }
        }
        let long = (longer_than(&now, 7), longer_than(&before, 7));
        let worst = (now.iter().max().unwrap(), before.iter().max().unwrap());
        println!("{travel:?} ms: longer than 7 s {long:?}, worst {worst:?}, now and before");
        assert!(long.0 * 3 <= long.1, "{travel:?}: {long:?}");
        assert!(long.1 > 0 && worst.0 < worst.1, "{travel:?}: {worst:?}");
    }
}

/// Clusters whose leader fell asleep, at the moment when two nodes stand in the same term.
fn split(
    nodes: u64,
    travel: (u64, u64),
    old: impl Fn(u64) -> bool + Copy,
) -> impl Iterator<Item = (Timed, NodeId)> {
    led(200, nodes, travel, false, old).filter_map(|mut cluster| {
        cluster.leader_falls_asleep();
        while cluster.leader().is_none() {
            if let Some(rivals) = cluster.rivals() {
                // All have the same log, so the highest id ranks first.
                return Some((cluster, *rivals.last().unwrap()));
            }
            cluster.step();
        }
        None
    })
}

fn sum(times: &[Duration]) -> Duration {
    times.iter().sum()
}

/// The others keep their deadlines, so nothing is lost if the one that ranks first drops out.
#[test]
fn a_split_vote_does_not_wait_for_the_node_that_ranks_first() {
    for travel in [QUICK, BUSY] {
        for only_one in [false, true] {
            let gap = |(mut cluster, first): (Timed, NodeId)| {
                if only_one {
                    // It still reaches one of the others.
                    let others: Vec<_> = cluster.engines.keys().copied().collect();
                    let awake = others
                        .iter()
                        .filter(|id| **id != first && !cluster.asleep.contains(id));
                    let cut: Vec<_> = awake.skip(1).map(|id| (first, *id)).collect();
                    cluster.cut.extend(cut);
                } else {
                    cluster.asleep.insert(first);
                }
                cluster.until_led()
            };
            let now: Vec<_> = split(5, travel, none).map(gap).collect();
            let before: Vec<_> = split(5, travel, all).map(gap).collect();
            println!(
                "{travel:?} ms, reaches one: {only_one}: {} and {} splits, {:?} and {:?} on average",
                now.len(),
                before.len(),
                sum(&now) / u32::try_from(now.len()).unwrap(),
                sum(&before) / u32::try_from(before.len()).unwrap(),
            );
            assert!(now.len() > 20, "too few to tell");
            assert!(sum(&now) * 10 <= sum(&before) * 11);
        }
    }
}

/// While a cluster is updated, some of its nodes run the version before.
#[test]
fn old_nodes_beside_new_ones_elect_no_later() {
    for travel in [QUICK, BUSY] {
        let gaps = |old: fn(u64) -> bool| -> Vec<Duration> {
            [3, 5]
                .into_iter()
                .flat_map(|nodes| led(120, nodes, travel, false, old))
                .map(|mut cluster| {
                    cluster.leader_falls_asleep();
                    cluster.until_led()
                })
                .collect()
        };
        let before = gaps(all);
        for (which, old) in [
            ("one old", (|id| id == 1) as fn(u64) -> bool),
            ("the highest old", |id| id == 3 || id == 5),
            ("the highest new", |id| id != 3 && id != 5),
        ] {
            let now = gaps(old);
            println!(
                "{travel:?} ms, {which}: {:?} against {:?}, longer than 4 s {} against {}",
                sum(&now),
                sum(&before),
                longer_than(&now, 4),
                longer_than(&before, 4)
            );
            assert!(
                sum(&now) * 50 <= sum(&before) * 51,
                "{travel:?} ms, {which}"
            );
        }
    }
}

/// Without a rival that stands in the same term nothing changes, so a node that nobody hears, or
/// that is refused for its old log, raises its term no faster than ever.
#[test]
fn a_node_that_is_cut_off_stands_no_more_often() {
    for reaches in [None, Some(2)] {
        let terms = |old: fn(u64) -> bool| -> Vec<u64> {
            (1..=20)
                .map(|seed| {
                    let mut cluster = Timed::new(5, seed, QUICK).old(all);
                    cluster.until_led();
                    cluster = cluster.old(old);
                    let away = cluster
                        .engines
                        .keys()
                        .copied()
                        .find(|id| Some(*id) != cluster.leader());
                    let away = away.unwrap();
                    let others: Vec<_> = cluster.engines.keys().copied().collect();
                    for other in others {
                        if reaches.is_none_or(|one| other != node(one)) {
                            cluster.cut.insert((away, other));
                        }
                    }
                    cluster.run(Duration::from_mins(10));
                    cluster.engines[&away].term().0
                })
                .collect()
        };
        let (now, before) = (terms(none), terms(all));
        println!("reaches {reaches:?}: terms {now:?}, before {before:?}");
        if reaches.is_none() {
            assert_eq!(now, before);
        } else {
            assert!(now.iter().sum::<u64>() * 10 <= before.iter().sum::<u64>() * 11);
        }
    }
}

/// An election nobody needed interrupts everybody, so healthy clusters keep their leader however
/// busy or far apart they are, and settle on one as fast as ever.
#[test]
fn a_busy_or_distant_cluster_elects_no_more_often() {
    let elections = |nodes, travel, write, old: fn(u64) -> bool| {
        let (mut settling, mut later) = (0, 0);
        for seed in 1..=30 {
            let mut cluster = Timed::new(nodes, seed, travel).old(old);
            cluster.write = millis(write);
            cluster.run(Duration::from_mins(2));
            let settled = cluster.term();
            settling += settled;
            cluster.run(Duration::from_mins(5));
            later += cluster.term() - settled;
        }
        (settling, later)
    };
    for nodes in [3, 5] {
        for (kind, travel, write) in [
            ("busy", (1, 400), (1, 300)),
            ("300 ms away", (300, 400), (1, 300)),
            ("600 ms away", (600, 700), (1, 300)),
        ] {
            let now = elections(nodes, travel, write, none);
            let before = elections(nodes, travel, write, all);
            println!("{nodes} nodes, {kind}: elections {now:?}, before {before:?}");
            assert_eq!((now.1, before.1), (0, 0), "{nodes} nodes, {kind}");
            assert!(now.0 * 10 <= before.0 * 12, "{nodes} nodes, {kind}");
        }
    }
}

/// A time that was measured before the machine slept, or on another link, goes with its term.
#[test]
fn the_time_that_votes_take_is_measured_in_each_term_anew() {
    let voters = [1, 2, 3];
    let (mut engine, effects) = Engine::recover(node(3), config(), founded(&voters, &[])).unwrap();
    let mut generation = effects.iter().find_map(|effect| match effect {
        Effect::SetTimer { generation, .. } => Some(*generation),
        _ => None,
    });
    let mut split = SplitVote::default();
    let (second, millisecond) = (Duration::from_secs(1), Duration::from_millis(1));
    for (took, shortest) in [
        (millisecond, millisecond * 50),
        (second * 20, second * 20),
        (millisecond, millisecond * 50),
    ] {
        let kind = TimerKind::Election;
        let effects = engine.handle(Input::Timer {
            kind,
            generation: generation.unwrap(),
        });
        generation = effects.iter().find_map(|effect| match effect {
            Effect::SetTimer { generation, .. } => Some(*generation),
            _ => None,
        });
        let (term, last_log) = (engine.term(), engine.last_log());
        split.stands(term);
        let mut hears = |message, took| split.hears(&engine, node(1), &message, took);
        let granted = false;
        assert_eq!(hears(Message::VoteReply { term, granted }, took), None);
        // What the driver draws from this never exceeds the election deadline.
        let wait = hears(Message::Vote { term, last_log }, took * 2);
        assert_eq!(wait, Some((shortest, shortest * 3)));
        assert_eq!(hears(Message::Vote { term, last_log }, took * 3), None);
    }
}
