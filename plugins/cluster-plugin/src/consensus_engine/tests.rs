mod elections;

use super::*;
use std::collections::BTreeMap;

fn node(id: u64) -> NodeId {
    NodeId::from(id)
}

fn membership(voters: &[u64], learners: &[u64]) -> Membership {
    Membership::new(
        vec![voters.iter().copied().map(node).collect()],
        voters
            .iter()
            .chain(learners)
            .map(|id| (node(*id), format!("node-{id}")))
            .collect(),
    )
    .unwrap()
}

/// The founding entry the store's fresh-install bootstrap writes.
fn founded(voters: &[u64], learners: &[u64]) -> Recovered {
    let founder = node(voters[0]);
    let identity = LogIdentity {
        term: Term(0),
        leader: founder,
        index: LogIndex(0),
    };
    Recovered {
        hard_state: HardState {
            term: Term(0),
            voted_for: None,
        },
        snapshot: None,
        entries: vec![Entry {
            identity,
            payload: EntryPayload::Membership(membership(voters, learners)),
        }],
        commit: Some(identity),
        applied: None,
    }
}

/// Routes effects between engines in a deterministic order. Persistence and
/// application complete instantly unless a node's durability is held.
struct Cluster {
    engines: BTreeMap<NodeId, Engine>,
    messages: VecDeque<(NodeId, NodeId, Message)>,
    held: BTreeMap<NodeId, Vec<u64>>,
    holding: BTreeSet<NodeId>,
    timers: BTreeMap<(NodeId, TimerKind), u64>,
    down: BTreeSet<NodeId>,
    /// A node to which messages take a time that the test decides, and those under way.
    slow: Option<NodeId>,
    late: Vec<(NodeId, NodeId, Message)>,
    log: Vec<(NodeId, Effect)>,
}

impl Cluster {
    fn new(voters: &[u64], learners: &[u64]) -> Self {
        let mut cluster = Self {
            engines: BTreeMap::new(),
            messages: VecDeque::new(),
            held: BTreeMap::new(),
            holding: BTreeSet::new(),
            timers: BTreeMap::new(),
            down: BTreeSet::new(),
            slow: None,
            late: Vec::new(),
            log: Vec::new(),
        };
        for id in voters.iter().chain(learners) {
            // Every member starts from the same provisioned founding entry.
            let (engine, effects) =
                Engine::recover(node(*id), Config::default(), founded(voters, learners)).unwrap();
            cluster.engines.insert(node(*id), engine);
            cluster.route(node(*id), effects);
        }
        cluster
    }

    fn engine(&self, id: u64) -> &Engine {
        &self.engines[&node(id)]
    }

    fn input(&mut self, id: u64, input: Input) -> Vec<Effect> {
        let effects = self.engines.get_mut(&node(id)).unwrap().handle(input);
        self.route(node(id), effects.clone());
        effects
    }

    fn route(&mut self, from: NodeId, effects: Vec<Effect>) {
        for effect in effects {
            self.log.push((from, effect.clone()));
            match effect {
                Effect::Send { to, message } => self.messages.push_back((from, to, message)),
                Effect::Persist { id, .. } | Effect::InstallSnapshot { id, .. } => {
                    self.held.entry(from).or_default().push(id);
                }
                Effect::SetTimer {
                    kind, generation, ..
                } => {
                    self.timers.insert((from, kind), generation);
                }
                _ => {}
            }
        }
    }

    /// Deliver messages and complete durable work until quiescent.
    fn settle(&mut self) {
        for _ in 0..10_000 {
            let durable = self
                .held
                .iter()
                .find(|(id, ids)| !ids.is_empty() && !self.holding.contains(id))
                .map(|(id, ids)| (*id, *ids.iter().max().unwrap()));
            if let Some((id, max)) = durable {
                self.held.get_mut(&id).unwrap().clear();
                let effects = self
                    .engines
                    .get_mut(&id)
                    .unwrap()
                    .handle(Input::Persisted { id: max });
                self.route(id, effects);
                self.apply(id);
                continue;
            }
            let Some((from, to, message)) = self.messages.pop_front() else {
                return;
            };
            if self.down.contains(&from) || self.down.contains(&to) {
                continue;
            }
            if self.slow == Some(to) {
                self.late.push((from, to, message));
                continue;
            }
            let effects = self
                .engines
                .get_mut(&to)
                .unwrap()
                .handle(Input::Message { from, message });
            self.route(to, effects);
        }
        panic!("cluster did not settle");
    }

