//! The channel between a script and a program it starts to talk to (`fork`), at either end: a pair
//! of sockets, one of which the program inherits. As for Node, `NODE_CHANNEL_FD` is its number.
//!
//! On Windows it is two pipes, and a variable of our own has their handles: Node's channels there
//! are something else.

#![allow(clippy::disallowed_types)] // Only the machine starts programs, after it asked for the permission.

/// Has the number of the socket.
const NUMBER: &str = "NODE_CHANNEL_FD";
/// Has the handles of the pipes: that to read from and that to write to.
const HANDLES: &str = "BMUX_JS_CHANNEL";
/// Has the number of the process at the other end, if that is `bmux js`.
const PEER: &str = "BMUX_JS_CHANNEL_PEER";
/// Has the name of how messages are written.
const MODE: &str = "NODE_CHANNEL_SERIALIZATION_MODE";

/// How messages are written.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Messages {
    /// As JSON, one a line.
    Json,
    /// In the format of `v8.serialize`, each after its length.
    Advanced,
}

impl Messages {
    /// Those of Node's option `serialization`.
    pub fn named(name: &str) -> Option<Self> {
        [Self::Json, Self::Advanced]
            .into_iter()
            .find(|one| one.name() == name)
    }

    const fn name(self) -> &'static str {
        match self {
            Self::Json => "json",
            Self::Advanced => "advanced",
        }
    }
}

/// The channel to the program that started this one.
#[derive(Debug)]
pub struct Channel {
    pub(crate) messages: Messages,
    /// The process at the other end, if that started this one and is `bmux js` as well.
    pub(crate) peer: Option<u32>,
    #[cfg(unix)]
    pub(super) socket: std::os::unix::net::UnixStream,
    #[cfg(windows)]
    pub(super) reader: std::io::PipeReader,
    #[cfg(windows)]
    pub(super) writer: std::io::PipeWriter,
    /// There is none.
    #[cfg(not(any(unix, windows)))]
    pub(super) nothing: std::convert::Infallible,
}

impl Channel {
    /// The channel that the variables `env` tell of, which lose what they say about it. The error
    /// is a sentence about a channel that cannot be used; what its number leads to stays as it is.
    ///
    /// # Errors
    ///
    /// When there should be one, but its number leads to no socket that this process inherited, or
    /// its messages are written in no known way.
    pub fn inherited(env: &mut Vec<(String, String)>) -> Result<Option<Self>, String> {
        let mut take = |name: &str| {
            let at = env.iter().position(|(one, _)| one == name)?;
            Some(env.remove(at).1)
        };
        let (number, handles, mode) = (take(NUMBER), take(HANDLES), take(MODE));
        // (Another program between them handed on what is not about it.)
        let peer = take(PEER).and_then(|id| id.parse().ok());
        let peer = peer.filter(|id| parent().is_none_or(|parent| parent == *id));
        let handles = handles.filter(|_| cfg!(windows)).map(|own| (HANDLES, own));
        let known = handles.or_else(|| Some((NUMBER, number?)));
        let Some((name, number)) = known.filter(|(_, number)| !number.is_empty()) else {
            return Ok(None);
        };
        let wrong = |why: &str| {
            Err(format!(
                "there is no channel to the program that started this one: {why}"
            ))
        };
        let mode = mode.as_deref().unwrap_or("json");
        let Some(messages) = Messages::named(mode) else {
            return wrong(&format!("there is no serialization '{mode}'"));
        };
        Self::of(&number, messages)
            .map(|channel| Some(Self { peer, ..channel }))
            .or_else(|why| wrong(&format!("{name} is '{number}', which {why}")))
    }

    #[cfg(not(any(unix, windows)))]
    fn of(_number: &str, _messages: Messages) -> Result<Self, String> {
        Err("is not available in bmux js here".to_string())
    }
}

/// The process that started this one, where that is known.
#[cfg(unix)]
#[allow(clippy::unnecessary_wraps)] // Elsewhere it is not known.
fn parent() -> Option<u32> {
    Some(std::os::unix::process::parent_id())
}

#[cfg(not(unix))]
const fn parent() -> Option<u32> {
    None
}

#[cfg(unix)]
mod unix {
    use std::io;
    use std::os::fd::{AsRawFd as _, BorrowedFd};
    use std::os::unix::net::UnixStream;

    use rustix::io::{FdFlags, fcntl_getfd, fcntl_setfd};
    use switchy_process::Command;

    use super::{Channel, MODE, Messages, NUMBER, PEER};

