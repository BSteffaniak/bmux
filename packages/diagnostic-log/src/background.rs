//! Log writes on a thread of their own, so that logging never waits for a disk.

use std::collections::VecDeque;
use std::io::{self, Write};
use std::time::Duration;
use switchy_thread::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use switchy_time::Instant;

/// How long dropping a [`BackgroundGuard`] waits for the queued lines.
const SHUTDOWN_FLUSH: Duration = Duration::from_secs(1);

/// What a [`BackgroundWriter`] queues at most. Lines beyond either bound are
/// dropped, and counted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QueueLimit {
    pub lines: usize,
    pub bytes: usize,
}

impl Default for QueueLimit {
    fn default() -> Self {
        Self {
            lines: 8192,
            bytes: 4 * 1024 * 1024,
        }
    }
}

/// Queues whole lines for one thread that writes them to the sink, in order.
///
/// Queueing never waits for the sink, however long a write to it takes.
#[derive(Debug, Clone)]
pub struct BackgroundWriter {
    shared: Arc<Shared>,
}

/// Dropping it writes out what is queued, waiting for a second at most, and
/// ends the thread. Lines queued later are dropped.
#[derive(Debug)]
#[must_use = "dropping the guard ends the writer"]
pub struct BackgroundGuard {
    writer: BackgroundWriter,
}

#[derive(Debug)]
struct Shared {
    limit: QueueLimit,
    /// Held to queue or take lines, never while the sink is written to.
    state: Mutex<State>,
    queued: Condvar,
    written: Condvar,
}

#[derive(Debug, Default)]
struct State {
    lines: VecDeque<Vec<u8>>,
    bytes: usize,
    /// Dropped since the last report of it was taken.
    dropped: u64,
    /// Lines ever queued, and how many of them are done with.
    accepted: u64,
    done: u64,
    closed: bool,
}

impl Shared {
    fn state(&self) -> MutexGuard<'_, State> {
        // Nothing panics halfway through a change to it.
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn run(&self, mut sink: impl Write, report_dropped: impl Fn(u64) -> Vec<u8>) {
        let mut batch = Vec::new();
        loop {
            let (lines, dropped) = {
                let mut state = self.state();
                while state.lines.is_empty() && state.dropped == 0 {
                    if state.closed {
                        return;
                    }
                    state = self
                        .queued
                        .wait(state)
                        .unwrap_or_else(PoisonError::into_inner);
                }
                state.bytes = 0;
                (
                    core::mem::take(&mut state.lines),
                    core::mem::take(&mut state.dropped),
                )
            };
            batch.clear();
            for line in &lines {
                batch.extend_from_slice(line);
            }
            if dropped > 0 {
                batch.extend_from_slice(&report_dropped(dropped));
            }
            // One write of whole lines: other processes may append to the same
            // file. Logging has nobody to report a failed one to.
            let _ = sink.write_all(&batch).and_then(|()| sink.flush());
            let mut state = self.state();
            state.done += lines.len() as u64;
            drop(state);
            self.written.notify_all();
        }
    }
}

impl BackgroundWriter {
    /// Start a thread called `name` that writes to `sink`. After lines were
    /// dropped it also writes `report_dropped(count)`, a line in the sink's
    /// format.
    ///
    /// # Errors
    ///
    /// The thread cannot be started.
    pub fn start(
        name: &str,
        limit: QueueLimit,
        sink: impl Write + Send + 'static,
        report_dropped: impl Fn(u64) -> Vec<u8> + Send + 'static,
    ) -> io::Result<(Self, BackgroundGuard)> {
        let shared = Arc::new(Shared {
            limit,
            state: Mutex::default(),
            queued: Condvar::new(),
            written: Condvar::new(),
        });
        let worker = Arc::clone(&shared);
        // Never joined: its sink may hang.
        switchy_thread::thread::Builder::new()
            .name(name.to_owned())
            .spawn(move || worker.run(sink, report_dropped))?;
        let writer = Self { shared };
        Ok((writer.clone(), BackgroundGuard { writer }))
    }

    /// Queue `line`, its newline included, or drop it when the queue is full.
    pub fn write_line(&self, line: impl Into<Vec<u8>>) {
        let line = line.into();
        let mut state = self.shared.state();
        if state.closed {
            return;
        }
        let bytes = state.bytes.saturating_add(line.len());
        if state.lines.len() >= self.shared.limit.lines || bytes > self.shared.limit.bytes {
            state.dropped += 1;
        } else {
            state.bytes = bytes;
            state.accepted += 1;
            state.lines.push_back(line);
        }
        drop(state);
        self.shared.queued.notify_one();
    }

