#![no_main]

use bmux_recording_protocol::{DisplayTrackEnvelope, RecordingSummary, read_frames};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let _ = read_frames::<DisplayTrackEnvelope>(data);
    let _ = read_frames::<RecordingSummary>(data);
});
