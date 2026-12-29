//! Memory that runtimes on several threads have together: what is behind a `SharedArrayBuffer`.
//!
//! It is made of atomic words, so each access is one for the threads, whatever its size: no thread
//! sees half of an aligned value of up to 8 bytes that another one writes. What crosses words is
//! read and written word by word, as the memory model of the language allows for views.

use std::collections::{BTreeMap, VecDeque};
use std::ops::Range;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

const WORD: usize = 8;
/// How long a thread that waits may take to notice that its script has to end.
const NOTICE: Duration = Duration::from_millis(20);

/// The memory of a `SharedArrayBuffer`. All that have it see the same bytes.
#[derive(Debug)]
pub struct SharedBytes {
    /// Bytes are in them from the least significant on.
    words: Box<[AtomicU64]>,
    /// How many bytes there are now; it only grows, up to `max`.
    len: AtomicUsize,
    max: Option<usize>,
    /// Who waits for the value at a place to change, in order.
    waiters: Mutex<BTreeMap<usize, VecDeque<Arc<Waiter>>>>,
}

#[derive(Debug, Default)]
struct Waiter {
    is_woken: Mutex<bool>,
    changed: Condvar,
}

/// How waiting ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Waited {
    Woken,
    /// The value is another.
    Differs,
    TimedOut,
    Interrupted,
}

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The part of a word that `count` bytes from byte `from` on are.
const fn mask(from: usize, count: usize) -> u64 {
    if count == WORD {
        return u64::MAX;
    }
    ((1 << (count * 8)) - 1) << (from * 8)
}

/// The words that `range` touches: which, where it starts in it, and how many bytes are there.
fn pieces(range: Range<usize>) -> impl Iterator<Item = (usize, usize, usize)> {
    let mut at = range.start;
    std::iter::from_fn(move || {
        let from = at % WORD;
        let count = (WORD - from).min(range.end.checked_sub(at).filter(|left| *left > 0)?);
        let word = at / WORD;
        at += count;
        Some((word, from, count))
    })
}

impl SharedBytes {
    /// `len` zeros, which can grow if there is a `max`.
    #[must_use]
    pub fn new(len: usize, max: Option<usize>) -> Self {
        let words = max.unwrap_or(len).max(len).div_ceil(WORD);
        Self {
            words: (0..words).map(|_| AtomicU64::new(0)).collect(),
            len: AtomicUsize::new(len),
            max,
            waiters: Mutex::default(),
        }
    }

    /// How many bytes there are.
    #[must_use]
    pub fn len(&self) -> usize {
        self.len.load(Ordering::SeqCst)
    }

    /// Whether there are none.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Up to where it can grow, if it can.
    #[must_use]
    pub const fn max(&self) -> Option<usize> {
        self.max
    }

    /// The bytes that it takes, whether they are used or not.
    #[must_use]
    pub const fn held(&self) -> usize {
        self.words.len() * WORD
    }

    /// Makes it `len` bytes long, unless it is longer or cannot grow that far.
    pub(crate) fn grow(&self, len: usize) -> bool {
        self.max.is_some_and(|max| len <= max)
            && self
                .len
                .try_update(Ordering::SeqCst, Ordering::SeqCst, |now| {
                    (now <= len).then_some(len)
                })
                .is_ok()
    }

    /// Reads the bytes from `at` on; `false` if they are not there.
    #[must_use]
    pub fn read(&self, at: usize, into: &mut [u8]) -> bool {
        let Some(range) = self.checked(at, into.len()) else {
            return false;
        };
        let mut left = into;
        for (word, from, count) in pieces(range) {
            let bytes = self.words[word].load(Ordering::SeqCst).to_le_bytes();
            let (now, rest) = left.split_at_mut(count);
            now.copy_from_slice(&bytes[from..from + count]);
            left = rest;
        }
        true
    }

    /// Writes `bytes` from `at` on; `false` if there is no room.
    pub fn write(&self, at: usize, bytes: &[u8]) -> bool {
        let Some(range) = self.checked(at, bytes.len()) else {
            return false;
        };
        let mut left = bytes;
        for (word, from, count) in pieces(range) {
            let (now, rest) = left.split_at(count);
            let mut new = [0; WORD];
            new[from..from + count].copy_from_slice(now);
            let new = u64::from_le_bytes(new);
            if count == WORD {
                self.words[word].store(new, Ordering::SeqCst);
            } else {
                self.change(word, |old| Some(old & !mask(from, count) | new));
            }
            left = rest;
        }
        true
    }

    /// The bytes of `range` as they are now; those that are not there are left out.
    #[must_use]
    pub fn to_vec(&self, range: Range<usize>) -> Vec<u8> {
        let end = range.end.min(self.len());
        let mut bytes = vec![0; end.saturating_sub(range.start)];
        let is_there = self.read(range.start, &mut bytes);
        if is_there { bytes } else { Vec::new() }
    }

    /// Replaces the aligned value of up to 8 bytes at `at` by what `new` makes of it, in one step
    /// for all threads; `None` leaves it. Gives what it was.
    pub(crate) fn update(
        &self,
        at: usize,
        size: usize,
        mut new: impl FnMut(u64) -> Option<u64>,
    ) -> Option<u64> {
        let from = at % WORD;
        if self.checked(at, size).is_none() || from + size > WORD {
            return None;
        }
        let mask = mask(from, size);
        let value = |word: u64| (word & mask) >> (from * 8);
        let old = self.change(at / WORD, |old| {
            new(value(old)).map(|new| old & !mask | new << (from * 8) & mask)
        });
        Some(value(old))
    }