    /// Report application for every requested Apply effect.
    fn apply(&mut self, id: NodeId) {
        let targets = self
            .log
            .iter()
            .filter_map(|(from, effect)| match effect {
                Effect::Apply { through } if *from == id => Some(*through),
                _ => None,
            })
            .collect::<Vec<_>>();
        for through in targets {
            let engine = self.engines.get_mut(&id).unwrap();
            if engine
                .applied()
                .is_none_or(|applied| applied.index < through.index)
            {
                let effects = engine.handle(Input::Applied { through });
                self.route(id, effects);
            }
        }
    }

    fn fire(&mut self, id: u64, kind: TimerKind) {
        let generation = self.timers[&(node(id), kind)];
        self.input(id, Input::Timer { kind, generation });
    }

    fn elect(&mut self, id: u64) {
        self.fire(id, TimerKind::Election);
        self.settle();
        assert!(self.engine(id).is_leader(), "node {id} was not elected");
    }

    fn leaders(&self) -> Vec<(Term, NodeId)> {
        self.engines
            .values()
            .filter(|engine| engine.is_leader())
            .map(|engine| (engine.term(), engine.id()))
            .collect()
    }

    fn effects_of(&self, id: u64) -> impl Iterator<Item = &Effect> {
        self.log
            .iter()
            .filter(move |(from, _)| *from == node(id))
            .map(|(_, effect)| effect)
    }
}

#[test]
fn single_voter_elects_commits_and_applies_after_durability() {
    let mut cluster = Cluster::new(&[1], &[]);
    cluster.holding.insert(node(1));
    cluster.fire(1, TimerKind::Election);
    cluster.settle();
    // The self-vote is not counted until its hard state is durable.
    assert!(!cluster.engine(1).is_leader());
    cluster.holding.clear();
    cluster.settle();
    assert!(cluster.engine(1).is_leader());
    let effects = cluster.input(
        1,
        Input::Propose {
            token: 7,
            payload: b"a".to_vec(),
        },
    );
    let Some(Effect::Proposed { identity, .. }) = effects
        .iter()
        .find(|effect| matches!(effect, Effect::Proposed { .. }))
    else {
        panic!("proposal not accepted: {effects:?}");
    };
    let identity = *identity;
    assert!(cluster.engine(1).commit().unwrap().index < identity.index);
    cluster.settle();
    assert_eq!(cluster.engine(1).commit(), Some(identity));
    assert_eq!(cluster.engine(1).applied(), Some(identity));
}

#[test]
fn three_voters_elect_one_leader_and_replicate() {
    let mut cluster = Cluster::new(&[1, 2, 3], &[]);
    cluster.elect(1);
    assert_eq!(cluster.leaders(), vec![(Term(1), node(1))]);
    cluster.input(
        1,
        Input::Propose {
            token: 1,
            payload: b"x".to_vec(),
        },
    );
    cluster.settle();
    let commit = cluster.engine(1).commit().unwrap();
    for id in [2, 3] {
        cluster.fire(1, TimerKind::Heartbeat);
        cluster.settle();
        assert_eq!(cluster.engine(id).commit(), Some(commit));
        assert_eq!(cluster.engine(id).last_log(), cluster.engine(1).last_log());
    }
}

#[test]
fn follower_reply_waits_for_durable_append() {
    let mut cluster = Cluster::new(&[1, 2, 3], &[]);
    cluster.elect(1);
    cluster.holding.insert(node(2));
    cluster.holding.insert(node(3));
    cluster.input(
        1,
        Input::Propose {
            token: 1,
            payload: b"x".to_vec(),
        },
    );
    cluster.settle();
    let proposed = cluster.engine(1).last_log().unwrap();
    // Followers hold the entry in memory but have not acknowledged it.
    assert!(cluster.engine(1).commit().unwrap().index < proposed.index);
    cluster.holding.clear();
    cluster.settle();
    assert_eq!(cluster.engine(1).commit(), Some(proposed));
}

#[test]
fn vote_is_granted_once_per_term_and_requires_fresh_log() {
    let mut cluster = Cluster::new(&[1, 2, 3], &[]);
    cluster.elect(1);
    cluster.input(
        1,
        Input::Propose {
            token: 1,
            payload: b"x".to_vec(),
        },
    );
    cluster.settle();
    // A stale candidate with an older log cannot win.
    let stale = Message::Vote {
        term: Term(5),
        last_log: None,
    };
    let effects = cluster.input(
        2,
        Input::Message {
            from: node(3),
            message: stale,
        },
    );
    cluster.settle();
    let granted = cluster.log.iter().any(|(from, effect)| {
        *from == node(2)
            && matches!(
                effect,
                Effect::Send {
                    message: Message::VoteReply {
                        granted: true,
                        term: Term(5)
                    },
                    ..
                }
            )
    });
    assert!(!granted, "{effects:?}");
    assert_eq!(cluster.engine(2).term(), Term(5));
}

