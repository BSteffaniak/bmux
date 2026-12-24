//! The memory a page holds outside its script heap, held to the page's bound: its documents
//! (see `bmux_dom::Dom::memory_bytes`), canvases, decoded images, blobs, frames, and what it
//! asked its host for. Past the bound its scripts stop and nothing grows any more; what the
//! page shows stays.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

/// What a page and its frames hold together.
#[derive(Default)]
pub struct PageMemory {
    limit: u64,
    /// What the documents counted last.
    used: Cell<u64>,
    /// What the page asked its host for and the host has not taken yet (in `used`).
    asked: Cell<u64>,
    /// The most that was used at once.
    peak: Cell<u64>,
    /// What was used after the last collection for the bound's sake.
    collected: Cell<u64>,
    over: Cell<bool>,
    /// Interrupts the scripts running.
    stop: RefCell<Option<Rc<dyn Fn()>>>,
}

impl PageMemory {
    pub fn new(limit: u64) -> Rc<Self> {
        Rc::new(Self {
            limit,
            ..Self::default()
        })
    }

    pub fn on_stop(&self, stop: Rc<dyn Fn()>) {
        *self.stop.borrow_mut() = Some(stop);
    }

    /// Whether the page went past its bound (it stays so).
    pub const fn over(&self) -> bool {
        self.over.get()
    }

    /// What the page may still grow by.
    pub const fn left(&self) -> u64 {
        self.limit.saturating_sub(self.used.get())
    }

    /// The most the page held at once, as counted.
    pub const fn peak(&self) -> u64 {
        self.peak.get()
    }

    /// Whether the page is close to its bound and holds clearly more than after the last
    /// collection: nodes only garbage refers to may be much of it.
    pub const fn wants_collection(&self) -> bool {
        let used = self.used.get();
        !self.over()
            && used > self.limit / 4 * 3
            && used > self.collected.get().saturating_add(self.limit / 8)
    }

    /// Notes that garbage was just collected.
    pub fn collected(&self) {
        self.collected.set(self.used.get());
    }

    /// Counts `bytes` asked of the host.
    pub fn ask(&self, bytes: u64) {
        self.asked.set(self.asked.get() + bytes);
        self.set_used(self.used.get() + bytes);
    }

    /// The host took everything asked of it.
    pub fn answered(&self) {
        self.used
            .set(self.used.get().saturating_sub(self.asked.take()));
    }

    fn set_used(&self, used: u64) {
        self.used.set(used);
        if used > self.peak.get() {
            self.peak.set(used);
        }
    }

    /// Whether the page may grow by `bytes`. When not, it is over its bound from now on.
    fn admits(&self, bytes: u64) -> bool {
        if self.over() {
            return false;
        }
        if self.used.get().saturating_add(bytes) < self.limit {
            return true;
        }
        self.over.set(true);
        let stop = self.stop.borrow().clone();
        if let Some(stop) = stop {
            stop();
        }
        false
    }
}

/// One document's part of a page's memory, given back when the document goes.
pub struct MemoryShare {
    pub page: Rc<PageMemory>,
    counted: Cell<u64>,
}

impl MemoryShare {
    pub const fn new(page: Rc<PageMemory>) -> Self {
        Self {
            page,
            counted: Cell::new(0),
        }
    }

    /// Counts what the document holds now.
    pub fn count(&self, bytes: u64) {
        let old = self.counted.replace(bytes);
        self.page
            .set_used((self.page.used.get() + bytes).saturating_sub(old));
    }

    /// Whether the document, which holds `bytes` now, may grow by `more`.
    pub fn admits(&self, bytes: u64, more: u64) -> bool {
        self.count(bytes);
        self.page.admits(more)
    }
}

impl Drop for MemoryShare {
    fn drop(&mut self) {
        self.count(0);
    }
}

#[cfg(test)]
mod tests {
    use super::{MemoryShare, PageMemory};
    use std::cell::Cell;
    use std::rc::Rc;

    #[test]
    fn documents_share_one_bound() {
        let page = PageMemory::new(1000);
        let stops = Rc::new(Cell::new(0));
        let counted = Rc::clone(&stops);
        page.on_stop(Rc::new(move || counted.set(counted.get() + 1)));
        let top = MemoryShare::new(Rc::clone(&page));
        let frame = MemoryShare::new(Rc::clone(&page));
        assert!(top.admits(400, 100));
        assert!(frame.admits(500, 50));
        assert_eq!(page.left(), 100);
        drop(frame);
        assert_eq!((page.left(), page.peak()), (600, 900));
        assert!(top.admits(100, 800));
        assert!(!top.admits(100, 900));
        // (Going back below the bound does not undo it.)
        assert!(page.over() && !top.admits(0, 0));
        assert_eq!(stops.get(), 1);
    }

    #[test]
    fn collections_are_wanted_again_only_after_growth() {
        let page = PageMemory::new(800);
        let top = MemoryShare::new(Rc::clone(&page));
        top.count(500);
        assert!(!page.wants_collection());
        top.count(700);
        assert!(page.wants_collection());
        page.collected();
        assert!(!page.wants_collection());
        top.count(790);
        assert!(!page.wants_collection());
    }
}
