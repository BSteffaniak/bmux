//! Frame-to-frame reconciliation for protocol-neutral image contributions.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use crate::image::{ImageContribution, ImageKey, ImageLifecycle, ImagePlacement};

#[cfg(test)]
thread_local! {
    // Actual active snapshots and delta constructions on this test thread.
    static RECONCILE_WORK: std::cell::Cell<(usize, usize)> = const { std::cell::Cell::new((0, 0)) };
}

/// Changes produced by reconciling one rendered frame with the active image scene.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct ImageSceneDelta {
    /// Images newly added or changed by this frame, in stable key order.
    pub upserted: Vec<ImagePlacement>,
    /// Keys removed explicitly or because a frame-scoped image became stale.
    pub removed: Vec<ImageKey>,
}

/// Protocol-neutral visible image scene with composer-local retained sources.
///
/// Images lie as they were painted: what is painted later is on top, like cells, except that
/// [`ImagePlacement::z`] comes first. Keys play no part.
///
/// Equality and serialization describe only visible placements and their order. Hidden originals
/// and fragment provenance belong to the authoritative composer, are preserved by
/// cloning, and are not transferred to audience snapshots as resource ownership.
#[derive(Debug, Clone, Default)]
pub struct ImageScene {
    active: BTreeMap<ImageKey, ImagePlacement>,
    /// The keys of `active`, lowest first. Shared, as is `painted`: the order seldom changes, so
    /// a frame and a copy of the scene keep the lists they have.
    drawn: Arc<[ImageKey]>,
    sources: BTreeMap<ImageKey, ImagePlacement>,
    /// The keys of `sources` as they were painted, first to last.
    painted: Arc<[ImageKey]>,
    visibility_sources: BTreeMap<ImageKey, ImageKey>,
}

impl PartialEq for ImageScene {
    fn eq(&self, other: &Self) -> bool {
        self.active == other.active && self.drawn == other.drawn
    }
}

/// A scene is serialized as the map of its visible placements by key, its entries in the order
/// they are drawn. Versions that kept no order read and write the same map, sorted by key.
#[cfg(feature = "serde")]
mod wire {
    use super::{BTreeMap, ImageKey, ImagePlacement, ImageScene};
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    struct Active<'a>(&'a ImageScene);

    impl Serialize for Active<'_> {
        fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            serializer.collect_map(self.0.placements().map(|image| (&image.key, image)))
        }
    }

    impl Serialize for ImageScene {
        fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            use serde::ser::SerializeStruct;
            let mut scene = serializer.serialize_struct("ImageScene", 1)?;
            scene.serialize_field("active", &Active(self))?;
            scene.end()
        }
    }

    /// The entries of a map, in the order they are written.
    struct Entries(Vec<(ImageKey, ImagePlacement)>);

    impl<'de> Deserialize<'de> for Entries {
        fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
            struct Visitor;
            impl<'de> serde::de::Visitor<'de> for Visitor {
                type Value = Entries;

                fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                    formatter.write_str("a map of image placements")
                }

                fn visit_map<A: serde::de::MapAccess<'de>>(
                    self,
                    mut map: A,
                ) -> Result<Entries, A::Error> {
                    let mut entries = Vec::new();
                    while let Some(entry) = map.next_entry()? {
                        entries.push(entry);
                    }
                    Ok(Entries(entries))
                }
            }
            deserializer.deserialize_map(Visitor)
        }
    }

    #[derive(Deserialize)]
    #[serde(rename = "ImageScene")]
    struct Read {
        active: Entries,
    }

    impl<'de> Deserialize<'de> for ImageScene {
        fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
            let Entries(entries) = Read::deserialize(deserializer)?.active;
            let mut active = BTreeMap::new();
            let mut drawn = Vec::with_capacity(entries.len());
            for (key, placement) in entries {
                if active.insert(key.clone(), placement).is_none() {
                    drawn.push(key);
                }
            }
            Ok(Self {
                active,
                drawn: drawn.into(),
                ..Self::default()
            })
        }
    }
}

impl Eq for ImageScene {}

impl ImageScene {
    /// Return active image placements in the order they are drawn, lowest first.
    pub fn placements(&self) -> impl ExactSizeIterator<Item = &ImagePlacement> {
        self.drawn.iter().map(|key| &self.active[key])
    }

    /// The images both scenes show that lie elsewhere among those in the other: of any two that
    /// changed places, at least one.
    pub fn restacked<'a>(&'a self, other: &'a Self) -> impl Iterator<Item = &'a ImagePlacement> {
        restacked((&self.drawn, &self.active), (&other.drawn, &other.active))
            .map(|key| &self.active[key])
    }

    /// Return the active placement for `key`.
    #[must_use]
    pub fn get(&self, key: &ImageKey) -> Option<&ImagePlacement> {
        self.active.get(key)
    }

    /// Retained original placements, including hidden persistent images.
    pub fn source_placements(&self) -> impl ExactSizeIterator<Item = &ImagePlacement> {
        self.sources.values()
    }

    /// Original caller identity for a visible derived fragment.
    #[must_use]
    pub fn source_key(&self, visible: &ImageKey) -> Option<&ImageKey> {
        self.visibility_sources.get(visible)
    }

