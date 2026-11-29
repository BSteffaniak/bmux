//! Separate executable: counting allocations must not perturb the time/counter lanes.
#[allow(dead_code)] // Only the per-thread allocation delta is needed here.
#[path = "../../bench/src/allocations.rs"]
mod allocations;
#[allow(dead_code)] // The timing executable uses the rest.
mod style_workload;

#[global_allocator]
static ALLOC: allocations::CountingAllocator = allocations::CountingAllocator;

/// Allocation requests, requested bytes and peak live bytes of `work`, fixtures excluded.
fn measure(work: impl FnOnce()) -> (allocations::Allocations, usize) {
    let base = allocations::live_bytes();
    allocations::reset_peak();
    let ((), stats) = allocations::measure(work);
    (stats, allocations::peak_bytes() - base)
}

fn main() {
    let name = std::env::args().nth(1).unwrap();
    let (unit, (stats, peak)) = if let Some(name) = name.strip_prefix("replay-") {
        let frames = style_workload::replay(name);
        (
            "replay",
            measure(|| drop(style_workload::replay_once(&frames))),
        )
    } else {
        let workload = style_workload::fixture(&name);
        ("batch", measure(|| style_workload::batch(&workload)))
    };
    println!(
        "{} allocations / {} requested bytes per {unit}; peak_live={peak}",
        stats.count, stats.bytes
    );
}
