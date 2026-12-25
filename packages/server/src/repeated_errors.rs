//! Which of a connection's request errors to log: the first of each kind, then
//! how often it was repeated, once a minute at most.

use std::collections::BTreeMap;
// simulation-safe: only names the type; the caller reads the clock
use std::time::{Duration, Instant};

/// How long repeats of an error are only counted after it was logged.
const LOG_INTERVAL: Duration = Duration::from_secs(60);

/// Kinds of errors told apart per connection. Those beyond count as one, so
/// neither memory nor the log grows with the names a client makes up.
const MAX_KINDS: usize = 32;

/// What makes two errors the same. The message is not part of it: it may name
/// something else each time.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct RequestError {
    pub request: &'static str,
    pub interface_id: String,
    pub operation: String,
    pub code: String,
}

impl RequestError {
    /// Stands for the kinds that are not told apart.
    const fn other() -> Self {
        Self {
            request: "other",
            interface_id: String::new(),
            operation: String::new(),
            code: String::new(),
        }
    }
}

#[derive(Debug)]
struct Logged {
    at: Instant,
    /// Repeats since then.
    repeated: u64,
}

/// The errors of one connection's requests.
#[derive(Debug, Default)]
pub struct RepeatedErrors {
    logged: BTreeMap<RequestError, Logged>,
}

impl RepeatedErrors {
    /// A request failed with `error` at `now`. Returns whether to log it: with
    /// how many repeats were not logged since the last time.
    pub fn note(&mut self, error: &RequestError, now: Instant) -> Option<u64> {
        let other;
        let error = if self.logged.len() < MAX_KINDS || self.logged.contains_key(error) {
            error
        } else {
            other = RequestError::other();
            &other
        };
        let Some(logged) = self.logged.get_mut(error) else {
            let first = Logged {
                at: now,
                repeated: 0,
            };
            self.logged.insert(error.clone(), first);
            return Some(0);
        };
        if now.saturating_duration_since(logged.at) < LOG_INTERVAL {
            logged.repeated = logged.repeated.saturating_add(1);
            return None;
        }
        logged.at = now;
        Some(core::mem::take(&mut logged.repeated))
    }

    /// The errors repeated since they were last logged, and how often. Forgets
    /// all errors.
    pub fn take_unreported(&mut self) -> impl Iterator<Item = (RequestError, u64)> + use<> {
        core::mem::take(&mut self.logged)
            .into_iter()
            .map(|(error, logged)| (error, logged.repeated))
            .filter(|(_, repeated)| *repeated > 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn error(operation: &str) -> RequestError {
        RequestError {
            request: "invoke_service",
            interface_id: "interface/v1".to_owned(),
            operation: operation.to_owned(),
            code: "Internal".to_owned(),
        }
    }

    #[test]
    fn a_repeated_error_is_logged_once_a_minute_with_its_count() {
        let start = switchy_time::instant_now();
        let mut errors = RepeatedErrors::default();
        // Fifty a second for three minutes.
        let logged: Vec<_> = (0..3 * 60 * 50_u32)
            .filter_map(|count| {
                errors.note(&error("read"), start + count * Duration::from_millis(20))
            })
            .collect();
        assert_eq!(logged, [0, 2999, 2999]);
        let left: Vec<_> = errors.take_unreported().collect();
        assert_eq!(left, [(error("read"), 2999)]);
        assert_eq!(errors.take_unreported().count(), 0);
    }

    #[test]
    fn different_errors_are_logged_each() {
        let now = switchy_time::instant_now();
        let mut errors = RepeatedErrors::default();
        let mut refused = error("read");
        refused.code = "PermissionDenied".to_owned();
        assert_eq!(errors.note(&error("read"), now), Some(0));
        assert_eq!(errors.note(&error("write"), now), Some(0));
        assert_eq!(errors.note(&refused, now), Some(0));
        assert_eq!(errors.note(&error("read"), now), None);
        // Nothing is left to say of those that were not repeated.
        let left: Vec<_> = errors.take_unreported().collect();
        assert_eq!(left, [(error("read"), 1)]);
    }

    #[test]
    fn made_up_names_neither_fill_the_table_nor_the_log() {
        let now = switchy_time::instant_now();
        let mut errors = RepeatedErrors::default();
        let logged = (0..10_000)
            .filter(|number| errors.note(&error(&number.to_string()), now).is_some())
            .count();
        assert_eq!(logged, MAX_KINDS + 1);
        assert_eq!(errors.logged.len(), MAX_KINDS + 1);
        // Those told apart still are.
        assert_eq!(errors.note(&error("0"), now + LOG_INTERVAL), Some(0));
        let left: Vec<_> = errors.take_unreported().collect();
        assert_eq!(left, [(RequestError::other(), 10_000 - 32 - 1)]);
    }
}
