//! Subresources loaded beside the page, before (or while) it waits for them.
//!
//! A host that can run futures ([`NetworkHooks::spawn`](crate::NetworkHooks)) lets a document
//! load its stylesheets, scripts and images at the same time and show what it has meanwhile.
//! Each load is kept here under what the element would ask for until the element takes it. The
//! requests are the ones the element itself would send, under the same policies.

use std::collections::{BTreeMap, VecDeque};
use std::future::{Future, poll_fn};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::task::{Poll, Waker};
use std::time::Duration;

use bmux_web_fetch::page::Asset;
use bmux_web_fetch::{CredentialsMode, Destination, NetworkError, NetworkErrorKind};

/// A future for the host to run to its end (it ends early when its document closes).
pub type Task = Pin<Box<dyn Future<Output = ()> + Send>>;

/// The host's call that runs a [`Task`]. It must return at once, and the task must not run
/// before it does (on this thread).
pub type Spawn = Arc<dyn Fn(Task) + Send + Sync>;

/// Loads of one document at the same time, besides stylesheets. Those start at once: the page is
/// not shown without them, and is not to wait for one until a script ended. (Servers often take
/// 100 requests over one connection, and a client has the next wait in the order they came. So
/// this leaves some for stylesheets that are found late.)
const MAX_RUNNING: usize = 72;
/// While this many stylesheets and scripts load, images wait, or only [`IMAGES_MEANWHILE`] load
/// once the stylesheets are here: from a server that does not mind what is urgent, they would
/// take bandwidth from what the page needs first. (Scripts do not wait for stylesheets, which
/// would cost each a round trip.)
const URGENT_ENOUGH: usize = 3;
/// Images that load next to scripts. The page can be shown by then, and they are part of what
/// there is to see.
const IMAGES_MEANWHILE: usize = 8;
/// Loads a document may have started or kept here at once. Past it, elements fetch as they
/// need.
const MAX_KEPT: usize = 2048;
/// The bytes kept for elements that did not take them yet.
const MAX_KEPT_BYTES: usize = 96 * 1024 * 1024;
/// The bytes of pixels kept for images that did not take them yet. Those past it decode theirs
/// when they are laid out.
#[cfg(feature = "native")]
const MAX_KEPT_PIXELS: usize = 128 * 1024 * 1024;

/// What an element asks for: the absolute URL, for what, and in which CORS mode.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Key {
    pub url: String,
    pub destination: Destination,
    pub cors: Option<CredentialsMode>,
}

impl Key {
    /// Stylesheets first (nothing is shown without them), then scripts, then the rest.
    const fn urgency(&self) -> usize {
        match self.destination {
            Destination::Style => 0,
            Destination::Image => 2,
            _ => 1,
        }
    }
}

const URGENCIES: usize = 3;

/// A finished load.
#[derive(Debug, Clone)]
pub struct Loaded {
    pub result: Result<Asset, NetworkError>,
    /// The policies it was loaded under (`csp_generation`).
    pub generation: u64,
    /// What an image shows, when it was prepared beside the page.
    #[cfg(feature = "native")]
    pub image: Option<Box<crate::native::Image>>,
}

#[cfg(feature = "native")]
impl Loaded {
    fn pixel_bytes(&self) -> usize {
        self.image.as_ref().map_or(0, |image| image.pixel_bytes())
    }
}

/// Ends a load early.
#[derive(Default)]
struct Flight {
    is_started: AtomicBool,
    is_over: AtomicBool,
    waker: Mutex<Option<Waker>>,
}

impl Flight {
    fn end(&self) {
        self.is_over.store(true, Ordering::Release);
        let waker = lock(&self.waker).take();
        if let Some(waker) = waker {
            waker.wake();
        }
    }

    /// `load`, or `None` once the flight ended.
    async fn run<T>(&self, load: impl Future<Output = T> + Send) -> Option<T> {
        let mut load = std::pin::pin!(load);
        poll_fn(|cx| {
            *lock(&self.waker) = Some(cx.waker().clone());
            if self.is_over.load(Ordering::Acquire) {
                return Poll::Ready(None);
            }
            load.as_mut().poll(cx).map(Some)
        })
        .await
    }
}

/// Tells how a started load ended, also when the host dropped it.
struct Done<F: FnOnce(Key, Result<Asset, NetworkError>)> {
    flight: Arc<Flight>,
    call: Option<(Key, F)>,
}

impl<F: FnOnce(Key, Result<Asset, NetworkError>)> Done<F> {
    fn tell(&mut self, result: Result<Asset, NetworkError>) {
        if let Some((key, call)) = self.call.take() {
            call(key, result);
        }
    }
}

