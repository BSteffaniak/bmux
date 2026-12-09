//! Resumable streams over an in-memory link whose carriers a test can cut.
use super::*;
use std::sync::atomic::{AtomicU32, Ordering};
use std::task::{Context, Poll, Waker};
use switchy_async::io::{ReadBuf, duplex, split};

use bmux_test_support::wait::{HANG_GUARD as GUARD, POLL_INTERVAL, until_async};

async fn until(what: &str, ready: impl FnMut() -> bool) {
    until_async(what, ready, || rt::time::sleep(POLL_INTERVAL)).await;
}

/// Cuts every carrier of one route at once.
#[derive(Clone, Default)]
struct Cut(Arc<Mutex<(bool, Vec<Waker>)>>);

impl Cut {
    fn cut(&self) {
        let mut state = self.0.lock().unwrap();
        state.0 = true;
        for waker in state.1.drain(..) {
            waker.wake();
        }
    }

    fn check(&self, cx: &Context<'_>) -> bool {
        let mut state = self.0.lock().unwrap();
        if !state.0 {
            state.1.push(cx.waker().clone());
        }
        state.0
    }
}

fn cut_error() -> io::Error {
    io::Error::new(io::ErrorKind::ConnectionAborted, "route cut")
}

/// One half of a carrier that fails once its route is cut.
struct Cuttable<T> {
    inner: T,
    cut: Cut,
}

impl<T: AsyncRead + Unpin> AsyncRead for Cuttable<T> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if self.cut.check(cx) {
            return Poll::Ready(Err(cut_error()));
        }
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl<T: AsyncWrite + Unpin> AsyncWrite for Cuttable<T> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        if self.cut.check(cx) {
            return Poll::Ready(Err(cut_error()));
        }
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if self.cut.check(cx) {
            return Poll::Ready(Err(cut_error()));
        }
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// A link: carriers open on the current route and reach the acceptor.
struct FakeLink {
    route: AtomicU32,
    cuts: Mutex<HashMap<u32, Cut>>,
    accepted: mpsc::UnboundedSender<Carrier>,
    changes: watch::Sender<u64>,
    opened: AtomicU32,
}

impl FakeLink {
    fn new() -> (Arc<Self>, mpsc::UnboundedReceiver<Carrier>) {
        let (accepted, carriers) = mpsc::unbounded_channel();
        let (changes, _) = watch::channel(0);
        (
            Arc::new(Self {
                route: AtomicU32::new(1),
                cuts: Mutex::new(HashMap::new()),
                accepted,
                changes,
                opened: AtomicU32::new(0),
            }),
            carriers,
        )
    }

    fn cut_of(&self, route: u32) -> Cut {
        self.cuts.lock().unwrap().entry(route).or_default().clone()
    }

    /// Cut every carrier on `route`, and move new ones to `next`.
    fn fail_route(&self, route: u32, next: u32) {
        self.route.store(next, Ordering::SeqCst);
        self.cut_of(route).cut();
        self.changes.send_modify(|count| *count += 1);
    }

    /// Move new carriers to `next` without cutting the old route.
    fn switch(&self, next: u32) {
        self.route.store(next, Ordering::SeqCst);
        self.changes.send_modify(|count| *count += 1);
    }
}

struct LinkOpener(Arc<FakeLink>);

impl Opener for LinkOpener {
    fn open(&self) -> OpenFuture {
        let link = Arc::clone(&self.0);
        Box::pin(async move {
            let route = link.route.load(Ordering::SeqCst);
            let cut = link.cut_of(route);
            let (near, far) = duplex(16 * 1024);
            let (near_read, near_write) = split(near);
            let (far_read, far_write) = split(far);
            let wrap_read = |inner| -> CarrierRecv {
                Box::pin(Cuttable {
                    inner,
                    cut: cut.clone(),
                })
            };
            let wrap_write = |inner| -> CarrierSend {
                Box::pin(Cuttable {
                    inner,
                    cut: cut.clone(),
                })
            };
            link.opened.fetch_add(1, Ordering::SeqCst);
            link.accepted
                .send(Carrier {
                    route,
                    send: wrap_write(far_write),
                    recv: wrap_read(far_read),
                })
                .map_err(|_| io::Error::other("the acceptor is gone"))?;
            Ok(Carrier {
                route,
                send: wrap_write(near_write),
                recv: wrap_read(near_read),
            })
        })
    }

