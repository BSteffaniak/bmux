#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let _ = bmux_ipc::frame::decode_frame_exact(data);
    let _ = bmux_ipc::frame::decode_frame_compressed(data);

    let mut buf = data.to_vec();
    let _ = bmux_ipc::frame::try_decode_frame(&mut buf);

    let mut compressed_buf = data.to_vec();
    let _ = bmux_ipc::frame::try_decode_frame_compressed(&mut compressed_buf);
});
