//! What the operating system does with files. The callers have checked and resolved the paths.
#![allow(clippy::disallowed_methods, clippy::disallowed_types)] // This is the way to it.

use std::ffi::OsString;
use std::fs::{File, FileType, Metadata, OpenOptions};
use std::io::{self, Read as _, Write as _};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

/// How many files and connections this process may have open. As Node, it first allows itself as
/// many as the system lets it, within reason.
#[cfg(unix)]
pub fn most_open() -> usize {
    use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};

    const REASON: u64 = 65_536;
    let limit = getrlimit(Resource::Nofile);
    let most = limit.maximum.unwrap_or(REASON).min(REASON);
    let current = limit.current.unwrap_or(REASON);
    let raised = Rlimit {
        current: Some(most),
        maximum: limit.maximum,
    };
    let is_raised = current < most && setrlimit(Resource::Nofile, raised).is_ok();
    usize::try_from(if is_raised { most } else { current }).unwrap_or(usize::MAX)
}

/// How many files and connections this process may have open. The system has no such number.
#[cfg(not(unix))]
pub const fn most_open() -> usize {
    65_536
}

/// What is known about a file, in the order of the first fields of Node's `Stats`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stat {
    /// `dev`, `mode`, `nlink`, `uid`, `gid`, `rdev`, `blksize`, `ino`, `size` and `blocks`.
    pub numbers: [u64; 10],
    /// Seconds and nanoseconds of the last access, modification and change, and of the birth.
    pub times: [(i64, u32); 4],
}

impl Stat {
    /// The size of a plain file; `None` for anything else.
    pub fn size_of_file(&self) -> Option<u64> {
        let [_, mode, .., size, _] = self.numbers;
        (mode & 0o170_000 == 0o100_000).then_some(size)
    }
}

/// `type`, `bsize`, `blocks`, `bfree`, `bavail`, `files` and `ffree` of a file system.
pub type Space = [u64; 7];

/// A file that is open.
pub type Handle = File;

/// How to open a file: the numbers of `open(2)`, on Windows those of its C library.
#[derive(Debug, Clone, Copy)]
pub struct Flags(pub i32);

#[cfg(unix)]
mod numbers {
    use rustix::fs::OFlags;

    pub const CREATE: u32 = OFlags::CREATE.bits();
    pub const EXCLUSIVE: u32 = OFlags::EXCL.bits();
    pub const TRUNCATE: u32 = OFlags::TRUNC.bits();
    pub const APPEND: u32 = OFlags::APPEND.bits();
    pub const NO_FOLLOW: u32 = OFlags::NOFOLLOW.bits();
}

#[cfg(not(unix))]
mod numbers {
    pub const CREATE: u32 = 256;
    pub const EXCLUSIVE: u32 = 1024;
    pub const TRUNCATE: u32 = 512;
    pub const APPEND: u32 = 8;
    pub const NO_FOLLOW: u32 = 0;
}

impl Flags {
    const fn has(self, bits: u32) -> bool {
        self.0.cast_unsigned() & bits != 0
    }

    pub const fn reads(self) -> bool {
        self.0 & 3 != 1
    }

    /// Whether anything can change by it.
    pub const fn changes(self) -> bool {
        use numbers::{APPEND, CREATE, TRUNCATE};
        self.0 & 3 != 0 || self.has(CREATE | TRUNCATE | APPEND) || self.makes_unnamed()
    }

    /// `O_TMPFILE` creates a file without being told to with `O_CREAT`.
    #[cfg(target_os = "linux")]
    const fn makes_unnamed(self) -> bool {
        let unnamed = rustix::fs::OFlags::TMPFILE.bits() & !rustix::fs::OFlags::DIRECTORY.bits();
        self.has(unnamed)
    }

    #[cfg(not(target_os = "linux"))]
    #[allow(clippy::unused_self)] // As on Linux.
    const fn makes_unnamed(self) -> bool {
        false
    }

    /// Whether it opens a link as such, or refuses it.
    pub const fn takes_links(self) -> bool {
        use numbers::{CREATE, EXCLUSIVE, NO_FOLLOW};
        self.has(NO_FOLLOW) || self.has(CREATE) && self.has(EXCLUSIVE)
    }
}

