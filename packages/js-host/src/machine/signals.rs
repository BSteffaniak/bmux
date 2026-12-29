//! The signals that a script listens for.
//!
//! The first listener starts a thread that waits for them. The system can forget none of what was
//! asked for once, so a signal that has lost its listeners still comes to that thread, which then
//! ends the program by it.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use super::tasks::Signal;
use super::terminal::Raw;

const HANGUP: i32 = 1;
/// Ctrl-C.
const INTERRUPT: i32 = 2;
const TERMINATE: i32 = 15;

/// How long a Ctrl-C waits for the script before another one ends the program. One press can come
/// twice: from the terminal, and from a program that passes it on.
const PATIENCE: Duration = Duration::from_secs(2);

/// Which signals the script of a [`Host`](crate::Host) listens for. Those of a default one listen
/// for none.
#[derive(Clone, Default)]
pub struct Signals(Arc<Shared>);

#[derive(Default)]
struct Shared {
    heard: Mutex<Heard>,
    /// The terminals to restore before a signal ends the program.
    raw: Arc<Mutex<Raw>>,
}

/// What is done about a signal.
#[derive(Debug, PartialEq, Eq)]
enum Fate {
    /// The script hears of it.
    Told,
    /// The prompt sees to it.
    Left,
    /// What the system does if nobody listens.
    Default,
}

struct Prompt {
    /// Stops what runs.
    interrupt: Arc<AtomicBool>,
    /// Ends the program by another signal.
    end: fn(i32),
}

#[derive(Default)]
struct Heard {
    listeners: BTreeMap<i32, Signal>,
    /// Those that come to the thread.
    caught: BTreeSet<i32>,
    /// How often [`INTERRUPT`] came that the script has not heard of yet, and since when it
    /// could have.
    interrupts: usize,
    since: Option<Instant>,
    /// The script waits for a program, whose terminal it may be.
    in_program: bool,
    /// An input of a prompt runs, which [`INTERRUPT`] stops.
    in_input: bool,
    /// The script belongs to a prompt, which sees to those that can end it.
    prompt: Option<Prompt>,
    /// Gets all that are caught instead, for a program without a script.
    relay: Option<Relay>,
    catcher: Option<system::Catcher>,
}

type Relay = Arc<dyn Fn(i32) + Send + Sync>;

impl Heard {
    fn is_told(&self, number: i32) -> bool {
        self.listeners.contains_key(&number) && !(number == INTERRUPT && self.in_input)
    }

    /// Without what a second [`INTERRUPT`] may do.
    fn fate(&self, number: i32) -> Fate {
        if self.is_told(number) {
            Fate::Told
        } else if self.prompt.is_some() && matches!(number, HANGUP | INTERRUPT | TERMINATE) {
            Fate::Left
        } else {
            Fate::Default
        }
    }

    /// Notes a signal that came.
    fn arrived(&mut self, number: i32, now: Instant) -> Fate {
        let fate = self.fate(number);
        if fate == Fate::Told {
            if number == INTERRUPT {
                let is_stuck = |since| now.saturating_duration_since(since) >= PATIENCE;
                if !self.in_program && self.prompt.is_none() && self.since.is_some_and(is_stuck) {
                    return Fate::Default;
                }
                self.interrupts += 1;
                self.since.get_or_insert(now);
            }
            if let Some(listener) = self.listeners.get(&number) {
                listener.send();
            }
        }
        fate
    }

    /// Notes that the script is told of a signal now.
    fn told(&mut self, number: i32, now: Instant) {
        if number == INTERRUPT {
            self.interrupts = self.interrupts.saturating_sub(1);
            self.since = (self.interrupts > 0).then_some(now);
        }
    }

    fn forget(&mut self, number: i32) {
        self.listeners.remove(&number);
        if number == INTERRUPT {
            self.interrupts = 0;
            self.since = None;
        }
    }

    const fn set_in_program(&mut self, is_in: bool, now: Instant) {
        self.in_program = is_in;
        // It could not hear of it before.
        if let Some(since) = &mut self.since {
            *since = now;
        }
    }
}

impl Signals {
    pub(super) fn new(raw: Arc<Mutex<Raw>>) -> Self {
        Self(Arc::new(Shared {
            heard: Mutex::default(),
            raw,
        }))
    }

    /// Whether signals `number` are seen to here, as the script has listened for them once. What
    /// is done about each is then decided in this one place: it depends on what the script does
    /// at that moment, which the signal can change.
    #[must_use]
    pub fn takes(&self, number: i32) -> bool {
        self.0.heard().caught.contains(&number)
    }