    fn change(&self, word: usize, mut new: impl FnMut(u64) -> Option<u64>) -> u64 {
        let word = &self.words[word];
        let old = word.try_update(Ordering::SeqCst, Ordering::SeqCst, &mut new);
        old.unwrap_or_else(|old| old)
    }

    fn checked(&self, at: usize, len: usize) -> Option<Range<usize>> {
        let end = at.checked_add(len)?;
        (end <= self.len()).then_some(at..end)
    }

    /// Waits until [`Self::notify`] wakes this thread, if the value at `at` is `expected`, or until
    /// `is_over` says so, which is asked now and then.
    pub(crate) fn wait(
        &self,
        at: usize,
        size: usize,
        expected: u64,
        until: Option<Instant>,
        mut is_over: impl FnMut() -> bool,
    ) -> Waited {
        let own = Arc::<Waiter>::default();
        {
            // Who changes the value and then wakes the others does not come in between.
            let mut waiters = locked(&self.waiters);
            if self.update(at, size, |_| None) != Some(expected) {
                return Waited::Differs;
            }
            waiters.entry(at).or_default().push_back(Arc::clone(&own));
        }
        let mut is_woken = locked(&own.is_woken);
        let ended = loop {
            if *is_woken {
                return Waited::Woken;
            }
            if is_over() {
                break Waited::Interrupted;
            }
            let left = until.map(|at| at.saturating_duration_since(Instant::now()));
            if left.is_some_and(|left| left.is_zero()) {
                break Waited::TimedOut;
            }
            let part = left.map_or(NOTICE, |left| left.min(NOTICE));
            let waited = own.changed.wait_timeout(is_woken, part);
            is_woken = waited.unwrap_or_else(PoisonError::into_inner).0;
        };
        drop(is_woken);
        self.forget(at, &own);
        // Who counted this one as woken is right.
        if *locked(&own.is_woken) {
            return Waited::Woken;
        }
        ended
    }

    fn forget(&self, at: usize, own: &Arc<Waiter>) {
        let mut waiters = locked(&self.waiters);
        if let Some(here) = waiters.get_mut(&at) {
            here.retain(|one| !Arc::ptr_eq(one, own));
            if here.is_empty() {
                waiters.remove(&at);
            }
        }
    }

    /// Wakes up to `count` of those that wait at `at`, who waited longest first, and says how many.
    pub(crate) fn notify(&self, at: usize, count: usize) -> usize {
        let mut waiters = locked(&self.waiters);
        let Some(here) = waiters.get_mut(&at) else {
            return 0;
        };
        let woken: Vec<_> = here.drain(..count.min(here.len())).collect();
        if here.is_empty() {
            waiters.remove(&at);
        }
        for one in &woken {
            *locked(&one.is_woken) = true;
            one.changed.notify_all();
        }
        drop(waiters);
        woken.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bytes_are_where_they_were_written() {
        let shared = SharedBytes::new(21, None);
        let bytes: Vec<u8> = (1..=21).collect();
        assert!(shared.write(0, &bytes));
        assert_eq!(shared.to_vec(0..21), bytes);
        for at in 0..21 {
            for len in 0..=21 - at {
                let mut part = vec![0; len];
                assert!(shared.read(at, &mut part));
                assert_eq!(part, bytes[at..at + len]);
            }
        }
        assert!(shared.write(5, &[0; 9]));
        assert_eq!(
            shared.to_vec(3..16),
            [4, 5, 0, 0, 0, 0, 0, 0, 0, 0, 0, 15, 16]
        );
        assert!(!shared.write(20, &[1, 2]) && !shared.read(22, &mut []));
        assert_eq!(shared.to_vec(20..99), [21]);
    }

    #[test]
    fn it_grows_but_never_shrinks() {
        let shared = SharedBytes::new(3, Some(10));
        assert!(shared.grow(10) && !shared.grow(9) && !shared.grow(11));
        assert_eq!((shared.len(), shared.held()), (10, 16));
        assert!(!SharedBytes::new(3, None).grow(3));
    }

    #[test]
    fn changes_of_threads_all_count() {
        let shared = Arc::new(SharedBytes::new(8, None));
        std::thread::scope(|scope| {
            for thread in 0..4 {
                let shared = Arc::clone(&shared);
                scope.spawn(move || {
                    for _ in 0..5000 {
                        shared.update(4, 2, |old| Some(old + 1));
                        // Its neighbour, by writes that are not steps of their own.
                        shared.write(thread, &[7]);
                    }
                });
            }
        });
        assert_eq!(shared.to_vec(0..8), [7, 7, 7, 7, 0x20, 0x4e, 0, 0]);
    }

    #[test]
    fn who_waits_is_woken_in_turn() {
        let shared = Arc::new(SharedBytes::new(8, None));
        let never = || false;
        assert_eq!(shared.wait(4, 4, 1, None, never), Waited::Differs);
        let soon = Some(Instant::now() + Duration::from_millis(1));
        assert_eq!(shared.wait(4, 4, 0, soon, never), Waited::TimedOut);
        assert_eq!(shared.notify(4, 1), 0);
        assert_eq!(shared.wait(4, 4, 0, None, || true), Waited::Interrupted);
        std::thread::scope(|scope| {
            let waits = scope.spawn(|| shared.wait(4, 4, 0, None, never));
            while shared.notify(4, 5) == 0 {
                std::thread::yield_now();
            }
            assert_eq!(waits.join().unwrap(), Waited::Woken);
        });
        assert!(locked(&shared.waiters).is_empty());
    }
}
