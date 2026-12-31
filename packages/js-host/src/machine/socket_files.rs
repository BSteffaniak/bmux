//! Sockets that have a path in the file system, as Unix has them.
//!
//! What a restricted run may reach is found out by the path, and the system is then asked by a
//! path again: in between, somebody could put a link in the place of the socket or of a directory
//! above it. So the socket (or for a server, its directory) is opened first without following a
//! link, and is used only if it turns out to be where it should be. Linux then reaches the very
//! thing that was opened, under `/proc/self/fd`. Where there is no such way, it is looked at once
//! more afterwards.

use std::ffi::{OsStr, OsString};
use std::io;
use std::os::fd::{AsRawFd as _, OwnedFd};
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::path::{Path, PathBuf};

use rustix::fs::{AtFlags, FileType, Mode, OFlags, Stat};
use rustix::io::Errno;
use socket2::{Domain, SockAddr, Socket, Type};

use super::sockets::Modes;

/// The bytes that a path may have.
pub const LONGEST: usize = if cfg!(any(target_os = "linux", target_os = "android")) {
    108
} else {
    104
};
/// Whether files can be opened only to name them, and are then found under `/proc/self/fd`.
const HAS_NUMBERS: bool = cfg!(any(target_os = "linux", target_os = "android"));

#[cfg(any(target_os = "linux", target_os = "android"))]
const NAMED_ONLY: OFlags = OFlags::PATH;
#[cfg(not(any(target_os = "linux", target_os = "android")))]
const NAMED_ONLY: OFlags = OFlags::RDONLY;

/// What the system says to who connects to a file that is no socket.
const NO_SOCKET: Errno = if cfg!(any(target_os = "linux", target_os = "android")) {
    Errno::CONNREFUSED
} else {
    Errno::NOTSOCK
};

/// Whether `path` names a file, and not a socket that is only known to Linux (`\0name`).
pub fn is_file(path: &Path) -> bool {
    path.as_os_str().as_bytes().first() != Some(&0)
}

fn invalid() -> io::Error {
    Errno::INVAL.into()
}

fn socket_to(path: &OsStr) -> io::Result<(Socket, SockAddr)> {
    let address = SockAddr::unix(path).map_err(|_| invalid())?;
    let socket = Socket::new(Domain::UNIX, Type::STREAM, None)?;
    socket.set_nonblocking(true)?;
    Ok((socket, address))
}

/// Connects. The system does that at once or not at all.
fn connect_at(path: &OsStr) -> io::Result<Socket> {
    let (socket, address) = socket_to(path)?;
    socket.connect(&address)?;
    Ok(socket)
}

fn is_same(one: &Stat, other: &Stat) -> bool {
    (one.st_dev, one.st_ino) == (other.st_dev, other.st_ino)
}

fn is_socket(stat: &Stat) -> bool {
    FileType::from_raw_mode(stat.st_mode) == FileType::Socket
}

/// What names an open file for as long as it is open.
fn numbered(file: &OwnedFd) -> OsString {
    format!("/proc/self/fd/{}", file.as_raw_fd()).into()
}

/// Where an open file is. `None` if the system does not say.
#[cfg(not(target_vendor = "apple"))]
fn place_of(file: &OwnedFd) -> Option<PathBuf> {
    if !HAS_NUMBERS {
        return None;
    }
    let place = rustix::fs::readlink(numbered(file), Vec::new()).ok()?;
    Some(OsString::from_vec(place.into_bytes()).into())
}

/// Where an open file is. `None` if the system does not say.
#[cfg(target_vendor = "apple")]
fn place_of(file: &OwnedFd) -> Option<PathBuf> {
    let place = rustix::fs::getpath(file).ok()?;
    Some(OsString::from_vec(place.into_bytes()).into())
}

/// Whether `path` leads to no other place.
fn is_real(path: &Path) -> bool {
    crate::system::real_path(path).is_ok_and(|real| real == path)
}

