//! By inotify: one instance for all paths, as each person may have only a few.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{CStr, OsStr, OsString};
use std::fs;
use std::io::{self, PipeReader, PipeWriter};
use std::mem::MaybeUninit;
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use rustix::event::{PollFd, PollFlags, poll};
use rustix::fs::inotify::{
    CreateFlags, ReadFlags, Reader, WatchFlags, add_watch, init, remove_watch,
};
use rustix::io::Errno;

/// As many links as Linux follows in one path.
const MOST_LINKS: usize = 40;

/// How often something on the way may be another one at each look before the clock has to do.
const MOST_LOOKS: usize = 8;

/// What a directory on the way tells: that another may be in its place. Not its rights, as it
/// would tell of those of everything in it, too.
const OF_WAY: WatchFlags = WatchFlags::DELETE_SELF
    .union(WatchFlags::MOVE_SELF)
    .union(WatchFlags::ONLYDIR);

/// What a directory tells of the names in it that come and go. It does so of all of them, which
/// in somebody's home are many, so only one that something is awaited in is asked.
const OF_ENTRIES: WatchFlags = OF_WAY
    .union(WatchFlags::ATTRIB)
    .union(WatchFlags::CREATE)
    .union(WatchFlags::DELETE)
    .union(WatchFlags::MOVED_FROM)
    .union(WatchFlags::MOVED_TO);

/// What a link tells. Of what takes its place it does by the count of its names.
const OF_LINK: WatchFlags = WatchFlags::ATTRIB
    .union(WatchFlags::DELETE_SELF)
    .union(WatchFlags::MOVE_SELF)
    .union(WatchFlags::DONT_FOLLOW);

/// What a file tells, of what takes its place as a link does.
const OF_FILE: WatchFlags = OF_LINK.union(WatchFlags::MODIFY);

/// Something that is watched, and which names in it matter. What becomes of itself always does.
#[derive(Debug)]
struct Watched {
    path: PathBuf,
    asked: WatchFlags,
    all: bool,
    names: BTreeSet<OsString>,
}

#[derive(Debug)]
struct Shared {
    system: OwnedFd,
    /// By the number the system gave: several paths can lead to the same.
    watched: Mutex<BTreeMap<i32, Watched>>,
    /// How often its thread woke.
    #[cfg(test)]
    woke: std::sync::atomic::AtomicU32,
}

impl Shared {
    fn watched(&self) -> MutexGuard<'_, BTreeMap<i32, Watched>> {
        self.watched.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Tells what changes until nobody holds the other end of `ended`.
    fn run(&self, ended: &PipeReader, tell: &impl Fn()) {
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
            #[cfg(test)]
            self.woke.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let mut matters = false;
            let mut reader = Reader::new(&self.system, &mut buffer);
            while let Ok(event) = reader.next() {
                matters |= self.matters(event.wd(), event.events(), event.file_name());
            }
            if matters {
                tell();
            }
        }
    }

    fn matters(&self, number: i32, what: ReadFlags, name: Option<&CStr>) -> bool {
        // The system forgot some.
        if what.contains(ReadFlags::QUEUE_OVERFLOW) {
            return true;
        }
        // One that is not in the list was let go.
        self.watched().get(&number).is_some_and(|watched| {
            name.is_none_or(|name| {
                watched.all || watched.names.contains(OsStr::from_bytes(name.to_bytes()))
            })
        })
    }
}

#[derive(Debug)]
pub struct Watcher {
    shared: Arc<Shared>,
    /// Its thread ends with this.
    _end: PipeWriter,
}

impl Watcher {
    pub fn new(tell: impl Fn() + Send + 'static) -> io::Result<Self> {
        let (ended, end) = io::pipe()?;
        let shared = Arc::new(Shared {
            system: init(CreateFlags::CLOEXEC | CreateFlags::NONBLOCK)?,
            watched: Mutex::default(),
            #[cfg(test)]
            woke: std::sync::atomic::AtomicU32::default(),
        });
        let there = Arc::clone(&shared);
        std::thread::Builder::new()
            .name("path-watch".to_string())
            .spawn(move || there.run(&ended, &tell))?;
        Ok(Self { shared, _end: end })
    }

