#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]
#![doc = include_str!("../README.md")]

use std::fmt::Display;
use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use futures_util::{FutureExt as _, Stream, StreamExt as _, stream};
use switchy_async::sync::{mpsc, watch};
use switchy_async::time::{Instant, sleep, sleep_until};

/// A stream of changes. One made from an [`Attention`] ends when that is
/// dropped.
pub type Feed<T> = Pin<Box<dyn Stream<Item = T> + Send>>;

/// What a server volunteers about something.
pub type Pushes = Feed<Push>;

/// How often a feed that is pushed looks anyway: a push can be missed.
pub const DOUBT: Duration = Duration::from_secs(60);
/// How long pushes are collected before looking, as they often come together.
pub const TOGETHER: Duration = Duration::from_millis(300);
/// The longest wait before trying a dropped connection again.
pub const RECONNECT: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Copy)]
struct Wanted {
    looking: bool,
    within: Duration,
    checks: u64,
}

/// How much a consumer cares about a feed right now.
#[derive(Debug)]
pub struct Attention(watch::Sender<Wanted>);

impl Attention {
    /// Someone is looking, and wants to know of changes `within` this long.
    #[must_use]
    pub fn new(within: Duration) -> Self {
        Self(watch::Sender::new(Wanted {
            looking: true,
            within,
            checks: 0,
        }))
    }

    /// Whether anyone is looking. While nobody is, a feed may stay quiet; it
    /// catches up when someone looks again.
    pub fn set_looking(&self, looking: bool) {
        self.0
            .send_if_modified(|w| std::mem::replace(&mut w.looking, looking) != looking);
    }

    /// How soon changes should be known.
    pub fn set_within(&self, within: Duration) {
        self.0
            .send_if_modified(|w| std::mem::replace(&mut w.within, within) != within);
    }

    /// Check now. The feed answers even if nothing changed.
    pub fn check(&self) {
        self.0.send_modify(|w| w.checks += 1);
    }

    /// Whether anyone is looking, as last set.
    #[must_use]
    pub fn is_looking(&self) -> bool {
        self.0.borrow().looking
    }
}

/// What a push connection says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Push {
    /// It works from now on.
    Open,
    /// Something changed.
    News,
    /// It dropped, or could not be made.
    Lost,
}

/// Why a feed looks for changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Wake {
    /// It was asked to, or has never looked: it owes an answer.
    Asked,
    /// It is time, or something was pushed.
    Due,
}

/// When to look: at once, whenever asked or pushed, and otherwise as often as
/// the consumer wants while it is looking.
pub struct Wakes {
    wanted: watch::Receiver<Wanted>,
    checks: u64,
    pushes: Option<Pushes>,
    /// Whether pushes are arriving, so that looking is only a precaution.
    pushed: bool,
    /// When something was pushed that nobody has looked into yet.
    news: Option<Instant>,
    /// When it last looked (`None`: never).
    looked: Option<Instant>,
}

impl std::fmt::Debug for Wakes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Wakes")
            .field("pushed", &self.pushed)
            .field("looked", &self.looked)
            .finish_non_exhaustive()
    }
}

impl Wakes {
    /// The schedule `attention` and `pushes` ask for.
    #[must_use]
    pub fn new(attention: &Attention, pushes: Option<Pushes>) -> Self {
        let mut wanted = attention.0.subscribe();
        let checks = wanted.borrow_and_update().checks;
        Self {
            wanted,
            checks,
            pushes,
            pushed: false,
            news: None,
            looked: None,
        }
    }

    /// It has just looked: the time until the next look runs from now.
    pub fn looked(&mut self) {
        self.looked = Some(Instant::now());
        self.news = None;
    }

    /// Whether changes arrive some other way for now, so that looking is only
    /// a precaution.
    pub const fn set_pushed(&mut self, pushed: bool) {
        self.pushed = pushed;
    }

    /// Something changed: look soon, together with whatever else does.
    pub fn news(&mut self) {
        self.news.get_or_insert_with(Instant::now);
    }

