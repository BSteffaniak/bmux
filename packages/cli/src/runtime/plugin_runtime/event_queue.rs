//! Delivering the host's events to plugins.
//!
//! Every plugin instance has a queue of its own: it gets its events in order,
//! one at a time, and one that is slow, hangs or fails concerns no other and
//! not the host. A plugin that falls too far behind misses its oldest events and is
//! told so.
use super::{RuntimeCommandState, current_command_state, dispatch_plugin_callback};
use bmux_error::Result;
use bmux_plugin_sdk::PluginEvent;
use std::collections::{BTreeMap, VecDeque};
use std::time::Duration;
use switchy_async::sync::{oneshot, watch};
use switchy_log::{debug, warn};
use switchy_thread::sync::{Arc, Mutex, MutexGuard, PoisonError};
use switchy_time::Instant;

/// How many events wait for a busy plugin.
const CAPACITY: usize = 256;

/// How long events are kept for a plugin that is being changed. After that it is
/// only told that it missed some, should it still start.
const HOLDING: Duration = Duration::from_secs(60);

/// How long a starting host waits for a plugin to handle an event about it.
/// The plugin still handles it afterwards.
pub(in crate::runtime) const STARTING_WAIT: Duration = Duration::from_secs(5);
/// The same for a stopping host or plugin, which goes away afterwards.
const STOPPING_WAIT: Duration = Duration::from_secs(5);
/// How long a stop waits for the plugins to have heard of the signal that asks
/// for it.
pub(super) const STOP_ANNOUNCEMENT_LIMIT: Duration = Duration::from_secs(2);
/// How long the events of a stop that a signal asked for may take in all, before
/// the plugins' teardown.
pub(in crate::runtime) const STOP_EVENTS_LIMIT: Duration =
    STOP_ANNOUNCEMENT_LIMIT.saturating_add(STOPPING_WAIT);

/// What events are delivered to.
pub(in crate::runtime) trait EventTarget: Clone + Send + Sync + 'static {
    fn plugin_id(&self) -> &str;
    fn receives(&self, event: &PluginEvent) -> bool;
    /// Handle one event, blocking until it is done.
    fn handle(&self, event: &PluginEvent) -> Result<()>;
    fn queue(&self) -> &EventQueue;
}

/// The events that wait for one plugin instance.
#[derive(Default)]
pub(in crate::runtime) struct EventQueue(Mutex<Queue>);

#[derive(Default)]
struct Queue {
    waiting: VecDeque<Queued>,
    /// The events dropped since the plugin was last told of any.
    missed: Option<Missed>,
    /// Whether a task delivers what waits.
    delivering: bool,
    /// Since when the plugin works on an event.
    working: Option<Instant>,
    closed: bool,
}

struct Missed {
    count: u64,
    /// As of the last one dropped.
    state: Arc<Option<RuntimeCommandState>>,
}

struct Queued {
    event: Arc<PluginEvent>,
    /// What the sender's commands resolve against, and so the plugin's.
    state: Arc<Option<RuntimeCommandState>>,
    /// Who waits for the plugin to begin with it.
    begun: Option<oneshot::Sender<()>>,
    /// Who waits for it to be handled. Such an event is never dropped.
    handled: Option<oneshot::Sender<std::result::Result<(), String>>>,
}

/// The events for plugins that are being started, replaced or restored, by
/// plugin id: from the moment the running instance takes no more until the next
/// one handled that it starts.
#[derive(Clone, Default)]
pub(in crate::runtime) struct HeldEvents(Arc<Mutex<BTreeMap<String, Holding>>>);

struct Holding {
    since: Instant,
    queue: Queue,
}

impl Holding {
    fn add(&mut self, event: &Arc<PluginEvent>, state: &Arc<Option<RuntimeCommandState>>) {
        if self.since.elapsed() > HOLDING {
            let late = self.queue.waiting.len();
            self.queue.waiting.clear();
            self.queue.miss(late as u64 + 1, Arc::clone(state));
            return;
        }
        if self.queue.waiting.len() >= CAPACITY
            && let Some(oldest) = self.queue.waiting.pop_front()
        {
            self.queue.miss(1, oldest.state);
        }
        self.queue.waiting.push_back(Queued {
            event: Arc::clone(event),
            state: Arc::clone(state),
            begun: None,
            handled: None,
        });
    }
}

