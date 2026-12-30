//! Threads that run scripts of their own, and what crosses between them.
//!
//! No value of the engine can go to another thread. What does is bytes, as `internal/wire` writes
//! values down, buffers whose memory moves, and the ends of channels.

use std::collections::{BTreeMap, VecDeque};
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use bmux_js::shared::SharedBytes;
use bmux_js::wire::Buffer;

use super::Machine;
use super::tasks::Signal;
use crate::access::{Denied, Need};
use crate::host::SCRIPT_STACK_BYTES;
use crate::system::Stream;

/// What a letter weighs besides what is in it.
const LETTER: usize = 128;

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    // Nothing panics while it holds one of these.
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A value on its way to another thread.
#[derive(Default)]
pub struct Parcel {
    pub bytes: Vec<u8>,
    pub buffers: Vec<Buffer>,
    pub ports: Vec<Half>,
    /// Memory that both threads have then.
    pub shared: Vec<Arc<SharedBytes>>,
}

/// How the script of a thread ended.
pub struct End {
    pub code: u8,
    pub why: Why,
}

/// What to tell of the end of a thread besides its code.
#[derive(Default)]
pub enum Why {
    /// Nothing, or it was told.
    #[default]
    Told,
    /// The report of an error.
    Error(String),
    /// The bound of its memory was reached.
    Memory,
    /// It did not start.
    NotStarted(String),
}

pub enum Letter {
    Parcel(Parcel),
    /// What the script printed.
    Output(Stream, Vec<u8>),
    /// A file that the script is made of, for `--watch`.
    File(PathBuf, Option<String>),
    /// The last one of a thread.
    End(End),
}

impl Letter {
    fn weight(&self) -> usize {
        let more = match self {
            Self::Parcel(parcel) => {
                let buffers = parcel.buffers.iter().map(|buffer| buffer.bytes.len());
                parcel.bytes.len() + buffers.sum::<usize>()
            }
            Self::Output(_, bytes) => bytes.len(),
            Self::File(path, _) => path.as_os_str().len(),
            Self::End(_) => 0,
        };
        LETTER + more
    }
}

/// What waits for one end of a channel.
#[derive(Default)]
struct Inbox {
    letters: VecDeque<Letter>,
    /// What they weigh together.
    weight: usize,
    /// Tells the thread that has this end.
    signal: Option<Signal>,
    /// This end is gone.
    is_gone: bool,
}

/// One end of a channel between threads. It closes the channel when it is dropped; what it sent
/// still arrives.
pub struct Half {
    both: Arc<[Mutex<Inbox>; 2]>,
    side: usize,
}

/// More waits than the script that sends may hold.
#[derive(Debug, PartialEq, Eq)]
pub struct Full;

/// What an end finds.
pub enum Received {
    Letter(Letter),
    Nothing,
    /// Nothing comes any more.
    Closed,
}

impl Half {
    /// Both ends of a new channel.
    pub fn pair() -> [Self; 2] {
        let both = Arc::<[Mutex<Inbox>; 2]>::default();
        [0, 1].map(|side| Self {
            both: Arc::clone(&both),
            side,
        })
    }

    fn own(&self) -> MutexGuard<'_, Inbox> {
        locked(&self.both[self.side])
    }

    fn other(&self) -> MutexGuard<'_, Inbox> {
        locked(&self.both[1 - self.side])
    }

    /// Sends a letter, if not more than `most` bytes wait then, or nothing does yet. To an end that
    /// is gone, it is lost.
    pub fn send(&self, letter: Letter, most: Option<usize>) -> Result<(), Full> {
        if let Letter::Parcel(parcel) = &letter
            && parcel
                .ports
                .iter()
                .any(|port| Arc::ptr_eq(&port.both, &self.both))
        {
            // The other end would wait for itself: the channel is lost.
            return Ok(());
        }
        let weight = letter.weight();
        let mut to = self.other();
        if to.is_gone {
            // What drops here may take other locks.
            drop(to);
            drop(letter);
            return Ok(());
        }
        if to.weight > 0 && most.is_some_and(|most| to.weight.saturating_add(weight) > most) {
            return Err(Full);
        }
        to.weight += weight;
        to.letters.push_back(letter);
        if let Some(signal) = &to.signal {
            signal.send();
        }
        drop(to);
        Ok(())
    }

    pub fn receive(&self) -> Received {
        let mut own = self.own();
        if let Some(letter) = own.letters.pop_front() {
            own.weight -= letter.weight();
            return Received::Letter(letter);
        }
        drop(own);
        if self.other().is_gone {
            // The last letter may have come in between.
            let mut own = self.own();
            return own.letters.pop_front().map_or(Received::Closed, |letter| {
                own.weight -= letter.weight();
                Received::Letter(letter)
            });
        }
        Received::Nothing
    }

    /// Whether the other end is gone.
    pub fn is_closed(&self) -> bool {
        self.other().is_gone
    }

    /// How often [`Self::receive`] gives something now.
    pub fn waiting(&self) -> usize {
        let is_closed = self.is_closed();
        self.own().letters.len() + usize::from(is_closed)
    }

    /// From now on `signal` tells of each letter, those that wait too, and of the end; of that
    /// perhaps twice.
    pub fn hear(&self, signal: Signal) {
        let mut own = self.own();
        for _ in 0..own.letters.len() {
            signal.send();
        }
        own.signal = Some(signal);
        // (Both ends may do this at the same time: neither holds one lock and wants the other.)
        drop(own);
        // Asked only now: an end that goes later finds the signal.
        if self.is_closed()
            && let Some(signal) = &self.own().signal
        {
            signal.send();
        }
    }

    /// Nobody hears of it any more.
    pub fn unhear(&self) {
        self.own().signal = None;
    }
}

