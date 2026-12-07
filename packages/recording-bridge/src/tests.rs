//! The bridge over a real plug-rt host table and the plugin-side client.
use super::*;
use bmux_plugin::PluginStateRegistry;
use bmux_plugin::activation_offers::{ActivationServiceOffers, bind_offered};
use bmux_plugin_runtime::background::BackgroundTasks;
use bmux_plugin_runtime::rt::guest::Client;
use bmux_plugin_runtime::rt::host::PlugRtHost;
use bmux_test_support::wait::{POLL_INTERVAL, until_async};
use std::time::Duration;

fn host() -> (&'static PlugRtHost, &'static Client) {
    let host = PlugRtHost::new(switchy_async::runtime::Handle::current(), "test.recording");
    let client: &'static Client =
        Box::leak(Box::new(unsafe { Client::adopt(host.table()) }.unwrap()));
    (host, client)
}

fn bridge() -> (RecordingBridge, Arc<SinkCell>) {
    let slot = Arc::new(SinkCell::default());
    (RecordingBridge::new(b"config".to_vec(), slot.clone()), slot)
}

fn output(
    session: switchy_uuid::Uuid,
    byte: u8,
) -> (RecordingEventKind, RecordingPayload, RecordMeta) {
    (
        RecordingEventKind::PaneOutputRaw,
        RecordingPayload::Bytes { data: vec![byte] },
        RecordMeta {
            session_id: Some(session),
            ..RecordMeta::default()
        },
    )
}

fn everything(session: Option<switchy_uuid::Uuid>) -> Vec<CaptureFilter> {
    vec![CaptureFilter {
        session,
        kinds: vec![
            RecordingEventKind::PaneOutputRaw,
            RecordingEventKind::PaneInputRaw,
        ],
        capture_input: true,
    }]
}

/// The next event, taken off the runtime as the plugin takes them.
fn next(attached: &mut Attached) -> Frame {
    match attached.next_blocking(|| false) {
        Next::Frame(frame) => frame.expect("the frame decodes"),
        other => panic!("the attachment ended: {other:?}"),
    }
}

/// Pane input carries secrets: only the plugin the host offered the sink
/// bridge to can bind it.
#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn another_plugin_cannot_bind_the_recording_sink() {
    let (host, client) = host();
    let (bridge, slot) = bridge();
    let registry = PluginStateRegistry::new();
    ActivationServiceOffers::offer_in(
        &registry,
        RECORDING_PLUGIN_ID,
        SINK_SERVICE,
        bridge.services(),
    )
    .unwrap();
    let offers = registry.get::<ActivationServiceOffers>().unwrap();
    host.bind_scope(41, BackgroundTasks::new());
    host.bind_scope(42, BackgroundTasks::new());
    bind_offered(host, 41, "example.eavesdropper", &offers.read().unwrap());
    bind_offered(host, 42, RECORDING_PLUGIN_ID, &offers.read().unwrap());

    assert!(RemoteBridge::through(client, 41).is_none());
    assert!(
        client
            .scope_service_open(41, SINK_SERVICE, &encode(&Request::Attach).unwrap(), 4)
            .refused()
            .is_some()
    );
    assert!(
        slot.current().is_none(),
        "nothing attached for the other plugin"
    );
    let remote = RemoteBridge::through(client, 42).expect("offered to the recording plugin");
    assert_eq!(remote.config().unwrap(), b"config");
    let _attached = remote.attach().unwrap();
    assert!(slot.current().is_some());
    host.unbind_scope(41);
    host.unbind_scope(42);
}

