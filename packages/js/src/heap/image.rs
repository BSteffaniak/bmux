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
//! Capture accepts only cells it knows how to copy ([`OwnedField`]): dictionary properties,
//! element buffers, native functions' captured values, closures (their code named by path),
//! environment layouts, `Map` / `Set` / `WeakMap` / `WeakSet` entries, `WeakRef` targets and
//! finalization registries' cells (the weak containers listed as each copy's), bound
//! arguments, promise reactions, and regular expressions (compiled again in each copy).
//! Anything else owning memory outside the cage (host closures, generators, buffers, `Intl`
//! objects, iterator state, errors with a stack, ...) makes it decline, and the caller builds
//! its realm as before; [`Heap::image_declines`] lists every reason.

use super::space::{
    Collection, ExportedRegions, KIND_BIGINT, KIND_ENV, KIND_FREE, KIND_OBJECT, KIND_ROPE,
    KIND_SLOTS, KIND_STR8, KIND_STR16, OwnedField, Space,
};
use std::collections::BTreeMap;

use super::{Heap, SpaceOptions};
use crate::object::{NativeImpl, ObjectKind, Props};
use crate::value::Gc;

/// A heap captured for copying into fresh heaps (see the module docs). Immutable and shared
/// across threads.
#[derive(Debug)]
pub struct HeapImage {
    regions: ExportedRegions,
    owned: Box<[(Gc, OwnedField)]>,
    /// The code of each closure in `owned` (in order), as the capture named it.
    closures: Box<[Box<[u32]>]>,
    /// The layout of each environment in `owned` (in order), as the capture named it.
    layouts: Box<[Box<[u32]>]>,
    /// The heap's empty string and single-character string caches (cell handles).
    empty: Gc,
    chars: Box<[u32]>,
    /// The live bytes the heap counted (cells and their `malloc` memory).
    bytes: usize,
    /// The heap's young-generation pacing (its scale and whether most of it survived): a copy
    /// collects as often as the realm it copies, not as a fresh heap would.
    young: (usize, bool),
}

/// Why a heap was not captured.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Declined {
    /// A sweep is pending.
    Unswept,
    /// A cell owns something capture does not copy (named for diagnostics).
    Cell(&'static str),
    /// The heap's own state (weak references, finalizers, host handles) is not empty.
    State(&'static str),
}

impl Declined {
    /// The reason, for diagnostics.
    #[must_use]
    pub const fn reason(self) -> &'static str {
        match self {
            Self::Unswept => "a sweep pending",
            Self::Cell(why) | Self::State(why) => why,
        }
    }
}

impl HeapImage {
    /// How the capture named each closure's code, in the order [`Heap::from_image`] takes
    /// the codes.
    #[must_use]
    pub fn closure_codes(&self) -> &[Box<[u32]>] {
        &self.closures
    }

    /// The closures' cells, in the order of [`HeapImage::closure_codes`].
    pub fn closure_cells(&self) -> impl Iterator<Item = Gc> + '_ {
        self.owned
            .iter()
            .filter(|(_, f)| matches!(f, OwnedField::Closure(_)))
            .map(|&(g, _)| g)
    }

    /// How the capture named each environment's layout, in the order [`Heap::from_image`]
    /// takes the layouts.
    #[must_use]
    pub fn env_layouts(&self) -> &[Box<[u32]>] {
        &self.layouts
    }

    /// The bytes of cell memory the image copies into each heap.
    #[must_use]
    pub fn copied_bytes(&self) -> usize {
        self.regions.copies.iter().map(|(_, b)| b.len()).sum()
    }
}

/// How a capture names a closure's code and an environment's layout (`None`: one it cannot
/// name, which declines).
pub struct Names<'a> {
    /// A closure's code.
    pub code: &'a dyn Fn(&crate::object::Closure) -> Option<Box<[u32]>>,
    /// An environment's layout.
    pub layout: &'a dyn Fn(&crate::bytecode::EnvLayout) -> Option<Box<[u32]>>,
}

