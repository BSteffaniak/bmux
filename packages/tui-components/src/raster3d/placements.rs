//! What stands still is not transformed anew every frame.
//!
//! Ground, streets and rooms are large meshes drawn through the same instance frame after frame.
//! Where their vertices and faces lie in the world is kept from the second time on. It is what
//! drawing would work out again, so it never changes a bit, and nobody has to say what stands
//! still.

use std::collections::BTreeMap;
use std::sync::Arc;

use super::asset::AssetKey;
use super::raster::Placed;
use super::scene::{Draw, MeshDraw, SceneList};
use crate::world::Vec3;

/// The smallest mesh worth looking up, in triangles.
const LEAST: usize = 32;

/// The most triangles placed for a frame, so that a new scene costs no frame much.
const PER_FRAME: usize = 16_384;

/// The most kept, in bytes.
const MOST_BYTES: usize = 16 * 1024 * 1024;

/// The frames after which one nobody drew is let go: soon if it was drawn once, as whatever
/// moves is, and late if it was kept, for whoever looks away for a moment.
const FORGET: u64 = 2;
const FORGET_PLACED: u64 = 120;

/// A mesh through an instance: its content, and the bits of the transform.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Place {
    mesh: AssetKey,
    /// The translation first, which differs most often.
    translation: [u64; 3],
    matrix: [[u64; 3]; 3],
}

impl Place {
    fn of(draw: &MeshDraw) -> Self {
        let transform = &draw.instance.transform;
        let Vec3 { x, y, z } = transform.translation;
        Self {
            mesh: draw.mesh.key(),
            translation: [x, z, y].map(f64::to_bits),
            matrix: transform.matrix.map(|row| row.map(f64::to_bits)),
        }
    }
}

#[derive(Debug)]
struct Known {
    /// The frame that drew it last.
    used: u64,
    placed: Option<Arc<Placed>>,
}

/// The meshes a scene draws whose places are known, by the numbers of their draws, in order.
pub(super) type Standing = Vec<(usize, Arc<Placed>)>;

/// The placements of the last frames.
#[derive(Debug, Default)]
pub(super) struct Placements {
    known: BTreeMap<Place, Known>,
    bytes: usize,
    frame: u64,
    /// Triangles that may still be placed for this frame.
    left: usize,
}

impl Placements {
    /// A frame begins, of one scene or of several drawn together.
    pub(super) fn begin(&mut self) {
        self.frame += 1;
        self.left = PER_FRAME;
        let (frame, bytes) = (self.frame, &mut self.bytes);
        self.known.retain(|_, known| {
            let patience = if known.placed.is_some() {
                FORGET_PLACED
            } else {
                FORGET
            };
            let keep = known.used + patience >= frame;
            if let Some(placed) = known.placed.as_ref().filter(|_| !keep) {
                *bytes -= placed.bytes();
            }
            keep
        });
    }

    /// Put the draws of `scene` from number `first` on that stand still into `standing`.
    pub(super) fn find(&mut self, scene: &SceneList, first: usize, standing: &mut Standing) {
        standing.clear();
        let draws = scene.numbered(first..usize::MAX);
        for (number, draw) in draws.flat_map(|(first, draws)| (first..).zip(draws)) {
            if let Draw::Mesh(draw) = draw
                && draw.mesh.triangles().len() >= LEAST
                && draw.coverage >= 1.0
                && let Some(placed) = self.placed(draw)
            {
                standing.push((number, placed));
            }
        }
    }

    fn placed(&mut self, draw: &MeshDraw) -> Option<Arc<Placed>> {
        let used = self.frame;
        let known = match self.known.entry(Place::of(draw)) {
            std::collections::btree_map::Entry::Vacant(entry) => {
                entry.insert(Known { used, placed: None });
                return None;
            }
            std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
        };
        known.used = used;
        if known.placed.is_none() {
            let triangles = draw.mesh.triangles().len();
            let bytes = Placed::bytes_for(&draw.mesh);
            if triangles > self.left || self.bytes + bytes > MOST_BYTES {
                return None;
            }
            self.left -= triangles;
            self.bytes += bytes;
            known.placed = Some(Arc::new(Placed::new(&draw.mesh, &draw.instance.transform)));
        }
        known.placed.clone()
    }

    /// How many are kept, and their bytes.
    #[cfg(test)]
    pub(super) fn kept(&self) -> (usize, usize) {
        let placed = self.known.values().filter(|known| known.placed.is_some());
        (placed.count(), self.bytes)
    }
}
