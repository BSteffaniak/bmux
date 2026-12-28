//! Layers a presenter shows straight from its own GPU: a texture handed over, not copied.
//!
//! A producer that draws on the presenter's GPU device pushes its finished texture with
//! [`crate::paint::PaintCx::push_gpu_layer`]. The source is opaque here ([`Any`]): the producer
//! and the presenter agree on its type, this crate never looks inside.
//!
//! A layer exists only between a producer and a presenter of the same process and build that
//! share a GPU context, which a presenter says with
//! [`crate::native_picture::PictureCapabilities::shared_gpu`]. Everyone else (a terminal, a
//! browser, a recording, a remote viewer, a plugin of its own process) gets the layer's
//! [fallback](GpuLayer::fallback): an ordinary image under the same key, or else the cells the
//! producer painted there. A layer and a [`GpuContextToken`] therefore have no serialized form.

#[cfg(test)]
mod tests;

use std::any::Any;
use std::sync::Arc;
// simulation-safe: never read or written
use std::sync::atomic::AtomicU8;

use crate::geometry::Rect;
use crate::image::{ImageBounds, ImageKey, ImagePayload};
use crate::image_scene::subtract_rect;

/// Has an address of its own in every copy of this crate a process loads. Not a constant, which
/// a linker could fold with another.
// simulation-safe: only its address is used
static THIS_COPY: AtomicU8 = AtomicU8::new(0);

/// Names one GPU context of this process.
///
/// Two tokens are equal only if they were made for the same context by the same copy of this
/// crate: a separately built library in the same process counts its contexts itself and may lay
/// its types out differently, so its tokens never equal ours. Only then may a layer's source be
/// cast.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct GpuContextToken {
    copy: usize,
    context: u64,
}

impl GpuContextToken {
    /// The token of the context its owner calls `context` (unique among this process's).
    #[must_use]
    pub fn new(context: u64) -> Self {
        Self {
            copy: std::ptr::from_ref(&THIS_COPY).addr(),
            context,
        }
    }

    /// The token a separately built copy of this crate would make.
    #[cfg(test)]
    pub(crate) fn of_another_copy(context: u64) -> Self {
        let mut token = Self::new(context);
        token.copy = token.copy.wrapping_add(1);
        token
    }
}

impl std::fmt::Debug for GpuContextToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The address differs from run to run and says nothing.
        f.debug_tuple("GpuContextToken")
            .field(&self.context)
            .finish()
    }
}

/// A finished texture on the presenter's GPU, and where it shows.
#[derive(Clone)]
pub struct GpuLayer {
    /// The context `source` lives on. The layer is only staged for a presenter declaring it.
    pub context: GpuContextToken,
    /// Stable identity across frames, shared with the image `fallback` becomes.
    pub key: ImageKey,
    /// What the presenter samples, of a type it and the producer agree on. The presenter keeps it
    /// until its GPU has finished every frame showing it; a producer that finds itself the only
    /// holder may draw into it again.
    pub source: Arc<dyn Any + Send + Sync>,
    /// Where it shows, stretched to fit (local cells, as an image's destination).
    pub destination: Rect,
    /// The part of `destination` that shows.
    pub clip: Rect,
    /// Its order among the layers between the same images and native pictures: lower first.
    pub z: i16,
    /// Changes whenever the contents of `source` do.
    pub generation: u64,
    /// The same picture for everyone who cannot sample `source`, contributed as an image under
    /// `key`. `None` if the cells painted below already say it.
    pub fallback: Option<ImagePayload>,
}

impl PartialEq for GpuLayer {
    fn eq(&self, other: &Self) -> bool {
        same_source(&self.source, &other.source)
            && self.context == other.context
            && self.key == other.key
            && self.destination == other.destination
            && self.clip == other.clip
            && self.z == other.z
            && self.generation == other.generation
            && self.fallback == other.fallback
    }
}

impl Eq for GpuLayer {}

impl std::fmt::Debug for GpuLayer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GpuLayer")
            .field("context", &self.context)
            .field("key", &self.key)
            .field("destination", &self.destination)
            .field("clip", &self.clip)
            .field("z", &self.z)
            .field("generation", &self.generation)
            .field("fallback", &self.fallback.is_some())
            .finish_non_exhaustive()
    }
}