/// What a capture copies of the cells it scanned (see [`HeapImage`]'s fields).
#[derive(Default)]
struct Scan {
    owned: Vec<(Gc, OwnedField)>,
    closures: Vec<Box<[u32]>>,
    layouts: Vec<Box<[u32]>>,
}

impl Scan {
    /// Adds what capture copies of live cell `g`, or says why it declines.
    fn cell(&mut self, heap: &Heap, g: Gc, names: &Names<'_>) -> Result<(), Declined> {
        match heap.space.kind(g) {
            KIND_OBJECT => {
                if let Some(o) = heap.space.object(g) {
                    owned_fields(heap, g, o, names.code, &mut self.owned, &mut self.closures)?;
                }
            }
            KIND_ENV => {
                let env = heap.space.env(g).ok_or(Declined::Cell("environment"))?;
                let super::Env {
                    slots: _,
                    parent: _,
                    layout,
                    with_object: _,
                    extra_vars: _,
                    var_scope: _,
                    module,
                } = env;
                if module.is_some() {
                    return Err(Declined::Cell("module environment"));
                }
                if let Some(layout) = layout {
                    self.layouts
                        .push((names.layout)(layout).ok_or(Declined::Cell("environment layout"))?);
                    self.owned.push((g, OwnedField::EnvLayout));
                }
            }
            // Strings, ropes and slot cells hold plain data and cell handles.
            KIND_STR8 | KIND_STR16 | KIND_ROPE | KIND_SLOTS | KIND_FREE => {}
            KIND_BIGINT => return Err(Declined::Cell("BigInt")),
            _ => return Err(Declined::Cell("cell kind")),
        }
        Ok(())
    }
}

/// What capture copies of an object's owned fields, or why it declines.
fn owned_fields(
    heap: &Heap,
    g: Gc,
    o: &crate::object::Object,
    name_code: &dyn Fn(&crate::object::Closure) -> Option<Box<[u32]>>,
    out: &mut Vec<(Gc, OwnedField)>,
    closures: &mut Vec<Box<[u32]>>,
) -> Result<(), Declined> {
    let (props, elements, kind) = o.image_parts();
    if let Props::Dict(d) = props {
        out.push((g, OwnedField::Dict(d.clone())));
    }
    if !elements.is_unallocated() {
        out.push((g, OwnedField::Elements(elements.clone())));
    }
    match kind {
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
            let crate::object::NativeFunction {
                imp,
                data,
                constructor: _,
                realm: _,
            } = &**n;
            if !matches!(imp, NativeImpl::Builtin(_) | NativeImpl::Id(_)) {
                return Err(Declined::Cell("host closure"));
            }
            if data.capacity() != 0 {
                out.push((g, OwnedField::NativeData(data.clone())));
            }
            Ok(())
        }
        ObjectKind::Function(c) => {
            // The class elements are owned; the code is named here and written by
            // `Closure::write_code`; the rest is plain data copied with the cell.
            let crate::object::Closure { class, .. } = &**c;
            let path = name_code(c).ok_or(Declined::Cell("code outside the scripts"))?;
            closures.push(path);
            out.push((g, OwnedField::Closure(class.clone())));
            Ok(())
        }
        other => data_fields(heap, g, other, out),
    }
}

