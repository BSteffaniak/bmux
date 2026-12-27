//! Waiting for a future in a synchronous callback that runs on a runtime thread.
//!
//! The runtime parks a thread by one token, whoever waits on it. A callback's wait therefore
//! uses up wake-ups meant for the future that called it: when that future waits for something
//! else too (another branch of its `select!` or `join!`), it would sleep on although that is
//! ready. [`block_on_in_place`] hands a wake-up back, so the outer future looks again.

use std::future::{Future, poll_fn};
use std::task::Poll;
use switchy_async::runtime::Handle;

/// Run `future` to its end on this thread, which belongs to the multi-thread runtime of `handle`.
pub(super) fn block_on_in_place<F: Future>(handle: &Handle, future: F) -> F::Output {
    switchy_async::task::block_in_place(|| {
        let mut thread = None;
        let output = handle.block_on(async {
            poll_fn(|context| {
                thread = Some(context.waker().clone());
                Poll::Ready(())
            })
            .await;
            future.await
        });
        if let Some(thread) = thread {
            thread.wake();
        }
        output
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::pin::Pin;
    use std::time::Duration;

    /// What a future waits for beside a callback may be ready during the callback's own wait.
    #[test]
    fn a_nested_wait_leaves_the_outer_futures_wakeups_alone() {
        let runtime = switchy_async::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let handle = runtime.handle();
        handle.block_on(async {
            let (ready, mut waited) = switchy_async::sync::oneshot::channel();
            let mut ready = Some(ready);
            let beside = poll_fn(|context| {
                let polled = Pin::new(&mut waited).poll(context);
                if let Some(ready) = ready.take() {
                    assert!(polled.is_pending());
                    block_on_in_place(&handle, async {
                        ready.send(()).unwrap();
                        switchy_async::time::sleep(Duration::from_millis(20)).await;
                    });
                }
                polled
            });
            switchy_async::select! {
                biased;
                () = switchy_async::time::sleep(Duration::from_secs(10)) => {
                    panic!("the wake-up was lost")
                }
                result = beside => result.unwrap(),
            }
        });
    }
}
