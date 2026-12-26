//! Hearing of what changes in files and directories. The callers have checked and resolved the
//! paths.
#![allow(clippy::disallowed_methods)] // This is the way to it.

use std::collections::VecDeque;
use std::ffi::OsString;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

pub use backend::Watcher;

/// So many changes are kept for a script that does not look; the system forgets some too.
const KEPT: usize = 16384;

/// A change of a file or directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    /// Its content or what is known about it changed. Else a name came or went.
    pub is_content: bool,
    /// The name in the directory; `None` for what is watched itself.
    pub name: Option<OsString>,
}

/// The changes nobody took yet.
pub struct Changes {
    waiting: Mutex<VecDeque<Change>>,
    /// Called from another thread when there are some and were none.
    tell: Box<dyn Fn() + Send + Sync>,
}

impl Changes {
    fn waiting(&self) -> MutexGuard<'_, VecDeque<Change>> {
        self.waiting.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn add(&self, change: Change) {
        let mut waiting = self.waiting();
        if waiting.len() == KEPT {
            return;
        }
        waiting.push_back(change);
        let is_first = waiting.len() == 1;
        drop(waiting);
        if is_first {
            (self.tell)();
        }
    }

    /// All there are.
    pub fn take(&self) -> VecDeque<Change> {
        std::mem::take(&mut self.waiting())
    }
}

/// Something that is watched, until this goes.
pub struct Watch {
    changes: Arc<Changes>,
    _held: backend::Held,
}

impl Watch {
    pub fn changes(&self) -> Arc<Changes> {
        Arc::clone(&self.changes)
    }
}

impl Watcher {
    /// Watches `path`, with all below it if `whole`, which not every system can (see
    /// [`Self::WATCHES_TREES`]).
    pub fn watch(
        &self,
        path: &Path,
        whole: bool,
        tell: impl Fn() + Send + Sync + 'static,
    ) -> std::io::Result<Watch> {
        let changes = Arc::new(Changes {
            waiting: Mutex::default(),
            tell: Box::new(tell),
        });
        let held = self.hold(path, whole, Arc::clone(&changes))?;
        Ok(Watch {
            changes,
            _held: held,
        })
    }
}

/// By the system's own calls, which say the most: one for all that is watched, as there may be
/// only a few for each person.
#[cfg(any(target_os = "linux", target_os = "android"))]
mod backend {
    use std::cell::OnceCell;
    use std::collections::BTreeMap;
    use std::ffi::{CStr, OsStr};
    use std::io::{self, PipeReader, PipeWriter};
    use std::mem::MaybeUninit;
    use std::os::fd::OwnedFd;
    use std::os::unix::ffi::OsStrExt as _;
    use std::path::Path;
    use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

    use rustix::event::{PollFd, PollFlags, poll};
    use rustix::fs::inotify::{
        CreateFlags, ReadFlags, Reader, WatchFlags, add_watch, init, remove_watch,
    };
    use rustix::io::Errno;

    use super::{Change, Changes};

    /// Who hears of what the system calls by one number: paths can lead to the same file.
    #[derive(Default)]
    struct Hearers {
        by_number: BTreeMap<i32, Vec<Hearer>>,
        next: u64,
    }

    struct Hearer {
        id: u64,
        changes: Arc<Changes>,
    }

    struct Shared {
        system: OwnedFd,
        hearers: Mutex<Hearers>,
    }

    impl Shared {
        fn hearers(&self) -> MutexGuard<'_, Hearers> {
            self.hearers.lock().unwrap_or_else(PoisonError::into_inner)
        }

        /// Tells what changes until nobody holds the other end of `ended`.
        fn run(&self, ended: &PipeReader) {
            let mut buffer = [MaybeUninit::uninit(); 8192];
            loop {
                let mut ready = [
                    PollFd::new(&self.system, PollFlags::IN),
                    PollFd::new(ended, PollFlags::IN),
                ];
                match poll(&mut ready, None) {
                    Ok(_) if ready[1].revents().is_empty() => {}
                    Err(Errno::INTR) => continue,
                    _ => return,
                }
                let mut reader = Reader::new(&self.system, &mut buffer);
                while let Ok(event) = reader.next() {
                    self.tell(event.wd(), event.events(), event.file_name());
                }
            }
        }