    /// Clone retained sources with visible area outside the damaged regions.
    /// Partially replaced sources remain available for regional visibility clipping.
    #[must_use]
    pub fn contributions_outside(
        &self,
        regions: &[crate::geometry::Rect],
    ) -> Vec<ImageContribution> {
        self.painted
            .iter()
            .filter_map(|key| self.sources.get(key))
            .filter(|placement| {
                let mut pieces = vec![placement.clip.intersection(placement.destination)];
                for region in regions {
                    pieces = pieces
                        .into_iter()
                        .flat_map(|piece| subtract_rect(piece, *region))
                        .collect();
                }
                !pieces.is_empty()
            })
            .cloned()
            .map(ImageContribution::Present)
            .collect()
    }

    /// Reconcile contributions emitted by one complete rendered frame.
    ///
    /// Frame-scoped images omitted from `contributions` are removed. Persistent
    /// images remain until replaced or explicitly removed. If a key occurs more
    /// than once, contributions are applied in render order and the last one
    /// determines the final scene. Images lie in the order of their contributions; one kept
    /// without a contribution stays where it is among them.
    pub fn reconcile(&mut self, contributions: &[ImageContribution]) -> ImageSceneDelta {
        #[cfg(test)]
        RECONCILE_WORK.with(|work| work.set((work.get().0 + 1, work.get().1)));
        let previous = self.active.clone();
        let previously_drawn = Arc::clone(&self.drawn);
        self.apply_contributions(contributions, contributions, true);
        self.active.clone_from(&self.sources);
        self.drawn = self.sources_as_drawn(&previously_drawn);
        self.delta((&previously_drawn, &previous))
    }

    /// What changed since the scene showed `previous`.
    fn delta(
        &self,
        previous: (&[ImageKey], &BTreeMap<ImageKey, ImagePlacement>),
    ) -> ImageSceneDelta {
        #[cfg(test)]
        RECONCILE_WORK.with(|work| work.set((work.get().0, work.get().1 + 1)));
        let moved = restacked((&self.drawn, &self.active), previous).collect::<BTreeSet<_>>();
        let (_, previous) = previous;
        ImageSceneDelta {
            upserted: self
                .active
                .iter()
                .filter(|(key, placement)| {
                    previous.get(*key) != Some(*placement) || moved.contains(key)
                })
                .map(|(_, placement)| placement.clone())
                .collect(),
            removed: previous
                .keys()
                .filter(|key| !self.active.contains_key(*key))
                .cloned()
                .collect(),
        }
    }

    /// The sources' keys in the order they are drawn: by layer, then as they were painted. It is
    /// the list of `painted` or `before` itself when that has them so.
    fn sources_as_drawn(&self, before: &Arc<[ImageKey]>) -> Arc<[ImageKey]> {
        let layer = |key: &ImageKey| self.sources[key].z;
        if self.painted.is_sorted_by_key(layer) {
            return Arc::clone(&self.painted);
        }
        let mut keys = self.painted.to_vec();
        keys.sort_by_key(layer);
        if keys[..] == before[..] {
            return Arc::clone(before);
        }
        keys.into()
    }

    /// Put what a frame painted, in its order, among the images kept from before. One it does not
    /// paint stays above and below those it was, as far as the frame leaves that open.
    fn stack_painted(&mut self, contributions: &[ImageContribution]) {
        let present = contributions
            .iter()
            .filter_map(|contribution| match contribution {
                ImageContribution::Present(placement) => Some(&placement.key),
                ImageContribution::Remove(_) => None,
            });
        if present.eq(self.painted.iter())
            && self
                .painted
                .iter()
                .all(|key| self.sources.contains_key(key))
        {
            // The same images in the same order, as in most frames.
            return;
        }
        let mut painted = self.painted.to_vec();
        // An image is where it was painted last.
        let mut seen = BTreeSet::new();
        let mut fresh = contributions
            .iter()
            .rev()
            .filter_map(|contribution| match contribution {
                ImageContribution::Present(placement) => Some(&placement.key),
                ImageContribution::Remove(_) => None,
            })
            .filter(|key| self.sources.contains_key(*key) && seen.insert(*key))
            .collect::<Vec<_>>();
        fresh.reverse();
        painted.retain(|key| self.sources.contains_key(key));
        if painted.iter().all(|key| seen.contains(key)) {
            // The frame painted all there is.
            self.painted = fresh.into_iter().cloned().collect();
            return;
        }
        let mut last = None;
        for key in fresh {
            let at = painted.iter().position(|other| other == key);
            last = Some(match (at, last) {
                (Some(at), last) if last.is_none_or(|last| last < at) => at,
                (at, last) => {
                    let mut target = last.map_or(painted.len(), |last| last + 1);
                    if let Some(at) = at {
                        painted.remove(at);
                        // It was below: what follows it moved down by one.
                        target -= 1;
                    }
                    painted.insert(target, key.clone());
                    target
                }
            });
        }
        self.painted = painted.into();
    }