#[test]
fn leader_failover_preserves_committed_entries_and_repairs_divergent_suffix() {
    let mut cluster = Cluster::new(&[1, 2, 3], &[]);
    cluster.elect(1);
    cluster.input(
        1,
        Input::Propose {
            token: 1,
            payload: b"committed".to_vec(),
        },
    );
    cluster.settle();
    let committed = cluster.engine(1).commit().unwrap();
    // Leader 1 appends an entry nobody else receives, then is partitioned.
    cluster.down.insert(node(1));
    cluster.input(
        1,
        Input::Propose {
            token: 2,
            payload: b"lost".to_vec(),
        },
    );
    cluster.settle();
    cluster.elect(2);
    cluster.input(
        2,
        Input::Propose {
            token: 3,
            payload: b"new".to_vec(),
        },
    );
    cluster.settle();
    // Heal: the old leader steps down and its uncommitted suffix is replaced.
    cluster.down.clear();
    cluster.fire(2, TimerKind::Heartbeat);
    cluster.settle();
    cluster.fire(2, TimerKind::Heartbeat);
    cluster.settle();
    assert!(!cluster.engine(1).is_leader());
    assert_eq!(cluster.engine(1).last_log(), cluster.engine(2).last_log());
    assert_eq!(
        cluster
            .engine(1)
            .entry(committed.index)
            .map(|entry| entry.identity),
        Some(committed)
    );
    let replaced = cluster
        .engine(1)
        .entry(LogIndex(committed.index.0 + 1))
        .unwrap();
    assert_eq!(replaced.identity.term, Term(2));
}

#[test]
fn stale_timers_and_self_messages_are_ignored() {
    let mut cluster = Cluster::new(&[1, 2, 3], &[]);
    let before = cluster.engine(1).term();
    cluster.input(
        1,
        Input::Timer {
            kind: TimerKind::Election,
            generation: 0,
        },
    );
    assert_eq!(cluster.engine(1).term(), before);
    let effects = cluster.input(
        1,
        Input::Message {
            from: node(1),
            message: Message::Vote {
                term: Term(9),
                last_log: None,
            },
        },
    );
    assert!(matches!(effects[..], [Effect::ProtocolViolation { .. }]));
}

#[test]
fn learner_never_campaigns_and_is_promoted_through_joint_consensus() {
    let mut cluster = Cluster::new(&[1, 2, 3], &[4]);
    cluster.fire(4, TimerKind::Election);
    cluster.settle();
    assert_eq!(cluster.engine(4).term(), Term(0));
    cluster.elect(1);
    cluster.fire(1, TimerKind::Heartbeat);
    cluster.settle();
    let effects = cluster.input(
        1,
        Input::ChangeMembership {
            token: 9,
            target: membership(&[1, 2, 4], &[]),
        },
    );
    assert!(
        effects
            .iter()
            .any(|effect| matches!(effect, Effect::MembershipProposed { token: 9, .. })),
        "{effects:?}"
    );
    // The joint entry is effective immediately and requires both majorities.
    let joint = cluster.engine(1).effective_membership().unwrap();
    assert_eq!(joint.membership.configurations().len(), 2);
    cluster.settle();
    cluster.fire(1, TimerKind::Heartbeat);
    cluster.settle();
    let final_membership = cluster.engine(1).committed_membership().unwrap();
    assert_eq!(final_membership.membership.configurations().len(), 1);
    assert_eq!(
        final_membership.membership.configurations()[0],
        [1, 2, 4].into_iter().map(node).collect()
    );
    assert!(!final_membership.membership.nodes().contains_key(&node(3)));
}

#[test]
fn a_leader_that_restarts_before_sending_a_voter_change_is_elected_by_the_new_voter() {
    // A single voter with a learner logs the change that makes the learner a
    // voter, and restarts before the learner has it.
    let mut cluster = Cluster::new(&[1], &[2]);
    let mut leader = founded(&[1], &[2]);
    leader.hard_state = HardState {
        term: Term(1),
        voted_for: Some(node(1)),
    };
    leader.entries.push(Entry {
        identity: LogIdentity {
            term: Term(1),
            leader: node(1),
            index: LogIndex(1),
        },
        payload: EntryPayload::Membership(membership(&[1, 2], &[])),
    });
    let (engine, effects) = Engine::recover(node(1), Config::default(), leader).unwrap();
    cluster.engines.insert(node(1), engine);
    cluster.route(node(1), effects);

    cluster.elect(1);
    cluster.settle();
    assert!(cluster.engine(1).is_leader());
    let known = cluster.engine(2).effective_membership().unwrap();
    assert_eq!(
        known.membership.configurations(),
        membership(&[1, 2], &[]).configurations()
    );
}