/// Whether `a` and `b` are one allocation. Their vtables may differ between codegen units.
fn same_source(a: &Arc<dyn Any + Send + Sync>, b: &Arc<dyn Any + Send + Sync>) -> bool {
    std::ptr::addr_eq(Arc::as_ptr(a), Arc::as_ptr(b))
}

/// A layer staged on a frame: placed, with what was staged before it.
#[derive(Debug, Clone)]
pub(crate) struct StagedLayer {
    pub(crate) layer: GpuLayer,
    pub(crate) bounds: ImageBounds,
    /// The bounds inside the frame and every clip.
    pub(crate) shown: Rect,
    pub(crate) images_before: usize,
    pub(crate) natives_before: usize,
    pub(crate) occlusions_before: usize,
}

impl StagedLayer {
    /// The layer as presented, with every later occlusion taken out. `None` if nothing shows.
    pub(crate) fn resolve(
        self,
        occlusions: &[(usize, Rect)],
        retained_images: usize,
    ) -> Option<PreparedLayer> {
        let mut visible = vec![self.shown];
        for (_, area) in occlusions.get(self.occlusions_before..).unwrap_or_default() {
            visible = visible
                .into_iter()
                .flat_map(|piece| subtract_rect(piece, *area))
                .collect();
        }
        visible.sort_by_key(|piece| (piece.y, piece.x));
        (!visible.is_empty()).then_some(PreparedLayer {
            bounds: self.bounds,
            visible,
            image_boundary: self.images_before + retained_images,
            native_boundary: self.natives_before,
            layer: self.layer,
        })
    }
}

/// A layer of a prepared frame, for the presenter that declared its context.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedLayer {
    layer: GpuLayer,
    bounds: ImageBounds,
    visible: Vec<Rect>,
    image_boundary: usize,
    native_boundary: usize,
}

impl PreparedLayer {
    /// The context the source lives on; to be compared before the source is cast.
    #[must_use]
    pub const fn context(&self) -> GpuContextToken {
        self.layer.context
    }

    /// Its identity. An image of the same source key is its fallback: a presenter shows one or
    /// the other.
    #[must_use]
    pub const fn key(&self) -> &ImageKey {
        &self.layer.key
    }

    /// What to sample (see [`GpuLayer::source`]).
    #[must_use]
    pub const fn source(&self) -> &Arc<dyn Any + Send + Sync> {
        &self.layer.source
    }

    /// Changes whenever the source's contents do.
    #[must_use]
    pub const fn generation(&self) -> u64 {
        self.layer.generation
    }

    /// The frame cells the whole source is stretched over, which may lie partly off screen.
    #[must_use]
    pub const fn bounds(&self) -> ImageBounds {
        self.bounds
    }

    /// The frame cells it shows in: disjoint, not empty, by row and column.
    #[must_use]
    pub fn visible(&self) -> &[Rect] {
        &self.visible
    }

    /// How many of the frame's image contributions lie below it; the later ones lie above.
    #[must_use]
    pub const fn image_boundary(&self) -> usize {
        self.image_boundary
    }

    /// How many of the frame's native pictures lie below it; the later ones lie above.
    #[must_use]
    pub const fn native_boundary(&self) -> usize {
        self.native_boundary
    }

    /// Whether `other` shows the same thing at the same place, so nothing is to be redrawn.
    #[must_use]
    pub fn same_draw(&self, other: &Self) -> bool {
        self.layer.context == other.layer.context
            && self.layer.key == other.layer.key
            && self.layer.generation == other.layer.generation
            && same_source(&self.layer.source, &other.layer.source)
            && self.bounds == other.bounds
            && self.visible == other.visible
            && self.image_boundary == other.image_boundary
            && self.native_boundary == other.native_boundary
    }
}

/// The layers of a frame in drawing order: between the same images and native pictures by
/// [`GpuLayer::z`], then in paint order.
pub(crate) fn resolve_all(
    staged: Vec<StagedLayer>,
    occlusions: &[(usize, Rect)],
    retained_images: usize,
) -> Vec<PreparedLayer> {
    let mut layers: Vec<_> = staged
        .into_iter()
        .filter_map(|staged| staged.resolve(occlusions, retained_images))
        .collect();
    layers.sort_by_key(|layer| (layer.native_boundary, layer.image_boundary, layer.layer.z));
    layers
}
