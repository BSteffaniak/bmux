//! Deterministic adversarial fuzzer for `TerminalGridStream`, `TerminalGrid`,
//! and `TerminalProtocolTracker`.
//!
//! Goal: catch panics, unbounded memory growth, cursor out-of-bounds bugs,
//! and quadratic hangs in VT/ANSI parsing, UTF-8/wide-char handling, and
//! resize/reflow. Uses a deterministic `XorShift64` PRNG so every failure
//! prints the exact seed that reproduces it without requiring nightly or
//! `cargo-fuzz`.

use bmux_terminal_grid::{
    GridLimits, TerminalGridStream, TerminalProtocolTracker, content_text,
    full_screen_repaint_bytes, visible_text,
};
use std::fmt::Write as _;
use std::time::{Duration, Instant};

struct XorShift64(u64);

impl XorShift64 {
    const fn new(seed: u64) -> Self {
        Self(if seed == 0 {
            0xdead_beef_cafe_babe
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

fn push_csi_big_params(rng: &mut XorShift64, out: &mut Vec<u8>) {
    out.extend_from_slice(b"\x1b[");
    let n_params = rng.range(1, 32);
    for i in 0..n_params {
        if i > 0 {
            out.push(if rng.next_u32().is_multiple_of(5) {
                b':'
            } else {
                b';'
            });
        }
        let value: i64 = match rng.next_u32() % 6 {
            0 => 0,
            1 => 1,
            2 => 9_999_999,
            3 => i64::from(i32::MAX),
            4 => 65_535,
            _ => i64::from(rng.next_u32() % 1_000_000),
        };
        let mut num = String::new();
        let _ = write!(num, "{value}");
        out.extend_from_slice(num.as_bytes());
    }
    let final_byte = rng.pick(b"ABCDEFGHJKLMPSTXZ@bdfghlmnsur");
    out.push(final_byte);
}

fn push_csi_private_modes(rng: &mut XorShift64, out: &mut Vec<u8>) {
    out.extend_from_slice(b"\x1b[?");
    let modes: &[u32] = &[
        1, 6, 7, 25, 47, 1000, 1002, 1003, 1004, 1005, 1006, 1047, 1048, 1049, 2004, 2026, 2031,
        999_999,
    ];
    let count = rng.range(1, 5);
    for i in 0..count {
        if i > 0 {
            out.push(b';');
        }
        let mode = rng.pick(modes);
        let mut num = String::new();
        let _ = write!(num, "{mode}");
        out.extend_from_slice(num.as_bytes());
    }
    out.push(rng.pick(b"hl"));
}

fn push_sgr_chaos(rng: &mut XorShift64, out: &mut Vec<u8>) {
    let variants: &[&[u8]] = &[
        b"\x1b[m",
        b"\x1b[0;1;2;3;4;5;7;8;9m",
        b"\x1b[4:0m",
        b"\x1b[4:3;58:2::255:128:0m",
        b"\x1b[38;2;255;0;128;48;5;200m",
        b"\x1b[38;2;999m",
        b"\x1b[38:2:0:10:20:30:40:50m",
        b"\x1b[48;5;999999m",
        b"\x1b[38;5m",
        b"\x1b[;;;1;;;m",
    ];
    out.extend_from_slice(rng.pick(variants));
}

fn push_osc_chaos(rng: &mut XorShift64, out: &mut Vec<u8>) {
    match rng.next_u32() % 5 {
        0 => {
            // OSC 8 hyperlink with large/weird URI
            out.extend_from_slice(b"\x1b]8;id=fuzz;");
            let len = rng.range(0, 256);
            for _ in 0..len {
                out.push(rng.pick(b"abcdef:/?&=_%0123456789\x7f"));
            }
            out.extend_from_slice(if rng.next_u32().is_multiple_of(2) {
                b"\x07"
            } else {
                b"\x1b\\"
            });
        }
        1 => {
            // OSC 0/2 title
            out.extend_from_slice(b"\x1b]2;title-");
            let len = rng.range(0, 64);
            for _ in 0..len {
                out.push(rng.pick(b"abcXYZ0123 \t"));
            }
            out.push(0x07);
        }
        2 => {
            // Unterminated OSC followed by ESC
            out.extend_from_slice(b"\x1b]52;c;AAAA\x1b[H");
        }
        3 => {
            // OSC 22 pointer shape
            out.extend_from_slice(b"\x1b]22;pointer\x1b\\");
        }
        _ => {
            // Garbage OSC
            out.extend_from_slice(b"\x1b]99999;");
            let len = rng.range(0, 128);
            for _ in 0..len {
                #[allow(clippy::cast_possible_truncation)]
                out.push(rng.next_u32() as u8);
            }
            out.extend_from_slice(b"\x1b\\");
        }
    }
}

fn push_dcs_apc_chaos(rng: &mut XorShift64, out: &mut Vec<u8>) {
    match rng.next_u32() % 4 {
        0 => {
            out.extend_from_slice(b"\x1bPq#0;2;0;0;0#0!10~\x1b\\");
        }
        1 => {
            out.extend_from_slice(b"\x1b_Gf=100,a=T;AAAA\x1b\\");
        }
        2 => {
            // Unterminated DCS with embedded ESC
            out.extend_from_slice(b"\x1bP+q544e\x1bXignored");
        }
        _ => {
            // Oversized APC burst
            out.extend_from_slice(b"\x1b_G");
            let len = rng.range(16, 1024);
            out.resize(out.len() + len, b'A');
            if rng.next_u32().is_multiple_of(2) {
                out.extend_from_slice(b"\x1b\\");
            }
        }
    }
}

fn push_unicode_and_text(rng: &mut XorShift64, out: &mut Vec<u8>) {
    let tokens: &[&[u8]] = &[
        b"a",
        b"hello world ",
        b"\r\n",
        b"\n",
        b"\t",
        b"\x08",
        b"\x07",
        "表".as_bytes(),
        "漢字テスト".as_bytes(),
        "e\u{0301}".as_bytes(),
        "\u{2764}\u{fe0f}".as_bytes(),
        "\u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467}\u{200d}\u{1f466}".as_bytes(),
        "\u{1f44d}\u{1f3fd}".as_bytes(),
        b"\xff\xfe\x80\xc0\xaf",
    ];
    let count = rng.range(1, 8);
    for _ in 0..count {
        out.extend_from_slice(rng.pick(tokens));
    }
}

fn generate_stream(rng: &mut XorShift64, ops: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(ops * 16);
    for _ in 0..ops {
        match rng.next_u32() % 8 {
            0 => push_csi_big_params(rng, &mut out),
            1 => push_csi_private_modes(rng, &mut out),
            2 => push_sgr_chaos(rng, &mut out),
            3 => push_osc_chaos(rng, &mut out),
            4 => push_dcs_apc_chaos(rng, &mut out),
            5 | 6 => push_unicode_and_text(rng, &mut out),
            _ => {
                // Random raw bytes including C0/C1/ESC
                let len = rng.range(1, 12);
                for _ in 0..len {
                    #[allow(clippy::cast_possible_truncation)]
                    out.push(rng.next_u32() as u8);
                }
            }
        }
    }
    out
}

fn assert_grid_invariants(stream: &mut TerminalGridStream, seed: u64, scrollback_limit: usize) {
    let grid = stream.grid_mut();
    let width = grid.width();
    let height = grid.height();
    let cursor = grid.cursor();
    assert!(
        cursor.col <= width,
        "seed={seed}: cursor col {} exceeded width {width}",
        cursor.col
    );
    assert!(
        cursor.row < height,
        "seed={seed}: cursor row {} exceeded height {height}",
        cursor.row
    );
    assert!(
        grid.scrollback_rows_hint() <= scrollback_limit + height + 64,
        "seed={seed}: scrollback_rows_hint {} wildly exceeded limit {scrollback_limit}",
        grid.scrollback_rows_hint()
    );
    let _ = visible_text(grid, 0, height);
    let _ = content_text(grid);
    let _ = full_screen_repaint_bytes(grid);
    let snap = stream.snapshot(0, height);
    let _hydrated = TerminalGridStream::from_snapshot(
        &snap,
        GridLimits {
            scrollback_rows: scrollback_limit,
        },
    )
    .expect("snapshot round-trip must succeed");
}

#[test]
fn fuzz_terminal_grid_ansi_and_reflow_no_panic_or_hang() {
    const SEEDS: u64 = 64;
    const SCROLLBACK_LIMIT: usize = 256;
    let started = Instant::now();

    for seed in 1..=SEEDS {
        let mut rng = XorShift64::new(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15));
        #[allow(clippy::cast_possible_truncation)]
        let init_w = rng.range(1, 120) as u16;
        #[allow(clippy::cast_possible_truncation)]
        let init_h = rng.range(1, 40) as u16;

        let mut stream = TerminalGridStream::new(
            init_w,
            init_h,
            GridLimits {
                scrollback_rows: SCROLLBACK_LIMIT,
            },
        )
        .expect("nonzero dimensions");
        let mut tracker = TerminalProtocolTracker::new();

        let payload = generate_stream(&mut rng, 180);
        let mut offset = 0usize;
        while offset < payload.len() {
            let chunk_len = rng.range(1, 37).min(payload.len() - offset);
            let chunk = &payload[offset..offset + chunk_len];
            stream.process(chunk);
            let _ = tracker.process(chunk);
            offset += chunk_len;

            if rng.next_u32().is_multiple_of(19) {
                #[allow(clippy::cast_possible_truncation)]
                let new_w = rng.range(1, 132) as u16;
                #[allow(clippy::cast_possible_truncation)]
                let new_h = rng.range(1, 48) as u16;
                stream
                    .resize(new_w, new_h)
                    .expect("nonzero resize must succeed");
            }
        }

        assert_grid_invariants(&mut stream, seed, SCROLLBACK_LIMIT);
    }

    assert!(
        started.elapsed() < Duration::from_secs(30),
        "adversarial ANSI fuzz exceeded time budget: {:?}",
        started.elapsed()
    );
}

#[test]
fn fuzz_terminal_grid_byte_by_byte_fragmentation_matches_whole_chunk() {
    for seed in 1..=16_u64 {
        let mut rng = XorShift64::new(seed.wrapping_mul(0xa076_1d64_78bd_642f));
        let payload = generate_stream(&mut rng, 60);

        let limits = GridLimits {
            scrollback_rows: 128,
        };
        let mut whole = TerminalGridStream::new(40, 12, limits).expect("valid size");
        whole.process(&payload);

        let mut fragmented = TerminalGridStream::new(40, 12, limits).expect("valid size");
        for byte in &payload {
            fragmented.process(std::slice::from_ref(byte));
        }

        assert_eq!(
            visible_text(whole.grid_mut(), 0, 12),
            visible_text(fragmented.grid_mut(), 0, 12),
            "seed={seed}: byte-by-byte fragmentation diverged from whole-chunk parse"
        );
        assert_eq!(
            whole.grid_mut().cursor(),
            fragmented.grid_mut().cursor(),
            "seed={seed}: cursor diverged under byte-by-byte fragmentation"
        );
    }
}
