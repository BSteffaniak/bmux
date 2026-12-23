use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use switchy_async::time::timeout;

use super::*;

const SECOND: Duration = Duration::from_secs(1);
const MINUTE: Duration = Duration::from_secs(60);

type Counted = (Feed<Result<u32, String>>, Arc<AtomicU32>);

/// A feed whose `n`th look finds `of(n)`, and how often it looked.
fn counted(
    attention: &Attention,
    pushes: Option<Pushes>,
    of: fn(u32) -> Result<u32, String>,
) -> Counted {
    let count = Arc::new(AtomicU32::new(0));
    let shared = Arc::clone(&count);
    let feed = snapshots(attention, pushes, move || {
        std::future::ready(of(shared.fetch_add(1, Ordering::SeqCst) + 1))
    });
    (feed, count)
}

async fn within<T>(feed: &mut Feed<T>, time: Duration) -> Option<T> {
    timeout(time, feed.next()).await.ok().flatten()
}

fn channel() -> (mpsc::BoundedSender<Push>, Pushes) {
    let (tx, rx) = mpsc::channel(8);
    let pushes = stream::unfold(rx, |mut rx| async move {
        let push = rx.recv().await?;
        Some((push, rx))
    });
    (tx, Box::pin(pushes))
}

#[switchy_async::test(start_paused = true)]
async fn a_feed_speaks_only_of_changes() {
    let attention = Attention::new(MINUTE);
    let (mut feed, count) = counted(&attention, None, |n| Ok(n / 4));
    assert_eq!(within(&mut feed, SECOND).await, Some(Ok(0)));
    assert_eq!(within(&mut feed, MINUTE * 5 / 2).await, None);
    assert_eq!(within(&mut feed, MINUTE).await, Some(Ok(1)));
    assert_eq!(count.load(Ordering::SeqCst), 4);
}

#[switchy_async::test(start_paused = true)]
async fn asking_always_gets_an_answer_at_once() {
    let attention = Attention::new(MINUTE);
    let (mut feed, _) = counted(&attention, None, |_| Ok(1));
    within(&mut feed, SECOND).await.unwrap().unwrap();
    attention.check();
    assert_eq!(within(&mut feed, SECOND).await, Some(Ok(1)));
    // Even when nobody is said to be looking.
    attention.set_looking(false);
    attention.check();
    assert_eq!(within(&mut feed, SECOND).await, Some(Ok(1)));
}

#[switchy_async::test(start_paused = true)]
async fn nobody_looking_means_no_looks_until_someone_does() {
    let attention = Attention::new(MINUTE);
    let (mut feed, count) = counted(&attention, None, Ok);
    within(&mut feed, SECOND).await.unwrap().unwrap();
    attention.set_looking(false);
    assert_eq!(within(&mut feed, MINUTE * 60).await, None);
    assert_eq!(count.load(Ordering::SeqCst), 1);
    attention.set_looking(true);
    // Long overdue, so at once.
    assert_eq!(within(&mut feed, SECOND).await, Some(Ok(2)));
}

#[switchy_async::test(start_paused = true)]
async fn an_error_is_told_once_and_so_is_recovery() {
    let attention = Attention::new(MINUTE);
    let (mut feed, _) = counted(&attention, None, |n| match n {
        2 | 3 => Err("down".to_owned()),
        _ => Ok(1),
    });
    assert_eq!(within(&mut feed, SECOND).await, Some(Ok(1)));
    let down = Some(Err("down".to_owned()));
    assert_eq!(within(&mut feed, MINUTE * 3 / 2).await, down);
    assert_eq!(within(&mut feed, MINUTE).await, None);
    assert_eq!(within(&mut feed, MINUTE).await, Some(Ok(1)));
}

#[switchy_async::test(start_paused = true)]
async fn wanting_it_sooner_applies_at_once_and_letting_go_ends_it() {
    let attention = Attention::new(MINUTE * 60);
    let (mut feed, _) = counted(&attention, None, Ok);
    within(&mut feed, SECOND).await.unwrap().unwrap();
    attention.set_within(MINUTE);
    assert_eq!(within(&mut feed, MINUTE * 2).await, Some(Ok(2)));
    drop(attention);
    assert_eq!(timeout(SECOND, feed.next()).await.ok(), Some(None));
}