    fn current_route(&self) -> Option<u32> {
        Some(self.0.route.load(Ordering::SeqCst))
    }
}

/// The accepting side: every new stream goes to `streams`, with its kind.
fn serve_kinds(
    acceptor: Acceptor,
    mut carriers: mpsc::UnboundedReceiver<Carrier>,
) -> mpsc::UnboundedReceiver<(StreamKind, DuplexStream)> {
    let (streams_tx, streams) = mpsc::unbounded_channel();
    drop(rt::spawn_named("test-accept", async move {
        while let Some(carrier) = carriers.recv().await {
            let acceptor = acceptor.clone();
            let streams_tx = streams_tx.clone();
            drop(rt::spawn_named("test-accept-one", async move {
                if let Ok(Some(accepted)) = acceptor.accept(carrier).await {
                    let _ = streams_tx.send(accepted);
                }
            }));
        }
    }));
    streams
}

/// [`serve_kinds`] for session streams alone.
fn serve(
    acceptor: Acceptor,
    carriers: mpsc::UnboundedReceiver<Carrier>,
) -> mpsc::UnboundedReceiver<DuplexStream> {
    let mut accepted = serve_kinds(acceptor, carriers);
    let (streams_tx, streams) = mpsc::unbounded_channel();
    drop(rt::spawn_named("test-sessions", async move {
        while let Some((kind, stream)) = accepted.recv().await {
            assert_eq!(kind, StreamKind::Session);
            let _ = streams_tx.send(stream);
        }
    }));
    streams
}

/// A session stream over `opener`, counted in a ledger of its own.
async fn open_session(
    opener: Arc<dyn Opener>,
    changes: watch::Receiver<u64>,
    window: Duration,
) -> io::Result<DuplexStream> {
    open(opener, changes, window, StreamKind::Session, Arc::default()).await
}

struct Pair {
    link: Arc<FakeLink>,
    acceptor: Acceptor,
    client: DuplexStream,
    host: DuplexStream,
}

async fn pair(window: Duration) -> Pair {
    let (link, carriers) = FakeLink::new();
    let acceptor = Acceptor::new(
        link.changes.subscribe(),
        window,
        &[(StreamKind::Session, 8)],
        Arc::default(),
    );
    let mut streams = serve(acceptor.clone(), carriers);
    let client = open_session(
        Arc::new(LinkOpener(Arc::clone(&link))),
        link.changes.subscribe(),
        window,
    )
    .await
    .unwrap();
    let host = rt::time::timeout(GUARD, streams.recv())
        .await
        .unwrap()
        .unwrap();
    Pair {
        link,
        acceptor,
        client,
        host,
    }
}

fn pattern(length: usize, seed: u8) -> Vec<u8> {
    (0..length)
        .map(|index| {
            let byte = u8::try_from(index % 251).unwrap();
            byte.wrapping_mul(31).wrapping_add(seed)
        })
        .collect()
}

/// Write all of `bytes` and finish, while the other direction is read.
async fn write_then_finish(mut stream: WriteHalf<DuplexStream>, bytes: Vec<u8>) {
    stream.write_all(&bytes).await.unwrap();
    stream.shutdown().await.unwrap();
}

async fn read_all(mut stream: ReadHalf<DuplexStream>) -> Vec<u8> {
    let mut out = Vec::new();
    stream.read_to_end(&mut out).await.unwrap();
    out
}

#[tokio::test(flavor = "multi_thread")]
async fn bytes_cross_both_ways_and_both_ends_finish() {
    let Pair {
        client,
        host,
        acceptor,
        ..
    } = pair(RESUME_WINDOW).await;
    let (client_read, client_write) = split(client);
    let (host_read, host_write) = split(host);
    let up = pattern(300_000, 1);
    let down = pattern(500_000, 2);
    let tasks = async {
        tokio::join!(
            write_then_finish(client_write, up.clone()),
            write_then_finish(host_write, down.clone()),
            read_all(host_read),
            read_all(client_read),
        )
    };
    let ((), (), at_host, at_client) = rt::time::timeout(GUARD, tasks).await.unwrap();
    assert_eq!(at_host, up);
    assert_eq!(at_client, down);
    // Both sides done: the acceptor forgets the stream.
    until("the acceptor to forget the stream", || acceptor.is_empty()).await;
}

