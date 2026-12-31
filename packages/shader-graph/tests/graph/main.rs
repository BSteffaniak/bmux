//! Effects drawn on a software adapter.

mod kept;
mod looks;
mod support;

use std::sync::Arc;
use std::time::{Duration, Instant};

use bmux_render_shaders::{FrameUniforms, ParameterValues, RawValue, Warp, builtin};
use bmux_shader_graph::{Budget, Build, Compiler, EffectKey, Rect, Region, Target};
use support::{FORMAT, Layered, Scene, context, package, pattern, read, window, write};

const SIZE: [u32; 2] = [96, 64];

fn pixel(pixels: &[u8], size: [u32; 2], x: u32, y: u32) -> [u8; 4] {
    let at = ((y * size[0] + x) * 4) as usize;
    pixels[at..at + 4].try_into().expect("four bytes")
}

/// Every channel within `by`.
fn close(left: [u8; 4], right: [u8; 4], by: u8) -> bool {
    left.iter()
        .zip(right)
        .all(|(left, right)| left.abs_diff(right) <= by)
}

const SAME: &str = "fn effect(pixel: FxPixel) -> vec4<f32> {
    return textureLoad(composition, vec2<i32>(pixel.position), 0);
}";

const INVERT: &str = "//! [shader]
//! name = \"invert\"
//! [[pass]]
//! source = \"invert.wgsl\"
//! reach = 0
fn effect(pixel: FxPixel) -> vec4<f32> {
    let color = textureLoad(composition, vec2<i32>(pixel.position), 0);
    return vec4<f32>(1.0 - color.rgb, color.a);
}";

#[test]
fn without_effects_there_is_nothing_to_show_instead() {
    let context = context();
    let mut scene = Scene::new(&context, SIZE, &pattern(SIZE));
    let nothing = FrameUniforms::default();
    assert!(scene.frame(&[], &nothing, &Region::default()).is_none());
    assert!(
        scene
            .frame(&[(window(SIZE), &[])], &nothing, &Region::default())
            .is_none()
    );
    assert_eq!(scene.graph.bytes(), 0);
}

#[test]
fn a_shader_sees_and_writes_the_bytes_of_the_picture() {
    let context = context();
    let picture = pattern(SIZE);
    let mut scene = Scene::new(&context, SIZE, &picture);
    let same = [Layered::new(&context, 1, &package(&[("same.wgsl", SAME)]))];
    let glsl = "void mainImage(out vec4 color, in vec2 at) {
        color = texture(iChannel0, at / iResolution.xy);
    }";
    let ghostty = [Layered::new(&context, 1, &package(&[("same.glsl", glsl)]))];
    let still = FrameUniforms::default();
    assert_eq!(scene.pixels(&[(window(SIZE), &same)], &still), picture);
    assert_eq!(scene.pixels(&[(window(SIZE), &ghostty)], &still), picture);
}

#[test]
fn effects_follow_one_another() {
    let context = context();
    let picture = pattern(SIZE);
    let mut scene = Scene::new(&context, SIZE, &picture);
    let invert = package(&[("invert.wgsl", INVERT)]);
    let twice = [
        Layered::new(&context, 1, &invert),
        Layered::new(&context, 2, &invert),
    ];
    let still = FrameUniforms::default();
    assert_eq!(scene.pixels(&[(window(SIZE), &twice)], &still), picture);
    let once = scene.pixels(&[(window(SIZE), &twice[..1])], &still);
    assert_eq!(
        pixel(&once, SIZE, 7, 9),
        pixel(&picture, SIZE, 7, 9)
            .iter()
            .enumerate()
            .map(|(at, byte)| if at < 3 { 255 - byte } else { *byte })
            .collect::<Vec<_>>()[..]
    );
}