    /// Apply `contributions` to the sources; when they are a frame's `complete` image set,
    /// frame-scoped images they omit are removed. `fresh` are those the frame painted itself.
    fn apply_contributions(
        &mut self,
        contributions: &[ImageContribution],
        fresh: &[ImageContribution],
        complete: bool,
    ) {
        if self.sources.is_empty() && self.visibility_sources.is_empty() {
            // Serialized scenes contain only the active placements.
            self.sources.clone_from(&self.active);
            self.painted.clone_from(&self.drawn);
        }
        let contributed_keys = contributions
            .iter()
            .filter_map(|contribution| match contribution {
                ImageContribution::Present(placement) => Some(placement.key.clone()),
                ImageContribution::Remove(_) => None,
            })
            .collect::<BTreeSet<_>>();

        self.sources.retain(|key, placement| {
            !complete
                || placement.lifecycle == ImageLifecycle::Persistent
                || contributed_keys.contains(key)
        });

        for contribution in contributions {
            match contribution {
                ImageContribution::Present(placement) => {
                    self.sources
                        .insert(placement.key.clone(), placement.clone());
                }
                ImageContribution::Remove(key) => {
                    self.sources.remove(key);
                }
            }
        }

        self.stack_painted(fresh);
        self.visibility_sources.clear();
    }

    fn snapshot_active(&mut self) -> BTreeMap<ImageKey, ImagePlacement> {
        if self.sources.is_empty() && self.visibility_sources.is_empty() {
            // Bootstrap legacy serialized active-only scenes before detaching
            // their payloads; normal composed scenes already own originals.
            self.sources.clone_from(&self.active);
            self.painted.clone_from(&self.drawn);
        }
        std::mem::take(&mut self.active)
    }

    /// Reconcile original image lifetime, then project opaque paint-order clips.
    /// Hidden persistent sources remain retained; only visibility fragments are
    /// retired. Rectangles partition existing pieces, never duplicate pixels.
    pub(crate) fn reconcile_occluded(
        &mut self,
        contributions: &[ImageContribution],
        occlusions: &[(usize, crate::geometry::Rect)],
    ) -> ImageSceneDelta {
        self.reconcile_occluded_regions(contributions, occlusions, None)
    }

    /// [`Self::reconcile_occluded`] for a frame painted in place whose contributions may not be
    /// its `complete` image set: an incomplete one changes only the images it contributes or
    /// removes, keeping the rest. Either way the frame's occlusions alone decide visibility.
    pub(crate) fn reconcile_painted_over(
        &mut self,
        contributions: &[ImageContribution],
        occlusions: &[(usize, crate::geometry::Rect)],
        complete: bool,
    ) -> ImageSceneDelta {
        self.reconcile_occluded_inner(contributions, occlusions, None, complete)
    }

    /// Retain the already-occluded visibility of sources outside a regional patch.
    pub(crate) fn reconcile_occluded_regions(
        &mut self,
        contributions: &[ImageContribution],
        occlusions: &[(usize, crate::geometry::Rect)],
        regional: Option<(&[crate::geometry::Rect], usize)>,
    ) -> ImageSceneDelta {
        self.reconcile_occluded_inner(contributions, occlusions, regional, true)
    }

    fn reconcile_occluded_inner(
        &mut self,
        contributions: &[ImageContribution],
        occlusions: &[(usize, crate::geometry::Rect)],
        regional: Option<(&[crate::geometry::Rect], usize)>,
        complete: bool,
    ) -> ImageSceneDelta {
        #[cfg(test)]
        RECONCILE_WORK.with(|work| work.set((work.get().0 + 1, work.get().1)));
        let previous = self.snapshot_active();
        let previously_drawn = Arc::clone(&self.drawn);
        let previous_sources = self.visibility_sources.clone();
        let mut retained_pieces: BTreeMap<_, Vec<_>> = BTreeMap::new();
        if regional.is_some() {
            for (key, placement) in &previous {
                let original = previous_sources.get(key).unwrap_or(key);
                retained_pieces
                    .entry(original.clone())
                    .or_default()
                    .push(placement.clip.intersection(placement.destination));
            }
        }
        // A regional frame's contributions begin with those of images it keeps.
        let kept = regional.map_or(0, |(_, kept)| kept.min(contributions.len()));
        self.apply_contributions(contributions, &contributions[kept..], complete);
        let mut painted_at = BTreeMap::new();
        for (index, contribution) in contributions.iter().enumerate() {
            if let ImageContribution::Present(placement) = contribution {
                painted_at.insert(placement.key.clone(), index);
            }
        }
        let mut drawn = Drawn::new(&previously_drawn);
        for key in self.sources_as_drawn(&previously_drawn).iter() {
            let source = &self.sources[key];
            let mut pieces = if let Some((regions, retained_count)) = regional
                && painted_at
                    .get(key)
                    .is_none_or(|index| *index < retained_count)
            {
                let mut pieces = retained_pieces.remove(key).unwrap_or_default();
                for region in regions {
                    pieces = pieces
                        .into_iter()
                        .flat_map(|piece| subtract_rect(piece, *region))
                        .collect();
                }
                pieces
            } else {
                vec![source.clip.intersection(source.destination)]
            };
            for (boundary, area) in occlusions {
                if painted_at.get(key).is_none_or(|index| index < boundary) {
                    pieces = pieces
                        .into_iter()
                        .flat_map(|piece| subtract_rect(piece, *area))
                        .collect();
                }
            }
            pieces.retain(|piece| !piece.is_empty());
            pieces.sort_by_key(|piece| (piece.y, piece.x, piece.height, piece.width));
            if pieces.len() == 1 && pieces[0] == source.clip.intersection(source.destination) {
                self.active.insert(key.clone(), source.clone());
                drawn.push(key);
                continue;
            }
            for clip in pieces {
                let base = format!(
                    "bmux-clip:{}:{}:{},{},{},{}",
                    key.as_str().len(),
                    key.as_str(),
                    clip.x,
                    clip.y,
                    clip.width,
                    clip.height
                );
                let mut fragment_key = key.renamed(base.clone());
                let mut suffix = 0_usize;
                while self.sources.contains_key(&fragment_key)
                    || self.active.contains_key(&fragment_key)
                    || previous.contains_key(&fragment_key)
                        && previous_sources.get(&fragment_key) != Some(key)
                {
                    suffix = suffix.saturating_add(1);
                    fragment_key = key.renamed(format!("{base}:{suffix}"));
                }
                let mut fragment = source.clone();
                fragment.key = fragment_key.clone();
                fragment.clip = clip;
                fragment.lifecycle = ImageLifecycle::Frame;
                self.visibility_sources
                    .insert(fragment_key.clone(), key.clone());
                drawn.push(&fragment_key);
                self.active.insert(fragment_key, fragment);
            }
        }
        self.drawn = drawn.finish();
        self.delta((&previously_drawn, &previous))
    }
}

