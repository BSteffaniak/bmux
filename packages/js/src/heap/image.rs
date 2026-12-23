//! Realm images of the heap (track J5): a heap's cells captured once, then copied into fresh
//! heaps.
//!
//! [`Heap::export_image`] keeps a collected heap's regions as they are (same region indices,
//! so cell handles need no rewriting), their cells flagged immortal, and a fresh copy of each
//! field that owns memory outside the cage. [`Heap::from_image`] copies the regions into a
//! new heap at the same indices, rewrites the raw addresses into the old cage, and writes the
//! owned fields fresh (see [`Space::adopt_image`]). Restored cells are old and immortal: never
//! swept, their children traced by every major collection, their writes seen by the barrier.
//!
//! Capture accepts only cells it knows how to copy: anything owning memory outside the cage
//! other than a dictionary of properties or a native function's captured values (compiled
//! code, host closures, element buffers, collections, regular expressions, ...) makes it
//! decline, and the caller builds its realm as before.

use super::space::{ExportedRegions, KIND_BIGINT, KIND_ENV, KIND_OBJECT, OwnedField, Space};
use super::{Heap, SpaceOptions};
use crate::object::{NativeImpl, ObjectKind, Props};
use crate::value::Gc;

/// A heap captured for copying into fresh heaps (see the module docs). Immutable and shared
/// across threads.
#[derive(Debug)]
pub struct HeapImage {
    regions: ExportedRegions,
    owned: Box<[(Gc, OwnedField)]>,
    /// The heap's empty string and single-character string caches (cell handles).
    empty: Gc,
    chars: Box<[u32]>,
    /// The live bytes the heap counted (cells and their `malloc` memory).
    bytes: usize,
}

/// Why a heap was not captured.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Declined {
    /// A sweep is pending, or the heap holds adopted cells itself.
    Unswept,
    /// A cell owns something capture does not copy (named for diagnostics).
    Cell(&'static str),
    /// The heap's own state (weak references, finalizers, host handles) is not empty.
    State(&'static str),
}

impl HeapImage {
    /// The bytes of cell memory the image copies into each heap.
    #[must_use]
    pub fn copied_bytes(&self) -> usize {
        self.regions.copies.iter().map(|(_, b)| b.len()).sum()
    }
}

/// What capture copies of an object's owned fields, or why it declines.
fn owned_fields(
    g: Gc,
    o: &crate::object::Object,
    out: &mut Vec<(Gc, OwnedField)>,
) -> Result<(), Declined> {
    if let Props::Dict(d) = &o.props {
        out.push((g, OwnedField::Dict(d.clone())));
    }
    if !o.elements.is_unallocated() {
        return Err(Declined::Cell("elements"));
    }
    match &o.kind {
        ObjectKind::Ordinary
        | ObjectKind::Host { .. }
        | ObjectKind::Array { .. }
        | ObjectKind::Boolean(_)
        | ObjectKind::Number(_)
        | ObjectKind::String(_)
        | ObjectKind::Symbol(_)
        | ObjectKind::BigInt(_)
        | ObjectKind::Date(_)
        | ObjectKind::Proxy(_)
        | ObjectKind::ArrayIterator { .. }
        | ObjectKind::MapIterator { .. }
        | ObjectKind::Error(None) => Ok(()),
        ObjectKind::Native(n) => {
            if !matches!(n.imp, NativeImpl::Builtin(_) | NativeImpl::Id(_)) {
                return Err(Declined::Cell("host closure"));
            }
            if n.data.capacity() != 0 {
                out.push((g, OwnedField::NativeData(n.data.clone())));
            }
            Ok(())
        }
        ObjectKind::Function(_) => Err(Declined::Cell("closure")),
        _ => Err(Declined::Cell("object kind")),
    }
}

impl Heap {
    /// Captures the heap (see the module docs). The caller collects first (a full collection
    /// with its sweep finished) and keeps no other state referring to raw addresses.
    ///
    /// # Errors
    ///
    /// * A sweep is pending, or a cell or the heap's state holds something capture does not
    ///   copy.
    pub fn export_image(&self) -> Result<HeapImage, Declined> {
        if !self.host_weak.is_empty() || !self.weak_all.is_empty() || !self.finalized.is_empty() {
            return Err(Declined::State("weak references or finalizers"));
        }
        if !self.pins.is_empty() {
            return Err(Declined::State("pinned cells"));
        }
        let regions = self.space.export_regions().ok_or(Declined::Unswept)?;
        let mut owned = Vec::new();
        // Every sweep is finished (`export_regions` checked): every cell not free is live, and
        // its payload is copied.
        for g in self.space.all_cells() {
            match self.space.kind(g) {
                KIND_OBJECT => {
                    if let Some(o) = self.space.object(g) {
                        owned_fields(g, o, &mut owned)?;
                    }
                }
                KIND_ENV => {
                    let env = self.space.env(g).ok_or(Declined::Cell("environment"))?;
                    if env.layout.is_some() {
                        return Err(Declined::Cell("environment layout"));
                    }
                }
                KIND_BIGINT => return Err(Declined::Cell("BigInt")),
                // Strings, ropes and slot cells hold plain data and cell handles.
                _ => {}
            }
        }
        Ok(HeapImage {
            regions,
            owned: owned.into_boxed_slice(),
            empty: self.empty.0,
            chars: self.chars.clone().into_boxed_slice(),
            bytes: self.bytes,
        })
    }

    /// A fresh heap holding a copy of `image`'s cells (immortal, see the module docs).
    #[must_use]
    pub fn from_image(options: SpaceOptions, image: &HeapImage) -> Self {
        let mut space = Space::new(options);
        // SAFETY: `image` came from `export_regions` in this process, and `owned` lists every
        // owned field of its live cells: `export_image` declines any cell with another (see
        // `owned_fields`).
        unsafe { space.adopt_image(&image.regions, &image.owned) };
        let mut heap = Self::with_space(space, crate::string::JsStr(image.empty));
        heap.chars = image.chars.to_vec();
        heap.bytes = image.bytes;
        heap.old_bytes = image.bytes;
        heap.major_limit = image.bytes.max(super::MIN_MAJOR_LIMIT);
        heap
    }
}
