mod style_workload;
use std::hint::black_box;
use std::time::Instant;
use style_workload::{batch, fixture, ids, replay, replay_digest, replay_once};

/// Time 512 individual runs after 32 warmups, printing nearest-rank quantiles.
fn tail(mut run: impl FnMut()) {
    for _ in 0..32 {
        run();
    }
    let mut ns = [0; 512];
    for sample in &mut ns {
        let start = Instant::now();
        run();
        *sample = start.elapsed().as_nanos();
    }
    ns.sort_unstable();
    println!("p50={} p99={} max={} ns/batch", ns[255], ns[506], ns[511]);
}

fn main() {
    let mut args = std::env::args().skip(1);
    let name = args.next().unwrap();
    let mode = args.next();
    // `replay-<name>`: terminal output through a whole grid, 8 passes per "work" sample.
    if let Some(name) = name.strip_prefix("replay-") {
        let frames = replay(name);
        match mode.as_deref() {
            Some("setup") => {
                black_box(&frames);
            }
            Some("work") => {
                for _ in 0..8 {
                    black_box(replay_once(&frames));
                }
            }
            Some("tail") => tail(|| {
                black_box(replay_once(&frames));
            }),
            Some("digest") => println!(
                "{} frames digest={:016x}",
                frames.frames.len(),
                replay_digest(&frames)
            ),
            _ => panic!("expected setup, work, tail or digest"),
        }
        return;
    }
    let workload = fixture(&name);
    match mode.as_deref() {
        Some("setup") => {
            black_box(&workload);
        }
        Some("work") => {
            for _ in 0..512 {
                batch(&workload);
            }
        }
        Some("tail") => tail(|| batch(&workload)),
        Some("ids") => {
            let ids = ids(&workload);
            let mut hasher = std::hash::DefaultHasher::new();
            std::hash::Hash::hash(&ids, &mut hasher);
            println!(
                "{} ids digest={:016x}",
                ids.len(),
                std::hash::Hasher::finish(&hasher)
            );
        }
        _ => panic!("expected setup, work, tail or ids"),
    }
}
