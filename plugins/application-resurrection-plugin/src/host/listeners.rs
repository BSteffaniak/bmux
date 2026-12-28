//! One thread takes the connections of all of a host's launches: a pane waits for its
//! application without a thread of its own.

use std::io::{ErrorKind, Read, Write};
use std::os::fd::AsRawFd as _;
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, PoisonError};

use switchy_fs::standard::temp_dir::TempDir;

use super::Entry;

/// Stack of the thread: it only polls, and starts a thread for each connection.
const STACK: usize = 256 * 1024;

/// A launch waiting for connections.
struct Launch {
    entry: Arc<Entry>,
    listener: UnixListener,
    /// Holds the listener's socket, and goes with it.
    _directory: TempDir,
}

#[derive(Default)]
struct Shared {
    /// Launches the thread has not taken over yet.
    added: Vec<Launch>,
    /// Whether the thread runs. It ends with the last launch, and the next one starts another.
    running: bool,
    #[cfg(test)]
    started: usize,
}

pub(super) struct Listeners {
    shared: Mutex<Shared>,
    /// What is written here ends the thread's wait on the other end.
    wake: UnixStream,
    woken: UnixStream,
}

impl Listeners {
    pub(super) fn new() -> std::io::Result<Self> {
        let (wake, woken) = UnixStream::pair()?;
        wake.set_nonblocking(true)?;
        woken.set_nonblocking(true)?;
        Ok(Self {
            shared: Mutex::default(),
            wake,
            woken,
        })
    }

    /// Serve the connections `listener` (which does not block) gets, until `entry` is stopped.
    /// Then it is closed, and `directory` removed.
    pub(super) fn listen(
        self: &Arc<Self>,
        entry: Arc<Entry>,
        listener: UnixListener,
        directory: TempDir,
    ) -> std::io::Result<()> {
        let mut shared = self.shared.lock().unwrap_or_else(PoisonError::into_inner);
        if !shared.running {
            let listeners = Arc::clone(self);
            // It waits for the lock held here before it looks for launches.
            std::thread::Builder::new()
                .name("bmux-resurrection".into())
                .stack_size(STACK)
                .spawn(move || listeners.run())?;
            shared.running = true;
            #[cfg(test)]
            {
                shared.started += 1;
            }
        }
        shared.added.push(Launch {
            entry,
            listener,
            _directory: directory,
        });
        drop(shared);
        self.wake();
        Ok(())
    }

    /// Have the thread look for launches added or stopped.
    pub(super) fn wake(&self) {
        // Fails only when so much is unread that the thread wakes anyway.
        let _ = (&self.wake).write(&[0]);
    }

    fn run(&self) {
        let mut launches: Vec<Launch> = Vec::new();
        let mut waited = Vec::new();
        loop {
            // Read before looking: what is written later ends the next wait.
            let mut unread = [0; 64];
            while matches!((&self.woken).read(&mut unread), Ok(1..)) {}
            {
                let mut shared = self.shared.lock().unwrap_or_else(PoisonError::into_inner);
                launches.append(&mut shared.added);
                launches.retain(|launch| !launch.entry.stopped.load(Ordering::SeqCst));
                if launches.is_empty() {
                    shared.running = false;
                    return;
                }
            }
            waited.clear();
            waited.push(readable(self.woken.as_raw_fd()));
            waited.extend(
                launches
                    .iter()
                    .map(|launch| readable(launch.listener.as_raw_fd())),
            );
            let count = libc::nfds_t::try_from(waited.len()).unwrap_or(libc::nfds_t::MAX);
            // SAFETY: `waited` holds `count` valid entries, whose descriptors stay open meanwhile.
            if unsafe { libc::poll(waited.as_mut_ptr(), count, -1) } < 0 {
                let error = std::io::Error::last_os_error();
                if error.kind() != ErrorKind::Interrupted {
                    // Short of memory: not a reason to give up on every pane.
                    switchy_log::warn!(%error, "waiting for resurrection connections failed");
                    std::thread::sleep(std::time::Duration::from_secs(1));
                }
                continue;
            }
            let mut told = waited[1..].iter().map(|wait| wait.revents != 0);
            launches.retain(|launch| !told.next().unwrap_or(false) || launch.accept());
        }
    }
}

