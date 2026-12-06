//! IPC frames as a peer receives them: framing, then the payload decoded by
//! envelope kind with `bmux_ipc::decode` (positional), as client and server do.
#![no_main]

use bmux_ipc::frame::{decode_frame_exact, encode_frame, try_decode_frame};
use bmux_ipc::{Envelope, EnvelopeKind, Event, Request, Response};
use libfuzzer_sys::fuzz_target;

/// Decode the payload the way the receiving side does; a decoded payload
/// must re-encode to a payload that decodes to the same value.
fn check_payload(envelope: &Envelope) {
    fn round_trip<T>(payload: &[u8])
    where
        T: serde::Serialize + serde::de::DeserializeOwned + PartialEq + std::fmt::Debug,
    {
        if let Ok(value) = bmux_ipc::decode::<T>(payload) {
            let encoded = bmux_ipc::encode(&value).expect("decoded payload re-encodes");
            assert_eq!(bmux_ipc::decode::<T>(&encoded).ok(), Some(value));
        }
    }
    match envelope.kind {
        EnvelopeKind::Request => round_trip::<Request>(&envelope.payload),
        EnvelopeKind::Response => round_trip::<Response>(&envelope.payload),
        EnvelopeKind::Event => round_trip::<Event>(&envelope.payload),
    }
}

fuzz_target!(|data: &[u8]| {
    if let Ok(envelope) = decode_frame_exact(data) {
        let frame = encode_frame(&envelope).expect("decoded envelope re-encodes");
        assert_eq!(decode_frame_exact(&frame).ok(), Some(envelope.clone()));
        check_payload(&envelope);
    }

    // The streaming reader must agree with the exact one on the frame it
    // consumes, and never consume more than it was given.
    let mut buffer = data.to_vec();
    if let Ok(Some(envelope)) = try_decode_frame(&mut buffer) {
        let consumed = data.len() - buffer.len();
        assert!(consumed <= data.len());
        assert_eq!(decode_frame_exact(&data[..consumed]).ok(), Some(envelope));
    }

    let _ = bmux_ipc::frame::decode_frame_compressed(data);
    let mut compressed = data.to_vec();
    let _ = bmux_ipc::frame::try_decode_frame_compressed(&mut compressed);
});
