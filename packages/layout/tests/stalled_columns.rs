//! Column planning always moves on: a multi-column container whose planning stalled at a
//! nested multi-column container (a fragmentainer ending where it started, again and
//! again) once grew its list of columns until memory ran out. The heap is bounded here so
//! such a regression fails at once instead of taking the machine's memory.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};

use bmux_layout::geom::{AvailableSpace, Size};
use bmux_layout::text::MonospaceMeasurer;
use bmux_layout::{LayoutTree, markup};

/// The heap this test may hold at once: a layout that grows without bound fails the
/// allocation that crosses it (and the test aborts) instead of swapping.
const HEAP_LIMIT: usize = 1 << 30;

/// The system allocator, refusing allocations past [`HEAP_LIMIT`] live bytes.
struct Bounded;

static LIVE: AtomicUsize = AtomicUsize::new(0);

// SAFETY: forwards to the system allocator, only counting the sizes it hands out and
// takes back.
unsafe impl GlobalAlloc for Bounded {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if LIVE.fetch_add(layout.size(), Ordering::Relaxed) + layout.size() > HEAP_LIMIT {
            LIVE.fetch_sub(layout.size(), Ordering::Relaxed);
            return std::ptr::null_mut();
        }
        // SAFETY: the caller's layout, as `GlobalAlloc::alloc` requires.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE.fetch_sub(layout.size(), Ordering::Relaxed);
        // SAFETY: `ptr` came from `alloc` with this layout.
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static ALLOCATOR: Bounded = Bounded;

/// A random document (number 5415 of `tests/multicol_relayout.rs`'s stream): four columns
/// of a fixed height (`column-fill: auto`, the rest in more columns) holding nested
/// multi-column containers; at 187px wide the planning of its columns stalled.
const STALLED: &str = r#"<div style="font-size:10px;line-height:10px"><div style="height:7px"></div><div style="columns:4;column-gap:0px;column-fill:auto;height:108px"><p style="margin:0">bb eeeee</p><div style="margin:3px 0;border-top:2px solid;padding-left:3px"><div style="columns:2;column-gap:4px"><p style="break-inside:avoid">ccc eeeee dddd</p><p style="margin:0">eeeee eeeee g hh eeeee hh</p><p style="margin:0">bb ccc dddd hh eeeee dddd</p></div><div style="margin:2px 0;border-top:1px solid;padding-left:3px"><p style="margin:4px 0">a ffffffffffff a hh bb ffffffffffff dddd a eeeee ffffffffffff ffffffffffff</p></div></div><p style="padding-top:3px">g a ccc</p><div style="height:28px"></div><div style="margin:6px 0;border-top:1px solid;padding-left:3px"><div style="float:right;width:11px;height:37px"></div></div><div style="columns:2;column-gap:4px"><p style="margin:4px 0">ccc eeeee g ffffffffffff a eeeee a a ccc eeeee g ffffffffffff eeeee</p><p style="text-indent:7px">ffffffffffff eeeee bb hh hh ccc bb hh bb ccc hh bb ffffffffffff ffffffffffff</p></div><div style="height:20px"></div><div style="columns:2;column-gap:4px"><p style="margin:4px 0">hh bb a hh g g ffffffffffff g hh eeeee bb</p></div><div style="margin:6px 0;border-top:0px solid;padding-left:3px"><div style="margin:7px 0;border-top:0px solid;padding-left:3px"><div style="height:11px"></div><p style="margin:4px 0">dddd ffffffffffff dddd dddd dddd ccc eeeee eeeee eeeee</p><div style="height:20px"></div></div></div><p style="padding-top:3px">g eeeee g dddd</p><p style="text-indent:7px">g dddd hh ffffffffffff hh bb ccc dddd hh g a ffffffffffff bb eeeee</p><div style="margin:2px 0;border-top:1px solid;padding-left:3px"><img width="23" height="25"><div style="position:absolute;top:12px;width:9px;height:9px"></div></div><div style="height:26px"></div><div style="position:absolute;top:12px;width:9px;height:9px"></div><img width="16" height="42"><img width="10" height="35"><div style="columns:2;column-gap:4px"><p style="margin:4px 0">bb bb g g</p><p style="margin:4px 0">ffffffffffff ffffffffffff eeeee bb dddd dddd ccc ccc a a bb ccc ffffffffffff a</p><p style="margin:0">g hh bb eeeee hh eeeee hh ccc hh a g dddd a ffffffffffff</p></div><p style="margin-top:-3px">hh</p><div style="columns:2;column-gap:4px"><p style="break-inside:avoid">ffffffffffff bb</p></div><div style="columns:2;column-gap:4px"><p style="margin-top:-3px">ccc eeeee</p><p style="break-inside:avoid">eeeee</p><p style="text-indent:7px">g ccc g bb eeeee bb bb dddd eeeee bb</p></div><div style="margin:0px 0;border-top:2px solid;padding-left:3px"><div style="position:absolute;top:16px;width:9px;height:9px"></div><p style="margin:0">bb a</p><img width="15" height="26"></div><div style="height:10px"></div><div style="float:right;width:32px;height:13px"></div><div style="float:left;width:5px;height:37px"></div><img width="22" height="17"><p style="margin:4px 0">a</p><p style="break-inside:avoid">hh bb eeeee eeeee ccc eeeee hh eeeee</p><div style="margin:3px 0;border-top:1px solid;padding-left:3px"><div style="margin:1px 0;border-top:2px solid;padding-left:3px"><div style="height:25px"></div><img width="34" height="37"></div><img width="29" height="8"><p style="margin-top:-3px">ffffffffffff g g dddd</p></div><div style="break-before:avoid;padding:2px 0"><p style="margin:4px 0">ccc bb a</p></div><div style="margin:1px 0;border-top:2px solid;padding-left:3px"><div style="margin:5px 0;border-top:0px solid;padding-left:3px"><p style="margin-top:-3px">hh eeeee ffffffffffff dddd g eeeee dddd eeeee bb a ccc</p><img width="21" height="43"></div></div><img width="34" height="37"><div style="height:14px"></div><div style="position:absolute;top:14px;width:9px;height:9px"></div><div style="margin:5px 0;border-top:0px solid;padding-left:3px"><div style="margin:2px 0;border-top:2px solid;padding-left:3px"><img width="12" height="26"></div><div style="break-before:column;padding:2px 0"><p style="break-inside:avoid">g hh eeeee eeeee bb</p><p style="text-indent:7px">dddd ffffffffffff ccc ffffffffffff ffffffffffff ffffffffffff dddd bb</p></div></div><div style="float:right;width:19px;height:41px"></div><div style="margin:0px 0;border-top:1px solid;padding-left:3px"><div style="margin:6px 0;border-top:2px solid;padding-left:3px"><p style="text-indent:7px">bb</p></div><div style="float:right;width:30px;height:42px"></div><div style="margin:4px 0;border-top:2px solid;padding-left:3px"><p style="margin-top:-3px">hh ccc g</p><img width="14" height="26"></div></div><p style="margin:0">eeeee ffffffffffff</p><div style="margin:5px 0;border-top:1px solid;padding-left:3px"><div style="float:right;width:27px;height:12px"></div><div style="margin:3px 0;border-top:1px solid;padding-left:3px"><p style="text-indent:7px">g ccc g hh ccc ffffffffffff</p></div></div><div style="float:right;width:30px;height:44px"></div></div><p>after</p></div>"#;

#[test]
fn column_planning_that_stalled_moves_on() {
    let (source, _) = markup::parse(STALLED);
    for width in [300.0, 187.0] {
        let mut layout = LayoutTree::new(&source);
        let tree = layout.layout(
            Size::new(
                AvailableSpace::Definite(width),
                AvailableSpace::Definite(300.0),
            ),
            &MonospaceMeasurer::ahem(),
        );
        assert!(tree.fragments().count() > 100, "at {width}");
        assert!(LIVE.load(Ordering::Relaxed) < HEAP_LIMIT / 8, "at {width}");
    }
}
