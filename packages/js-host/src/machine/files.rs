//! What scripts do with files, each checked before it happens.
//!
//! Most calls act on what a path leads to, so that place is checked ([`Machine::reach`]). Those
//! that act on a link itself check where the link is ([`Machine::reach_entry`]): a link in an
//! open directory can be deleted wherever it leads.
//!
//! What takes time is a [`Task`], to be done at once or on another thread.
//!
//! A file that is open needs no more: opening it did. Only what changes the rights, owner or
//! times of a file goes by its place again, since a file open for reading allows that.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io::{self, IsTerminal as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use super::disk::{self, Handle, On, Turn};
use super::tasks::Task;
use super::terminal::{self, Raw};
use super::watch::{Watch, Watcher};
use super::{Failure, Machine};
use crate::access::{Denied, Need};
use crate::system::Stream;

/// At most as much is read at once from what may wait: what a pipe holds on Linux.
const PIPE: usize = 65536;

pub use disk::{Copy, Flags, Space, Stat, error_number};

/// The files that are open, by number.
#[derive(Default)]
pub struct OpenFiles {
    files: RefCell<BTreeMap<i32, Arc<OpenFile>>>,
    /// The standard ones among 0 to 2 that the script closed.
    closed: Cell<[bool; 3]>,
    /// The program ends: nobody waits for something to read any longer.
    ending: Arc<AtomicBool>,
    /// The terminals that give each key at once.
    raw: Arc<Mutex<Raw>>,
}

impl OpenFiles {
    /// The terminals that give each key at once.
    pub(super) fn terminals(&self) -> Arc<Mutex<Raw>> {
        Arc::clone(&self.raw)
    }

    fn raw(&self) -> MutexGuard<'_, Raw> {
        self.raw.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// An open file. It is closed when nothing uses it any longer.
pub struct OpenFile {
    file: Handle,
    /// Reading may have to wait for another program.
    may_wait: bool,
    /// Why its rights, owner and times cannot be set, if so.
    unchangeable: Option<Denied>,
    turn: Turn,
}

impl OpenFile {
    fn new(file: Handle, unchangeable: Option<Denied>) -> Self {
        Self {
            may_wait: disk::may_wait(&file),
            turn: Turn::new(&file),
            file,
            unchangeable,
        }
    }

    pub(super) const fn file(&self) -> &Handle {
        &self.file
    }

    fn read(&self, into: &mut [u8], position: Option<u64>) -> io::Result<usize> {
        let _turn = self.turn.take();
        disk::read(&self.file, into, position)
    }