    /// Has `tell` tell the event loop of each signal `number` from now on.
    ///
    /// # Errors
    ///
    /// * The system gives none of these signals to programs, or no thread can wait for them.
    pub fn listen(&self, number: i32, tell: Signal) -> io::Result<()> {
        let mut heard = self.0.heard();
        if !heard.caught.contains(&number) && system::may_catch(number)? {
            let catcher = heard.catcher.take();
            let catcher = system::catch(catcher, number, &self.0)?;
            heard.catcher = Some(catcher);
            heard.caught.insert(number);
        }
        heard.listeners.insert(number, tell);
        drop(heard);
        Ok(())
    }

    /// Has the signals that end programs come here though the script does not listen for them, as
    /// a terminal has to be as before when they do.
    pub(super) fn guard(&self) {
        for number in system::GUARDED {
            let mut heard = self.0.heard();
            if heard.caught.contains(number) {
                continue;
            }
            // Without it, the terminal is not restored.
            if let Ok(catcher) = system::catch(heard.catcher.take(), *number, &self.0) {
                heard.catcher = Some(catcher);
                heard.caught.insert(*number);
            }
        }
    }

    /// Has `tell` get the signals `numbers`, which then do nothing else, for a program that waits
    /// for another one and has no script. It is called on another thread.
    ///
    /// # Errors
    ///
    /// * As for [`Self::listen`].
    pub fn relay(
        &self,
        numbers: &[i32],
        tell: impl Fn(i32) + Send + Sync + 'static,
    ) -> io::Result<()> {
        let mut heard = self.0.heard();
        heard.relay = Some(Arc::new(tell));
        for number in numbers {
            if system::may_catch(*number)? {
                let catcher = heard.catcher.take();
                heard.catcher = Some(system::catch(catcher, *number, &self.0)?);
                heard.caught.insert(*number);
            }
        }
        drop(heard);
        Ok(())
    }

    /// Ends the program by a signal, as if nobody listened for it.
    pub fn end_by(&self, number: i32) {
        self.0.act_by_default(number);
    }

    /// The script no longer listens: the signal does what it does to any program.
    pub fn forget(&self, number: i32) {
        self.0.heard().forget(number);
    }

    /// The script ended.
    pub fn forget_all(&self) {
        let mut heard = self.0.heard();
        heard.listeners.clear();
        heard.forget(INTERRUPT);
    }

    /// The script is told of one now.
    pub fn told(&self, number: i32) {
        self.0.heard().told(number, Instant::now());
    }

    /// Whether the script waits for a program that it started.
    pub fn set_in_program(&self, is_in: bool) {
        self.0.heard().set_in_program(is_in, Instant::now());
    }

    /// Whether an input of a prompt runs.
    pub fn set_in_input(&self, is_in: bool) {
        self.0.heard().in_input = is_in;
    }

    /// From now on, SIGINT sets `interrupt` while the script does not listen, and `end` is called
    /// with SIGTERM and SIGHUP.
    pub fn set_prompt(&self, interrupt: Arc<AtomicBool>, end: fn(i32)) {
        self.0.heard().prompt = Some(Prompt { interrupt, end });
    }

    /// For a signal that the script sent to itself: if it ends the program, nothing of the script
    /// runs after that, as in any program.
    pub(super) fn sent_to_itself(&self, number: i32) {
        let heard = self.0.heard();
        let ends = heard.caught.contains(&number) && heard.fate(number) == Fate::Default;
        drop(heard);
        if ends {
            self.0.act_by_default(number);
        }
    }
}

impl Shared {
    fn heard(&self) -> MutexGuard<'_, Heard> {
        self.heard.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn arrived(&self, number: i32) {
        let mut heard = self.heard();
        if let Some(relay) = heard.relay.clone() {
            drop(heard);
            relay(number);
            return;
        }
        let fate = heard.arrived(number, Instant::now());
        let end = match &heard.prompt {
            Some(prompt) if fate == Fate::Left => {
                if number == INTERRUPT {
                    // Before the next input can begin, which this is not for.
                    prompt.interrupt.store(true, Ordering::Relaxed);
                    return;
                }
                Some(prompt.end)
            }
            _ => None,
        };
        drop(heard);
        if let Some(end) = end {
            end(number);
        } else if fate == Fate::Default {
            self.act_by_default(number);
        }
    }

    /// Returns only if the signal does not end programs.
    fn act_by_default(&self, number: i32) {
        if system::ends(number) {
            // Who holds it waits for that terminal, maybe for long.
            if let Ok(mut raw) = self.raw.try_lock() {
                drop(std::mem::take(&mut *raw));
            }
        }
        system::act_by_default(number);
    }
}

#[cfg(unix)]
mod system {
    use std::io;
    use std::sync::Arc;

