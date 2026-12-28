//! A configuration that follows its files while the program runs.
//!
//! [`Reloader`] looks at the paths of the last capture, gathers the writes of an editor, and
//! publishes a new numbered [`Snapshot`] when everything about the new configuration is valid.
//! [`Live`] is the handle the program reads and waits through; it never touches the disk.
use crate::{
    Codec, ConfigValue, Document, LoadContext, Loader, Problem, ReloadRules, TomlCodec, ValuePath,
    WatchSet,
};
use std::collections::BTreeMap;
use std::future::Future;
use std::marker::PhantomData;
use std::pin::Pin;
use std::sync::{Arc, PoisonError};
use std::task::{Context, Poll, Waker};
use std::time::Duration;
// simulation-safe: only names the type; every reading is `switchy_time`'s
use std::time::Instant;
use switchy_thread::sync::{Condvar, Mutex, MutexGuard, RwLock};

/// One configuration, whole and unchanging.
#[derive(Clone)]
pub struct Snapshot<T> {
    number: u64,
    value: T,
    awaiting_restart: Vec<ValuePath>,
}
impl<T> Snapshot<T> {
    /// Its number: one for the first, and one more for each that follows.
    pub fn number(&self) -> u64 {
        self.number
    }
    /// The configuration. Settings that need a restart have the value the program started with.
    pub fn value(&self) -> &T {
        &self.value
    }
    /// The settings that are different in the files and need a restart to change.
    pub fn awaiting_restart(&self) -> &[ValuePath] {
        &self.awaiting_restart
    }
}
impl<T> std::ops::Deref for Snapshot<T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.value
    }
}
impl<T> std::fmt::Debug for Snapshot<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Snapshot")
            .field("number", &self.number)
            .finish_non_exhaustive()
    }
}
/// What happened since a [`Subscription`] was last asked.
#[derive(Debug)]
pub struct Update<T> {
    /// The current snapshot.
    pub snapshot: Arc<Snapshot<T>>,
    /// Whether the snapshot is one the subscription has not told of before.
    pub is_new: bool,
    /// What is wrong with the files now. The snapshot is then still the last good one.
    pub problem: Option<Arc<Problem>>,
}
struct Shared<T> {
    // Apart from the rest, so that reading waits for nothing but another pointer copy.
    current: RwLock<Arc<Snapshot<T>>>,
    state: Mutex<State>,
    changed: Condvar,
}
#[derive(Default)]
struct State {
    /// Counts new snapshots and new or solved problems.
    events: u64,
    problem: Option<Arc<Problem>>,
    waiting: BTreeMap<u64, Waker>,
    next_waiter: u64,
}
/// A cheap handle on the current [`Snapshot`]. Clones share it. Nothing here reads the disk.
pub struct Live<T>(Arc<Shared<T>>);
impl<T> Clone for Live<T> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}
impl<T> std::fmt::Debug for Live<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Live({})", self.number())
    }
}
impl<T> Live<T> {
    /// A configuration that nothing changes, for programs and tests that have no files.
    pub fn fixed(value: T) -> Self {
        Self(Arc::new(Shared {
            current: RwLock::new(Arc::new(Snapshot {
                number: 1,
                value,
                awaiting_restart: Vec::new(),
            })),
            state: Mutex::default(),
            changed: Condvar::new(),
        }))
    }
    /// The current snapshot. It stays as it is while the caller holds it; ask again for a
    /// newer one.
    pub fn current(&self) -> Arc<Snapshot<T>> {
        self.0
            .current
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
    /// The number of the current snapshot.
    pub fn number(&self) -> u64 {
        self.current().number
    }
    /// What is wrong with the files now, if the last look at them failed.
    pub fn problem(&self) -> Option<Arc<Problem>> {
        self.state().problem.clone()
    }
    /// Follow changes from here on.
    pub fn subscribe(&self) -> Subscription<T> {
        let state = self.state();
        let subscription = Subscription {
            live: self.clone(),
            events: state.events,
            number: self.number(),
        };
        drop(state);
        subscription
    }
    /// Wait for a snapshot with a number above `number`.
    pub async fn newer_than(&self, number: u64) -> Arc<Snapshot<T>> {
        let mut subscription = self.subscribe();
        loop {
            let current = self.current();
            if current.number > number {
                return current;
            }
            subscription.changed().await;
        }
    }
    fn state(&self) -> MutexGuard<'_, State> {
        self.0.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
    /// Tell of a new snapshot, or of a new or solved problem.
    fn tell(&self, snapshot: Option<Snapshot<T>>, problem: Option<Arc<Problem>>) {
        let mut state = self.state();
        if let Some(snapshot) = snapshot {
            *self
                .0
                .current
                .write()
                .unwrap_or_else(PoisonError::into_inner) = Arc::new(snapshot);
        }
        state.events += 1;
        state.problem = problem;
        let waiting = std::mem::take(&mut state.waiting);
        drop(state);
        self.0.changed.notify_all();
        waiting.into_values().for_each(Waker::wake);
    }
}
/// One consumer's place in the changes of a [`Live`]. It tells of the newest state, not of every
/// step on the way there.
pub struct Subscription<T> {
    live: Live<T>,
    events: u64,
    number: u64,
}
impl<T> std::fmt::Debug for Subscription<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Subscription({})", self.number)
    }
}
impl<T> Subscription<T> {
    /// The handle this follows.
    pub fn live(&self) -> &Live<T> {
        &self.live
    }
    /// What changed since the last call, if anything did.
    pub fn try_changed(&mut self) -> Option<Update<T>> {
        let live = self.live.clone();
        self.take(&live.state())
    }
    /// Wait until a snapshot is published, or a problem appears or is solved. Works in any
    /// async runtime, and nothing is lost when the future is dropped, so it can stand in a
    /// `select`. It never finishes when nothing changes any more.
    pub fn changed(&mut self) -> Changed<'_, T> {
        Changed {
            subscription: self,
            waiter: None,
        }
    }
    /// [`Self::changed`] for a thread, waiting at most `limit`.
    pub fn changed_within(&mut self, limit: Duration) -> Option<Update<T>> {
        let live = self.live.clone();
        let (state, _) = live
            .0
            .changed
            .wait_timeout_while(live.state(), limit, |state| state.events == self.events)
            .unwrap_or_else(PoisonError::into_inner);
        self.take(&state)
    }
    fn take(&mut self, state: &State) -> Option<Update<T>> {
        if state.events == self.events {
            return None;
        }
        self.events = state.events;
        let snapshot = self.live.current();
        let is_new = snapshot.number != self.number;
        self.number = snapshot.number;
        Some(Update {
            snapshot,
            is_new,
            problem: state.problem.clone(),
        })
    }
}
/// The future of [`Subscription::changed`].
#[derive(Debug)]
pub struct Changed<'a, T> {
    subscription: &'a mut Subscription<T>,
    waiter: Option<u64>,
}
impl<T> Future for Changed<'_, T> {
    type Output = Update<T>;
    fn poll(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Update<T>> {
        let live = self.subscription.live.clone();
        let mut state = live.state();
        if let Some(update) = self.subscription.take(&state) {
            return Poll::Ready(update);
        }
        let waiter = *self.waiter.get_or_insert_with(|| {
            state.next_waiter += 1;
            state.next_waiter
        });
        state.waiting.insert(waiter, context.waker().clone());
        Poll::Pending
    }
}
impl<T> Drop for Changed<'_, T> {
    fn drop(&mut self) {
        if let Some(waiter) = self.waiter {
            self.subscription.live.state().waiting.remove(&waiter);
        }
    }
}
/// What one reading of the sources gave.
#[derive(Debug)]
pub struct Reading {
    /// Every path the reading depended on, each noted before it was read.
    pub watch: WatchSet,
    /// The composed configuration, already known to be valid as a whole.
    pub document: Result<Document, Box<Problem>>,
}
/// Where a [`Reloader`] gets its configuration. [`Layered`] is the one for a [`Loader`].
pub trait LiveSource {
    /// The decoded configuration.
    type Value;
    /// Read, compose and check the whole configuration. This is the only step that may touch
    /// the disk. Give default values their place in the document too: then a user who writes a
    /// default out is not told that it needs a restart.
    fn read(&mut self) -> Reading;
    /// Decode what [`Self::read`] composed, in which settings that need a restart may have been
    /// put back to their running values.
    fn decode(&self, document: &Document) -> Result<Self::Value, Box<Problem>>;
    /// Which settings are live. Asked again at every look, so the answer may change while the
    /// program runs; give the same `Arc` when it did not.
    fn rules(&self) -> Arc<ReloadRules>;
    /// Call `wake` whenever [`Self::rules`] has another answer. False if the source cannot; then
    /// it is asked by the clock, also where the system tells of changed files.
    fn tell_of_rules(&mut self, wake: Wake) -> bool {
        let _ = wake;
        false
    }
}
/// Makes a [`Reloader`] on its own thread look at once. Clones wake the same one, and after its
/// end nothing.
#[derive(Clone)]
pub struct Wake(Arc<dyn Fn() + Send + Sync>);
impl Wake {
    /// Something may have changed.
    pub fn wake(&self) {
        (self.0)();
    }
}
impl std::fmt::Debug for Wake {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Wake")
    }
}
/// Has the system tell of changes at the paths of a [`WatchSet`], and no longer at those of the
/// last call. It returns whether every change will be told.
pub type Follow = Box<dyn FnMut(&WatchSet) -> bool + Send>;
type Check<T> = Box<dyn Fn(&T) -> Result<(), Box<Problem>> + Send>;
/// The layers of a [`Loader`], captured with the same explicit context each time.
pub struct Layered<T, C = TomlCodec> {
    loader: Loader,
    context: LoadContext,
    codec: C,
    rules: Arc<ReloadRules>,
    check: Option<Check<T>>,
    decoded: PhantomData<fn() -> T>,
}
impl<T> std::fmt::Debug for Layered<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Layered").finish_non_exhaustive()
    }
}
impl<T> Layered<T> {
    /// TOML layers.
    pub fn new(loader: Loader, context: LoadContext, rules: ReloadRules) -> Self {
        Self::with_codec(loader, context, rules, TomlCodec)
    }
}
impl<T, C> Layered<T, C> {
    /// Layers in the format of `codec`.
    pub fn with_codec(loader: Loader, context: LoadContext, rules: ReloadRules, codec: C) -> Self {
        Self {
            loader,
            context,
            codec,
            rules: Arc::new(rules),
            check: None,
            decoded: PhantomData,
        }
    }
    /// Also refuse a configuration that decodes but fails `check`. A key given with
    /// [`Problem::about`] is found in its file.
    #[must_use]
    pub fn check(
        mut self,
        check: impl Fn(&T) -> Result<(), Box<Problem>> + Send + 'static,
    ) -> Self {
        self.check = Some(Box::new(check));
        self
    }
}
impl<T: serde::de::DeserializeOwned, C: Codec> LiveSource for Layered<T, C> {
    type Value = T;
    fn read(&mut self) -> Reading {
        let seen = self.loader.observe(&self.context);
        let document = match seen.captured {
            Err(error) => Err(Problem::from_capture(error, seen.failed_file.as_deref()).into()),
            // Going on without the file would put its settings back to their defaults.
            Ok(_) if !seen.dangling.is_empty() => Err(Problem::dangling(&seen.dangling[0]).into()),
            Ok(captured) => captured
                .resolve(&self.codec)
                .map_err(|error| Problem::from_error(error, &captured).into())
                .and_then(|resolved| {
                    let value = resolved.decode_located().map_err(|failure| {
                        Box::new(Problem::from_decode(&failure, &captured, &self.codec))
                    })?;
                    if let Some(Err(problem)) = self.check.as_ref().map(|check| check(&value)) {
                        return Err(match resolved.document.origin(&problem.key) {
                            Some(source) if !problem.key.is_empty() => {
                                problem.found_in(&captured, &self.codec, source).into()
                            }
                            _ => problem,
                        });
                    }
                    Ok(resolved.document)
                }),
        };
        Reading {
            watch: seen.watch,
            document,
        }
    }
    fn decode(&self, document: &Document) -> Result<T, Box<Problem>> {
        let value = document.decode_located().map_err(|failure| {
            Box::new(
                Problem::new(failure.error.kind, "the value is not valid")
                    .about(failure.path.clone()),
            )
        })?;
        if let Some(check) = &self.check {
            check(&value)?;
        }
        Ok(value)
    }
    fn rules(&self) -> Arc<ReloadRules> {
        self.rules.clone()
    }
    fn tell_of_rules(&mut self, _: Wake) -> bool {
        // They stay the same.
        true
    }
}
/// How a [`Reloader`] paces itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Timing {
    /// Time between two looks at the watched paths.
    pub interval: Duration,
    /// How long the paths must stay the same before they are read, so that the writes of one
    /// save are taken together.
    pub quiet: Duration,
    /// The longest time that changes are gathered before they are read all the same.
    pub gather: Duration,
    /// When to read once more after a reading. It catches a write so close to the reading that
    /// the filesystem gave both the same time.
    pub confirm: Duration,
    /// Time between two looks while the system tells of every change: some file systems and
    /// programs change files in ways that it does not see.
    pub untold: Duration,
}
impl Default for Timing {
    fn default() -> Self {
        Self {
            interval: Duration::from_millis(250),
            quiet: Duration::from_millis(100),
            gather: Duration::from_secs(2),
            confirm: Duration::from_secs(2),
            untold: Duration::from_secs(30),
        }
    }
}
/// Finds changes of the sources and publishes them to a [`Live`].
///
/// It looks at exactly the paths of the last reading, those that were absent included. While the
/// files are invalid it also keeps looking at the paths of the last good reading, because a
/// failed one ends before it gets to all of them.
pub struct Reloader<S: LiveSource> {
    source: S,
    live: Live<S::Value>,
    timing: Timing,
    /// The effective document of the current snapshot.
    running: ConfigValue,
    rules: Arc<ReloadRules>,
    /// The paths of the last good reading.
    good: WatchSet,
    /// The watched paths as last seen.
    seen: WatchSet,
    gathering: Option<Gathering>,
    confirm: Confirm,
    /// Whether changes are told, and so seen at once.
    told: bool,
}
/// Changes that are not read yet.
struct Gathering {
    began: Instant,
    /// Until when the paths must stay the same.
    until: Instant,
    /// The last one emptied a file, so the next is waited for.
    emptied: bool,
}
/// What comes after a look.
enum Next {
    /// Another look so much later.
    After(Duration),
    /// Nothing, until something changes.
    Rest,
}
/// Whether the last reading is still to be confirmed.
enum Confirm {
    FromNextPoll,
    At(Instant),
    Done,
}
impl<S: LiveSource> std::fmt::Debug for Reloader<S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Reloader")
            .field("live", &self.live)
            .field("watch", &self.seen)
            .finish_non_exhaustive()
    }
}
impl<S: LiveSource> Reloader<S> {
    /// Read the configuration for the first time. Nothing is running yet that could be kept, so
    /// an invalid one is an error for the caller to decide about.
    pub fn open(mut source: S, timing: Timing) -> Result<Self, Box<Problem>> {
        let reading = source.read();
        let document = reading.document?;
        let value = source.decode(&document)?;
        Ok(Self {
            rules: source.rules(),
            source,
            live: Live::fixed(value),
            timing,
            running: document.value,
            good: reading.watch.clone(),
            seen: reading.watch,
            gathering: None,
            confirm: Confirm::FromNextPoll,
            told: false,
        })
    }
    /// The handle that this publishes to.
    pub fn live(&self) -> Live<S::Value> {
        self.live.clone()
    }
    /// Where this gets the configuration.
    pub fn source(&self) -> &S {
        &self.source
    }
    /// The paths that are looked at.
    pub fn watched(&self) -> &WatchSet {
        &self.seen
    }
    /// Look at the watched paths at the time `now`, read them when a change has settled, and
    /// tell when to call again.
    pub fn poll(&mut self, now: Instant) -> Duration {
        match self.look(now) {
            Next::After(wait) => wait.min(self.timing.interval),
            Next::Rest => self.timing.interval,
        }
    }
    fn look(&mut self, now: Instant) -> Next {
        if matches!(self.confirm, Confirm::FromNextPoll) {
            self.confirm = Confirm::At(now + self.timing.confirm);
        }
        let look = self.seen.look_again();
        if look != self.seen {
            // One that is seen by the clock is seen some time after it happened. One that is told
            // is seen at once, so whoever writes a file anew has only just emptied it.
            let emptied = self.told && look.has_emptied_since(&self.seen);
            self.seen = look;
            self.gather(now, emptied);
        }
        if let Some(Gathering { began, until, .. }) = self.gathering {
            let latest = began + self.timing.gather;
            let ready = until.min(latest);
            if now < ready {
                return Next::After(ready - now);
            }
            if self.read(true, now >= latest) {
                self.gathering = None;
                self.confirm = Confirm::At(now + self.timing.confirm);
            } else {
                self.gather(now, false);
                return Next::After(self.timing.quiet);
            }
        } else if matches!(self.confirm, Confirm::At(at) if now >= at) {
            // Unsettled, it is a change that the next look finds.
            if !self.read(false, false) {
                return Next::After(self.timing.quiet);
            }
            self.confirm = Confirm::Done;
        } else if !Arc::ptr_eq(&self.rules, &self.source.rules()) {
            self.read(false, true);
        }
        match self.confirm {
            Confirm::At(at) => Next::After(at.saturating_duration_since(now)),
            Confirm::FromNextPoll | Confirm::Done => Next::Rest,
        }
    }
    /// Wait for the end of the changes that were seen `now`.
    fn gather(&mut self, now: Instant, emptied: bool) {
        let quiet = if emptied {
            self.timing.interval + self.timing.quiet
        } else {
            self.timing.quiet
        };
        self.gathering = Some(Gathering {
            began: self.gathering.as_ref().map_or(now, |changes| changes.began),
            until: now + quiet,
            emptied,
        });
    }
    /// Read the sources and publish what came of it. False when they changed since the last look,
    /// and so may have been read in the middle of a write: a file just emptied to be written anew
    /// is valid too. With `settle` that counts all the same.
    fn read(&mut self, edited: bool, settle: bool) -> bool {
        // Before the reading, so a write during it is seen by the next look.
        let good = self.good.look_again();
        let Reading {
            mut watch,
            document,
        } = self.source.read();
        self.rules = self.source.rules();
        let current = self.live.current();
        let next = document.and_then(|document| {
            let (value, awaiting_restart) = self.rules.hold(&self.running, &document.value);
            if value == self.running && awaiting_restart == current.awaiting_restart {
                return Ok(None);
            }
            let document = Document { value, ..document };
            let snapshot = Snapshot {
                number: current.number + 1,
                value: self.source.decode(&document)?,
                awaiting_restart,
            };
            Ok(Some((document.value, snapshot)))
        });
        if next.is_ok() && !settle && self.seen.look_again() != self.seen {
            return false;
        }
        let problem = self.live.problem();
        match next {
            Ok(next) => {
                self.good = watch.clone();
                self.seen = watch;
                if let Some((running, snapshot)) = next {
                    self.running = running;
                    self.live.tell(Some(snapshot), None);
                } else if problem.is_some() {
                    self.live.tell(None, None);
                }
            }
            Err(found) => {
                watch.merge(&good);
                let unsettled = !settle && watch.look_again() != watch;
                self.seen = watch;
                if unsettled {
                    return false;
                }
                if edited || problem.as_deref() != Some(&*found) {
                    self.live.tell(None, Some(Arc::from(found)));
                }
            }
        }
        true
    }
    /// Keep polling on a thread of its own until the returned guard is dropped.
    pub fn watch(self) -> std::io::Result<Watcher>
    where
        S: Send + 'static,
        S::Value: Send + Sync + 'static,
    {
        self.keep_looking(None::<fn(Wake) -> std::io::Result<Follow>>)
    }
    /// [`Self::watch`], but rest until the system tells of a change. `tell` gets what it has to
    /// call then, and makes what follows the watched paths. While that does not hear of every
    /// change, or if it cannot be made at all, this looks by the clock as [`Self::watch`] does.
    pub fn watch_told(
        self,
        tell: impl FnOnce(Wake) -> std::io::Result<Follow>,
    ) -> std::io::Result<Watcher>
    where
        S: Send + 'static,
        S::Value: Send + Sync + 'static,
    {
        self.keep_looking(Some(tell))
    }
    fn keep_looking(
        mut self,
        tell: Option<impl FnOnce(Wake) -> std::io::Result<Follow>>,
    ) -> std::io::Result<Watcher>
    where
        S: Send + 'static,
        S::Value: Send + Sync + 'static,
    {
        let shared = Arc::new((Mutex::new(Asked::default()), Condvar::new()));
        let follow = tell.and_then(|tell| {
            // Not kept alive by those who may call it.
            let asked = Arc::downgrade(&shared);
            let wake = Wake(Arc::new(move || {
                if let Some(shared) = asked.upgrade() {
                    let (asked, wake) = &*shared;
                    asked.lock().unwrap_or_else(PoisonError::into_inner).told = true;
                    wake.notify_all();
                }
            }));
            // Without it there is still the clock.
            let follow = tell(wake.clone()).ok()?;
            self.source.tell_of_rules(wake).then_some(follow)
        });
        let mut following = Following {
            follow,
            paths: WatchSet::default(),
            again: None,
        };
        let asked = shared.clone();
        switchy_thread::thread::Builder::new()
            .name("config-watch".into())
            .spawn(move || {
                let (asked, wake) = &*asked;
                let mut guard = asked.lock().unwrap_or_else(PoisonError::into_inner);
                while !guard.stop {
                    let (reads, done) = (guard.reads, guard.done);
                    let told = std::mem::take(&mut guard.told);
                    drop(guard);
                    let wait = self.turn(&mut following, told, reads != done);
                    // Somebody may write all the time, so the next look at what is gathered comes
                    // by the clock.
                    let listens =
                        self.told && self.gathering.as_ref().is_none_or(|now| now.emptied);
                    guard = asked.lock().unwrap_or_else(PoisonError::into_inner);
                    guard.done = reads;
                    wake.notify_all();
                    (guard, _) = wake
                        .wait_timeout_while(guard, wait, |asked| {
                            !asked.stop && asked.reads == asked.done && !(listens && asked.told)
                        })
                        .unwrap_or_else(PoisonError::into_inner);
                }
            })?;
        Ok(Watcher { shared })
    }
    /// Look once, first reading if asked to, and tell how long to wait. Whatever changes the
    /// paths after they are followed is told, so the look comes after that.
    fn turn(&mut self, following: &mut Following, mut told: bool, reads: bool) -> Duration {
        if reads {
            self.read(true, true);
        }
        loop {
            let now = switchy_time::instant_now();
            if let Some(follow) = &mut following.follow
                && (told
                    || following.again.is_none_or(|again| now >= again)
                    || !following.paths.has_paths_of(&self.seen))
            {
                self.told = follow(&self.seen);
                following.paths = self.seen.clone();
                following.again = Some(now + self.timing.untold);
                told = false;
            }
            let next = self.look(now);
            if following.follow.is_some() && !following.paths.has_paths_of(&self.seen) {
                continue;
            }
            return match next {
                Next::After(wait) if self.told => wait.min(self.timing.untold),
                Next::After(wait) => wait.min(self.timing.interval),
                Next::Rest if self.told => self.timing.untold,
                Next::Rest => self.timing.interval,
            };
        }
    }
}
/// What the system is to tell of.
struct Following {
    follow: Option<Follow>,
    paths: WatchSet,
    /// When to follow the same paths once more, in case that hears of more by then.
    again: Option<Instant>,
}
/// Keeps a [`Reloader`] polling. Dropping it ends that; the [`Live`] then stays as it is.
pub struct Watcher {
    shared: Arc<(Mutex<Asked>, Condvar)>,
}
#[derive(Default)]
struct Asked {
    stop: bool,
    /// Something may have changed since the last look began.
    told: bool,
    /// How many readings were asked for, and how many of these are done.
    reads: u64,
    done: u64,
}
impl Watcher {
    /// Read the files now and wait for that, at most for `limit`: whoever calls this just changed
    /// them, and finds in the [`Live`] what came of it. False when it took longer.
    #[must_use]
    pub fn read_now(&self, limit: Duration) -> bool {
        let (asked, wake) = &*self.shared;
        let mut guard = asked.lock().unwrap_or_else(PoisonError::into_inner);
        guard.reads += 1;
        let mine = guard.reads;
        wake.notify_all();
        let (guard, _) = wake
            .wait_timeout_while(guard, limit, |asked| asked.done < mine)
            .unwrap_or_else(PoisonError::into_inner);
        guard.done >= mine
    }
}
impl std::fmt::Debug for Watcher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Watcher")
    }
}
impl Drop for Watcher {
    fn drop(&mut self) {
        let (asked, wake) = &*self.shared;
        asked.lock().unwrap_or_else(PoisonError::into_inner).stop = true;
        wake.notify_all();
    }
}
