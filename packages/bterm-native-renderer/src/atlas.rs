//! Where bitmaps lie in the glyph and image atlases. Pure bookkeeping: the textures are
//! `gpu`'s.
//!
//! An atlas is a square texture array holding shelves of bitmaps. It starts small and doubles
//! its side, then adds layers, keeping every bitmap at its texel. Bitmaps are never evicted
//! one by one: an atlas full of mostly unused ones is emptied between two attempts at a frame,
//! and what the frame draws is admitted again from the raster caches.

/// The side an atlas starts at, in texels.
pub(crate) const START_SIDE: u32 = 1024;
/// The side past which an atlas grows by layers instead.
pub(crate) const MAX_SIDE: u32 = 4096;
/// An atlas that fills up again within this many frames of being emptied grows instead.
const SETTLED_FRAMES: u32 = 256;

/// Where an atlas holds a bitmap. A slot is kept with the bitmap's owner and stays good until
/// the atlas is emptied (its generation then no longer matches).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Slot {
    /// The filling of the atlas it belongs to; zero for none.
    generation: u32,
    /// The last frame that drew it.
    frame: u32,
    pub origin: [u16; 2],
    pub layer: u16,
}

#[derive(Clone, Copy, Debug)]
struct Shelf {
    layer: u32,
    top: u32,
    height: u32,
    /// Texels used from the left.
    used: u32,
}

#[derive(Clone, Debug)]
pub(crate) struct Allocator {
    side: u32,
    layers: u32,
    max_side: u32,
    max_layers: u32,
    shelves: Vec<Shelf>,
    /// The first row of the newest layer no shelf takes.
    free_top: u32,
    generation: u32,
    frame: u32,
    /// Texels of the bitmaps drawn this frame.
    live: u64,
    /// The frame that started with the atlas empty.
    emptied: u32,
    reset_pending: bool,
}

impl Allocator {
    /// An atlas of at most `max_layers` layers of `max_side` texels. It holds nothing, and
    /// needs no texture, until the first bitmap.
    pub(crate) const fn new(max_side: u32, max_layers: u32) -> Self {
        Self {
            side: 0,
            layers: 1,
            max_side,
            max_layers,
            shelves: Vec::new(),
            free_top: 0,
            generation: 1,
            frame: 0,
            live: 0,
            emptied: 0,
            reset_pending: false,
        }
    }

    /// Side and layers of the texture this atlas needs.
    pub(crate) const fn size(&self) -> (u32, u32) {
        (self.side, self.layers)
    }

    /// Start a frame, emptying the atlas first when the last one ran out of room.
    pub(crate) fn begin(&mut self) {
        self.frame = self.frame.wrapping_add(1);
        self.live = 0;
        if self.reset_pending || self.shelves.is_empty() {
            self.empty();
        }
    }

    fn empty(&mut self) {
        self.shelves.clear();
        self.free_top = 0;
        // Layers past the first are given back; the side is kept, as it was needed.
        self.layers = 1;
        self.generation = self.generation.wrapping_add(1).max(2);
        self.emptied = self.frame;
        self.reset_pending = false;
    }

    /// Forget every bitmap and shrink to nothing (the next bitmap starts a small texture).
    pub(crate) fn clear(&mut self) {
        self.empty();
        self.side = 0;
    }

    /// Whether it has grown past the size it starts at.
    pub(crate) const fn large(&self) -> bool {
        self.side > START_SIDE || self.layers > 1
    }

    /// Whether every bitmap held was admitted this frame, so emptying the atlas cannot help.
    const fn fresh(&self) -> bool {
        self.emptied == self.frame
    }

    /// Whether the frame failed for want of room that [`Self::begin`] now makes.
    pub(crate) const fn evictable(&self) -> bool {
        self.reset_pending
    }