#[cfg(unix)]
pub fn open(path: &Path, flags: Flags, mode: u32) -> io::Result<File> {
    use rustix::fs::{Mode, OFlags};
    let flags = OFlags::from_bits_retain(flags.0.cast_unsigned()) | OFlags::CLOEXEC;
    #[allow(clippy::unnecessary_cast)] // Narrower on some systems.
    let mode = Mode::from_raw_mode(mode as rustix::fs::RawMode);
    let file = rustix::io::retry_on_intr(|| rustix::fs::open(path, flags, mode))?;
    Ok(file.into())
}

#[cfg(not(unix))]
pub fn open(path: &Path, flags: Flags, _mode: u32) -> io::Result<File> {
    let mut options = OpenOptions::new();
    let appends = flags.has(numbers::APPEND);
    let writes = flags.0 & 3 != 0;
    options
        .read(flags.reads())
        .write(writes && !appends)
        .append(appends)
        .truncate(flags.has(numbers::TRUNCATE) && !appends);
    if flags.has(numbers::CREATE) && flags.has(numbers::EXCLUSIVE) {
        options.create_new(true);
    } else {
        options.create(flags.has(numbers::CREATE));
    }
    options.open(path)
}

/// Whether reading the file may wait for another program, and that is not refused.
#[cfg(unix)]
pub fn may_wait(file: &File) -> bool {
    use std::os::unix::fs::FileTypeExt as _;
    let kind = file.metadata().map(|data| data.file_type());
    let waits = kind.is_ok_and(|k| k.is_fifo() || k.is_socket() || k.is_char_device());
    waits
        && rustix::fs::fcntl_getfl(file)
            .is_ok_and(|flags| !flags.contains(rustix::fs::OFlags::NONBLOCK))
}

#[cfg(not(unix))]
pub const fn may_wait(_file: &File) -> bool {
    false
}

/// Waits a moment for something to read. Whether there is, or an end or error.
#[cfg(unix)]
pub fn wait(file: &File) -> bool {
    use rustix::event::{PollFd, PollFlags, Timespec, poll};
    let moment = Timespec {
        tv_sec: 0,
        tv_nsec: 50_000_000,
    };
    let mut files = [PollFd::new(file, PollFlags::IN)];
    match poll(&mut files, Some(&moment)) {
        Ok(ready) => ready > 0,
        Err(error) => error != rustix::io::Errno::INTR,
    }
}

#[cfg(not(unix))]
pub const fn wait(_file: &File) -> bool {
    true
}

/// Reads once, at `position` or where the file stands.
pub fn read(mut file: &File, into: &mut [u8], position: Option<u64>) -> io::Result<usize> {
    again(|| match position {
        None => file.read(into),
        #[cfg(unix)]
        Some(at) => std::os::unix::fs::FileExt::read_at(file, into, at),
        #[cfg(not(unix))]
        Some(at) => keeping_place(file, || {
            std::os::windows::fs::FileExt::seek_read(file, into, at)
        }),
    })
}

/// Writes once, at `position` or where the file stands: how many bytes, which can be fewer.
pub fn write(mut file: &File, bytes: &[u8], position: Option<u64>) -> io::Result<usize> {
    again(|| match position {
        None => file.write(bytes),
        #[cfg(unix)]
        Some(at) => std::os::unix::fs::FileExt::write_at(file, bytes, at),
        #[cfg(not(unix))]
        Some(at) => keeping_place(file, || {
            std::os::windows::fs::FileExt::seek_write(file, bytes, at)
        }),
    })
}

fn again<T>(mut act: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    loop {
        match act() {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            done => return done,
        }
    }
}

/// Lets one thread at a time read or write a file where that needs more than one step.
#[cfg(unix)]
pub struct Turn;

#[cfg(unix)]
impl Turn {
    pub const fn new(_file: &File) -> Self {
        Self
    }

    #[allow(clippy::unused_self)] // As on Windows.
    pub const fn take(&self) -> Option<()> {
        None
    }
}

/// `None` for what has no places, such as a pipe: there one thread may wait to read while another
/// writes.
#[cfg(not(unix))]
pub struct Turn(Option<std::sync::Mutex<()>>);

#[cfg(not(unix))]
impl Turn {
    pub fn new(file: &File) -> Self {
        let has_places = file.metadata().is_ok_and(|data| data.is_file());
        Self(has_places.then(Default::default))
    }

    pub fn take(&self) -> Option<std::sync::MutexGuard<'_, ()>> {
        let turn = self.0.as_ref()?;
        Some(
            turn.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }
}

