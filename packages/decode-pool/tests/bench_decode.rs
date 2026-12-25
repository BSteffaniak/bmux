//! How long decoding holds a frame loop up, on its own thread and through the pool:
//!
//! ```sh
//! DECODE_BENCH_FILES='a.png b.jpg' cargo test --release -p bmux_decode_pool \
//!     --test bench_decode -- --ignored --nocapture
//! ```
#![cfg(not(feature = "simulator"))]

use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use bmux_decode_pool::{DecodePool, Limits, Request};

const RUNS: usize = 15;
const MAX_BYTES: u64 = 64 << 20;

fn median(mut times: Vec<Duration>) -> f64 {
    times.sort_unstable();
    times[times.len() / 2].as_secs_f64() * 1e3
}

#[test]
#[ignore = "benchmark"]
fn bench_decode() {
    let files = std::env::var("DECODE_BENCH_FILES").expect("DECODE_BENCH_FILES names images");
    println!(
        "| Image | on the loop's thread, ms | loop held up with the pool, ms | ready after, ms | cancelled after, ms |"
    );
    println!("| --- | --- | --- | --- | --- |");
    for file in files.split_whitespace() {
        let encoded: Arc<[u8]> = std::fs::read(file).unwrap().into();
        let inline = (0..RUNS).map(|_| {
            let start = Instant::now();
            let raster = bmux_raster::decode(&encoded, 4096, 4096, MAX_BYTES).unwrap();
            let time = start.elapsed();
            drop(raster);
            time
        });
        let inline = median(inline.collect());

        let (woken, wakes) = mpsc::channel();
        let pool = DecodePool::new(
            Limits::default(),
            |bytes: Arc<[u8]>, cancel: &bmux_decode_pool::Cancel| {
                bmux_raster::decode_cancellable(&bytes, 4096, 4096, MAX_BYTES, || {
                    cancel.is_cancelled()
                })
            },
            move || woken.send(()).unwrap(),
        );
        let (mut held, mut ready) = (Vec::new(), Vec::new());
        for content in 0..RUNS {
            let start = Instant::now();
            let refused = pool.want([Request {
                key: 0,
                content,
                source: Arc::clone(&encoded),
                bytes: 64 << 20,
            }]);
            let asked = start.elapsed();
            assert!(refused.is_empty());
            wakes.recv().unwrap();
            ready.push(start.elapsed());
            let start = Instant::now();
            let done = pool.take();
            held.push(asked + start.elapsed());
            assert!(done[0].result.as_ref().unwrap().is_ok());
        }
        pool.shutdown();

        let cancelled = (0..RUNS).map(|_| {
            let mut asked = 0;
            let start = Instant::now();
            let result = bmux_raster::decode_cancellable(&encoded, 4096, 4096, MAX_BYTES, || {
                asked += 1;
                asked > 100
            });
            let time = start.elapsed();
            drop(result);
            time
        });
        let cancelled = median(cancelled.collect());
        let name = file.rsplit('/').next().unwrap();
        println!(
            "| {name} | {inline:.2} | {:.3} | {:.2} | {cancelled:.2} |",
            median(held),
            median(ready)
        );
    }
}