/// Cut the route under a stream while both directions carry more than a
/// window: every byte arrives once, in order, over the next route.
#[tokio::test(flavor = "multi_thread")]
async fn a_cut_route_resumes_on_the_next_without_a_gap_or_a_repeat() {
    let Pair {
        link, client, host, ..
    } = pair(RESUME_WINDOW).await;
    let (client_read, client_write) = split(client);
    let (host_read, host_write) = split(host);
    let up = pattern(3 * WINDOW, 3);
    let down = pattern(3 * WINDOW + 17, 4);
    // The host's reader cuts the route under the stream twice, mid-transfer.
    let cutting_reader = {
        let link = Arc::clone(&link);
        async move {
            let mut host_read = host_read;
            let mut out = Vec::new();
            let mut buffer = vec![0; 32 * 1024];
            let mut cuts = [(WINDOW / 2, 1, 2), (2 * WINDOW, 2, 3)]
                .into_iter()
                .peekable();
            loop {
                let count = host_read.read(&mut buffer).await.unwrap();
                if count == 0 {
                    return out;
                }
                out.extend_from_slice(&buffer[..count]);
                if let Some(&(at, route, next)) = cuts.peek()
                    && out.len() >= at
                {
                    link.fail_route(route, next);
                    cuts.next();
                }
            }
        }
    };
    let tasks = async {
        tokio::join!(
            write_then_finish(client_write, up.clone()),
            write_then_finish(host_write, down.clone()),
            cutting_reader,
            read_all(client_read),
        )
    };
    let ((), (), at_host, at_client) = rt::time::timeout(GUARD, tasks).await.unwrap();
    assert_eq!(at_host.len(), up.len());
    assert!(
        at_host == up,
        "the host read other bytes than the client wrote"
    );
    assert!(
        at_client == down,
        "the client read other bytes than the host wrote"
    );
    assert!(
        link.opened.load(Ordering::SeqCst) >= 3,
        "the stream never resumed"
    );
}

/// A switch moves the stream to the new route before the old one goes:
/// cutting the old route afterwards loses nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_switch_moves_the_stream_before_the_old_route_goes() {
    let Pair {
        link, client, host, ..
    } = pair(RESUME_WINDOW).await;
    let (mut client_read, mut client_write) = split(client);
    let (mut host_read, mut host_write) = split(host);
    client_write.write_all(b"before").await.unwrap();
    let mut buffer = [0; 6];
    host_read.read_exact(&mut buffer).await.unwrap();
    assert_eq!(&buffer, b"before");
    link.switch(2);
    until("the stream to move", || {
        link.opened.load(Ordering::SeqCst) == 2
    })
    .await;
    // Moved: the old route can go.
    link.cut_of(1).cut();
    host_write.write_all(b"after").await.unwrap();
    let mut buffer = [0; 5];
    rt::time::timeout(GUARD, client_read.read_exact(&mut buffer))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&buffer, b"after");
    assert_eq!(
        link.opened.load(Ordering::SeqCst),
        2,
        "the cut of a route the stream had left made it resume again"
    );
}

/// With no carrier back within the window, both ends fail instead of hanging.
#[tokio::test(flavor = "multi_thread")]
async fn a_stream_without_a_carrier_past_its_window_fails() {
    let Pair {
        link, client, host, ..
    } = pair(Duration::from_millis(300)).await;
    // Every route cut, and new carriers cut as they open.
    for route in 1..=3 {
        link.cut_of(route).cut();
    }
    link.fail_route(1, 2);
    let (mut client_read, _client_write) = split(client);
    let (mut host_read, _host_write) = split(host);
    let mut buffer = [0; 1];
    let at_client = rt::time::timeout(GUARD, client_read.read(&mut buffer))
        .await
        .unwrap();
    assert!(matches!(at_client, Ok(0) | Err(_)), "{at_client:?}");
    let at_host = rt::time::timeout(GUARD, host_read.read(&mut buffer))
        .await
        .unwrap();
    assert!(matches!(at_host, Ok(0) | Err(_)), "{at_host:?}");
}

