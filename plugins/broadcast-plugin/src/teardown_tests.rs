//! Shutdown while the activation's teardown is dropping the relay worker.
use super::recovery_tests::TestRelay;
use super::*;

/// A controller publishing to a fixture relay, whose worker teardown has dropped.
async fn publishing_without_worker() -> (TestRelay, Controller) {
    let mut server = TestRelay::new(false);
    let controller = Controller::new().unwrap();
    let id = Uuid::new_v4().to_string();
    controller.source(Uuid::new_v4(), &id, true).unwrap();
    let relay = Box::new(server.relay.take().unwrap());
    controller.control(Control::Start(relay, id)).await.unwrap();
    server.event("start");
    let worker = controller.worker.lock().unwrap().take().unwrap();
    worker.abort();
    assert!(worker.await.unwrap_err().is_cancelled());
    (server, controller)
}

/// Asserts that the publication ended, here and at the relay.
fn assert_stopped(server: &TestRelay, controller: &Controller) {
    server.event("stop");
    let status = controller.status().unwrap();
    assert_eq!(
        (status.local.as_str(), status.remote.as_str()),
        ("stopped", "offline")
    );
}

/// A dropped worker closes its queue a moment before its task counts as finished.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shutdown_stops_the_relay_when_the_worker_closed_its_queue_but_is_not_finished() {
    crate::host_io_scope(async {
        let (server, controller) = publishing_without_worker().await;
        assert!(controller.commands.is_closed());
        // Stays in that moment until shutdown waits for something.
        let (finish, finished) = oneshot::channel::<()>();
        *controller.worker.lock().unwrap() = Some(rt::spawn(async move {
            let _ = finished.await;
        }));
        let (stopped, _) = tokio::join!(controller.shutdown_checked(), async { finish.send(()) });
        assert_eq!(stopped, Ok(()));
        assert_stopped(&server, &controller);
        assert_eq!(
            controller.control(Control::Pause).await.err(),
            Some(WORKER_GONE)
        );
    })
    .await;
}

/// The worker can also be dropped with the request in its queue.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shutdown_stops_the_relay_when_the_worker_goes_without_answering() {
    crate::host_io_scope(async {
        let (server, mut controller) = publishing_without_worker().await;
        let (commands, mut requests) = mpsc::channel(1);
        controller.commands = commands;
        *controller.worker.lock().unwrap() = Some(rt::spawn(async move {
            drop(requests.recv().await);
        }));
        assert_eq!(controller.shutdown_checked().await, Ok(()));
        assert_stopped(&server, &controller);
    })
    .await;
}

/// A relay that cannot be reached leaves the stop unconfirmed, which says what to do.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unconfirmed_shutdown_says_what_to_do() {
    crate::host_io_scope(async {
        let (server, controller) = publishing_without_worker().await;
        drop(server);
        assert_eq!(controller.shutdown_checked().await, Err(CLEANUP_REQUIRED));
        assert_eq!(controller.status().unwrap().remote, "stop_unacknowledged");
    })
    .await;
}

/// A worker that does not end is waited for only so long, and kept.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shutdown_waits_only_so_long_for_the_worker_to_end() {
    crate::host_io_scope(async {
        let (_server, controller) = publishing_without_worker().await;
        *controller.worker.lock().unwrap() = Some(rt::spawn(std::future::pending()));
        assert_eq!(controller.shutdown_checked().await, Err(CLEANUP_REQUIRED));
        assert!(controller.worker.lock().unwrap().is_some());
    })
    .await;
}

/// A worker behind on its queue is still there: nothing changes, and a later shutdown works.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shutdown_reports_a_full_queue_as_busy() {
    crate::host_io_scope(async {
        let (server, mut controller) = publishing_without_worker().await;
        let (commands, requests) = mpsc::channel(1);
        controller.commands = commands;
        let (reply, _response) = oneshot::channel();
        let control = Control::Pause;
        assert!(
            controller
                .commands
                .try_send(Request { control, reply })
                .is_ok()
        );
        let (finish, finished) = oneshot::channel::<()>();
        *controller.worker.lock().unwrap() = Some(rt::spawn(async move {
            let _requests = requests;
            let _ = finished.await;
        }));
        assert_eq!(controller.shutdown_checked().await, Err("controller_busy"));
        assert_eq!(controller.status().unwrap().local, "running");
        assert!(server.events.try_recv().is_err());
        finish.send(()).unwrap();
        controller.commands.closed().await;
        assert_eq!(controller.shutdown_checked().await, Ok(()));
        assert_stopped(&server, &controller);
    })
    .await;
}
