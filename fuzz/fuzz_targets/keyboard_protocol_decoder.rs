#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let _ = bmux_keyboard::csi_u::decode(data);
    let _ = bmux_keyboard::legacy::decode_escape(data);
    if let Some(&first) = data.first() {
        let _ = bmux_keyboard::legacy::decode_single(first);
    }
});
