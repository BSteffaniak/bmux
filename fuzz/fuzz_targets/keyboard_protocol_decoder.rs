//! Terminal key input through the CSI-u and legacy decoders.
#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    if let Some(decoded) = bmux_keyboard::csi_u::decode(data) {
        assert!((1..=data.len()).contains(&decoded.consumed));
        // Whatever stroke a sequence decodes to, its own encoding decodes to
        // the same stroke (a shifted letter is encoded by its unshifted key).
        if let Some(encoded) = bmux_keyboard::csi_u::encode(&decoded.stroke) {
            let again = bmux_keyboard::csi_u::decode(&encoded).expect("encoded stroke decodes");
            assert_eq!(again.stroke.binding(), decoded.stroke.binding());
        }
    }
    if let Some(decoded) = bmux_keyboard::legacy::decode_escape(data) {
        assert!((1..=data.len()).contains(&decoded.consumed));
    }
    if let Some(&first) = data.first() {
        let _ = bmux_keyboard::legacy::decode_single(first);
    }
});