#[test]
fn a_panes_effect_stays_in_what_is_visible_of_the_pane() {
    let context = context();
    let picture = pattern(SIZE);
    let mut scene = Scene::new(&context, SIZE, &picture);
    let invert = [Layered::new(
        &context,
        1,
        &package(&[("invert.wgsl", INVERT)]),
    )];
    let area = Rect::new(10, 20, 40, 30);
    // Something floats over its lower right.
    let visible = vec![Rect::new(10, 20, 40, 10), Rect::new(10, 30, 20, 20)];
    let target = Target {
        pane: Some(3),
        area,
        visible: visible.clone(),
    };
    let still = FrameUniforms::default();
    let shown = scene.pixels(&[(target, &invert)], &still);
    let inside = |x: u32, y: u32| {
        visible
            .iter()
            .any(|rect| !Rect::new(x, y, 1, 1).within(*rect).is_empty())
    };
    for y in 0..SIZE[1] {
        for x in 0..SIZE[0] {
            let [r, g, b, a] = pixel(&picture, SIZE, x, y);
            let expected = if inside(x, y) {
                [255 - r, 255 - g, 255 - b, a]
            } else {
                [r, g, b, a]
            };
            assert_eq!(pixel(&shown, SIZE, x, y), expected, "{x},{y}");
        }
    }
}

/// A frame that draws only around what changed shows what one that draws everything shows.
#[test]
fn drawing_only_what_changed_gives_the_whole_picture() {
    let context = context();
    let size = [160, 100];
    let blur = package(&[
        (
            "shader.toml",
            "[shader]\nname = 'blur'\n[[pass]]\nname = 'small'\nsource = 'a.wgsl'\nscale = 0.5\n\
             reach = 6\n[[pass]]\nsource = 'b.wgsl'\ninputs = ['composition', 'small']\nreach = 6",
        ),
        (
            "a.wgsl",
            "fn effect(pixel: FxPixel) -> vec4<f32> {
                let step = 1.0 / pixel.size;
                return 0.5 * textureSampleLevel(composition, composition_sampler, pixel.uv + step, 0.0)
                    + 0.5 * textureSampleLevel(composition, composition_sampler, pixel.uv - step, 0.0);
            }",
        ),
        (
            "b.wgsl",
            "fn effect(pixel: FxPixel) -> vec4<f32> {
                let step = 1.0 / pixel.size;
                return 0.5 * textureSampleLevel(small, small_sampler, pixel.uv + step, 0.0)
                    + 0.5 * textureSampleLevel(composition, composition_sampler, pixel.uv, 0.0);
            }",
        ),
    ]);
    let invert = package(&[("invert.wgsl", INVERT)]);
    let vignette = Arc::new(builtin::load("vignette").expect("built in").expect("valid"));
    let over_window = [
        Layered::new(&context, 1, &blur),
        Layered::new(&context, 2, &vignette),
    ];
    let over_pane = [
        Layered::new(&context, 1, &invert),
        Layered::new(&context, 2, &blur),
    ];
    let chains = [
        (
            Target {
                pane: Some(1),
                area: Rect::new(20, 10, 70, 60),
                visible: vec![Rect::new(20, 10, 70, 60)],
            },
            &over_pane[..],
        ),
        (window(size), &over_window[..]),
    ];
    let mut picture = pattern(size);
    let mut partly = Scene::new(&context, size, &picture);
    let still = FrameUniforms::default();
    partly.pixels(&chains, &still);
    for (step, rect) in [
        Rect::new(25, 15, 9, 17),
        Rect::new(100, 80, 9, 17),
        Rect::new(0, 99, 160, 1),
        Rect::new(85, 60, 20, 20),
    ]
    .into_iter()
    .enumerate()
    {
        for y in rect.y..rect.y + rect.height {
            for x in rect.x..rect.x + rect.width {
                let at = ((y * size[0] + x) * 4) as usize;
                picture[at] ^= 0xff;
                picture[at + 1] = picture[at + 1].wrapping_add(90);
            }
        }
        write(&context, &partly.picture, &picture);
        let shown = partly
            .frame(&chains, &still, &Region::from(rect))
            .expect("effects");
        assert!(shown.changed);
        let whole = Scene::new(&context, size, &picture).pixels(&chains, &still);
        assert!(
            read(&context, &shown.texture) == whole,
            "step {step} differs"
        );
    }
}

