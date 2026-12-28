//! Shaders read, checked and translated away from the window's thread, and again whenever
//! their files change.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use bmux_render_shaders::{Catalog, Located, ShaderError, ShaderPackage, builtin};
use notify::{EventKind, RecommendedWatcher, RecursiveMode, Watcher as _};

/// Editors write a file in several steps; it is read once this long nothing changed.
const QUIET: Duration = Duration::from_millis(40);
/// Files that never stop changing are read this often.
const PATIENCE: Duration = Duration::from_millis(400);

/// What is known of a shader.
#[derive(Debug, Clone, Default)]
pub struct Shelved {
    /// Being read for the first time.
    pub loading: bool,
    /// The last version that worked.
    pub package: Option<Arc<ShaderPackage>>,
    /// What is wrong with the version on disk.
    pub error: Option<ShaderError>,
    pub located: Option<Located>,
}

enum Message {
    Load(String),
    Catalog(Catalog),
    Changed(Vec<PathBuf>),
    End,
}

#[derive(Default)]
struct Shelves {
    shaders: Mutex<BTreeMap<String, Shelved>>,
    /// Told after each one that was read.
    read: Condvar,
}

type Shelf = Arc<Shelves>;

fn lock(shelf: &Shelf) -> MutexGuard<'_, BTreeMap<String, Shelved>> {
    shelf.shaders.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Reads shaders by the names stacks use.
pub struct Library {
    shelf: Shelf,
    sender: Sender<Message>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl std::fmt::Debug for Library {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Library")
            .field("shaders", &lock(&self.shelf).keys().collect::<Vec<_>>())
            .finish_non_exhaustive()
    }
}

impl Library {
    /// Starts the thread. It calls `changed` whenever [`Self::get`] would say something new.
    ///
    /// # Errors
    ///
    /// * The system gives no thread.
    pub fn new(catalog: Catalog, changed: impl Fn() + Send + 'static) -> std::io::Result<Self> {
        let (sender, receiver) = channel();
        let shelf = Shelf::default();
        let worker = Worker {
            catalog,
            shelf: Arc::clone(&shelf),
            changed: Box::new(changed),
            watcher: watcher(sender.clone()),
            watched: BTreeMap::new(),
        };
        let thread = std::thread::Builder::new()
            .name("shader-library".into())
            .spawn(move || worker.run(&receiver))?;
        Ok(Self {
            shelf,
            sender,
            thread: Some(thread),
        })
    }

    /// What is known of the shader `name`, which is read when it is asked for first.
    #[must_use]
    pub fn get(&self, name: &str) -> Shelved {
        let mut shelves = lock(&self.shelf);
        if let Some(found) = shelves.get(name) {
            return found.clone();
        }
        let new = Shelved {
            loading: true,
            ..Shelved::default()
        };
        shelves.insert(name.to_owned(), new.clone());
        drop(shelves);
        let _ = self.sender.send(Message::Load(name.to_owned()));
        new
    }

    /// Like [`Self::get`], but waits up to `patience` for a shader being read.
    #[must_use]
    pub fn wait_for(&self, name: &str, patience: Duration) -> Shelved {
        let known = self.get(name);
        if !known.loading {
            return known;
        }
        let (shelves, _) = self
            .shelf
            .read
            .wait_timeout_while(lock(&self.shelf), patience, |shelves| {
                shelves.get(name).is_none_or(|known| known.loading)
            })
            .unwrap_or_else(PoisonError::into_inner);
        let read = shelves.get(name).cloned();
        drop(shelves);
        read.unwrap_or(known)
    }

    /// Looks for shaders elsewhere from now on.
    pub fn set_catalog(&self, catalog: Catalog) {
        let _ = self.sender.send(Message::Catalog(catalog));
    }
}

impl Drop for Library {
    fn drop(&mut self) {
        let _ = self.sender.send(Message::End);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// `None` where the system cannot watch files: then shaders are read once.
fn watcher(sender: Sender<Message>) -> Option<RecommendedWatcher> {
    notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
        // After lost events anything may have changed.
        let paths = match event {
            Ok(event) if matches!(event.kind, EventKind::Access(_)) => return,
            Ok(event) if !event.need_rescan() => event.paths,
            _ => Vec::new(),
        };
        let _ = sender.send(Message::Changed(paths));
    })
    .ok()
}