    impl Channel {
        #[allow(unsafe_code)] // A number is all there is of it.
        pub(super) fn of(number: &str, messages: Messages) -> Result<Self, String> {
            // The first three are the standard streams.
            let number: i32 = number.parse().ok().filter(|n| *n > 2).ok_or("cannot be")?;
            if rustix::fs::stat(format!("/dev/fd/{number}")).is_err() {
                return Err("is not open".to_string());
            }
            // SAFETY: It is open, and what follows only asks about it, copies it and has programs
            // not inherit it. If another thread closed it meanwhile, the system would say so.
            let inherited = unsafe { BorrowedFd::borrow_raw(number) };
            let flags = fcntl_getfd(inherited).map_err(|error| error.to_string())?;
            // What this process opened is not for programs it starts, and what it inherited was.
            if flags.contains(FdFlags::CLOEXEC) {
                return Err("belongs to something else".to_string());
            }
            // The number itself stays open until the end, since nobody here can own it. So
            // closing is `shutdown`.
            let copy = inherited.try_clone_to_owned();
            let socket = UnixStream::from(copy.map_err(|error| error.to_string())?);
            if socket.local_addr().is_err() || socket.peer_addr().is_err() {
                return Err("is no channel".to_string());
            }
            let ready = fcntl_setfd(inherited, FdFlags::CLOEXEC).map_err(io::Error::from);
            ready
                .and_then(|()| socket.set_nonblocking(true))
                .map_err(|error| error.to_string())?;
            Ok(Self {
                messages,
                peer: None,
                socket,
            })
        }
    }

    /// Makes a channel that `command` inherits: this end, and the other, which has to be closed
    /// here once it was started.
    ///
    /// Until then every program that starts inherits it, too. So the caller holds up the others
    /// of scripts. Another part of the process (a plugin of bmux) may still start one meanwhile.
    /// It then holds the other end without knowing, so that the script hears of the end of the
    /// channel only when that program is over as well.
    pub(in crate::machine) fn open(
        command: &mut Command,
        messages: Messages,
        is_own: bool,
    ) -> io::Result<(Channel, UnixStream)> {
        let (socket, theirs) = UnixStream::pair()?;
        socket.set_nonblocking(true)?;
        fcntl_setfd(&theirs, FdFlags::empty())?;
        command
            .env(NUMBER, theirs.as_raw_fd().to_string())
            .env(MODE, messages.name());
        if is_own {
            command.env(PEER, std::process::id().to_string());
        }
        let channel = Channel {
            messages,
            peer: None,
            socket,
        };
        Ok((channel, theirs))
    }
}

#[cfg(unix)]
pub(super) use unix::open;

#[cfg(windows)]
#[allow(unsafe_code)] // The functions of the system that know what is inherited.
mod windows {
    use std::io::{self, PipeReader, PipeWriter};
    use std::os::windows::io::{AsRawHandle, FromRawHandle as _, OwnedHandle};

    use switchy_process::Command;
    use windows_sys::Win32::Foundation::{
        GetHandleInformation, HANDLE, HANDLE_FLAG_INHERIT, SetHandleInformation,
    };
    use windows_sys::Win32::Storage::FileSystem::{FILE_TYPE_PIPE, GetFileType};
    use windows_sys::Win32::System::Pipes::{
        CreatePipe, PIPE_NOWAIT, PIPE_READMODE_BYTE, SetNamedPipeHandleState,
    };

    use super::{Channel, HANDLES, MODE, Messages, PEER};

    /// So much a pipe holds, as those of Node do.
    const SIZE: u32 = 64 * 1024;

    impl Channel {
        pub(super) fn of(handles: &str, messages: Messages) -> Result<Self, String> {
            let (reader, writer) = handles
                .split_once(',')
                .ok_or("is not available in bmux js on Windows")?;
            Ok(Self {
                messages,
                peer: None,
                reader: inherited(reader)?.into(),
                writer: inherited(writer)?.into(),
            })
        }
    }

    /// The pipe that this process inherited as `handle`, which only one can ask for.
    fn inherited(handle: &str) -> Result<OwnedHandle, String> {
        let number: usize = handle.parse().map_err(|_| "cannot be")?;
        let handle: HANDLE = std::ptr::with_exposed_provenance_mut(number);
        let streams = [
            io::stdin().as_raw_handle(),
            io::stdout().as_raw_handle(),
            io::stderr().as_raw_handle(),
        ];
        if handle.is_null() || streams.contains(&handle) {
            return Err("cannot be".to_string());
        }
        // SAFETY: This only asks about the handle, and says so if there is none.
        let kind = unsafe { GetFileType(handle) };
        let mut flags = 0;
        // SAFETY: As above.
        let is_known = unsafe { GetHandleInformation(handle, &raw mut flags) } != 0;
        if kind != FILE_TYPE_PIPE || !is_known {
            return Err("is no channel".to_string());
        }
        // What this process opened is not for programs it starts, and what it inherited was.
        if flags & HANDLE_FLAG_INHERIT == 0 {
            return Err("belongs to something else".to_string());
        }
        // SAFETY: It is open, and nobody else in this process knows of it: it is none of the
        // standard streams, and was not taken here before, since it is still to be inherited.
        let handle = unsafe { OwnedHandle::from_raw_handle(handle) };
        make_inherited(&handle, false).map_err(|error| error.to_string())?;
        Ok(handle)
    }

