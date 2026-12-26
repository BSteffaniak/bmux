//! Files beside the segments of a rolling recording, through which the server that records and
//! cuts it and the clients that write its display tracks work together:
//!
//! - `segments.lock`: whoever reads the segments holds a shared lock on it. Old segments are
//!   removed only under an exclusive one, so a cut never loses the segments it reads.
//! - `display-<client>.lock`: a client holds an exclusive lock on it while it writes its track.
//! - `display-<client>.clock`: the instant up to which that track is on disk, as a
//!   [`DisplayTrackClock`]. It is replaced as a whole.

use std::fmt;
use std::str::FromStr;
use switchy_uuid::Uuid;

/// Locked shared by readers of a recording's segments, exclusively by who removes old ones.
pub const SEGMENTS_LOCK_FILE_NAME: &str = "segments.lock";

/// The file a client holds locked while it writes its display track.
#[must_use]
pub fn display_lock_file_name(client_id: Uuid) -> String {
    format!("display-{client_id}.lock")
}

/// The file that says up to when a client's display track is on disk.
#[must_use]
pub fn display_clock_file_name(client_id: Uuid) -> String {
    format!("display-{client_id}.clock")
}

/// The client whose display lock is named `name`.
#[must_use]
pub fn display_lock_client(name: &str) -> Option<Uuid> {
    name.strip_prefix("display-")?
        .strip_suffix(".lock")?
        .parse()
        .ok()
}

/// One instant on both clocks of a display track: its own monotonic one, which its frames carry,
/// and the wall clock, which recorded events carry. Every frame before it is on disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DisplayTrackClock {
    pub mono_ns: u64,
    pub wall_epoch_ns: u64,
}

impl fmt::Display for DisplayTrackClock {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "{} {}", self.mono_ns, self.wall_epoch_ns)
    }
}

/// The text is not a [`DisplayTrackClock`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvalidDisplayTrackClock;

impl fmt::Display for InvalidDisplayTrackClock {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("not a display track clock")
    }
}

impl std::error::Error for InvalidDisplayTrackClock {}

impl FromStr for DisplayTrackClock {
    type Err = InvalidDisplayTrackClock;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let (mono, wall) = text
            .trim_end()
            .split_once(' ')
            .ok_or(InvalidDisplayTrackClock)?;
        Ok(Self {
            mono_ns: mono.parse().map_err(|_| InvalidDisplayTrackClock)?,
            wall_epoch_ns: wall.parse().map_err(|_| InvalidDisplayTrackClock)?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_clock_reads_back_and_other_text_is_refused() {
        let clock = DisplayTrackClock {
            mono_ns: 12,
            wall_epoch_ns: 1_790_000_000_000_000_000,
        };
        assert_eq!(clock.to_string().parse(), Ok(clock));
        for text in ["", "12", "12 x", "x 12", "1 2 3"] {
            assert_eq!(
                text.parse::<DisplayTrackClock>(),
                Err(InvalidDisplayTrackClock),
                "{text:?}"
            );
        }
    }

    #[test]
    fn a_lock_names_its_client() {
        let client = Uuid::from_u128(7);
        assert_eq!(
            display_lock_client(&display_lock_file_name(client)),
            Some(client)
        );
        assert_eq!(display_lock_client(&display_clock_file_name(client)), None);
        assert_eq!(display_lock_client("display-x.lock"), None);
    }
}