#[test]
fn nothing_is_drawn_when_nothing_a_shader_reads_changed() {
    let context = context();
    let mut scene = Scene::new(&context, SIZE, &pattern(SIZE));
    let clock = "fn effect(pixel: FxPixel) -> vec4<f32> {
        return vec4<f32>(fract(frame.time), 0.0, 0.0, 1.0);
    }";
    let same = [Layered::new(&context, 1, &package(&[("same.wgsl", SAME)]))];
    let clock = [Layered::new(
        &context,
        1,
        &package(&[("clock.wgsl", clock)]),
    )];
    let at = |time| FrameUniforms {
        time,
        ..FrameUniforms::default()
    };
    let none = Region::default();
    for (effects, moves) in [(&same, false), (&clock, true)] {
        let chains = [(window(SIZE), &effects[..])];
        let mut changed = |time| scene.frame(&chains, &at(time), &none).expect("one").changed;
        assert!(changed(0.0), "the first frame");
        assert!(!changed(0.0));
        assert_eq!(changed(0.5), moves);
    }
}

#[test]
fn a_feedback_buffer_holds_what_the_frame_before_drew() {
    let context = context();
    let trail = package(&[
        (
            "shader.toml",
            "[shader]\nname = 'trail'\n[[parameter]]\nname = 'keep'\ntype = 'bool'\ndefault = true\n\
             [[feedback]]\nname = 'kept'\nformat = 'rgba16f'\n\
             [[pass]]\nname = 'hold'\nsource = 'hold.wgsl'\n\
             inputs = ['composition', { from = 'kept', as = 'past' }]\noutput = 'kept'\nwhen = ['keep']\n\
             [[pass]]\nsource = 'show.wgsl'\ninputs = ['kept']",
        ),
        (
            "hold.wgsl",
            "fn effect(pixel: FxPixel) -> vec4<f32> {
                let at = vec2<i32>(pixel.position);
                return max(textureLoad(composition, at, 0), textureLoad(past, at, 0) * 0.5);
            }",
        ),
        (
            "show.wgsl",
            "fn effect(pixel: FxPixel) -> vec4<f32> {
                return textureLoad(kept, vec2<i32>(pixel.position), 0);
            }",
        ),
    ]);
    let mut effects = [Layered::new(&context, 1, &trail)];
    let flat = |value: u8| [value, value, value, 255].repeat((SIZE[0] * SIZE[1]) as usize);
    let mut scene = Scene::new(&context, SIZE, &flat(200));
    let still = FrameUniforms::default();
    let shown = |scene: &mut Scene, effects: &[Layered]| {
        let pixels = scene.pixels(&[(window(SIZE), effects)], &still);
        pixel(&pixels, SIZE, 50, 30)[0]
    };
    assert_eq!(shown(&mut scene, &effects), 200);
    write(&context, &scene.picture.clone(), &flat(0));
    assert_eq!(shown(&mut scene, &effects), 100);
    assert_eq!(shown(&mut scene, &effects), 50);
    // Without the pass that writes it, its readers get what that pass would have read.
    let keep = [("keep".to_owned(), RawValue::Bool(false))].into();
    assert!(
        effects[0]
            .values
            .apply(&trail.manifest.parameters, &keep)
            .is_empty()
    );
    write(&context, &scene.picture.clone(), &flat(80));
    assert_eq!(shown(&mut scene, &effects), 80);
    // And it begins empty when the pass is back.
    write(&context, &scene.picture.clone(), &flat(0));
    effects[0].values = ParameterValues::defaults(&trail.manifest.parameters);
    assert_eq!(shown(&mut scene, &effects), 0);
    // New colours leave no trail of the old ones.
    write(&context, &scene.picture.clone(), &flat(200));
    assert_eq!(shown(&mut scene, &effects), 200);
    write(&context, &scene.picture.clone(), &flat(0));
    scene.theme.background = [0.5; 3];
    assert_eq!(shown(&mut scene, &effects), 0);
}

