use super::*;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

fn fixture(task: switchy_async::task::JoinHandle<Result<()>>) -> NativePreparation {
    let (committed, _receiver) = switchy_async::sync::oneshot::channel();
    let (abandoned, _abandonment) = switchy_async::sync::oneshot::channel();
    NativePreparation {
        task,
        committed: Some(committed),
        abandoned: Some(abandoned),
    }
}

#[switchy_async::test]
async fn lost_preparation_never_polls_or_replays_attachment() {
    let task = switchy_async::task::spawn(async { bmux_error::bail!("lease lost") });
    while !task.is_finished() {
        switchy_async::task::yield_now().await;
    }
    let effects = Arc::new(AtomicUsize::new(0));
    let observed = effects.clone();
    let result = fixture(task)
        .run(async move {
            observed.fetch_add(1, Ordering::SeqCst);
            Ok(())
        })
        .await;
    assert!(result.is_err());
    assert_eq!(effects.load(Ordering::SeqCst), 0);
}

#[switchy_async::test]
async fn released_preparation_allows_exactly_one_attachment_future() {
    let task = switchy_async::task::spawn(async { Ok(()) });
    let effects = Arc::new(AtomicUsize::new(0));
    let observed = effects.clone();
    fixture(task)
        .run(async move {
            observed.fetch_add(1, Ordering::SeqCst);
            Ok(())
        })
        .await
        .unwrap();
    assert_eq!(effects.load(Ordering::SeqCst), 1);
}

#[switchy_async::test]
async fn drop_requests_abandonment_and_commit_is_one_shot() {
    let (committed, receiver) = switchy_async::sync::oneshot::channel();
    let (abandoned, abandonment) = switchy_async::sync::oneshot::channel();
    let mut preparation = NativePreparation {
        task: switchy_async::task::spawn(async { std::future::pending().await }),
        committed: Some(committed),
        abandoned: Some(abandoned),
    };
    preparation.commit_callback()();
    receiver.await.unwrap();
    drop(preparation);
    abandonment.await.unwrap();
}