impl Drop for Half {
    fn drop(&mut self) {
        let mut own = self.own();
        own.is_gone = true;
        own.signal = None;
        own.weight = 0;
        let letters = std::mem::take(&mut own.letters);
        drop(own);
        // They may have ends of other channels.
        drop(letters);
        if let Some(signal) = &self.other().signal {
            signal.send();
        }
    }
}

/// What all threads of a program have in common.
#[derive(Default)]
pub struct Group {
    /// How many there were, without the main one.
    count: AtomicU32,
    members: AtomicU64,
    /// The ends to send to of the `BroadcastChannel`s, by name.
    channels: Mutex<BTreeMap<String, Vec<(u64, Half)>>>,
    /// Who started the program wants to hear which files it is made of.
    pub is_watched: AtomicBool,
}

impl Group {
    /// The number of the next thread.
    pub fn next_thread(&self) -> u32 {
        self.count.fetch_add(1, Ordering::Relaxed) + 1
    }

    /// Another member of channel `name`: its number, and the end where it hears the others.
    pub fn join(&self, name: &str) -> (u64, Half) {
        let id = self.members.fetch_add(1, Ordering::Relaxed);
        let [sends, hears] = Half::pair();
        let mut channels = locked(&self.channels);
        let members = channels.entry(name.to_string()).or_default();
        members.push((id, sends));
        drop(channels);
        (id, hears)
    }

    /// Sends the bytes of a value to all others than member `id`.
    pub fn tell(
        &self,
        name: &str,
        id: u64,
        bytes: &[u8],
        shared: &[Arc<SharedBytes>],
        most: Option<usize>,
    ) -> Result<(), Full> {
        let channels = locked(&self.channels);
        let members = channels.get(name).into_iter().flatten();
        for (_, member) in members.filter(|(other, _)| *other != id) {
            let parcel = Parcel {
                bytes: bytes.to_vec(),
                shared: shared.to_vec(),
                ..Parcel::default()
            };
            member.send(Letter::Parcel(parcel), most)?;
        }
        drop(channels);
        Ok(())
    }

    pub fn leave(&self, name: &str, id: u64) {
        let mut channels = locked(&self.channels);
        let Some(members) = channels.get_mut(name) else {
            return;
        };
        // Those of threads that ended go, too.
        let left = members.extract_if(.., |(other, half)| *other == id || half.is_closed());
        let left: Vec<_> = left.collect();
        if members.is_empty() {
            channels.remove(name);
        }
        drop(channels);
        drop(left);
    }
}

/// Environment variables that threads share.
///
/// By the names as the system compares them, with the names as they are.
#[derive(Default)]
pub struct Environment(Mutex<BTreeMap<String, (String, String)>>);

/// On Windows, names have no case.
fn compared(name: &str) -> String {
    if !cfg!(windows) {
        return name.to_string();
    }
    let upper = |letter: char| {
        let mut upper = letter.to_uppercase();
        match (upper.next(), upper.next()) {
            (Some(one), None) if !one.is_ascii() => one,
            _ => letter.to_ascii_uppercase(),
        }
    };
    name.chars().map(upper).collect()
}

