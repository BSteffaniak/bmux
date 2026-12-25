//! Commands for a selection owner that sleeps in `poll`.
//!
//! An owner thread serves its display connection and its commands. Both arrive on
//! descriptors here, so an idle owner waits in one `poll` without a timeout instead of
//! looking at its channel every few milliseconds for as long as the process lives.
use super::{failure, wayland::nonblocking};
use crate::ClipboardError;
use std::{
    os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
    sync::{Arc, mpsc},
    time::Instant,
};

/// Sends commands and wakes the owner for each. Dropping it wakes the owner too, whose
/// [`CommandReceiver::try_recv`] then says `Disconnected`.
pub(super) struct CommandSender<T> {
    // Dropped before the pipe: once the pipe wakes the owner, the channel is closed.
    commands: mpsc::SyncSender<T>,
    wake: OwnedFd,
    // Keeps the pipe readable after the owner ends, so waking one never raises SIGPIPE.
    _owner: Arc<OwnedFd>,
}

/// The owner's half: poll [`Self::fd`] for input, then [`Self::try_recv`].
pub(super) struct CommandReceiver<T> {
    commands: mpsc::Receiver<T>,
    wake: Arc<OwnedFd>,
}

/// A command channel holding one command at most.
pub(super) fn channel<T>() -> Result<(CommandSender<T>, CommandReceiver<T>), ClipboardError> {
    let mut fds = [-1; 2];
    // SAFETY: pipe writes two descriptors on success, both immediately owned.
    if unsafe { libc::pipe(fds.as_mut_ptr()) } < 0 {
        return Err(failure(
            "native-unix",
            std::io::Error::last_os_error().to_string(),
        ));
    }
    // SAFETY: both descriptors are open and owned by nothing else.
    let (read, write) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
    nonblocking(&read)?;
    nonblocking(&write)?;
    let read = Arc::new(read);
    let (sender, receiver) = mpsc::sync_channel(1);
    Ok((
        CommandSender {
            commands: sender,
            wake: write,
            _owner: Arc::clone(&read),
        },
        CommandReceiver {
            commands: receiver,
            wake: read,
        },
    ))
}

impl<T> CommandSender<T> {
    /// Queue `command` without waiting, and wake the owner.
    pub(super) fn try_send(&self, command: T) -> Result<(), mpsc::TrySendError<T>> {
        self.commands.try_send(command)?;
        // A full pipe is already readable, which is all a wake needs.
        // SAFETY: one byte is read from a live local into a nonblocking pipe.
        unsafe { libc::write(self.wake.as_raw_fd(), [1_u8].as_ptr().cast(), 1) };
        Ok(())
    }
}

impl<T> CommandReceiver<T> {
    /// Readable once a command was sent since the last [`Self::try_recv`], or the sender is gone.
    pub(super) fn fd(&self) -> RawFd {
        self.wake.as_raw_fd()
    }

    /// The next command, if one is queued.
    pub(super) fn try_recv(&self) -> Result<T, mpsc::TryRecvError> {
        let mut wakes = [0_u8; 64];
        // Taken before looking, so a command sent meanwhile wakes the next wait.
        // SAFETY: the buffer is writable for its length; the descriptor is nonblocking.
        while unsafe { libc::read(self.fd(), wakes.as_mut_ptr().cast(), wakes.len()) } > 0 {}
        self.commands.try_recv()
    }
}

/// Wait until one of `polled` is ready, or `until` (forever without it). Interruptions by
/// signals count as nothing ready.
pub(super) fn wait(polled: &mut [libc::pollfd], until: Option<Instant>) -> std::io::Result<()> {
    let timeout = until.map_or(-1, |until| {
        let left = until.saturating_duration_since(Instant::now());
        // Rounded up: a wait must not end (and spin) just before its deadline.
        libc::c_int::try_from(left.as_micros().div_ceil(1000)).unwrap_or(libc::c_int::MAX)
    });
    // SAFETY: `polled` is an initialized, exclusively borrowed array of that length.
    let ready = unsafe {
        libc::poll(
            polled.as_mut_ptr(),
            polled.len().try_into().unwrap_or(libc::nfds_t::MAX),
            timeout,
        )
    };
    if ready < 0 {
        let error = std::io::Error::last_os_error();
        if error.kind() != std::io::ErrorKind::Interrupted {
            return Err(error);
        }
        for polled in polled {
            polled.revents = 0;
        }
    }
    Ok(())
}

/// `fd` polled for `events`.
pub(super) const fn polled(fd: RawFd, events: libc::c_short) -> libc::pollfd {
    libc::pollfd {
        fd,
        events,
        revents: 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn ready(receiver: &CommandReceiver<u8>, wait_for: Duration) -> bool {
        let mut fds = [polled(receiver.fd(), libc::POLLIN)];
        wait(&mut fds, Some(Instant::now() + wait_for)).unwrap();
        fds[0].revents != 0
    }

    #[test]
    fn an_owner_sleeps_until_a_command_or_the_senders_end() {
        let (sender, receiver) = channel().unwrap();
        assert!(!ready(&receiver, Duration::from_millis(20)));
        assert_eq!(receiver.try_recv(), Err(mpsc::TryRecvError::Empty));

        std::thread::scope(|scope| {
            scope.spawn(|| sender.try_send(7).unwrap());
            // The deadline is only a hang guard.
            assert!(ready(&receiver, Duration::from_secs(60)));
        });
        assert_eq!(receiver.try_recv(), Ok(7));
        assert!(!ready(&receiver, Duration::ZERO), "one wake per command");

        drop(sender);
        assert!(ready(&receiver, Duration::from_secs(60)));
        assert_eq!(receiver.try_recv(), Err(mpsc::TryRecvError::Disconnected));
    }

    #[test]
    fn a_full_channel_refuses_and_keeps_its_command() {
        let (sender, receiver) = channel().unwrap();
        sender.try_send(1).unwrap();
        assert!(matches!(
            sender.try_send(2),
            Err(mpsc::TrySendError::Full(2))
        ));
        assert_eq!(receiver.try_recv(), Ok(1));
    }
}