impl Holding {
    /// Put events that are older before those held, and the oldest away if that
    /// is too many.
    fn put_before(&mut self, older: VecDeque<Queued>, missed: Option<Missed>) {
        if let Some(missed) = missed {
            self.queue.miss(missed.count, missed.state);
        }
        let mut later = std::mem::replace(&mut self.queue.waiting, older);
        self.queue.waiting.append(&mut later);
        while self.queue.waiting.len() > CAPACITY
            && let Some(oldest) = self.queue.waiting.pop_front()
        {
            self.queue.miss(1, oldest.state);
        }
    }
}

impl HeldEvents {
    /// Change what is held for each plugin that is being changed, and name them.
    fn each(&self, change: impl FnMut(&mut Holding)) -> Vec<String> {
        let mut held = self.lock();
        held.values_mut().for_each(change);
        held.keys().cloned().collect()
    }

    fn lock(&self) -> MutexGuard<'_, BTreeMap<String, Holding>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Hold the events for `plugin_id` until what this returns is dropped.
    pub fn hold(&self, plugin_id: &str) -> Hold {
        let holding = Holding {
            since: Instant::now(),
            queue: Queue::default(),
        };
        self.lock().insert(plugin_id.to_owned(), holding);
        Hold {
            held: self.clone(),
            plugin_id: plugin_id.to_owned(),
        }
    }
}

/// While this exists, no event reaches the plugin it was made for, except those
/// that somebody waits for.
pub(in crate::runtime) struct Hold {
    held: HeldEvents,
    plugin_id: String,
}

impl Hold {
    /// Put what `plugin`, which stops, did not begin with before what is held.
    pub fn take_over<T: EventTarget>(&self, plugin: &T) {
        let (waiting, missed) = {
            let mut queue = plugin.queue().lock();
            let (left, awaited) = std::mem::take(&mut queue.waiting)
                .into_iter()
                .partition(|queued| queued.handled.is_none());
            queue.waiting = awaited;
            let left: VecDeque<Queued> = left;
            (left, queue.missed.take())
        };
        if let Some(holding) = self.held.lock().get_mut(&self.plugin_id) {
            holding.put_before(waiting, missed);
        }
    }

    /// Give `plugin`, which now runs, what it receives of the held events.
    pub fn release<T: EventTarget>(self, plugin: &T) {
        let Some(Holding { queue: held, .. }) = self.held.lock().remove(&self.plugin_id) else {
            return;
        };
        if let Some(missed) = held.missed
            && plugin.receives(&PluginEvent::events_missed(missed.count))
        {
            miss(plugin, missed.count, &missed.state);
        }
        for queued in held.waiting {
            if plugin.receives(&queued.event) {
                enqueue(plugin, queued);
            }
        }
    }
}

impl Drop for Hold {
    fn drop(&mut self) {
        // Released, or no instance runs that could take them.
        self.held.lock().remove(&self.plugin_id);
    }
}

/// A plugin that did not handle an event.
#[derive(Debug, PartialEq, Eq)]
pub(in crate::runtime) struct EventFailure {
    pub plugin_id: String,
    pub reason: String,
}

/// How long a plugin that is asked something may work.
#[derive(Clone, Copy)]
pub(super) struct AskLimits {
    /// On each event before the one it is asked with.
    pub earlier: Duration,
    /// On that one.
    pub asked: Duration,
}

/// The event that a plugin worked on for too long; it may never answer.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Stuck {
    /// One before the one it was asked with.
    Earlier,
    /// The one it was asked with.
    Asked,
}

impl Queue {
    fn miss(&mut self, count: u64, state: Arc<Option<RuntimeCommandState>>) {
        let before = self.missed.take().map_or(0, |missed| missed.count);
        self.missed = Some(Missed {
            count: before.saturating_add(count),
            state,
        });
    }
}

