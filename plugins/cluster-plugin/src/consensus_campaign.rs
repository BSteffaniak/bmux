//! When a node campaigns before its election deadline.
//!
//! After a leader is gone only a voter with the newest log can lead. If its deadline is widened by
//! campaigns that failed, another one keeps campaigning before it, at ever higher terms and
//! without a chance. The voter that refuses such a candidate therefore campaigns soon, but not
//! before it would have heard that the candidate won with the votes of others: that takes a round
//! trip after the refusal, and over a slow link more than the shortest election timeout.
//! Campaigning before that takes the lead from every candidate that wins, and a cluster whose
//! machines are far apart then never settles.
//!
//! This only brings an election deadline forward. The engine takes a deadline that passes at any
//! time, so neither the one vote of a node in a term nor the rule about logs depends on it.

use crate::consensus_engine::{Engine, Message};
use crate::consensus_model::LogIdentity;
use crate::membership::NodeId;
use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::time::Duration;

/// A quicker answer does not let expect that the next ones are as quick.
const SHORTEST: Duration = Duration::from_millis(50);

/// By how much those that refuse the same candidate campaign apart from one another.
const APART: Duration = Duration::from_secs(1);

/// The shortest and the longest time from now after which a node campaigns, unless its election
/// deadline passes first.
pub type Wait = (Duration, Duration);

/// How long each peer took over its latest answer.
///
/// There is no longest time worth having here: the election deadline is that. A time from before
/// this machine slept, or from another network, lasts until the peer's next answer. If it was
/// long the deadline stays as it is, and if it was short the campaign it brings about measures
/// anew.
#[derive(Debug, Default)]
pub struct RoundTrips(BTreeMap<NodeId, Duration>);

impl RoundTrips {
    pub fn answered(&mut self, peer: NodeId, took: Duration) {
        self.0.insert(peer, took);
    }

    /// When this node campaigns, if it just refused the vote that `candidate` asked for in
    /// `message` because its own log is newer. `engine` has handled that message.
    ///
    /// Nothing changes if it voted for another node in that term, knows a leader, or never heard
    /// an answer of the candidate, as one that is cut off.
    pub fn after_refusing(
        &self,
        engine: &Engine,
        candidate: NodeId,
        message: &Message,
    ) -> Option<Wait> {
        let Message::Vote { term, last_log } = message else {
            return None;
        };
        let refused = *term == engine.term()
            && engine.hard_state().voted_for.is_none()
            && engine.leader_hint().is_none()
            && LogIdentity::compare_freshness(*last_log, engine.last_log()) == Ordering::Less;
        let trip = (*self.0.get(&candidate)?).max(SHORTEST);
        refused.then_some((trip * 2, trip * 3 + APART))
    }
}
