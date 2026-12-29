//! Which pixels changed.

/// Pixels `x..x + width`, `y..y + height`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Rect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

impl Rect {
    #[must_use]
    pub const fn new(x: u32, y: u32, width: u32, height: u32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    #[must_use]
    pub const fn of_size([width, height]: [u32; 2]) -> Self {
        Self::new(0, 0, width, height)
    }

    #[must_use]
    pub const fn size(self) -> [u32; 2] {
        [self.width, self.height]
    }

    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.width == 0 || self.height == 0
    }

    const fn right(self) -> u32 {
        self.x.saturating_add(self.width)
    }

    const fn bottom(self) -> u32 {
        self.y.saturating_add(self.height)
    }

    /// The part inside `other`, possibly empty.
    #[must_use]
    pub fn within(self, other: Self) -> Self {
        let (x, y) = (self.x.max(other.x), self.y.max(other.y));
        Self {
            x,
            y,
            width: self.right().min(other.right()).saturating_sub(x),
            height: self.bottom().min(other.bottom()).saturating_sub(y),
        }
    }

    fn around(self, other: Self) -> Self {
        let (x, y) = (self.x.min(other.x), self.y.min(other.y));
        Self {
            x,
            y,
            width: self.right().max(other.right()) - x,
            height: self.bottom().max(other.bottom()) - y,
        }
    }

    const fn contains(self, other: Self) -> bool {
        self.x <= other.x
            && self.y <= other.y
            && self.right() >= other.right()
            && self.bottom() >= other.bottom()
    }

    /// Seen from `origin`, which lies at or before its corner.
    #[must_use]
    pub const fn from(self, origin: [u32; 2]) -> Self {
        Self {
            x: self.x.saturating_sub(origin[0]),
            y: self.y.saturating_sub(origin[1]),
            ..self
        }
    }

    const fn widened(self, by: u32) -> Self {
        let (x, y) = (self.x.saturating_sub(by), self.y.saturating_sub(by));
        Self {
            x,
            y,
            width: self.right().saturating_add(by) - x,
            height: self.bottom().saturating_add(by) - y,
        }
    }

    /// The texels of a `to` sized texture that this part of a `from` sized one touches, with
    /// one more on each side for filtering.
    fn scaled(self, from: [u32; 2], to: [u32; 2]) -> Self {
        if from == to {
            return self;
        }
        let axis = |start: u32, end: u32, from: u32, to: u32| {
            let (from, to) = (u64::from(from.max(1)), u64::from(to));
            let start = (u64::from(start) * to / from).saturating_sub(1);
            let end = (u64::from(end) * to)
                .div_ceil(from)
                .saturating_add(1)
                .min(to);
            let small = |value: u64| u32::try_from(value).unwrap_or(u32::MAX);
            (small(start), small(end.saturating_sub(start)))
        };
        let (x, width) = axis(self.x, self.right(), from[0], to[0]);
        let (y, height) = axis(self.y, self.bottom(), from[1], to[1]);
        Self::new(x, y, width, height)
    }
}

/// More rectangles than this are drawn as the one around them all.
const MAX_RECTS: usize = 8;

/// A few rectangles, none empty, none inside another.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Region(Vec<Rect>);

impl Region {
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    #[must_use]
    pub fn rects(&self) -> &[Rect] {
        &self.0
    }

    pub fn add(&mut self, rect: Rect) {
        if rect.is_empty() || self.0.iter().any(|one| one.contains(rect)) {
            return;
        }
        self.0.retain(|one| !rect.contains(*one));
        if self.0.len() < MAX_RECTS {
            self.0.push(rect);
        } else {
            let around = self.0.iter().fold(rect, |all, one| all.around(*one));
            self.0.clear();
            self.0.push(around);
        }
    }

    pub fn extend(&mut self, other: &Self) {
        for rect in &other.0 {
            self.add(*rect);
        }
    }

    /// The part inside `rect`, seen from its corner.
    #[must_use]
    pub fn of(&self, rect: Rect) -> Self {
        self.0
            .iter()
            .map(|one| one.within(rect).from([rect.x, rect.y]))
            .collect()
    }

    /// Everything within `by` pixels of it that lies in a texture of `size`.
    #[must_use]
    pub fn widened(&self, by: u32, size: [u32; 2]) -> Self {
        self.0
            .iter()
            .map(|one| one.widened(by).within(Rect::of_size(size)))
            .collect()
    }

    /// The same part of a texture of another size.
    #[must_use]
    pub fn scaled(&self, from: [u32; 2], to: [u32; 2]) -> Self {
        self.0.iter().map(|one| one.scaled(from, to)).collect()
    }

    #[must_use]
    pub fn covers(&self, size: [u32; 2]) -> bool {
        self.0.iter().any(|one| one.contains(Rect::of_size(size)))
    }
}

impl FromIterator<Rect> for Region {
    fn from_iter<I: IntoIterator<Item = Rect>>(rects: I) -> Self {
        let mut region = Self::default();
        for rect in rects {
            region.add(rect);
        }
        region
    }
}

impl From<Rect> for Region {
    fn from(rect: Rect) -> Self {
        Self::from_iter([rect])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rectangles_inside_others_and_empty_ones_are_left_out() {
        let mut region = Region::from(Rect::new(2, 2, 2, 2));
        region.add(Rect::new(5, 5, 0, 9));
        region.add(Rect::new(0, 0, 10, 10));
        region.add(Rect::new(3, 3, 1, 1));
        assert_eq!(region.rects(), [Rect::new(0, 0, 10, 10)]);
        assert!(region.covers([10, 10]) && !region.covers([11, 10]));
    }

    #[test]
    fn many_rectangles_become_one() {
        let region: Region = (0..20).map(|at| Rect::new(at * 10, 5, 2, 3)).collect();
        assert!(region.rects().len() <= MAX_RECTS);
        for at in 0..20 {
            let rect = Rect::new(at * 10, 5, 2, 3);
            assert!(region.rects().iter().any(|one| one.contains(rect)), "{at}");
        }
    }

    #[test]
    fn parts_are_seen_from_the_target_and_stay_in_it() {
        let region = Region::from(Rect::new(8, 8, 10, 4));
        let pane = Rect::new(10, 0, 6, 20);
        assert_eq!(region.of(pane).rects(), [Rect::new(0, 8, 6, 4)]);
        assert_eq!(
            region.of(pane).widened(3, pane.size()).rects(),
            [Rect::new(0, 5, 6, 10)]
        );
        assert!(region.of(Rect::new(0, 0, 8, 8)).is_empty());
    }

    #[test]
    fn scaling_covers_every_texel_it_can_touch() {
        let region = Region::from(Rect::new(10, 20, 5, 1));
        assert_eq!(
            region.scaled([100, 100], [50, 25]).rects(),
            [Rect::new(4, 4, 5, 3)]
        );
        assert_eq!(region.scaled([100, 100], [100, 100]), region);
        let all = Region::from(Rect::of_size([100, 100]));
        assert!(all.scaled([100, 100], [33, 7]).covers([33, 7]));
    }
}