    /// Wait until the lines queued so far are written, for `timeout` at most.
    /// Returns whether they were.
    pub fn flush(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut state = self.shared.state();
        let until = state.accepted;
        while state.done < until {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            state = self
                .shared
                .written
                .wait_timeout(state, left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        drop(state);
        true
    }
}

/// Each call must pass whole lines. Flushing does not wait; see
/// [`BackgroundWriter::flush`].
impl Write for BackgroundWriter {
    fn write(&mut self, line: &[u8]) -> io::Result<usize> {
        self.write_line(line);
        Ok(line.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Drop for BackgroundGuard {
    fn drop(&mut self) {
        self.writer.shared.state().closed = true;
        self.writer.shared.queued.notify_all();
        self.writer.flush(SHUTDOWN_FLUSH);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use switchy_thread::sync::mpsc;

    /// Each write says it began, then waits to be let through.
    struct Gate {
        began: mpsc::Sender<()>,
        pass: mpsc::Receiver<()>,
        written: Arc<Mutex<Vec<u8>>>,
    }

    impl Write for Gate {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            let _ = self.began.send(());
            // Open for good once the test drops its end.
            let _ = self.pass.recv();
            self.written.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    struct Gated {
        writer: BackgroundWriter,
        guard: BackgroundGuard,
        began: mpsc::Receiver<()>,
        pass: mpsc::Sender<()>,
        written: Arc<Mutex<Vec<u8>>>,
    }

    fn gated(limit: QueueLimit) -> Gated {
        // A simulated clock moves by up to days at each step otherwise.
        #[cfg(feature = "simulator")]
        switchy_time::simulator::set_step_multiplier(1);
        let (began, starts) = mpsc::channel();
        let (pass, passes) = mpsc::channel();
        let written = Arc::new(Mutex::new(Vec::new()));
        let sink = Gate {
            began,
            pass: passes,
            written: Arc::clone(&written),
        };
        let (writer, guard) = BackgroundWriter::start("test-log", limit, sink, |count| {
            format!("dropped {count}\n").into_bytes()
        })
        .unwrap();
        Gated {
            writer,
            guard,
            began: starts,
            pass,
            written,
        }
    }

    fn text(written: &Mutex<Vec<u8>>) -> String {
        String::from_utf8(written.lock().unwrap().clone()).unwrap()
    }

    #[test]
    fn a_blocked_sink_holds_up_no_logger_and_loses_nothing_within_the_limit() {
        let gated = gated(QueueLimit::default());
        gated.writer.write_line("first\n");
        gated.began.recv().unwrap();
        // The sink hangs in a write now. A logger that waited for it would
        // never finish, as only this test lets the write through.
        let (finished, logged) = mpsc::channel();
        let writer = gated.writer.clone();
        switchy_thread::thread::spawn(move || {
            for number in 0..100 {
                writer.write_line(format!("{number}\n"));
            }
            finished.send(()).unwrap();
        });
        logged
            .recv_timeout(Duration::from_secs(30))
            .expect("logging waited for the sink");
        assert!(!gated.writer.flush(Duration::from_millis(10)));
        assert_eq!(text(&gated.written), "");
        drop(gated.pass);
        assert!(gated.writer.flush(Duration::from_secs(30)));
        let expected: String = core::iter::once("first\n".to_owned())
            .chain((0..100).map(|number| format!("{number}\n")))
            .collect();
        assert_eq!(text(&gated.written), expected);
        drop(gated.guard);
    }

    #[test]
    fn a_full_queue_drops_lines_and_reports_how_many() {
        for limit in [
            QueueLimit {
                lines: 2,
                bytes: 1000,
            },
            QueueLimit {
                lines: 1000,
                bytes: 5,
            },
        ] {
            let gated = gated(limit);
            gated.writer.write_line("0\n");
            gated.began.recv().unwrap();
            for number in 1..=5 {
                gated.writer.write_line(format!("{number}\n"));
            }
            drop(gated.pass);
            assert!(gated.writer.flush(Duration::from_secs(30)));
            assert_eq!(text(&gated.written), "0\n1\n2\ndropped 3\n");
            // The report is not repeated.
            gated.writer.write_line("6\n");
            assert!(gated.writer.flush(Duration::from_secs(30)));
            assert_eq!(text(&gated.written), "0\n1\n2\ndropped 3\n6\n");
            drop(gated.guard);
        }
    }

    #[test]
    fn dropping_the_guard_writes_the_queued_lines_and_ends_the_thread() {
        let gated = gated(QueueLimit::default());
        gated.writer.write_line("first\n");
        gated.began.recv().unwrap();
        gated.writer.write_line("last\n");
        drop(gated.pass);
        drop(gated.guard);
        assert_eq!(text(&gated.written), "first\nlast\n");
        gated.writer.write_line("too late\n");
        // The thread drops its sink, and with it the sender.
        while gated.began.recv().is_ok() {}
        assert_eq!(text(&gated.written), "first\nlast\n");
    }

    #[test]
    fn a_sink_that_never_returns_does_not_hold_up_the_shutdown() {
        let gated = gated(QueueLimit::default());
        gated.writer.write_line("stuck\n");
        gated.began.recv().unwrap();
        let started = Instant::now();
        drop(gated.guard);
        assert!(started.elapsed() < Duration::from_secs(30));
        drop(gated.pass);
    }

    #[test]
    fn failed_writes_do_not_stop_later_ones() {
        struct FailsOnce(bool, mpsc::Sender<Vec<u8>>);
        impl Write for FailsOnce {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                if core::mem::replace(&mut self.0, false) {
                    return Err(io::Error::other("disk full"));
                }
                self.1.send(bytes.to_vec()).unwrap();
                Ok(bytes.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let (sender, receiver) = mpsc::channel();
        let (writer, _guard) = BackgroundWriter::start(
            "test-log",
            QueueLimit::default(),
            FailsOnce(true, sender),
            |_| Vec::new(),
        )
        .unwrap();
        writer.write_line("lost\n");
        assert!(writer.flush(Duration::from_secs(30)));
        writer.write_line("kept\n");
        assert!(writer.flush(Duration::from_secs(30)));
        assert_eq!(receiver.recv().unwrap(), b"kept\n");
    }
}