    /// Sets whether programs that start inherit `one`.
    fn make_inherited(one: &impl AsRawHandle, is_inherited: bool) -> io::Result<()> {
        let flags = if is_inherited { HANDLE_FLAG_INHERIT } else { 0 };
        // SAFETY: `one` is open.
        match unsafe { SetHandleInformation(one.as_raw_handle(), HANDLE_FLAG_INHERIT, flags) } {
            0 => Err(io::Error::last_os_error()),
            _ => Ok(()),
        }
    }

    /// From now on, writing to `pipe` does not wait: it writes what there is room for, which can be
    /// nothing. (There is no way back while something is in the pipe: the system says that it is
    /// busy.)
    pub(in crate::machine) fn wait_no_longer(pipe: &PipeWriter) -> io::Result<()> {
        let mode = PIPE_READMODE_BYTE | PIPE_NOWAIT;
        let (handle, none) = (pipe.as_raw_handle(), std::ptr::null());
        // SAFETY: `pipe` is open, and the call only reads `mode`.
        match unsafe { SetNamedPipeHandleState(handle, &raw const mode, none, none) } {
            0 => Err(io::Error::last_os_error()),
            _ => Ok(()),
        }
    }

    /// As `std::io::pipe`, whose pipes hold only 4 KB.
    fn new_pipe() -> io::Result<(PipeReader, PipeWriter)> {
        let (mut reader, mut writer) = (std::ptr::null_mut(), std::ptr::null_mut());
        // SAFETY: It writes the two handles, if it works.
        let made = unsafe { CreatePipe(&raw mut reader, &raw mut writer, std::ptr::null(), SIZE) };
        if made == 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: They are new, and nobody else has them.
        let [reader, writer] =
            [reader, writer].map(|handle| unsafe { OwnedHandle::from_raw_handle(handle) });
        Ok((reader.into(), writer.into()))
    }

    /// Makes a channel that `command` inherits: this end, and the other, which has to be closed
    /// here once it was started. As on Unix, every program that starts until then inherits it.
    pub(in crate::machine) fn open(
        command: &mut Command,
        messages: Messages,
        is_own: bool,
    ) -> io::Result<(Channel, (PipeReader, PipeWriter))> {
        let (reader, their_writer) = new_pipe()?;
        let (their_reader, writer) = new_pipe()?;
        make_inherited(&their_reader, true)?;
        make_inherited(&their_writer, true)?;
        let [from, to] = [their_reader.as_raw_handle(), their_writer.as_raw_handle()]
            .map(<*mut _>::expose_provenance);
        command
            .env(HANDLES, format!("{from},{to}"))
            .env(MODE, messages.name());
        if is_own {
            command.env(PEER, std::process::id().to_string());
        }
        let channel = Channel {
            messages,
            peer: None,
            reader,
            writer,
        };
        Ok((channel, (their_reader, their_writer)))
    }

    #[cfg(test)]
    mod tests {
        use std::io::{Read as _, Write as _};
        use std::os::windows::io::IntoRawHandle as _;

        use super::*;

        fn env(handles: &str) -> Vec<(String, String)> {
            vec![(HANDLES.to_string(), handles.to_string())]
        }

        #[test]
        fn what_was_inherited_is_taken_once() {
            let (their_reader, mut writer) = io::pipe().unwrap();
            let (mut reader, their_writer) = io::pipe().unwrap();
            let theirs = [OwnedHandle::from(their_reader), their_writer.into()];
            let [from, to] = theirs.map(|handle| {
                make_inherited(&handle, true).unwrap();
                handle.into_raw_handle().expose_provenance()
            });
            let handles = format!("{from},{to}");
            let channel = Channel::inherited(&mut env(&handles)).unwrap().unwrap();
            writer.write_all(b"in").unwrap();
            (&channel.writer).write_all(b"out").unwrap();
            let (mut inside, mut outside) = ([0; 2], [0; 3]);
            (&channel.reader).read_exact(&mut inside).unwrap();
            reader.read_exact(&mut outside).unwrap();
            assert_eq!((inside, outside), (*b"in", *b"out"));
            let error = Channel::inherited(&mut env(&handles)).unwrap_err();
            assert!(error.ends_with("belongs to something else"), "{error}");
        }

