//! What each look of the built-in monitor and each shader written for Ghostty draws, against
//! pictures looked at once.
//!
//! After changing a shader on purpose, look at the new pictures and keep them:
//! `BMUX_BLESS=1 cargo test -p bmux_shader_graph looks`.

use std::path::Path;
use std::sync::Arc;

use bmux_render_shaders::{Catalog, FrameUniforms, Limits, ShaderPackage};

use crate::support::{Layered, Scene, context, window};

const SIZE: [u32; 2] = [160, 100];

/// Lines of something like text in several colours, a filled block and a bar at the bottom.
fn picture() -> Vec<u8> {
    let colors = [
        [230, 230, 230],
        [229, 192, 123],
        [152, 195, 121],
        [224, 108, 117],
        [97, 175, 239],
    ];
    let mut pixels = Vec::new();
    for y in 0..SIZE[1] {
        for x in 0..SIZE[0] {
            let (column, row) = (x / 6, y / 10);
            let stroke = (column * 7 + row * 13 + (x % 6) * 5 + (y % 10) * 3) % 4 == 0;
            let inside = x % 6 < 5 && (2..9).contains(&(y % 10)) && column < 8 + row * 5 % 17;
            let color = if y >= 92 {
                [58, 95, 138]
            } else if (120..140).contains(&x) && (30..60).contains(&y) {
                [255, 255, 255]
            } else if inside && stroke {
                colors[row as usize % colors.len()]
            } else {
                [26, 26, 26]
            };
            pixels.extend([color[0], color[1], color[2], 255]);
        }
    }
    pixels
}

/// What is wrong with `drawn`, kept as `name`; nothing while pictures are being kept.
fn compare(name: &str, drawn: &[u8]) -> Option<String> {
    let folder = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/graph/looks");
    let file = folder.join(format!("{name}.png"));
    if std::env::var_os("BMUX_BLESS").is_some() {
        let bytes = bmux_raster::encode_rgba_png(SIZE[0], SIZE[1], drawn).expect("a picture");
        std::fs::create_dir_all(file.parent().expect("a folder")).expect("made");
        std::fs::write(&file, bytes).expect("written");
        return None;
    }
    let Ok(bytes) = std::fs::read(&file) else {
        return Some(format!("{name}: no picture is kept"));
    };
    let kept = bmux_raster::decode(&bytes, SIZE[0], SIZE[1], 1 << 20).expect("a picture");
    // Drivers round differently: a little everywhere, or a lot in a few places at an edge.
    let apart = drawn.iter().zip(&kept.rgba).map(|(a, b)| a.abs_diff(*b));
    let far = apart.clone().filter(|by| *by > 16).count();
    let sum: usize = apart.map(usize::from).sum();
    (far * 200 > drawn.len() || sum > drawn.len() * 2)
        .then(|| format!("{name}: {far} values far off, {sum} in all"))
}

#[test]
fn the_monitors_look_as_they_did() {
    let Some(context) = context() else { return };
    let package = Catalog::default().load("crt").expect("built in");
    let package = Arc::new(package);
    let mut wrong = Vec::new();
    for preset in package.manifest.presets.keys() {
        let effect = [Layered::with(&context, 1, &package, Some(preset))];
        let mut scene = Scene::new(&context, SIZE, &picture());
        let mut drawn = Vec::new();
        for frame in 0..8_u8 {
            let uniforms = FrameUniforms {
                time: f32::from(frame) / 30.0,
                time_delta: 1.0 / 30.0,
                frame: frame.into(),
                ..FrameUniforms::default()
            };
            drawn = scene.pixels(&[(window(SIZE), &effect)], &uniforms);
        }
        wrong.extend(compare(preset, &drawn));
    }
    assert_eq!(wrong, [""; 0], "look at them, then keep them: BMUX_BLESS=1");
}

/// Shaders other people wrote for Ghostty, unchanged: some show the cursor jumping, some only
/// typing, and some only a change of its shape.
#[test]
fn ghostty_shaders_look_as_they_did() {
    let Some(context) = context() else { return };
    let happened = |cursor, previous_cursor| FrameUniforms {
        time: 1.0,
        cursor,
        previous_cursor,
        cursor_color: [1.0; 4],
        previous_cursor_color: [1.0; 4],
        cursor_visible: 1,
        cursor_change_time: 0.93,
        ..FrameUniforms::default()
    };
    let moments = [
        happened([100.0, 70.0, 6.0, 10.0], [20.0, 20.0, 6.0, 10.0]),
        happened([36.0, 40.0, 6.0, 10.0], [30.0, 40.0, 6.0, 10.0]),
        happened([60.0, 60.0, 6.0, 10.0], [60.0, 60.0, 1.0, 10.0]),
    ];
    let corpus = Path::new(env!("CARGO_MANIFEST_DIR")).join("../render-shaders/tests/ghostty");
    let folders = std::fs::read_dir(corpus).expect("the corpus").flatten();
    let files = folders.filter_map(|author| std::fs::read_dir(author.path()).ok());
    let mut wrong = Vec::new();
    let mut count = 0;
    for file in files.flat_map(Iterator::flatten).map(|file| file.path()) {
        if file.extension().is_none_or(|kind| kind != "glsl") {
            continue;
        }
        let package = ShaderPackage::load(&file, &Limits::default());
        let package = Arc::new(package.unwrap_or_else(|error| panic!("{error}")));
        let effects = [Layered::new(&context, 1, &package)];
        let mut scene = Scene::new(&context, SIZE, &picture());
        let name = file.file_stem().expect("a name").to_string_lossy();
        let drawn = moments
            .iter()
            .map(|moment| scene.pixels(&[(window(SIZE), &effects)], moment))
            .find(|drawn| {
                let apart = drawn.iter().zip(picture()).map(|(a, b)| a.abs_diff(b));
                apart.filter(|by| *by > 8).count() > 20
            });
        match drawn {
            Some(drawn) => wrong.extend(compare(&format!("ghostty/{name}"), &drawn)),
            None => wrong.push(format!("{name} never shows its effect")),
        }
        count += 1;
    }
    assert_eq!(wrong, [""; 0], "look at them, then keep them: BMUX_BLESS=1");
    assert_eq!(count, 16);
}
