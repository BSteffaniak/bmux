//! Shaders over the renderer's output, on a real adapter as `native_render_tests`.

use super::native_render_tests::renderer;
use super::*;
use crate::{ShaderChain, ShaderEffect, ShaderScene};
use bmux_render_shaders::{FrameUniforms, Limits, Origin, ShaderPackage, ThemeUniforms};
use bmux_shader_graph::{Program, Rect as Pixels, Target};
use bmux_tui::{
    damage::Damage,
    geometry::Rect,
    paint::LocalRect,
    presentation::PresentationState,
    style::{Color, Style},
};
use std::{collections::BTreeMap, sync::Arc};

const INVERT: &str = "//! [shader]
//! name = \"invert\"
//! [[pass]]
//! source = \"invert.wgsl\"
//! reach = 0
fn effect(pixel: FxPixel) -> vec4<f32> {
    let color = textureLoad(composition, vec2<i32>(pixel.position), 0);
    return vec4<f32>(1.0 - color.rgb, color.a);
}";

fn program(renderer: &NativeRenderer, files: &[(&str, &str)]) -> Arc<Program> {
    let files: BTreeMap<String, Vec<u8>> = files
        .iter()
        .map(|(name, text)| ((*name).to_owned(), text.as_bytes().to_vec()))
        .collect();
    let limits = Limits::default();
    let package = if files.contains_key("shader.toml") {
        ShaderPackage::from_files(&files, Origin::Memory, &limits)
    } else {
        let (name, bytes) = files.into_iter().next().unwrap();
        ShaderPackage::from_source(&name, bytes, Origin::Memory, &limits)
    };
    let package = Arc::new(package.unwrap_or_else(|error| panic!("{error}")));
    let context = renderer.context();
    let program = Program::build(context, &package, renderer.gpu.target_format(), None);
    Arc::new(program.unwrap_or_else(|error| panic!("{error}")))
}

/// One shader over the whole window.
fn over_all(renderer: &NativeRenderer, program: &Arc<Program>) -> ShaderScene {
    let size = renderer.options.size;
    let area = Pixels::new(0, 0, size.width, size.height);
    let (values, problems) = program.package().values(None, &BTreeMap::new(), false);
    assert_eq!(problems, [""; 0]);
    ShaderScene {
        chains: vec![ShaderChain {
            target: Target {
                pane: None,
                area,
                visible: vec![area],
            },
            effects: vec![ShaderEffect {
                id: 1,
                program: Arc::clone(program),
                values: Arc::new(values),
                uniforms: FrameUniforms::default(),
                lighter: false,
            }],
        }],
        theme: ThemeUniforms::default(),
        content: Vec::new(),
        selection: Vec::new(),
    }
}

/// Frames of text on coloured rows, each with one more row than the one before.
struct Output {
    state: PresentationState,
    area: Rect,
    rows: u16,
}

impl Output {
    fn new() -> Self {
        let area = Rect::new(0, 0, 30, 12);
        Self {
            state: PresentationState::new(area),
            area,
            rows: 1,
        }
    }

    fn draw(&mut self, renderer: &mut NativeRenderer) -> PresentReport {
        let (area, rows) = (self.area, self.rows);
        self.rows += 1;
        let prepared = self.state.prepare(Damage::Full, |cx| {
            cx.fill(LocalRect::terminal(area), " ", Style::new());
            for row in 0..rows {
                let style = Style::new().fg(Color::Rgb(255, 255, 255));
                let style = style.bg(Color::Rgb(0, 40, 0));
                cx.fill(LocalRect::new(0, row.into(), 10, 1), "M", style);
            }
        });
        self.state
            .present_prepared(prepared, |prepared, _| renderer.present(prepared))
            .unwrap()
            .unwrap()
    }
}

/// Without shaders there is nothing of them, and after them it is as before.
#[test]
fn a_window_without_shaders_is_as_if_there_were_none() {
    let (Some(mut plain), Some(mut shaded)) = (renderer(), renderer()) else {
        return;
    };
    for renderer in [&mut plain, &mut shaded] {
        renderer.set_telemetry_enabled(true);
    }
    let invert = program(&shaded, &[("invert.wgsl", INVERT)]);
    let (mut left, mut right) = (Output::new(), Output::new());
    left.draw(&mut plain);
    shaded.set_shaders(Some(over_all(&shaded, &invert)));
    right.draw(&mut shaded);
    shaded.set_shaders(None);
    assert!(shaded.shader_graph().is_none());
    // The first frame after them paints all; later ones cost what they always did.
    left.draw(&mut plain);
    right.draw(&mut shaded);
    for _ in 0..3 {
        let one = left.draw(&mut plain).telemetry.unwrap();
        let other = right.draw(&mut shaded).telemetry.unwrap();
        assert_eq!(
            (one.damage_regions, one.quad_count, one.repaint_pixels),
            (other.damage_regions, other.quad_count, other.repaint_pixels)
        );
        assert_eq!(plain.readback().unwrap(), shaded.readback().unwrap());
        assert_eq!(shaded.readback().unwrap(), shaded.shown_readback().unwrap());
    }
}

