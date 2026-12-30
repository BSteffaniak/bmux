//! How many of the display's frames shaders that follow it can have.

use std::time::{Duration, Instant};

/// Nothing goes slower than this many frames a second for being expensive.
const SLOWEST: Duration = Duration::from_micros(1_000_000 / 30);
/// More than this part of the time a frame has, and every frame is too often: the rest is for
/// text, other programs and the desktop.
const MUCH: f32 = 0.7;
/// So little that more frames are no trouble.
const LITTLE: f32 = 0.5;
/// How long one rate is kept at least. Changing it often would show.
const HOLD: Duration = Duration::from_secs(2);
/// Weight of a new time in the average.
const FRESH: f32 = 0.1;

/// Keeps shaders that move at the display's rate to every frame of it, or to every second or
/// third, whichever the GPU can do: frames an even time apart look smooth, others do not.
#[derive(Debug, Clone, Copy, Default)]
pub struct Pace {
    /// Of the display's frames, one in so many; 0 before the first.
    every: u32,
    since: Option<Instant>,
    /// Average seconds of GPU time of a frame.
    cost: Option<f32>,
}

impl Pace {
    /// Begins again, for other shaders or another size.
    pub fn restart(&mut self) {
        *self = Self::default();
    }

    /// Takes in what a frame cost, if that is known.
    pub fn cost(&mut self, cost: Option<Duration>) {
        let Some(cost) = cost.map(|cost| cost.as_secs_f32()) else {
            return;
        };
        self.cost = Some(
            self.cost
                .map_or(cost, |average| (cost - average).mul_add(FRESH, average)),
        );
    }

    /// The time from one frame to the next, where the display shows one for `frame`.
    pub fn interval(&mut self, frame: Duration, now: Instant) -> Duration {
        let frame = frame.max(Duration::from_millis(1));
        // The most that does not go below the slowest rate, give or take a display that is not
        // quite at a round one.
        let most = (SLOWEST.as_secs_f32() / frame.as_secs_f32() + 0.1).clamp(1.0, 16.0);
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // From 1 to 16.
        let most = most as u32;
        // Where the GPU's work cannot be timed, the rate that nearly any of them can do.
        let Some(cost) = self.cost else {
            return frame * most;
        };
        let part = |every: u32| cost / (frame * every).as_secs_f32();
        let enough = |limit: f32| {
            (1..most)
                .find(|every| part(*every) <= limit)
                .unwrap_or(most)
        };
        let held = self
            .since
            .is_some_and(|since| now.saturating_duration_since(since) < HOLD);
        let every = match self.every {
            0 => enough(LITTLE),
            _ if held => self.every.min(most),
            every if every > most || part(every) > MUCH => enough(MUCH),
            every => every.min(enough(LITTLE)),
        };
        if every != self.every {
            self.every = every;
            self.since = Some(now);
        }
        frame * every
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn hertz(rate: u64) -> Duration {
        Duration::from_nanos(1_000_000_000 / rate)
    }

    fn settled(display: u64, cost_ms: f32) -> u128 {
        let mut pace = Pace::default();
        pace.cost(Some(Duration::from_secs_f32(cost_ms / 1_000.0)));
        let interval = pace.interval(hertz(display), Instant::now());
        1_000_000_000 / interval.as_nanos()
    }

    #[test]
    fn it_is_the_displays_rate_or_an_even_part_of_it() {
        assert_eq!(settled(60, 1.0), 60);
        assert_eq!(settled(60, 8.0), 60);
        assert_eq!(settled(60, 12.0), 30);
        assert_eq!(settled(144, 5.0), 72);
        assert_eq!(settled(240, 5.0), 80);
        // Never below 30, or the display's own.
        assert_eq!(settled(60, 200.0), 30);
        assert_eq!(settled(144, 200.0), 36);
        assert_eq!(settled(24, 200.0), 24);
        // Not known: a safe one.
        assert_eq!(
            Pace::default().interval(hertz(60), Instant::now()),
            hertz(60) * 2
        );
    }

    #[test]
    fn it_changes_seldom_and_not_back_and_forth() {
        let mut pace = Pace::default();
        let start = Instant::now();
        let mut rates = Vec::new();
        // Half a minute near the limit, then a heavy one, then a light one.
        for frame in 0..5_400_u32 {
            let cost = match frame {
                0..1_800 => {
                    if frame % 2 == 0 {
                        11.0
                    } else {
                        9.0
                    }
                }
                1_800..3_600 => 14.0,
                _ => 3.0,
            };
            pace.cost(Some(Duration::from_secs_f32(cost / 1_000.0)));
            let every = pace
                .interval(hertz(60), start + hertz(60) * frame)
                .as_nanos();
            if rates.last() != Some(&every) {
                rates.push(every);
            }
        }
        assert!(rates.len() <= 4, "{rates:?}");
        assert_eq!(rates.last(), Some(&hertz(60).as_nanos()));
        assert!(rates.contains(&(hertz(60) * 2).as_nanos()));
    }
}
