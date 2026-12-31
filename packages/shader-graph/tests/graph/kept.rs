//! What a pass drew stays while nothing it reads changed, and is drawn again when something did.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bmux_gpu::GpuContext;
use bmux_render_shaders::{FrameUniforms, Limits, Origin, RawValue, ShaderPackage, builtin};
use bmux_shader_graph::{EffectKey, Rect, Region, Target};

use crate::support::{Layered, Scene, context, package, pattern, read, window, write};

const SIZE: [u32; 2] = [160, 100];
const KEY: EffectKey = EffectKey {
    pane: None,
    effect: 1,
};

fn at(frame: u16) -> FrameUniforms {
    FrameUniforms {
        time: f32::from(frame) / 60.0,
        time_delta: 1.0 / 60.0,
        frame: frame.into(),
        animating: 1,
        ..FrameUniforms::default()
    }
}

/// A pass that stands still under one that moves.
fn layered() -> Arc<ShaderPackage> {
    package(&[
        (
            "shader.toml",
            "[shader]\nname = 'two'\n\
             [[parameter]]\nname = 'strength'\ntype = 'float'\ndefault = 0.5\n\
             [[pass]]\nname = 'still'\nsource = 'still.wgsl'\n\
             [[pass]]\nsource = 'moving.wgsl'\ninputs = ['still']",
        ),
        (
            "still.wgsl",
            "fn effect(pixel: FxPixel) -> vec4<f32> {
                let color = textureLoad(composition, vec2<i32>(pixel.position), 0);
                return color * params.strength + vec4<f32>(theme.accent, frame.cursor.x) * 0.2;
            }",
        ),
        (
            "moving.wgsl",
            "fn effect(pixel: FxPixel) -> vec4<f32> {
                let color = textureLoad(still, vec2<i32>(pixel.position), 0);
                return color * (0.5 + 0.5 * fract(frame.time));
            }",
        ),
    ])
}

/// Changes a part of the picture.
fn change(context: &GpuContext, scene: &Scene, pixels: &mut [u8], rect: Rect) {
    for y in rect.y..rect.y + rect.height {
        for x in rect.x..rect.x + rect.width {
            let at = ((y * scene.picture.width() + x) * 4) as usize;
            pixels[at] ^= 0xff;
            pixels[at + 1] = pixels[at + 1].wrapping_add(90);
        }
    }
    write(context, &scene.picture, pixels);
}

