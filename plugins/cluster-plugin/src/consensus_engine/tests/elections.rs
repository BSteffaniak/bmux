//! How long a cluster is without a leader, and how often it elects one, on a virtual clock:
//! messages and durable writes take time, and deadlines are drawn and brought forward as the
//! driver does it.

use super::*;
use crate::consensus_campaign::RoundTrips;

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
                if !self.asleep.contains(&to) {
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
                    let kind = TimerKind::Election;
                    self.input(id, Input::Timer { kind, generation });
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
        let asked = message.clone();
        self.input(to, Input::Message { from, message });
        let engine = &self.engines[&to];
        if !self.patient.contains(&to)
            && let Some(wait) = self.round_trips[&to].after_refusing(engine, from, &asked)
        {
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
