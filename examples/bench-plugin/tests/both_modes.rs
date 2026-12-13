//! The bench workloads do what the benchmarks measure, bundled and as a real
//! dylib, under `TestHost`.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use bmux_example_bench_plugin::PLUGIN_ID;
use bmux_example_bench_plugin::declaration::provides::{bench_events, bench_service};
use bmux_plugin_sdk::ServiceCancellation;
use bmux_plugin_sdk::author;
use bmux_plugin_sdk::typed_dispatch::TypedServiceEventSink;
use bmux_plugin_test::{Mode, TestHost, both_modes};

async fn contract(mode: Mode) -> author::Result<()> {
    let host = TestHost::new(mode)
        .load(bmux_example_bench_plugin::plugin_crate())
        .await?;
    let service = host.remote::<bench_service::v1::Client>();
    assert_eq!(service.echo(7).await?, 7);
    assert_eq!(host.command(PLUGIN_ID, "noop", &[]).await?, 0);

    let received = Arc::new(AtomicU64::new(0));
    let sink = {
        let received = Arc::clone(&received);
        TypedServiceEventSink::new(move |frame: Vec<u8>| {
            received.fetch_add(frame.len() as u64, Ordering::Relaxed);
            Ok(())
        })
    };
    let sent = service
        .stream(8, 100, sink, ServiceCancellation::new())
        .await?;
    assert_eq!(sent, 800);
    assert_eq!(received.load(Ordering::Relaxed), 800);

    let mut ticks = host.subscribe::<bench_events::v1::Tick>()?;
    assert_eq!(service.publish(10, 3).await?, 12);
    for seq in 10..13 {
        let tick = ticks
            .next()
            .await
            .ok_or_else(|| author::Error::failed("the tick channel ended"))??;
        assert_eq!(tick.seq, seq);
    }

    slow_consumer(&service).await?;
    cancelled_mid_wait(&service).await?;

    assert!(service.tcp(200_000).await? > 0);
    assert!(service.timers(2, 100).await? >= 200_000);
    assert!(
        service
            .stream(
                1,
                2 << 20,
                TypedServiceEventSink::new(|_: Vec<u8>| Ok(())),
                ServiceCancellation::new()
            )
            .await
            .is_err()
    );
    host.shutdown().await
}

/// The consumer's credit window, in frames.
const WINDOW: usize = 8;

/// A consumer that queues frames for a slower task, within [`WINDOW`].
#[derive(Default)]
struct Window {
    state: Mutex<WindowState>,
    /// The most frames ever queued.
    peak: AtomicUsize,
}
#[derive(Default)]
struct WindowState {
    queue: VecDeque<usize>,
    producer: Option<Waker>,
    consumer: Option<Waker>,
    done: bool,
}
impl Window {
    fn sink(self: &Arc<Self>) -> TypedServiceEventSink<Vec<u8>> {
        let deliver = Arc::clone(self);
        let ready = Arc::clone(self);
        TypedServiceEventSink::with_credit(
            move |frame: Vec<u8>| {
                let mut state = deliver.state.lock().unwrap();
                if state.queue.len() >= WINDOW {
                    return Err(bmux_plugin_sdk::PluginError::ServiceProtocol {
                        details: "a frame arrived without credit".into(),
                    });
                }
                state.queue.push_back(frame.len());
                deliver.peak.fetch_max(state.queue.len(), Ordering::SeqCst);
                if let Some(consumer) = state.consumer.take() {
                    consumer.wake();
                }
                Ok(())
            },
            move |cx: &mut Context<'_>| {
                let mut state = ready.state.lock().unwrap();
                if state.queue.len() < WINDOW {
                    Poll::Ready(Ok(()))
                } else {
                    state.producer = Some(cx.waker().clone());
                    Poll::Pending
                }
            },
        )
    }

    /// Take the next frame's length, returning its credit; `None` once the
    /// stream finished and the queue drained.
    async fn take(&self) -> Option<usize> {
        std::future::poll_fn(|cx| {
            let mut state = self.state.lock().unwrap();
            if let Some(length) = state.queue.pop_front() {
                if let Some(producer) = state.producer.take() {
                    producer.wake();
                }
                return Poll::Ready(Some(length));
            }
            if state.done {
                return Poll::Ready(None);
            }
            state.consumer = Some(cx.waker().clone());
            Poll::Pending
        })
        .await
    }

    fn finish(&self) {
        let mut state = self.state.lock().unwrap();
        state.done = true;
        if let Some(consumer) = state.consumer.take() {
            consumer.wake();
        }
    }
}

/// A stream far past 1024 frames and 1 MiB reaches a slow consumer whole:
/// the provider waits on the consumer's credit instead of failing, and no
/// more than the window is ever queued.
async fn slow_consumer(service: &bench_service::v1::Client) -> author::Result<()> {
    const FRAMES: u64 = 3000;
    const SIZE: u32 = 1024;
    let window = Arc::new(Window::default());
    let consumer = {
        let window = Arc::clone(&window);
        switchy_async::task::spawn(async move {
            let mut received = 0_u64;
            let mut frames = 0_u64;
            while let Some(length) = window.take().await {
                received += length as u64;
                frames += 1;
                // Slower than the provider: it keeps meeting a full window.
                if frames.is_multiple_of(64) {
                    switchy_async::time::sleep(Duration::from_millis(1)).await;
                }
            }
            received
        })
    };
    let sent = service
        .stream(FRAMES, SIZE, window.sink(), ServiceCancellation::new())
        .await;
    window.finish();
    let received = consumer.await.unwrap();
    assert_eq!(sent?, FRAMES * u64::from(SIZE));
    assert_eq!(received, FRAMES * u64::from(SIZE));
    let peak = window.peak.load(Ordering::SeqCst);
    assert!(peak <= WINDOW, "{peak} frames queued, window {WINDOW}");
    Ok(())
}

/// A provider waiting on a consumer that never grants credit ends promptly
/// once the call is cancelled.
async fn cancelled_mid_wait(service: &bench_service::v1::Client) -> author::Result<()> {
    let window = Arc::new(Window::default());
    let cancellation = ServiceCancellation::new();
    let call = {
        let service = service.clone();
        let sink = window.sink();
        let cancellation = cancellation.clone();
        switchy_async::task::spawn(async move {
            service.stream(1_000_000, 16, sink, cancellation).await
        })
    };
    // The provider fills the window, then waits for credit that never comes.
    for _ in 0..2000 {
        if window.state.lock().unwrap().queue.len() == WINDOW {
            break;
        }
        switchy_async::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(window.state.lock().unwrap().queue.len(), WINDOW);
    let started = std::time::Instant::now();
    cancellation.cancel();
    let outcome = switchy_async::time::timeout(Duration::from_secs(10), call)
        .await
        .map_err(|_| author::Error::failed("a cancelled credit wait did not end"))?
        .unwrap();
    assert!(outcome.is_err(), "a cancelled stream succeeded");
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "cancellation took {:?}",
        started.elapsed()
    );
    assert_eq!(window.state.lock().unwrap().queue.len(), WINDOW);
    Ok(())
}

#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn bench_workloads_run_bundled_and_as_a_dylib() {
    both_modes(contract).await.unwrap();
}