impl EventQueue {
    fn lock(&self) -> MutexGuard<'_, Queue> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Take no more events and forget those that wait.
    pub fn close(&self) {
        let mut queue = self.lock();
        queue.closed = true;
        queue.waiting.clear();
        queue.missed = None;
    }

    /// For how long the plugin has worked on one event.
    fn working_for(&self) -> Option<Duration> {
        self.lock().working.map(switchy_time::Instant::elapsed)
    }

    /// The next event, which is that some were missed when that is so. Without
    /// one, the delivery ends.
    fn next(&self) -> Option<Queued> {
        let mut queue = self.lock();
        // What the plugin reads when it hears of this is newer than everything
        // dropped so far, wherever that was in the queue.
        let missed = queue.missed.take().map(|missed| Queued {
            event: Arc::new(PluginEvent::events_missed(missed.count)),
            state: missed.state,
            begun: None,
            handled: None,
        });
        let next = missed.or_else(|| queue.waiting.pop_front());
        queue.delivering = next.is_some();
        drop(queue);
        next
    }
}

/// Queue `event` for every plugin that receives it, without waiting. Those in
/// `held` get it when they are released.
pub(in crate::runtime) fn queue_event<T: EventTarget>(
    plugins: &[T],
    held: &HeldEvents,
    event: PluginEvent,
) {
    let event = Arc::new(event);
    let state = Arc::new(current_command_state());
    let changing = held.each(|holding| holding.add(&event, &state));
    let runs = |plugin: &&T| !changing.iter().any(|id| id == plugin.plugin_id());
    for plugin in plugins
        .iter()
        .filter(runs)
        .filter(|plugin| plugin.receives(&event))
    {
        enqueue(
            plugin,
            Queued {
                event: Arc::clone(&event),
                state: Arc::clone(&state),
                begun: None,
                handled: None,
            },
        );
    }
}

/// Whether a plugin receives `event`, or one may that is being changed.
pub(in crate::runtime) fn is_received<T: EventTarget>(
    plugins: &[T],
    held: &HeldEvents,
    event: &PluginEvent,
) -> bool {
    plugins.iter().any(|plugin| plugin.receives(event)) || !held.lock().is_empty()
}

/// Tell every plugin that handles events that up to `count` were lost before
/// they reached the queues.
pub(in crate::runtime) fn queue_missed<T: EventTarget>(
    plugins: &[T],
    held: &HeldEvents,
    count: u64,
) {
    let state = Arc::new(current_command_state());
    let told = PluginEvent::events_missed(count);
    let changing = held.each(|holding| holding.queue.miss(count, Arc::clone(&state)));
    let runs = |plugin: &&T| !changing.iter().any(|id| id == plugin.plugin_id());
    for plugin in plugins
        .iter()
        .filter(runs)
        .filter(|plugin| plugin.receives(&told))
    {
        miss(plugin, count, &state);
    }
}

fn miss<T: EventTarget>(plugin: &T, count: u64, state: &Arc<Option<RuntimeCommandState>>) {
    let mut queue = plugin.queue().lock();
    if !queue.closed {
        queue.miss(count, Arc::clone(state));
        start_delivery(plugin, queue);
    }
}

/// Queue `event` for every plugin that receives it and wait, for at most
/// `limit`, until they handled it. What went wrong is logged and returned; it
/// is a problem of the plugins it names.
pub(in crate::runtime) async fn dispatch_event<T: EventTarget>(
    plugins: &[T],
    event: PluginEvent,
    limit: Duration,
) -> Vec<EventFailure> {
    let event = Arc::new(event);
    let state = Arc::new(current_command_state());
    let handling: Vec<_> = plugins
        .iter()
        .filter(|plugin| plugin.receives(&event))
        .map(|plugin| {
            let (sender, handled) = oneshot::channel();
            enqueue(
                plugin,
                Queued {
                    event: Arc::clone(&event),
                    state: Arc::clone(&state),
                    begun: None,
                    handled: Some(sender),
                },
            );
            async move {
                let reason = match switchy_async::time::timeout(limit, handled).await {
                    Ok(Ok(Ok(()))) => return None,
                    Ok(Ok(Err(reason))) => reason,
                    Ok(Err(_)) => "it takes no more events".to_string(),
                    Err(_) => format!("it did not handle it within {}s", limit.as_secs()),
                };
                Some(EventFailure {
                    plugin_id: plugin.plugin_id().to_string(),
                    reason,
                })
            }
        })
        .collect();
    let failures: Vec<EventFailure> = switchy_async::future::join_all(handling)
        .await
        .into_iter()
        .flatten()
        .collect();
    for failure in &failures {
        log_failure(&failure.plugin_id, &event, &failure.reason);
    }
    failures
}

