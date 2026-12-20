//! A small async semaphore bounding concurrent network exchanges. Waiters are woken
//! in order; it works with any executor (and with the blocking front end).

use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll, Waker};

#[derive(Debug)]
struct State {
    available: usize,
    next_ticket: u64,
    waiters: VecDeque<(u64, Option<Waker>)>,
}

/// A counting semaphore.
#[derive(Debug, Clone)]
pub struct Semaphore {
    state: Arc<Mutex<State>>,
}

impl Semaphore {
    /// A semaphore with `permits` permits (at least one).
    #[must_use]
    pub fn new(permits: usize) -> Self {
        Self {
            state: Arc::new(Mutex::new(State {
                available: permits.max(1),
                next_ticket: 0,
                waiters: VecDeque::new(),
            })),
        }
    }

    /// Permits available now.
    #[must_use]
    pub fn available(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .available
    }

    /// Wait for a permit.
    #[must_use]
    pub fn acquire(&self) -> Acquire {
        Acquire {
            semaphore: self.clone(),
            ticket: None,
        }
    }
}

/// A held permit; dropping it releases it.
#[derive(Debug)]
pub struct Permit {
    semaphore: Semaphore,
}

impl Drop for Permit {
    fn drop(&mut self) {
        let mut state = self
            .semaphore
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        state.available += 1;
        if let Some((_, Some(waker))) = state.waiters.front_mut().map(|(t, w)| (*t, w.take())) {
            waker.wake();
        }
    }
}

/// The future of [`Semaphore::acquire`].
#[derive(Debug)]
pub struct Acquire {
    semaphore: Semaphore,
    ticket: Option<u64>,
}

impl Future for Acquire {
    type Output = Permit;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Permit> {
        let semaphore = self.semaphore.clone();
        let mut state = semaphore
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let ticket = if let Some(ticket) = self.ticket {
            ticket
        } else {
            let ticket = state.next_ticket;
            state.next_ticket += 1;
            state.waiters.push_back((ticket, None));
            self.ticket = Some(ticket);
            ticket
        };
        let first = state.waiters.front().map(|(t, _)| *t) == Some(ticket);
        if first && state.available > 0 {
            state.available -= 1;
            state.waiters.pop_front();
            self.ticket = None;
            // The next waiter may also be able to proceed.
            if state.available > 0
                && let Some((_, waker)) = state.waiters.front_mut()
                && let Some(waker) = waker.take()
            {
                waker.wake();
            }
            drop(state);
            return Poll::Ready(Permit {
                semaphore: semaphore.clone(),
            });
        }
        if let Some(entry) = state.waiters.iter_mut().find(|(t, _)| *t == ticket) {
            entry.1 = Some(cx.waker().clone());
        }
        drop(state);
        Poll::Pending
    }
}

impl Drop for Acquire {
    fn drop(&mut self) {
        if let Some(ticket) = self.ticket {
            let mut state = self
                .semaphore
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let was_first = state.waiters.front().map(|(t, _)| *t) == Some(ticket);
            state.waiters.retain(|(t, _)| *t != ticket);
            if was_first
                && state.available > 0
                && let Some((_, waker)) = state.waiters.front_mut()
                && let Some(waker) = waker.take()
            {
                waker.wake();
            }
        }
    }
}
