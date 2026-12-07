//! Recording files as the recording plugin reads them back: length-prefixed
//! stable-codec frames of display track and timeline event envelopes.
#![no_main]

use bmux_ipc::{ErrorCode, Event};
use bmux_recording_protocol::{
    read_frames, write_frame, DisplayTrackEnvelope, RecordingEventEnvelope,
};
use libfuzzer_sys::fuzz_target;

/// Frames read from `data` stay within it and write back to bytes that read
/// as the same frames.
fn check<T>(data: &[u8])
where
    T: serde::Serialize + serde::de::DeserializeOwned + PartialEq + std::fmt::Debug,
{
    let Ok(read) = read_frames::<T>(data) else {
        return;
    };
    assert!(read.bytes_remaining <= data.len());
    let mut written = Vec::new();
    for frame in &read.frames {
        write_frame(&mut written, frame).expect("decoded frame re-encodes");
    }
    let reread = read_frames::<T>(&written).expect("re-encoded frames decode");
    assert_eq!(reread.bytes_remaining, 0);
    assert_eq!(reread.frames, read.frames);
}

fuzz_target!(|data: &[u8]| {
    check::<DisplayTrackEnvelope>(data);
    check::<RecordingEventEnvelope<Event, ErrorCode>>(data);
});