/// Whether what was opened at `path`, which had no links, is there. An error if it is gone.
fn is_there(file: &OwnedFd, path: &Path) -> io::Result<bool> {
    let Some(place) = place_of(file) else {
        let now = rustix::fs::lstat(path)?;
        return Ok(is_real(path) && is_same(&now, &rustix::fs::fstat(file)?));
    };
    if place == path {
        return Ok(true);
    }
    // So Linux names what was deleted since.
    if place.as_os_str().as_bytes().strip_suffix(b" (deleted)") == Some(path.as_os_str().as_bytes())
    {
        return Err(Errno::NOENT.into());
    }
    Ok(false)
}

/// Connects to the socket at `path`. `None` if `path` should have no links (`is_checked`), and
/// leads to another place by now.
pub fn connect(path: &Path, is_checked: bool) -> io::Result<Option<Socket>> {
    if !is_file(path) {
        return connect_at(path.as_os_str()).map(Some);
    }
    if !HAS_NUMBERS {
        return connect_and_look(path, is_checked);
    }
    let mut flags = NAMED_ONLY | OFlags::CLOEXEC;
    if is_checked {
        flags |= OFlags::NOFOLLOW;
    }
    let file = rustix::fs::open(path, flags, Mode::empty())?;
    if place_of(&file).is_none() {
        return connect_and_look(path, is_checked);
    }
    if is_checked && !is_there(&file, path)? {
        return Ok(None);
    }
    if !is_socket(&rustix::fs::fstat(&file)?) {
        return Err(NO_SOCKET.into());
    }
    connect_at(&numbered(&file)).map(Some)
}

/// [`connect`] where an open file cannot be connected to: it is looked at before and after. Nothing
/// was sent if it was another. (Who changes it twice in that time, there and back, is not noticed.)
fn connect_and_look(path: &Path, is_checked: bool) -> io::Result<Option<Socket>> {
    if !is_checked {
        return connect_at(path.as_os_str()).map(Some);
    }
    let before = rustix::fs::lstat(path)?;
    if !is_socket(&before) {
        return Err(NO_SOCKET.into());
    }
    let socket = connect_at(path.as_os_str())?;
    let is_it = is_same(&before, &rustix::fs::lstat(path)?) && is_real(path);
    Ok(is_it.then_some(socket))
}

/// The file that a server made. It goes with this, if it is still there.
#[derive(Debug)]
pub struct Made {
    directory: OwnedFd,
    name: OsString,
    file: Stat,
}

impl Made {
    /// The file `name` in `directory`, if it is a socket.
    fn new(directory: OwnedFd, name: &OsStr) -> io::Result<Option<Self>> {
        let file = rustix::fs::statat(&directory, name, AtFlags::SYMLINK_NOFOLLOW)?;
        Ok(is_socket(&file).then(|| Self {
            directory,
            name: name.into(),
            file,
        }))
    }

    /// Lets everybody read or write it, which connecting needs. That is then all its mode says, as
    /// in Node.
    fn open_to_all(&self, modes: Modes) -> io::Result<()> {
        let mut mode = Mode::empty();
        if modes.readable {
            mode |= Mode::RUSR | Mode::RGRP | Mode::ROTH;
        }
        if modes.writable {
            mode |= Mode::WUSR | Mode::WGRP | Mode::WOTH;
        }
        if mode.is_empty() {
            return Ok(());
        }
        if !HAS_NUMBERS {
            let flags = AtFlags::SYMLINK_NOFOLLOW;
            rustix::fs::chmodat(&self.directory, &self.name, mode, flags)?;
            return Ok(());
        }
        // (Linux would follow a link.)
        let flags = NAMED_ONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let file = rustix::fs::openat(&self.directory, &self.name, flags, Mode::empty())?;
        if !is_same(&rustix::fs::fstat(&file)?, &self.file) {
            return Err(Errno::NOENT.into());
        }
        Ok(rustix::fs::chmod(numbered(&file), mode)?)
    }
}

impl Drop for Made {
    fn drop(&mut self) {
        let flags = AtFlags::SYMLINK_NOFOLLOW;
        let now = rustix::fs::statat(&self.directory, &self.name, flags);
        if now.is_ok_and(|now| is_same(&now, &self.file)) {
            // (One that stays does no harm.)
            let _ = rustix::fs::unlinkat(&self.directory, &self.name, AtFlags::empty());
        }
    }
}