/// Queue `event` for `plugin`, also when it does not subscribe to it, and wait
/// for its answer. Until a worker is free for it no time counts, since that says
/// nothing about the plugin.
///
/// # Errors
/// The plugin works on one event for longer than `limits` allow.
pub(super) async fn ask_plugin<T: EventTarget>(
    plugin: &T,
    event: PluginEvent,
    limits: AskLimits,
) -> std::result::Result<std::result::Result<(), String>, Stuck> {
    let (begun, mut working) = oneshot::channel();
    let (sender, handled) = oneshot::channel();
    enqueue(
        plugin,
        Queued {
            event: Arc::new(event),
            state: Arc::new(current_command_state()),
            begun: Some(begun),
            handled: Some(sender),
        },
    );
    loop {
        let worked = plugin.queue().working_for().unwrap_or_default();
        let left = limits.earlier.checked_sub(worked).ok_or(Stuck::Earlier)?;
        // It also ends when the event is dropped; then there is no answer either.
        if switchy_async::time::timeout(left, &mut working)
            .await
            .is_ok()
        {
            break;
        }
    }
    switchy_async::time::timeout(limits.asked, handled)
        .await
        .map_or(Err(Stuck::Asked), |answer| {
            Ok(answer.unwrap_or_else(|_| Err("it takes no more events".to_string())))
        })
}

/// [`ask_plugin`], but `None` when `stopping` turns true first: a host that
/// stops needs no answer, and the plugin may be a while.
pub(super) async fn ask_plugin_until<T: EventTarget>(
    mut stopping: watch::Receiver<bool>,
    plugin: &T,
    event: PluginEvent,
    limits: AskLimits,
) -> Option<std::result::Result<std::result::Result<(), String>, Stuck>> {
    let stopped = async { while !*stopping.borrow() && stopping.changed().await.is_ok() {} };
    switchy_async::select! {
        answer = ask_plugin(plugin, event, limits) => Some(answer),
        () = stopped => None,
    }
}

/// Tell `plugins` they stop, wait for them to handle it, and deliver nothing
/// after it.
pub(in crate::runtime) async fn dispatch_stopping_event<T: EventTarget>(plugins: &[T]) {
    dispatch_event(
        plugins,
        super::plugin_system_event("server_stopping"),
        STOPPING_WAIT,
    )
    .await;
    for plugin in plugins {
        plugin.queue().close();
    }
}

fn enqueue<T: EventTarget>(plugin: &T, queued: Queued) {
    let mut queue = plugin.queue().lock();
    if queue.closed {
        return;
    }
    if queue.waiting.len() >= CAPACITY
        && let Some(oldest) = queue
            .waiting
            .iter()
            .position(|waiting| waiting.handled.is_none())
    {
        let first = queue.missed.is_none();
        if let Some(dropped) = queue.waiting.remove(oldest) {
            queue.miss(1, dropped.state);
        }
        if first {
            warn!(
                plugin_id = plugin.plugin_id(),
                waiting = CAPACITY,
                "plugin is too slow for its events; it misses the oldest"
            );
        }
    }
    queue.waiting.push_back(queued);
    start_delivery(plugin, queue);
}

/// Deliver what is in `queue`, that of `plugin`, unless a task already does.
fn start_delivery<T: EventTarget>(plugin: &T, mut queue: MutexGuard<'_, Queue>) {
    let start = !std::mem::replace(&mut queue.delivering, true);
    drop(queue);
    if start {
        switchy_async::task::spawn(deliver(plugin.clone()));
    }
}