#[test]
fn a_pass_is_drawn_again_when_something_it_reads_changed_and_only_then() {
    let Some(context) = context() else { return };
    let two = layered();
    let mut effects = [Layered::new(&context, 1, &two)];
    let mut picture = pattern(SIZE);
    let mut scene = Scene::new(&context, SIZE, &picture);
    let none = Region::default();
    let mut target = window(SIZE);
    let mut uniforms = at(0);
    let mut frame = 0;
    // Draws a frame, compares it with one of a graph that never drew before, and returns how
    // often each pass ran.
    let mut draw = |scene: &mut Scene,
                    effects: &[Layered],
                    target: &Target,
                    uniforms: &mut FrameUniforms,
                    damage: &Region| {
        frame += 1;
        *uniforms = FrameUniforms {
            cursor: uniforms.cursor,
            ..at(frame)
        };
        let chains = [(target.clone(), effects)];
        let shown = scene.frame(&chains, uniforms, damage).expect("effects");
        assert!(shown.changed);
        let drawn = read(&context, &shown.texture);
        let mut fresh = Scene::new(&context, SIZE, &read(&context, &scene.picture));
        fresh.theme = scene.theme.clone();
        assert!(fresh.pixels(&chains, uniforms) == drawn, "frame {frame}");
        let key = EffectKey {
            pane: target.pane,
            ..KEY
        };
        scene.graph.runs(key).expect("drawn")
    };
    assert_eq!(
        draw(&mut scene, &effects, &target, &mut uniforms, &none),
        [1, 1]
    );
    for moved in 2..5 {
        let runs = draw(&mut scene, &effects, &target, &mut uniforms, &none);
        assert_eq!(runs, [1, moved], "only time went by");
    }
    // The picture.
    let rect = Rect::new(20, 30, 9, 9);
    change(&context, &scene, &mut picture, rect);
    let damage = Region::from(rect);
    assert_eq!(
        draw(&mut scene, &effects, &target, &mut uniforms, &damage),
        [2, 5]
    );
    // A uniform it reads.
    uniforms.cursor[0] = 0.5;
    assert_eq!(
        draw(&mut scene, &effects, &target, &mut uniforms, &none),
        [3, 6]
    );
    assert_eq!(
        draw(&mut scene, &effects, &target, &mut uniforms, &none),
        [3, 7]
    );
    // A parameter.
    let more = [("strength".to_owned(), RawValue::Number(0.75))].into();
    let problems = effects[0].values.apply(&two.manifest.parameters, &more);
    assert!(problems.is_empty());
    assert_eq!(
        draw(&mut scene, &effects, &target, &mut uniforms, &none),
        [4, 8]
    );
    // The theme.
    scene.theme.accent = [0.1, 0.9, 0.4];
    assert_eq!(
        draw(&mut scene, &effects, &target, &mut uniforms, &none),
        [5, 9]
    );
    // The caller lost track.
    scene.graph.invalidate();
    assert_eq!(
        draw(&mut scene, &effects, &target, &mut uniforms, &none),
        [6, 10]
    );
    scene.graph.clear_feedback();
    assert_eq!(
        draw(&mut scene, &effects, &target, &mut uniforms, &none),
        [7, 11]
    );
    assert_eq!(
        draw(&mut scene, &effects, &target, &mut uniforms, &none),
        [7, 12]
    );
    // The program: the count begins anew with it.
    effects[0].program = Layered::new(&context, 1, &two).program;
    assert_eq!(
        draw(&mut scene, &effects, &target, &mut uniforms, &none),
        [1, 1]
    );
    // Where it is drawn, and how large.
    let pane = |area: Rect| Target {
        pane: Some(4),
        area,
        visible: vec![area],
    };
    target = pane(Rect::new(10, 10, 60, 40));
    assert_eq!(
        draw(&mut scene, &effects, &target, &mut uniforms, &none),
        [1, 1]
    );
    assert_eq!(
        draw(&mut scene, &effects, &target, &mut uniforms, &none),
        [1, 2]
    );
    for area in [Rect::new(20, 10, 60, 40), Rect::new(20, 10, 70, 45)] {
        target = pane(area);
        let before = scene
            .graph
            .runs(EffectKey {
                pane: Some(4),
                ..KEY
            })
            .expect("drawn");
        let runs = draw(&mut scene, &effects, &target, &mut uniforms, &none);
        assert_eq!(runs, [before[0] + 1, before[1] + 1], "{area:?}");
    }
    // Damage beside the pane is none of its picture.
    let rect = Rect::new(120, 70, 9, 9);
    change(&context, &scene, &mut picture, rect);
    let before = scene
        .graph
        .runs(EffectKey {
            pane: Some(4),
            ..KEY
        })
        .expect("drawn");
    let runs = draw(
        &mut scene,
        &effects,
        &target,
        &mut uniforms,
        &Region::from(rect),
    );
    assert_eq!(runs[0], before[0]);
}

#[test]
fn an_effect_that_stands_still_is_not_drawn_again_for_one_that_moves() {
    let Some(context) = context() else { return };
    let invert = package(&[(
        "invert.wgsl",
        "fn effect(pixel: FxPixel) -> vec4<f32> {
            let color = textureLoad(composition, vec2<i32>(pixel.position), 0);
            return vec4<f32>(1.0 - color.rgb, color.a);
        }",
    )]);
    let effects = [
        Layered::new(&context, 1, &invert),
        Layered::new(&context, 2, &layered()),
    ];
    let picture = pattern(SIZE);
    let mut scene = Scene::new(&context, SIZE, &picture);
    let area = Rect::new(7, 9, 100, 80);
    let pane = Target {
        pane: Some(1),
        area,
        visible: vec![area],
    };
    for target in [window(SIZE), pane] {
        let chains = [(target.clone(), &effects[..])];
        for frame in 0..5 {
            let shown = scene
                .frame(&chains, &at(frame), &Region::default())
                .expect("effects");
            let whole = Scene::new(&context, SIZE, &picture).pixels(&chains, &at(frame));
            assert!(read(&context, &shown.texture) == whole, "frame {frame}");
        }
        let runs = |effect| {
            let key = EffectKey {
                pane: target.pane,
                effect,
            };
            scene.graph.runs(key).expect("drawn")
        };
        assert_eq!((runs(1), runs(2)), (vec![1], vec![1, 5]));
    }
}