/// [`owned_fields`] of the kinds that own data (collections, bound arguments, promise
/// reactions, regular expressions), or why the others decline.
fn data_fields(
    heap: &Heap,
    g: Gc,
    kind: &ObjectKind,
    out: &mut Vec<(Gc, OwnedField)>,
) -> Result<(), Declined> {
    let mut collection = |data: &crate::object::MapData, c| {
        out.push((g, OwnedField::Collection(Box::new(data.clone()), c)));
        Ok(())
    };
    match kind {
        ObjectKind::Map(data) => collection(data, Collection::Map),
        ObjectKind::Set(data) => collection(data, Collection::Set),
        // Weak containers are listed as the heap's in each copy, so their entries are traced
        // as ephemerons, cleared and finalized as in any heap (referents that are image cells
        // never die).
        ObjectKind::WeakMap(data) => collection(data, Collection::WeakMap),
        ObjectKind::WeakSet(data) => collection(data, Collection::WeakSet),
        ObjectKind::WeakRef(target) => {
            out.push((g, OwnedField::WeakRef((**target).clone())));
            Ok(())
        }
        ObjectKind::FinalizationRegistry(data) => {
            out.push((g, OwnedField::Registry(data.clone())));
            Ok(())
        }
        ObjectKind::Bound(b) => {
            let crate::object::BoundFunction {
                target: _,
                this: _,
                args,
            } = &**b;
            if args.capacity() != 0 {
                out.push((g, OwnedField::BoundArgs(args.clone())));
            }
            Ok(())
        }
        ObjectKind::Promise(p) => {
            let crate::object::PromiseData { state, handled: _ } = &**p;
            // A reaction resuming a coroutine names a generator, which declines on its own.
            if let crate::object::PromiseState::Pending { fulfill, reject } = state
                && (fulfill.capacity() != 0 || reject.capacity() != 0)
            {
                out.push((g, OwnedField::Promise(state.clone())));
            }
            Ok(())
        }
        ObjectKind::RegExp(r) => {
            let crate::regexp::RegExpObject {
                source,
                flags,
                pattern: _,
                flag_set,
            } = &**r;
            out.push((
                g,
                OwnedField::RegExp {
                    source: *source,
                    flags: *flags,
                    units: heap.with_units(*source, |u| u.into()),
                    flag_set: *flag_set,
                },
            ));
            Ok(())
        }
        ObjectKind::Error(Some(_)) => Err(Declined::Cell("Error with a stack")),
        ObjectKind::CallSite(_) => Err(Declined::Cell("call site")),
        ObjectKind::Generator(_) => Err(Declined::Cell("generator")),
        ObjectKind::Arguments { .. } => Err(Declined::Cell("arguments object")),
        ObjectKind::StringIterator(_)
        | ObjectKind::RegExpStringIterator(_)
        | ObjectKind::AsyncFromSyncIterator(_)
        | ObjectKind::IteratorHelper(_)
        | ObjectKind::ForIn(_) => Err(Declined::Cell("iterator state")),
        ObjectKind::DisposableStack(_) => Err(Declined::Cell("disposable stack")),
        ObjectKind::Intl(_) => Err(Declined::Cell("Intl object")),
        ObjectKind::Namespace(_) => Err(Declined::Cell("module namespace")),
        ObjectKind::Context(_) => Err(Declined::Cell("global object of a context")),
        ObjectKind::Guarded(_) => Err(Declined::Cell("guarded object")),
        ObjectKind::List(_) => Err(Declined::Cell("list")),
        ObjectKind::ArrayBuffer(_) | ObjectKind::TypedArray(_) | ObjectKind::DataView(_) => {
            Err(Declined::Cell("buffer"))
        }
        // Handled by `owned_fields`.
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
        | ObjectKind::Error(None)
        | ObjectKind::Native(_)
        | ObjectKind::Function(_) => Ok(()),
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
    pub fn export_image(&self, names: &Names<'_>) -> Result<HeapImage, Declined> {
        if let Some(&why) = self.state_declines().first() {
            return Err(Declined::State(why));
        }
        if !self.space.exportable() {
            return Err(Declined::Unswept);
        }
        // The copies of owned storage are the image's, not this heap's growth.
        let _unnoted = super::external::unnoted();
        let mut scan = Scan::default();
        // Every sweep is finished (checked above): every cell not free is live, and its payload
        // is copied. The cells are checked before any byte is copied.
        for g in self.space.all_cells() {
            scan.cell(self, g, names)?;
        }
        let regions = self.space.export_regions().ok_or(Declined::Unswept)?;
        // Every live weak container has its contents among `owned` (a copy lists them).
        debug_assert!(
            self.weak_all
                .iter()
                .all(|g| scan.owned.iter().any(|(c, f)| c == g && f.is_weak()))
        );
        Ok(HeapImage {
            regions,
            owned: scan.owned.into_boxed_slice(),
            closures: scan.closures.into_boxed_slice(),
            layouts: scan.layouts.into_boxed_slice(),
            empty: self.empty.0,
            chars: self.chars.clone().into_boxed_slice(),
            bytes: self.bytes,
            young: (self.young_scale, self.young_survives),
        })
    }

    /// Every reason [`Heap::export_image`] would decline for, with how many cells (or `1` for
    /// the heap's state) give it: diagnostics for what an image still needs to copy. Empty
    /// when it would capture. The caller collects first, as for a capture.
    #[must_use]
    pub fn image_declines(&self, names: &Names<'_>) -> BTreeMap<&'static str, usize> {
        let mut out = BTreeMap::new();
        for why in self.state_declines() {
            *out.entry(why).or_default() += 1;
        }
        if !self.space.exportable() {
            *out.entry(Declined::Unswept.reason()).or_default() += 1;
            return out;
        }
        let _unnoted = super::external::unnoted();
        for g in self.space.all_cells() {
            if let Err(d) = Scan::default().cell(self, g, names) {
                *out.entry(d.reason()).or_default() += 1;
            }
        }
        out
    }

    /// Every reason the heap's own state declines a capture for.
    fn state_declines(&self) -> Vec<&'static str> {
        let checks = [
            (self.host_weak.is_empty(), "host weak table"),
            (self.finalized.is_empty(), "pending finalizers"),
            (self.pins.is_empty(), "pinned cells"),
        ];
        checks
            .into_iter()
            .filter(|(ok, _)| !ok)
            .map(|(_, why)| why)
            .collect()
    }

    /// A fresh heap holding a copy of `image`'s cells (immortal, see the module docs), its
    /// closures given `codes` (one per [`HeapImage::closure_codes`], in order).
    ///
    /// # Panics
    ///
    /// Panics if `codes` and `layouts` do not give every closure its code and every
    /// environment its layout.
    #[must_use]
    pub fn from_image(
        options: SpaceOptions,
        image: &HeapImage,
        codes: &[crate::object::ClosureCode],
        layouts: &[std::sync::Arc<crate::bytecode::EnvLayout>],
    ) -> Self {
        assert_eq!(
            codes.len(),
            image.closures.len(),
            "a code for every closure"
        );
        assert_eq!(
            layouts.len(),
            image.layouts.len(),
            "a layout for every environment"
        );
        let mut space = Space::new(options);
        // The copied storage is in the image's live bytes, which the heap starts with.
        let _unnoted = super::external::unnoted();
        // SAFETY: `image` came from `export_regions` in this process, and `owned` lists every
        // owned field of its live cells: `export_image` declines any cell with another (see
        // `owned_fields`).
        unsafe { space.adopt_image(&image.regions, &image.owned, codes, layouts) };
        let mut heap = Self::with_space(space, crate::string::JsStr(image.empty));
        heap.chars = image.chars.to_vec();
        // The image's weak containers are this heap's.
        heap.weak_all = image
            .owned
            .iter()
            .filter(|(_, f)| f.is_weak())
            .map(|&(g, _)| g)
            .collect();
        heap.bytes = image.bytes;
        heap.old_bytes = image.bytes;
        heap.major_limit = image.bytes.max(super::MIN_MAJOR_LIMIT);
        (heap.young_scale, heap.young_survives) = image.young;
        heap.pace_young();
        heap
    }
}
