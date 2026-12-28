//! When the next part of a large image goes to the terminal, and how large it is.
//!
//! A part goes once the terminal has taken everything before it, or right behind a frame. While
//! it is being written a frame waits, so text waits for one part at most. A part's size follows
//! how fast the terminal takes them, for that to be a few milliseconds.

use std::time::{Duration, Instant};

use bmux_attach_pipeline::frame_presenter::FramePresenter;

/// About one chunk of a Kitty transmission: a part is never less.
const MIN_PART: usize = 4 * 1024;
const MAX_PART: usize = 256 * 1024;
/// How long the terminal should take over a part.
const PART_TIME: Duration = Duration::from_millis(4);

pub(super) struct ImageParts {
    length: usize,
    part: Vec<u8>,
    /// When the last part was handed over, while the terminal may still be taking it.
    handed_over: Option<Instant>,
    /// A frame was written after the last part.
    frame_written: bool,
}

impl Default for ImageParts {
    fn default() -> Self {
        Self {
            length: 32 * 1024,
            part: Vec::new(),
            handed_over: None,
            frame_written: false,
        }
    }
}

impl ImageParts {
    pub(super) const fn frame_written(&mut self) {
        self.frame_written = true;
    }

    /// The next part to write, if its turn has come. `backlogged` is whether the terminal is
    /// still taking what was written before.
    pub(super) fn next(
        &mut self,
        presenter: &mut FramePresenter,
        now: Instant,
        backlogged: bool,
    ) -> Option<&[u8]> {
        if !backlogged && let Some(handed_over) = self.handed_over.take() {
            self.taken_in(now.saturating_duration_since(handed_over));
        }
        // Behind a frame even if the terminal is slow to take it: frames that follow each other
        // closely would otherwise keep the image waiting.
        if backlogged && !std::mem::take(&mut self.frame_written) {
            return None;
        }
        self.frame_written = false;
        self.part.clear();
        presenter.write_image_part(&mut self.part, self.length);
        self.handed_over = Some(now);
        Some(&self.part)
    }

    /// The terminal took the last part in `time`.
    fn taken_in(&mut self, time: Duration) {
        if time > PART_TIME * 2 {
            self.length = (self.length / 2).max(MIN_PART);
        } else if time < PART_TIME / 2 {
            self.length = (self.length * 2).min(MAX_PART);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// While the terminal takes a part, no other one follows, except behind a frame: text waits
    /// for one part at most, and frames that follow each other closely do not stop the image.
    #[test]
    fn one_part_goes_between_two_frames() {
        let mut parts = ImageParts::default();
        let mut presenter = FramePresenter::new();
        let now = switchy_time::instant_now();
        let mut goes = |parts: &mut ImageParts, backlogged| {
            parts.next(&mut presenter, now, backlogged).is_some()
        };
        assert!(goes(&mut parts, false));
        for _ in 0..3 {
            assert!(!goes(&mut parts, true));
            parts.frame_written();
            assert!(goes(&mut parts, true));
        }
        assert!(goes(&mut parts, false));
    }

    /// Parts grow for a terminal that takes them quickly and shrink for one that does not.
    #[test]
    fn a_part_takes_a_few_milliseconds() {
        for (bytes_per_ms, length) in [(100_000, MAX_PART), (16_000, 32 * 1024), (100, MIN_PART)] {
            let mut parts = ImageParts::default();
            for _ in 0..10 {
                let time = parts.length * 1000 / bytes_per_ms;
                parts.taken_in(Duration::from_micros(time.try_into().unwrap()));
            }
            assert_eq!(parts.length, length, "{bytes_per_ms} bytes/ms");
        }
    }
}
