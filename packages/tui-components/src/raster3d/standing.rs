//! What a [`Part`](super::Part) keeps for the CPU: where its meshes lie in the world.
//!
//! A part's draws stay as they are, so their vertices and faces need placing only once, when a
//! frame first shows them. It is what drawing would work out again and never changes a bit. The
//! part owns it: it goes when the part is recorded anew or dropped, and nothing has to be looked
//! up, compared or let go in time.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::raster::Placed;
use super::scene::MeshDraw;
use super::view::{Containment, View};

/// The most bytes all parts of the process keep together. Past it, what is not placed yet is
/// drawn as it is outside of parts.
static ROOM: Room = Room::new(32 * 1024 * 1024);

/// Bytes that may be kept.
#[derive(Debug)]
struct Room {
    used: AtomicUsize,
    most: usize,
}

impl Room {
    const fn new(most: usize) -> Self {
        Self {
            used: AtomicUsize::new(0),
            most,
        }
    }

    /// Take `bytes` of it, if there are as many left.
    fn take(&'static self, bytes: usize) -> Option<Taken> {
        let more = |used: usize| used.checked_add(bytes).filter(|used| *used <= self.most);
        self.used
            .try_update(Ordering::Relaxed, Ordering::Relaxed, more)
            .ok()?;
        Some(Taken { room: self, bytes })
    }
}

/// Bytes of a [`Room`], given back when dropped.
#[derive(Debug)]
struct Taken {
    room: &'static Room,
    bytes: usize,
}

impl Drop for Taken {
    fn drop(&mut self) {
        self.room.used.fetch_sub(self.bytes, Ordering::Relaxed);
    }
}

/// A placed mesh, and the room it takes.
#[derive(Debug)]
struct Kept {
    placed: Placed,
    _taken: Taken,
}

/// The placed meshes of a part, each at the place of its draw. Made by whichever thread needs
/// one first.
#[derive(Debug, Default)]
pub(super) struct Standing(OnceLock<Box<[OnceLock<Box<Kept>>]>>);

/// A copy places its own: a part is copied to be recorded anew.
impl Clone for Standing {
    fn clone(&self) -> Self {
        Self::default()
    }
}

impl Standing {
    /// Where `draw`, the part's `index`th of `count`, lies. `None` if `view` does not show it
    /// and nobody needed it yet, or if there is no room for it.
    pub(super) fn placed(
        &self,
        index: usize,
        count: usize,
        draw: &MeshDraw,
        view: &View,
    ) -> Option<&Placed> {
        self.placed_in(&ROOM, index, count, draw, view)
    }

    fn placed_in(
        &self,
        room: &'static Room,
        index: usize,
        count: usize,
        draw: &MeshDraw,
        view: &View,
    ) -> Option<&Placed> {
        let all = self
            .0
            .get_or_init(|| std::iter::repeat_with(OnceLock::new).take(count).collect());
        let place = all.get(index)?;
        if let Some(kept) = place.get() {
            return Some(&kept.placed);
        }
        let (mesh, transform) = (&draw.mesh, &draw.instance.transform);
        let (center, radius) = Placed::sphere(mesh, transform)?;
        if view.sphere_test(center, radius) == Containment::Outside {
            return None;
        }
        let taken = room.take(size_of::<Kept>() + Placed::bytes_for(mesh))?;
        let kept = place.get_or_init(|| {
            Box::new(Kept {
                placed: Placed::new(mesh, transform),
                _taken: taken,
            })
        });
        Some(&kept.placed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::raster3d::{Instance, Mesh, MeshRef, Transform};
    use crate::world::{Camera, Vec3};
    use bmux_color::Rgb;
    use bmux_tui::geometry::Size;

    const COUNT: u8 = 10;

    /// Boxes in a row away from the eye, and a view of all of them or of none.
    fn boxes() -> (Vec<MeshDraw>, [View; 2]) {
        let half = Vec3::new(0.5, 0.5, 0.5);
        let mesh = MeshRef::new(Mesh::cuboid(-half, half, Rgb::WHITE));
        let draws = (0..COUNT)
            .map(|index| MeshDraw {
                mesh: mesh.clone(),
                instance: Instance::new(
                    Transform::at(Vec3::new(0.0, 0.0, -2.0 * f64::from(index))).affine(),
                ),
                coverage: 1.0,
            })
            .collect();
        let eye = Vec3::new(0.0, 0.0, 5.0);
        let views = [-1.0, 1.0].map(|ahead| {
            let camera = Camera::new(eye, Vec3::new(0.0, 0.0, 5.0 + ahead));
            View::new(&camera, Size::new(80, 24), 2.0).expect("a view")
        });
        (draws, views)
    }

    fn show(standing: &Standing, room: &'static Room, draws: &[MeshDraw], view: &View) -> usize {
        let placed = |(index, draw)| standing.placed_in(room, index, draws.len(), draw, view);
        draws.iter().enumerate().filter_map(placed).count()
    }

    /// What is kept neither grows from frame to frame nor outlives the part.
    #[test]
    fn a_mesh_is_placed_once_and_let_go_with_its_part() {
        static ROOM: Room = Room::new(16 * 1024);
        let used = || ROOM.used.load(Ordering::Relaxed);
        let (draws, [ahead, behind]) = boxes();
        let standing = Standing::default();
        assert_eq!(show(&standing, &ROOM, &draws, &behind), 0);
        assert_eq!(used(), 0, "nothing is placed that nobody sees");
        assert_eq!(show(&standing, &ROOM, &draws, &ahead), usize::from(COUNT));
        let bytes = used();
        assert!(bytes > 0);
        for _ in 0..100 {
            show(&standing, &ROOM, &draws, &ahead);
            show(&standing, &ROOM, &draws, &behind);
        }
        assert_eq!(used(), bytes);
        let copy = standing.clone();
        assert_eq!(used(), bytes);
        drop(standing);
        assert_eq!(used(), 0);
        assert_eq!(show(&copy, &ROOM, &draws, &ahead), usize::from(COUNT));
    }

    /// Parts together never keep more than there is room for, and room given back is used.
    #[test]
    fn no_more_is_kept_than_there_is_room_for() {
        static ROOM: Room = Room::new(4 * 1024);
        let (draws, [ahead, _]) = boxes();
        let [first, second] = [Standing::default(), Standing::default()];
        let shown = show(&first, &ROOM, &draws, &ahead);
        assert!(0 < shown && shown < usize::from(COUNT), "{shown}");
        assert_eq!(show(&second, &ROOM, &draws, &ahead), 0);
        assert!(ROOM.used.load(Ordering::Relaxed) <= ROOM.most);
        drop(first);
        assert_eq!(show(&second, &ROOM, &draws, &ahead), shown);
    }
}
