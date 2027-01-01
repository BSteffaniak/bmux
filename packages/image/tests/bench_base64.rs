//! Base64 throughput, for `scripts/bench-kernels.sh`. Rates count the decoded bytes.

#![warn(clippy::all, clippy::pedantic, clippy::nursery)]
// A simulated clock times nothing.
#![cfg(not(feature = "simulator"))]

use std::hint::black_box;

use bmux_cpu_dispatch::testing::{report_header, report_throughput};
use bmux_image::codec::base64::{base64_decode, base64_encode_into};

#[test]
#[ignore = "benchmark"]
fn bench_kernels() {
    let mut seed = 0x1234_5678_u32;
    let bytes: Vec<u8> = (0..8 << 20)
        .map(|_| {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed.to_le_bytes()[0]
        })
        .collect();
    report_header();
    let mut coded = Vec::new();
    report_throughput("base64 encode, 8 MiB", bytes.len(), || {
        coded.clear();
        base64_encode_into(black_box(&bytes), &mut coded);
    });
    assert_eq!(base64_decode(&coded), bytes);
    report_throughput("base64 decode, 8 MiB", bytes.len(), || {
        black_box(base64_decode(black_box(&coded)));
    });
    // MIME's lines, and a byte to skip in every group.
    for (label, every) in [("76-character lines", 76), ("a skip in each group", 4)] {
        let lines: Vec<u8> = coded.chunks(every).collect::<Vec<_>>().join(&b'\n');
        assert_eq!(base64_decode(&lines), bytes);
        report_throughput(
            &format!("base64 decode, {label}, 8 MiB"),
            bytes.len(),
            || {
                black_box(base64_decode(black_box(&lines)));
            },
        );
    }
}