#[test]
fn removed_leader_steps_down_after_final_configuration_commits() {
    let mut cluster = Cluster::new(&[1, 2, 3, 4], &[]);
    cluster.elect(1);
    cluster.fire(1, TimerKind::Heartbeat);
    cluster.settle();
    cluster.input(
        1,
        Input::ChangeMembership {
            token: 1,
            target: membership(&[2, 3, 4], &[]),
        },
    );
    cluster.settle();
    cluster.fire(1, TimerKind::Heartbeat);
    cluster.settle();
    assert!(!cluster.engine(1).is_leader());
    let committed = cluster.engine(2).committed_membership();
    assert_eq!(
        committed.map(|m| m.membership.configurations()[0].clone()),
        Some([2, 3, 4].into_iter().map(node).collect())
    );
}

/// A leader takes itself out, and only its own log has the new voters when it loses its quorum. The
/// other cannot be elected without the one with the newer log, which leads once more to finish.
#[test]
fn a_leader_that_fails_while_it_removes_itself_finishes_that_later() {
    let mut cluster = Cluster::new(&[1, 2], &[]);
    cluster.elect(1);
    cluster.heartbeat(1);
    cluster.settle();
    let target = membership(&[2], &[]);
    let alone = target.configurations().to_vec();
    cluster.holding.insert(node(2));
    cluster.input(1, Input::ChangeMembership { token: 1, target });
    cluster.settle();
    // Node 2 has the step before, and hears nothing of the new voters.
    cluster.slow = Some(node(2));
    cluster.holding.clear();
    cluster.settle();
    let voters = |membership: Option<StoredMembership>| {
        membership.map(|stored| stored.membership.configurations().to_vec())
    };
    assert_eq!(
        voters(cluster.engine(1).effective_membership()),
        Some(alone.clone())
    );
    cluster.late.clear();
    cluster.slow = None;
    cluster.down.insert(node(2));
    while cluster.engine(1).is_leader() {
        cluster.heartbeat(1);
        cluster.settle();
    }
    cluster.down.clear();

    cluster.fire(2, TimerKind::Election);
    cluster.settle();
    assert_eq!(cluster.leaders(), [], "its log is behind");
    cluster.fire(1, TimerKind::Election);
    cluster.settle();
    assert_eq!(
        voters(cluster.engine(2).committed_membership()),
        Some(alone)
    );
    assert!(!cluster.engine(1).is_leader(), "it is out");
    cluster.elect(2);
    // It knows that it is out, and stays quiet.
    let term = cluster.engine(1).term();
    cluster.fire(1, TimerKind::Election);
    assert_eq!(cluster.engine(1).term(), term);
}

#[test]
fn membership_change_rejected_until_learner_caught_up_and_while_in_progress() {
    let mut cluster = Cluster::new(&[1, 2, 3], &[4]);
    cluster.elect(1);
    cluster.down.insert(node(4));
    for token in 0..100 {
        cluster.input(
            1,
            Input::Propose {
                token,
                payload: vec![1],
            },
        );
    }
    cluster.settle();
    let effects = cluster.input(
        1,
        Input::ChangeMembership {
            token: 500,
            target: membership(&[1, 2, 3, 4], &[]),
        },
    );
    assert!(effects.contains(&Effect::Rejected {
        token: 500,
        reason: Rejection::LearnerNotCaughtUp(node(4)),
    }));
    let effects = cluster.input(
        1,
        Input::ChangeMembership {
            token: 501,
            target: membership(&[1, 2], &[]),
        },
    );
    assert!(
        effects
            .iter()
            .any(|e| matches!(e, Effect::MembershipProposed { token: 501, .. }))
    );
    let effects = cluster.input(
        1,
        Input::ChangeMembership {
            token: 502,
            target: membership(&[1, 2, 3], &[]),
        },
    );
    assert!(effects.contains(&Effect::Rejected {
        token: 502,
        reason: Rejection::MembershipChangeInProgress,
    }));
}