const fn readable(fd: libc::c_int) -> libc::pollfd {
    libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    }
}

impl Launch {
    /// Serve a connection, each on a thread of its own. Returns whether more can come.
    fn accept(&self) -> bool {
        let stream = match self.listener.accept() {
            Ok((stream, _)) => stream,
            // It was given up before it was taken.
            Err(error)
                if matches!(
                    error.kind(),
                    ErrorKind::WouldBlock | ErrorKind::Interrupted | ErrorKind::ConnectionAborted
                ) =>
            {
                return true;
            }
            Err(error) => {
                switchy_log::warn!(%error, "resurrection listener ended");
                return false;
            }
        };
        let entry = &self.entry;
        if entry
            .connections
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |count| {
                (count < 8).then_some(count + 1)
            })
            .is_err()
        {
            return true;
        }
        let connection = Arc::clone(entry);
        let served = std::thread::Builder::new().spawn(move || {
            if let Err(error) = super::serve(&connection, stream) {
                switchy_log::debug!(%error, "resurrection connection rejected");
            }
            connection.connections.fetch_sub(1, Ordering::SeqCst);
        });
        if let Err(error) = served {
            switchy_log::warn!(%error, "resurrection connection dropped: no thread for it");
            entry.connections.fetch_sub(1, Ordering::SeqCst);
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::super::{HANG_GUARD, Host};
    use super::*;

    /// How many threads the host's listeners have started, and whether one runs.
    fn threads(host: &Host) -> (usize, bool) {
        let shared = host.listeners.shared.lock().unwrap();
        (shared.started, shared.running)
    }

    fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
        let deadline = std::time::Instant::now() + HANG_GUARD;
        while !done() {
            assert!(std::time::Instant::now() < deadline, "{what}");
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    }

    fn socket(endpoint: &str) -> std::path::PathBuf {
        std::path::PathBuf::from(endpoint.strip_prefix("v1:").unwrap())
    }

    /// A connection is answered: this one with a refusal, as it says nothing valid.
    fn assert_answers(endpoint: &str) {
        let address = bmux_socket_path::address(&socket(endpoint)).unwrap();
        let mut stream = UnixStream::connect(address).unwrap();
        stream.set_read_timeout(Some(HANG_GUARD)).unwrap();
        stream.write_all(b"{}\n").unwrap();
        // Closed at the end, with an answer before it or not.
        let _ = stream.read_to_end(&mut Vec::new());
    }

    #[test]
    fn one_thread_serves_all_launches_and_ends_with_the_last() {
        let directory = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let host = Host::new(directory.path().to_owned()).unwrap();
        assert_eq!(threads(&host), (0, false), "none before the first launch");
        let launches: Vec<_> = (0..20)
            .map(|_| {
                let key = switchy_uuid::Uuid::new_v4().to_string();
                let endpoint = host.prepare(&key, false, false, false).unwrap();
                (key, endpoint)
            })
            .collect();
        for (_, endpoint) in &launches {
            assert_answers(endpoint);
        }
        assert_eq!(threads(&host), (1, true));

        // One launch's end leaves the others.
        let (first, rest) = launches.split_first().unwrap();
        host.close(&first.0, &first.1).unwrap();
        wait_for("its socket is removed", || !socket(&first.1).exists());
        for (_, endpoint) in rest {
            assert_answers(endpoint);
        }
        assert_eq!(threads(&host), (1, true));

        for (key, endpoint) in rest {
            host.close(key, endpoint).unwrap();
        }
        wait_for("the thread ends", || !threads(&host).1);
        let key = switchy_uuid::Uuid::new_v4().to_string();
        assert_answers(&host.prepare(&key, false, false, false).unwrap());
        assert_eq!(threads(&host), (2, true), "the next launch starts another");
    }

    #[test]
    fn the_thread_ends_with_its_host() {
        let directory = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let host = Host::new(directory.path().to_owned()).unwrap();
        for _ in 0..3 {
            let key = switchy_uuid::Uuid::new_v4().to_string();
            host.prepare(&key, false, false, false).unwrap();
        }
        let listeners = Arc::downgrade(&host.listeners);
        drop(host);
        wait_for("nothing holds the listeners", || {
            listeners.strong_count() == 0
        });
    }
}
