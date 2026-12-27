//! What clients saw, and whether one correct cluster could have answered it.
//!
//! Every write is a compare-and-set of one register (a workspace's name) with a value no other
//! write has. The cluster numbers what it applies with one revision for its whole state, and an
//! acknowledged write names its own, so the order of everything is known and nothing has to be
//! searched: a history is linearizable exactly if that order agrees with real time and every
//! answer is the one the order gives.
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Bound::{Excluded, Included};

pub type Key = usize;
/// Names one write, and is the value it stores.
pub type WriteId = u64;

/// A register as a read shows it: its value and the revision it was written at.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Register {
    pub value: WriteId,
    pub revision: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Acknowledged, applied at this revision.
    Applied(u64),
    /// Refused because the register is at this revision, not the expected one: never applied.
    Conflict(u64),
    /// No answer that says. It may have been applied, or be later.
    Unknown,
}

#[derive(Clone, Debug)]
pub enum Action {
    Write {
        id: WriteId,
        key: Key,
        expected: u64,
        outcome: Outcome,
    },
    /// An acknowledged write sent once more: its first outcome is the only right answer.
    Repeat { id: WriteId, outcome: Outcome },
    /// All registers at one revision of the state.
    Read {
        revision: u64,
        registers: BTreeMap<Key, Register>,
        /// Only a linearizable read promises to be recent.
        linearizable: bool,
    },
}

/// One operation, from before its first request to after its last answer.
#[derive(Clone, Debug)]
pub struct Operation {
    pub invoked: u64,
    pub completed: u64,
    pub action: Action,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Verified {
    pub acknowledged: usize,
    pub refused: usize,
    /// Writes without an answer that a later answer shows to be applied.
    pub unknown_applied: usize,
    pub unknown: usize,
    pub repeats: usize,
    pub linearizable_reads: usize,
    pub stale_reads: usize,
}

impl std::ops::AddAssign for Verified {
    fn add_assign(&mut self, other: Self) {
        self.acknowledged += other.acknowledged;
        self.refused += other.refused;
        self.unknown_applied += other.unknown_applied;
        self.unknown += other.unknown;
        self.repeats += other.repeats;
        self.linearizable_reads += other.linearizable_reads;
        self.stale_reads += other.stale_reads;
    }
}

struct Write {
    key: Key,
    expected: u64,
    outcome: Outcome,
    invoked: u64,
}

struct Checker<'a> {
    history: &'a [Operation],
    writes: BTreeMap<WriteId, Write>,
    /// The writes known to be applied, by register and revision.
    applied: BTreeMap<Key, BTreeMap<u64, WriteId>>,
    revisions: BTreeMap<u64, WriteId>,
    /// Where each applied write is.
    places: BTreeMap<WriteId, u64>,
}

/// Checks `history` of registers that start as `initial`. Also returns the writes nobody can
/// say anything about yet, which belong to the history that follows this one too.
///
/// # Errors
/// Says which answers no correct cluster could have given.
pub fn check(
    initial: &BTreeMap<Key, Register>,
    history: &[Operation],
) -> Result<(Verified, Vec<Operation>), String> {
    let mut checker = Checker {
        history,
        writes: BTreeMap::new(),
        applied: BTreeMap::new(),
        revisions: BTreeMap::new(),
        places: BTreeMap::new(),
    };
    for (key, register) in initial {
        let start = Write {
            key: *key,
            expected: 0,
            outcome: Outcome::Applied(register.revision),
            invoked: 0,
        };
        checker.writes.insert(register.value, start);
        checker.place(*key, *register)?;
    }
    checker.collect()?;
    checker.compare_and_set(initial)?;
    checker.reads()?;
    checker.real_time()?;
    let open = history.iter().filter(|operation| match operation.action {
        Action::Write { id, outcome, .. } => {
            outcome == Outcome::Unknown && !checker.places.contains_key(&id)
        }
        _ => false,
    });
    Ok((checker.summary(), open.cloned().collect()))
}

