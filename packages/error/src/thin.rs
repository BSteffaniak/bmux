//! A [`Layer`] and the means to reach it in one allocation, behind a pointer
//! one word wide.
//!
//! A `Box<dyn Layer>` is two words, which would make every `Result<T, Error>`
//! wider, and boxing the layer inside a thin box would allocate twice for each
//! error. Instead each allocation starts with a [`Header`] naming the
//! functions that reach the layer stored after it, the layout `anyhow` uses.
//!
//! All unsafe code in this crate is here. Its one invariant: a `ThinBox`'s
//! `header` points to a live `Node<L>` it owns, allocated by
//! [`ThinBox::new`], whose header holds `Node::<L>::VTABLE` for that same `L`
//! and a pointer to that node's own layer.

use std::mem::ManuallyDrop;
use std::ptr::NonNull;

use super::Layer;

/// An owned [`Layer`] of any type behind a one-word pointer.
pub struct ThinBox {
    header: NonNull<Header>,
}

/// The start of every allocation.
struct Header {
    /// The layer after this header, so reaching it is one load.
    layer: NonNull<dyn Layer>,
    vtable: &'static Vtable,
}

/// How to drop or move out the node of one concrete layer type.
struct Vtable {
    drop: unsafe fn(NonNull<Header>),
    take: unsafe fn(NonNull<Header>) -> Box<dyn Layer>,
}

/// One allocation: the header first, so a pointer to the node is a pointer
/// to its header.
#[repr(C)]
struct Node<L> {
    header: Header,
    layer: L,
}

impl<L: Layer> Node<L> {
    const VTABLE: Vtable = Vtable {
        drop: Self::drop,
        take: Self::take,
    };

    /// # Safety
    ///
    /// `header` points to a live `Node<L>` that is not used afterwards.
    unsafe fn drop(header: NonNull<Header>) {
        // SAFETY: the node was allocated by `Box::new` in `ThinBox::new` and is
        // owned by the caller, who gives it up.
        // simulation-safe: only hands the allocation back to its box; no address is observed.
        drop(unsafe { Box::from_raw(header.cast::<Self>().as_ptr()) });
    }

    /// # Safety
    ///
    /// As [`Node::drop`].
    unsafe fn take(header: NonNull<Header>) -> Box<dyn Layer> {
        // SAFETY: as in `Node::drop`.
        // simulation-safe: as in `Node::drop`.
        let node = unsafe { Box::from_raw(header.cast::<Self>().as_ptr()) };
        Box::new(node.layer)
    }
}

impl ThinBox {
    pub fn new<L: Layer>(layer: L) -> Self {
        let node = Box::into_raw(Box::new(Node {
            header: Header {
                layer: NonNull::<L>::dangling(),
                vtable: &Node::<L>::VTABLE,
            },
            layer,
        }));
        // SAFETY: `node` is a live, uniquely owned allocation; `&raw mut`
        // creates no reference, and the layer pointer keeps the provenance of
        // the whole allocation, which never moves.
        unsafe {
            (*node).header.layer = NonNull::new_unchecked(&raw mut (*node).layer);
            Self {
                header: NonNull::new_unchecked(node).cast(),
            }
        }
    }

    /// The header, read through a shared reference that covers only it.
    const fn header(&self) -> &Header {
        // SAFETY: the header is initialized and never written after `new`, and
        // no `&mut` to it exists (`get_mut` reaches only the layer).
        unsafe { self.header.as_ref() }
    }

    pub fn get(&self) -> &dyn Layer {
        // SAFETY: the layer is live and owned by `self`; borrowing `self`
        // shares it for the returned lifetime.
        unsafe { self.header().layer.as_ref() }
    }

    // `&mut self` is what makes the returned `&mut` exclusive, though nothing in
    // `self` itself changes.
    #[allow(clippy::needless_pass_by_ref_mut)]
    pub fn get_mut(&mut self) -> &mut dyn Layer {
        let mut layer = self.header().layer;
        // SAFETY: as in `get`; borrowing `self` mutably makes this the only
        // access for the returned lifetime.
        unsafe { layer.as_mut() }
    }

    /// Moves the layer into a `Box` of its own, for taking it apart.
    pub fn take(self) -> Box<dyn Layer> {
        let this = ManuallyDrop::new(self);
        // SAFETY: the node is live and owned; `this` is never dropped, so the
        // node is not used again.
        unsafe { (this.header().vtable.take)(this.header) }
    }
}

impl Drop for ThinBox {
    fn drop(&mut self) {
        // SAFETY: the node is live and owned, and `self` is going away.
        unsafe { (self.header().vtable.drop)(self.header) }
    }
}

// SAFETY: a `ThinBox` owns its layer like a `Box` would, and every `Layer` is
// `Send + Sync`.
unsafe impl Send for ThinBox {}
// SAFETY: as above.
unsafe impl Sync for ThinBox {}
