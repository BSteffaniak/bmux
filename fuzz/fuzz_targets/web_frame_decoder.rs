//! Browser frames as the live relay receives them from publishers: the
//! bounded positional decoder behind `bmux_web_renderer::wire`.
#![no_main]

use bmux_web_renderer::{decode_binary_with_resources, encode_binary, resource_requirements};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let _ = resource_requirements(data);
    if let Ok(frame) = decode_binary_with_resources(data, None, &[]) {
        let encoded = encode_binary(&frame).expect("decoded frame re-encodes");
        let decoded = decode_binary_with_resources(&encoded, None, &[]);
        assert_eq!(decoded.ok(), Some(frame));
    }
});
