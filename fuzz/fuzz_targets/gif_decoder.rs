//! GIF files from anywhere: decoding never panics, stays within its memory
//! limit, and composites every frame it decodes onto a screen of the declared
//! size.
#![no_main]

use bmux_gif::{Compositor, Decoder};
use libfuzzer_sys::fuzz_target;

const LIMIT: u64 = 1 << 22;

fuzz_target!(|data: &[u8]| {
    if let Ok(mut decoder) = Decoder::new(data, LIMIT) {
        for _ in 0..256 {
            match decoder.next_frame() {
                Ok(Some(frame)) => {
                    let info = frame.info;
                    assert_eq!(
                        frame.rgba.len(),
                        usize::from(info.width) * usize::from(info.height) * 4
                    );
                    assert!(frame.rgba.len() as u64 <= LIMIT);
                }
                _ => break,
            }
        }
    }
    if let Ok(mut compositor) = Compositor::new(data, LIMIT) {
        let screen = usize::from(compositor.width()) * usize::from(compositor.height()) * 4;
        for _ in 0..256 {
            match compositor.next_frame() {
                Ok(Some(frame)) => assert_eq!(frame.rgba.len(), screen),
                _ => break,
            }
        }
    }
});
