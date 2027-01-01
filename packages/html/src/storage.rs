//! Web storage (`localStorage` and `sessionStorage`): areas that documents share.
//!
//! The documents of an origin see what the others store at once, and hear of it (`storage`
//! events). A host that hands one [`WebStorage`] to all of its documents has them share; who
//! gives a tab's documents one of their own has `sessionStorage`.

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};

/// How many areas that no document uses stay in memory when they can be loaded again.
const KEPT_AREAS: usize = 32;
/// How many changes wait for a document that does not look at them. The oldest go first.
const MAX_CHANGES: usize = 1000;

/// Persists web storage.
///
/// Areas have names: the URL of the document without its fragment, unless [`Self::area`] says
/// otherwise.
pub trait StorageHook: Send + Sync {
    /// The stored entries of an area, when a document first uses it.
    fn load(&self, area: &str) -> BTreeMap<String, String>;

    /// The entries of an area after a change.
    fn store(&self, area: &str, entries: &BTreeMap<String, String>);

    /// The name of the area for the document at `url` of `origin`. (`null` is an origin that is
    /// like no other.) `top` is the site of the page that shows the document in a frame, if that
    /// is another one: its storage should not tell sites about each other.
    fn area(&self, url: &str, origin: &str, top: Option<&str>) -> String {
        let _ = (origin, top);
        url.to_string()
    }

    /// An area changed. The default stores all of it; who does not want to do that each time
    /// keeps the area, and stores it a little later.
    fn changed(&self, area: &Arc<StorageArea>) {
        self.store(area.name(), &area.entries());
    }
}

/// The name of an area that the documents of an origin share, but not with those in frames of
/// other sites ([`StorageHook::area`]).
#[must_use]
pub fn origin_area(url: &str, origin: &str, top: Option<&str>) -> String {
    match (origin, top) {
        ("null", _) => url.to_string(),
        (_, Some(top)) => format!("{origin}^{top}"),
        (_, None) => origin.to_string(),
    }
}

/// A change that another document made.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StorageChange {
    /// The key; `None`: all were removed.
    pub key: Option<String>,
    /// What it had.
    pub old: Option<String>,
    /// What it has now.
    pub new: Option<String>,
    /// The URL of the document that did it.
    pub url: String,
}

/// Collects the changes of areas for a document.
pub struct StorageWatcher {
    changes: Mutex<VecDeque<StorageChange>>,
    has_changes: AtomicBool,
    wake: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl std::fmt::Debug for StorageWatcher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StorageWatcher")
            .field("has_changes", &self.has_changes)
            .finish_non_exhaustive()
    }
}

impl StorageWatcher {
    /// One that calls `wake`, on any thread, when there is something.
    #[must_use]
    pub fn new(wake: Option<Arc<dyn Fn() + Send + Sync>>) -> Self {
        Self {
            changes: Mutex::default(),
            has_changes: AtomicBool::new(false),
            wake,
        }
    }

    /// Whether there is a change.
    #[must_use]
    pub fn has_changes(&self) -> bool {
        self.has_changes.load(Ordering::Acquire)
    }

    /// The changes since the last time.
    pub fn take(&self) -> VecDeque<StorageChange> {
        self.has_changes.store(false, Ordering::Release);
        std::mem::take(&mut *lock(&self.changes))
    }

    fn add(&self, change: StorageChange) {
        let mut changes = lock(&self.changes);
        if changes.len() >= MAX_CHANGES {
            changes.pop_front();
        }
        changes.push_back(change);
        drop(changes);
        self.has_changes.store(true, Ordering::Release);
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Debug, Default)]
struct Values {
    by_key: BTreeMap<String, String>,
    /// The size of the keys and values.
    bytes: usize,
}

/// Who changes an area: the document's watcher, which does not hear of it, and its URL.
#[derive(Debug, Clone, Copy)]
pub struct StorageUser<'a> {
    /// What collects changes for the document.
    pub watcher: &'a Arc<StorageWatcher>,
    /// Its URL.
    pub url: &'a str,
}

/// The entries that documents of an origin share.
pub struct StorageArea {
    name: String,
    values: Mutex<Values>,
    watchers: Mutex<Vec<Weak<StorageWatcher>>>,
    hook: Option<Arc<dyn StorageHook>>,
}