impl<F: FnOnce(Key, Result<Asset, NetworkError>)> Drop for Done<F> {
    fn drop(&mut self) {
        if self.flight.is_started.load(Ordering::Acquire) {
            self.tell(Err(NetworkError::new(
                NetworkErrorKind::Transport,
                "the host gave up on the load",
            )));
        }
    }
}

enum Entry {
    Waiting(Arc<Flight>, Task),
    Running,
    Here(Box<Loaded>),
    /// A module that the page took: its engine keeps it.
    Taken,
}

#[derive(Default)]
struct Store {
    entries: BTreeMap<Key, Entry>,
    /// What waits to start, by urgency.
    waiting: [VecDeque<Key>; URGENCIES],
    /// How many run, by urgency.
    running: [usize; URGENCIES],
    /// What each module here imports, as it is written there.
    imports: BTreeMap<Key, Arc<[String]>>,
    kept_bytes: usize,
    #[cfg(feature = "native")]
    kept_pixels: usize,
    /// How many loads ended, and pieces of the source came.
    arrivals: u64,
}

impl Store {
    /// The loads that may start now.
    fn startable(&mut self) -> Vec<Task> {
        let mut tasks = Vec::new();
        for urgency in 0..URGENCIES {
            while (urgency == 0 || self.running[1..].iter().sum::<usize>() < MAX_RUNNING)
                && (urgency + 1 < URGENCIES
                    || (self.running[0] == 0 && self.running[urgency] < IMAGES_MEANWHILE)
                    || self.running[..urgency].iter().sum::<usize>() < URGENT_ENOUGH)
                && let Some(key) = self.waiting[urgency].pop_front()
            {
                if let Some(task) = self.start(&key) {
                    tasks.push(task);
                }
            }
        }
        tasks
    }