#[test]
fn smaller_copies_are_averages() {
    let context = context();
    let average = package(&[
        (
            "shader.toml",
            "[shader]\nname = 'average'\n[[pass]]\nsource = 'a.wgsl'\n\
             inputs = [{ from = 'composition', mipmaps = true }]",
        ),
        (
            "a.wgsl",
            "fn effect(pixel: FxPixel) -> vec4<f32> {
                return textureSampleLevel(composition, composition_sampler, pixel.uv, 10.0);
            }",
        ),
    ]);
    let size = [64, 64];
    let checks: Vec<u8> = (0..64 * 64)
        .flat_map(|at| {
            let on = if (at / 64 + at % 64) % 2 == 0 { 255 } else { 0 };
            [on, 255 - on, 100, 255]
        })
        .collect();
    let mut scene = Scene::new(&context, size, &checks);
    let effects = [Layered::new(&context, 1, &average)];
    let shown = scene.pixels(&[(window(size), &effects)], &FrameUniforms::default());
    let middle = pixel(&shown, size, 40, 9);
    assert!(close(middle, [128, 128, 100, 255], 2), "{middle:?}");
}

/// The GPU's warps are the CPU's, so that a click finds what is drawn under it.
#[test]
fn both_sides_warp_alike() {
    let context = context();
    let uniforms = FrameUniforms {
        time: 3.21,
        ..FrameUniforms::default()
    };
    for warp in [
        "kind = 'barrel'\namount = 0.21",
        "kind = 'pincushion'\namount = 0.12",
        "kind = 'scale-offset'\nscale = 0.8\noffset_x = 0.05\noffset_y = -0.1",
        "kind = 'jitter'\namplitude = 3.0\nrate = 17.0\nseed = 4.0",
        "kind = 'scale-offset'\nscale = 0.9\n[[warp]]\nkind = 'barrel'\namount = 0.1",
    ] {
        let package = package(&[
            (
                "shader.toml",
                &format!("[shader]\nname = 'warp'\n[[warp]]\n{warp}\n[[pass]]\nsource = 'a.wgsl'"),
            ),
            (
                "a.wgsl",
                // -1 to 2 as two bytes each.
                "fn effect(pixel: FxPixel) -> vec4<f32> {
                    let at = clamp((fx_warp(pixel.uv) + 1.0) / 3.0, vec2<f32>(0.0), vec2<f32>(1.0)) * 65535.0;
                    let high = floor(at / 256.0);
                    return vec4<f32>(high, at - high * 256.0).xzyw / 255.0;
                }",
            ),
        ]);
        let declared: &Warp = &package.manifest.warp;
        let effects = [Layered::new(&context, 1, &package)];
        let bound = declared.bind(
            &package.manifest.parameters,
            &effects[0].values,
            &FrameUniforms {
                target_size: SIZE.map(|side| side as f32),
                ..uniforms.clone()
            },
        );
        let shown = Scene::new(&context, SIZE, &pattern(SIZE))
            .pixels(&[(window(SIZE), &effects)], &uniforms);
        for y in (0..SIZE[1]).step_by(7) {
            for x in (0..SIZE[0]).step_by(5) {
                let uv = [
                    (x as f32 + 0.5) / SIZE[0] as f32,
                    (y as f32 + 0.5) / SIZE[1] as f32,
                ];
                let [xh, xl, yh, yl] = pixel(&shown, SIZE, x, y).map(f32::from);
                let drawn = [xh * 256.0 + xl, yh * 256.0 + yl].map(|at| at / 65535.0 * 3.0 - 1.0);
                let computed = bound.content_at(uv);
                for (drawn, computed) in drawn.into_iter().zip(computed) {
                    assert!(
                        (drawn - computed).abs() < 2.0e-4,
                        "{warp}: {uv:?} is {drawn} on the GPU, {computed} on the CPU"
                    );
                }
            }
        }
    }
}

/// Every built-in shader, in each of its presets, over a pane and over the window.
#[test]
fn built_in_shaders_draw_something() {
    let context = context();
    let picture = pattern(SIZE);
    let mut scene = Scene::new(&context, SIZE, &picture);
    let uniforms = FrameUniforms {
        time: 1.0,
        time_delta: 0.03,
        frame: 30,
        cursor: [40.0, 40.0, 8.0, 16.0],
        previous_cursor: [8.0, 24.0, 8.0, 16.0],
        cursor_color: [1.0; 4],
        cursor_visible: 1,
        cursor_change_time: 0.95,
        bell_time: 0.95,
        grid_size: [12.0, 4.0],
        cell_size: [8.0, 16.0],
        animating: 1,
        ..FrameUniforms::default()
    };
    let area = Rect::new(8, 4, 80, 48);
    let pane = Target {
        pane: Some(1),
        area,
        visible: vec![area],
    };
    for name in builtin::names() {
        let package = Arc::new(builtin::load(name).expect("built in").expect("valid"));
        let presets = package.manifest.presets.keys().map(|name| Some(&**name));
        for preset in std::iter::once(None).chain(presets) {
            let effects = [Layered::with(&context, 1, &package, preset)];
            for target in [&pane, &window(SIZE)] {
                let shown = scene.pixels(&[(target.clone(), &effects)], &uniforms);
                let lit = shown.as_chunks::<4>().0;
                let lit = lit.iter().filter(|pixel| pixel[..3] != [0; 3]).count();
                assert!(lit > 1000, "{name} {preset:?}: {lit} pixels are not black");
            }
        }
    }
}

