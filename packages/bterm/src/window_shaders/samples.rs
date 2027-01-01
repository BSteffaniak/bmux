//! Looks drawn over single pictures of the window: the cards of a panel that offers them.
//!
//! They stand still, so a panel full of them is drawn once and costs nothing until its cards
//! change.

use std::collections::BTreeMap;
use std::sync::Arc;

use bmux_render_shaders::{FrameUniforms, ParameterValues, ShaderPackage, TargetKind};
use bmux_shader_control::{Library, ShaderConfiguration};
use bmux_shader_graph::{Build, Compiler, Program, Rect as Pixels, Target};
use bmux_shaders_plugin_api::shaders_samples_v1::{Cell, Sample};
use bmux_tui::geometry::Rect;
use bmux_tui::native_picture::NativePicture;
use bterm_native_renderer::{ShaderChain, ShaderEffect};

use super::{pixels, whole};

/// The time they are all seen at: long after the window opened.
const NOW: f32 = 100.0;
/// What only shows for a moment after something happened is caught in the middle of it.
const JUST_NOW: f32 = NOW - 0.05;
/// The number of each: none that the window's own shaders have.
const SAMPLE: u64 = u64::MAX;
/// How far the cursor came from, in cells.
const JUMP: [f32; 2] = [14.0, 5.0];

/// A look that can be drawn.
struct Ready {
    program: Arc<Program>,
    values: Arc<ParameterValues>,
    cursor: Option<Cell>,
}

#[derive(Default)]
pub struct Samples {
    asked: Vec<Sample>,
    /// By the picture they are for.
    ready: BTreeMap<String, Ready>,
    /// The configuration, or a GPU that failed over them, keeps them from being drawn.
    off: bool,
    failed: bool,
    /// Draw only what a processor draws in time.
    simple: bool,
    /// The last frame had some.
    drawn: bool,
}

impl Samples {
    pub fn ask(&mut self, samples: Vec<Sample>) {
        self.asked = samples;
    }

    /// Whether there is nothing to draw, whatever is asked for.
    pub const fn is_empty(&self) -> bool {
        self.asked.is_empty() || self.off || self.failed
    }

    /// Shaders off in `configuration` are off here too: that is the way out of any trouble with
    /// them. `simple` leaves out those that ask too much of a processor.
    pub const fn allow(&mut self, configuration: &ShaderConfiguration, simple: bool) {
        self.off = !configuration.enabled;
        self.simple = simple;
    }

    pub const fn are_drawn(&self) -> bool {
        self.drawn
    }

    /// The GPU failed. Returns whether they may be the reason; they are not drawn again then.
    pub const fn lost(&mut self) -> bool {
        self.failed |= self.drawn;
        std::mem::replace(&mut self.drawn, false)
    }

    /// The shaders to build for them, as far as they are read.
    pub fn packages(&self, library: &Library) -> Vec<Arc<ShaderPackage>> {
        if self.is_empty() {
            return Vec::new();
        }
        self.asked
            .iter()
            .filter_map(|sample| library.get(&sample.shader).package)
            .filter(|package| !self.simple || package.passes.len() == 1)
            .collect()
    }

    /// Takes what is read and built by now. One that is not, or cannot be, leaves its picture as
    /// it is.
    pub fn prepare(&mut self, library: Option<&Library>, compiler: Option<&Compiler>) {
        self.ready.clear();
        let Some((library, compiler)) = library.zip(compiler) else {
            return;
        };
        if self.is_empty() {
            return;
        }
        for sample in &self.asked {
            let Some(package) = library.get(&sample.shader).package else {
                continue;
            };
            if self.simple && package.passes.len() > 1 {
                continue;
            }
            if let Build::Ready(program) = compiler.program(&package) {
                let (values, _) = package.values(sample.preset.as_deref(), &BTreeMap::new(), false);
                let ready = Ready {
                    program,
                    values: Arc::new(values),
                    cursor: sample.cursor.clone(),
                };
                self.ready.insert(sample.picture.clone(), ready);
            }
        }
    }