/// The composition stays what it is; what is shown has gone through the shader, also where
/// only a row changed.
#[test]
fn a_shader_changes_what_is_shown_and_not_what_is_kept() {
    let (Some(mut plain), Some(mut shaded)) = (renderer(), renderer()) else {
        return;
    };
    let invert = program(&shaded, &[("invert.wgsl", INVERT)]);
    shaded.set_shaders(Some(over_all(&shaded, &invert)));
    let (mut left, mut right) = (Output::new(), Output::new());
    for _ in 0..4 {
        left.draw(&mut plain);
        right.draw(&mut shaded);
        let kept = plain.readback().unwrap();
        assert_eq!(kept, shaded.readback().unwrap());
        let shown = shaded.shown_readback().unwrap();
        for (kept, shown) in kept.as_chunks::<4>().0.iter().zip(shown.as_chunks::<4>().0) {
            for part in 0..3 {
                assert!(
                    kept[part].abs_diff(255 - shown[part]) <= 1,
                    "{kept:?} {shown:?}"
                );
            }
        }
    }
}

/// A new value alone draws a frame, and the same scene again does not.
#[test]
fn a_frame_is_drawn_for_shaders_only_when_their_scene_changed() {
    let Some(mut renderer) = renderer() else {
        return;
    };
    let timed = program(
        &renderer,
        &[(
            "timed.wgsl",
            "fn effect(pixel: FxPixel) -> vec4<f32> { return vec4<f32>(fract(frame.time), 0.0, 0.0, 1.0); }",
        )],
    );
    let mut scene = over_all(&renderer, &timed);
    renderer.set_shaders(Some(scene.clone()));
    let mut output = Output::new();
    output.draw(&mut renderer);
    output.rows -= 1;
    renderer.set_shaders(Some(scene.clone()));
    assert!(!output.draw(&mut renderer).drawn);
    scene.chains[0].effects[0].uniforms.time = 0.5;
    renderer.set_shaders(Some(scene));
    output.rows -= 1;
    assert!(output.draw(&mut renderer).drawn);
    let red = renderer.shown_readback().unwrap()[0];
    assert!((127..=128).contains(&red), "{red}");
}

/// A shader that reads the text alone gets it without what lies under it, and what is
/// written over goes away.
#[test]
fn a_layer_holds_its_part_of_the_composition() {
    let Some(mut renderer) = renderer() else {
        return;
    };
    let manifest = r#"
        [shader]
        name = "text-only"
        [[pass]]
        source = "text.wgsl"
        inputs = ["text"]
    "#;
    let source = "fn effect(pixel: FxPixel) -> vec4<f32> {
        let written = textureLoad(text, vec2<i32>(pixel.position), 0);
        return vec4<f32>(written.aaa, 1.0);
    }";
    let text = program(
        &renderer,
        &[("shader.toml", manifest), ("text.wgsl", source)],
    );
    let mut output = Output::new();
    output.rows = 3;
    // The layer is new here: what was drawn before is in it too.
    output.draw(&mut renderer);
    renderer.set_shaders(Some(over_all(&renderer, &text)));
    output.rows = 3;
    output.draw(&mut renderer);
    let cell = renderer.cell_size();
    let lit = |renderer: &NativeRenderer, row: f32| {
        let pixels = renderer.shown_readback().unwrap();
        let rows = (row * cell[1]) as usize..((row + 1.0) * cell[1]) as usize;
        let row = &pixels[rows.start * 480 * 4..rows.end * 480 * 4];
        row.chunks(4).filter(|pixel| pixel[0] > 200).count()
    };
    let written = lit(&renderer, 1.0);
    assert!(written > 50, "{written}");
    let whole = (10.0 * cell[0] * cell[1]) as usize;
    assert!(
        written < whole * 3 / 4,
        "the background is not in it: {written}"
    );
    assert_eq!(lit(&renderer, 4.0), 0);
    output.rows = 1;
    output.draw(&mut renderer);
    assert_eq!(lit(&renderer, 1.0), 0, "erased");
    assert!(lit(&renderer, 0.0) > 50);
}

/// A resized window's shaders draw all of it, and an exposed one shows them again.
#[test]
fn shaders_follow_a_resize_and_an_exposure() {
    let Some(mut renderer) = renderer() else {
        return;
    };
    let invert = program(&renderer, &[("invert.wgsl", INVERT)]);
    renderer.set_shaders(Some(over_all(&renderer, &invert)));
    let mut output = Output::new();
    output.draw(&mut renderer);
    renderer.resize(PhysicalSize {
        width: 320,
        height: 200,
    });
    renderer.set_shaders(Some(over_all(&renderer, &invert)));
    output.draw(&mut renderer);
    let shown = renderer.shown_readback().unwrap();
    assert_eq!(shown.len(), 320 * 200 * 4);
    let kept = renderer.readback().unwrap();
    assert!(kept[shown.len() - 4].abs_diff(255 - shown[shown.len() - 4]) <= 1);
}

/// A lost device fails frames with shaders as it does without.
#[test]
fn a_lost_device_with_shaders_fails_quietly() {
    let Some(mut renderer) = renderer() else {
        return;
    };
    let invert = program(&renderer, &[("invert.wgsl", INVERT)]);
    renderer.set_shaders(Some(over_all(&renderer, &invert)));
    let mut output = Output::new();
    output.draw(&mut renderer);
    renderer.context().abandon("it hangs");
    renderer.set_shaders(None);
    renderer.set_shaders(Some(over_all(&renderer, &invert)));
    let prepared = PresentationState::new(Rect::new(0, 0, 4, 2))
        .prepare(Damage::Full, |_| {})
        .unwrap();
    let error = renderer.present(&prepared).unwrap_err().to_string();
    assert!(error.contains("it hangs"), "{error}");
}
