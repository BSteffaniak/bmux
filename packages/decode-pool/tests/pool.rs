//! Behaviour of the pool. With the `simulator` feature each test runs under many schedules, and
//! twice under each to show that it replays; a lost wake is then a reported deadlock.

use std::collections::BTreeMap;
use switchy_thread::sync::mpsc::{Receiver, Sender, channel};
use switchy_thread::sync::{Arc, Mutex};

use bmux_decode_pool::{Cancel, DecodePool, Finished, Limits, Panicked, Refusal, Request};

#[cfg(not(feature = "simulator"))]
fn check(scenario: impl Fn()) {
    for _ in 0..20 {
        scenario();
    }
}

#[cfg(feature = "simulator")]
fn check(scenario: impl Fn()) {
    use switchy_thread::simulator;
    let mut schedules = std::collections::BTreeSet::new();
    for seed in 0..200 {
        let run = || {
            let outcome = simulator::run(seed, &scenario);
            if let Err(panic) = outcome.result {
                eprintln!("seed {seed}");
                std::panic::resume_unwind(panic);
            }
            assert!(outcome.report.leaked.is_empty(), "seed {seed}");
            outcome.report.trace_hash
        };
        let hash = run();
        assert_eq!(run(), hash, "seed {seed} replays");
        schedules.insert(hash);
    }
    assert!(schedules.len() > 20, "{} schedules", schedules.len());
}

type Pool<S, T> = DecodePool<&'static str, u32, S, T>;

const fn ask<S>(
    key: &'static str,
    content: u32,
    source: S,
    bytes: usize,
) -> Request<&'static str, u32, S> {
    Request {
        key,
        content,
        source,
        bytes,
    }
}

fn limits(threads: usize, queue: usize, bytes: usize) -> Limits {
    Limits {
        threads,
        queue,
        bytes,
    }
}

/// A decode the test lets go on: it says it started, then waits.
struct Gate {
    started: Sender<()>,
    go: Receiver<()>,
}

/// A pool of gated decodes, their starts and the wakes.
struct Gated {
    pool: Pool<Gate, ()>,
    started: Receiver<()>,
    start: Sender<()>,
    wakes: Receiver<()>,
}

impl Gated {
    fn new(limits: Limits) -> Self {
        let (woken, wakes) = channel();
        let (start, started) = channel();
        let pool = DecodePool::new(
            limits,
            |gate: Gate, _: &Cancel| {
                gate.started.send(()).unwrap();
                gate.go.recv().unwrap();
            },
            move || woken.send(()).unwrap(),
        );
        Self {
            pool,
            started,
            start,
            wakes,
        }
    }

    fn gate(&self) -> (Sender<()>, Gate) {
        let (go, wait) = channel();
        (
            go,
            Gate {
                started: self.start.clone(),
                go: wait,
            },
        )
    }

    fn contents(&self) -> Vec<(&'static str, u32)> {
        self.pool
            .take()
            .into_iter()
            .map(|done| {
                done.result.unwrap();
                (done.key, done.content)
            })
            .collect()
    }
}

#[test]
fn every_wanted_image_arrives() {
    check(|| {
        let (woken, wakes) = channel();
        let pool: Pool<u32, u32> = DecodePool::new(
            limits(3, 2, 8),
            |source, _| source * 10,
            move || woken.send(()).unwrap(),
        );
        let mut missing: BTreeMap<&str, u32> = ["a", "b", "c", "d", "e", "f"]
            .into_iter()
            .zip(1..)
            .collect();
        // A frame loop: it draws only when woken.
        loop {
            for done in pool.take() {
                let content = missing.remove(done.key).expect("delivered once");
                assert_eq!((done.content, done.result), (content, Ok(content * 10)));
            }
            if missing.is_empty() {
                break;
            }
            for (_, refusal) in pool.want(missing.iter().map(|(key, n)| ask(key, *n, *n, 3))) {
                assert_eq!(refusal, Refusal::QueueFull);
            }
            wakes.recv().unwrap();
        }
        pool.shutdown();
    });
}

