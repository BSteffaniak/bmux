//! How long each step of opening a window took, printed with `BTERM_STARTUP_TIMING=1`: one
//! `bterm_startup` line per step, in milliseconds since the program began.
use std::{
    sync::{Mutex, OnceLock, PoisonError},
    time::Instant,
};

struct Timeline {
    began: Instant,
    seen: Mutex<Vec<&'static str>>,
}

static TIMELINE: OnceLock<Option<Timeline>> = OnceLock::new();

/// Count from now. Without this, or unless asked for, nothing is measured.
pub(crate) fn begin() {
    TIMELINE.get_or_init(|| {
        std::env::var_os("BTERM_STARTUP_TIMING")
            .is_some_and(|value| value == "1")
            .then(|| Timeline {
                began: Instant::now(),
                seen: Mutex::default(),
            })
    });
}

/// The first time `step` is reached, print when.
pub(crate) fn mark(step: &'static str) {
    if let Some(Some(timeline)) = TIMELINE.get()
        && let Some(line) = timeline.reached(step)
    {
        eprintln!("{line}");
    }
}

impl Timeline {
    fn reached(&self, step: &'static str) -> Option<String> {
        let elapsed = self.began.elapsed();
        let mut seen = self.seen.lock().unwrap_or_else(PoisonError::into_inner);
        if seen.contains(&step) {
            return None;
        }
        seen.push(step);
        Some(format!(
            "bterm_startup {step} ms={:.1}",
            elapsed.as_secs_f64() * 1000.0
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_step_is_reported_once() {
        let timeline = Timeline {
            began: Instant::now(),
            seen: Mutex::default(),
        };
        let line = timeline.reached("first_frame").unwrap();
        assert!(line.starts_with("bterm_startup first_frame ms="), "{line}");
        assert_eq!(timeline.reached("first_frame"), None);
        assert!(timeline.reached("window").is_some());
    }
}