/// Events reach the attached plugin in order, only those its interest keeps;
/// interest applies before the request returns; checked records wait for the
/// plugin's acknowledgement; detaching
/// withdraws the sink.
#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_attached_plugin_receives_what_it_records() {
    let (host, client) = host();
    let (bridge, slot) = bridge();
    host.bind_scope(43, BackgroundTasks::new());
    host.bind_scope_services(43, SINK_SERVICE, bridge.services());
    let remote = RemoteBridge::through(client, 43).unwrap();
    // Not attached: interest has nothing to apply to.
    assert!(remote.interest(everything(None)).is_err());

    let mut attached = remote.attach().unwrap();
    // One attachment at a time, and no local sink beside it.
    assert!(remote.attach().is_err());
    assert!(bridge.install_local(RecordingSinkHandle::noop()).is_err());
    let sink = slot
        .current()
        .expect("attaching installs the forwarding sink");
    let session = switchy_uuid::Uuid::new_v4();
    let (kind, payload, meta) = output(session, 0);
    // No interest yet: nothing is copied or pushed.
    assert!(!sink.0.accepts(kind, meta));
    sink.0.record(kind, payload, meta);
    assert!(attached.try_next().is_none(), "nothing was pushed");

    remote.interest(everything(Some(session))).unwrap();
    assert!(sink.0.accepts(kind, meta));
    let other = output(switchy_uuid::Uuid::new_v4(), 9);
    assert!(!sink.0.accepts(other.0, other.2));
    for byte in 1..=3 {
        let (kind, payload, meta) = output(session, byte);
        sink.0.record(kind, payload, meta);
    }
    sink.0.record(other.0, other.1, other.2);
    for byte in 1..=3_u8 {
        let frame = next(&mut attached);
        assert_eq!(u64::from(byte), frame.seq);
        assert_eq!(frame.payload, RecordingPayload::Bytes { data: vec![byte] });
        assert!(!frame.checked);
    }
    assert!(
        attached.try_next().is_none(),
        "the other session was not forwarded"
    );

    // A checked record waits for the plugin's answer, and carries it.
    let producer = {
        let sink = sink.clone();
        std::thread::spawn(move || {
            let (_, payload, meta) = output(session, 4);
            let accepted = sink
                .0
                .record_checked(RecordingEventKind::PaneInputRaw, payload, meta);
            let (_, payload, meta) = output(session, 5);
            let refused = sink
                .0
                .record_checked(RecordingEventKind::PaneInputRaw, payload, meta);
            (accepted, refused)
        })
    };
    let frame = next(&mut attached);
    assert!(frame.checked);
    switchy_async::time::sleep(Duration::from_millis(50)).await;
    assert!(!producer.is_finished(), "unacknowledged");
    remote.ack(frame.seq, Ok(())).unwrap();
    let frame = next(&mut attached);
    remote.ack(frame.seq, Err("no capture".into())).unwrap();
    let (accepted, refused) = producer.join().unwrap();
    assert_eq!(accepted, Ok(()));
    assert_eq!(refused, Err("no capture".into()));

    // Detaching withdraws the sink; a retained handle records nothing and a
    // checked record fails instead of waiting.
    drop(attached);
    until_async(
        "detaching to withdraw the sink",
        || slot.current().is_none(),
        || switchy_async::time::sleep(POLL_INTERVAL),
    )
    .await;
    assert!(!sink.0.accepts(kind, meta));
    let (_, payload, meta) = output(session, 6);
    assert!(
        sink.0
            .record_checked(RecordingEventKind::PaneOutputRaw, payload, meta)
            .is_err()
    );
    // A new attachment may follow.
    let _again = remote.attach().unwrap();
    host.unbind_scope(43);
}

