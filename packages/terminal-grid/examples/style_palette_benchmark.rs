mod style_workload;
use std::time::Instant;
use style_workload::{batch, fixture};

fn main() {
    let mut args = std::env::args().skip(1);
    let (keys, hits) = fixture(&args.next().unwrap());
    let run = || batch(&keys, hits);
    match args.next().as_deref() {
        Some("work") => {
            for _ in 0..512 {
                run();
            }
        }
        Some("tail") => {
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
        _ => panic!("expected work or tail"),
    }
}
