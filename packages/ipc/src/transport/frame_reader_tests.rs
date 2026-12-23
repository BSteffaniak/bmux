use super::{FrameReader, READ_BUFFER_BYTES, RELEASE_LARGE_AFTER};
use crate::frame::{
    FrameDecodeError, MAX_COMPRESSED_FRAME_SIZE, MAX_FRAME_PAYLOAD_SIZE, encode_frame,
    encode_frame_compressed,
};
use crate::transport::IpcTransportError;
use crate::{Envelope, EnvelopeKind};
use proptest::prelude::*;
use std::collections::VecDeque;
use std::future::Future as _;
use std::io;
use std::pin::{Pin, pin};
use std::task::{Context, Poll, Waker};
use switchy_async::io::{AsyncRead, ReadBuf};

/// One poll of a [`Scripted`] stream.
#[derive(Debug, Clone)]
enum Step {
    /// At most this many bytes are here.
    Ready(usize),
    Pending,
}

/// A stream whose polls follow a script, then give all that is left.
struct Scripted {
    bytes: Vec<u8>,
    position: usize,
    steps: VecDeque<Step>,
    /// Reads that returned bytes, and the most room one offered.
    reads: usize,
    widest: usize,
}

impl Scripted {
    fn new(bytes: Vec<u8>, steps: impl IntoIterator<Item = Step>) -> Self {
        Self {
            bytes,
            position: 0,
            steps: steps.into_iter().collect(),
            reads: 0,
            widest: 0,
        }
    }
}

impl AsyncRead for Scripted {
    fn poll_read(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let most = match this.steps.pop_front() {
            Some(Step::Pending) => return Poll::Pending,
            Some(Step::Ready(most)) => most.max(1),
            None => usize::MAX,
        };
        let left = &this.bytes[this.position..];
        let read = left.len().min(most).min(buf.remaining());
        buf.put_slice(&left[..read]);
        this.position += read;
        this.reads += usize::from(read > 0);
        this.widest = this.widest.max(buf.capacity());
        Poll::Ready(Ok(()))
    }
}

type Received = Result<Envelope, IpcTransportError>;

/// Poll a fresh `recv` once, and drop it.
fn recv_once(reader: &mut FrameReader, stream: &mut Scripted) -> Option<Received> {
    let mut cx = Context::from_waker(Waker::noop());
    match pin!(reader.recv(stream)).poll(&mut cx) {
        Poll::Ready(result) => Some(result.map(|(envelope, _)| envelope)),
        Poll::Pending => None,
    }
}

/// Receive a frame, dropping the future at every wait.
fn recv_dropping(reader: &mut FrameReader, stream: &mut Scripted) -> Received {
    loop {
        if let Some(result) = recv_once(reader, stream) {
            return result;
        }
    }
}

fn is_eof(result: &Received) -> bool {
    matches!(result, Err(IpcTransportError::Io(error))
        if error.kind() == io::ErrorKind::UnexpectedEof)
}

/// An envelope whose payload tells every position apart.
fn envelope(id: u64, payload_len: usize) -> Envelope {
    let payload = (0..payload_len)
        .map(|index| u8::try_from((index * 31 + index / 251 + usize::try_from(id).unwrap()) % 256))
        .collect::<Result<_, _>>()
        .unwrap();
    Envelope::new(id, EnvelopeKind::Event, payload)
}

fn frame(envelope: &Envelope, compressed: bool) -> Vec<u8> {
    if compressed {
        encode_frame_compressed(envelope, None).unwrap()
    } else {
        encode_frame(envelope).unwrap()
    }
}

fn reader(compressed: bool) -> FrameReader {
    let mut reader = FrameReader::default();
    if compressed {
        reader.enable_compression();
    }
    reader
}

/// The envelope whose frame takes exactly `frame_len` bytes, header included.
fn envelope_framed_in(frame_len: usize) -> Envelope {
    let near = frame_len - 64;
    let overhead = frame(&envelope(1, near), false).len() - near;
    let envelope = envelope(1, frame_len - overhead);
    assert_eq!(frame(&envelope, false).len(), frame_len);
    envelope
}

#[test]
fn one_read_takes_every_frame_that_is_here() {
    let sent: Vec<_> = (0..100).map(|id| envelope(id, 100)).collect();
    let bytes = sent.iter().flat_map(|sent| frame(sent, false)).collect();
    let mut stream = Scripted::new(bytes, []);
    let mut reader = reader(false);
    for sent in &sent {
        assert_eq!(recv_once(&mut reader, &mut stream).unwrap().unwrap(), *sent);
    }
    assert_eq!(stream.reads, 1);
    assert!(is_eof(&recv_once(&mut reader, &mut stream).unwrap()));
}