impl std::fmt::Debug for StorageArea {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StorageArea")
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}

impl StorageArea {
    fn new(
        name: String,
        entries: BTreeMap<String, String>,
        hook: Option<Arc<dyn StorageHook>>,
    ) -> Self {
        Self {
            name,
            values: Mutex::new(Values {
                bytes: entries.iter().map(|(k, v)| k.len() + v.len()).sum(),
                by_key: entries,
            }),
            watchers: Mutex::default(),
            hook,
        }
    }

    /// Its name ([`StorageHook::area`]).
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// All entries.
    #[must_use]
    pub fn entries(&self) -> BTreeMap<String, String> {
        lock(&self.values).by_key.clone()
    }

    /// The value of `key`.
    #[must_use]
    pub fn get(&self, key: &str) -> Option<String> {
        lock(&self.values).by_key.get(key).cloned()
    }

    /// The keys, in order.
    #[must_use]
    pub fn keys(&self) -> Vec<String> {
        lock(&self.values).by_key.keys().cloned().collect()
    }

    /// How many entries there are.
    #[must_use]
    pub fn len(&self) -> usize {
        lock(&self.values).by_key.len()
    }

    /// Whether there are none.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Has `watcher` collect what other documents change.
    pub fn watch(&self, watcher: &Arc<StorageWatcher>) {
        let mut watchers = lock(&self.watchers);
        watchers.retain(|known| known.strong_count() > 0);
        let watcher = Arc::downgrade(watcher);
        if !watchers.iter().any(|known| known.ptr_eq(&watcher)) {
            watchers.push(watcher);
        }
    }

    /// Sets `key`; `false` if all would take more than `max_bytes` then.
    pub fn set(
        self: &Arc<Self>,
        key: &str,
        value: &str,
        max_bytes: u64,
        by: StorageUser<'_>,
    ) -> bool {
        let mut values = lock(&self.values);
        let old = values.by_key.get(key);
        if old.is_some_and(|old| old == value) {
            return true;
        }
        let freed = old.map_or(0, |old| key.len() + old.len());
        let bytes = values.bytes - freed + key.len() + value.len();
        if u64::try_from(bytes).unwrap_or(u64::MAX) > max_bytes {
            return false;
        }
        values.bytes = bytes;
        let old = values.by_key.insert(key.to_string(), value.to_string());
        self.tell(values, (Some(key), old, Some(value)), by);
        true
    }

    /// Removes `key`.
    pub fn remove(self: &Arc<Self>, key: &str, by: StorageUser<'_>) {
        let mut values = lock(&self.values);
        if let Some(old) = values.by_key.remove(key) {
            values.bytes -= key.len() + old.len();
            self.tell(values, (Some(key), Some(old), None), by);
        }
    }

    /// Removes all entries.
    pub fn clear(self: &Arc<Self>, by: StorageUser<'_>) {
        let mut values = lock(&self.values);
        if !values.by_key.is_empty() {
            values.by_key.clear();
            values.bytes = 0;
            self.tell(values, (None, None, None), by);
        }
    }

    /// Tells the others, and who keeps the area.
    fn tell(
        self: &Arc<Self>,
        values: MutexGuard<'_, Values>,
        (key, old, new): (Option<&str>, Option<String>, Option<&str>),
        by: StorageUser<'_>,
    ) {
        // (Told in the order in which it happened.)
        let watchers = (lock(&self.watchers).iter())
            .filter_map(Weak::upgrade)
            .filter(|watcher| !Arc::ptr_eq(watcher, by.watcher))
            .collect::<Vec<_>>();
        for watcher in &watchers {
            watcher.add(StorageChange {
                key: key.map(str::to_string),
                old: old.clone(),
                new: new.map(str::to_string),
                url: by.url.to_string(),
            });
        }
        drop(values);
        for watcher in watchers {
            if let Some(wake) = &watcher.wake {
                wake();
            }
        }
        if let Some(hook) = &self.hook {
            hook.changed(self);
        }
    }
}

/// The areas of documents that share them.
#[derive(Default)]
pub struct WebStorage {
    areas: Mutex<BTreeMap<String, Arc<StorageArea>>>,
    hook: Option<Arc<dyn StorageHook>>,
}

impl std::fmt::Debug for WebStorage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WebStorage")
            .field("areas", &lock(&self.areas).len())
            .field("hook", &self.hook.is_some())
            .finish()
    }
}