const HOLD: &str = "fn effect(pixel: FxPixel) -> vec4<f32> {
    let now = textureSampleLevel(composition, composition_sampler, pixel.uv, 0.0);
    let before = textureSampleLevel(past, past_sampler, pixel.uv, 0.0);
    let left = pow(0.1, frame.time_delta / 0.1);
    return max(now, max(before * left - 0.002, vec4<f32>(0.0)));
}";
const SHOW: &str = "fn effect(pixel: FxPixel) -> vec4<f32> {
    return textureLoad(kept, vec2<i32>(pixel.position), 0);
}";

fn trail(more: &str) -> Arc<ShaderPackage> {
    let manifest = format!(
        "[shader]\nname = 'trail'\n[[feedback]]\nname = 'kept'\nformat = 'rgba16f'\n\
         [[pass]]\nsource = 'hold.wgsl'\noutput = 'kept'\n{more}\n\
         inputs = ['composition', {{ from = 'kept', as = 'past' }}]\n\
         [[pass]]\nsource = 'show.wgsl'\ninputs = ['kept']\nreach = 0"
    );
    package(&[
        ("shader.toml", &manifest),
        ("hold.wgsl", HOLD),
        ("show.wgsl", SHOW),
    ])
}

#[test]
fn afterglow_ends_and_begins_again_with_new_content() {
    let Some(context) = context() else { return };
    let effects = [Layered::new(
        &context,
        1,
        &trail("settle_ms = 300\nreach = 0"),
    )];
    let chains = [(window(SIZE), &effects[..])];
    let mut picture = pattern(SIZE);
    let mut scene = Scene::new(&context, SIZE, &picture);
    let mut frame = 0;
    let mut runs = |scene: &mut Scene, count: u16, damage: Region| {
        for step in 0..count {
            let damage = if step == 0 {
                damage.clone()
            } else {
                Region::default()
            };
            scene.frame(&chains, &at(frame), &damage);
            frame += 1;
        }
        scene.graph.runs(KEY).expect("drawn")[0]
    };
    let ended = runs(&mut scene, 40, Region::default());
    assert!(
        (18..=20).contains(&ended),
        "300 ms are 18 frames, not {ended}"
    );
    assert_eq!(runs(&mut scene, 10, Region::default()), ended);
    let rect = Rect::new(30, 40, 20, 10);
    change(&context, &scene, &mut picture, rect);
    let again = runs(&mut scene, 40, Region::from(rect));
    assert!(
        (18..=20).contains(&(again - ended)),
        "{again} after {ended}"
    );
}

/// A buffer without `settle_ms` is written in every frame that moves, as ever.
#[test]
fn feedback_that_does_not_say_when_it_settles_never_rests() {
    let Some(context) = context() else { return };
    let effects = [Layered::new(&context, 1, &trail(""))];
    let mut scene = Scene::new(&context, SIZE, &pattern(SIZE));
    for frame in 0..30 {
        scene.frame(&[(window(SIZE), &effects)], &at(frame), &Region::default());
    }
    assert_eq!(scene.graph.runs(KEY).expect("drawn"), [30, 30]);
}