/// The keys a frame draws, in order: the list of the frame before itself while they are the same.
struct Drawn<'a> {
    before: &'a Arc<[ImageKey]>,
    /// How many of `before` were drawn again.
    same: usize,
    /// The list, once it differs.
    keys: Option<Vec<ImageKey>>,
}

impl<'a> Drawn<'a> {
    const fn new(before: &'a Arc<[ImageKey]>) -> Self {
        Self {
            before,
            same: 0,
            keys: None,
        }
    }

    fn push(&mut self, key: &ImageKey) {
        if self.keys.is_none() && self.before.get(self.same) == Some(key) {
            self.same += 1;
        } else {
            let (before, same) = (self.before, self.same);
            self.keys
                .get_or_insert_with(|| before[..same].to_vec())
                .push(key.clone());
        }
    }

    fn finish(self) -> Arc<[ImageKey]> {
        match self.keys {
            Some(keys) => keys.into(),
            None if self.same == self.before.len() => Arc::clone(self.before),
            None => self.before[..self.same].to_vec().into(),
        }
    }
}

/// The keys `scene` shows that lie elsewhere among those `other` shows too: of any two that
/// changed places, at least one. A scene is its keys as drawn, and its placements.
fn restacked<'a>(
    scene: (&'a [ImageKey], &'a BTreeMap<ImageKey, ImagePlacement>),
    other: (&'a [ImageKey], &'a BTreeMap<ImageKey, ImagePlacement>),
) -> impl Iterator<Item = &'a ImageKey> {
    let common = |keys: &'a [ImageKey], shown: &'a BTreeMap<ImageKey, ImagePlacement>| {
        keys.iter().filter(|key| shown.contains_key(*key))
    };
    common(scene.0, other.1)
        .zip(common(other.0, scene.1))
        .filter(|(here, there)| here != there)
        .map(|(here, _)| here)
}

/// Disjoint rectangular complement shared by staged metadata and image projection.
pub(crate) fn subtract_rect(
    area: crate::geometry::Rect,
    occluded: crate::geometry::Rect,
) -> Vec<crate::geometry::Rect> {
    use crate::geometry::Rect;
    let cut = area.intersection(occluded);
    if cut.is_empty() {
        return (!area.is_empty()).then_some(area).into_iter().collect();
    }
    [
        Rect::new(area.x, area.y, area.width, cut.y.saturating_sub(area.y)),
        Rect::new(
            area.x,
            cut.bottom(),
            area.width,
            area.bottom().saturating_sub(cut.bottom()),
        ),
        Rect::new(area.x, cut.y, cut.x.saturating_sub(area.x), cut.height),
        Rect::new(
            cut.right(),
            cut.y,
            area.right().saturating_sub(cut.right()),
            cut.height,
        ),
    ]
    .into_iter()
    .filter(|piece| !piece.is_empty())
    .collect()
}

#[cfg(test)]
mod tests {
    use super::{ImageScene, ImageSceneDelta};
    use crate::geometry::Rect;
    use crate::image::{ImageContribution, ImageKey, ImageLifecycle, ImagePayload, ImagePlacement};
    use std::collections::BTreeSet;

    fn placement(key: &str, x: u16, lifecycle: ImageLifecycle) -> ImagePlacement {
        ImagePlacement {
            fit: crate::image::ImageFit::Stretch,
            allocation: None,
            key: ImageKey::new(key),
            payload: ImagePayload::Png {
                bytes: vec![1, 2, 3].into(),
                width: 1,
                height: 1,
            },
            destination: Rect::new(x, 0, 1, 1),
            clip: Rect::new(0, 0, 80, 24),
            lifecycle,
            z: 0,
        }
    }

