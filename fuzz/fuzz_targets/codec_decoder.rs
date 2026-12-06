#![no_main]

use bmux_codec::DecodeLimits;
use bmux_ipc::Envelope;
use libfuzzer_sys::fuzz_target;

const LIMITS: DecodeLimits = DecodeLimits {
    max_input_bytes: 64 * 1024,
    max_blob_bytes: 32 * 1024,
    max_container_entries: 1024,
    max_total_entries: 4096,
};

fuzz_target!(|data: &[u8]| {
    let _ = bmux_codec::from_bytes::<Envelope>(data);
    let _ = bmux_codec::from_typed_bytes::<Envelope>(data);
    let _ = bmux_codec::from_positional_bytes_bounded::<Envelope>(data, LIMITS);
});