impl Environment {
    pub fn new(variables: impl IntoIterator<Item = (String, String)>) -> Self {
        let variables = variables.into_iter();
        let all = variables.map(|(name, value)| (compared(&name), (name, value)));
        Self(Mutex::new(all.collect()))
    }

    pub fn get(&self, name: &str) -> Option<String> {
        let all = locked(&self.0);
        all.get(&compared(name)).map(|(_, value)| value.clone())
    }

    /// Sets a variable, or removes it.
    pub fn set(&self, name: String, value: Option<String>) {
        let mut all = locked(&self.0);
        let key = compared(&name);
        match value {
            Some(value) => all.entry(key).or_insert((name, String::new())).1 = value,
            None => drop(all.remove(&key)),
        }
    }

    pub fn names(&self) -> Vec<String> {
        let all = locked(&self.0);
        all.values().map(|(name, _)| name.clone()).collect()
    }
}

/// A thread, as others see it.
#[derive(Default)]
pub struct Life {
    now: Mutex<Now>,
    ended: Condvar,
}

#[derive(Default)]
struct Now {
    is_stopped: bool,
    has_ended: bool,
    /// What ends its script, and wakes its event loop, once there is one.
    stop: Option<(Arc<AtomicBool>, Signal)>,
}

impl Life {
    /// Ends its script, now or before it starts.
    pub fn stop(&self) {
        let mut now = locked(&self.now);
        now.is_stopped = true;
        if let Some((interrupt, wake)) = &now.stop {
            interrupt.store(true, Ordering::Relaxed);
            wake.send();
        }
    }

    /// How [`Self::stop`] ends the script. Whether it may start.
    pub fn starts(&self, interrupt: Arc<AtomicBool>, wake: Signal) -> bool {
        let mut now = locked(&self.now);
        now.stop = Some((interrupt, wake));
        !now.is_stopped
    }

    pub fn end(&self) {
        let mut now = locked(&self.now);
        now.has_ended = true;
        now.stop = None;
        drop(now);
        self.ended.notify_all();
    }

    pub fn has_ended(&self) -> bool {
        locked(&self.now).has_ended
    }

    /// Waits for its end, until then at most.
    pub fn wait(&self, until: Instant) {
        let time = until.saturating_duration_since(Instant::now());
        let is_there = |now: &mut Now| !now.has_ended;
        let waited = self
            .ended
            .wait_timeout_while(locked(&self.now), time, is_there);
        drop(waited);
    }
}

/// Stops them all, and waits for a moment: they may have terminals to put right.
pub fn stop_all(lives: &[Arc<Life>], time: Duration) {
    for life in lives {
        life.stop();
    }
    let until = Instant::now() + time;
    for life in lives {
        life.wait(until);
    }
}