    /// Whether `slot` still holds its bitmap, noting that this frame draws it.
    #[inline]
    pub(crate) fn holds(&mut self, slot: &mut Slot, size: [u32; 2]) -> bool {
        if slot.generation != self.generation {
            return false;
        }
        if slot.frame != self.frame {
            slot.frame = self.frame;
            self.live += u64::from(size[0]) * u64::from(size[1]);
        }
        true
    }

    /// Room for a bitmap of `width` x `height` texels at the atlas's present size.
    pub(crate) fn allocate(&mut self, width: u32, height: u32) -> Option<Slot> {
        if width == 0 || height == 0 || width > self.side || height > self.side {
            return None;
        }
        // The lowest shelf it fits on without wasting more than a quarter of its height.
        let shelf = self
            .shelves
            .iter_mut()
            .filter(|shelf| {
                shelf.height >= height
                    && shelf.height <= height + height / 4 + 4
                    && self.side - shelf.used >= width
            })
            .min_by_key(|shelf| shelf.height);
        let shelf = if let Some(shelf) = shelf {
            shelf
        } else {
            // Heights rounded up, so glyphs of nearly one height share shelves.
            let rounded = height.next_multiple_of(4).min(self.side);
            let tall = if self.side - self.free_top >= rounded {
                rounded
            } else {
                height
            };
            if self.side - self.free_top >= tall {
                self.shelves.push(Shelf {
                    layer: self.layers - 1,
                    top: self.free_top,
                    height: tall,
                    used: 0,
                });
                self.free_top += tall;
                self.shelves.last_mut()?
            } else {
                // No row left: any shelf tall enough.
                self.shelves
                    .iter_mut()
                    .filter(|shelf| shelf.height >= height && self.side - shelf.used >= width)
                    .min_by_key(|shelf| shelf.height)?
            }
        };
        let origin = [
            u16::try_from(shelf.used).ok()?,
            u16::try_from(shelf.top).ok()?,
        ];
        let layer = u16::try_from(shelf.layer).ok()?;
        shelf.used += width;
        self.live += u64::from(width) * u64::from(height);
        Some(Slot {
            generation: self.generation,
            frame: self.frame,
            origin,
            layer,
        })
    }

    /// Grow one step, keeping every bitmap in place: `false` at the size limits.
    fn grow_step(&mut self) -> bool {
        if self.side < self.max_side {
            // The new right half of each shelf is free, and so are the new rows.
            self.side = (self.side * 2).clamp(START_SIDE.min(self.max_side), self.max_side);
        } else if self.layers < self.max_layers {
            self.layers += 1;
            self.free_top = 0;
        } else {
            return false;
        }
        true
    }