#[test]
fn a_frame_arriving_byte_by_byte_survives_a_drop_at_each() {
    for compressed in [false, true] {
        let sent = [envelope(1, 40), envelope(2, 0), envelope(3, 300)];
        let bytes: Vec<u8> = sent
            .iter()
            .flat_map(|sent| frame(sent, compressed))
            .collect();
        let steps = bytes.iter().flat_map(|_| [Step::Pending, Step::Ready(1)]);
        let mut stream = Scripted::new(bytes.clone(), steps);
        let mut reader = reader(compressed);
        for sent in &sent {
            assert_eq!(recv_dropping(&mut reader, &mut stream).unwrap(), *sent);
        }
    }
}

#[test]
fn a_long_frame_is_read_to_its_end_and_no_further() {
    let long = envelope(1, 3 * READ_BUFFER_BYTES);
    let after = envelope(2, 10);
    let mut bytes = frame(&long, false);
    let long_len = bytes.len();
    bytes.extend(frame(&after, false));
    // Dropped in the header, in the part the read buffer took, and in the rest.
    let steps = [
        Step::Ready(3),
        Step::Pending,
        Step::Ready(1000),
        Step::Pending,
        Step::Ready(READ_BUFFER_BYTES),
        Step::Pending,
    ];
    let mut stream = Scripted::new(bytes, steps);
    let mut reader = reader(false);
    assert_eq!(recv_dropping(&mut reader, &mut stream).unwrap(), long);
    assert_eq!(stream.position, long_len);
    // The rest of a long frame goes straight to its own buffer.
    assert!(stream.widest > READ_BUFFER_BYTES);
    assert_eq!(recv_dropping(&mut reader, &mut stream).unwrap(), after);
}

#[test]
fn frames_around_the_read_buffer_size_are_whole() {
    for frame_len in READ_BUFFER_BYTES - 2..=READ_BUFFER_BYTES + 2 {
        // A frame before it leaves it across the buffer's end.
        let sent = [
            envelope(7, 500),
            envelope_framed_in(frame_len),
            envelope(8, 9),
        ];
        let bytes = sent.iter().flat_map(|sent| frame(sent, false)).collect();
        let mut stream = Scripted::new(bytes, []);
        let mut reader = reader(false);
        for sent in &sent {
            assert_eq!(recv_dropping(&mut reader, &mut stream).unwrap(), *sent);
        }
        assert_eq!(
            reader.large.is_empty(),
            frame_len <= READ_BUFFER_BYTES,
            "{frame_len}"
        );
    }
}

#[test]
fn the_largest_frame_is_received_and_a_larger_one_refused() {
    let largest = envelope_framed_in(super::HEADER_BYTES + MAX_FRAME_PAYLOAD_SIZE);
    let mut stream = Scripted::new(frame(&largest, false), [Step::Ready(5), Step::Pending]);
    let mut plain = reader(false);
    let received = recv_dropping(&mut plain, &mut stream).unwrap();
    assert!(received.payload == largest.payload, "8 MiB, so not printed");
    assert_eq!(plain.large.len(), MAX_FRAME_PAYLOAD_SIZE);

    for (compressed, limit) in [
        (false, MAX_FRAME_PAYLOAD_SIZE),
        (true, MAX_COMPRESSED_FRAME_SIZE),
    ] {
        let header = u32::try_from(limit + 1).unwrap().to_le_bytes().to_vec();
        let mut stream = Scripted::new(header, []);
        let mut reader = reader(compressed);
        // And again: the stream cannot be read past it.
        for _ in 0..2 {
            assert!(matches!(
                recv_once(&mut reader, &mut stream).unwrap(),
                Err(IpcTransportError::FrameDecode(FrameDecodeError::PayloadTooLarge { actual, max }))
                    if actual == limit + 1 && max == limit
            ));
        }
        assert_eq!(reader.large.len(), 0);
    }
}

#[test]
fn a_stream_ending_inside_a_frame_is_an_eof() {
    for payload in [50, 2 * READ_BUFFER_BYTES] {
        let whole = frame(&envelope(1, payload), false);
        for cut in [0, 2, 4, 30, whole.len() - 1] {
            let mut stream = Scripted::new(whole[..cut].to_vec(), []);
            let mut reader = reader(false);
            assert!(is_eof(&recv_dropping(&mut reader, &mut stream)), "{cut}");
        }
    }
}