    fn payload_ptr(image: &ImagePlacement) -> *const u8 {
        match &image.payload {
            ImagePayload::Png { bytes, .. } | ImagePayload::Pixels { bytes, .. } => bytes.as_ptr(),
        }
    }

    /// Frames draw the same images in the same order nearly always: they, and copies of the
    /// scene, share the lists that say so.
    #[test]
    fn an_order_that_stays_is_not_written_down_again() {
        let image = |key: &str, z| {
            let mut image = placement(key, 0, ImageLifecycle::Frame);
            image.z = z;
            ImageContribution::Present(image)
        };
        // Painted as they are drawn, and with a layer below that comes last.
        for frame in [
            [image("b", 0), image("a", 0), image("c", 0)],
            [image("b", 0), image("a", 0), image("c", -1)],
        ] {
            let mut scene = ImageScene::default();
            scene.reconcile_occluded(&frame, &[]);
            let first = scene.clone();
            let delta = scene.reconcile_occluded(&frame, &[]);
            assert_eq!(delta, ImageSceneDelta::default());
            assert!(std::sync::Arc::ptr_eq(&scene.drawn, &first.drawn));
            assert!(std::sync::Arc::ptr_eq(&scene.painted, &first.painted));
            // Fewer, or in another order, they are other lists.
            scene.reconcile_occluded(&frame[..2], &[]);
            let keys = |scene: &ImageScene| {
                let keys = scene
                    .placements()
                    .map(|image| image.key.as_str().to_owned());
                keys.collect::<Vec<_>>()
            };
            assert_eq!(keys(&scene), ["b", "a"]);
            scene.reconcile_occluded(&[frame[1].clone(), frame[0].clone()], &[]);
            assert_eq!(keys(&scene), ["a", "b"]);
            assert_eq!(first.placements().len(), 3, "a copy keeps its own");
        }
    }

    #[test]
    fn occluded_previous_snapshot_moves_payload_allocation() {
        let mut scene = ImageScene::default();
        scene.reconcile(&[ImageContribution::Present(placement(
            "warm",
            0,
            ImageLifecycle::Persistent,
        ))]);
        let key = ImageKey::new("warm");
        let original = payload_ptr(&scene.active[&key]);
        let previous = scene.snapshot_active();
        assert_eq!(
            payload_ptr(&previous[&key]),
            original,
            "staged previous snapshot must move, not copy, encoded payload bytes"
        );
    }

    #[test]
    fn occluded_moved_snapshot_preserves_legacy_duplicate_lifetime_and_fragments() {
        let persistent = placement("persistent", 0, ImageLifecycle::Persistent);
        let stale = placement("stale", 4, ImageLifecycle::Frame);
        let mut legacy = ImageScene::default();
        legacy
            .active
            .insert(persistent.key.clone(), persistent.clone());
        legacy.drawn = [persistent.key.clone(), stale.key.clone()].into();
        legacy.active.insert(stale.key.clone(), stale);
        let mut canonical = ImageScene::default();
        canonical.reconcile(&[
            ImageContribution::Present(persistent),
            ImageContribution::Present(placement("stale", 4, ImageLifecycle::Frame)),
        ]);
        let mut replacement = placement("dup", 2, ImageLifecycle::Persistent);
        replacement.destination = Rect::new(2, 0, 4, 1);
        replacement.clip = replacement.destination;
        let contributions = [
            ImageContribution::Present(placement("dup", 1, ImageLifecycle::Frame)),
            ImageContribution::Remove(ImageKey::new("dup")),
            ImageContribution::Present(replacement),
        ];
        let occlusions = [(3, Rect::new(3, 0, 1, 1))];
        let original_legacy = legacy.clone();
        let delta = legacy.reconcile_occluded(&contributions, &occlusions);
        let expected = canonical.reconcile_occluded(&contributions, &occlusions);
        assert_eq!(delta, expected);
        assert_eq!(legacy, canonical);
        assert_eq!(legacy.visibility_sources, canonical.visibility_sources);
        assert_eq!(legacy.sources, canonical.sources);
        assert_eq!(
            original_legacy.active.len(),
            2,
            "staging must leave rollback original untouched"
        );
        assert_eq!(original_legacy.sources.len(), 0);
        assert!(delta.removed.contains(&ImageKey::new("stale")));
        assert!(!legacy.active.contains_key(&ImageKey::new("stale")));
        assert_eq!(
            legacy.sources[&ImageKey::new("dup")].lifecycle,
            ImageLifecycle::Persistent
        );
        let warm = legacy.reconcile_occluded(&contributions, &occlusions);
        assert_eq!(warm, ImageSceneDelta::default());
        assert_eq!(
            legacy.reconcile_occluded(&[], &[]),
            canonical.reconcile_occluded(&[], &[])
        );
        assert_eq!(legacy, canonical);
        assert_eq!(legacy.sources.len(), 2);
    }

