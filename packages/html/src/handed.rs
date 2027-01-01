//! Work that goes on beside the page and hands what it comes to over, so that it does not wait
//! for the page's thread in between.

use std::future::{Future, poll_fn};
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Poll, Waker};

use crate::ahead::Spawn;

struct Slot<T> {
    value: Option<T>,
    /// The work ended, or the host ended it.
    is_over: bool,
    /// Nobody waits for it any more.
    is_forgotten: bool,
    /// Who waits for it, and the work.
    reader: Option<Waker>,
    work: Option<Waker>,
}

/// One side of it. What the other waits for does not come when this one goes.
struct Side<T> {
    slot: Arc<Mutex<Slot<T>>>,
    is_reader: bool,
}

impl<T> Side<T> {
    fn slot(&self) -> MutexGuard<'_, Slot<T>> {
        self.slot.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl<T> Drop for Side<T> {
    fn drop(&mut self) {
        let mut slot = self.slot();
        let other = if self.is_reader {
            slot.is_forgotten = true;
            slot.work.take()
        } else {
            slot.is_over = true;
            slot.reader.take()
        };
        drop(slot);
        if let Some(other) = other {
            other.wake();
        }
    }
}

/// Runs `work` with `spawn`, and gives what it comes to; `None` if the host ended it before. It
/// ends when nobody waits for that.
pub fn beside<T: Send + 'static>(
    spawn: &Spawn,
    mut work: Pin<Box<dyn Future<Output = T> + Send>>,
) -> impl Future<Output = Option<T>> + Send + use<T> {
    let slot = Arc::new(Mutex::new(Slot {
        value: None,
        is_over: false,
        is_forgotten: false,
        reader: None,
        work: None,
    }));
    let side = |is_reader| Side {
        slot: Arc::clone(&slot),
        is_reader,
    };
    let (reader, worker) = (side(true), side(false));
    spawn(Box::pin(poll_fn(move |cx| {
        {
            let mut slot = worker.slot();
            if slot.is_forgotten {
                return Poll::Ready(());
            }
            slot.work = Some(cx.waker().clone());
        }
        let Poll::Ready(value) = work.as_mut().poll(cx) else {
            return Poll::Pending;
        };
        // (The reader learns of it when this side goes, which is right after.)
        worker.slot().value = Some(value);
        Poll::Ready(())
    })));
    poll_fn(move |cx| {
        let mut slot = reader.slot();
        if slot.value.is_some() || slot.is_over {
            return Poll::Ready(slot.value.take());
        }
        slot.reader = Some(cx.waker().clone());
        Poll::Pending
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ahead::Task;
    use std::task::Context;

    /// A host that runs what it is given when asked.
    fn host() -> (Spawn, Arc<Mutex<Vec<Task>>>) {
        let tasks: Arc<Mutex<Vec<Task>>> = Arc::default();
        let given = Arc::clone(&tasks);
        (
            Arc::new(move |task| given.lock().unwrap().push(task)),
            tasks,
        )
    }

    #[test]
    fn work_is_handed_over_or_forgotten() {
        let cx = &mut Context::from_waker(Waker::noop());
        let (spawn, tasks) = host();
        let next = || tasks.lock().unwrap().pop().unwrap();

        let mut handed = Box::pin(beside(&spawn, Box::pin(async { 7 })));
        assert!(handed.as_mut().poll(cx).is_pending());
        let mut task = next();
        assert!(task.as_mut().poll(cx).is_ready());
        drop(task);
        assert_eq!(handed.as_mut().poll(cx), Poll::Ready(Some(7)));

        let mut ended = Box::pin(beside(&spawn, Box::pin(std::future::pending::<u8>())));
        drop(next());
        assert_eq!(ended.as_mut().poll(cx), Poll::Ready(None));

        let forgotten = beside(&spawn, Box::pin(std::future::pending::<u8>()));
        let mut task = next();
        assert!(task.as_mut().poll(cx).is_pending());
        drop(forgotten);
        assert!(task.as_mut().poll(cx).is_ready());
    }
}