    fn start(&mut self, key: &Key) -> Option<Task> {
        let entry = self.entries.get_mut(key)?;
        if !matches!(entry, Entry::Waiting(..)) {
            return None;
        }
        let Entry::Waiting(flight, task) = std::mem::replace(entry, Entry::Running) else {
            return None;
        };
        flight.is_started.store(true, Ordering::Release);
        self.running[key.urgency()] += 1;
        Some(task)
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The loads of one document.
pub struct Ahead {
    store: Mutex<Store>,
    arrived: Condvar,
    flights: Mutex<BTreeMap<Key, Arc<Flight>>>,
    spawn: Spawn,
    wake: Option<Arc<dyn Fn() + Send + Sync>>,
    /// Whether the document waits for each load now instead of going on without it.
    pub waits: AtomicBool,
}

impl Drop for Ahead {
    fn drop(&mut self) {
        for flight in lock(&self.flights).values() {
            flight.end();
        }
    }
}

impl Ahead {
    pub fn new(spawn: Spawn, wake: Option<Arc<dyn Fn() + Send + Sync>>) -> Self {
        Self {
            store: Mutex::default(),
            arrived: Condvar::new(),
            flights: Mutex::default(),
            spawn,
            wake,
            waits: AtomicBool::new(false),
        }
    }

    /// Whether `key` is loading or was loaded and not taken.
    pub fn knows(&self, key: &Key) -> bool {
        lock(&self.store).entries.contains_key(key)
    }

    /// Whether `key` can be had without waiting (or was not asked for here).
    pub fn is_here(&self, key: &Key) -> bool {
        self.waits.load(Ordering::Acquire)
            || !matches!(
                lock(&self.store).entries.get(key),
                Some(Entry::Waiting(..) | Entry::Running)
            )
    }

    /// Loads `key` with `load`, whose end goes to `done`. Returns whether there was room.
    pub fn load(
        &self,
        key: &Key,
        load: impl Future<Output = Result<Asset, NetworkError>> + Send + 'static,
        done: impl FnOnce(Key, Result<Asset, NetworkError>) + Send + 'static,
    ) -> bool {
        let flight = Arc::new(Flight::default());
        let mut done = Done {
            flight: Arc::clone(&flight),
            call: Some((key.clone(), done)),
        };
        let task: Task = Box::pin(async move {
            let flight = Arc::clone(&done.flight);
            if let Some(result) = flight.run(load).await {
                done.tell(result);
            }
        });
        let tasks = {
            let mut store = lock(&self.store);
            if store.entries.len() >= MAX_KEPT || store.kept_bytes >= MAX_KEPT_BYTES {
                return false;
            }
            if matches!(
                store.entries.get(key),
                Some(Entry::Waiting(..) | Entry::Running | Entry::Here(_))
            ) {
                return true;
            }
            store
                .entries
                .insert(key.clone(), Entry::Waiting(Arc::clone(&flight), task));
            store.waiting[key.urgency()].push_back(key.clone());
            lock(&self.flights).insert(key.clone(), flight);
            store.startable()
        };
        self.start(tasks);
        true
    }

    fn start(&self, tasks: Vec<Task>) {
        for task in tasks {
            (self.spawn)(task);
        }
    }

    /// The load of `key` ended. `imports`: what the module it is imports.
    pub fn finish(
        &self,
        key: &Key,
        #[cfg_attr(not(feature = "native"), allow(unused_mut))] mut loaded: Loaded,
        imports: Option<Vec<String>>,
    ) {
        lock(&self.flights).remove(key);
        let tasks = {
            let mut store = lock(&self.store);
            let urgency = key.urgency();
            store.running[urgency] = store.running[urgency].saturating_sub(1);
            store.kept_bytes += loaded.result.as_ref().map_or(0, |asset| asset.bytes.len());
            #[cfg(feature = "native")]
            {
                if store.kept_pixels + loaded.pixel_bytes() > MAX_KEPT_PIXELS {
                    loaded.image = None;
                }
                store.kept_pixels += loaded.pixel_bytes();
            }
            store.arrivals += 1;
            if let Some(imports) = imports {
                store.imports.insert(key.clone(), imports.into());
            }
            store
                .entries
                .insert(key.clone(), Entry::Here(Box::new(loaded)));
            store.startable()
        };
        self.start(tasks);
        self.arrived.notify_all();
        if let Some(wake) = &self.wake {
            wake();
        }
    }

    /// Takes the load of `key`, waiting for its end; `None` when there is none.
    pub fn take(&self, key: &Key) -> Option<Loaded> {
        let mut store = lock(&self.store);
        loop {
            match store.entries.get(key)? {
                Entry::Waiting(..) => {
                    // Something waits for it now: it is the most urgent.
                    let task = store.start(key);
                    drop(store);
                    self.start(task.into_iter().collect());
                    store = lock(&self.store);
                }
                Entry::Running => {
                    // simulation-safe: blocks only the document's own thread, as a blocking
                    // fetch would, until the load ends.
                    store = self
                        .arrived
                        .wait(store)
                        .unwrap_or_else(PoisonError::into_inner);
                }
                Entry::Here(_) => break,
                Entry::Taken => return None,
            }
        }
        let entry = if store.imports.contains_key(key) {
            store.entries.insert(key.clone(), Entry::Taken)
        } else {
            store.entries.remove(key)
        };
        let Some(Entry::Here(loaded)) = entry else {
            return None;
        };
        let bytes = loaded.result.as_ref().map_or(0, |asset| asset.bytes.len());
        store.kept_bytes = store.kept_bytes.saturating_sub(bytes);
        #[cfg(feature = "native")]
        {
            store.kept_pixels = store.kept_pixels.saturating_sub(loaded.pixel_bytes());
        }
        drop(store);
        Some(*loaded)
    }

    /// What the module `key` imports, once it is here (also after it was taken).
    #[cfg(any(feature = "bmux_js", feature = "quickjs"))]
    pub fn imports(&self, key: &Key) -> Option<Arc<[String]>> {
        lock(&self.store).imports.get(key).cloned()
    }

    /// How many loads for `destination` have not ended.
    pub fn outstanding(&self, destination: Destination) -> usize {
        lock(&self.store)
            .entries
            .iter()
            .filter(|(key, entry)| {
                key.destination == destination
                    && matches!(entry, Entry::Waiting(..) | Entry::Running)
            })
            .count()
    }

    /// More of the document's source came, which counts as the end of a load does.
    pub fn source_came(&self) {
        lock(&self.store).arrivals += 1;
        self.arrived.notify_all();
        if let Some(wake) = &self.wake {
            wake();
        }
    }

    /// How many loads ended.
    pub fn arrivals(&self) -> u64 {
        lock(&self.store).arrivals
    }

    /// Waits until more loads than `seen` ended, `limit` at most. Whether they did.
    pub fn wait_past(&self, seen: u64, limit: Duration) -> bool {
        // simulation-safe: as in `take`.
        let (store, _) = self
            .arrived
            .wait_timeout_while(lock(&self.store), limit, |store| store.arrivals <= seen)
            .unwrap_or_else(PoisonError::into_inner);
        store.arrivals > seen
    }
}

/// Loads that a layout went on without.
#[cfg(feature = "native")]
#[derive(Debug, Default)]
pub struct Awaited(std::collections::BTreeSet<Key>);

#[cfg(feature = "native")]
impl Awaited {
    pub fn add(&mut self, key: Key) {
        self.0.insert(key);
    }

    pub fn clear(&mut self) {
        self.0.clear();
    }

    /// Whether enough of them came for another layout: at least as many as are still missing,
    /// so that many small arrivals take few layouts and a slow one holds nothing back.
    pub fn is_due(&self, is_here: impl Fn(&Key) -> bool) -> bool {
        if self.0.is_empty() {
            return false;
        }
        let here = self.0.iter().filter(|key| is_here(key)).count();
        here > 0 && here * 2 >= self.0.len()
    }
}

/// The stylesheets a stylesheet imports: its leading `@import` rules (after comments,
/// `@charset` and `@layer` statements), those for a medium of its own left out.
pub fn style_imports(css: &str) -> Vec<String> {
    let mut found = Vec::new();
    let mut rest = css.trim_start_matches('\u{feff}');
    loop {
        rest = rest.trim_start();
        if let Some(comment) = rest.strip_prefix("/*") {
            let Some(end) = comment.find("*/") else {
                return found;
            };
            rest = &comment[end + 2..];
            continue;
        }
        let Some(end) = statement_end(rest) else {
            return found;
        };
        let statement = &rest[..end];
        let name = statement
            .split(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '('))
            .next()
            .unwrap_or_default();
        if name.eq_ignore_ascii_case("@import") {
            found.extend(import_url(&statement[name.len()..]));
        } else if !["@charset", "@layer"]
            .iter()
            .any(|at| name.eq_ignore_ascii_case(at))
        {
            return found;
        }
        rest = &rest[end + 1..];
    }
}

/// Where the at-rule statement that starts `css` ends (its `;`), if it is one.
fn statement_end(css: &str) -> Option<usize> {
    let mut quote = None;
    let mut parens = 0_usize;
    for (at, byte) in css.bytes().enumerate() {
        match (quote, byte) {
            (Some(open), _) if open == byte => quote = None,
            (None, b'"' | b'\'') => quote = Some(byte),
            (None, b'(') => parens += 1,
            (None, b')') => parens = parens.saturating_sub(1),
            (None, b'{' | b'}') => return None,
            (None, b';') if parens == 0 => return Some(at),
            _ => {}
        }
    }
    None
}

/// The URL of an `@import`'s prelude, when it is for every screen.
fn import_url(prelude: &str) -> Option<String> {
    let prelude = prelude.trim_start();
    let (text, is_function) = match prelude.get(..4) {
        Some(start) if start.eq_ignore_ascii_case("url(") => (prelude[4..].trim_start(), true),
        _ => (prelude, false),
    };
    let (url, after) = match text.chars().next()? {
        quote @ ('"' | '\'') => text[1..].split_once(quote)?,
        _ if is_function => {
            let end = text.find(')')?;
            (text[..end].trim_end(), &text[end..])
        }
        _ => return None,
    };
    let after = after.trim_start().trim_start_matches(')').trim();
    let is_plain = after.is_empty()
        || after.eq_ignore_ascii_case("screen")
        || after.eq_ignore_ascii_case("all")
        || after
            .get(..5)
            .is_some_and(|start| start.eq_ignore_ascii_case("layer"));
    (is_plain && !url.is_empty() && !url.contains('\\')).then(|| url.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn style_imports_are_the_leading_ones() {
        let css = "\u{feff}/* a */ @charset \"utf-8\"; @layer base, page;\n\
                   @import \"a.css\"; @IMPORT url( b.css ) screen; @import url('c;d.css') layer(x);\n\
                   @import \"print.css\" print; p { color: red } @import \"late.css\";";
        assert_eq!(style_imports(css), ["a.css", "b.css", "c;d.css"]);
        assert_eq!(style_imports("p{}"), Vec::<String>::new());
        assert_eq!(style_imports("@import \"open"), Vec::<String>::new());
    }

    /// Pixels past the bound are not kept; the file is.
    #[cfg(feature = "native")]
    #[test]
    fn kept_pixels_are_bounded() {
        use crate::models::{PixelSize, RasterImage};
        let ahead = Ahead::new(Arc::new(|_| {}), None);
        let key = |at: usize| Key {
            url: format!("https://a.test/{at}"),
            destination: Destination::Image,
            cors: None,
        };
        let pixels: Arc<[u8]> = vec![0; MAX_KEPT_PIXELS / 2].into();
        let load = |at: usize| {
            let image = crate::native::Image::Raster(RasterImage {
                size: PixelSize::new(1, 1),
                rgba: pixels.clone(),
            });
            let loaded = Loaded {
                result: Err(NetworkError::new(NetworkErrorKind::Transport, "none")),
                generation: 0,
                image: Some(Box::new(image)),
            };
            ahead.finish(&key(at), loaded, None);
        };
        let is_kept = |at| ahead.take(&key(at)).unwrap().image.is_some();
        (0..3).for_each(load);
        assert_eq!([0, 1, 2].map(is_kept), [true, true, false]);
        load(3);
        assert!(is_kept(3));
        assert_eq!(lock(&ahead.store).kept_pixels, 0);
    }
}