    /// The chains over those of `pictures` that have a look. `common` is what is the same all
    /// over the window; `cell` the size of its cells in pixels.
    pub fn chains(
        &mut self,
        pictures: &[NativePicture],
        common: &FrameUniforms,
        cell: [f32; 2],
    ) -> Vec<ShaderChain> {
        self.drawn = false;
        if self.ready.is_empty() {
            return Vec::new();
        }
        let chain = |picture: &NativePicture| {
            let name = picture.picture().identity()?.id.as_str();
            let ready = self.ready.get(name)?;
            let visible = shown(picture);
            if visible.is_empty() {
                return None;
            }
            let area = pixels(picture.visible(), cell);
            let content = picture.picture().bounds();
            Some(ShaderChain {
                target: Target {
                    pane: Some(number(name)),
                    area: whole(area),
                    visible: visible
                        .into_iter()
                        .map(|cells| whole(pixels(cells, cell)))
                        .collect::<Vec<Pixels>>(),
                },
                effects: vec![ShaderEffect {
                    id: SAMPLE,
                    program: Arc::clone(&ready.program),
                    values: Arc::clone(&ready.values),
                    uniforms: uniforms(common, area, content, ready),
                    // Small, and drawn once.
                    lighter: false,
                }],
            })
        };
        let chains: Vec<_> = pictures.iter().filter_map(chain).collect();
        self.drawn = !chains.is_empty();
        chains
    }
}

/// What the graph calls the target that shows the picture `name`: panes count from 1, and these
/// never meet them.
fn number(name: &str) -> u64 {
    let start = name.get(..16).unwrap_or(name);
    u64::from_str_radix(start, 16).unwrap_or_default() | 1 << 63
}

/// The cells `picture` shows at, in as few rectangles as its rows need.
fn shown(picture: &NativePicture) -> Vec<Rect> {
    let visible = picture.visible();
    if picture.hidden().is_empty() {
        return vec![visible];
    }
    let mut parts: Vec<Rect> = Vec::new();
    for y in visible.y..visible.bottom() {
        let mut x = visible.x;
        let mut runs = Vec::new();
        // Sorted by column within a row.
        for run in picture.hidden().iter().filter(|run| run.y == y) {
            if run.x > x {
                runs.push(Rect::new(x, y, run.x - x, 1));
            }
            x = x.max(run.right());
        }
        if x < visible.right() {
            runs.push(Rect::new(x, y, visible.right() - x, 1));
        }
        for run in runs {
            let above = parts
                .iter_mut()
                .find(|part| part.bottom() == y && (part.x, part.width) == (run.x, run.width));
            match above {
                Some(part) => part.height += 1,
                None => parts.push(run),
            }
        }
    }
    parts
}

/// A small window as large as `area`, with `content` cells.
fn uniforms(common: &FrameUniforms, area: [f32; 4], content: Rect, ready: &Ready) -> FrameUniforms {
    let grid = [f32::from(content.width), f32::from(content.height)];
    let cell = [area[2] / grid[0], area[3] / grid[1]];
    // One that is only for panes makes something of those without focus.
    let targets = &ready.program.package().manifest.targets;
    let focused = targets.contains(&TargetKind::Window);
    let mut uniforms = FrameUniforms {
        time: NOW,
        focus: i32::from(focused),
        window_focus: 1,
        focus_time: 0.0,
        unfocus_time: if focused { FrameUniforms::NEVER } else { 1.0 },
        bell_time: JUST_NOW,
        target_size: [area[2], area[3]],
        target_origin: [area[0], area[1]],
        cell_size: cell,
        grid_size: grid,
        // Lines and soft edges get as much smaller as the text.
        scale_factor: common.scale_factor * cell[0] / common.cell_size[0].max(1.0),
        ..common.clone()
    };
    if let Some(cursor) = &ready.cursor {
        // The bottom edge, as for the window's own.
        let place = |x: f32, y: f32| [x * cell[0], (y + 1.0) * cell[1], cell[0], cell[1]];
        let (x, y) = (f32::from(cursor.x), f32::from(cursor.y));
        uniforms.cursor = place(x, y);
        uniforms.previous_cursor = place(x + JUMP[0], (y - JUMP[1]).max(0.0));
        uniforms.cursor_visible = 1;
        uniforms.cursor_change_time = JUST_NOW;
    }
    uniforms
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failure_while_they_are_drawn_ends_them() {
        let mut samples = Samples::default();
        samples.ask(vec![Sample {
            picture: "00ff".to_owned(),
            shader: "crt".to_owned(),
            preset: None,
            cursor: None,
        }]);
        assert!(!samples.lost() && !samples.is_empty());
        samples.drawn = true;
        assert!(samples.lost(), "they may be the reason");
        assert!(samples.is_empty() && !samples.are_drawn());
        assert!(!samples.lost(), "the next one is not theirs");
    }
}