/// A link whose carriers never open (a route out of stream credit waits
/// rather than failing).
struct StalledOpener;

impl Opener for StalledOpener {
    fn open(&self) -> OpenFuture {
        Box::pin(std::future::pending())
    }

    fn current_route(&self) -> Option<u32> {
        Some(1)
    }
}

/// Opening a stream whose carrier never comes fails within the window
/// instead of hanging.
#[tokio::test(flavor = "multi_thread")]
async fn a_stream_whose_carrier_never_opens_fails_within_its_window() {
    let (_changes_tx, changes) = watch::channel(0);
    let opened = rt::time::timeout(
        GUARD,
        open(
            Arc::new(StalledOpener),
            changes,
            Duration::from_millis(200),
            StreamKind::Session,
            Arc::new(Ledger::default()),
        ),
    )
    .await
    .expect("the open is bounded by the window");
    assert_eq!(opened.unwrap_err().kind(), io::ErrorKind::TimedOut);
}

/// Past its stream limit an acceptor refuses new streams, and a resume of a
/// stream it does not have is refused as unknown.
#[tokio::test(flavor = "multi_thread")]
async fn an_acceptor_refuses_streams_past_its_limit_and_unknown_resumes() {
    let (link, carriers) = FakeLink::new();
    let acceptor = Acceptor::new(
        link.changes.subscribe(),
        RESUME_WINDOW,
        &[(StreamKind::Session, 1)],
        Arc::default(),
    );
    let mut streams = serve(acceptor.clone(), carriers);
    let opener: Arc<dyn Opener> = Arc::new(LinkOpener(Arc::clone(&link)));
    let first = open_session(Arc::clone(&opener), link.changes.subscribe(), RESUME_WINDOW)
        .await
        .unwrap();
    let _first_host = streams.recv().await.unwrap();
    let refused = open_session(Arc::clone(&opener), link.changes.subscribe(), RESUME_WINDOW)
        .await
        .unwrap_err();
    assert_eq!(refused.kind(), io::ErrorKind::ConnectionRefused);
    let unknown = reopen(
        opener,
        Header {
            op: OP_RESUME,
            id: [7; 16],
            received: 0,
            kind: 0,
        },
        RESUME_WINDOW,
    )
    .await
    .unwrap_err();
    assert_eq!(unknown.kind(), io::ErrorKind::NotFound);
    drop(first);
}

#[test]
fn frames_round_trip_and_malformed_ones_are_refused() {
    let frames = [
        Frame::Data {
            offset: 9,
            bytes: b"hello".to_vec(),
        },
        Frame::Ack {
            delivered: 42,
            end: true,
        },
        Frame::End { offset: 7 },
        Frame::Reset,
    ];
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        for frame in frames {
            let mut recv: CarrierRecv = Box::pin(std::io::Cursor::new(frame.encode()));
            assert_eq!(Frame::read(&mut recv).await.unwrap(), Some(frame));
            assert_eq!(Frame::read(&mut recv).await.unwrap(), None);
        }
        for bad in [
            vec![9],
            vec![FRAME_ACK, 0, 0, 0, 0, 0, 0, 0, 0, 2],
            // A data frame larger than the limit.
            [
                vec![FRAME_DATA],
                vec![0; 8],
                1_000_000_u32.to_be_bytes().to_vec(),
            ]
            .concat(),
        ] {
            let mut recv: CarrierRecv = Box::pin(std::io::Cursor::new(bad));
            assert!(Frame::read(&mut recv).await.is_err());
        }
    });
}

#[test]
fn a_stream_refuses_data_past_what_it_received_and_acks_of_unsent_bytes() {
    let (events, _) = mpsc::unbounded_channel();
    let mut stream = Stream::new([0; 16], StreamKind::Session, Arc::default(), events);
    assert!(
        stream
            .frame(Frame::Data {
                offset: 5,
                bytes: vec![1],
            })
            .is_err()
    );
    assert!(
        stream
            .frame(Frame::Ack {
                delivered: 1,
                end: false,
            })
            .is_err()
    );
    // A repeat is dropped by offset.
    for _ in 0..2 {
        stream
            .frame(Frame::Data {
                offset: 0,
                bytes: b"abc".to_vec(),
            })
            .unwrap();
    }
    stream
        .frame(Frame::Data {
            offset: 1,
            bytes: b"bcd".to_vec(),
        })
        .unwrap();
    assert_eq!(stream.pending.iter().copied().collect::<Vec<_>>(), b"abcd");
    assert!(
        stream.frame(Frame::End { offset: 2 }).is_err(),
        "an end before received data"
    );
}

