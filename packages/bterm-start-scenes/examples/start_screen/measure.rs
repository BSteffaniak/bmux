//! How long the frames of each scene take, at rest and while going from card to card.

use std::time::{Duration, Instant};

use bmux_gpu::{ContextOptions, GpuContext, wgpu};
use bterm_start_scenes::{Gesture, SCENE_COUNT, Scenes, Space};

const FRAME: f32 = 1.0 / 120.0;
/// A frame that takes longer misses its turn on a common display.
const LATE: f32 = 1.0 / 60.0;

/// Print it for a window of `size`. Frames are paced as a display would, so that whatever is
/// made beside them has the time it would have.
pub fn run(size: [u32; 2]) -> Result<(), Box<dyn std::error::Error>> {
    let request = bmux_render_policy::AdapterRequest::default();
    let context = GpuContext::create(&request, &ContextOptions::default(), None)?.context;
    println!(
        "{}, {size:?}, milliseconds: middle, 95th of 100, longest, too late for 60 a second",
        context.summary()
    );
    for scene in 0..SCENE_COUNT {
        let mut screen = crate::sessions::screen(scene);
        let mut scenes = Scenes::new(&context, true);
        let space = Space { size, scale: 2.0 };
        let frames = |scenes: &mut Scenes, screen: &_, count: usize| {
            let mut took = [Vec::new(), Vec::new()];
            for _ in 0..count {
                let began = Instant::now();
                scenes.draw(FRAME, screen, space);
                took[0].push(began.elapsed());
                let _ = context.device().poll(wgpu::PollType::wait_indefinitely());
                took[1].push(began.elapsed());
                std::thread::sleep(Duration::from_secs_f32(FRAME).saturating_sub(began.elapsed()));
            }
            took
        };
        let mut told = vec![("arrival", frames(&mut scenes, &screen, 240))];
        told.push(("at rest", frames(&mut scenes, &screen, 120)));
        let mut all = [Vec::new(), Vec::new()];
        let count = screen.cards().count();
        for step in 0..2 * (count - 1) {
            let there = step < count - 1;
            let gesture = if there { Gesture::Down } else { Gesture::Up };
            let before = screen.selected();
            scenes.gesture(gesture, &mut screen);
            if screen.selected() == before {
                scenes.gesture(
                    if there { Gesture::Right } else { Gesture::Left },
                    &mut screen,
                );
            }
            let [one, both] = frames(&mut scenes, &screen, 50);
            all[0].extend(one);
            all[1].extend(both);
        }
        told.push(("between cards", all));
        println!("scene {scene}");
        for (what, [one, both]) in told {
            println!(
                "  {what:14} processor {}   until shown {}",
                spread(one),
                spread(both)
            );
        }
    }
    Ok(())
}

fn spread(mut took: Vec<Duration>) -> String {
    took.sort_unstable();
    let at = |part: usize| took[(took.len() * part / 100).min(took.len() - 1)].as_secs_f32() * 1e3;
    let late = took.iter().filter(|took| took.as_secs_f32() > LATE).count();
    let share = late as f32 / took.len() as f32 * 100.0;
    format!(
        "{:6.1} {:6.1} {:6.1} {share:5.1} %",
        at(50),
        at(95),
        at(100)
    )
}