#[test]
fn a_running_decode_ends_first_and_only_the_latest_of_the_queued_follows() {
    check(|| {
        let g = Gated::new(limits(2, 4, 8));
        let (go, gate) = g.gate();
        g.pool.want([ask("a", 1, gate, 1)]);
        g.started.recv().unwrap();
        // Replaced twice meanwhile; content 2 never runs, or its closed gate would panic.
        let (_, gate) = g.gate();
        g.pool.want([ask("a", 2, gate, 1)]);
        let (go_third, gate) = g.gate();
        g.pool.want([ask("a", 3, gate, 1)]);
        assert!(g.started.try_recv().is_err(), "one decode per image");
        go.send(()).unwrap();
        g.wakes.recv().unwrap();
        g.started.recv().unwrap();
        assert!(g.pool.is_ready());
        // The older content is delivered: a picture to show until the newest is there.
        assert_eq!(g.contents(), [("a", 1)]);
        assert!(!g.pool.is_ready());
        go_third.send(()).unwrap();
        g.wakes.recv().unwrap();
        assert_eq!(g.contents(), [("a", 3)]);
        g.pool.shutdown();
    });
}

#[test]
fn asking_again_changes_nothing() {
    check(|| {
        let g = Gated::new(limits(2, 4, 8));
        let (go, gate) = g.gate();
        g.pool.want([ask("a", 1, gate, 1)]);
        g.started.recv().unwrap();
        // Its gate is closed: running it would panic.
        assert!(g.pool.want([ask("a", 1, g.gate().1, 1)]).is_empty());
        go.send(()).unwrap();
        g.wakes.recv().unwrap();
        // Finished and not taken yet.
        g.pool.want([ask("a", 1, g.gate().1, 1)]);
        assert_eq!(g.contents(), [("a", 1)]);
        g.pool.shutdown();
    });
}

#[test]
fn images_that_disappear_are_cancelled_and_give_their_room_back() {
    check(|| {
        let (woken, wakes) = channel();
        let (started, starts) = channel();
        let pool: Pool<bool, bool> = DecodePool::new(
            limits(1, 4, 8),
            move |spin, cancel| {
                started.send(()).unwrap();
                while spin && !cancel.is_cancelled() {
                    switchy_thread::thread::yield_now();
                }
                spin
            },
            move || woken.send(()).unwrap(),
        );
        // The first runs until it is cancelled and takes all the room; the second waits.
        pool.want([ask("a", 1, true, 8), ask("b", 1, true, 1)]);
        starts.recv().unwrap();
        pool.want([ask("c", 1, false, 8)]);
        wakes.recv().unwrap();
        assert_eq!(
            pool.take(),
            [Finished {
                key: "c",
                content: 1,
                result: Ok(false)
            }]
        );
        assert_eq!(starts.try_iter().count(), 1, "the queued one never ran");
        assert!(wakes.try_recv().is_err(), "nothing else was delivered");
        pool.shutdown();
    });
}

#[test]
fn a_result_of_an_image_that_disappeared_is_discarded() {
    check(|| {
        let (woken, wakes) = channel();
        let pool: Pool<(), ()> =
            DecodePool::new(limits(1, 4, 8), |(), _| (), move || woken.send(()).unwrap());
        pool.want([ask("a", 1, (), 8)]);
        wakes.recv().unwrap();
        pool.want([ask("b", 1, (), 8)]);
        wakes.recv().unwrap();
        let keys: Vec<_> = pool.take().into_iter().map(|done| done.key).collect();
        assert_eq!(keys, ["b"]);
        pool.shutdown();
    });
}

#[test]
fn decodes_wait_for_room_in_order() {
    check(|| {
        let (woken, wakes) = channel();
        let (started, starts) = channel();
        let pool: Pool<char, ()> = DecodePool::new(
            limits(3, 8, 10),
            move |name, _| started.send(name).unwrap(),
            move || woken.send(()).unwrap(),
        );
        let (b, c, d) = (
            ask("b", 1, 'b', 5),
            ask("c", 1, 'c', 9),
            ask("d", 1, 'd', 1),
        );
        assert_eq!(
            pool.want([
                ask("huge", 1, 'h', 11),
                ask("a", 1, 'a', 4),
                b,
                c.clone(),
                d.clone(),
            ]),
            [("huge", Refusal::TooLarge)]
        );
        let mut started: Vec<_> = (0..2).map(|_| starts.recv().unwrap()).collect();
        started.sort_unstable();
        assert_eq!(started, ['a', 'b']);
        wakes.recv().unwrap();
        wakes.recv().unwrap();
        // Their results take 9 of 10: c does not fit, and d does not overtake it.
        assert!(starts.try_recv().is_err());
        assert_eq!(pool.take().len(), 2);
        pool.want([c, d]);
        started = (0..2).map(|_| starts.recv().unwrap()).collect();
        started.sort_unstable();
        assert_eq!(started, ['c', 'd']);
        wakes.recv().unwrap();
        wakes.recv().unwrap();
        assert_eq!(pool.take().len(), 2);
        pool.shutdown();
    });
}