fn wait(mut done: impl FnMut() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(start.elapsed() < Duration::from_secs(60), "never done");
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn programs_are_built_on_another_thread_and_kept() {
    let context = context();
    let (sender, built) = std::sync::mpsc::channel();
    let compiler = Compiler::new(context, FORMAT, None, move || {
        let _ = sender.send(std::thread::current().id());
    })
    .expect("a thread");
    let package = package(&[("invert.wgsl", INVERT)]);
    assert!(matches!(compiler.program(&package), Build::Pending));
    let thread = built.recv_timeout(Duration::from_secs(60)).expect("built");
    assert_ne!(thread, std::thread::current().id());
    let Build::Ready(first) = compiler.program(&package) else {
        panic!("not ready");
    };
    let Build::Ready(second) = compiler.program(&package) else {
        panic!("not kept");
    };
    assert!(Arc::ptr_eq(&first, &second));
    compiler.retain(|_| false);
    assert!(matches!(compiler.program(&package), Build::Pending));
}

#[test]
fn costs_are_known_after_some_frames_and_budgets_kept() {
    let context = context();
    let mut scene = Scene::new(&context, SIZE, &pattern(SIZE));
    if !scene.graph.measures() {
        return;
    }
    let effects = [Layered::new(&context, 7, &package(&[("same.wgsl", SAME)]))];
    let chains = [(window(SIZE), &effects[..])];
    let key = EffectKey {
        pane: None,
        effect: 7,
    };
    let still = FrameUniforms::default();
    scene.graph.set_budget(Some(Budget {
        ms: 1.0e6,
        frames: 2,
    }));
    wait(|| {
        scene.pixels(&chains, &still);
        scene.graph.cost(key).is_some()
    });
    assert_eq!(scene.graph.cost(key).map(<[f32]>::len), Some(1));
    assert_eq!(scene.graph.exceeded().count(), 0);
    scene.graph.set_budget(Some(Budget { ms: 0.0, frames: 2 }));
    wait(|| {
        scene.pixels(&chains, &still);
        scene.graph.exceeded().any(|one| one == key)
    });
}

/// Waited for or not, a frame's times are its own, or not known.
#[test]
fn the_times_of_a_frame_can_be_waited_for() {
    let context = context();
    let mut scene = Scene::new(&context, SIZE, &pattern(SIZE));
    let longest = Duration::from_secs(30);
    if !scene.graph.measures() {
        assert_eq!(scene.graph.wait_for_times(longest), None);
        return;
    }
    let slow = package(&[(
        "slow.wgsl",
        "fn effect(pixel: FxPixel) -> vec4<f32> {
            var value = pixel.position.x;
            for (var round = 0; round < 500; round++) {
                value = sin(value + pixel.position.y);
            }
            return vec4<f32>(value);
        }",
    )]);
    let effects = [Layered::new(&context, 7, &slow)];
    let all = Region::from(Rect::of_size(SIZE));
    for frame in 0..12 {
        scene.frame(&[(window(SIZE), &effects)], &FrameUniforms::default(), &all);
        let ms = scene.graph.wait_for_times(longest);
        assert!(ms.is_some_and(|ms| ms > 0.0), "frame {frame}: {ms:?}");
    }
    // One without passes takes no time.
    scene.frame(&[], &FrameUniforms::default(), &all);
    assert_eq!(scene.graph.wait_for_times(longest), Some(0.0));
}
