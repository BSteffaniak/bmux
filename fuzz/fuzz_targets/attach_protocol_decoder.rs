#![no_main]

use bmux_attach_image_protocol::{AttachPaneImage, AttachPaneImageDelta};
use bmux_attach_layout_protocol::{AttachPaneChunk, AttachScene};
use bmux_codec::DecodeLimits;
use libfuzzer_sys::fuzz_target;

const LIMITS: DecodeLimits = DecodeLimits {
    max_input_bytes: 64 * 1024,
    max_blob_bytes: 32 * 1024,
    max_container_entries: 1024,
    max_total_entries: 4096,
};

fuzz_target!(|data: &[u8]| {
    let _ = bmux_codec::from_bytes::<AttachScene>(data);
    let _ = bmux_codec::from_bytes::<AttachPaneChunk>(data);
    let _ = bmux_codec::from_bytes::<AttachPaneImage>(data);
    let _ = bmux_codec::from_bytes::<AttachPaneImageDelta>(data);
    let _ = bmux_codec::from_positional_bytes_bounded::<AttachScene>(data, LIMITS);
});