#[test]
fn linearizable_read_waits_for_quorum_confirmation_and_application() {
    let mut cluster = Cluster::new(&[1, 2, 3], &[]);
    cluster.elect(1);
    cluster.down.insert(node(2));
    cluster.down.insert(node(3));
    let effects = cluster.input(1, Input::Read { token: 4 });
    cluster.settle();
    assert!(
        !effects
            .iter()
            .any(|e| matches!(e, Effect::ReadReady { .. }))
    );
    assert!(
        !cluster
            .effects_of(1)
            .any(|e| matches!(e, Effect::ReadReady { token: 4, .. }))
    );
    cluster.down.clear();
    cluster.fire(1, TimerKind::Heartbeat);
    cluster.settle();
    assert!(
        cluster
            .effects_of(1)
            .any(|e| matches!(e, Effect::ReadReady { token: 4, .. }))
    );
}

#[test]
fn read_before_current_term_commit_and_on_follower_is_rejected() {
    let mut cluster = Cluster::new(&[1, 2, 3], &[]);
    let effects = cluster.input(2, Input::Read { token: 1 });
    assert!(matches!(
        effects[..],
        [Effect::Rejected {
            reason: Rejection::NotLeader { .. },
            ..
        }]
    ));
    cluster.holding.extend([node(2), node(3)]);
    cluster.fire(1, TimerKind::Election);
    cluster.settle();
    cluster.holding.clear();
    cluster.settle();
    assert!(cluster.engine(1).is_leader());
}

#[test]
fn lagging_follower_receives_snapshot_after_compaction() {
    let mut cluster = Cluster::new(&[1, 2, 3], &[]);
    cluster.elect(1);
    cluster.down.insert(node(3));
    for token in 0..10 {
        cluster.input(
            1,
            Input::Propose {
                token,
                payload: token.to_le_bytes().to_vec(),
            },
        );
    }
    cluster.settle();
    let applied = cluster.engine(1).applied().unwrap();
    let membership = cluster.engine(1).committed_membership().unwrap();
    cluster.input(
        1,
        Input::Compacted {
            through: applied,
            membership: membership.clone(),
        },
    );
    cluster.down.clear();
    cluster.fire(1, TimerKind::Heartbeat);
    cluster.settle();
    let snapshot = cluster.effects_of(1).find_map(|effect| match effect {
        Effect::SendSnapshot { to, term, seq } if *to == node(3) => Some((*term, *seq)),
        _ => None,
    });
    let (term, seq) = snapshot.expect("leader requested a snapshot transfer");
    // The driver transfers the staged bytes and delivers the boundary.
    cluster.messages.push_back((
        node(1),
        node(3),
        Message::Snapshot {
            term,
            seq,
            last_included: applied,
            membership,
        },
    ));
    cluster.settle();
    cluster.fire(1, TimerKind::Heartbeat);
    cluster.settle();
    assert_eq!(cluster.engine(3).last_log(), cluster.engine(1).last_log());
    assert_eq!(cluster.engine(3).commit(), cluster.engine(1).commit());
}

#[test]
fn persist_failure_stops_the_authority() {
    let mut cluster = Cluster::new(&[1, 2, 3], &[]);
    cluster.input(1, Input::PersistFailed { id: 1 });
    assert_eq!(cluster.engine(1).stopped(), Some(StopReason::PersistFailed));
    let effects = cluster.input(1, Input::Read { token: 1 });
    assert!(matches!(effects[..], [Effect::Stopped { .. }]));
}

#[test]
fn recovery_rejects_incoherent_positions() {
    let mut recovered = founded(&[1], &[]);
    recovered.applied = Some(LogIdentity {
        term: Term(3),
        leader: node(1),
        index: LogIndex(9),
    });
    assert_eq!(
        Engine::recover(node(1), Config::default(), recovered).err(),
        Some(RecoveryError::InvalidPositions)
    );
}

#[test]
fn heartbeat_is_sent_even_when_the_pipeline_is_full() {
    let mut cluster = Cluster::new(&[1, 2, 3], &[]);
    cluster.elect(1);
    cluster.down.insert(node(2));
    for token in 0..20 {
        cluster.input(
            1,
            Input::Propose {
                token,
                payload: vec![0; 10],
            },
        );
    }
    cluster.messages.clear();
    let effects = cluster.input(
        1,
        Input::Timer {
            kind: TimerKind::Heartbeat,
            generation: cluster.timers[&(node(1), TimerKind::Heartbeat)],
        },
    );
    let to_two = effects
        .iter()
        .filter(|effect| matches!(effect, Effect::Send { to, .. } if *to == node(2)))
        .count();
    assert!(to_two >= 1, "{effects:?}");
}

