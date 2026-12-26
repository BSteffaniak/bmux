//! What scripts do with files, each checked before it happens.
//!
//! Most calls act on what a path leads to, so that place is checked ([`Machine::reach`]). Those
//! that act on a link itself check where the link is ([`Machine::reach_entry`]): a link in an
//! open directory can be deleted wherever it leads.
//!
//! A file that is open needs no more: opening it did. Only what changes the rights, owner or
//! times of a file goes by its place again, since a file open for reading allows that.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use super::disk::{self, Handle, On};
use super::{Failure, Machine};
use crate::access::{Denied, Need};
use crate::system::Stream;

pub use disk::{Copy, Flags, Space, Stat, error_number};

/// The files that are open, by number.
#[derive(Default)]
pub struct OpenFiles {
    files: RefCell<BTreeMap<i32, Rc<OpenFile>>>,
    /// The standard ones among 0 to 2 that the script closed.
    closed: Cell<[bool; 3]>,
}

struct OpenFile {
    file: Handle,
    /// Reading may have to wait for another program.
    may_wait: bool,
    /// Why its rights, owner and times cannot be set, if so.
    unchangeable: Option<Denied>,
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

/// Error 9, `EBADF`.
fn no_such_file() -> io::Error {
    io::Error::from_raw_os_error(if cfg!(windows) { 6 } else { 9 })
}

impl Machine {
    // ---------- By path ----------

    /// Opens a file and gives it a number. Needs [`Need::Read`], [`Need::Write`] or both, as the
    /// flags say.
    pub fn open(&self, path: &Path, flags: Flags, mode: u32) -> Result<i32, Failure> {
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
        let file = disk::open(&real, flags, mode)?;
        let open = OpenFile {
            may_wait: disk::may_wait(&file),
            file,
            unchangeable: self.reach(Need::Write, path).err(),
        };
        let mut files = self.open.files.borrow_mut();
        // Not the numbers of the standard ones, also if they are closed.
        let next = files.keys().next_back().map_or(3, |last| last.max(&2) + 1);
        let number = disk::number(&open.file, next);
        files.insert(number, Rc::new(open));
        Ok(number)
    }

    /// What is known about a file, or with `itself` about a link. Needs [`Need::Read`].
    pub fn stat(&self, path: &Path, itself: bool) -> Result<Stat, Failure> {
        Ok(if itself {
            disk::link_stat(&self.reach_entry(Need::Read, path)?)?
        } else {
            disk::stat(&self.reach(Need::Read, path)?)?
        })
    }

    /// Whether the process may use a file as `mode` says. Needs [`Need::Read`], and
    /// [`Need::Write`] to hear of writing.
    pub fn access(&self, path: &Path, mode: u32) -> Result<(), Failure> {
        let real = self.reach(Need::Read, path)?;
        if mode & 2 != 0 {
            self.reach(Need::Write, path)?;
        }
        Ok(disk::access(&real, mode)?)
    }

    /// The names in a directory and Node's numbers for their types, by name. Needs
    /// [`Need::Read`].
    pub fn list(&self, path: &Path) -> Result<Vec<(OsString, u8)>, Failure> {
        Ok(disk::list(&self.reach(Need::Read, path)?)?)
    }

    /// What a link holds. Needs [`Need::Read`].
    pub fn read_link(&self, path: &Path) -> Result<OsString, Failure> {
        Ok(disk::read_link(&self.reach_entry(Need::Read, path)?)?)
    }

    /// The size of the file system a file is on. Needs [`Need::Read`].
    pub fn space(&self, path: &Path) -> Result<Space, Failure> {
        Ok(disk::space(&self.reach(Need::Read, path)?)?)
    }

    /// Creates a directory. Needs [`Need::Write`].
    pub fn make_directory(&self, path: &Path, mode: u32) -> Result<(), Failure> {
        let real = self.reach_entry(Need::Write, path)?;
        Ok(disk::make_directory(&real, mode)?)
    }

    /// Creates a directory and those above that are missing. The first it made is so many above
    /// `path`; `None` if all are there. Needs [`Need::Write`].
    pub fn make_directories(&self, path: &Path, mode: u32) -> Result<Option<usize>, Failure> {
        let real = self.reach(Need::Write, path)?;
        Ok(disk::make_directories(&real, mode)?)
    }

    /// Deletes an empty directory. Needs [`Need::Write`].
    pub fn remove_directory(&self, path: &Path) -> Result<(), Failure> {
        let real = self.reach_entry(Need::Write, path)?;
        Ok(disk::remove_directory(&real)?)
    }

    /// Deletes a file or a link. Needs [`Need::Write`].
    pub fn remove_file(&self, path: &Path) -> Result<(), Failure> {
        let real = self.reach_entry(Need::Write, path)?;
        Ok(disk::remove_file(&real)?)
    }

    /// Deletes a file, a link or a directory with all in it, and follows no link. Needs
    /// [`Need::Write`].
    pub fn remove_all(&self, path: &Path) -> Result<(), Failure> {
        // `link/` would be the directory.
        let named = path.components().as_path();
        let real = self.reach_entry(Need::Write, named)?;
        let bytes = path.as_os_str().as_encoded_bytes();
        let dotted = bytes.ends_with(b"/.") || bytes.ends_with(b"\\.") && cfg!(windows);
        if dotted || named.file_name().is_none() {
            // `.`, `..` and `/`.
            return Err(io::Error::from(io::ErrorKind::InvalidInput).into());
        }
        if named.as_os_str().len() != bytes.len() && disk::read_link(&real).is_ok() {
            return Err(io::Error::from(io::ErrorKind::NotADirectory).into());
        }
        Ok(disk::remove_all(&real)?)
    }