/// What `every_ms` holds back comes with all the time that went by, and reaches the picture
/// strip by strip.
#[test]
fn a_slow_average_runs_at_its_own_pace() {
    let Some(context) = context() else { return };
    let slow = package(&[
        (
            "shader.toml",
            "[shader]\nname = 'slow'\n[[feedback]]\nname = 'kept'\nformat = 'rgba16f'\n\
             [[pass]]\nname = 'sum'\nsource = 'sum.wgsl'\noutput = 'kept'\nevery_ms = 500\n\
             settle_ms = 1700\ninputs = ['composition', { from = 'kept', as = 'past' }]\n\
             [[pass]]\nsource = 'show.wgsl'\ninputs = ['kept']\nreach = 0",
        ),
        (
            "sum.wgsl",
            "fn effect(pixel: FxPixel) -> vec4<f32> {
                let before = textureLoad(past, vec2<i32>(pixel.position), 0);
                return vec4<f32>(before.rgb + frame.time_delta * 0.2, 1.0);
            }",
        ),
        ("show.wgsl", SHOW),
    ]);
    let effects = [Layered::new(&context, 1, &slow)];
    let chains = [(window(SIZE), &effects[..])];
    let mut scene = Scene::new(&context, SIZE, &pattern(SIZE));
    let mut last = Vec::new();
    for frame in 0..=50 {
        let shown = scene
            .frame(&chains, &at(frame), &Region::default())
            .expect("effects");
        last = read(&context, &shown.texture);
        let runs = scene.graph.runs(KEY).expect("drawn");
        let (top, bottom) = (last[0], last[last.len() - 4]);
        match frame {
            0..=28 => assert_eq!((runs[0], runs[1]), (1, 1), "{frame}"),
            32..=40 => assert!(top > bottom, "{frame}: strips come one by one"),
            48.. => assert_eq!((runs[0], runs[1]), (2, 17), "{frame}"),
            _ => {}
        }
    }
    // 1/60 s and 30/60 s, a fifth of it.
    let expected = (31.0_f32 / 60.0 * 0.2 * 255.0).round();
    for pixel in last.as_chunks::<4>().0 {
        assert!((f32::from(pixel[0]) - expected).abs() <= 1.0, "{pixel:?}");
    }
    for frame in 51..600 {
        scene.frame(&chains, &at(frame), &Region::default());
    }
    let runs = scene.graph.runs(KEY).expect("drawn")[0];
    assert!(
        (4..=5).contains(&runs),
        "it settles after 1.7 s, not {runs} runs"
    );
}

/// While the last pass has nothing to do, the one below it draws the picture itself.
#[test]
fn the_last_pass_can_rest() {
    let Some(context) = context() else { return };
    let two = package(&[
        (
            "shader.toml",
            "[shader]\nname = 'two'\n[[parameter]]\nname = 'noise'\ntype = 'float'\ndefault = 0.0\n\
             [[parameter]]\nname = 'dim'\ntype = 'float'\ndefault = 0.0\n\
             [[pass]]\nname = 'half'\nsource = 'half.wgsl'\n\
             [[pass]]\nsource = 'top.wgsl'\ninputs = ['half']\nwhen = ['noise|dim']",
        ),
        (
            "half.wgsl",
            "fn effect(pixel: FxPixel) -> vec4<f32> {
                return textureLoad(composition, vec2<i32>(pixel.position), 0) * 0.5;
            }",
        ),
        (
            "top.wgsl",
            "fn effect(pixel: FxPixel) -> vec4<f32> { return vec4<f32>(params.noise, params.dim, 0.0, 1.0); }",
        ),
    ]);
    let picture = pattern(SIZE);
    let mut scene = Scene::new(&context, SIZE, &picture);
    let mut effects = [Layered::new(&context, 1, &two)];
    let shown = scene.pixels(&[(window(SIZE), &effects)], &at(0));
    for (drawn, given) in shown.iter().zip(&picture) {
        assert!(drawn.abs_diff(given / 2) <= 1);
    }
    let on = [("dim".to_owned(), RawValue::Number(1.0))].into();
    let problems = effects[0].values.apply(&two.manifest.parameters, &on);
    assert!(problems.is_empty());
    let shown = scene.pixels(&[(window(SIZE), &effects)], &at(1));
    assert_eq!(shown[..4], [0, 255, 0, 255]);
}