/// Deliver what waits for `plugin`, until nothing does.
async fn deliver<T: EventTarget>(plugin: T) {
    while let Some(Queued {
        event,
        state,
        begun,
        handled,
    }) = plugin.queue().next()
    {
        if let Some(missed) = event.missed_events() {
            warn!(
                plugin_id = plugin.plugin_id(),
                missed, "plugin missed events"
            );
        }
        debug!(
            plugin_id = plugin.plugin_id(),
            event_kind = event.kind.as_str(),
            "plugin event dispatch started"
        );
        let started = Instant::now();
        // The plugin may wait for services that this runtime's tasks answer.
        let (target, handling) = (plugin.clone(), Arc::clone(&event));
        let result = dispatch_plugin_callback(state, move || {
            target.queue().lock().working = Some(Instant::now());
            if let Some(begun) = begun {
                let _ = begun.send(());
            }
            target.handle(&handling)
        })
        .await
        .and_then(std::convert::identity)
        .map_err(|error| format!("{error:#}"));
        plugin.queue().lock().working = None;
        debug!(
            plugin_id = plugin.plugin_id(),
            event_kind = event.kind.as_str(),
            elapsed_ms = started.elapsed().as_millis(),
            "plugin event dispatch completed"
        );
        let unseen = match handled {
            Some(handled) => handled.send(result).err(),
            None => Some(result),
        };
        if let Some(Err(reason)) = unseen {
            log_failure(plugin.plugin_id(), &event, &reason);
        }
    }
}