impl Machine {
    /// Runs `script` on a thread of its own, with the stack that scripts may use. Needs
    /// [`Need::Worker`].
    pub fn start_thread(
        &self,
        script: impl FnOnce() + Send + 'static,
    ) -> Result<io::Result<()>, Denied> {
        self.need(Need::Worker)?;
        let thread = std::thread::Builder::new()
            .name("bmux-js-worker".to_string())
            .stack_size(SCRIPT_STACK_BYTES)
            .spawn(move || {
                bmux_js::stack::set_thread_stack(SCRIPT_STACK_BYTES - (64 << 10));
                script();
            });
        Ok(thread.map(drop))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::machine::tasks::Pool;

    fn parcel(bytes: &[u8], ports: Vec<Half>) -> Letter {
        Letter::Parcel(Parcel {
            bytes: bytes.to_vec(),
            ports,
            ..Parcel::default()
        })
    }

    fn bytes(received: Received) -> Vec<u8> {
        match received {
            Received::Letter(Letter::Parcel(parcel)) => parcel.bytes,
            _ => panic!("no parcel"),
        }
    }

    #[test]
    fn what_was_sent_arrives_before_the_end() {
        let [a, b] = Half::pair();
        a.send(parcel(b"1", Vec::new()), None).unwrap();
        a.send(parcel(b"2", Vec::new()), None).unwrap();
        assert!(matches!(a.receive(), Received::Nothing));
        drop(a);
        assert_eq!(b.waiting(), 3);
        assert_eq!(bytes(b.receive()), b"1");
        assert_eq!(bytes(b.receive()), b"2");
        assert!(matches!(b.receive(), Received::Closed));
        // Nobody is there.
        b.send(parcel(b"3", Vec::new()), None).unwrap();
    }

    #[test]
    fn who_listens_hears_of_each_letter_and_the_end() {
        let pool = Pool::default();
        let [a, b] = Half::pair();
        a.send(parcel(b"1", Vec::new()), None).unwrap();
        b.hear(pool.signal(7));
        assert_eq!(pool.count_done(), 1);
        a.send(parcel(b"2", Vec::new()), None).unwrap();
        drop(a);
        assert_eq!(pool.count_done(), 3);
        b.unhear();
        assert_eq!(b.waiting(), 3);
    }

    /// Whoever comes first: who hears must be told.
    #[test]
    fn an_end_that_goes_while_the_other_begins_to_listen_is_told() {
        const ROUNDS: usize = 20_000;
        let pool = Pool::default();
        let (left, right): (Vec<_>, Vec<_>) = (0..ROUNDS)
            .map(|_| <(Half, Half)>::from(Half::pair()))
            .unzip();
        // Which round each of the two is in. They start it together, one of them a bit later,
        // each time by another bit.
        let turns = [AtomicU32::new(0), AtomicU32::new(0)];
        let meet = |own: usize, round: usize, late: usize| {
            turns[own].fetch_add(1, Ordering::SeqCst);
            let round = u32::try_from(round).unwrap();
            while turns[1 - own].load(Ordering::SeqCst) <= round {
                std::hint::spin_loop();
            }
            for _ in 0..late {
                std::hint::spin_loop();
            }
        };
        std::thread::scope(|scope| {
            scope.spawn(|| {
                for (round, half) in left.into_iter().enumerate() {
                    meet(0, round, round % 32);
                    drop(half);
                }
            });
            for (round, half) in right.iter().enumerate() {
                meet(1, round, round / 32 % 32);
                half.hear(pool.signal(round as u64));
            }
        });
        let mut told = vec![0; ROUNDS];
        while let Some((round, _)) = pool.take() {
            told[usize::try_from(round).unwrap()] += 1;
        }
        let missed = told.iter().filter(|times| **times == 0).count();
        assert_eq!(missed, 0);
        // It may have been told twice, which changes nothing.
        assert!(told.iter().all(|times| *times <= 2));
        assert!(matches!(right[0].receive(), Received::Closed));
        assert!(matches!(right[0].receive(), Received::Closed));
    }

    /// Neither waits for the other.
    #[test]
    fn both_ends_can_begin_to_listen_at_once() {
        let pool = Pool::default();
        for _ in 0..10_000 {
            let [a, b] = Half::pair();
            std::thread::scope(|scope| {
                scope.spawn(|| a.hear(pool.signal(1)));
                b.hear(pool.signal(2));
            });
        }
        // The end that goes first tells the other.
        assert_eq!(pool.count_done(), 10_000);
    }

    #[test]
    fn only_so_much_waits() {
        let [a, b] = Half::pair();
        // One letter always may.
        a.send(parcel(&[0; 1000], Vec::new()), Some(10)).unwrap();
        assert_eq!(a.send(parcel(b"", Vec::new()), Some(1000)), Err(Full));
        b.receive();
        a.send(parcel(b"", Vec::new()), Some(1000)).unwrap();
    }

    #[test]
    fn an_end_that_is_sent_to_itself_closes_the_channel() {
        let [a, b] = Half::pair();
        a.send(parcel(b"", vec![b]), None).unwrap();
        assert!(matches!(a.receive(), Received::Closed));
    }

    #[test]
    fn members_hear_each_other_but_not_themselves() {
        let group = Group::default();
        let (first, a) = group.join("x");
        let (second, b) = group.join("x");
        let (_, other) = group.join("y");
        group.tell("x", first, b"hi", &[], None).unwrap();
        assert!(matches!(a.receive(), Received::Nothing));
        assert_eq!(bytes(b.receive()), b"hi");
        assert!(matches!(other.receive(), Received::Nothing));
        drop(a);
        group.leave("x", second);
        assert!(!locked(&group.channels).contains_key("x"));
    }

    #[test]
    fn a_thread_can_be_stopped_before_it_starts() {
        let life = Life::default();
        life.stop();
        let pool = Pool::default();
        assert!(!life.starts(Arc::default(), pool.signal(1)));

        let life = Life::default();
        let interrupt = Arc::new(AtomicBool::new(false));
        assert!(life.starts(Arc::clone(&interrupt), pool.signal(1)));
        life.stop();
        assert!(interrupt.load(Ordering::Relaxed) && pool.count_done() == 1);
        assert!(!life.has_ended());
        life.end();
        life.wait(Instant::now() + Duration::from_secs(60));
    }
}