    #[test]
    fn occluded_reconcile_builds_only_final_snapshot_and_delta() {
        for bytes in [4, 65_536] {
            let mut image = placement("warm", 0, ImageLifecycle::Persistent);
            image.payload = ImagePayload::Pixels {
                bytes: vec![7; bytes].into(),
                width: 1,
                height: u32::try_from(bytes / 4).unwrap(),
                format: crate::image::ImagePixelFormat::Rgba8,
            };
            let mut scene = ImageScene::default();
            scene.reconcile(&[ImageContribution::Present(image.clone())]);
            super::RECONCILE_WORK.with(|work| work.set((0, 0)));
            let delta = scene.reconcile_occluded(&[ImageContribution::Present(image.clone())], &[]);
            assert_eq!(delta, ImageSceneDelta::default());
            assert_eq!(scene.placements().next(), Some(&image));
            assert_eq!(super::RECONCILE_WORK.with(std::cell::Cell::get), (1, 1));
        }
    }

    #[test]
    fn contribution_application_preserves_public_and_occluded_semantics() {
        let persistent = placement("persistent", 0, ImageLifecycle::Persistent);
        let frame = placement("frame", 1, ImageLifecycle::Frame);
        let last = placement("frame", 2, ImageLifecycle::Frame);
        // Model deserialization: only active placements, no composer-local maps.
        let legacy = ImageScene {
            drawn: [persistent.key.clone(), frame.key.clone()].into(),
            active: [
                (persistent.key.clone(), persistent.clone()),
                (frame.key.clone(), frame.clone()),
            ]
            .into_iter()
            .collect(),
            ..ImageScene::default()
        };
        for contributions in [
            vec![],
            vec![
                ImageContribution::Present(frame.clone()),
                ImageContribution::Present(last.clone()),
            ],
            vec![
                ImageContribution::Present(last.clone()),
                ImageContribution::Remove(frame.key.clone()),
            ],
            vec![
                ImageContribution::Remove(frame.key.clone()),
                ImageContribution::Present(last.clone()),
            ],
            vec![ImageContribution::Remove(persistent.key.clone())],
        ] {
            let mut public = legacy.clone();
            let mut occluded = legacy.clone();
            let expected = public.reconcile(&contributions);
            assert_eq!(occluded.reconcile_occluded(&contributions, &[]), expected);
            assert_eq!(occluded, public);
            assert_eq!(occluded.sources, public.sources);
            assert_eq!(occluded.visibility_sources, public.visibility_sources);
        }
        let mut scene = legacy;
        let delta = scene.reconcile_occluded(
            &[
                ImageContribution::Present(frame),
                ImageContribution::Present(last.clone()),
            ],
            &[(2, Rect::new(0, 0, 1, 1))],
        );
        assert_eq!(delta.removed, vec![persistent.key.clone()]);
        assert_eq!(delta.upserted, vec![last.clone()]);
        assert_eq!(scene.placements().cloned().collect::<Vec<_>>(), vec![last]);
        assert!(scene.sources.contains_key(&persistent.key));
        scene.reconcile_occluded(&[], &[]);
        assert_eq!(scene.placements().next(), Some(&persistent));
    }

    #[test]
    fn visible_projection_equality_does_not_transfer_hidden_source_ownership() {
        let mut composer = ImageScene::default();
        let mut source = placement("original", 0, ImageLifecycle::Persistent);
        source.destination = Rect::new(0, 0, 8, 4);
        source.clip = source.destination;
        composer.reconcile_occluded(
            &[ImageContribution::Present(source.clone())],
            &[(1, Rect::new(3, 1, 2, 2))],
        );
        let audience = ImageScene {
            active: composer.active.clone(),
            drawn: composer.drawn.clone(),
            ..ImageScene::default()
        };
        assert_eq!(composer, audience);
        assert_eq!(composer.source_placements().len(), 1);
        assert_eq!(audience.source_placements().len(), 0);
        assert!(
            composer
                .placements()
                .all(|image| composer.source_key(&image.key) == Some(&source.key))
        );
        assert!(
            audience
                .placements()
                .all(|image| audience.source_key(&image.key).is_none())
        );
        let mut retained = composer.clone();
        retained.reconcile_occluded(&[], &[]);
        assert_eq!(retained.get(&source.key), Some(&source));
        assert_ne!(retained, audience);
        composer.reconcile_occluded(&[], &[(0, source.destination)]);
        assert_eq!(composer, ImageScene::default());
        assert_eq!(composer.source_placements().next(), Some(&source));
    }

