//! A pane's PTY writer, shared by its input task and its output reader.
//!
//! The output reader answers terminal queries with short synchronous writes
//! ([`PtyWriter::lock`]). The input task lends the writer for a whole input
//! ([`PtyWriter::lend`]) so it can await each authority re-check between
//! partial writes while no reply interleaves with the input's bytes.
//!
//! Both wait, and a write waits for the program to read: only blocking
//! threads may take or use the writer, never an executor worker. The loan is
//! owned, so it can move onto a blocking job and back between writes.
use std::io::{self, Write};
use std::ops::{Deref, DerefMut};
use switchy_thread::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};

type Inner = Box<dyn Write + Send>;

/// The PTY writer: present while nobody has lent it.
pub(crate) struct PtyWriter {
    slot: Mutex<Option<Inner>>,
    returned: Condvar,
}

/// The writer is unusable: a holder panicked while writing.
#[derive(Debug)]
pub(crate) struct Poisoned;

impl std::fmt::Display for Poisoned {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("PTY writer poisoned")
    }
}

impl std::error::Error for Poisoned {}

impl From<Poisoned> for io::Error {
    fn from(error: Poisoned) -> Self {
        Self::other(error)
    }
}

impl PtyWriter {
    pub(crate) fn new(writer: Inner) -> Arc<Self> {
        Arc::new(Self {
            slot: Mutex::new(Some(writer)),
            returned: Condvar::new(),
        })
    }

    fn present(&self) -> Result<MutexGuard<'_, Option<Inner>>, Poisoned> {
        let slot = self.slot.lock().map_err(|_| Poisoned)?;
        self.returned
            .wait_while(slot, |slot| slot.is_none())
            .map_err(|_| Poisoned)
    }

    /// Hold the writer for one synchronous write, waiting while it is lent.
    ///
    /// # Errors
    /// Fails when a holder panicked.
    pub(crate) fn lock(&self) -> Result<WriterGuard<'_>, Poisoned> {
        self.present().map(WriterGuard)
    }

    /// Take the writer until the returned loan drops if nobody holds it
    /// now; `None` while a synchronous write holds it (or it is lent).
    ///
    /// # Errors
    /// Fails when a holder panicked.
    pub(crate) fn try_lend(self: &Arc<Self>) -> Option<Result<Lent, Poisoned>> {
        let mut slot = match self.slot.try_lock() {
            Ok(slot) => slot,
            Err(switchy_thread::sync::TryLockError::WouldBlock) => return None,
            Err(switchy_thread::sync::TryLockError::Poisoned(_)) => return Some(Err(Poisoned)),
        };
        let writer = slot.take()?;
        drop(slot);
        Some(Ok(Lent {
            writer: Some(writer),
            home: Arc::clone(self),
        }))
    }

    /// Take the writer until the returned loan drops, waiting while a
    /// synchronous write holds it.
    ///
    /// # Errors
    /// Fails when a holder panicked.
    pub(crate) fn lend(self: &Arc<Self>) -> Result<Lent, Poisoned> {
        let writer = self.present()?.take();
        Ok(Lent {
            writer,
            home: Arc::clone(self),
        })
    }
}

/// The writer, held for one synchronous write.
pub(crate) struct WriterGuard<'a>(MutexGuard<'a, Option<Inner>>);

impl Deref for WriterGuard<'_> {
    type Target = Inner;
    fn deref(&self) -> &Inner {
        self.0.as_ref().expect("a held PTY writer is present")
    }
}

impl DerefMut for WriterGuard<'_> {
    fn deref_mut(&mut self) -> &mut Inner {
        self.0.as_mut().expect("a held PTY writer is present")
    }
}

/// The writer, lent to one input until this drops (even when the input's
/// task is cancelled mid-write).
pub(crate) struct Lent {
    writer: Option<Inner>,
    home: Arc<PtyWriter>,
}

impl Deref for Lent {
    type Target = Inner;
    fn deref(&self) -> &Inner {
        self.writer.as_ref().expect("a lent PTY writer is present")
    }
}

impl DerefMut for Lent {
    fn deref_mut(&mut self) -> &mut Inner {
        self.writer.as_mut().expect("a lent PTY writer is present")
    }
}

impl Drop for Lent {
    fn drop(&mut self) {
        let mut slot = self
            .home
            .slot
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        *slot = self.writer.take();
        drop(slot);
        self.home.returned.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_lent_writer_returns_when_its_loan_drops() {
        let writer = PtyWriter::new(Box::new(Vec::new()));
        {
            let mut lent = writer.lend().unwrap();
            lent.write_all(b"input").unwrap();
            assert!(writer.slot.lock().unwrap().is_none());
        }
        writer.lock().unwrap().write_all(b"reply").unwrap();
    }

    #[test]
    fn try_lend_takes_only_a_free_writer() {
        let writer = PtyWriter::new(Box::new(Vec::new()));
        let lent = writer.try_lend().unwrap().unwrap();
        assert!(writer.try_lend().is_none(), "already lent");
        drop(lent);
        let guard = writer.lock().unwrap();
        assert!(writer.try_lend().is_none(), "held for a reply");
        drop(guard);
        assert!(writer.try_lend().is_some());
    }

    #[test]
    fn a_reply_waits_for_a_lent_input_to_finish() {
        let writer = PtyWriter::new(Box::new(Vec::new()));
        let lent = writer.lend().unwrap();
        let waiting = Arc::clone(&writer);
        let reply = switchy_thread::thread::spawn(move || {
            waiting.lock().unwrap().write_all(b"reply").unwrap();
        });
        drop(lent);
        reply.join().unwrap();
    }
}