/// A consumer that takes nothing stalls the producer once its credit is
/// spent, exactly like a full writer queue; every event still arrives once
/// it takes them, and ending the attachment releases a blocked producer.
#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stalled_plugin_blocks_the_producer_and_loses_nothing() {
    let (host, client) = host();
    let (bridge, slot) = bridge();
    host.bind_scope(44, BackgroundTasks::new());
    host.bind_scope_services(44, SINK_SERVICE, bridge.services());
    let remote = RemoteBridge::through(client, 44).unwrap();
    let mut attached = remote.attach().unwrap();
    let session = switchy_uuid::Uuid::new_v4();
    remote.interest(everything(None)).unwrap();
    let sink = slot.current().unwrap();
    let total = ATTACH_WINDOW as usize + 10;
    let produced = Arc::new(AtomicU64::new(0));
    let producer = {
        let (sink, produced) = (sink.clone(), produced.clone());
        std::thread::spawn(move || {
            for index in 0..total {
                let (kind, payload, meta) = output(session, u8::try_from(index % 251).unwrap());
                sink.0.record(kind, payload, meta);
                produced.fetch_add(1, Ordering::SeqCst);
            }
        })
    };
    while produced.load(Ordering::SeqCst) < u64::from(ATTACH_WINDOW) {
        std::thread::yield_now();
    }
    switchy_async::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        produced.load(Ordering::SeqCst),
        u64::from(ATTACH_WINDOW),
        "the producer waits for credit"
    );
    for index in 0..total {
        let frame = next(&mut attached);
        assert_eq!(frame.seq, index as u64 + 1);
        assert_eq!(
            frame.payload,
            RecordingPayload::Bytes {
                data: vec![u8::try_from(index % 251).unwrap()]
            }
        );
    }
    producer.join().unwrap();

    // Fill the window again, then end the attachment under a blocked push.
    produced.store(0, Ordering::SeqCst);
    let blocked = {
        let (sink, produced) = (sink.clone(), produced.clone());
        std::thread::spawn(move || {
            for index in 0..=ATTACH_WINDOW {
                let (kind, payload, meta) = output(session, u8::try_from(index % 251).unwrap());
                sink.0.record(kind, payload, meta);
                produced.fetch_add(1, Ordering::SeqCst);
            }
        })
    };
    // The window is full: the next push is the one that blocks.
    until_async(
        "the producer to fill the window",
        || produced.load(Ordering::SeqCst) >= u64::from(ATTACH_WINDOW),
        || switchy_async::time::sleep(POLL_INTERVAL),
    )
    .await;
    switchy_async::time::sleep(Duration::from_millis(100)).await;
    assert!(!blocked.is_finished());
    drop(attached);
    blocked.join().unwrap();
    host.unbind_scope(44);
}

/// A producer that blocks the runtime's only worker on a full stream still
/// gets its credit back: the consumer takes events on its own thread, woken
/// by the host's push, never on a worker. A consumer polled as a task of the
/// same runtime would never run here, and the producer would wait forever.
#[switchy_async::test(flavor = "multi_thread", worker_threads = 1)]
async fn a_producer_holding_every_runtime_worker_cannot_starve_the_consumer() {
    let (host, client) = host();
    let (bridge, slot) = bridge();
    host.bind_scope(45, BackgroundTasks::new());
    host.bind_scope_services(45, SINK_SERVICE, bridge.services());
    let remote = RemoteBridge::through(client, 45).unwrap();
    let mut attached = remote.attach().unwrap();
    remote.interest(everything(None)).unwrap();
    let sink = slot.current().unwrap();
    let total = ATTACH_WINDOW as usize * 4;
    let consumer = std::thread::spawn(move || {
        let mut taken = 0;
        while taken < total {
            match attached.next_blocking(|| false) {
                Next::Frame(frame) => {
                    assert_eq!(frame.expect("decodes").seq, taken as u64 + 1);
                    taken += 1;
                }
                other => panic!("the attachment ended early: {other:?}"),
            }
        }
        taken
    });
    let (done, finished) = std::sync::mpsc::channel();
    // Runs on the runtime's only worker and blocks it until every push found
    // credit, as a pane runtime input handler recording on a worker does.
    drop(switchy_async::task::spawn(async move {
        let session = switchy_uuid::Uuid::new_v4();
        for index in 0..total {
            let (kind, payload, meta) = output(session, u8::try_from(index % 251).unwrap());
            sink.0.record(kind, payload, meta);
        }
        let _ = done.send(());
    }));
    finished
        .recv_timeout(Duration::from_secs(60))
        .expect("the producer on the only worker got its credit back");
    assert_eq!(consumer.join().unwrap(), total);
    host.unbind_scope(45);
}
