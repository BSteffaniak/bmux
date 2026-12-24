//! PTY output through the image interceptor and registry, in chunks the
//! input chooses, with the registry held to its limits.
#![no_main]

use bmux_image::{ImageInterceptor, ImageRegistry};
use bmux_test_support::rng::XorShift64;
use libfuzzer_sys::fuzz_target;

const MAX_ENCODED_BYTES: usize = 64 * 1024;
const MAX_IMAGES: usize = 16;
const MAX_REGISTRY_BYTES: usize = 256 * 1024;
const CELL_WIDTH_PX: u16 = 8;
const CELL_HEIGHT_PX: u16 = 16;
const MAX_CHUNK: usize = 64;

fuzz_target!(|data: &[u8]| {
    // The first byte seeds the chunking; the rest is the output.
    let Some((&schedule, output)) = data.split_first() else {
        return;
    };
    let mut rng = XorShift64::new(u64::from(schedule));
    let mut interceptor = ImageInterceptor::with_max_encoded_bytes(MAX_ENCODED_BYTES);
    let mut registry = ImageRegistry::new(MAX_IMAGES, MAX_REGISTRY_BYTES);

    let mut rest = output;
    let mut filtered = 0;
    while !rest.is_empty() {
        let (chunk, tail) = rest.split_at(rng.range(1, MAX_CHUNK + 1).min(rest.len()));
        let result = interceptor.process(chunk);
        // Filtering only removes bytes (a held sequence start may come out
        // with a later chunk).
        filtered += result.filtered.len();
        assert!(filtered <= output.len() - tail.len());
        for event in result.events {
            registry.handle_event(event, CELL_WIDTH_PX, CELL_HEIGHT_PX);
        }
        let images = registry.images();
        assert!(images.len() <= MAX_IMAGES);
        let bytes: usize = images
            .iter()
            .map(|image| {
                image.payload.raw.as_deref().map_or(0, <[u8]>::len)
                    + image
                        .payload
                        .pixels
                        .as_ref()
                        .map_or(0, |pixels| pixels.data.len())
            })
            .sum();
        assert!(bytes <= MAX_REGISTRY_BYTES);
        rest = tail;
    }
    let _ = registry.take_replies();
});