#[test]
fn deposed_leader_rearms_its_election_deadline() {
    let mut cluster = Cluster::new(&[1, 2, 3], &[]);
    cluster.elect(1);
    // A vote request with a higher term deposes the leader without a grant
    // (the candidate's log is stale), and the deposed leader must be able to
    // campaign again.
    let effects = cluster.input(
        1,
        Input::Message {
            from: node(3),
            message: Message::Vote {
                term: Term(9),
                last_log: None,
            },
        },
    );
    assert!(!cluster.engine(1).is_leader());
    assert!(
        effects.iter().any(|effect| matches!(
            effect,
            Effect::SetTimer {
                kind: TimerKind::Election,
                ..
            }
        )),
        "{effects:?}"
    );
}

#[test]
fn leader_without_quorum_pushes_back_instead_of_growing_its_log() {
    let mut cluster = Cluster::new(&[1, 2, 3], &[]);
    cluster.elect(1);
    let limit = Config::default().max_uncommitted;
    // Isolated: nothing it appends can commit.
    cluster.down.insert(node(2));
    cluster.down.insert(node(3));
    let mut backpressure = 0;
    for token in 0..limit + 10 {
        let effects = cluster.input(
            1,
            Input::Propose {
                token,
                payload: vec![1],
            },
        );
        if effects.contains(&Effect::Rejected {
            token,
            reason: Rejection::Backpressure,
        }) {
            backpressure += 1;
        }
    }
    cluster.settle();
    let engine = cluster.engine(1);
    let uncommitted = engine.last_log().unwrap().index.0 - engine.commit().unwrap().index.0;
    assert_eq!(uncommitted, limit);
    assert!(backpressure >= 10);
}

/// Every message the leader sent to `to` in `effects`.
fn sends_to(effects: &[Effect], to: NodeId) -> Vec<Message> {
    effects
        .iter()
        .filter_map(|effect| match effect {
            Effect::Send { to: peer, message } if *peer == to => Some(message.clone()),
            _ => None,
        })
        .collect()
}

impl Cluster {
    fn heartbeat(&mut self, id: u64) -> Vec<Effect> {
        let generation = self.timers[&(node(id), TimerKind::Heartbeat)];
        self.input(
            id,
            Input::Timer {
                kind: TimerKind::Heartbeat,
                generation,
            },
        )
    }

    /// Delivers `message` from the leader to `to` and returns `to`'s reply once durable.
    fn exchange(&mut self, to: u64, message: Message) -> Message {
        self.messages.clear();
        self.input(
            to,
            Input::Message {
                from: node(1),
                message,
            },
        );
        while let Some(max) = self
            .held
            .remove(&node(to))
            .and_then(|held| held.into_iter().max())
        {
            let effects = self
                .engines
                .get_mut(&node(to))
                .unwrap()
                .handle(Input::Persisted { id: max });
            self.route(node(to), effects);
        }
        let reply = self
            .messages
            .iter()
            .find(|(from, peer, _)| *from == node(to) && *peer == node(1))
            .map(|(_, _, message)| message.clone())
            .expect("the follower replies");
        self.messages.clear();
        reply
    }
}

#[test]
fn a_conflict_reply_that_arrives_after_its_probe_was_replaced_still_moves_the_probe() {
    // A follower behind a link whose round trip outlasts the heartbeat interval: while
    // the leader probes it, each heartbeat replaces the probe before its reply arrives.
    // The late conflict hint must still be used, or the leader keeps the replaced probe's
    // position and the follower never catches up.
    // A learner that missed the leader's first probes, as a node joining over such a
    // link does.
    let mut cluster = Cluster::new(&[1, 3], &[2]);
    cluster.down.insert(node(2));
    cluster.elect(1);
    for token in 0..3 {
        cluster.input(
            1,
            Input::Propose {
                token,
                payload: b"x".to_vec(),
            },
        );
    }
    cluster.settle();
    cluster.down.clear();
    cluster.messages.clear();
    // It joined with an empty log, as a node enrolled into a running cluster does.
    let (empty, _) = Engine::recover(
        node(2),
        Config::default(),
        Recovered {
            hard_state: HardState {
                term: Term(0),
                voted_for: None,
            },
            snapshot: None,
            entries: Vec::new(),
            commit: None,
            applied: None,
        },
    )
    .unwrap();
    cluster.engines.insert(node(2), empty);

    let replaced = sends_to(&cluster.heartbeat(1), node(2)).remove(0);
    // The next heartbeat replaces the probe before its reply arrives.
    assert_ne!(sends_to(&cluster.heartbeat(1), node(2)), Vec::new());
    cluster.messages.clear();
    let late = cluster.exchange(2, replaced);
    assert!(
        matches!(
            late,
            Message::AppendReply {
                outcome: AppendReplyOutcome::Conflict { .. },
                ..
            }
        ),
        "{late:?}"
    );
    let effects = cluster.input(
        1,
        Input::Message {
            from: node(2),
            message: late,
        },
    );
    assert_ne!(
        sends_to(&effects, node(2)),
        Vec::new(),
        "the late hint was dropped"
    );
    cluster.settle();
    assert_eq!(cluster.engine(2).last_log(), cluster.engine(1).last_log());
}

