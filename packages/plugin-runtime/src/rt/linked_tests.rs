//! Linked-library runtime access: the image's own runtime in this (bundled)
//! build, and the join set a dynamic build keeps, driven by tasks spawned
//! through the exact dynamic boundary in process.
use super::guest::Client;
use super::host::PlugRtHost;
#[cfg(not(feature = "simulator"))]
use super::io::HostIo;
use super::linked::{self, HandleSet, JoinSet};
use crate::background::BackgroundTasks;
use bmux_test_support::wait::{HANG_GUARD, POLL_INTERVAL, until_async};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
#[cfg(not(feature = "simulator"))]
use switchy_async::io::{AsyncReadExt, AsyncWriteExt};

struct DropFlag(Arc<AtomicBool>);
impl Drop for DropFlag {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

// Not in simulator builds: these are the operating system's sockets.
#[cfg(not(feature = "simulator"))]
#[switchy_async::test]
async fn linked_sockets_are_the_images_own_without_a_host_io_grant() {
    // A host library binds and connects with no plugin scope at all, and a
    // bundled plugin's library is not narrowed by the plugin's grant: both
    // were the runtime's own sockets before plug-rt and still are.
    let narrow = BackgroundTasks::new().with_host_io([HostIo::Signal].iter().collect());
    for scope in [None, Some(&narrow)] {
        let _entered = scope.map(BackgroundTasks::enter);
        let listener = linked::net::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (client, accepted) =
            switchy_async::join!(linked::net::connect(address), listener.accept());
        let mut client = client.unwrap();
        let (mut server, peer) = accepted.unwrap();
        assert_eq!(peer, client.local_addr().unwrap());
        client.write_all(b"ping").await.unwrap();
        let mut buffer = [0; 4];
        server.read_exact(&mut buffer).await.unwrap();
        assert_eq!(&buffer, b"ping");
    }
}

#[switchy_async::test]
async fn linked_tasks_run_outside_any_scope_and_join_sets_collect_in_completion_order() {
    assert_eq!(linked::spawn(async { 3 }).await.unwrap(), 3);
    assert_eq!(linked::spawn_blocking(|| 4).await.unwrap(), 4);

    let mut set = JoinSet::new();
    let (release, released) = switchy_async::sync::oneshot::channel::<()>();
    set.spawn(async move {
        let _ = released.await;
        1
    });
    set.spawn(async { 2 });
    assert_eq!(set.len(), 2);
    assert_eq!(set.join_next().await.unwrap().unwrap(), 2);
    assert!(
        set.try_join_next().is_none(),
        "the first task is still waiting"
    );
    release.send(()).unwrap();
    assert_eq!(set.join_next().await.unwrap().unwrap(), 1);
    assert!(set.join_next().await.is_none());

    let dropped = Arc::new(AtomicBool::new(false));
    let flag = DropFlag(dropped.clone());
    let abort = set.spawn(async move {
        let _flag = flag;
        std::future::pending::<u8>().await
    });
    abort.abort();
    assert!(set.join_next().await.unwrap().unwrap_err().is_cancelled());
    assert!(dropped.load(Ordering::SeqCst));
    assert!(set.is_empty());
}

fn dynamic() -> (&'static PlugRtHost, &'static Client) {
    let host = PlugRtHost::new(switchy_async::runtime::Handle::current(), "test.linked");
    host.assume_fingerprint_match(true);
    let client = unsafe { Client::adopt(host.table()) }.expect("valid host table");
    (host, Box::leak(Box::new(client)))
}

#[switchy_async::test]
async fn a_dynamic_join_set_collects_aborts_and_drops_host_tasks() {
    let (host, client) = dynamic();
    let tasks = BackgroundTasks::new();
    host.bind_scope(5, tasks.clone());
    let mut set = HandleSet(Vec::new());
    let (release, released) = switchy_async::sync::oneshot::channel::<()>();
    set.push(client.spawn(5, "waits", async move {
        let _ = released.await;
        1
    }));
    set.push(client.spawn(5, "ready", async { 2 }));
    assert_eq!(set.join_next().await.unwrap().unwrap(), 2);
    assert!(set.try_join_next().is_none());
    release.send(()).unwrap();
    assert_eq!(set.join_next().await.unwrap().unwrap(), 1);
    assert!(set.join_next().await.is_none());

    // An abort handle cancels a host task the set still holds.
    let aborted = Arc::new(AtomicBool::new(false));
    let flag = DropFlag(aborted.clone());
    let abort = set.push(client.spawn(5, "aborted", async move {
        let _flag = flag;
        std::future::pending::<u8>().await
    }));
    abort.clone().abort();
    assert!(set.join_next().await.unwrap().unwrap_err().is_cancelled());
    assert!(aborted.load(Ordering::SeqCst));

    // Dropping the set aborts what is still running.
    let dropped = Arc::new(AtomicBool::new(false));
    let flag = DropFlag(dropped.clone());
    set.push(client.spawn(5, "dropped", async move {
        let _flag = flag;
        std::future::pending::<u8>().await
    }));
    assert_eq!(set.len(), 1);
    drop(set);
    until_async(
        "the dropped set to abort its task",
        || dropped.load(Ordering::SeqCst),
        || switchy_async::time::sleep(POLL_INTERVAL),
    )
    .await;
    tasks.shutdown(HANG_GUARD).await.unwrap();
}