    fn write(&self, bytes: &[u8], position: Option<u64>) -> io::Result<usize> {
        let _turn = self.turn.take();
        disk::write(&self.file, bytes, position)
    }
}

/// What came of [`Machine::read_small`].
pub enum SmallFile {
    /// So many bytes were read, which are all.
    Read(usize),
    /// The number of the open file.
    Open(i32),
}

/// What `chmod`, `chown` and `utimes` act on.
#[derive(Clone, Copy)]
pub enum Subject<'a> {
    /// What the path leads to.
    Path(&'a Path),
    /// The link itself.
    Link(&'a Path),
    /// An open file.
    Open(i32),
}

/// What to do with it.
#[derive(Clone, Copy)]
pub enum Change {
    Rights(u32),
    /// `None` leaves it.
    Owner(Option<u32>, Option<u32>),
    /// Seconds since 1970: last access and modification.
    Times(f64, f64),
}

impl Change {
    fn make(self, on: &On<'_>) -> io::Result<()> {
        match self {
            Self::Rights(mode) => disk::set_rights(on, mode),
            Self::Owner(user, group) => disk::set_owner(on, user, group),
            Self::Times(accessed, modified) => disk::set_times(on, accessed, modified),
        }
    }
}

/// Error 9, `EBADF`.
fn no_such_file() -> io::Error {
    io::Error::from_raw_os_error(if cfg!(windows) { 6 } else { 9 })
}

impl Machine {
    pub(super) fn on_path<T: Send + 'static>(
        &self,
        act: impl FnOnce() -> io::Result<T> + Send + 'static,
    ) -> Task<T> {
        Task::on_path(self.is_restricted(), act)
    }

    // ---------- By path ----------

    /// Opens a file, for [`Self::keep`]. Needs [`Need::Read`], [`Need::Write`] or both, as the
    /// flags say.
    pub fn open(&self, path: &Path, flags: Flags, mode: u32) -> Result<Task<OpenFile>, Failure> {
        let reach = |need| {
            if flags.takes_links() {
                self.reach_entry(need, path)
            } else {
                self.reach(need, path)
            }
        };
        let need = |need, is_needed: bool| is_needed.then(|| reach(need)).transpose();
        let to_read = need(Need::Read, flags.reads())?;
        let to_write = need(Need::Write, flags.changes())?;
        // The flags always ask for one.
        let real = to_write.or(to_read).ok_or_else(no_such_file)?;
        let unchangeable = self.reach(Need::Write, path).err();
        Ok(self.on_path(move || {
            let file = disk::open(&real, flags, mode)?;
            Ok(OpenFile::new(file, unchangeable))
        }))
    }

    /// Reads all of a small file into `into`. Any other, or one that cannot be read, stays open
    /// and gets a number. Needs [`Need::Read`], [`Need::Write`] or both, as the flags say.
    pub fn read_small(
        &self,
        path: &Path,
        flags: Flags,
        into: &mut [u8],
    ) -> Result<SmallFile, Failure> {
        let open = self.open(path, flags, 0)?.now()?;
        let size = disk::file_stat(&open.file)
            .ok()
            .and_then(|stat| stat.size_of_file());
        // One of no bytes may be made while it is read, as in `/proc`.
        if size.is_some_and(|size| size > 0 && size < into.len() as u64) {
            let mut length = 0;
            // Where it stands stays, for who has to start again.
            while let Ok(count) = open.read(&mut into[length..], Some(length as u64)) {
                if count == 0 {
                    return Ok(SmallFile::Read(length));
                }
                length += count;
                if length == into.len() {
                    break;
                }
            }
        }
        Ok(SmallFile::Open(self.keep(open)))
    }

    /// Gives an open file a number. Needs nothing: opening it did.
    pub fn keep(&self, open: OpenFile) -> i32 {
        let mut files = self.open.files.borrow_mut();
        // Not the numbers of the standard ones, also if they are closed.
        let next = files.keys().next_back().map_or(3, |last| last.max(&2) + 1);
        let number = disk::number(&open.file, next);
        files.insert(number, Arc::new(open));
        number
    }

    /// What is known about a file, or with `itself` about a link. Needs [`Need::Read`].
    pub fn stat(&self, path: &Path, itself: bool) -> Result<Task<Stat>, Failure> {
        Ok(if itself {
            let real = self.reach_entry(Need::Read, path)?;
            self.on_path(move || disk::link_stat(&real))
        } else {
            let real = self.reach(Need::Read, path)?;
            self.on_path(move || disk::stat(&real))
        })
    }

    /// Whether the process may use a file as `mode` says. Needs [`Need::Read`], and
    /// [`Need::Write`] to hear of writing.
    pub fn access(&self, path: &Path, mode: u32) -> Result<Task<()>, Failure> {
        let real = self.reach(Need::Read, path)?;
        if mode & 2 != 0 {
            self.reach(Need::Write, path)?;
        }
        Ok(self.on_path(move || disk::access(&real, mode)))
    }

    /// The names in a directory and Node's numbers for their types, by name. Needs
    /// [`Need::Read`].
    pub fn list(&self, path: &Path) -> Result<Task<Vec<(OsString, u8)>>, Failure> {
        let real = self.reach(Need::Read, path)?;
        Ok(self.on_path(move || disk::list(&real)))
    }

    /// Whether [`Self::watch`] can watch all below a directory at once. In a restricted run it
    /// may not: each directory is checked. Needs nothing.
    pub const fn watches_trees(&self) -> bool {
        Watcher::WATCHES_TREES && !self.is_restricted()
    }

    /// Calls `tell`, from another thread, when something changes in a file or directory, or with
    /// `whole` anywhere below it. Needs [`Need::Read`].
    pub fn watch(
        &self,
        path: &Path,
        whole: bool,
        tell: impl Fn() + Send + Sync + 'static,
    ) -> Result<Watch, Failure> {
        let real = self.reach(Need::Read, path)?;
        Ok(self.watcher.watch(&real, whole, tell)?)
    }

    /// What a link holds. Needs [`Need::Read`].
    pub fn read_link(&self, path: &Path) -> Result<Task<OsString>, Failure> {
        let real = self.reach_entry(Need::Read, path)?;
        Ok(self.on_path(move || disk::read_link(&real)))
    }

    /// The size of the file system a file is on. Needs [`Need::Read`].
    pub fn space(&self, path: &Path) -> Result<Task<Space>, Failure> {
        let real = self.reach(Need::Read, path)?;
        Ok(self.on_path(move || disk::space(&real)))
    }

    /// Creates a directory. Needs [`Need::Write`].
    pub fn make_directory(&self, path: &Path, mode: u32) -> Result<Task<()>, Failure> {
        let real = self.reach_entry(Need::Write, path)?;
        Ok(self.on_path(move || disk::make_directory(&real, mode)))
    }

    /// Creates a directory and those above that are missing. The first it made is so many above
    /// `path`; `None` if all are there. Needs [`Need::Write`].
    pub fn make_directories(&self, path: &Path, mode: u32) -> Result<Task<Option<usize>>, Failure> {
        let real = self.reach(Need::Write, path)?;
        Ok(self.on_path(move || disk::make_directories(&real, mode)))
    }

    /// Deletes an empty directory. Needs [`Need::Write`].
    pub fn remove_directory(&self, path: &Path) -> Result<Task<()>, Failure> {
        let real = self.reach_entry(Need::Write, path)?;
        Ok(self.on_path(move || disk::remove_directory(&real)))
    }

    /// Deletes a file or a link. Needs [`Need::Write`].
    pub fn remove_file(&self, path: &Path) -> Result<Task<()>, Failure> {
        let real = self.reach_entry(Need::Write, path)?;
        Ok(self.on_path(move || disk::remove_file(&real)))
    }

    /// Deletes a file, a link or a directory with all in it, and follows no link. Needs
    /// [`Need::Write`].
    pub fn remove_all(&self, path: &Path) -> Result<Task<()>, Failure> {
        // `link/` would be the directory.
        let named = path.components().as_path();
        let real = self.reach_entry(Need::Write, named)?;
        let bytes = path.as_os_str().as_encoded_bytes();
        let dotted = bytes.ends_with(b"/.") || bytes.ends_with(b"\\.") && cfg!(windows);
        if dotted || named.file_name().is_none() {
            // `.`, `..` and `/`.
            return Err(io::Error::from(io::ErrorKind::InvalidInput).into());
        }
        let must_be_directory = named.as_os_str().len() != bytes.len();
        Ok(self.on_path(move || {
            if must_be_directory && disk::read_link(&real).is_ok() {
                return Err(io::ErrorKind::NotADirectory.into());
            }
            disk::remove_all(&real)
        }))
    }

    /// Whether a file may be written. Needs [`Need::Write`].
    pub fn may_write(&self, path: &Path) -> Result<(), Failure> {
        self.reach(Need::Write, path)?;
        Ok(())
    }

    /// Writes a new file, and the directories above it that are missing. Nobody sees half of it
    /// under its name. Needs [`Need::Write`].
    pub fn write_whole(&self, path: &Path, bytes: &[u8]) -> Result<(), Failure> {
        let real = self.reach(Need::Write, path)?;
        let mut before = path.as_os_str().to_owned();
        before.push(".tmp");
        let before = self.reach(Need::Write, Path::new(&before))?;
        Ok(disk::write_whole(&before, &real, bytes)?)
    }

    /// Gives a file, link or directory another name. Needs [`Need::Read`] and [`Need::Write`] for
    /// the old one, since it could be read under the new, and [`Need::Write`] for the new one.
    pub fn rename(&self, from: &Path, to: &Path) -> Result<Task<()>, Failure> {
        self.reach_entry(Need::Read, from)?;
        let from = self.reach_entry(Need::Write, from)?;
        let to = self.reach_entry(Need::Write, to)?;
        Ok(self.on_path(move || disk::rename(&from, &to)))
    }

    /// Gives a file one more name. Needs [`Need::Read`] and [`Need::Write`] for the file: the new
    /// name may be in a place where those are open, and it is the same file. Needs
    /// [`Need::Write`] for the new one.
    pub fn hard_link(&self, from: &Path, to: &Path) -> Result<Task<()>, Failure> {
        self.reach_entry(Need::Read, from)?;
        let from = self.reach_entry(Need::Write, from)?;
        let to = self.reach_entry(Need::Write, to)?;
        Ok(self.on_path(move || disk::hard_link(&from, &to)))
    }

    /// Creates a link to `target`, which matters on Windows if it is a directory. Needs
    /// [`Need::Write`] for the link, and nothing for what it leads to: that is safe only because
    /// every use of a path is checked where it leads.
    pub fn symbolic_link(
        &self,
        target: &Path,
        path: &Path,
        dir: bool,
    ) -> Result<Task<()>, Failure> {
        let real = self.reach_entry(Need::Write, path)?;
        let target = target.to_path_buf();
        Ok(self.on_path(move || disk::symbolic_link(&target, &real, dir)))
    }

    /// Copies a file. Needs [`Need::Read`] for it and [`Need::Write`] for the copy.
    pub fn copy(&self, from: &Path, to: &Path, how: Copy) -> Result<Task<()>, Failure> {
        let from = self.reach(Need::Read, from)?;
        let to = if how.exclusive {
            self.reach_entry(Need::Write, to)?
        } else {
            self.reach(Need::Write, to)?
        };
        Ok(self.on_path(move || disk::copy(&from, &to, how)))
    }

    /// Changes the rights, owner or times of a file. Needs [`Need::Write`], also for a file that
    /// is open for reading.
    pub fn change(&self, subject: Subject<'_>, change: Change) -> Result<Task<()>, Failure> {
        Ok(match subject {
            Subject::Path(path) => {
                let real = self.reach(Need::Write, path)?;
                self.on_path(move || change.make(&On::Path(&real)))
            }
            Subject::Link(path) => {
                let real = self.reach_entry(Need::Write, path)?;
                self.on_path(move || change.make(&On::Link(&real)))
            }
            Subject::Open(number) => {
                let open = self.opened(number)?;
                if let Some(denied) = &open.unchangeable {
                    return Err(denied.clone().into());
                }
                Task::on_open(move || change.make(&On::File(&open.file)))
            }
        })
    }

    // ---------- Open files ----------

    /// The file with a number; the standard ones when they are first used.
    fn opened(&self, number: i32) -> io::Result<Arc<OpenFile>> {
        if let Some(open) = self.open.files.borrow().get(&number) {
            return Ok(Arc::clone(open));
        }
        let at = usize::try_from(number).map_err(|_| no_such_file())?;
        if self.open.closed.get().get(at) != Some(&false) {
            return Err(no_such_file());
        }
        let file = disk::standard(number)?;
        let unchangeable = (!self.permits(Need::Write, None)).then(|| Denied {
            need: Need::Write,
            path: None,
            opening: Some(PathBuf::from("*")),
            port: None,
            by_settings: self.by_settings(),
        });
        let open = Arc::new(OpenFile::new(file, unchangeable));
        let mut files = self.open.files.borrow_mut();
        files.insert(number, Arc::clone(&open));
        Ok(open)
    }

    /// Another handle of an open file, for a program that is started with it.
    pub(super) fn copy_of(&self, number: i32) -> io::Result<Handle> {
        self.opened(number)?.file().try_clone()
    }

    /// Closes a file: from now on nothing finds it, and it is closed once nothing uses it. Needs
    /// nothing.
    pub fn close(&self, number: i32) -> io::Result<Task<()>> {
        let file = self.open.files.borrow_mut().remove(&number);
        let known = file.is_some();
        // The standard ones stay open for the rest of the program.
        let mut closed = self.open.closed.get();
        let standard = usize::try_from(number)
            .ok()
            .and_then(|at| closed.get_mut(at));
        let known = standard.map_or(known, |closed| !std::mem::replace(closed, true));
        self.open.closed.set(closed);
        if !known {
            return Err(no_such_file());
        }
        Ok(Task::on_open(move || {
            drop(file);
            Ok(())
        }))
    }

    /// Whether reading an open file may wait for another program. Needs nothing.
    pub fn may_wait(&self, number: i32) -> io::Result<bool> {
        self.opened(number).map(|open| open.may_wait)
    }

    /// Waits a moment until an open file has something to read, or its end: whether it has. Needs
    /// nothing.
    pub fn wait_for(&self, number: i32) -> io::Result<bool> {
        self.opened(number).map(|open| disk::wait(&open.file))
    }

    /// Reads once from an open file, at `position` or where it stands. Needs nothing: opening it
    /// did.
    pub fn read_open(
        &self,
        number: i32,
        into: &mut [u8],
        position: Option<u64>,
    ) -> io::Result<usize> {
        self.opened(number)?.read(into, position)
    }

    /// [`Self::read_open`] of up to `length` bytes as a task, which also waits for them, and how
    /// many bytes it can hold: 0 for what may wait. It ends early, and reads nothing, when `quit`
    /// is set. Needs nothing.
    pub fn read_open_later(
        &self,
        number: i32,
        length: usize,
        position: Option<u64>,
        quit: Arc<AtomicBool>,
    ) -> io::Result<(usize, Task<Vec<u8>>)> {
        let open = self.opened(number)?;
        let ending = Arc::clone(&self.open.ending);
        let (length, weight) = if open.may_wait {
            // It gives what it has. What waits for it must not keep back other work, which may
            // be what writes to it.
            (length.min(PIPE), 0)
        } else {
            (length, length)
        };
        let task = Task::on_open(move || {
            while open.may_wait && !disk::wait(&open.file) {
                if ending.load(Ordering::Relaxed) || quit.load(Ordering::Relaxed) {
                    return Err(io::ErrorKind::Interrupted.into());
                }
            }
            let mut bytes = vec![0; length];
            let count = open.read(&mut bytes, position)?;
            bytes.truncate(count);
            bytes.shrink_to_fit();
            Ok(bytes)
        });
        Ok((weight, task))
    }

    /// Whether an open file is a terminal. Needs nothing.
    pub fn is_terminal(&self, number: i32) -> bool {
        match number {
            0..=2 => self.system.is_terminal(number),
            _ => self
                .opened(number)
                .is_ok_and(|open| open.file.is_terminal()),
        }
    }

    /// Columns and rows of a terminal. Needs nothing.
    pub fn terminal_size(&self, number: i32) -> io::Result<(u16, u16)> {
        terminal::size(self.opened(number)?.file())
    }

    /// Whether a terminal gives each key at once from now on. Needs nothing: it is a file that is
    /// open.
    pub fn set_raw(&self, number: i32, is_raw: bool) -> io::Result<()> {
        let open = self.opened(number)?;
        if is_raw && open.file().is_terminal() {
            self.signals.guard();
        }
        self.open.raw().set(number, &open, is_raw)
    }

    /// Makes the terminals what they were before. Needs nothing.
    pub fn restore_terminals(&self) {
        drop(std::mem::take(&mut *self.open.raw()));
    }

    /// Lets the tasks end that wait for something to read. Needs nothing.
    pub fn end_waiting(&self) {
        self.open.ending.store(true, Ordering::Relaxed);
    }

    /// Writes once to an open file, at `position` or where it stands: how many bytes, which can
    /// be fewer. Needs nothing: opening it did.
    pub fn write_open(
        &self,
        number: i32,
        bytes: &[u8],
        position: Option<u64>,
    ) -> io::Result<usize> {
        let open = self.opened(number)?;
        // In line with what `console` writes.
        let stream = match number {
            1 => Stream::Out,
            2 => Stream::Err,
            _ => return open.write(bytes, position),
        };
        if position.is_some() {
            return open.write(bytes, position);
        }
        self.write(stream, bytes)?;
        Ok(bytes.len())
    }

    /// [`Self::write_open`] as a task, which is made when the bytes are there. Needs nothing:
    /// opening it did.
    pub fn write_open_later(
        &self,
        number: i32,
        position: Option<u64>,
    ) -> io::Result<impl FnOnce(Vec<u8>) -> Task<usize> + use<>> {
        let open = self.opened(number)?;
        Ok(move |bytes: Vec<u8>| Task::on_open(move || open.write(&bytes, position)))
    }

    /// Whether what is written there has to be written at once, to stay in line with
    /// `console`. Needs nothing.
    #[must_use]
    pub const fn is_written_at_once(number: i32, position: Option<u64>) -> bool {
        (number == 1 || number == 2) && position.is_none()
    }

    /// What is known about an open file. Needs nothing: opening it did.
    pub fn stat_open(&self, number: i32) -> io::Result<Task<Stat>> {
        let open = self.opened(number)?;
        Ok(Task::on_open(move || disk::file_stat(&open.file)))
    }

    /// Waits until an open file is on the disk, with or without what is not needed to read it.
    /// Needs nothing: opening it did.
    pub fn sync_open(&self, number: i32, data_only: bool) -> io::Result<Task<()>> {
        let open = self.opened(number)?;
        Ok(Task::on_open(move || {
            if data_only {
                open.file.sync_data()
            } else {
                open.file.sync_all()
            }
        }))
    }

    /// Cuts or extends an open file. Needs nothing: opening it for writing did.
    pub fn cut_open(&self, number: i32, length: u64) -> io::Result<Task<()>> {
        let open = self.opened(number)?;
        Ok(Task::on_open(move || open.file.set_len(length)))
    }
}
