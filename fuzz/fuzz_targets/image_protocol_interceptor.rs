#![no_main]

use bmux_image::{ImageInterceptor, ImageRegistry};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let mut interceptor = ImageInterceptor::with_max_encoded_bytes(64 * 1024);
    let mut registry = ImageRegistry::new(16, 256 * 1024);

    let result = interceptor.process(data);
    for event in result.events {
        registry.handle_event(event, 8, 16);
    }
    let _ = registry.take_replies();
});
