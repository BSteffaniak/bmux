//! When a candidate stands again after a split vote.
//!
//! Two nodes that stand in the same term each vote for themselves, so it may go to neither. If
//! each then waits for a whole election deadline, and for up to twice that after the next split,
//! the cluster is without a leader for so long that typed input is refused. The split shows as
//! soon as the refusals arrive, though. Of the nodes that stand, the one that ranks before another
//! then stands again after a few times what asking for votes just took, and the last one keeps its
//! deadline: if the first is slow or fell asleep, that one stands when it would have anyway. As a
//! node only stands early when another stood with it, one that is cut off never does.
//!
//! This only brings an election deadline forward. The engine takes a deadline that passes at any
//! time, so a term still has one vote of each node, durable before it is told, and the rule about
//! logs still decides who can get it.

use crate::consensus_engine::{Engine, Message};
use crate::consensus_model::{LogIdentity, Term};
use crate::membership::NodeId;
use std::cmp::Ordering;
use std::collections::BTreeSet;
use std::time::Duration;

/// Votes may take longer the next time than an answer this quick lets expect. There is no longest
/// time: the election deadline is that, and each term is measured anew, so a time from before this
/// machine slept or changed its network is gone with its term.
const SHORTEST: Duration = Duration::from_millis(50);

/// The shortest and the longest time from now after which a candidate stands again, unless its
/// election deadline passes first.
pub type Wait = (Duration, Duration);

/// What a node learned about the term it stands in.
#[derive(Debug, Default)]
pub struct SplitVote {
    term: Option<Term>,
    /// Those that stand in this term too, with an older log, or with one as new and a lower id.
    behind: BTreeSet<NodeId>,
    /// Those that refused this node.
    refused: BTreeSet<NodeId>,
    /// How long the first refusal took.
    took: Duration,
    wait: Option<Wait>,
}

impl SplitVote {
    /// This node stands in `term`.
    pub fn stands(&mut self, term: Term) {
        *self = Self {
            term: Some(term),
            ..Self::default()
        };
    }

    /// `engine` is about to be told `message`, `took` after this node stood last.
    /// Returns the new time to wait, if it changes.
    pub fn hears(
        &mut self,
        engine: &Engine,
        from: NodeId,
        message: &Message,
        took: Duration,
    ) -> Option<Wait> {
        if self.term != Some(engine.term()) || engine.leader_hint().is_some() {
            return None;
        }
        match message {
            Message::Vote { term, last_log } if *term == engine.term() => {
                // Any two that compare each other agree on which of them gives way.
                let newer = LogIdentity::compare_freshness(engine.last_log(), *last_log);
                if newer.then(engine.id().cmp(&from)) == Ordering::Greater {
                    self.behind.insert(from);
                }
            }
            Message::VoteReply {
                term,
                granted: false,
            } if *term == engine.term() => {
                if self.refused.is_empty() {
                    self.took = took.max(SHORTEST);
                }
                self.refused.insert(from);
            }
            _ => return None,
        }
        self.decide()
    }

    fn decide(&mut self) -> Option<Wait> {
        if self.refused.is_empty() || self.behind.is_empty() {
            return None;
        }
        let wait = if self.refused.is_subset(&self.behind) {
            (self.took, self.took * 3)
        } else {
            // Another voter chose somebody, who may have won: that is heard of by then.
            (self.took * 3, self.took * 5)
        };
        if self.wait == Some(wait) {
            return None;
        }
        self.wait = Some(wait);
        self.wait
    }
}
