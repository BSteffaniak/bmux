//! Pictures of the moments that matter, without a window.

use std::path::Path;
use std::time::{Duration, Instant};

use bmux_gpu::{ContextOptions, GpuContext, ReadbackRing, wgpu};
use bterm_start_scenes::{Gesture, Scenes, Space};

const FRAME: f32 = 1.0 / 60.0;

pub fn take(
    directory: &Path,
    size: [u32; 2],
    scene: usize,
    short: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    std::fs::create_dir_all(directory)?;
    let request = bmux_render_policy::AdapterRequest::default();
    let context = GpuContext::create(&request, &ContextOptions::default(), None)?.context;
    println!("{}", context.summary());
    let mut scenes = Scenes::new(&context, short);
    let mut screen = crate::sessions::screen(scene);
    let space = Space { size, scale: 2.0 };
    let [width, height] = size.map(|side| side as f32);
    let moments: Vec<(&str, f32, Vec<Gesture>)> = vec![
        ("01-cursor", 0.35, vec![]),
        ("02-writes", 0.85, vec![]),
        ("03-name", 1.4, vec![]),
        ("04-dawn", 1.85, vec![]),
        ("05-gathers", 2.3, vec![]),
        ("06-ready", 5.0, vec![]),
        (
            "07-pointer",
            6.0,
            vec![Gesture::Moved([width * 0.63, height * 0.3])],
        ),
        ("08-glides", 6.12, vec![Gesture::Right]),
        ("09-second", 8.0, vec![]),
        ("10-saved", 10.0, vec![Gesture::Right, Gesture::Right]),
        ("11-fresh", 12.0, vec![Gesture::Right, Gesture::Right]),
        ("12-found", 14.0, vec![Gesture::Text("web".into())]),
        (
            "13-peek",
            16.0,
            vec![
                Gesture::Escape,
                Gesture::Left,
                Gesture::Left,
                Gesture::Space(true),
            ],
        ),
        ("14-always", 18.0, vec![Gesture::Space(false)]),
        ("15-dives", 18.15, vec![Gesture::Enter]),
        ("16-deeper", 18.3, vec![]),
        ("17-inside", 20.0, vec![]),
    ];
    // `BTERM_SHOTS` names the moments to take, for a quicker look.
    let wanted = std::env::var("BTERM_SHOTS").unwrap_or_default();
    let taken = |name: &str| wanted.is_empty() || wanted.split(',').any(|part| name.contains(part));
    let last_taken = moments
        .iter()
        .rposition(|(name, ..)| taken(name))
        .unwrap_or(0);
    let mut time = 0.0;
    let mut took = Vec::new();
    for (name, until, gestures) in moments.into_iter().take(last_taken + 1) {
        for gesture in gestures {
            scenes.gesture(gesture, &mut screen);
        }
        let mut last = None;
        while time < until {
            let began = Instant::now();
            last = Some(scenes.draw(FRAME, &screen, space));
            context.device().poll(wgpu::PollType::wait_indefinitely())?;
            took.push(began.elapsed());
            // A picture shows everything, however fast this machine is.
            scenes.finish();
            time += FRAME;
        }
        if let Some(error) = context.take_error() {
            return Err(error.into());
        }
        let Some(shown) = last.filter(|_| taken(name)) else {
            continue;
        };
        let mut ring = ReadbackRing::<1>::new(&context, "start screen");
        let mut encoder = context
            .device()
            .create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
        let ticket = ring
            .copy_texture(&mut encoder, &shown.texture)
            .ok_or("no room to read the picture back")?;
        let submission = context.queue().submit([encoder.finish()]);
        ring.submitted(&ticket, submission);
        let pixels = ring.wait(ticket, Duration::from_secs(10), |read| read.to_vec())?;
        let png = bmux_raster::png::encode_rgba_png(size[0], size[1], &pixels)?;
        std::fs::write(directory.join(format!("{name}.png")), png)?;
    }
    took.sort_unstable();
    println!(
        "{} frames, each waited for: median {:?}, 99th of 100 {:?}, longest {:?}",
        took.len(),
        took[took.len() / 2],
        took[took.len() * 99 / 100],
        took[took.len() - 1]
    );
    Ok(())
}