    use signal_hook::consts::signal::{
        SIGCHLD, SIGCONT, SIGFPE, SIGHUP, SIGILL, SIGINT, SIGIO, SIGKILL, SIGQUIT, SIGSEGV,
        SIGSTOP, SIGTERM, SIGTSTP, SIGTTIN, SIGTTOU, SIGURG, SIGWINCH,
    };
    use signal_hook::iterator::{Handle, Signals};
    use signal_hook::low_level::emulate_default_handler;

    use super::Shared;

    pub type Catcher = Handle;

    /// What people and other programs end one by.
    pub const GUARDED: &[i32] = &[SIGHUP, SIGINT, SIGQUIT, SIGTERM];

    /// Whether a signal can come to a listener at all. An error is that of the system.
    pub fn may_catch(number: i32) -> io::Result<bool> {
        match number {
            SIGKILL | SIGSTOP => Err(rustix::io::Errno::INVAL.into()),
            // They tell of errors in the program itself, which cannot go on after one.
            SIGFPE | SIGILL | SIGSEGV => Ok(false),
            _ => Ok(true),
        }
    }

    /// Has a signal come to the thread, which starts with the first one.
    pub fn catch(
        catcher: Option<Catcher>,
        number: i32,
        shared: &Arc<Shared>,
    ) -> io::Result<Catcher> {
        if let Some(catcher) = catcher {
            catcher.add_signal(number)?;
            return Ok(catcher);
        }
        let mut signals = Signals::new([number])?;
        let catcher = signals.handle();
        let shared = Arc::clone(shared);
        std::thread::Builder::new()
            .name("bmux-js-signals".to_string())
            .spawn(move || {
                for number in &mut signals {
                    shared.arrived(number);
                }
            })?;
        Ok(catcher)
    }

    /// Whether a signal ends programs that do not listen for it.
    pub const fn ends(number: i32) -> bool {
        !matches!(
            number,
            SIGCHLD | SIGCONT | SIGIO | SIGTSTP | SIGTTIN | SIGTTOU | SIGURG | SIGWINCH
        )
    }

    pub fn act_by_default(number: i32) {
        if emulate_default_handler(number).is_err() {
            // One of those that only some systems have.
            std::process::exit(128 + number);
        }
    }
}

/// What a console tells programs, by the numbers that Node gives it.
#[cfg(windows)]
mod system {
    use std::io;
    use std::sync::Arc;

    use switchy_async::runtime::{Builder, Runtime};
    use switchy_async::signal::windows;

    use super::{HANGUP, INTERRUPT, Shared};

    /// Ctrl-Break.
    const BREAK: i32 = 21;
    /// Ctrl-C is a key like others while a console gives each at once.
    pub const GUARDED: &[i32] = &[BREAK];
    /// `STATUS_CONTROL_C_EXIT`
    const ENDED: i32 = 0xC000_013A_u32.cast_signed();

    /// Each has a thread of its own.
    pub struct Catcher;

    #[allow(clippy::unnecessary_wraps)] // Unix refuses some.
    pub const fn may_catch(number: i32) -> io::Result<bool> {
        // The others never come.
        Ok(matches!(number, HANGUP | INTERRUPT | BREAK))
    }

    pub fn catch(_: Option<Catcher>, number: i32, shared: &Arc<Shared>) -> io::Result<Catcher> {
        let runtime = Builder::new_current_thread().enable_all().build()?;
        let shared = Arc::clone(shared);
        let arrived = move || shared.arrived(number);
        match number {
            HANGUP => {
                let mut events = runtime.block_on(async { windows::ctrl_close() })?;
                start(runtime, async move {
                    while events.recv().await.is_some() {
                        arrived();
                    }
                })
            }
            INTERRUPT => {
                let mut events = runtime.block_on(async { windows::ctrl_c() })?;
                start(runtime, async move {
                    while events.recv().await.is_some() {
                        arrived();
                    }
                })
            }
            _ => {
                let mut events = runtime.block_on(async { windows::ctrl_break() })?;
                start(runtime, async move {
                    while events.recv().await.is_some() {
                        arrived();
                    }
                })
            }
        }
    }

    fn start(
        runtime: Runtime,
        listen: impl Future<Output = ()> + Send + 'static,
    ) -> io::Result<Catcher> {
        std::thread::Builder::new()
            .name("bmux-js-signals".to_string())
            .spawn(move || runtime.block_on(listen))?;
        Ok(Catcher)
    }

    pub const fn ends(_: i32) -> bool {
        true
    }

