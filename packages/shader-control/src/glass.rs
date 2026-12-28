//! What is under the pointer when shaders bend the picture.

use bmux_render_shaders::BoundWarp;

/// The warps of one target, in the order its shaders are drawn.
#[derive(Debug, Clone, PartialEq)]
pub struct Pane {
    /// Left, top, width and height in pixels of the window.
    pub area: [f32; 4],
    pub warps: Vec<BoundWarp>,
}

impl Pane {
    fn inside(&self, [x, y]: [f32; 2]) -> bool {
        let [left, top, width, height] = self.area;
        x >= left && y >= top && x < left + width && y < top + height
    }

    /// `map` over a point as 0 to 1 across the area.
    fn relative(&self, point: [f32; 2], map: impl Fn([f32; 2]) -> [f32; 2]) -> [f32; 2] {
        let [left, top, width, height] = self.area;
        let [x, y] = map([(point[0] - left) / width, (point[1] - top) / height]);
        [x.mul_add(width, left), y.mul_add(height, top)]
    }

    /// The last shader is nearest to the eye.
    fn content_at(&self, point: [f32; 2]) -> [f32; 2] {
        self.relative(point, |point| {
            self.warps
                .iter()
                .rev()
                .fold(point, |point, warp| warp.content_at(point))
        })
    }

    fn shown_at(&self, point: [f32; 2]) -> [f32; 2] {
        self.relative(point, |point| {
            self.warps
                .iter()
                .fold(point, |point, warp| warp.shown_at(point))
        })
    }

    fn is_flat(&self) -> bool {
        let [.., width, height] = self.area;
        !(width > 0.0 && height > 0.0) || self.warps.iter().all(BoundWarp::is_identity)
    }
}

/// Between the eye and the content: every warp of a frame.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Glass {
    window: Option<Pane>,
    /// From the bottom up.
    panes: Vec<Pane>,
}

/// Points looked at along an edge. A bent one bulges most in the middle or where it crosses the
/// window's middle.
const STEPS: u8 = 8;

impl Glass {
    /// Targets that bend nothing are left out.
    #[must_use]
    pub fn new(window: Option<Pane>, panes: impl IntoIterator<Item = Pane>) -> Self {
        Self {
            window: window.filter(|pane| !pane.is_flat()),
            panes: panes.into_iter().filter(|pane| !pane.is_flat()).collect(),
        }
    }

    #[must_use]
    pub const fn is_flat(&self) -> bool {
        self.window.is_none() && self.panes.is_empty()
    }

    /// The content shown at `point` of the window. Past the window's edge, there is none.
    #[must_use]
    pub fn content_at(&self, point: [f32; 2]) -> [f32; 2] {
        let point = self
            .window
            .as_ref()
            .map_or(point, |window| window.content_at(point));
        let Some(pane) = self.panes.iter().rev().find(|pane| pane.inside(point)) else {
            return point;
        };
        // Beside the content there is only this pane's bezel, never another pane.
        let [left, top, width, height] = pane.area;
        let [x, y] = pane.content_at(point);
        [
            x.clamp(left, (left + width).next_down()),
            y.clamp(top, (top + height).next_down()),
        ]
    }

    /// Where `content` is shown.
    #[must_use]
    pub fn shown_at(&self, content: [f32; 2]) -> [f32; 2] {
        let point = self
            .panes
            .iter()
            .rev()
            .find(|pane| pane.inside(content))
            .map_or(content, |pane| pane.shown_at(content));
        self.window
            .as_ref()
            .map_or(point, |window| window.shown_at(point))
    }

    /// The smallest upright rectangle around what is shown of `[x, y, width, height]`.
    #[must_use]
    pub fn shown_bounds(&self, [x, y, width, height]: [f32; 4]) -> [f32; 4] {
        if self.is_flat() {
            return [x, y, width, height];
        }
        let mut bounds = [f32::MAX, f32::MAX, f32::MIN, f32::MIN];
        for step in 0..=STEPS {
            let along = f32::from(step) / f32::from(STEPS);
            // Just inside, so that a pane's far edge still belongs to it.
            let (right, bottom) = ((x + width).next_down(), (y + height).next_down());
            let (across, down) = (
                along.mul_add(width, x).min(right),
                along.mul_add(height, y).min(bottom),
            );
            for point in [[across, y], [across, bottom], [x, down], [right, down]] {
                let [x, y] = self.shown_at(point);
                bounds = [
                    bounds[0].min(x),
                    bounds[1].min(y),
                    bounds[2].max(x),
                    bounds[3].max(y),
                ];
            }
        }
        [
            bounds[0],
            bounds[1],
            bounds[2] - bounds[0],
            bounds[3] - bounds[1],
        ]
    }
}

#[cfg(test)]
mod tests {
    use bmux_render_shaders::{FrameUniforms, ParameterValues, Warp, WarpKind, WarpScalar};

    use super::*;

    fn barrel(amount: f32) -> BoundWarp {
        Warp(vec![WarpKind::Barrel {
            amount: WarpScalar::Fixed(amount),
        }])
        .bind(&[], &ParameterValues::default(), &FrameUniforms::default())
    }

    fn pane(area: [f32; 4], warps: Vec<BoundWarp>) -> Pane {
        Pane { area, warps }
    }

    #[test]
    fn what_is_shown_somewhere_is_found_there() {
        let glass = Glass::new(
            Some(pane(
                [0.0, 0.0, 800.0, 600.0],
                vec![barrel(0.1), barrel(0.05)],
            )),
            [pane([400.0, 0.0, 400.0, 600.0], vec![barrel(0.2)])],
        );
        for x in [5.0, 130.0, 399.0, 410.0, 600.0, 790.0] {
            for y in [5.0, 300.0, 590.0] {
                let [there_x, there_y] = glass.content_at(glass.shown_at([x, y]));
                assert!(
                    (there_x - x).abs() < 0.1 && (there_y - y).abs() < 0.1,
                    "{x} {y}: {there_x} {there_y}"
                );
            }
        }
        // The window's corner shows no content.
        let [x, y] = glass.content_at([1.0, 1.0]);
        assert!(x < 0.0 && y < 0.0);
    }

    #[test]
    fn a_panes_bezel_is_not_its_neighbour() {
        let glass = Glass::new(None, [pane([400.0, 0.0, 400.0, 600.0], vec![barrel(0.3)])]);
        assert_eq!(glass.content_at([401.0, 1.0]), [400.0, 0.0]);
        assert_eq!(glass.content_at([399.0, 1.0]), [399.0, 1.0]);
    }

    #[test]
    fn flat_shaders_leave_no_glass() {
        let glass = Glass::new(Some(pane([0.0, 0.0, 8.0, 8.0], vec![barrel(0.0)])), []);
        assert!(glass.is_flat());
        assert_eq!(
            glass.shown_bounds([1.0, 2.0, 3.0, 4.0]),
            [1.0, 2.0, 3.0, 4.0]
        );
        let bent = Glass::new(Some(pane([0.0, 0.0, 800.0, 600.0], vec![barrel(0.2)])), []);
        // A row along the top reaches down to where its ends are shown.
        let [_, y, _, height] = bent.shown_bounds([0.0, 0.0, 800.0, 20.0]);
        assert!(y >= 0.0 && height > 20.0, "{y} {height}");
    }
}