#[test]
fn a_frame_that_does_not_decode_leaves_the_next_one_readable() {
    let mut bytes = 3_u32.to_le_bytes().to_vec();
    bytes.extend([0xff; 3]);
    let after = envelope(2, 10);
    bytes.extend(frame(&after, false));
    let mut stream = Scripted::new(bytes, []);
    let mut reader = reader(false);
    assert!(matches!(
        recv_once(&mut reader, &mut stream).unwrap(),
        Err(IpcTransportError::FrameDecode(_))
    ));
    assert_eq!(recv_once(&mut reader, &mut stream).unwrap().unwrap(), after);
}

#[test]
fn enabling_compression_applies_to_frames_already_read_ahead() {
    let (plain, compressed) = (envelope(1, 20), envelope(2, 20));
    let mut bytes = frame(&plain, false);
    bytes.extend(frame(&compressed, true));
    let mut stream = Scripted::new(bytes, []);
    let mut reader = reader(false);
    assert_eq!(recv_once(&mut reader, &mut stream).unwrap().unwrap(), plain);
    reader.enable_compression();
    assert_eq!(
        recv_once(&mut reader, &mut stream).unwrap().unwrap(),
        compressed
    );
    assert_eq!(stream.reads, 1);
}

#[test]
fn the_long_frame_buffer_is_reused_then_released() {
    let longer_payload = 2 * READ_BUFFER_BYTES + 100;
    let mut bytes = frame(&envelope(1, 2 * READ_BUFFER_BYTES), false);
    bytes.extend(frame(&envelope(2, longer_payload), false));
    for id in 0..RELEASE_LARGE_AFTER {
        bytes.extend(frame(&envelope(id.into(), 1), false));
    }
    let mut stream = Scripted::new(bytes, []);
    let mut reader = reader(false);
    recv_once(&mut reader, &mut stream).unwrap().unwrap();
    let first = reader.large.as_ptr();
    let sent = envelope(2, longer_payload);
    assert_eq!(recv_once(&mut reader, &mut stream).unwrap().unwrap(), sent);
    assert_eq!(reader.large.as_ptr(), first);
    for received in 1..=RELEASE_LARGE_AFTER {
        recv_once(&mut reader, &mut stream).unwrap().unwrap();
        assert_eq!(reader.large.is_empty(), received == RELEASE_LARGE_AFTER);
    }
}

#[test]
fn a_raw_reader_takes_the_bytes_read_ahead_but_not_a_part_read_frame() {
    let mut bytes = frame(&envelope(1, 5), false);
    bytes.extend(b"raw bytes");
    let mut stream = Scripted::new(bytes, []);
    let mut reader = reader(false);
    recv_once(&mut reader, &mut stream).unwrap().unwrap();
    let mut storage = [0; 4];
    let mut taken = Vec::new();
    loop {
        let mut buf = ReadBuf::new(&mut storage);
        if !reader.read_buffered(&mut buf).unwrap() {
            break;
        }
        taken.extend_from_slice(buf.filled());
    }
    assert_eq!(taken, b"raw bytes");

    let long = frame(&envelope(1, 2 * READ_BUFFER_BYTES), false);
    let mut stream = Scripted::new(long, [Step::Ready(100), Step::Pending]);
    assert!(recv_once(&mut reader, &mut stream).is_none());
    assert!(
        reader
            .read_buffered(&mut ReadBuf::new(&mut storage))
            .is_err()
    );
}

fn step() -> impl Strategy<Value = Step> {
    prop_oneof![
        Just(Step::Pending),
        (1..12_usize).prop_map(Step::Ready),
        (1..2 * READ_BUFFER_BYTES).prop_map(Step::Ready),
    ]
}

fn payload_len() -> impl Strategy<Value = usize> {
    prop_oneof![
        8 => 0..200_usize,
        2 => 0..READ_BUFFER_BYTES,
        1 => READ_BUFFER_BYTES - 64..3 * READ_BUFFER_BYTES,
    ]
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 256, ..ProptestConfig::default() })]

    /// However the bytes arrive and wherever reads are dropped, the envelopes received are
    /// the ones sent, each once and in order.
    #[test]
    fn any_arrival_and_any_drops_give_the_sent_frames(
        payloads in proptest::collection::vec(payload_len(), 1..24),
        steps in proptest::collection::vec(step(), 0..200),
        compressed in any::<bool>(),
    ) {
        let sent: Vec<_> = payloads
            .iter()
            .zip(0..)
            .map(|(len, id)| envelope(id, *len))
            .collect();
        let bytes = sent.iter().flat_map(|sent| frame(sent, compressed)).collect();
        let mut stream = Scripted::new(bytes, steps);
        let mut reader = reader(compressed);
        for sent in &sent {
            let received = recv_dropping(&mut reader, &mut stream).unwrap();
            prop_assert!(received == *sent, "envelope {}", sent.request_id);
        }
        prop_assert!(is_eof(&recv_dropping(&mut reader, &mut stream)));
    }
}
