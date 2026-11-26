//! Separate executable: counting allocations must not perturb the time/counter lanes.
#[allow(dead_code)] // Only the per-thread allocation delta is needed here.
#[path = "../../bench/src/allocations.rs"]
mod allocations;
mod style_workload;

#[global_allocator]
static ALLOC: allocations::CountingAllocator = allocations::CountingAllocator;

fn main() {
    let (keys, hits) = style_workload::fixture(&std::env::args().nth(1).unwrap());
    let base = allocations::live_bytes();
    allocations::reset_peak();
    let (_, stats) = allocations::measure(|| style_workload::batch(&keys, hits));
    let peak = allocations::peak_bytes() - base;
    println!(
        "{} allocations / {} requested bytes per batch; peak_live={peak}",
        stats.count, stats.bytes
    );
}