    pub fn act_by_default(_: i32) {
        std::process::exit(ENDED);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::machine::tasks::Pool;

    fn listening(pool: &Pool, numbers: &[i32]) -> Heard {
        let listeners = numbers.iter().map(|number| (*number, pool.signal(1)));
        Heard {
            listeners: listeners.collect(),
            ..Heard::default()
        }
    }

    #[test]
    fn a_second_interrupt_ends_only_who_did_not_come_to_the_first_for_long() {
        let pool = Pool::default();
        let start = Instant::now();
        let at = |millis| start + Duration::from_millis(millis);
        let mut heard = listening(&pool, &[INTERRUPT, TERMINATE]);
        assert_eq!(heard.arrived(INTERRUPT, at(0)), Fate::Told);
        // The same press.
        assert_eq!(heard.arrived(INTERRUPT, at(5)), Fate::Told);
        assert_eq!(heard.arrived(INTERRUPT, at(1999)), Fate::Told);
        assert_eq!(pool.count_done(), 3);
        // Others never do.
        assert_eq!(heard.arrived(TERMINATE, at(10_000)), Fate::Told);
        assert_eq!(heard.arrived(TERMINATE, at(20_000)), Fate::Told);
        assert_eq!(heard.arrived(INTERRUPT, at(2000)), Fate::Default);

        // It comes to one after the other.
        heard.told(INTERRUPT, at(3000));
        assert_eq!(heard.arrived(INTERRUPT, at(4999)), Fate::Told);
        assert_eq!(heard.arrived(INTERRUPT, at(5000)), Fate::Default);
        for _ in 0..3 {
            heard.told(INTERRUPT, at(6000));
        }
        assert_eq!(heard.arrived(INTERRUPT, at(60_000)), Fate::Told);
        heard.forget(INTERRUPT);
        assert_eq!(heard.arrived(INTERRUPT, at(60_000)), Fate::Default);
        heard.listeners.insert(INTERRUPT, pool.signal(2));
        assert_eq!(heard.arrived(INTERRUPT, at(90_000)), Fate::Told);
    }

    #[test]
    fn interrupts_of_a_program_do_not_end_who_waits_for_it() {
        let pool = Pool::default();
        let start = Instant::now();
        let at = |seconds| start + Duration::from_secs(seconds);
        let mut heard = listening(&pool, &[INTERRUPT]);
        heard.set_in_program(true, at(0));
        for time in [0, 10, 20] {
            assert_eq!(heard.arrived(INTERRUPT, at(time)), Fate::Told);
        }
        // Only now it can come to them.
        heard.set_in_program(false, at(30));
        assert_eq!(heard.arrived(INTERRUPT, at(31)), Fate::Told);
        assert_eq!(heard.arrived(INTERRUPT, at(32)), Fate::Default);
    }

    #[test]
    fn a_prompt_sees_to_what_nobody_listens_for() {
        let pool = Pool::default();
        let now = Instant::now();
        let mut heard = listening(&pool, &[INTERRUPT, HANGUP]);
        heard.prompt = Some(Prompt {
            interrupt: Arc::default(),
            end: |_| {},
        });
        assert_eq!(heard.arrived(TERMINATE, now), Fate::Left);
        assert_eq!(heard.arrived(HANGUP, now), Fate::Told);
        assert_eq!(heard.arrived(INTERRUPT, now), Fate::Told);
        assert_eq!(heard.arrived(12, now), Fate::Default);
        heard.in_input = true;
        assert_eq!(heard.arrived(INTERRUPT, now), Fate::Left);
        assert_eq!(heard.arrived(HANGUP, now), Fate::Told);
    }

    #[test]
    fn a_prompt_is_told_only_of_what_the_script_does_not_hear() {
        let pool = Pool::default();
        let signals = Signals::default();
        let interrupt = Arc::new(AtomicBool::new(false));
        signals.set_prompt(Arc::clone(&interrupt), |_| {});
        assert!(!signals.takes(INTERRUPT));
        let mut heard = signals.0.heard();
        heard.listeners.insert(INTERRUPT, pool.signal(1));
        heard.caught.insert(INTERRUPT);
        drop(heard);
        signals.0.arrived(INTERRUPT);
        // The listener runs now, and nobody else may take the signal for one that stops it.
        signals.set_in_input(true);
        assert!(signals.takes(INTERRUPT));
        assert!(!interrupt.load(Ordering::Relaxed));
        // The next one is for that.
        signals.0.arrived(INTERRUPT);
        assert!(interrupt.swap(false, Ordering::Relaxed));
        signals.set_in_input(false);
        signals.forget(INTERRUPT);
        signals.0.arrived(INTERRUPT);
        assert!(signals.takes(INTERRUPT));
        assert!(interrupt.load(Ordering::Relaxed));
    }
}