impl Checker<'_> {
    /// Records that `register` was written, which every other answer must agree with.
    fn place(&mut self, key: Key, register: Register) -> Result<(), String> {
        let Register { value, revision } = register;
        let Some(write) = self.writes.get(&value) else {
            return Err(format!("register {key} has {value}, which nobody wrote"));
        };
        if write.key != key {
            return Err(format!("register {key} has {value}, written to another"));
        }
        if matches!(write.outcome, Outcome::Conflict(_)) {
            return Err(format!("write {value} was refused, then seen applied"));
        }
        if let Some(other) = self.revisions.insert(revision, value)
            && other != value
        {
            return Err(format!(
                "writes {other} and {value} were both applied at revision {revision}"
            ));
        }
        if let Some(first) = self.places.insert(value, revision)
            && first != revision
        {
            return Err(format!(
                "write {value} was applied twice, at revisions {first} and {revision}"
            ));
        }
        self.applied.entry(key).or_default().insert(revision, value);
        Ok(())
    }

    fn collect(&mut self) -> Result<(), String> {
        for operation in self.history {
            if let Action::Write {
                id,
                key,
                expected,
                outcome,
            } = operation.action
            {
                let write = Write {
                    key,
                    expected,
                    outcome,
                    invoked: operation.invoked,
                };
                if self.writes.insert(id, write).is_some() {
                    return Err(format!("the test wrote {id} twice"));
                }
            }
        }
        for operation in self.history {
            match &operation.action {
                Action::Write {
                    id,
                    key,
                    outcome: Outcome::Applied(revision),
                    ..
                } => self.place(
                    *key,
                    Register {
                        value: *id,
                        revision: *revision,
                    },
                )?,
                Action::Read { registers, .. } => {
                    for (key, register) in registers {
                        self.place(*key, *register)?;
                    }
                }
                Action::Write { .. } | Action::Repeat { .. } => {}
            }
        }
        // Afterwards, so that it is compared with where the write really is.
        for operation in self.history {
            if let Action::Repeat { id, outcome } = operation.action {
                let first = self.writes.get(&id).map(|write| write.outcome);
                if outcome != Outcome::Unknown && first != Some(outcome) {
                    return Err(format!(
                        "write {id} was answered {first:?}, and {outcome:?} when sent again"
                    ));
                }
            }
        }
        Ok(())
    }

    /// Each write replaced exactly the revision it expected; otherwise one in between was lost.
    fn compare_and_set(&self, initial: &BTreeMap<Key, Register>) -> Result<(), String> {
        for (key, applied) in &self.applied {
            // Applied revisions nobody saw the value of: each needs an unanswered write.
            let mut unseen = BTreeSet::new();
            let mut previous = None;
            for (revision, id) in applied {
                let expected = self.writes[id].expected;
                match previous {
                    None if initial.get(key).map(|start| start.revision) != Some(*revision) => {
                        return Err(format!("register {key} was written before it existed"));
                    }
                    Some(previous) if expected < previous => {
                        return Err(format!(
                            "register {key}: the write at revision {previous} was lost: {id}, \
                             applied at {revision}, replaced revision {expected}"
                        ));
                    }
                    Some(previous) if expected >= *revision => {
                        return Err(format!(
                            "register {key}: {id} replaced revision {expected} at {revision}, \
                             after {previous}"
                        ));
                    }
                    Some(previous) if expected > previous => {
                        unseen.insert(expected);
                    }
                    _ => {}
                }
                previous = Some(*revision);
            }
            let unanswered = self
                .writes
                .iter()
                .filter(|(id, write)| {
                    write.key == *key
                        && write.outcome == Outcome::Unknown
                        && !self.places.contains_key(id)
                })
                .count();
            if unseen.len() > unanswered {
                return Err(format!(
                    "register {key} was at revisions {unseen:?}, which nobody can have written"
                ));
            }
        }
        Ok(())
    }

    /// The first known write of `key` after revision `after`, up to `through`.
    fn written_between(&self, key: Key, after: u64, through: u64) -> Option<(u64, WriteId)> {
        if after >= through {
            return None;
        }
        self.applied
            .get(&key)?
            .range((Excluded(after), Included(through)))
            .next()
            .map(|(revision, id)| (*revision, *id))
    }

    /// Every read shows, for each register, its last write up to the read's revision.
    fn reads(&self) -> Result<(), String> {
        for operation in self.history {
            let Action::Read {
                revision,
                registers,
                ..
            } = &operation.action
            else {
                continue;
            };
            for (key, applied) in &self.applied {
                let Some(shown) = registers.get(key) else {
                    let start = applied.keys().next().copied().unwrap_or_default();
                    if start <= *revision {
                        return Err(format!(
                            "a read at revision {revision} misses register {key}"
                        ));
                    }
                    continue;
                };
                if shown.revision > *revision {
                    return Err(format!(
                        "a read at revision {revision} shows register {key} at {}",
                        shown.revision
                    ));
                }
                if let Some((missed, id)) = self.written_between(*key, shown.revision, *revision) {
                    return Err(format!(
                        "a read at revision {revision} shows register {key} at {}, without \
                         write {id} at {missed}",
                        shown.revision
                    ));
                }
            }
        }
        Ok(())
    }

    /// What completed before an operation began is before it in the order.
    fn real_time(&self) -> Result<(), String> {
        // The revision of the state each answer shows it has reached.
        let mut answers = self
            .history
            .iter()
            .filter_map(|operation| {
                let reached = match operation.action {
                    Action::Write {
                        outcome: Outcome::Applied(revision) | Outcome::Conflict(revision),
                        ..
                    }
                    | Action::Read { revision, .. } => revision,
                    Action::Write { .. } | Action::Repeat { .. } => return None,
                };
                Some((operation.completed, reached))
            })
            .collect::<Vec<_>>();
        answers.sort_unstable();
        let mut begun = self.history.iter().collect::<Vec<_>>();
        begun.sort_unstable_by_key(|operation| operation.invoked);
        let (mut answers, mut reached) = (answers.into_iter().peekable(), 0);
        for operation in begun {
            while let Some((_, revision)) =
                answers.next_if(|(completed, _)| *completed < operation.invoked)
            {
                reached = reached.max(revision);
            }
            match operation.action {
                Action::Read {
                    revision,
                    linearizable: true,
                    ..
                } if revision < reached => {
                    return Err(format!(
                        "a linearizable read shows revision {revision}, but began after an \
                         answer showed {reached}"
                    ));
                }
                Action::Write { id, .. } => {
                    if let Some(revision) = self.places.get(&id)
                        && *revision <= reached
                    {
                        return Err(format!(
                            "write {id} was applied at revision {revision}, but began after an \
                             answer showed {reached}"
                        ));
                    }
                    self.conflict(id, reached)?;
                }
                Action::Read { .. } | Action::Repeat { .. } => {}
            }
        }
        Ok(())
    }

    /// A refusal names the register's revision, which must not have been replaced already.
    fn conflict(&self, id: WriteId, reached: u64) -> Result<(), String> {
        let write = &self.writes[&id];
        let Outcome::Conflict(current) = write.outcome else {
            return Ok(());
        };
        if current == write.expected {
            return Err(format!(
                "write {id} was refused although revision {current} is what it expected"
            ));
        }
        match self.written_between(write.key, current, reached) {
            Some((replaced, by)) => Err(format!(
                "write {id} was refused for revision {current}, which {by} had replaced at \
                 {replaced} before {id} began (at {})",
                write.invoked
            )),
            None => Ok(()),
        }
    }

    fn summary(&self) -> Verified {
        let mut verified = Verified::default();
        for operation in self.history {
            let counter = match operation.action {
                Action::Write { id, outcome, .. } => match outcome {
                    Outcome::Applied(_) => &mut verified.acknowledged,
                    Outcome::Conflict(_) => &mut verified.refused,
                    Outcome::Unknown if self.places.contains_key(&id) => {
                        &mut verified.unknown_applied
                    }
                    Outcome::Unknown => &mut verified.unknown,
                },
                Action::Repeat { .. } => &mut verified.repeats,
                Action::Read {
                    linearizable: true, ..
                } => &mut verified.linearizable_reads,
                Action::Read { .. } => &mut verified.stale_reads,
            };
            *counter += 1;
        }
        verified
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const START: WriteId = 1_000;

    fn initial() -> BTreeMap<Key, Register> {
        [0, 1]
            .map(|key| {
                let register = Register {
                    value: START + key as u64,
                    revision: 1 + key as u64,
                };
                (key, register)
            })
            .into()
    }

    fn write(times: (u64, u64), id: WriteId, expected: u64, outcome: Outcome) -> Operation {
        Operation {
            invoked: times.0,
            completed: times.1,
            action: Action::Write {
                id,
                key: 0,
                expected,
                outcome,
            },
        }
    }

    /// A read of register 0, with register 1 never written.
    fn read(times: (u64, u64), revision: u64, value: WriteId, at: u64) -> Operation {
        let shown = |value, revision| Register { value, revision };
        Operation {
            invoked: times.0,
            completed: times.1,
            action: Action::Read {
                revision,
                registers: [(0, shown(value, at)), (1, shown(START + 1, 2))].into(),
                linearizable: true,
            },
        }
    }

    fn stale(mut read: Operation) -> Operation {
        if let Action::Read { linearizable, .. } = &mut read.action {
            *linearizable = false;
        }
        read
    }

    fn refused(history: &[Operation], reason: &str) {
        let error = check(&initial(), history).expect_err(reason);
        assert!(error.contains(reason), "{error}");
    }

    #[test]
    fn a_correct_history_passes() {
        let history = [
            write((1, 5), 1, 1, Outcome::Applied(3)),
            // Overlaps the first: either order is right.
            read((2, 4), 2, START, 1),
            write((6, 9), 2, 1, Outcome::Conflict(3)),
            write((6, 20), 3, 3, Outcome::Unknown),
            // Shows that the unanswered write was applied.
            read((10, 12), 5, 3, 4),
            stale(read((13, 14), 3, 1, 3)),
            Operation {
                invoked: 15,
                completed: 16,
                action: Action::Repeat {
                    id: 1,
                    outcome: Outcome::Applied(3),
                },
            },
        ];
        let (verified, open) = check(&initial(), &history).expect("linearizable");
        assert!(open.is_empty(), "{open:?}");
        assert_eq!(
            verified,
            Verified {
                acknowledged: 1,
                refused: 1,
                unknown_applied: 1,
                unknown: 0,
                repeats: 1,
                linearizable_reads: 2,
                stale_reads: 1,
            }
        );
    }

    #[test]
    fn a_lost_acknowledged_write_is_found() {
        let first = write((1, 2), 1, 1, Outcome::Applied(3));
        refused(
            &[first.clone(), write((3, 4), 2, 1, Outcome::Applied(4))],
            "the write at revision 3 was lost",
        );
        refused(&[first.clone(), read((3, 4), 9, START, 1)], "without write");
        refused(&[first, read((3, 4), 2, START, 1)], "began after an answer");
    }

    #[test]
    fn a_write_applied_twice_is_found() {
        let first = write((1, 2), 1, 1, Outcome::Applied(3));
        refused(
            &[first.clone(), read((3, 4), 5, 1, 4)],
            "applied twice, at revisions 3 and 4",
        );
        let again = Operation {
            invoked: 3,
            completed: 4,
            action: Action::Repeat {
                id: 1,
                outcome: Outcome::Conflict(3),
            },
        };
        refused(&[first, again], "when sent again");
    }

    #[test]
    fn two_histories_of_a_split_cluster_are_found() {
        refused(
            &[
                write((1, 2), 1, 1, Outcome::Applied(3)),
                write((1, 2), 2, 1, Outcome::Applied(3)),
            ],
            "both applied at revision 3",
        );
    }

    #[test]
    fn a_stale_answer_is_found_only_where_recency_is_promised() {
        let written = write((1, 2), 1, 1, Outcome::Applied(3));
        let old = read((3, 4), 2, START, 1);
        refused(&[written.clone(), old.clone()], "a linearizable read shows");
        check(&initial(), &[written.clone(), stale(old)]).expect("stale reads may be old");
        refused(
            &[
                written,
                write((3, 4), 2, 3, Outcome::Applied(4)),
                write((5, 6), 3, 1, Outcome::Conflict(3)),
            ],
            "had replaced",
        );
    }

    #[test]
    fn wrong_answers_about_a_write_are_found() {
        refused(
            &[
                write((1, 2), 1, 7, Outcome::Conflict(1)),
                read((3, 4), 3, 1, 3),
            ],
            "refused, then seen applied",
        );
        refused(
            &[write((1, 2), 1, 1, Outcome::Conflict(1))],
            "what it expected",
        );
        refused(&[read((1, 2), 3, 77, 3)], "nobody wrote");
        // Revision 5 was replaced, but nobody wrote it.
        refused(
            &[write((1, 2), 1, 5, Outcome::Applied(6))],
            "nobody can have written",
        );
        // Applied before it was asked for.
        refused(
            &[
                read((1, 2), 9, START, 1),
                write((3, 4), 1, 1, Outcome::Applied(8)),
            ],
            "without write 1 at 8",
        );
    }
}