        fn tell(&self, number: i32, what: ReadFlags, name: Option<&CStr>) {
            let mut hearers = self.hearers();
            for hearer in hearers.by_number.get(&number).into_iter().flatten() {
                let name = name.map(|name| OsStr::from_bytes(name.to_bytes()).to_owned());
                hearer.changes.add(Change {
                    // Of a directory, anything is a name for Node.
                    is_content: (ReadFlags::ATTRIB | ReadFlags::MODIFY).contains(what),
                    name,
                });
            }
            // The system does not watch it any longer.
            if what.contains(ReadFlags::IGNORED) {
                hearers.by_number.remove(&number);
            }
        }
    }

    struct Running {
        shared: Arc<Shared>,
        /// Its thread ends with this.
        _end: PipeWriter,
    }

    /// Starts when something is watched.
    #[derive(Default)]
    pub struct Watcher(OnceCell<Arc<Running>>);

    impl Watcher {
        /// Whether it can watch all below a directory.
        pub const WATCHES_TREES: bool = false;

        fn running(&self) -> io::Result<Arc<Running>> {
            if let Some(running) = self.0.get() {
                return Ok(Arc::clone(running));
            }
            let (ended, end) = io::pipe()?;
            let shared = Arc::new(Shared {
                system: init(CreateFlags::CLOEXEC | CreateFlags::NONBLOCK)?,
                hearers: Mutex::default(),
            });
            let there = Arc::clone(&shared);
            std::thread::Builder::new()
                .name("bmux-js-watch".to_string())
                .spawn(move || there.run(&ended))?;
            let running = Arc::new(Running { shared, _end: end });
            Ok(Arc::clone(self.0.get_or_init(|| running)))
        }

        pub(super) fn hold(
            &self,
            path: &Path,
            _whole: bool,
            changes: Arc<Changes>,
        ) -> io::Result<Held> {
            let running = self.running()?;
            // Nothing is told before it is in the list.
            let mut hearers = running.shared.hearers();
            let flags = WatchFlags::ATTRIB
                | WatchFlags::CREATE
                | WatchFlags::MODIFY
                | WatchFlags::DELETE
                | WatchFlags::DELETE_SELF
                | WatchFlags::MOVE_SELF
                | WatchFlags::MOVED_FROM
                | WatchFlags::MOVED_TO;
            let number = add_watch(&running.shared.system, path, flags)?;
            let id = hearers.next;
            hearers.next += 1;
            hearers
                .by_number
                .entry(number)
                .or_default()
                .push(Hearer { id, changes });
            drop(hearers);
            Ok(Held {
                running,
                number,
                id,
            })
        }
    }

    pub struct Held {
        running: Arc<Running>,
        number: i32,
        id: u64,
    }

    impl Drop for Held {
        fn drop(&mut self) {
            let shared = &self.running.shared;
            let mut hearers = shared.hearers();
            let Some(those) = hearers.by_number.get_mut(&self.number) else {
                return;
            };
            those.retain(|hearer| hearer.id != self.id);
            if those.is_empty() {
                hearers.by_number.remove(&self.number);
                // It fails if what was watched is gone.
                let _ = remove_watch(&shared.system, self.number);
            }
            drop(hearers);
        }
    }
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
mod backend {
    use std::io;
    use std::path::Path;
    use std::sync::Arc;

    use notify::event::{EventKind, ModifyKind};
    use notify::{Error, ErrorKind, Event, RecommendedWatcher, RecursiveMode, Watcher as _};

    use super::{Change, Changes};

    #[derive(Default)]
    pub struct Watcher {}

    pub type Held = RecommendedWatcher;

    impl Watcher {
        /// Whether it can watch all below a directory.
        pub const WATCHES_TREES: bool = true;

        #[allow(clippy::unused_self)] // Elsewhere it holds something.
        pub(super) fn hold(
            &self,
            path: &Path,
            whole: bool,
            changes: Arc<Changes>,
        ) -> io::Result<Held> {
            // What is told has this path.
            let root = std::fs::canonicalize(path)?;
            let below = root.clone();
            let mut watcher = notify::recommended_watcher(move |event: Result<Event, Error>| {
                let Ok(event) = event else {
                    return;
                };
                let is_content = match event.kind {
                    EventKind::Access(_) => return,
                    EventKind::Create(_)
                    | EventKind::Remove(_)
                    | EventKind::Modify(ModifyKind::Name(_)) => false,
                    _ => true,
                };
                for path in &event.paths {
                    let name = match path.strip_prefix(&below) {
                        Ok(name) if !name.as_os_str().is_empty() => Some(name.as_os_str()),
                        _ => None,
                    };
                    changes.add(Change {
                        is_content,
                        name: name.map(ToOwned::to_owned),
                    });
                }
            })
            .map_err(error)?;
            let mode = if whole {
                RecursiveMode::Recursive
            } else {
                RecursiveMode::NonRecursive
            };
            watcher.watch(&root, mode).map_err(error)?;
            Ok(watcher)
        }
    }

    fn error(error: Error) -> io::Error {
        match error.kind {
            ErrorKind::Io(error) => error,
            _ => io::Error::other(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Change, Watcher};
    use std::sync::mpsc::{RecvTimeoutError, channel};
    use std::time::Duration;

    #[test]
    fn it_tells_once_until_somebody_looks() {
        let directory = bmux_test_tmp::root().join(format!("bmux-js-watch-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let watcher = Watcher::default();
        let (sender, told) = channel();
        let tell = move || sender.send(()).unwrap();
        let watch = watcher.watch(&directory, false, tell).unwrap();
        for name in ["a", "b", "c"] {
            std::fs::write(directory.join(name), "text").unwrap();
        }
        let wanted = Change {
            is_content: false,
            name: Some("c".into()),
        };
        let mut found = Vec::new();
        while !found.contains(&wanted) {
            told.recv_timeout(Duration::from_secs(20)).unwrap();
            found.extend(watch.changes().take());
        }
        drop(watch);
        // It may have told of the content of the last one, and then what told is gone.
        let left = std::iter::from_fn(|| match told.recv_timeout(Duration::from_secs(20)) {
            Ok(()) => Some(()),
            Err(error) => {
                assert_eq!(error, RecvTimeoutError::Disconnected);
                None
            }
        });
        assert!(left.count() <= 1);
        std::fs::remove_dir_all(&directory).unwrap();
    }
}