fn bind(path: &OsStr) -> io::Result<Socket> {
    let (socket, address) = socket_to(path)?;
    socket.bind(&address)?;
    Ok(socket)
}

/// The path of `name` in `directory` by its number.
fn within(directory: &OwnedFd, name: &OsStr) -> OsString {
    let mut path = numbered(directory);
    path.push("/");
    path.push(name);
    path
}

/// Binds to `name` in `directory`, for which a path by number has no room: under a short name
/// first.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn bind_long(directory: &OwnedFd, name: &OsStr) -> io::Result<Socket> {
    use rustix::fs::{RenameFlags, renameat_with, unlinkat};

    let short = format!(".bmux-js-{}-{}", std::process::id(), directory.as_raw_fd());
    let socket = bind(&within(directory, short.as_ref()))?;
    // (What is there already stays.)
    let flags = RenameFlags::NOREPLACE;
    renameat_with(directory, short.as_str(), directory, name, flags).map_err(|error| {
        let _ = unlinkat(directory, short.as_str(), AtFlags::empty());
        match error {
            Errno::EXIST => Errno::ADDRINUSE,
            error => error,
        }
    })?;
    Ok(socket)
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
fn bind_long(_: &OwnedFd, _: &OsStr) -> io::Result<Socket> {
    Err(invalid())
}

/// A server's socket at `path`, and the file it made. `None` if the directory should be reached
/// without links (`is_checked`), and is another by now.
pub fn listen(
    path: &Path,
    backlog: i32,
    modes: Modes,
    is_checked: bool,
) -> io::Result<Option<(Socket, Option<Made>)>> {
    if !is_file(path) {
        let socket = bind(path.as_os_str())?;
        socket.listen(backlog)?;
        return Ok(Some((socket, None)));
    }
    let bytes = path.as_os_str().as_bytes();
    // (A path that ends in `/` or `.` names a directory, of which `file_name` does not tell.)
    let name = path.file_name();
    let name = name.filter(|name| bytes.ends_with(name.as_bytes()));
    let (Some(name), Some(above)) = (name, path.parent()) else {
        return Err(if rustix::fs::lstat(path).is_ok() {
            Errno::ADDRINUSE.into()
        } else {
            Errno::ACCESS.into()
        });
    };
    let mut flags = NAMED_ONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
    if is_checked {
        flags |= OFlags::NOFOLLOW;
    }
    // (That there is no such directory is told as in Node.)
    let opened = rustix::fs::open(above, flags, Mode::empty());
    let directory = opened.map_err(|error| match error {
        Errno::NOENT => Errno::ACCESS,
        error => error,
    })?;
    if is_checked && !is_there(&directory, above)? {
        return Ok(None);
    }
    let near = within(&directory, name);
    let is_near = HAS_NUMBERS && place_of(&directory).is_some();
    let socket = if is_near && near.len() < LONGEST {
        bind(&near)?
    } else if is_near && (is_checked || bytes.len() >= LONGEST) {
        bind_long(&directory, name)?
    } else {
        // Linux takes no name that is there. Others make the file where a link leads, if there is
        // none yet.
        let flags = AtFlags::SYMLINK_NOFOLLOW;
        if rustix::fs::statat(&directory, name, flags).is_ok() {
            return Err(Errno::ADDRINUSE.into());
        }
        bind(path.as_os_str())?
    };
    let Some(made) = Made::new(directory, name)? else {
        // Something else has the name by now.
        return if is_checked {
            Ok(None)
        } else {
            Err(Errno::ADDRINUSE.into())
        };
    };
    // (Without that way, it may have been made elsewhere.)
    if is_checked && !is_near && !is_real(above) {
        return Ok(None);
    }
    made.open_to_all(modes)?;
    socket.listen(backlog)?;
    Ok(Some((socket, Some(made))))
}

#[cfg(test)]
#[allow(clippy::disallowed_methods)] // The files of tests.
mod tests {
    use std::fs;
    use std::os::unix::fs::{PermissionsExt as _, symlink};