#[switchy_async::test(start_paused = true)]
async fn a_push_is_heard_soon_and_replaces_asking() {
    let attention = Attention::new(SECOND * 5);
    let (tx, pushes) = channel();
    let (mut feed, count) = counted(&attention, Some(pushes), Ok);
    within(&mut feed, SECOND).await.unwrap().unwrap();
    tx.send(Push::Open).await.unwrap();
    assert_eq!(within(&mut feed, SECOND).await, Some(Ok(2)));
    // While pushes work, five seconds pass without a look.
    assert_eq!(within(&mut feed, SECOND * 50).await, None);
    // Several together are one look.
    for _ in 0..5 {
        tx.send(Push::News).await.unwrap();
    }
    assert_eq!(within(&mut feed, SECOND).await, Some(Ok(3)));
    assert_eq!(within(&mut feed, SECOND * 50).await, None);
    assert_eq!(count.load(Ordering::SeqCst), 3);
    // Without them, it looks as often as it would have.
    tx.send(Push::Lost).await.unwrap();
    assert!(within(&mut feed, SECOND * 6).await.is_some());
}

#[switchy_async::test(start_paused = true)]
async fn a_missed_push_is_made_up_for() {
    let attention = Attention::new(SECOND * 5);
    let (tx, pushes) = channel();
    let (mut feed, _) = counted(&attention, Some(pushes), Ok);
    within(&mut feed, SECOND).await.unwrap().unwrap();
    tx.send(Push::Open).await.unwrap();
    within(&mut feed, SECOND).await.unwrap().unwrap();
    assert_eq!(within(&mut feed, DOUBT + SECOND).await, Some(Ok(3)));
}

#[switchy_async::test(start_paused = true)]
async fn a_push_nobody_saw_is_looked_into_when_someone_looks() {
    let attention = Attention::new(MINUTE * 60);
    attention.set_looking(false);
    let (tx, pushes) = channel();
    let (mut feed, count) = counted(&attention, Some(pushes), Ok);
    within(&mut feed, SECOND).await.unwrap().unwrap();
    tx.send(Push::News).await.unwrap();
    assert_eq!(within(&mut feed, MINUTE).await, None);
    assert_eq!(count.load(Ordering::SeqCst), 1);
    attention.set_looking(true);
    assert_eq!(within(&mut feed, SECOND).await, Some(Ok(2)));
}

#[switchy_async::test(start_paused = true)]
async fn waiting_can_be_interrupted_without_starting_over() {
    let attention = Attention::new(MINUTE);
    let mut wakes = Wakes::new(&attention, None);
    assert_eq!(wakes.next().await, Some(Wake::Asked));
    wakes.looked();
    let start = Instant::now();
    // As in a `select!` whose other branch keeps winning.
    let wake = loop {
        if let Ok(wake) = timeout(SECOND * 7, wakes.next()).await {
            break wake;
        }
    };
    assert_eq!(wake, Some(Wake::Due));
    assert_eq!(start.elapsed().as_secs(), 60);
    wakes.looked();
    wakes.news();
    let soon = timeout(SECOND, wakes.next()).await;
    assert_eq!(soon.ok(), Some(Some(Wake::Due)));
}

#[switchy_async::test(start_paused = true)]
async fn a_dropped_connection_is_made_again() {
    let tries = Arc::new(AtomicU32::new(0));
    let shared = Arc::clone(&tries);
    let mut feed = reconnecting(move || {
        let refused = shared.fetch_add(1, Ordering::SeqCst) == 0;
        std::future::ready(if refused {
            Err("refused")
        } else {
            Ok(stream::iter([Ok("something"), Err("dropped")]))
        })
    });
    let mut heard = Vec::new();
    for _ in 0..5 {
        heard.push(within(&mut feed, MINUTE).await.unwrap());
    }
    let (open, news, lost) = (Push::Open, Push::News, Push::Lost);
    assert_eq!(heard, [lost, open, news, lost, open]);
}

#[switchy_async::test(start_paused = true)]
async fn generated_feeds_end_with_what_generates_them() {
    let mut feed = generate(|tx| async move {
        for i in 0..40 {
            tx.send(i).await.unwrap();
        }
    });
    let mut got = Vec::new();
    while let Some(i) = feed.next().await {
        got.push(i);
    }
    assert_eq!(got, (0..40).collect::<Vec<_>>());
}