struct Worker {
    catalog: Catalog,
    shelf: Shelf,
    changed: Box<dyn Fn() + Send>,
    watcher: Option<RecommendedWatcher>,
    /// Directories being watched, and whether with all below them.
    watched: BTreeMap<PathBuf, bool>,
}

impl Worker {
    fn run(mut self, receiver: &Receiver<Message>) {
        self.watch();
        let mut stale: Option<(Instant, Vec<PathBuf>)> = None;
        loop {
            let message = match &stale {
                None => receiver.recv().map_err(|_| RecvTimeoutError::Disconnected),
                Some((since, _)) => {
                    let patience = PATIENCE.saturating_sub(since.elapsed());
                    receiver.recv_timeout(QUIET.min(patience))
                }
            };
            match message {
                Ok(Message::Load(name)) => {
                    self.load(&name);
                    self.watch();
                    (self.changed)();
                }
                Ok(Message::Catalog(catalog)) => {
                    self.catalog = catalog;
                    self.watch();
                    self.reload(&[]);
                }
                Ok(Message::Changed(paths)) => {
                    let (_, all) = stale.get_or_insert_with(|| (Instant::now(), Vec::new()));
                    all.extend(paths);
                }
                Err(RecvTimeoutError::Timeout) => {
                    if let Some((_, paths)) = stale.take() {
                        self.watch();
                        self.reload(&paths);
                    }
                }
                Ok(Message::End) | Err(RecvTimeoutError::Disconnected) => return,
            }
        }
    }

    /// Reads one shader. Returns whether that said anything new.
    fn load(&self, name: &str) -> bool {
        let located = self.catalog.find(name);
        let loaded = located.as_ref().map_or_else(
            || {
                Err(ShaderError::Read(
                    name.to_owned(),
                    "there is no such shader".into(),
                ))
            },
            Located::load,
        );
        let mut shelves = lock(&self.shelf);
        let known = shelves.entry(name.to_owned()).or_default();
        let is_new = std::mem::take(&mut known.loading) || known.located != located;
        known.located = located;
        self.shelf.read.notify_all();
        let new = match loaded {
            Ok(package) => {
                let same = known.error.is_none()
                    && known
                        .package
                        .as_ref()
                        .is_some_and(|known| known.hash == package.hash);
                if !same {
                    known.package = Some(Arc::new(package));
                }
                known.error = None;
                is_new || !same
            }
            Err(error) => {
                let same = known
                    .error
                    .as_ref()
                    .is_some_and(|known| known.diagnostics() == error.diagnostics());
                known.error = Some(error);
                is_new || !same
            }
        };
        drop(shelves);
        new
    }

    /// Reads again what `paths` may belong to; everything if there are none.
    fn reload(&self, paths: &[PathBuf]) {
        let names: Vec<String> = lock(&self.shelf)
            .iter()
            .filter(|(name, known)| {
                paths.is_empty()
                    || known
                        .located
                        .as_ref()
                        .and_then(|located| located.path.as_ref())
                        .is_none_or(|own| paths.iter().any(|path| related(path, own)))
                    // A new file can hide what was found so far.
                    || paths.iter().any(|path| names(path, name))
            })
            .map(|(name, _)| name.clone())
            .collect();
        let mut any = false;
        for name in names {
            any |= self.load(&name);
        }
        if any {
            (self.changed)();
        }
    }