    #[test]
    fn persistent_sources_hide_reveal_move_and_remove_without_lifetime_loss() {
        let mut scene = ImageScene::default();
        let mut source = placement("persistent", 0, ImageLifecycle::Persistent);
        source.destination = Rect::new(0, 0, 8, 4);
        source.clip = source.destination;
        scene.reconcile_occluded(&[ImageContribution::Present(source.clone())], &[]);
        let hidden = scene.reconcile_occluded(&[], &[(0, source.destination)]);
        assert_eq!(hidden.removed, [source.key.clone()]);
        assert_eq!(scene.placements().len(), 0);
        assert_eq!(scene.source_placements().next(), Some(&source));
        let revealed = scene.reconcile_occluded(&[], &[]);
        assert_eq!(revealed.upserted, [source.clone()]);
        let cut = Rect::new(3, 1, 2, 2);
        let delta = scene.reconcile_occluded(&[], &[(0, cut)]);
        assert_eq!(delta.upserted.len(), 4);
        let mut keys = scene
            .placements()
            .map(|image| image.key.clone())
            .collect::<Vec<_>>();
        keys.sort();
        for image in scene.placements() {
            assert_eq!(scene.source_key(&image.key), Some(&source.key));
            assert_eq!(image.payload, source.payload);
            assert_eq!(image.destination, source.destination);
            assert!(image.clip.intersection(cut).is_empty());
        }
        assert_eq!(
            scene.reconcile_occluded(&[], &[(0, cut)]),
            ImageSceneDelta::default()
        );
        source.destination = Rect::new(0, 0, 2, 2);
        source.clip = source.destination;
        let moved = scene.reconcile_occluded(&[ImageContribution::Present(source.clone())], &[]);
        assert_eq!(moved.removed, keys);
        assert_eq!(moved.upserted, [source.clone()]);
        scene.reconcile_occluded(&[ImageContribution::Remove(source.key)], &[]);
        assert_eq!(scene.source_placements().len(), 0);
        assert_eq!(scene.placements().len(), 0);
    }

    #[test]
    fn nested_occlusions_partition_cells_and_respect_foreground_paint_order() {
        let mut scene = ImageScene::default();
        let mut background = placement("background", 0, ImageLifecycle::Frame);
        background.destination = Rect::new(0, 0, 12, 8);
        background.clip = background.destination;
        let mut foreground = background.clone();
        foreground.key = ImageKey::new("foreground");
        foreground.destination = Rect::new(4, 2, 4, 4);
        foreground.clip = foreground.destination;
        let cuts = [(1, Rect::new(2, 1, 8, 6)), (2, Rect::new(5, 3, 2, 2))];
        scene.reconcile_occluded(
            &[
                ImageContribution::Present(background),
                ImageContribution::Present(foreground),
            ],
            &cuts,
        );
        let mut covered = BTreeSet::new();
        for image in scene.placements() {
            for y in image.clip.y..image.clip.bottom() {
                for x in image.clip.x..image.clip.right() {
                    assert!(covered.insert((x, y)), "overlapping visible fragments");
                }
            }
        }
        assert!(scene.placements().len() <= 8);
        assert!(!covered.contains(&(5, 3)));
        assert!(covered.contains(&(4, 2)));
        assert_eq!(scene.source_placements().len(), 2);
    }

    #[test]
    fn adds_updates_and_removes_frame_scoped_images() {
        let mut scene = ImageScene::default();
        let initial = placement("diagram", 1, ImageLifecycle::Frame);
        let delta = scene.reconcile(&[ImageContribution::Present(initial.clone())]);
        assert_eq!(delta.upserted, [initial]);
        assert_eq!(delta.removed, [] as [crate::image::ImageKey; 0]);

        let updated = placement("diagram", 2, ImageLifecycle::Frame);
        let delta = scene.reconcile(&[ImageContribution::Present(updated.clone())]);
        assert_eq!(delta.upserted, [updated]);
        assert_eq!(delta.removed, [] as [crate::image::ImageKey; 0]);

        let delta = scene.reconcile(&[]);
        assert_eq!(delta.upserted, [] as [crate::image::ImagePlacement; 0]);
        assert_eq!(delta.removed, [ImageKey::new("diagram")]);
        assert_eq!(scene.placements().len(), 0);
    }

    #[test]
    fn persistent_images_survive_omission_until_explicitly_removed() {
        let mut scene = ImageScene::default();
        scene.reconcile(&[ImageContribution::Present(placement(
            "badge",
            1,
            ImageLifecycle::Persistent,
        ))]);

        let unchanged = scene.reconcile(&[]);
        assert_eq!(scene.placements().len(), 1);
        assert_eq!(unchanged, ImageSceneDelta::default());

        let removed = scene.reconcile(&[ImageContribution::Remove(ImageKey::new("badge"))]);
        assert_eq!(removed.removed, [ImageKey::new("badge")]);
        assert_eq!(scene.placements().len(), 0);
    }

    #[test]
    fn last_contribution_for_a_key_wins() {
        let mut scene = ImageScene::default();
        let first = placement("image", 1, ImageLifecycle::Frame);
        let last = placement("image", 5, ImageLifecycle::Frame);

        scene.reconcile(&[
            ImageContribution::Present(first),
            ImageContribution::Remove(ImageKey::new("image")),
            ImageContribution::Present(last.clone()),
        ]);

        assert_eq!(scene.get(&ImageKey::new("image")), Some(&last));
    }

    #[test]
    fn retained_contributions_outside_damage_use_destination_not_shared_clip() {
        let mut scene = ImageScene::default();
        let left = placement("left", 1, ImageLifecycle::Frame);
        let right = placement("right", 5, ImageLifecycle::Frame);
        scene.reconcile(&[
            ImageContribution::Present(left),
            ImageContribution::Present(right),
        ]);

        let retained = scene.contributions_outside(&[Rect::new(0, 0, 3, 3)]);

        assert_eq!(retained.len(), 1);
        assert!(matches!(
            &retained[0],
            ImageContribution::Present(placement) if placement.key.as_str() == "right"
        ));
    }