/// The monitor, with and without what its manifest says about how far passes reach and when
/// they settle: redrawing little shows what redrawing everything shows, also once it is drawn
/// lighter.
#[test]
fn the_monitor_is_the_same_whether_parts_or_all_of_it_are_drawn() {
    // Larger than what the glass reaches around a change.
    const LARGE: [u32; 2] = [640, 400];
    let Some(context) = context() else { return };
    let folder = Path::new(env!("CARGO_MANIFEST_DIR")).join("../render-shaders/shaders/crt");
    let mut files: BTreeMap<String, Vec<u8>> = std::fs::read_dir(folder)
        .expect("the monitor")
        .flatten()
        .map(|file| {
            let name = file.file_name().to_string_lossy().into_owned();
            (name, std::fs::read(file.path()).expect("a file"))
        })
        .collect();
    let load = |files: &BTreeMap<String, Vec<u8>>| {
        let package = ShaderPackage::from_files(files, Origin::Memory, &Limits::default());
        Arc::new(package.unwrap_or_else(|error| panic!("{error}")))
    };
    let little = load(&files);
    let manifest = String::from_utf8(files["shader.toml"].clone()).expect("text");
    let hints = ["reach", "warped", "settle_ms"];
    let bare: Vec<&str> = manifest
        .lines()
        .filter(|line| !hints.iter().any(|hint| line.starts_with(hint)))
        .collect();
    assert!(bare.len() + 10 < manifest.lines().count());
    files.insert("shader.toml".into(), bare.join("\n").into_bytes());
    let all = load(&files);
    // What burned in comes in strips.
    let without: BTreeMap<_, _> = [("burn_in".to_owned(), RawValue::Number(0.0))].into();
    for preset in little.manifest.presets.keys() {
        let mut picture = pattern(LARGE);
        let mut scenes = [&little, &all].map(|package| {
            let mut effect = Layered::with(&context, 1, package, Some(preset));
            let _ = effect.values.apply(&package.manifest.parameters, &without);
            let mut scene = Scene::new(&context, LARGE, &picture);
            // Each would change to pipelines that round differently at a moment of its own.
            scene.graph.set_tuning(false);
            (scene, [effect])
        });
        for frame in 0..55_u16 {
            let rect = match frame {
                3 | 9 | 14 => Rect::new(u32::from(frame) * 9 + 200, 180, 9, 17),
                45 | 48 => Rect::new(u32::from(frame) * 9 - 150, 180, 9, 17),
                20 => Rect::new(0, 0, 20, 9),
                21 => Rect::new(630, 300, 10, 10),
                _ => Rect::default(),
            };
            let damage = Region::from(rect);
            let mut drawn = scenes.iter_mut().map(|(scene, effects)| {
                effects[0].lighter = frame >= 40;
                let mut own = picture.clone();
                change(&context, scene, &mut own, rect);
                let chains = [(window(LARGE), &effects[..])];
                let shown = scene.frame(&chains, &at(frame), &damage).expect("effects");
                (own, read(&context, &shown.texture))
            });
            let (own, one) = drawn.next().expect("two");
            let (_, other) = drawn.next().expect("two");
            drop(drawn);
            let most = one.iter().zip(&other).map(|(a, b)| a.abs_diff(*b)).max();
            assert!(most <= Some(1), "{preset}, frame {frame}: {most:?} apart");
            picture = own;
        }
    }
}

/// After a while the values are built into the passes, which draws the same.
#[test]
fn passes_with_their_values_built_in_draw_the_same() {
    let Some(context) = context() else { return };
    let monitor = builtin::load("crt").expect("built in").expect("valid");
    let monitor = Arc::new(monitor);
    let picture = pattern(SIZE);
    for preset in ["amber", "off-axis", "vt220"] {
        let effects = [Layered::with(&context, 1, &monitor, Some(preset))];
        let chains = [(window(SIZE), &effects[..])];
        let mut scene = Scene::new(&context, SIZE, &picture);
        let started = Instant::now();
        let mut frame = 0;
        while !scene.graph.is_tuned(KEY) {
            assert!(started.elapsed() < Duration::from_secs(120), "never built");
            // A look that rests runs no pass, and nothing would be built for it.
            scene.frame(&chains, &at(frame), &Region::from(Rect::of_size(SIZE)));
            frame = (frame + 1).min(900);
        }
        let mut moment = at(1000);
        moment.time_delta = 5.0;
        let tuned = scene.pixels(&chains, &moment);
        let fresh = Scene::new(&context, SIZE, &picture).pixels(&chains, &moment);
        let apart = tuned.iter().zip(&fresh).map(|(a, b)| a.abs_diff(*b));
        let sum: usize = apart.clone().map(usize::from).sum();
        assert!(
            apart.max() <= Some(8) && sum < tuned.len() / 4,
            "{preset}: {sum}"
        );
    }
}