/// Reading at a place moves the file there on Windows, unlike elsewhere. Only for who has the
/// [`Turn`].
#[cfg(not(unix))]
fn keeping_place<T>(mut file: &File, act: impl FnOnce() -> io::Result<T>) -> io::Result<T> {
    use std::io::{Seek as _, SeekFrom};
    let place = file.stream_position();
    let done = act();
    if let Ok(place) = place {
        file.seek(SeekFrom::Start(place))?;
    }
    done
}

pub fn stat(path: &Path) -> io::Result<Stat> {
    std::fs::metadata(path).map(|data| facts(&data))
}

pub fn link_stat(path: &Path) -> io::Result<Stat> {
    std::fs::symlink_metadata(path).map(|data| facts(&data))
}

pub fn file_stat(file: &File) -> io::Result<Stat> {
    file.metadata().map(|data| facts(&data))
}

/// Seconds, rounded down, and nanoseconds since 1970.
fn since_1970(time: &io::Result<SystemTime>) -> (i64, u32) {
    let Ok(time) = time else {
        return (0, 0);
    };
    match time.duration_since(UNIX_EPOCH) {
        Ok(after) => (
            i64::try_from(after.as_secs()).unwrap_or(i64::MAX),
            after.subsec_nanos(),
        ),
        Err(before) => {
            let before = before.duration();
            let seconds = i64::try_from(before.as_secs()).map_or(i64::MIN, |seconds| -seconds);
            match before.subsec_nanos() {
                0 => (seconds, 0),
                part => (seconds.saturating_sub(1), 1_000_000_000 - part),
            }
        }
    }
}

#[cfg(unix)]
fn facts(data: &Metadata) -> Stat {
    use std::os::unix::fs::MetadataExt as _;
    let time = |seconds, nanos| (seconds, u32::try_from(nanos).unwrap_or(0));
    Stat {
        numbers: [
            data.dev(),
            data.mode().into(),
            data.nlink(),
            data.uid().into(),
            data.gid().into(),
            data.rdev(),
            data.blksize(),
            data.ino(),
            data.size(),
            data.blocks(),
        ],
        times: [
            time(data.atime(), data.atime_nsec()),
            time(data.mtime(), data.mtime_nsec()),
            time(data.ctime(), data.ctime_nsec()),
            since_1970(&data.created()),
        ],
    }
}

#[cfg(not(unix))]
fn facts(data: &Metadata) -> Stat {
    let kind = match kind_of(data.file_type()) {
        2 => 0o040_000,
        3 => 0o120_000,
        _ => 0o100_000,
    };
    let rights = if data.permissions().readonly() {
        0o444
    } else {
        0o666
    };
    let modified = since_1970(&data.modified());
    let size = data.len();
    Stat {
        numbers: [
            0,
            kind | rights,
            1,
            0,
            0,
            0,
            4096,
            0,
            size,
            size.div_ceil(512),
        ],
        times: [
            since_1970(&data.accessed()),
            modified,
            modified,
            since_1970(&data.created()),
        ],
    }
}

/// Node's number for a type of file (`UV_DIRENT_FILE` and so on).
fn kind_of(kind: FileType) -> u8 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileTypeExt as _;
        if kind.is_fifo() {
            return 4;
        } else if kind.is_socket() {
            return 5;
        } else if kind.is_char_device() {
            return 6;
        } else if kind.is_block_device() {
            return 7;
        }
    }
    if kind.is_file() {
        1
    } else if kind.is_dir() {
        2
    } else if kind.is_symlink() {
        3
    } else {
        0
    }
}

/// What is in a directory, by name, with the types of [`kind_of`].
pub fn list(path: &Path) -> io::Result<Vec<(OsString, u8)>> {
    let mut all = std::fs::read_dir(path)?
        .map(|entry| {
            let entry = entry?;
            Ok((entry.file_name(), entry.file_type().map_or(0, kind_of)))
        })
        .collect::<io::Result<Vec<_>>>()?;
    all.sort_by(|a, b| a.0.as_encoded_bytes().cmp(b.0.as_encoded_bytes()));
    Ok(all)
}