/// The election range a node's latest election deadline was drawn from.
fn election_range(cluster: &Cluster, id: u64) -> (Duration, Duration) {
    cluster
        .effects_of(id)
        .filter_map(|effect| match effect {
            Effect::SetTimer {
                kind: TimerKind::Election,
                min,
                max,
                ..
            } => Some((*min, *max)),
            _ => None,
        })
        .last()
        .expect("an election deadline was armed")
}

#[test]
fn campaigns_widen_the_election_range_until_leadership_is_steady() {
    let configured = Config::default().election_timeout;
    let scaled = |factor: u32| (configured.0 * factor, configured.1 * factor);
    let mut cluster = Cluster::new(&[1, 2, 3], &[]);
    // Node 1's vote requests are never answered.
    cluster.down.insert(node(2));
    cluster.down.insert(node(3));
    // The first campaign keeps the configured range; each one after it
    // doubles it, up to eight times.
    for factor in [1, 2, 4, 8, 8] {
        cluster.fire(1, TimerKind::Election);
        cluster.settle();
        assert!(!cluster.engine(1).is_leader());
        assert_eq!(election_range(&cluster, 1), scaled(factor));
    }
    // Node 2 leads: hearing from a leader does not narrow node 1's range at
    // once, or one quiet moment would restart the churn.
    cluster.down.clear();
    cluster.fire(2, TimerKind::Election);
    cluster.settle();
    if !cluster.engine(2).is_leader() {
        // Node 1's higher term refused it; node 2 campaigns again above it.
        cluster.elect(2);
    }
    assert_eq!(election_range(&cluster, 1), scaled(8));
    // Each run of steady rounds narrows it by one doubling.
    for factor in [4, 2, 1] {
        for _ in 0..ELECTION_BACKOFF_DECAY {
            cluster.fire(2, TimerKind::Heartbeat);
            cluster.settle();
        }
        assert_eq!(election_range(&cluster, 1), scaled(factor));
    }
}

#[test]
fn a_leader_that_no_quorum_answers_steps_down() {
    let mut cluster = Cluster::new(&[1, 2, 3], &[]);
    cluster.elect(1);
    let config = Config::default();
    let patience = config.election_timeout.1.as_millis() * 3;
    let rounds = patience.div_ceil(config.heartbeat_interval.as_millis()) + 1;
    // One voter that answers is enough, for any time.
    cluster.down.insert(node(3));
    for _ in 0..rounds * 3 {
        cluster.heartbeat(1);
        cluster.settle();
    }
    assert!(cluster.engine(1).is_leader());

    cluster.down.insert(node(2));
    let mut last = Vec::new();
    for _ in 0..rounds * 2 {
        assert!(cluster.engine(1).is_leader());
        last = cluster.heartbeat(1);
        cluster.settle();
        if !cluster.engine(1).is_leader() {
            break;
        }
    }
    assert!(!cluster.engine(1).is_leader());
    assert_eq!(cluster.engine(1).leader_hint(), None);
    // Its heartbeats end, which kept the others from an election, and it can campaign again.
    assert!(sends_to(&last, node(2)).is_empty(), "{last:?}");
    let campaigns = |effect: &Effect| matches!(effect, Effect::SetTimer { kind, .. } if *kind == TimerKind::Election);
    assert!(last.iter().any(campaigns), "{last:?}");
}

/// A loaded host or a slow disk: from some moment on the answers come after two seconds, and later
/// still as time goes on, but they come.
#[test]
fn a_leader_that_is_answered_late_goes_on() {
    let interval = Config::default().heartbeat_interval;
    // Whenever it begins, between two looks at who answered.
    for prompt in 0..60 {
        let mut cluster = Cluster::new(&[1, 2, 3], &[]);
        cluster.elect(1);
        let term = cluster.engine(1).term();
        for _ in 0..prompt {
            cluster.heartbeat(1);
            cluster.settle();
        }
        cluster.slow = Some(node(1));
        let mut under_way = VecDeque::new();
        for beat in 0..1_000_u32 {
            cluster.heartbeat(1);
            cluster.settle();
            assert!(
                cluster.engine(1).is_leader(),
                "gave up at heartbeat {beat} after {prompt}"
            );
            // Up to six seconds, more than it ever waits for a quorum.
            let takes = Duration::from_millis(2_000 + u64::from(beat) * 4);
            let now = interval * beat;
            under_way.extend(cluster.late.drain(..).map(|late| (now + takes, late)));
            while let Some((_, (from, _, message))) = under_way.pop_front_if(|(at, _)| *at <= now) {
                cluster.input(1, Input::Message { from, message });
            }
        }
        assert_eq!(cluster.engine(1).term(), term);
    }
}