    /// Wait until it is time to look (then call [`Self::looked`]). `None` once
    /// the consumer is gone. Can be dropped and called again without losing
    /// anything.
    pub async fn next(&mut self) -> Option<Wake> {
        loop {
            let now = *self.wanted.borrow_and_update();
            if std::mem::replace(&mut self.checks, now.checks) != now.checks {
                return Some(Wake::Asked);
            }
            let Some(looked) = self.looked else {
                return Some(Wake::Asked);
            };
            let within = if self.pushed {
                now.within.max(DOUBT)
            } else {
                now.within
            };
            let regular = looked + within;
            let due = self
                .news
                .map_or(regular, |news| regular.min(news + TOGETHER));
            switchy_async::select! {
                changed = self.wanted.changed() => changed.ok()?,
                push = next_push(&mut self.pushes) => self.take(push),
                () = until(now.looking.then_some(due)) => return Some(Wake::Due),
            }
        }
    }

    fn take(&mut self, push: Push) {
        self.pushed = push != Push::Lost;
        // On connecting, something may have been missed before.
        if self.pushed {
            self.news();
        }
    }

    /// The wakes as a stream, for feeds that look between two of them: the
    /// time runs from when the next one is asked for.
    pub fn into_stream(self) -> Feed<Wake> {
        Box::pin(stream::unfold(
            (self, false),
            |(mut wakes, looked)| async move {
                if looked {
                    wakes.looked();
                }
                let wake = wakes.next().await?;
                Some((wake, (wakes, true)))
            },
        ))
    }
}

/// Wait until `time`; forever without one.
async fn until(time: Option<Instant>) {
    match time {
        Some(time) => sleep_until(time).await,
        None => std::future::pending().await,
    }
}

/// The next push; never, without any.
async fn next_push(pushes: &mut Option<Pushes>) -> Push {
    if let Some(feed) = pushes {
        if let Some(push) = feed.next().await {
            return push;
        }
        // A feed of pushes that ends is as good as a lost connection.
        *pushes = None;
        return Push::Lost;
    }
    std::future::pending().await
}

/// A feed of something that is fetched whole: what it is now, then what it
/// becomes. An error is told once, until it changes or goes away.
pub fn snapshots<T, E, F>(
    attention: &Attention,
    pushes: Option<Pushes>,
    mut fetch: impl FnMut() -> F + Send + 'static,
) -> Feed<Result<T, E>>
where
    T: Clone + PartialEq + Send + 'static,
    E: Display + Send + 'static,
    F: Future<Output = Result<T, E>> + Send + 'static,
{
    let mut last: Option<Result<T, String>> = None;
    let looks = Wakes::new(attention, pushes)
        .into_stream()
        .then(move |wake| fetch().map(move |found| (wake, found)));
    Box::pin(looks.filter_map(move |(wake, found)| {
        let new = match &found {
            Ok(value) => Ok(value.clone()),
            Err(error) => Err(error.to_string()),
        };
        let news = wake == Wake::Asked || last.as_ref() != Some(&new);
        last = Some(new);
        std::future::ready(news.then_some(found))
    }))
}

/// Listen to what `open` connects to, connecting again whenever that drops.
/// What the connection carries is not looked at: anything is news.
pub fn reconnecting<S, T, E, F>(open: impl Fn() -> F + Send + 'static) -> Pushes
where
    F: Future<Output = Result<S, E>> + Send + 'static,
    S: Stream<Item = Result<T, E>> + Send + 'static,
    T: Send + 'static,
    E: Send + 'static,
{
    generate(move |tx| async move {
        let mut pause = Duration::from_secs(1);
        loop {
            // Apart from the sends below, so that nothing of it is kept.
            let connected = open().await.ok();
            if let Some(live) = connected {
                if tx.send(Push::Open).await.is_err() {
                    return;
                }
                let mut live = std::pin::pin!(live);
                while live.next().await.is_some_and(|item| item.is_ok()) {
                    pause = Duration::from_secs(1);
                    if tx.send(Push::News).await.is_err() {
                        return;
                    }
                }
            }
            if tx.send(Push::Lost).await.is_err() {
                return;
            }
            sleep(pause).await;
            pause = (pause * 2).min(RECONNECT);
        }
    })
}

/// A feed of what `run` sends. It runs only while the feed is read, and is
/// dropped with it.
pub fn generate<T, F>(run: impl FnOnce(mpsc::BoundedSender<T>) -> F) -> Feed<T>
where
    T: Send + 'static,
    F: Future<Output = ()> + Send + 'static,
{
    let (tx, rx) = mpsc::channel(16);
    let work = stream::once(run(tx)).filter_map(|()| std::future::ready(None));
    let sent = stream::unfold(rx, |mut rx| async move {
        let item = rx.recv().await?;
        Some((item, rx))
    });
    Box::pin(stream::select(sent, work))
}

#[cfg(test)]
mod tests;