/// Whether this process may do what the bits of `mode` say (4 read, 2 write, 1 run, 0 see).
#[cfg(unix)]
pub fn access(path: &Path, mode: u32) -> io::Result<()> {
    use rustix::fs::Access;
    // (The type of the bits differs between systems.)
    let bits = [
        (4, Access::READ_OK),
        (2, Access::WRITE_OK),
        (1, Access::EXEC_OK),
    ];
    let wanted = bits.into_iter().filter(|(bit, _)| mode & bit != 0);
    Ok(rustix::fs::access(
        path,
        wanted.map(|(_, flag)| flag).collect(),
    )?)
}

#[cfg(not(unix))]
pub fn access(path: &Path, mode: u32) -> io::Result<()> {
    let data = std::fs::metadata(path)?;
    if mode & 2 != 0 && data.is_file() && data.permissions().readonly() {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(())
}

pub fn make_directory(path: &Path, mode: u32) -> io::Result<()> {
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, mode);
    #[cfg(not(unix))]
    let _ = mode;
    builder.create(path)
}

/// Creates `path` and the directories above that are missing. The first it made is so many
/// above `path`; `None` if all are there.
pub fn make_directories(path: &Path, mode: u32) -> io::Result<Option<usize>> {
    let mut first = None;
    let mut missing = Vec::new();
    for above in path.ancestors() {
        match make_directory(above, mode) {
            Ok(()) => {
                first = Some(missing.len());
                break;
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => missing.push(above),
            Err(_) if std::fs::metadata(above)?.is_dir() => break,
            Err(error) if missing.is_empty() => return Err(error),
            Err(_) => return Err(io::ErrorKind::NotADirectory.into()),
        }
    }
    for (above, path) in missing.into_iter().enumerate().rev() {
        match make_directory(path, mode) {
            Ok(()) => first = first.or(Some(above)),
            // Another program was faster.
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
    }
    Ok(first)
}

pub fn remove_directory(path: &Path) -> io::Result<()> {
    std::fs::remove_dir(path)
}

pub fn remove_file(path: &Path) -> io::Result<()> {
    // On Windows, a link to a directory is one to the system too, and removing it leaves alone what
    // it leads to.
    #[cfg(not(unix))]
    if std::fs::symlink_metadata(path)
        .is_ok_and(|data| std::os::windows::fs::FileTypeExt::is_symlink_dir(&data.file_type()))
    {
        return std::fs::remove_dir(path);
    }
    let result = std::fs::remove_file(path);
    // On macOS it is EPERM, as POSIX has it.
    #[cfg(unix)]
    if let Err(error) = &result
        && error.kind() == io::ErrorKind::PermissionDenied
        && std::fs::symlink_metadata(path).is_ok_and(|data| data.is_dir())
        && cfg!(target_os = "linux")
    {
        return Err(io::ErrorKind::IsADirectory.into());
    }
    result
}

/// Deletes a file, a link or a directory with all in it. Links are deleted, never followed: the
/// standard library goes down by opened directories, so that also holds when somebody replaces a
/// directory by a link meanwhile.
pub fn remove_all(path: &Path) -> io::Result<()> {
    if std::fs::symlink_metadata(path)?.is_dir() {
        std::fs::remove_dir_all(path)
    } else {
        remove_file(path)
    }
}

/// Writes a file at `before`, and gives it the name `path` once it is complete.
pub fn write_whole(before: &Path, path: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(directory) = path.parent() {
        std::fs::create_dir_all(directory)?;
    }
    let mut file = std::fs::File::create_new(before)?;
    let written = io::Write::write_all(&mut file, bytes);
    // (Windows gives no file another name that is open.)
    drop(file);
    let written = written.and_then(|()| rename(before, path));
    if written.is_err() {
        let _ = remove_file(before);
    }
    written
}

pub fn rename(from: &Path, to: &Path) -> io::Result<()> {
    std::fs::rename(from, to)
}

/// Another name for a file; for a link, that is one more link.
pub fn hard_link(from: &Path, to: &Path) -> io::Result<()> {
    std::fs::hard_link(from, to)
}

#[cfg(unix)]
pub fn symbolic_link(target: &Path, path: &Path, _to_directory: bool) -> io::Result<()> {
    std::os::unix::fs::symlink(target, path)
}

#[cfg(not(unix))]
pub fn symbolic_link(target: &Path, path: &Path, to_directory: bool) -> io::Result<()> {
    if to_directory {
        std::os::windows::fs::symlink_dir(target, path)
    } else {
        std::os::windows::fs::symlink_file(target, path)
    }
}

pub fn read_link(path: &Path) -> io::Result<OsString> {
    std::fs::read_link(path).map(Into::into)
}

/// How to copy a file.
#[derive(Debug, Clone, Copy)]
pub struct Copy {
    /// Not over a file that is there.
    pub exclusive: bool,
    /// Only by sharing the blocks.
    pub shared: bool,
}

/// Copies the bytes and the rights of a file.
pub fn copy(from: &Path, to: &Path, how: Copy) -> io::Result<()> {
    let mut source = File::open(from)?;
    let data = source.metadata()?;
    if data.is_dir() {
        return Err(io::ErrorKind::IsADirectory.into());
    }
    let mut options = OpenOptions::new();
    options.write(true).create(true).create_new(how.exclusive);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(
        &mut options,
        std::os::unix::fs::PermissionsExt::mode(&data.permissions()),
    );
    let mut target = options.open(to)?;
    let there = target.metadata()?;
    // Emptying the target would lose it all.
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if (there.dev(), there.ino()) == (data.dev(), data.ino()) {
            return Ok(());
        }
    }
    #[cfg(not(unix))]
    if std::fs::canonicalize(from)? == std::fs::canonicalize(to)? {
        return Ok(());
    }
    if there.is_file() {
        target.set_len(0)?;
    }
    if how.shared {
        share(&target, &source)?;
    } else {
        io::copy(&mut source, &mut target)?;
    }
    if there.is_file() {
        target.set_permissions(data.permissions())?;
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn share(target: &File, source: &File) -> io::Result<()> {
    Ok(rustix::fs::ioctl_ficlone(target, source)?)
}

#[cfg(not(target_os = "linux"))]
fn share(_target: &File, _source: &File) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}

/// What `chmod` acts on.
pub enum On<'a> {
    Path(&'a Path),
    /// The link itself.
    Link(&'a Path),
    File(&'a File),
}

#[cfg(unix)]
pub fn set_rights(on: &On<'_>, mode: u32) -> io::Result<()> {
    let rights = std::os::unix::fs::PermissionsExt::from_mode(mode);
    match on {
        On::Path(path) => std::fs::set_permissions(path, rights),
        On::File(file) => file.set_permissions(rights),
        On::Link(_) => Err(io::ErrorKind::Unsupported.into()),
    }
}

/// Windows has one right: to write.
#[cfg(not(unix))]
pub fn set_rights(on: &On<'_>, mode: u32) -> io::Result<()> {
    let readonly = mode & 0o200 == 0;
    match on {
        On::Path(path) => {
            let mut rights = std::fs::metadata(path)?.permissions();
            rights.set_readonly(readonly);
            std::fs::set_permissions(path, rights)
        }
        On::File(file) => {
            let mut rights = file.metadata()?.permissions();
            rights.set_readonly(readonly);
            file.set_permissions(rights)
        }
        On::Link(_) => Err(io::ErrorKind::Unsupported.into()),
    }
}

/// `None` leaves it.
#[cfg(unix)]
pub fn set_owner(on: &On<'_>, user: Option<u32>, group: Option<u32>) -> io::Result<()> {
    use std::os::unix::fs;
    match on {
        On::Path(path) => fs::chown(path, user, group),
        On::Link(path) => fs::lchown(path, user, group),
        On::File(file) => fs::fchown(file, user, group),
    }
}

/// Nothing happens, as in Node.
#[cfg(not(unix))]
pub fn set_owner(on: &On<'_>, _user: Option<u32>, _group: Option<u32>) -> io::Result<()> {
    match on {
        On::Path(path) => std::fs::metadata(path).map(drop),
        On::Link(path) => std::fs::symlink_metadata(path).map(drop),
        On::File(_) => Ok(()),
    }
}

/// Seconds since 1970 to whole microseconds, as Node has them: seconds and nanoseconds.
#[allow(clippy::cast_possible_truncation)] // Saturates.
fn moment(seconds: f64) -> (i64, i64) {
    let whole = seconds.floor();
    let micros = ((seconds - whole) * 1e6) as i64;
    (whole as i64, micros * 1000)
}

/// Sets the times of the last access and modification, in seconds.
#[cfg(unix)]
pub fn set_times(on: &On<'_>, accessed: f64, modified: f64) -> io::Result<()> {
    use rustix::fs::{AtFlags, CWD, Timespec, Timestamps, futimens, utimensat};
    let time = |seconds| {
        let (whole, part) = moment(seconds);
        #[allow(clippy::useless_conversion)] // Narrower on some systems.
        Timespec {
            tv_sec: whole.try_into().unwrap_or_default(),
            tv_nsec: part.try_into().unwrap_or_default(),
        }
    };
    let times = Timestamps {
        last_access: time(accessed),
        last_modification: time(modified),
    };
    match on {
        On::Path(path) => utimensat(CWD, *path, &times, AtFlags::empty())?,
        On::Link(path) => utimensat(CWD, *path, &times, AtFlags::SYMLINK_NOFOLLOW)?,
        On::File(file) => futimens(file, &times)?,
    }
    Ok(())
}

#[cfg(not(unix))]
pub fn set_times(on: &On<'_>, accessed: f64, modified: f64) -> io::Result<()> {
    use std::time::Duration;
    let time = |seconds| {
        let (seconds, nanos) = moment(seconds);
        let part = Duration::from_nanos(nanos.unsigned_abs());
        let whole = Duration::from_secs(seconds.unsigned_abs());
        let time = if seconds < 0 {
            UNIX_EPOCH.checked_sub(whole)
        } else {
            UNIX_EPOCH.checked_add(whole)
        };
        time.and_then(|time| time.checked_add(part))
            .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))
    };
    let times = std::fs::FileTimes::new()
        .set_accessed(time(accessed)?)
        .set_modified(time(modified)?);
    match on {
        On::Path(path) => to_set_times(path, 0)?.set_times(times),
        On::Link(path) => to_set_times(path, OPEN_REPARSE_POINT)?.set_times(times),
        On::File(file) => file.set_times(times),
    }
}

/// `FILE_FLAG_OPEN_REPARSE_POINT`: a link itself, not what it leads to.
#[cfg(not(unix))]
const OPEN_REPARSE_POINT: u32 = 0x0020_0000;

/// Opens a file or directory only to set its times.
#[cfg(not(unix))]
fn to_set_times(path: &Path, flags: u32) -> io::Result<File> {
    use std::os::windows::fs::OpenOptionsExt as _;
    const WRITE_ATTRIBUTES: u32 = 0x100;
    // `FILE_FLAG_BACKUP_SEMANTICS`, without which no directory is opened.
    const DIRECTORIES_TOO: u32 = 0x0200_0000;
    OpenOptions::new()
        .access_mode(WRITE_ATTRIBUTES)
        .custom_flags(DIRECTORIES_TOO | flags)
        .open(path)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[allow(
    clippy::cast_lossless,
    clippy::cast_sign_loss,
    clippy::unnecessary_cast
)] // The types differ between systems.
pub fn space(path: &Path) -> io::Result<Space> {
    let all = rustix::fs::statfs(path)?;
    Ok([
        all.f_type as u64,
        all.f_bsize as u64,
        all.f_blocks as u64,
        all.f_bfree as u64,
        all.f_bavail as u64,
        all.f_files as u64,
        all.f_ffree as u64,
    ])
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn space(_path: &Path) -> io::Result<Space> {
    Err(io::ErrorKind::Unsupported.into())
}

/// Standard input, output or error, as a file of its own that can be dropped.
#[cfg(unix)]
pub fn standard(number: i32) -> io::Result<File> {
    use std::os::fd::AsFd as _;
    let file = match number {
        0 => io::stdin().as_fd().try_clone_to_owned(),
        1 => io::stdout().as_fd().try_clone_to_owned(),
        _ => io::stderr().as_fd().try_clone_to_owned(),
    };
    file.map(Into::into)
}

#[cfg(not(unix))]
pub fn standard(number: i32) -> io::Result<File> {
    use std::os::windows::io::AsHandle as _;
    let file = match number {
        0 => io::stdin().as_handle().try_clone_to_owned(),
        1 => io::stdout().as_handle().try_clone_to_owned(),
        _ => io::stderr().as_handle().try_clone_to_owned(),
    };
    file.map(Into::into)
}

/// The number scripts know `file` by: the system's, where files have one. `next` is a free one.
#[cfg(unix)]
pub fn number(file: &File, _next: i32) -> i32 {
    use std::os::fd::AsRawFd as _;
    file.as_raw_fd()
}

#[cfg(not(unix))]
pub const fn number(_file: &File, next: i32) -> i32 {
    next
}

/// Node's number for `error` (`errno`).
#[cfg(unix)]
pub fn error_number(error: &io::Error) -> i32 {
    use rustix::io::Errno;
    if let Some(number) = error.raw_os_error() {
        return -number;
    }
    // Errors of the functions here, and of the standard library where it looks ahead.
    let known = match error.kind() {
        io::ErrorKind::NotFound => Errno::NOENT,
        io::ErrorKind::IsADirectory => Errno::ISDIR,
        io::ErrorKind::NotADirectory => Errno::NOTDIR,
        io::ErrorKind::InvalidInput => Errno::INVAL,
        io::ErrorKind::Interrupted => Errno::INTR,
        io::ErrorKind::BrokenPipe => Errno::PIPE,
        io::ErrorKind::Unsupported => Errno::NOTSUP,
        io::ErrorKind::NotConnected => Errno::NOTCONN,
        io::ErrorKind::ConnectionReset => Errno::CONNRESET,
        _ => return -4094,
    };
    -known.raw_os_error()
}

#[cfg(not(unix))]
pub fn error_number(error: &io::Error) -> i32 {
    // The numbers of `winerror.h` that files and sockets lead to.
    let by_number = match error.raw_os_error() {
        Some(2 | 3 | 15 | 123 | 126 | 161 | 203 | 267) => Some(-4058), // ENOENT
        Some(5 | 1314) => Some(-4048),                                 // EPERM
        Some(4 | 10024) => Some(-4066),                                // EMFILE
        Some(6) => Some(-4083),                                        // EBADF
        Some(32 | 33 | 231) => Some(-4082),                            // EBUSY
        Some(80 | 183) => Some(-4075),                                 // EEXIST
        Some(145) => Some(-4051),                                      // ENOTEMPTY
        Some(17) => Some(-4037),                                       // EXDEV
        Some(19) => Some(-4043),                                       // EROFS
        Some(39 | 112) => Some(-4055),                                 // ENOSPC
        Some(87 | 122 | 1464 | 4390) => Some(-4071),                   // EINVAL
        Some(109 | 232 | 233 | 10058) => Some(-4047),                  // EPIPE
        Some(206) => Some(-4064),                                      // ENAMETOOLONG
        Some(1 | 50 | 10045) => Some(-4049),                           // ENOTSUP
        Some(1921) => Some(-4067),                                     // ELOOP
        Some(10013) => Some(-4092),                                    // EACCES
        Some(10040) => Some(-4065),                                    // EMSGSIZE
        Some(10042) => Some(-4035),                                    // ENOPROTOOPT
        Some(10047) => Some(-4089),                                    // EAFNOSUPPORT
        Some(10048) => Some(-4091),                                    // EADDRINUSE
        Some(10049) => Some(-4090),                                    // EADDRNOTAVAIL
        Some(10050) => Some(-4063),                                    // ENETDOWN
        Some(10051 | 1231) => Some(-4062),                             // ENETUNREACH
        Some(10053 | 1236) => Some(-4079),                             // ECONNABORTED
        Some(10054 | 64) => Some(-4077),                               // ECONNRESET
        Some(10055) => Some(-4060),                                    // ENOBUFS
        Some(10056) => Some(-4069),                                    // EISCONN
        Some(10057) => Some(-4053),                                    // ENOTCONN
        Some(10060 | 121) => Some(-4039),                              // ETIMEDOUT
        Some(10061 | 1225) => Some(-4078),                             // ECONNREFUSED
        Some(10065 | 1232) => Some(-4073),                             // EHOSTUNREACH
        _ => None,
    };
    by_number.unwrap_or_else(|| match error.kind() {
        io::ErrorKind::NotFound => -4058,
        io::ErrorKind::PermissionDenied => -4048,
        io::ErrorKind::AlreadyExists => -4075,
        io::ErrorKind::IsADirectory => -4068,
        io::ErrorKind::NotADirectory => -4052,
        io::ErrorKind::InvalidInput => -4071,
        io::ErrorKind::Interrupted => -4072,
        io::ErrorKind::BrokenPipe => -4047,
        io::ErrorKind::Unsupported => -4049,
        io::ErrorKind::NotConnected => -4053,
        io::ErrorKind::ConnectionReset => -4077,
        _ => -4094,
    })
}