/// A result that counts the bytes of those that exist, and the most there were.
struct Counted(usize, Arc<Mutex<(usize, usize)>>);

impl Drop for Counted {
    fn drop(&mut self) {
        self.1.lock().unwrap().0 -= self.0;
    }
}

#[test]
fn results_nobody_takes_are_freed_before_their_room_is_given_away() {
    check(|| {
        let live = Arc::new(Mutex::new((0, 0)));
        let counted = Arc::clone(&live);
        let pool: Pool<usize, Counted> = DecodePool::new(
            limits(3, 8, 10),
            move |bytes, _| {
                let mut live = counted.lock().unwrap();
                live.0 += bytes;
                live.1 = live.1.max(live.0);
                drop(live);
                Counted(bytes, Arc::clone(&counted))
            },
            || (),
        );
        // Images come and go, and change, without a frame that takes any.
        for content in 0..4 {
            for keys in [["a", "b"], ["b", "c"], ["c", "d"]] {
                pool.want(keys.map(|key| ask(key, content, 4, 4)));
                switchy_thread::thread::yield_now();
            }
        }
        pool.shutdown();
        let (left, most) = *live.lock().unwrap();
        assert_eq!(left, 0);
        assert!(most <= 10, "{most} bytes at once");
    });
}

#[test]
fn a_full_queue_refuses_the_least_urgent() {
    check(|| {
        let g = Gated::new(limits(1, 2, 8));
        let (go, gate) = g.gate();
        g.pool.want([ask("a", 1, gate, 1)]);
        g.started.recv().unwrap();
        let more = ["b", "c", "d", "e"].map(|key| ask(key, 1, g.gate().1, 1));
        let first = ask("a", 1, g.gate().1, 1);
        assert_eq!(
            g.pool.want([first].into_iter().chain(more)),
            [("d", Refusal::QueueFull), ("e", Refusal::QueueFull)]
        );
        g.pool.want([ask("a", 1, g.gate().1, 1)]);
        go.send(()).unwrap();
        g.wakes.recv().unwrap();
        assert_eq!(g.contents(), [("a", 1)]);
        g.pool.shutdown();
    });
}

#[test]
fn a_panicking_decode_is_reported_and_its_thread_goes_on() {
    check(|| {
        let (woken, wakes) = channel();
        let pool: Pool<bool, ()> = DecodePool::new(
            limits(1, 4, 8),
            // As a panic, without the hook's message.
            |fails, _| {
                if fails {
                    std::panic::resume_unwind(Box::new("damaged"));
                }
            },
            move || woken.send(()).unwrap(),
        );
        for (fails, result) in [(true, Err(Panicked)), (false, Ok(()))] {
            pool.want([ask("a", u32::from(fails), fails, 8)]);
            wakes.recv().unwrap();
            assert_eq!(pool.take()[0].result, result);
        }
        pool.shutdown();
    });
}

#[test]
fn a_dropped_pool_cancels_what_runs() {
    check(|| {
        let (started, starts) = channel();
        let (ended, ends) = channel();
        let pool: Pool<(), ()> = DecodePool::new(
            limits(1, 4, 8),
            move |(), cancel| {
                started.send(()).unwrap();
                while !cancel.is_cancelled() {
                    switchy_thread::thread::yield_now();
                }
                ended.send(()).unwrap();
            },
            || panic!("nobody is there to wake"),
        );
        pool.want([ask("a", 1, (), 1), ask("b", 1, (), 1)]);
        starts.recv().unwrap();
        drop(pool);
        ends.recv().unwrap();
        // The thread ended with its decode function, and never ran the second.
        assert!(ends.recv().is_err());
        assert!(starts.try_recv().is_err());
    });
}