impl WebStorage {
    /// Areas that last as long as this.
    #[must_use]
    pub fn in_memory() -> Self {
        Self::default()
    }

    /// Areas that `hook` keeps.
    #[must_use]
    pub fn kept_by(hook: Arc<dyn StorageHook>) -> Self {
        Self {
            areas: Mutex::default(),
            hook: Some(hook),
        }
    }

    /// Areas in memory with what those of this have now: a window that another opens starts with
    /// its `sessionStorage`.
    #[must_use]
    pub fn copied(&self) -> Self {
        let areas = lock(&self.areas).clone();
        let copy = |(name, area): (String, Arc<StorageArea>)| {
            let copy = StorageArea::new(name.clone(), area.entries(), None);
            (name, Arc::new(copy))
        };
        Self {
            areas: Mutex::new(areas.into_iter().map(copy).collect()),
            hook: None,
        }
    }

    /// The area for the document at `url` (see [`StorageHook::area`], which is
    /// [`origin_area`] without a hook).
    #[must_use]
    pub fn area_for(&self, url: &str, origin: &str, top: Option<&str>) -> Arc<StorageArea> {
        let url = url.split('#').next().unwrap_or_default();
        let name = self.hook.as_ref().map_or_else(
            || origin_area(url, origin, top),
            |hook| hook.area(url, origin, top),
        );
        self.area(&name)
    }

    /// The area `name`, which is loaded if it is not there.
    #[must_use]
    pub fn area(&self, name: &str) -> Arc<StorageArea> {
        let mut areas = lock(&self.areas);
        if let Some(area) = areas.get(name) {
            return Arc::clone(area);
        }
        let entries = self.hook.as_ref().map(|hook| hook.load(name));
        let area = Arc::new(StorageArea::new(
            name.to_string(),
            entries.unwrap_or_default(),
            self.hook.clone(),
        ));
        if self.hook.is_some() && areas.len() >= KEPT_AREAS {
            areas.retain(|_, area| Arc::strong_count(area) > 1);
        }
        areas.insert(name.to_string(), Arc::clone(&area));
        drop(areas);
        area
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn watcher() -> Arc<StorageWatcher> {
        Arc::new(StorageWatcher::new(None))
    }

    #[test]
    fn documents_share_an_area_and_hear_of_changes() {
        let storage = WebStorage::in_memory();
        let area = storage.area_for("https://a.test/x#y", "https://a.test", None);
        let same = storage.area_for("https://a.test/z", "https://a.test", None);
        assert!(Arc::ptr_eq(&area, &same));
        let framed = storage.area_for("https://a.test/", "https://a.test", Some("https://b.test"));
        assert!(!Arc::ptr_eq(&area, &framed));
        let (one, two) = (watcher(), watcher());
        area.watch(&one);
        area.watch(&two);
        area.watch(&two);
        let by = StorageUser {
            watcher: &one,
            url: "https://a.test/x",
        };
        assert!(area.set("k", "1", 4, by));
        assert!(area.set("k", "1", 4, by));
        assert!(!area.set("k", "1234", 4, by));
        assert!(area.set("k", "123", 4, by));
        area.remove("none", by);
        area.clear(by);
        area.clear(by);
        assert!(area.set("long", "", 4, by));
        assert!(!one.has_changes() && two.has_changes());
        let changes = two.take().into_iter();
        let changes = changes.map(|change| (change.key, change.old, change.new));
        let text = |text: &str| Some(text.to_string());
        assert_eq!(
            changes.collect::<Vec<_>>(),
            [
                (text("k"), None, text("1")),
                (text("k"), text("1"), text("123")),
                (None, None, None),
                (text("long"), None, text("")),
            ]
        );
        assert!(!two.has_changes());
    }

    #[test]
    fn a_copy_goes_its_own_way() {
        let storage = WebStorage::in_memory();
        let by = watcher();
        let by = StorageUser {
            watcher: &by,
            url: "",
        };
        assert!(storage.area("a").set("k", "1", 100, by));
        let copy = storage.copied();
        assert!(copy.area("a").set("k", "2", 100, by));
        assert_eq!(storage.area("a").get("k").as_deref(), Some("1"));
        assert_eq!(copy.area("a").entries().len(), 1);
    }
}