    use super::{Modes, connect, connect_and_look, listen};

    const PLAIN: Modes = Modes {
        readable: false,
        writable: false,
    };

    /// What was checked and is a link by now is not used, however it is looked at.
    #[test]
    fn a_link_that_came_after_the_check_leads_nowhere() {
        let root = fs::canonicalize(bmux_test_tmp::scratch_dir("js")).unwrap();
        fs::create_dir(root.join("out")).unwrap();
        let real = root.join("out/s");
        let (_server, _made) = listen(&real, 50, PLAIN, true).unwrap().unwrap();
        symlink(&real, root.join("link")).unwrap();
        symlink(root.join("out"), root.join("in")).unwrap();
        for connect in [connect, connect_and_look] {
            assert!(connect(&real, true).unwrap().is_some());
            // Without a check, links are followed.
            assert!(connect(&root.join("link"), false).unwrap().is_some());
            assert!(connect(&root.join("in/s"), false).unwrap().is_some());
            // (The link itself is no socket.)
            assert!(connect(&root.join("link"), true).is_err());
            assert!(connect(&root.join("in/s"), true).unwrap().is_none());
        }
        // (That it is a link is an error of the system.)
        assert!(!matches!(
            listen(&root.join("in/new"), 5, PLAIN, true),
            Ok(Some(_))
        ));
        assert!(!root.join("out/new").exists());
        fs::create_dir(root.join("out/deep")).unwrap();
        let deep = listen(&root.join("in/deep/new"), 5, PLAIN, true);
        assert!(deep.unwrap().is_none());
        assert!(!root.join("out/deep/new").exists());
    }

    /// Whether or not it was checked, and also if nothing is there yet.
    #[test]
    fn a_server_is_not_where_a_link_leads() {
        let root = fs::canonicalize(bmux_test_tmp::scratch_dir("js")).unwrap();
        symlink("nothing", root.join("link")).unwrap();
        for is_checked in [false, true] {
            let error = listen(&root.join("link"), 5, PLAIN, is_checked).unwrap_err();
            assert_eq!(error.kind(), std::io::ErrorKind::AddrInUse);
        }
        assert_eq!(fs::read_dir(&root).unwrap().count(), 1);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_long_name_takes_nothing_from_others() {
        let root = fs::canonicalize(bmux_test_tmp::scratch_dir("js")).unwrap();
        let path = root.join("l".repeat(100));
        let server = listen(&path, 5, PLAIN, true).unwrap().unwrap();
        assert!(connect(&path, true).unwrap().is_some());
        let error = listen(&path, 5, PLAIN, true).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::AddrInUse);
        assert_eq!(fs::read_dir(&root).unwrap().count(), 1);
        drop(server);
        assert_eq!(fs::read_dir(&root).unwrap().count(), 0);
    }

    #[test]
    fn a_server_removes_only_the_file_it_made() {
        let directory = bmux_test_tmp::scratch_dir("js");
        let path = fs::canonicalize(directory).unwrap().join("s");
        let all = Modes {
            readable: true,
            writable: true,
        };
        let server = listen(&path, 5, all, false).unwrap().unwrap();
        assert_eq!(
            fs::symlink_metadata(&path).unwrap().permissions().mode() & 0o777,
            0o666
        );
        // What is there stays, and is nobody else's.
        let error = listen(&path, 5, PLAIN, false).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::AddrInUse);
        drop(server);
        assert!(!path.exists());

        let server = listen(&path, 5, PLAIN, false).unwrap().unwrap();
        fs::remove_file(&path).unwrap();
        let next = listen(&path, 5, PLAIN, false).unwrap().unwrap();
        drop(server);
        assert!(connect(&path, true).unwrap().is_some());
        drop(next);
        assert!(!path.exists());

        let server = listen(&path, 5, PLAIN, false).unwrap().unwrap();
        fs::remove_file(&path).unwrap();
        fs::write(&path, "mine").unwrap();
        drop(server);
        assert_eq!(fs::read_to_string(&path).unwrap(), "mine");
    }
}