    /// The keys of `scene` as they are drawn, lowest first, and the clips of pieces.
    fn drawn(scene: &ImageScene) -> Vec<(String, Rect)> {
        scene
            .placements()
            .map(|image| {
                let source = scene.source_key(&image.key).unwrap_or(&image.key);
                (source.as_str().to_owned(), image.clip)
            })
            .collect()
    }

    fn names(scene: &ImageScene) -> Vec<String> {
        let mut names: Vec<_> = drawn(scene).into_iter().map(|(name, _)| name).collect();
        names.dedup();
        names
    }

    fn wide(key: &str) -> ImagePlacement {
        ImagePlacement {
            destination: Rect::new(0, 0, 8, 8),
            ..placement(key, 0, ImageLifecycle::Frame)
        }
    }

    fn present(images: &[ImagePlacement]) -> Vec<ImageContribution> {
        images
            .iter()
            .cloned()
            .map(ImageContribution::Present)
            .collect()
    }

    #[test]
    fn images_are_drawn_as_they_were_painted_whatever_their_keys() {
        let mut scene = ImageScene::default();
        let keys: Vec<_> = (1..=11).map(|index| format!("image {index}")).collect();
        let images: Vec<_> = keys.iter().map(|key| wide(key)).collect();
        scene.reconcile_occluded(&present(&images), &[]);
        assert_eq!(names(&scene), keys);
    }

    #[test]
    fn a_partly_covered_image_keeps_its_place() {
        let mut scene = ImageScene::default();
        let images = present(&[wide("b"), wide("a"), wide("c")]);
        // Something opaque painted between the first two, then nothing again.
        for occlusions in [vec![], vec![(2, Rect::new(3, 3, 2, 2))], vec![]] {
            scene.reconcile_occluded(&images, &occlusions);
            assert_eq!(names(&scene), ["b", "a", "c"], "{occlusions:?}");
        }
    }

    #[test]
    fn a_change_of_order_alone_is_a_change() {
        let mut scene = ImageScene::default();
        let far = placement("far", 40, ImageLifecycle::Frame);
        scene.reconcile_occluded(&present(&[far.clone(), wide("a"), wide("b")]), &[]);
        let before = scene.clone();
        let same = scene.reconcile_occluded(&present(&[far.clone(), wide("a"), wide("b")]), &[]);
        assert_eq!(same, ImageSceneDelta::default());
        let delta = scene.reconcile_occluded(&present(&[far, wide("b"), wide("a")]), &[]);
        assert_ne!(scene, before);
        let changed: Vec<_> = delta.upserted.iter().map(|it| it.key.as_str()).collect();
        assert_eq!(changed, ["a", "b"]);
        assert_eq!(delta.removed, Vec::<ImageKey>::new());
    }

    #[test]
    fn layers_come_before_paint_order() {
        let mut scene = ImageScene::default();
        let at = |key, z| ImagePlacement { z, ..wide(key) };
        scene.reconcile(&present(&[
            at("over", 2),
            at("first", 0),
            at("under", -1),
            at("last", 0),
        ]));
        assert_eq!(names(&scene), ["under", "first", "last", "over"]);
    }

    /// Part of a frame painted again: what it paints keeps its place below what it does not.
    #[test]
    fn a_partial_repaint_does_not_raise_an_image() {
        let mut scene = ImageScene::default();
        scene.reconcile_occluded(&present(&[wide("low"), wide("high")]), &[]);
        scene.reconcile_painted_over(&present(&[wide("low")]), &[], false);
        assert_eq!(names(&scene), ["low", "high"], "painted over");
        // The regional form gives what it keeps first.
        let kept = [wide("high"), wide("low")];
        let region = [Rect::new(20, 20, 1, 1)];
        scene.reconcile_occluded_regions(&present(&kept), &[], Some((&region, 1)));
        assert_eq!(names(&scene), ["low", "high"], "regional");
        // A new one goes on top, or between those it was painted between.
        scene.reconcile_painted_over(&present(&[wide("new")]), &[], false);
        assert_eq!(names(&scene), ["low", "high", "new"]);
        scene.reconcile_painted_over(
            &present(&[wide("low"), wide("mid"), wide("high")]),
            &[],
            false,
        );
        assert_eq!(names(&scene), ["low", "mid", "high", "new"]);
    }

    #[cfg(feature = "serde")]
    #[test]
    fn a_serialized_scene_keeps_its_order_and_its_format() {
        /// The scene as older versions read and write it.
        #[derive(serde::Serialize, serde::Deserialize)]
        struct Older {
            active: std::collections::BTreeMap<ImageKey, ImagePlacement>,
        }

        let mut scene = ImageScene::default();
        scene.reconcile(&present(&[wide("b"), wide("a")]));
        let text = serde_json::to_string(&scene).unwrap();
        let read: ImageScene = serde_json::from_str(&text).unwrap();
        assert_eq!(names(&read), ["b", "a"]);
        assert_eq!(read, scene);
        let older: Older = serde_json::from_str(&text).unwrap();
        assert_eq!(older.active.len(), 2);
        let read: ImageScene =
            serde_json::from_str(&serde_json::to_string(&older).unwrap()).unwrap();
        assert_eq!(names(&read), ["a", "b"], "by key, as it was sent");
    }
}