/// An acceptor that takes forwards next to sessions, each kind up to its own
/// limit: it says which kinds it takes, hands each stream over with its
/// kind, refuses a kind it does not take, and counts each kind's streams and
/// bytes in its ledger.
#[tokio::test(flavor = "multi_thread")]
async fn streams_carry_their_kind_within_each_kinds_limit() {
    let (link, carriers) = FakeLink::new();
    let host_ledger = Arc::new(Ledger::default());
    let acceptor = Acceptor::new(
        link.changes.subscribe(),
        RESUME_WINDOW,
        &[(StreamKind::Session, 2), (StreamKind::Forward, 1)],
        Arc::clone(&host_ledger),
    );
    let mut streams = serve_kinds(acceptor.clone(), carriers);
    let opener: Arc<dyn Opener> = Arc::new(LinkOpener(Arc::clone(&link)));
    assert_eq!(
        accepted_kinds(opener.as_ref()).await.unwrap(),
        Accepts::Kinds(vec![StreamKind::Session, StreamKind::Forward])
    );
    let client_ledger = Arc::new(Ledger::default());
    let open_kind = |kind| {
        open(
            Arc::clone(&opener),
            link.changes.subscribe(),
            RESUME_WINDOW,
            kind,
            Arc::clone(&client_ledger),
        )
    };
    let mut forward = open_kind(StreamKind::Forward).await.unwrap();
    let (kind, mut at_host) = rt::time::timeout(GUARD, streams.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(kind, StreamKind::Forward);
    // The forward limit is the forward kind's alone.
    let busy = open_kind(StreamKind::Forward).await.unwrap_err();
    assert_eq!(busy.kind(), io::ErrorKind::ConnectionRefused);
    let _session = open_kind(StreamKind::Session).await.unwrap();
    let (kind, _session_at_host) = streams.recv().await.unwrap();
    assert_eq!(kind, StreamKind::Session);

    forward.write_all(b"ping").await.unwrap();
    let mut buffer = [0; 4];
    at_host.read_exact(&mut buffer).await.unwrap();
    assert_eq!(&buffer, b"ping");
    at_host.write_all(b"pong!").await.unwrap();
    let mut buffer = [0; 5];
    forward.read_exact(&mut buffer).await.unwrap();
    let report = client_ledger.report();
    let forwards = &report.kinds[1];
    assert_eq!(forwards.kind, "forward");
    assert_eq!((forwards.open, forwards.opened), (1, 1));
    assert_eq!((forwards.bytes_sent, forwards.bytes_received), (4, 5));
    assert_eq!((report.kinds[0].open, report.kinds[0].opened), (1, 1));
    let host_forwards = &host_ledger.report().kinds[1];
    assert_eq!(
        (host_forwards.bytes_sent, host_forwards.bytes_received),
        (5, 4)
    );

    // Ended on both sides: the forward's slot is free again.
    drop(forward);
    drop(at_host);
    until("the forward to end", || {
        client_ledger.report().kinds[1].open == 0 && host_ledger.report().kinds[1].open == 0
    })
    .await;
    let _again = open_kind(StreamKind::Forward).await.unwrap();

    // An acceptor that takes sessions only refuses a forward, and says so.
    let (link, carriers) = FakeLink::new();
    let sessions_only = Acceptor::new(
        link.changes.subscribe(),
        RESUME_WINDOW,
        &[(StreamKind::Session, 2)],
        Arc::default(),
    );
    let _streams = serve_kinds(sessions_only, carriers);
    let opener: Arc<dyn Opener> = Arc::new(LinkOpener(Arc::clone(&link)));
    assert_eq!(
        accepted_kinds(opener.as_ref()).await.unwrap(),
        Accepts::Kinds(vec![StreamKind::Session])
    );
    let refused = open(
        opener,
        link.changes.subscribe(),
        RESUME_WINDOW,
        StreamKind::Forward,
        Arc::default(),
    )
    .await
    .unwrap_err();
    assert_eq!(refused.kind(), io::ErrorKind::Unsupported);
}

/// An acceptor from before kinds reads a header's fixed part, knows neither
/// a new stream of a kind nor the question, and closes the carrier without
/// an answer: the opener reads that as [`Accepts::Unanswered`], on the
/// carrier's route.
#[tokio::test(flavor = "multi_thread")]
async fn an_acceptor_from_before_kinds_leaves_the_question_unanswered() {
    let (link, mut carriers) = FakeLink::new();
    drop(rt::spawn_named("test-old-acceptor", async move {
        while let Some(mut carrier) = carriers.recv().await {
            let mut header = [0; 29];
            if carrier.recv.read_exact(&mut header).await.is_ok() {
                // What an old acceptor does with an operation it does not know.
                assert!(header[4] > OP_RESUME, "{header:?}");
            }
            drop(carrier);
        }
    }));
    let opener = LinkOpener(Arc::clone(&link));
    assert_eq!(
        accepted_kinds(&opener).await.unwrap(),
        Accepts::Unanswered { route: 1 }
    );
}

/// Streams that together write far more than the link's budget all finish
/// with their bytes intact: past the budget each sends a frame at a time,
/// and what the ledger holds never strays much past it and drains to
/// nothing.
#[tokio::test(flavor = "multi_thread")]
async fn streams_share_the_links_budget_and_all_finish() {
    const BUDGET: usize = 256 * 1024;
    const STREAMS: u8 = 4;
    let (link, carriers) = FakeLink::new();
    let host_ledger = Arc::new(Ledger::with_budget(BUDGET));
    let acceptor = Acceptor::new(
        link.changes.subscribe(),
        RESUME_WINDOW,
        &[(StreamKind::Forward, usize::from(STREAMS))],
        Arc::clone(&host_ledger),
    );
    let mut streams = serve_kinds(acceptor, carriers);
    let client_ledger = Arc::new(Ledger::with_budget(BUDGET));
    let opener: Arc<dyn Opener> = Arc::new(LinkOpener(Arc::clone(&link)));
    let mut transfers = Vec::new();
    for seed in 0..STREAMS {
        let client = open(
            Arc::clone(&opener),
            link.changes.subscribe(),
            RESUME_WINDOW,
            StreamKind::Forward,
            Arc::clone(&client_ledger),
        )
        .await
        .unwrap();
        let (_, host) = streams.recv().await.unwrap();
        let bytes = pattern(3 * BUDGET, seed);
        let (_client_read, client_write) = split(client);
        let (host_read, _host_write) = split(host);
        let ledger = Arc::clone(&client_ledger);
        transfers.push(tokio::spawn(async move {
            // The host reads slowly, so the client's bytes pile up unacknowledged.
            let reader = async move {
                let mut host_read = host_read;
                let mut out = Vec::new();
                let mut buffer = vec![0; 16 * 1024];
                loop {
                    let count = host_read.read(&mut buffer).await.unwrap();
                    if count == 0 {
                        return out;
                    }
                    out.extend_from_slice(&buffer[..count]);
                    assert!(
                        ledger.buffered() <= BUDGET + usize::from(STREAMS) * 2 * MAX_FRAME,
                        "the link holds {} bytes",
                        ledger.buffered()
                    );
                    tokio::task::yield_now().await;
                }
            };
            let (read, ()) = tokio::join!(reader, write_then_finish(client_write, bytes.clone()));
            assert!(read == bytes, "stream {seed} read other bytes");
        }));
    }
    rt::time::timeout(GUARD, async {
        for transfer in transfers {
            transfer.await.unwrap();
        }
    })
    .await
    .unwrap();
    until("the link's budget to drain", || {
        client_ledger.buffered() == 0
    })
    .await;
    assert_eq!(
        client_ledger.report().kinds[1].bytes_sent,
        3 * u64::try_from(BUDGET).unwrap() * u64::from(STREAMS)
    );
}