    /// Watches the directories of the catalog and of the shaders named by path.
    fn watch(&mut self) {
        let Some(watcher) = &mut self.watcher else {
            return;
        };
        let mut wanted: BTreeMap<PathBuf, bool> = BTreeMap::new();
        for directory in self.catalog.directories() {
            if directory.is_dir() {
                wanted.insert(directory.to_owned(), true);
            } else if let Some(parent) = directory.parent().filter(|parent| parent.is_dir()) {
                // To see it being made.
                wanted.entry(parent.to_owned()).or_insert(false);
            }
        }
        for known in lock(&self.shelf).values() {
            let Some(path) = known.located.as_ref().and_then(|one| one.path.as_ref()) else {
                continue;
            };
            let whole = path.is_dir();
            let directory = if whole {
                Some(path.as_path())
            } else {
                path.parent()
            };
            if let Some(directory) = directory
                && !wanted
                    .iter()
                    .any(|(watched, whole)| *whole && directory.starts_with(watched))
            {
                *wanted.entry(directory.to_owned()).or_insert(false) |= whole;
            }
        }
        self.watched.retain(|path, whole| {
            let keep = wanted.get(path) == Some(whole);
            if !keep {
                let _ = watcher.unwatch(path);
            }
            keep
        });
        for (path, whole) in wanted {
            let mode = if whole {
                RecursiveMode::Recursive
            } else {
                RecursiveMode::NonRecursive
            };
            if !self.watched.contains_key(&path) && watcher.watch(&path, mode).is_ok() {
                self.watched.insert(path, whole);
            }
        }
    }
}

/// Whether a change of `path` can change the shader at `own`, a file or a directory.
fn related(path: &Path, own: &Path) -> bool {
    path.starts_with(own) || own.starts_with(path)
}

/// Whether `path` is where a shader called `name` could be.
fn names(path: &Path, name: &str) -> bool {
    builtin::names().any(|one| one == name) && {
        path.components()
            .any(|part| Path::new(part.as_os_str()).file_stem() == Path::new(name).file_stem())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn soon(what: &str, mut done: impl FnMut() -> bool) {
        let start = Instant::now();
        while !done() {
            assert!(start.elapsed() < Duration::from_secs(30), "never: {what}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn colour(value: &str) -> String {
        format!("void mainImage(out vec4 color, in vec2 at) {{ color = vec4({value}); }}")
    }

    #[test]
    fn a_saved_file_replaces_the_shader_and_a_broken_one_does_not() {
        let root = bmux_test_tmp::FixtureDir::create("shader-library").unwrap();
        let directory = root.path().join("shaders");
        let (sender, changed) = channel();
        let library = Library::new(Catalog::new(Some(directory.clone()), None), move || {
            let _ = sender.send(());
        })
        .unwrap();
        assert!(library.get("mine").loading);
        soon("missing", || library.get("mine").error.is_some());
        // The directory itself is new too.
        std::fs::create_dir(&directory).unwrap();
        let file = directory.join("mine.glsl");
        std::fs::write(&file, colour("0.5")).unwrap();
        soon("found", || library.get("mine").package.is_some());
        let first = library.get("mine");
        assert!(first.error.is_none() && !first.loading);
        let first = first.package.unwrap();

        std::fs::write(&file, colour("nonsense")).unwrap();
        soon("broken", || library.get("mine").error.is_some());
        let broken = library.get("mine");
        assert_eq!(
            broken.package.unwrap().hash,
            first.hash,
            "the old one stays"
        );

        // As editors save: a new file moved over the old one.
        let new = directory.join(".mine.tmp");
        std::fs::write(&new, colour("0.25")).unwrap();
        std::fs::rename(&new, &file).unwrap();
        soon("repaired", || library.get("mine").error.is_none());
        assert_ne!(library.get("mine").package.unwrap().hash, first.hash);
        assert!(changed.try_iter().count() >= 4);
    }

    #[test]
    fn a_users_file_hides_a_built_in_shader() {
        let root = bmux_test_tmp::FixtureDir::create("shader-library-hide").unwrap();
        let catalog = Catalog::new(Some(root.path().to_owned()), None);
        let library = Library::new(catalog, || {}).unwrap();
        soon("built in", || library.get("vignette").package.is_some());
        let built_in = library.get("vignette").package.unwrap();
        let file = root.path().join("vignette.glsl");
        std::fs::write(&file, colour("0.5")).unwrap();
        let hash = |library: &Library| library.get("vignette").package.unwrap().hash;
        soon("hidden", || hash(&library) != built_in.hash);
        std::fs::remove_file(&file).unwrap();
        soon("back", || hash(&library) == built_in.hash);
    }
}
