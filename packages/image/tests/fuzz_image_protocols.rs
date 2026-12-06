//! Deterministic adversarial fuzzer for `bmux_image`'s `ImageInterceptor` and
//! `ImageRegistry` across Sixel, Kitty, and iTerm2 escape streams.

use bmux_image::{ImageInterceptor, ImageRegistry};
use std::time::{Duration, Instant};

struct XorShift64(u64);

impl XorShift64 {
    const fn new(seed: u64) -> Self {
        Self(if seed == 0 {
            0xface_b00c_1234_5678
        } else {
            seed
        })
    }

    const fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    #[allow(clippy::cast_possible_truncation)]
    const fn next_u32(&mut self) -> u32 {
        self.next_u64() as u32
    }

    fn pick<T: Copy>(&mut self, slice: &[T]) -> T {
        let index = (self.next_u32() as usize) % slice.len();
        slice[index]
    }

    fn range(&mut self, lo: usize, hi_exclusive: usize) -> usize {
        if hi_exclusive <= lo {
            return lo;
        }
        lo + (self.next_u32() as usize) % (hi_exclusive - lo)
    }
}

fn push_kitty_sequence(rng: &mut XorShift64, out: &mut Vec<u8>) {
    let headers: &[&[u8]] = &[
        b"\x1b_Ga=T,f=100,i=1;",
        b"\x1b_Ga=t,f=32,s=2,v=2,m=1;",
        b"\x1b_Gm=0;",
        b"\x1b_Ga=d,d=a;",
        b"\x1b_Ga=p,i=999999,c=500,r=500;",
        b"\x1b_Ga=q,f=24,s=999999999,v=999999999;",
        b"\x1b_Ginvalid===,,;",
    ];
    out.extend_from_slice(rng.pick(headers));
    let payload_len = rng.range(0, 512);
    for _ in 0..payload_len {
        out.push(rng.pick(b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/=!@#"));
    }
    if !rng.next_u32().is_multiple_of(5) {
        out.extend_from_slice(b"\x1b\\");
    }
}

fn push_sixel_sequence(rng: &mut XorShift64, out: &mut Vec<u8>) {
    let prefixes: &[&[u8]] = &[
        b"\x1bPq",
        b"\x1bP0;1;0q",
        b"\x1bP\"1;1;10;10q",
        b"\x1bP999999;999999q",
    ];
    out.extend_from_slice(rng.pick(prefixes));
    let body_len = rng.range(0, 512);
    for _ in 0..body_len {
        out.push(rng.pick(b"#0;2;100;50;0!99~-$\"?@ABC"));
    }
    if !rng.next_u32().is_multiple_of(5) {
        out.extend_from_slice(b"\x1b\\");
    }
}

fn push_iterm2_sequence(rng: &mut XorShift64, out: &mut Vec<u8>) {
    let headers: &[&[u8]] = &[
        b"\x1b]1337;File=inline=1;width=10;height=5:",
        b"\x1b]1337;File=inline=1;size=999999999:",
        b"\x1b]1337;File=name=Zm9v;inline=0:",
        b"\x1b]1337;File=;;;:",
    ];
    out.extend_from_slice(rng.pick(headers));
    let payload_len = rng.range(0, 512);
    for _ in 0..payload_len {
        out.push(rng.pick(b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/=*"));
    }
    match rng.next_u32() % 3 {
        0 => out.push(0x07),
        1 => out.extend_from_slice(b"\x1b\\"),
        _ => {}
    }
}

fn generate_image_stream(rng: &mut XorShift64, ops: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(ops * 64);
    for _ in 0..ops {
        match rng.next_u32() % 6 {
            0 => push_kitty_sequence(rng, &mut out),
            1 => push_sixel_sequence(rng, &mut out),
            2 => push_iterm2_sequence(rng, &mut out),
            3 => out.extend_from_slice(b"normal terminal text \x1b[31mred\x1b[0m\r\n"),
            4 => {
                // Oversized burst to exercise payload cap
                out.extend_from_slice(b"\x1b_Ga=T,f=100;");
                out.resize(out.len() + 4096, b'A');
                out.extend_from_slice(b"\x1b\\");
            }
            _ => {
                let len = rng.range(1, 24);
                for _ in 0..len {
                    #[allow(clippy::cast_possible_truncation)]
                    out.push(rng.next_u32() as u8);
                }
            }
        }
    }
    out
}

#[test]
fn fuzz_image_interceptor_and_registry_bounded_and_panic_free() {
    const SEEDS: u64 = 48;
    const MAX_ENCODED_BYTES: usize = 2048;
    const MAX_REGISTRY_IMAGES: usize = 32;
    const MAX_REGISTRY_BYTES: usize = 256 * 1024;
    let started = Instant::now();

    for seed in 1..=SEEDS {
        let mut rng = XorShift64::new(seed.wrapping_mul(0x517c_c1b7_2722_0a95));
        let mut interceptor = ImageInterceptor::with_max_encoded_bytes(MAX_ENCODED_BYTES);
        let mut registry = ImageRegistry::new(MAX_REGISTRY_IMAGES, MAX_REGISTRY_BYTES);

        let stream = generate_image_stream(&mut rng, 80);
        let mut offset = 0usize;
        while offset < stream.len() {
            let chunk_len = rng.range(1, 41).min(stream.len() - offset);
            let result = interceptor.process(&stream[offset..offset + chunk_len]);
            offset += chunk_len;

            for event in result.events {
                registry.handle_event(event, 8, 16);
            }
            assert!(
                registry.images().len() <= MAX_REGISTRY_IMAGES,
                "seed={seed}: registry exceeded max_images"
            );
        }

        interceptor.reset();
        let _ = registry.take_replies();
    }

    assert!(
        started.elapsed() < Duration::from_secs(20),
        "image protocol fuzz exceeded time budget: {:?}",
        started.elapsed()
    );
}