    #[cfg(test)]
    pub fn woke(&self) -> u32 {
        self.shared.woke.load(std::sync::atomic::Ordering::Relaxed)
    }

    pub fn follow<'a>(&mut self, paths: impl IntoIterator<Item = (&'a Path, bool)>) -> bool {
        // Held throughout, so that an event finds the list that its watch is in.
        let mut watched = self.shared.watched();
        let mut walk = Walk {
            system: &self.shared.system,
            watched: BTreeMap::new(),
            complete: true,
        };
        for (path, contents) in paths {
            if walk.path(path, contents).is_err() {
                walk.complete = false;
            }
        }
        for (number, before) in watched.iter() {
            walk.ask_less(*number, before.asked);
        }
        let complete = walk.complete;
        let before = std::mem::replace(&mut *watched, walk.watched);
        for number in before.keys().filter(|number| !watched.contains_key(number)) {
            // It fails if what was watched is gone.
            let _ = remove_watch(&self.shared.system, *number);
        }
        drop(watched);
        complete
    }
}

/// The directories, links and files that paths lead through.
struct Walk<'a> {
    system: &'a OwnedFd,
    watched: BTreeMap<i32, Watched>,
    complete: bool,
}

impl Walk<'_> {
    /// Watch what decides where `path` leads: each step itself, and where one is missing, the
    /// names that come.
    fn path(&mut self, path: &Path, contents: bool) -> io::Result<()> {
        if !path.is_absolute() {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        // Where the walk is; it has no links in it.
        let mut at = PathBuf::from("/");
        let mut ahead = parts(path);
        let mut links = 0;
        while let Some(name) = ahead.pop() {
            if name == ".." {
                at.pop();
                continue;
            }
            let Some(found) = self.step(&at, &name, ahead.is_empty())? else {
                return Ok(());
            };
            let next = at.join(&name);
            if found.is_symlink() {
                links += 1;
                if links > MOST_LINKS {
                    // It leads nowhere until one of these changes.
                    return Ok(());
                }
                let target = match fs::read_link(&next) {
                    Ok(target) => target,
                    // Its watch told.
                    Err(error) if is_absent(&error) => return Ok(()),
                    Err(error) => return Err(error),
                };
                if target.is_absolute() {
                    at = PathBuf::from("/");
                }
                ahead.extend(parts(&target));
                continue;
            }
            at = next;
            if !found.is_dir() {
                return Ok(());
            }
        }
        if contents {
            self.entries(&at, None)?;
        }
        self.entries_above(&at)
    }

    /// Watch `name` in the directory `at`, and tell what it is; if it is not there, watch for it
    /// to come. If it is the `last` step, `at` may be removed and made anew for it, too. It is not
    /// asked for others: the one above that, somebody's home as likely as not, is a busy one.
    fn step(&mut self, at: &Path, name: &OsStr, last: bool) -> io::Result<Option<fs::Metadata>> {
        let next = at.join(name);
        for _ in 0..MOST_LOOKS {
            let found = match fs::symlink_metadata(&next) {
                Ok(found) => found,
                Err(error) if is_absent(&error) => {
                    self.entries(at, Some(name))?;
                    if last {
                        self.entries_above(at)?;
                    }
                    // It may have come before it was awaited.
                    match fs::symlink_metadata(&next) {
                        Err(error) if is_absent(&error) => return Ok(None),
                        _ => continue,
                    }
                }
                Err(error) => return Err(error),
            };
            let asked = if found.is_dir() {
                OF_WAY
            } else if found.is_symlink() {
                OF_LINK
            } else {
                OF_FILE
            };
            match self.watch(&next, asked) {
                Ok(_) => {}
                // One to pass through but not to read. The directory it is in tells whether it
                // still is the same.
                Err(Errno::ACCESS) if found.is_dir() => self.entries(at, Some(name))?,
                Err(Errno::NOENT | Errno::NOTDIR) => continue,
                Err(error) => return Err(error.into()),
            }
            // What is watched is what was found, or it tells.
            let same = |now: fs::Metadata| (now.dev(), now.ino()) == (found.dev(), found.ino());
            if fs::symlink_metadata(&next).is_ok_and(same) {
                return Ok(Some(found));
            }
        }
        Err(io::ErrorKind::TimedOut.into())
    }

    /// Watch `name`, or all names, come and go in `directory`.
    fn entries(&mut self, directory: &Path, name: Option<&OsStr>) -> io::Result<()> {
        match self.watch(directory, OF_ENTRIES) {
            Ok(watched) => match name {
                Some(name) => {
                    watched.names.insert(name.to_owned());
                }
                None => watched.all = true,
            },
            // Its own watch told.
            Err(Errno::NOENT | Errno::NOTDIR) => {}
            Err(error) => return Err(error.into()),
        }
        Ok(())
    }

    /// Have the directory above tell that `directory` is removed. It tells so itself only once
    /// no program is in it any more, as somebody's shell may be.
    fn entries_above(&mut self, directory: &Path) -> io::Result<()> {
        match (directory.parent(), directory.file_name()) {
            (Some(above), Some(name)) => self.entries(above, Some(name)),
            _ => Ok(()),
        }
    }

    /// Have the system tell what is `asked` of what is at `path`, too.
    fn watch(&mut self, path: &Path, asked: WatchFlags) -> Result<&mut Watched, Errno> {
        let number = add_watch(self.system, path, asked | WatchFlags::MASK_ADD)?;
        // Asked of a link, the system would say it of what that leads to.
        let of = path.parent().filter(|_| asked == OF_LINK).unwrap_or(path);
        self.complete &= tells(of);
        let watched = self.watched.entry(number).or_insert_with(|| Watched {
            path: path.to_owned(),
            asked,
            all: false,
            names: BTreeSet::new(),
        });
        watched.asked |= asked;
        Ok(watched)
    }

    /// What was asked `before` of the one with this `number` and is not any more would still
    /// wake its thread.
    fn ask_less(&mut self, number: i32, before: WatchFlags) {
        if let Some(watched) = self.watched.get(&number)
            && !watched.asked.contains(before)
        {
            let same = add_watch(self.system, &watched.path, watched.asked);
            // Another one is in its place, which it tells or told; its watch may ask too little.
            self.complete &= same == Ok(number);
        }
    }
}

/// The steps of `path`, the first of them last.
fn parts(path: &Path) -> Vec<OsString> {
    let mut parts: Vec<_> = path
        .components()
        .filter(|part| matches!(part, Component::Normal(_) | Component::ParentDir))
        .map(|part| part.as_os_str().to_owned())
        .collect();
    parts.reverse();
    parts
}

fn is_absent(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
    )
}

/// Whether the file system at `path` is one on which every change goes through this system.
/// Others are changed by other machines or programs, or, layered ones, below what is watched.
fn tells(path: &Path) -> bool {
    /// The numbers of statfs(2).
    const KNOWN: [u32; 8] = [
        0x0000_ef53, // ext2, ext3, ext4
        0x5846_5342, // XFS
        0x9123_683e, // Btrfs
        0x0102_1994, // tmpfs
        0x8584_58f6, // ramfs
        0x2fc1_2fc1, // ZFS
        0xf2f5_2010, // F2FS
        0xca45_1a4e, // bcachefs
    ];
    rustix::fs::statfs(path).is_ok_and(|found| {
        // As signed as each architecture has it; the number itself has 32 bits.
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            clippy::unnecessary_cast
        )]
        let kind = found.f_type as u32;
        KNOWN.contains(&kind)
    })
}
