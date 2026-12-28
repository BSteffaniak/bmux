//! Who takes a pane's locks next: its output reader, or a request that waits for them.
//!
//! Mutexes are not fair. The output reader of a program that floods its terminal takes the pane's
//! size, image and grid locks again before a thread waiting for one of them has woken, with no
//! limit to how often, and the busier the machine, the later a waiting thread wakes.
//!
//! Turns are given in the order they were asked for. A request holds its turn while it waits for
//! the locks, until it has all it needs; the reader takes one before each read and gives it up at
//! once. So a request waits for the read under way, at most one more that asked before it, and the
//! requests before it.
//!
//! A turn is asked for before any of those locks is taken, never while holding one. What holds one
//! never waits for the runtime manager.

use switchy_thread::sync::{Condvar, LockResult, Mutex, MutexGuard, PoisonError};

#[derive(Default)]
struct State {
    next: u64,
    serving: u64,
    /// Turns the reader has had, each before one read.
    #[cfg(test)]
    reads: u64,
    /// The most reads that got a turn while one request waited for its locks.
    #[cfg(test)]
    most_reads_waited: u64,
}

#[derive(Default)]
pub(super) struct Turns {
    state: Mutex<State>,
    changed: Condvar,
}

/// A request's turn to take the pane's locks, until dropped.
pub(super) struct Turn<'a> {
    turns: &'a Turns,
    #[cfg(test)]
    reads_before: Option<u64>,
}

impl Turns {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn wait(&self) -> (Turn<'_>, MutexGuard<'_, State>) {
        let mut state = self.state();
        let ticket = state.next;
        state.next += 1;
        #[cfg(test)]
        let reads_before = Some(state.reads);
        while state.serving != ticket {
            state = self
                .changed
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
        let turn = Turn {
            turns: self,
            #[cfg(test)]
            reads_before,
        };
        (turn, state)
    }

    /// Wait for a turn. Take the locks needed, then drop it.
    pub(super) fn take(&self) -> Turn<'_> {
        self.wait().0
    }

    /// Wait for a turn and take one lock in it.
    pub(super) fn lock<'a, T>(&self, lock: &'a Mutex<T>) -> LockResult<MutexGuard<'a, T>> {
        let _turn = self.take();
        lock.lock()
    }

    /// Before the output reader takes the pane's locks for its next read: whoever waits for them
    /// takes them first.
    pub(super) fn let_waiting_first(&self) {
        let (turn, state) = self.wait();
        #[cfg(test)]
        let (turn, state) = {
            let (mut turn, mut state) = (turn, state);
            state.reads += 1;
            turn.reads_before = None;
            (turn, state)
        };
        drop(state);
        drop(turn);
    }

    /// Whether a request or the reader has or awaits a turn.
    #[cfg(test)]
    pub(super) fn taken(&self) -> bool {
        let state = self.state();
        state.next != state.serving
    }

    /// The reads so far, and the most of them that began while one request waited for its locks.
    #[cfg(test)]
    pub(super) fn reads(&self) -> (u64, u64) {
        let state = self.state();
        (state.reads, state.most_reads_waited)
    }
}

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        let mut state = self.turns.state();
        state.serving += 1;
        #[cfg(test)]
        if let Some(before) = self.reads_before {
            state.most_reads_waited = state.most_reads_waited.max(state.reads - before);
        }
        let awaited = state.next != state.serving;
        drop(state);
        if awaited {
            self.turns.changed.notify_all();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_turn_ends_when_dropped_and_reads_are_counted() {
        let turns = Turns::default();
        turns.let_waiting_first();
        let turn = turns.take();
        assert!(turns.taken());
        drop(turn);
        assert!(!turns.taken());
        turns.let_waiting_first();
        // No request waited while a read began.
        assert_eq!(turns.reads(), (2, 0));
    }
}