        #[test]
        fn what_there_is_room_for_is_written_at_once_and_survives_the_end() {
            let (mut reader, writer) = new_pipe().unwrap();
            wait_no_longer(&writer).unwrap();
            let all = vec![7; 3 * SIZE as usize];
            assert_eq!((&writer).write(&all[..1000]).unwrap(), 1000);
            let more = (&writer).write(&all).unwrap();
            assert!(more < all.len(), "{more}");
            // Full, it takes nothing, and that is no error.
            let mut written = 1000 + more;
            loop {
                match (&writer).write(&all).unwrap() {
                    0 => break,
                    count => written += count,
                }
            }
            drop(writer);
            let mut read = Vec::new();
            reader.read_to_end(&mut read).unwrap();
            assert_eq!(read.len(), written);
        }

        #[test]
        fn wrong_handles_lead_nowhere() {
            let (own, _writer) = io::pipe().unwrap();
            let own = own.as_raw_handle().expose_provenance();
            for (handles, why) in [
                ("3".to_string(), "is not available in bmux js on Windows"),
                ("a,b".to_string(), "cannot be"),
                ("0,0".to_string(), "cannot be"),
                ("1234564,1234568".to_string(), "is no channel"),
                (format!("{own},{own}"), "belongs to something else"),
            ] {
                let error = Channel::inherited(&mut env(&handles)).unwrap_err();
                assert!(error.ends_with(why), "{handles}: {error}");
            }
            assert!(Channel::inherited(&mut env("")).unwrap().is_none());
        }
    }
}

#[cfg(windows)]
pub(super) use windows::{open, wait_no_longer};

#[cfg(all(test, unix))]
mod tests {
    use std::os::fd::AsRawFd as _;

    use super::*;

    fn env(number: &str, mode: Option<&str>) -> Vec<(String, String)> {
        let mut env = vec![
            ("A".to_string(), "b".to_string()),
            (NUMBER.to_string(), number.to_string()),
        ];
        env.extend(mode.map(|mode| (MODE.to_string(), mode.to_string())));
        env
    }

    #[test]
    fn a_wrong_number_leads_nowhere_and_closes_nothing() {
        let file = std::fs::File::open("/dev/null").unwrap();
        let (own, _other) = std::os::unix::net::UnixStream::pair().unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        // As if it was inherited.
        for one in [
            rustix::fd::AsFd::as_fd(&file),
            rustix::fd::AsFd::as_fd(&listener),
        ] {
            rustix::io::fcntl_setfd(one, rustix::io::FdFlags::empty()).unwrap();
        }
        for (number, why) in [
            ("abc", "cannot be"),
            ("-1", "cannot be"),
            ("0", "cannot be"),
            ("2", "cannot be"),
            ("987654", "is not open"),
            (&file.as_raw_fd().to_string(), "is no channel"),
            (&listener.as_raw_fd().to_string(), "is no channel"),
            (&own.as_raw_fd().to_string(), "belongs to something else"),
        ] {
            let mut env = env(number, None);
            let error = Channel::inherited(&mut env).unwrap_err();
            assert!(error.ends_with(why), "{number}: {error}");
            assert_eq!(env.len(), 1);
        }
        assert!(file.metadata().is_ok());
        assert!(own.local_addr().is_ok() && listener.local_addr().is_ok());
    }

    #[test]
    fn what_was_inherited_is_taken_once() {
        use std::io::{Read as _, Write as _};
        let (theirs, mut ours) = std::os::unix::net::UnixStream::pair().unwrap();
        rustix::io::fcntl_setfd(&theirs, rustix::io::FdFlags::empty()).unwrap();
        let number = theirs.as_raw_fd().to_string();
        let error = Channel::inherited(&mut env(&number, Some("other"))).unwrap_err();
        assert!(error.contains("'other'"), "{error}");
        let channel = Channel::inherited(&mut env(&number, Some("advanced"))).unwrap();
        let channel = channel.unwrap();
        assert_eq!(channel.messages, Messages::Advanced);
        (&channel.socket).write_all(b"1").unwrap();
        let mut read = [0];
        ours.read_exact(&mut read).unwrap();
        assert_eq!(read, *b"1");
        assert!(Channel::inherited(&mut env(&number, None)).is_err());
        assert!(Channel::inherited(&mut env("", None)).unwrap().is_none());
    }
}
