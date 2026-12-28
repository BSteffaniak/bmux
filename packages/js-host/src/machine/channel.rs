//! The channel between a script and a program it starts to talk to (`fork`), at either end: a pair
//! of sockets, one of which the program inherits. As for Node, `NODE_CHANNEL_FD` is its number.

#![allow(clippy::disallowed_types)] // Only the machine starts programs, after it asked for the permission.

/// Has the number of the socket.
const NUMBER: &str = "NODE_CHANNEL_FD";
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
    #[cfg(unix)]
    pub(super) socket: std::os::unix::net::UnixStream,
    /// There is none yet.
    #[cfg(not(unix))]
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
        let (number, mode) = (take(NUMBER), take(MODE));
        let Some(number) = number.filter(|number| !number.is_empty()) else {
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
            .map(Some)
            .or_else(|why| wrong(&format!("{NUMBER} is '{number}', which {why}")))
    }

    #[cfg(not(unix))]
    fn of(_number: &str, _messages: Messages) -> Result<Self, String> {
        Err("is not available in bmux js on Windows".to_string())
    }
}

#[cfg(unix)]
mod unix {
    use std::io;
    use std::os::fd::{AsRawFd as _, BorrowedFd};
    use std::os::unix::net::UnixStream;

    use rustix::io::{FdFlags, fcntl_getfd, fcntl_setfd};
    use switchy_process::Command;

    use super::{Channel, MODE, Messages, NUMBER};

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
            Ok(Self { messages, socket })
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
    ) -> io::Result<(Channel, UnixStream)> {
        let (socket, theirs) = UnixStream::pair()?;
        socket.set_nonblocking(true)?;
        fcntl_setfd(&theirs, FdFlags::empty())?;
        command
            .env(NUMBER, theirs.as_raw_fd().to_string())
            .env(MODE, messages.name());
        Ok((Channel { messages, socket }, theirs))
    }
}

#[cfg(unix)]
pub(super) use unix::open;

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