/// Of three voters one is lost, and the other gets a snapshot: while that moves, it answers
/// nothing else.
#[test]
fn a_leader_whose_only_other_voter_receives_a_snapshot_goes_on() {
    let mut cluster = Cluster::new(&[1, 2, 3], &[]);
    cluster.elect(1);
    cluster.down.insert(node(3));
    let payload = b"missed".to_vec();
    cluster.input(1, Input::Propose { token: 1, payload });
    cluster.settle();
    let through = cluster.engine(1).applied().unwrap();
    let membership = cluster.engine(1).committed_membership().unwrap();
    cluster.input(
        1,
        Input::Compacted {
            through,
            membership,
        },
    );
    cluster.down = BTreeSet::from([node(2)]);
    cluster.heartbeat(1);
    cluster.settle();
    let sending = |effect: &Effect| match effect {
        Effect::SendSnapshot { to, seq, .. } if *to == node(3) => Some(*seq),
        _ => None,
    };
    let seq = cluster.effects_of(1).find_map(sending).expect("a transfer");

    let config = Config::default();
    let patience = config.election_timeout.1 * 3;
    let beats = patience.div_duration_f64(config.heartbeat_interval).ceil();
    let within = |beat: u32| f64::from(beat) < beats * 4.0;
    for beat in (0..).take_while(|beat| within(*beat)) {
        cluster.heartbeat(1);
        cluster.settle();
        assert!(cluster.engine(1).is_leader(), "gave up at heartbeat {beat}");
        // A part each 1.5 seconds.
        if beat % 20 == 0 {
            let peer = node(3);
            cluster.input(1, Input::SnapshotMoved { peer, seq });
        }
    }
    // It stands still, and so must the leader.
    for _ in (0..).take_while(|beat| within(*beat)) {
        if !cluster.engine(1).is_leader() {
            return;
        }
        cluster.heartbeat(1);
        cluster.settle();
    }
    panic!("it leads without a quorum");
}

#[test]
fn a_removed_voter_does_not_depose_the_leader() {
    let mut cluster = Cluster::new(&[1, 2, 3, 4], &[]);
    cluster.elect(1);
    let term = cluster.engine(1).hard_state().term;
    // It hears nothing of its removal.
    cluster.down.insert(node(4));
    cluster.input(
        1,
        Input::ChangeMembership {
            token: 1,
            target: membership(&[1, 2, 3], &[]),
        },
    );
    cluster.settle();
    cluster.heartbeat(1);
    cluster.settle();
    cluster.down.remove(&node(4));
    for _ in 0..3 {
        cluster.fire(4, TimerKind::Election);
        cluster.settle();
    }
    assert!(cluster.engine(4).hard_state().term > term);
    for voter in 1..=3 {
        let engine = cluster.engine(voter);
        assert_eq!(engine.hard_state().term, term);
        assert_eq!(engine.leader_hint(), Some(node(1)));
    }
}

/// Voters 1 and 2 are lost. Of those left only 5, which just joined, has the newest entry, and 4
/// has not heard that 5 joined: 5 still wins its vote.
#[test]
fn a_new_voter_leads_with_the_vote_of_one_that_does_not_know_it() {
    let mut cluster = Cluster::new(&[1, 2, 3, 4], &[5]);
    cluster.elect(1);
    cluster.down.insert(node(4));
    let target = membership(&[1, 2, 3, 4, 5], &[]);
    cluster.input(1, Input::ChangeMembership { token: 1, target });
    for _ in 0..3 {
        cluster.settle();
        cluster.heartbeat(1);
    }
    cluster.settle();
    cluster.down.insert(node(3));
    let payload = b"newest".to_vec();
    cluster.input(1, Input::Propose { token: 2, payload });
    cluster.settle();
    cluster.down = BTreeSet::from([node(1), node(2)]);

    // It hears no leader, but its log is too old to win.
    cluster.fire(4, TimerKind::Election);
    cluster.settle();
    for _ in 0..2 {
        cluster.fire(5, TimerKind::Election);
        cluster.settle();
    }
    assert!(cluster.engine(5).is_leader());
}