fn log_failure(plugin_id: &str, event: &PluginEvent, reason: &str) {
    warn!(
        plugin_id,
        event_kind = event.kind.as_str(),
        error = reason,
        "plugin did not handle an event"
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use switchy_thread::sync::mpsc;

    /// A plugin that notes the events it gets and does what a test says.
    #[derive(Clone)]
    struct Fake {
        id: &'static str,
        queue: Arc<EventQueue>,
        got: Arc<Mutex<Vec<String>>>,
        /// Handles the event with this name by failing, or by waiting for the
        /// test to let it go on.
        fails: Option<&'static str>,
        hangs: Option<(&'static str, Arc<Mutex<mpsc::Receiver<()>>>)>,
        /// Holds its first event until the test lets it go on.
        holds: Option<Arc<Mutex<mpsc::Receiver<()>>>>,
    }

    impl Fake {
        fn new(id: &'static str) -> Self {
            Self {
                id,
                queue: Arc::default(),
                got: Arc::default(),
                fails: None,
                hangs: None,
                holds: None,
            }
        }

        fn failing(id: &'static str, event: &'static str) -> Self {
            Self {
                fails: Some(event),
                ..Self::new(id)
            }
        }

        /// It goes on when the returned sender is used or dropped.
        fn hanging(id: &'static str, event: &'static str) -> (Self, mpsc::Sender<()>) {
            let (release, held) = mpsc::channel();
            let fake = Self {
                hangs: Some((event, Arc::new(Mutex::new(held)))),
                ..Self::new(id)
            };
            (fake, release)
        }

        fn got(&self) -> Vec<String> {
            self.got.lock().unwrap().clone()
        }

        async fn until_got(&self, last: &str) {
            bmux_test_support::wait::until_async(
                last,
                || self.got().last().is_some_and(|got| got == last),
                || switchy_async::time::sleep(bmux_test_support::wait::POLL_INTERVAL),
            )
            .await;
        }
    }

    impl EventTarget for Fake {
        fn plugin_id(&self) -> &str {
            self.id
        }

        fn receives(&self, event: &PluginEvent) -> bool {
            event.kind.as_str() != "for-others"
        }

        fn handle(&self, event: &PluginEvent) -> Result<()> {
            let missed = event.missed_events().map(|count| format!("missed {count}"));
            let name = missed.as_deref().unwrap_or_else(|| event.kind.as_str());
            let begun = {
                let mut got = self.got.lock().unwrap();
                got.push(name.to_string());
                got.len()
            };
            if begun == 1
                && let Some(held) = &self.holds
            {
                let _ = held.lock().unwrap().recv();
            }
            if let Some((hangs, held)) = &self.hangs
                && *hangs == name
            {
                let _ = held.lock().unwrap().recv();
            }
            bmux_error::ensure!(self.fails != Some(name), "no good");
            Ok(())
        }

        fn queue(&self) -> &EventQueue {
            &self.queue
        }
    }

    fn event(name: impl Into<String>) -> PluginEvent {
        PluginEvent {
            kind: bmux_plugin_sdk::PluginEventKind::from_owned(name.into()),
            payload: serde_json::Value::Null,
        }
    }

    /// No plugin is being changed.
    fn held() -> HeldEvents {
        HeldEvents::default()
    }

    const LONG: Duration = bmux_test_support::wait::HANG_GUARD;

    #[switchy_async::test]
    async fn a_failing_first_plugin_does_not_keep_an_event_from_the_others() {
        let plugins = [Fake::failing("first", "starting"), Fake::new("second")];
        let failures = dispatch_event(&plugins, event("starting"), LONG).await;
        assert_eq!(
            failures,
            [EventFailure {
                plugin_id: "first".to_string(),
                reason: "no good".to_string(),
            }]
        );
        assert_eq!(plugins[1].got(), ["starting"]);
        // It gets the next event all the same.
        assert_eq!(dispatch_event(&plugins, event("started"), LONG).await, []);
        assert_eq!(plugins[0].got(), ["starting", "started"]);
    }

    #[switchy_async::test]
    async fn a_plugin_that_hangs_at_startup_holds_up_nobody() {
        let (hanging, release) = Fake::hanging("hanging", "starting");
        let plugins = [hanging, Fake::new("healthy")];
        let limit = Duration::from_millis(50);
        let failures = dispatch_event(&plugins, event("starting"), limit).await;
        assert_eq!(failures.len(), 1);
        assert_eq!(failures[0].plugin_id, "hanging");

        queue_event(&plugins, &held(), event("created"));
        queue_event(&plugins, &held(), event("for-others"));
        queue_event(&plugins, &held(), event("closed"));
        plugins[1].until_got("closed").await;
        assert_eq!(plugins[1].got(), ["starting", "created", "closed"]);
        assert_eq!(plugins[0].got(), ["starting"]);

        // What it did not get waited for it, in order.
        release.send(()).unwrap();
        plugins[0].until_got("closed").await;
        assert_eq!(plugins[0].got(), ["starting", "created", "closed"]);
    }

    /// While all workers are busy a plugin was not asked yet, so it is not late either.
    #[test]
    fn the_time_to_answer_counts_only_while_the_plugin_works() {
        let runtime = switchy_async::runtime::Builder::new_multi_thread()
            .max_blocking_threads(1)
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let limit = Duration::from_millis(200);
            let limits = AskLimits {
                earlier: limit,
                asked: limit,
            };
            let (free, busy) = mpsc::channel::<()>();
            let worker = switchy_async::task::spawn_blocking(move || busy.recv());
            let plugin = Fake::failing("asked", "for-others");
            let asked = plugin.clone();
            let answer = switchy_async::task::spawn(async move {
                ask_plugin(&asked, event("for-others"), limits).await
            });
            switchy_async::time::sleep(3 * limit).await;
            assert!(!answer.is_finished());
            free.send(()).unwrap();
            worker.await.unwrap().unwrap();
            assert_eq!(answer.await.unwrap(), Ok(Err("no good".to_string())));

            // It hangs with this event or with one before it.
            for (waits, stuck) in [("settings", Stuck::Asked), ("earlier", Stuck::Earlier)] {
                let (plugin, release) = Fake::hanging("hanging", waits);
                queue_event(std::slice::from_ref(&plugin), &held(), event("earlier"));
                let answer = ask_plugin(&plugin, event("settings"), limits).await;
                assert_eq!(answer, Err(stuck));
                drop(release);
            }
        });
    }

    #[switchy_async::test]
    async fn earlier_work_does_not_count_as_the_time_to_answer() {
        let limits = AskLimits {
            earlier: LONG,
            asked: Duration::from_secs(1),
        };
        let (plugin, release) = Fake::hanging("busy", "earlier");
        queue_event(std::slice::from_ref(&plugin), &held(), event("earlier"));
        plugin.until_got("earlier").await;
        let answer = ask_plugin(&plugin, event("settings"), limits);
        let earlier = async {
            switchy_async::time::sleep(2 * limits.asked).await;
            assert_eq!(plugin.got(), ["earlier"]);
            release.send(()).unwrap();
        };
        let (answer, ()) = switchy_async::join!(answer, earlier);
        assert_eq!(answer, Ok(Ok(())));
        assert_eq!(plugin.got(), ["earlier", "settings"]);

        // A long limit for earlier work gives the event itself no more time.
        let (plugin, release) = Fake::hanging("hanging", "settings");
        queue_event(std::slice::from_ref(&plugin), &held(), event("earlier"));
        let started = Instant::now();
        let answer = ask_plugin(&plugin, event("settings"), limits).await;
        assert_eq!(answer, Err(Stuck::Asked));
        assert!(started.elapsed() < LONG);
        drop(release);
    }

    #[switchy_async::test]
    async fn a_stopping_host_does_not_wait_for_a_busy_plugin() {
        let limits = AskLimits {
            earlier: LONG,
            asked: LONG,
        };
        for hangs in ["earlier", "settings"] {
            let (plugin, release) = Fake::hanging("busy", hangs);
            queue_event(std::slice::from_ref(&plugin), &held(), event("earlier"));
            let (stop, stopping) = watch::channel(false);
            let started = Instant::now();
            let answer = ask_plugin_until(stopping, &plugin, event("settings"), limits);
            let stops = async {
                plugin.until_got(hangs).await;
                stop.send(true).unwrap();
            };
            let (answer, ()) = switchy_async::join!(answer, stops);
            assert_eq!(answer, None);
            assert!(started.elapsed() < LONG);

            // It is not given up: it still hears of what comes, the stop too.
            release.send(()).unwrap();
            queue_event(std::slice::from_ref(&plugin), &held(), event("later"));
            plugin.until_got("later").await;
            assert_eq!(plugin.got(), ["earlier", "settings", "later"]);
        }
    }

    #[switchy_async::test]
    async fn each_plugin_gets_its_events_in_order() {
        let plugins = [Fake::failing("first", "7"), Fake::new("second")];
        let names: Vec<String> = (0..100).map(|number| number.to_string()).collect();
        for name in &names {
            queue_event(&plugins, &held(), event(name));
        }
        for plugin in &plugins {
            plugin.until_got("99").await;
            assert_eq!(plugin.got(), names);
        }
    }

    #[switchy_async::test]
    async fn a_full_queue_loses_its_oldest_events_only() {
        let (plugin, release) = Fake::hanging("slow", "first");
        let plugins = [plugin];
        queue_event(&plugins, &held(), event("first"));
        plugins[0].until_got("first").await;
        // Somebody waits for this one, so it stays.
        let awaited = dispatch_event(&plugins, event("awaited"), LONG);
        let rest = async {
            for number in 0..CAPACITY + 10 {
                queue_event(&plugins, &held(), event(number.to_string()));
            }
            assert_eq!(plugins[0].queue.lock().waiting.len(), CAPACITY);
            release.send(()).unwrap();
        };
        let (failures, ()) = switchy_async::join!(awaited, rest);
        assert_eq!(failures, []);
        let last = (CAPACITY + 9).to_string();
        plugins[0].until_got(&last).await;
        // It is told once, with how many.
        let mut expected = vec![
            "first".to_string(),
            "missed 11".to_string(),
            "awaited".to_string(),
        ];
        expected.extend((11..CAPACITY + 10).map(|number| number.to_string()));
        assert_eq!(plugins[0].got(), expected);
    }

    /// Events lost while it handles the news of earlier ones are news again.
    #[switchy_async::test]
    async fn a_plugin_that_goes_on_missing_events_is_told_again() {
        let (plugin, release) = Fake::hanging("slow", "missed 1");
        let (first, hold) = mpsc::channel();
        let plugin = Fake {
            holds: Some(Arc::new(Mutex::new(hold))),
            ..plugin
        };
        let plugins = [plugin];
        queue_event(&plugins, &held(), event("first"));
        plugins[0].until_got("first").await;
        for number in 0..=CAPACITY {
            queue_event(&plugins, &held(), event(number.to_string()));
        }
        first.send(()).unwrap();
        plugins[0].until_got("missed 1").await;
        for number in 1..=2 {
            queue_event(&plugins, &held(), event((CAPACITY + number).to_string()));
        }
        release.send(()).unwrap();
        plugins[0].until_got(&(CAPACITY + 2).to_string()).await;
        let mut expected = ["first", "missed 1", "missed 2"].map(String::from).to_vec();
        expected.extend((3..=CAPACITY + 2).map(|number| number.to_string()));
        assert_eq!(plugins[0].got(), expected);
    }

    #[switchy_async::test]
    async fn events_lost_before_the_queues_are_news_to_an_idle_plugin_too() {
        let plugins = [Fake::new("idle")];
        queue_missed(&plugins, &held(), 5);
        plugins[0].until_got("missed 5").await;
        queue_event(&plugins, &held(), event("later"));
        plugins[0].until_got("later").await;
        assert_eq!(plugins[0].got(), ["missed 5", "later"]);
    }

    #[switchy_async::test]
    async fn a_replaced_plugins_events_wait_for_the_next_one() {
        let held = HeldEvents::default();
        let (old, release) = Fake::hanging("changed", "begun");
        let plugins = [old, Fake::new("other")];
        for name in ["begun", "left"] {
            queue_event(&plugins, &held, event(name));
        }
        plugins[0].until_got("begun").await;

        let hold = held.hold("changed");
        hold.take_over(&plugins[0]);
        queue_event(&plugins, &held, event("while-changing"));
        queue_event(&plugins, &held, event("for-others"));
        plugins[1].until_got("while-changing").await;
        release.send(()).unwrap();
        dispatch_stopping_event(&plugins[..1]).await;
        assert_eq!(plugins[0].got(), ["begun", "bmux.core/server_stopping"]);

        // It is there already, but gets nothing until it handled its start.
        let next = [Fake::new("changed")];
        queue_event(&next, &held, event("early"));
        assert_eq!(dispatch_event(&next, event("starting"), LONG).await, []);
        hold.release(&next[0]);
        queue_event(&next, &held, event("later"));
        next[0].until_got("later").await;
        assert_eq!(
            next[0].got(),
            ["starting", "left", "while-changing", "early", "later"]
        );
    }

    #[switchy_async::test]
    async fn what_no_longer_fits_or_waits_too_long_is_missed() {
        let held = HeldEvents::default();
        let none: [Fake; 0] = [];
        let hold = held.hold("changed");
        for number in 0..CAPACITY + 2 {
            queue_event(&none, &held, event(number.to_string()));
        }
        let next = Fake::new("changed");
        hold.release(&next);
        next.until_got(&(CAPACITY + 1).to_string()).await;
        assert_eq!(next.got()[..2], ["missed 2", "2"]);

        // A change that hangs keeps nothing but the number.
        let hold = held.hold("changed");
        queue_event(&none, &held, event("early"));
        if let Some(holding) = held.lock().get_mut("changed") {
            holding.since = Instant::now()
                .checked_sub(2 * HOLDING)
                .expect("a clock that began long ago");
        }
        queue_event(&none, &held, event("late"));
        assert!(held.lock()["changed"].queue.waiting.is_empty());
        let next = Fake::new("changed");
        hold.release(&next);
        next.until_got("missed 2").await;
    }

    #[switchy_async::test]
    async fn nothing_is_kept_for_a_plugin_that_did_not_start() {
        let held = HeldEvents::default();
        drop(held.hold("changed"));
        assert!(held.lock().is_empty());
    }

    #[switchy_async::test]
    async fn nothing_follows_the_stopping_event() {
        let plugins = [Fake::new("stopping")];
        dispatch_stopping_event(&plugins).await;
        queue_missed(&plugins, &held(), 1);
        queue_event(&plugins, &held(), event("late"));
        let failures = dispatch_event(&plugins, event("later"), LONG).await;
        assert_eq!(failures[0].reason, "it takes no more events");
        assert_eq!(plugins[0].got(), ["bmux.core/server_stopping"]);
    }
}
