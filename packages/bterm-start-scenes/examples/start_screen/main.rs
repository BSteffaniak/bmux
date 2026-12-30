//! The start screen with made-up sessions, in a window or, with `--shots DIR`, as pictures.
//!
//! `--short` shows the arrival in brief, `--scene N` begins with
//! another one, `--empty` is the first launch of all, `--size WxH` sets the size of the pictures.

mod sessions;
mod shots;
mod window;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    let value = |name: &str| {
        let at = arguments.iter().position(|argument| argument == name)?;
        arguments.get(at + 1)
    };
    let short = arguments.iter().any(|argument| argument == "--short");
    let scene = value("--scene")
        .and_then(|scene| scene.parse().ok())
        .unwrap_or(0);
    if let Some(directory) = value("--shots") {
        let size = value("--size").and_then(|size| {
            let (width, height) = size.split_once('x')?;
            Some([width.parse().ok()?, height.parse().ok()?])
        });
        return shots::take(
            directory.as_ref(),
            size.unwrap_or([2560, 1600]),
            scene,
            short,
        );
    }
    window::open(scene, short)
}