    /// Gives a file, link or directory another name. Needs [`Need::Read`] and [`Need::Write`] for
    /// the old one, since it could be read under the new, and [`Need::Write`] for the new one.
    pub fn rename(&self, from: &Path, to: &Path) -> Result<(), Failure> {
        self.reach_entry(Need::Read, from)?;
        let from = self.reach_entry(Need::Write, from)?;
        let to = self.reach_entry(Need::Write, to)?;
        Ok(disk::rename(&from, &to)?)
    }

    /// Gives a file one more name. Needs [`Need::Read`] and [`Need::Write`] for the file: the new
    /// name may be in a place where those are open, and it is the same file. Needs
    /// [`Need::Write`] for the new one.
    pub fn hard_link(&self, from: &Path, to: &Path) -> Result<(), Failure> {
        self.reach_entry(Need::Read, from)?;
        let from = self.reach_entry(Need::Write, from)?;
        let to = self.reach_entry(Need::Write, to)?;
        Ok(disk::hard_link(&from, &to)?)
    }

    /// Creates a link to `target`, which matters on Windows if it is a directory. Needs
    /// [`Need::Write`] for the link, and nothing for what it leads to: that is safe only because
    /// every use of a path is checked where it leads.
    pub fn symbolic_link(&self, target: &Path, path: &Path, dir: bool) -> Result<(), Failure> {
        let real = self.reach_entry(Need::Write, path)?;
        Ok(disk::symbolic_link(target, &real, dir)?)
    }

    /// Copies a file. Needs [`Need::Read`] for it and [`Need::Write`] for the copy.
    pub fn copy(&self, from: &Path, to: &Path, how: Copy) -> Result<(), Failure> {
        let from = self.reach(Need::Read, from)?;
        let to = if how.exclusive {
            self.reach_entry(Need::Write, to)?
        } else {
            self.reach(Need::Write, to)?
        };
        Ok(disk::copy(&from, &to, how)?)
    }

    /// Changes the rights, owner or times of a file. Needs [`Need::Write`], also for a file that
    /// is open for reading.
    pub fn change(&self, subject: Subject<'_>, change: Change) -> Result<(), Failure> {
        let (real, open);
        let on = match subject {
            Subject::Path(path) => {
                real = self.reach(Need::Write, path)?;
                On::Path(&real)
            }
            Subject::Link(path) => {
                real = self.reach_entry(Need::Write, path)?;
                On::Link(&real)
            }
            Subject::Open(number) => {
                open = self.opened(number)?;
                if let Some(denied) = &open.unchangeable {
                    return Err(denied.clone().into());
                }
                On::File(&open.file)
            }
        };
        Ok(match change {
            Change::Rights(mode) => disk::set_rights(&on, mode),
            Change::Owner(user, group) => disk::set_owner(&on, user, group),
            Change::Times(accessed, modified) => disk::set_times(&on, accessed, modified),
        }?)
    }

    // ---------- Open files ----------

    /// The file with a number; the standard ones when they are first used.
    fn opened(&self, number: i32) -> io::Result<Rc<OpenFile>> {
        if let Some(open) = self.open.files.borrow().get(&number) {
            return Ok(Rc::clone(open));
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
            by_settings: self.by_settings(),
        });
        let open = Rc::new(OpenFile {
            may_wait: disk::may_wait(&file),
            file,
            unchangeable,
        });
        let mut files = self.open.files.borrow_mut();
        files.insert(number, Rc::clone(&open));
        Ok(open)
    }

    /// Closes a file. Needs nothing.
    pub fn close(&self, number: i32) -> io::Result<()> {
        let known = self.open.files.borrow_mut().remove(&number).is_some();
        // The standard ones stay open for the rest of the program.
        let mut closed = self.open.closed.get();
        let standard = usize::try_from(number)
            .ok()
            .and_then(|at| closed.get_mut(at));
        let known = standard.map_or(known, |closed| !std::mem::replace(closed, true));
        self.open.closed.set(closed);
        if known { Ok(()) } else { Err(no_such_file()) }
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
        disk::read(&self.opened(number)?.file, into, position)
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
            _ => return disk::write(&open.file, bytes, position),
        };
        if position.is_some() {
            return disk::write(&open.file, bytes, position);
        }
        self.write(stream, bytes)?;
        Ok(bytes.len())
    }

    /// What is known about an open file. Needs nothing: opening it did.
    pub fn stat_open(&self, number: i32) -> io::Result<Stat> {
        disk::file_stat(&self.opened(number)?.file)
    }

    /// Waits until an open file is on the disk, with or without what is not needed to read it.
    /// Needs nothing: opening it did.
    pub fn sync_open(&self, number: i32, data_only: bool) -> io::Result<()> {
        let open = self.opened(number)?;
        if data_only {
            open.file.sync_data()
        } else {
            open.file.sync_all()
        }
    }

    /// Cuts or extends an open file. Needs nothing: opening it for writing did.
    pub fn cut_open(&self, number: i32, length: u64) -> io::Result<()> {
        self.opened(number)?.file.set_len(length)
    }
}