    /// The atlas had no room for a bitmap of `width` x `height` texels: grow (`true`: the
    /// texture needs [`Self::size`] now, and the bitmap can be tried again), or give up the
    /// frame. It grows when the bitmap needs a larger side, when this frame alone draws more
    /// than half of what the atlas holds, or when it was emptied only lately; otherwise what
    /// fills it is mostly unused, and emptying it is cheaper than keeping it.
    pub(crate) fn grow(&mut self, width: u32, height: u32) -> bool {
        let area = u64::from(self.side) * u64::from(self.side) * u64::from(self.layers);
        let needed = width > self.side
            || height > self.side
            || self.live * 2 > area
            || self.frame.wrapping_sub(self.emptied) < SETTLED_FRAMES;
        if needed && width <= self.max_side && height <= self.max_side && self.grow_step() {
            return true;
        }
        // An atlas of this frame's bitmaps alone is no better for being emptied.
        self.reset_pending |= !self.fresh() && width <= self.max_side && height <= self.max_side;
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn admit(atlas: &mut Allocator, width: u32, height: u32) -> Option<Slot> {
        loop {
            if let Some(slot) = atlas.allocate(width, height) {
                return Some(slot);
            }
            if !atlas.grow(width, height) {
                return None;
            }
        }
    }

    fn rect(slot: Slot, size: [u32; 2]) -> [u32; 5] {
        let [x, y] = slot.origin.map(u32::from);
        [u32::from(slot.layer), x, y, x + size[0], y + size[1]]
    }

    #[test]
    fn bitmaps_never_overlap_and_stay_in_place_while_the_atlas_grows() {
        let mut atlas = Allocator::new(MAX_SIDE, 2);
        atlas.begin();
        assert_eq!(atlas.size().0, 0, "nothing held, no texture");
        let mut placed = Vec::new();
        let mut sizes = Vec::new();
        for index in 0..9000_u32 {
            let size = [20 + index * 7 % 61, 30 + index * 13 % 70];
            let slot = admit(&mut atlas, size[0], size[1]).unwrap();
            placed.push(rect(slot, size));
            sizes.push(atlas.size());
        }
        sizes.dedup();
        assert_eq!(sizes, [(1024, 1), (2048, 1), (4096, 1), (4096, 2)]);
        for (index, a) in placed.iter().enumerate() {
            assert!(a[3] <= MAX_SIDE && a[4] <= MAX_SIDE);
            for b in &placed[..index] {
                assert!(
                    a[0] != b[0] || a[1] >= b[3] || b[1] >= a[3] || a[2] >= b[4] || b[2] >= a[4],
                    "{a:?} overlaps {b:?}"
                );
            }
        }
    }

    #[test]
    fn slots_are_good_until_the_atlas_is_emptied() {
        let mut atlas = Allocator::new(START_SIDE, 1);
        atlas.begin();
        let mut slot = admit(&mut atlas, 10, 10).unwrap();
        assert!(!atlas.holds(&mut Slot::default(), [10, 10]));
        assert_eq!(atlas.live, 100);
        atlas.begin();
        // Counted once per frame, however often it is drawn.
        assert!(atlas.holds(&mut slot, [10, 10]));
        assert!(atlas.holds(&mut slot, [10, 10]));
        assert_eq!(atlas.live, 100);
        atlas.clear();
        assert!(!atlas.holds(&mut slot, [10, 10]));
        assert_eq!(atlas.size(), (0, 1));
    }

    #[test]
    fn an_atlas_of_unused_bitmaps_is_emptied_not_grown() {
        let mut atlas = Allocator::new(MAX_SIDE, 1);
        atlas.begin();
        while atlas.size().0 <= START_SIDE {
            let _ = admit(&mut atlas, 64, 64);
        }
        // Grown to 2048 in its first frame: all of it was drawn. Fill it, then let it settle.
        while atlas.allocate(64, 64).is_some() {}
        for _ in 0..SETTLED_FRAMES {
            atlas.begin();
        }
        assert!(admit(&mut atlas, 64, 64).is_none(), "nothing else is drawn");
        assert!(atlas.evictable());
        assert_eq!(atlas.size().0, 2048);
        atlas.begin();
        assert!(!atlas.evictable());
        assert!(admit(&mut atlas, 64, 64).is_some());
        // Full again right after: its working set is larger than that.
        while atlas.allocate(64, 64).is_some() {}
        atlas.begin();
        assert!(admit(&mut atlas, 64, 64).is_some());
        assert_eq!(atlas.size().0, 4096);
    }

    #[test]
    fn a_frame_too_large_for_the_largest_atlas_is_not_evictable() {
        let mut atlas = Allocator::new(2048, 1);
        atlas.begin();
        assert!(admit(&mut atlas, 2049, 1).is_none() && !atlas.evictable());
        admit(&mut atlas, 2048, 2000).unwrap();
        assert!(admit(&mut atlas, 2048, 49).is_none());
        assert!(!atlas.evictable(), "only this frame's bitmaps are held");
        assert!(
            admit(&mut atlas, 2048, 48).is_some(),
            "what fits still does"
        );
        // Holding an earlier frame's bitmaps, it can be emptied.
        atlas.begin();
        assert!(admit(&mut atlas, 2048, 2048).is_none());
        assert!(atlas.evictable());
        atlas.begin();
        assert!(admit(&mut atlas, 2048, 2048).is_some());
    }
}
