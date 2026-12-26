//! What runs in each pane's terminal foreground, kept as state.
//!
//! A terminal tells nobody when its foreground process group changes, but
//! asking it (`tcgetpgrp`) costs one system call. So each pane's foreground
//! is looked at again whenever something the pane did may have changed it
//! (its output, which includes the shell's command and prompt marks), at
//! most every [`MIN_INTERVAL`], and at least every [`REFRESH_INTERVAL`] for
//! programs that run silently. A group that stays the same is not read
//! again until that refresh, or until its leader exits or runs another
//! program where the platform tells (`watch_process`); a new one is read
//! through the platform's per-group listing. Readers take the retained state, so a listing never
//! waits on the operating system and never mistakes a read that failed for a
//! job that ended: that pane's foreground is [`Foreground::Unknown`].

use std::time::Duration;

use switchy_thread::sync::Arc;
use switchy_thread::sync::atomic::{AtomicBool, AtomicU8, Ordering};

use crate::platform::{ProcessEntry, Unobservable};

/// The least time between two looks at the panes' foregrounds: output in a
/// burst asks once per this, not once per chunk.
pub(crate) const MIN_INTERVAL: Duration = Duration::from_millis(100);
/// Every pane's foreground is looked at, and a job's commands read again, at
/// least this often.
pub(crate) const REFRESH_INTERVAL: Duration = Duration::from_secs(1);

/// How many refreshes after its last output a pane counts as active: the first
/// can come between a command's echo and the command.
const ACTIVE_REFRESHES: u8 = 2;

/// What runs in a pane's terminal foreground.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) enum Foreground {
    /// The pane's shell, or nothing running.
    #[default]
    Shell,
    /// A job: the foreground process group's command lines, leader first.
    Job { group: i32, commands: Vec<String> },
    /// The terminal or its foreground group could not be observed.
    Unknown,
}

/// A pane's retained foreground and the requests to look at it again.
pub(crate) struct PaneForeground {
    wake: Arc<switchy_async::sync::Notify>,
    requested: AtomicBool,
    /// The job's leader exited or ran another program: read its group again.
    reread: AtomicBool,
    /// For how many refreshes the pane still counts as active.
    active: AtomicU8,
    record: switchy_thread::sync::Mutex<(u64, Foreground)>,
}

/// Wakes the observer of this runtime's panes (see [`crate::run_shared`]).
enum ForegroundWake {}

/// The observer's wake: one per process natively, one per simulated run.
pub(crate) fn wake() -> Arc<switchy_async::sync::Notify> {
    crate::run_shared::run_shared::<ForegroundWake, _>(switchy_async::sync::Notify::new)
}

impl PaneForeground {
    #[must_use]
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            wake: wake(),
            requested: AtomicBool::new(true),
            reread: AtomicBool::new(false),
            active: AtomicU8::new(ACTIVE_REFRESHES),
            record: switchy_thread::sync::Mutex::new((0, Foreground::Shell)),
        })
    }

    /// Something the pane did may have changed its foreground: look again.
    pub(crate) fn request(&self) {
        self.active.store(ACTIVE_REFRESHES, Ordering::Release);
        if !self.requested.swap(true, Ordering::AcqRel) {
            self.wake.notify_one();
        }
    }

    /// The job's leader exited or ran another program: look again, and read
    /// its group although the group is unchanged.
    pub(crate) fn request_reread(&self) {
        self.reread.store(true, Ordering::Release);
        self.request();
    }

    /// Whether the job's group should be read again although unchanged;
    /// clears it.
    pub(crate) fn take_reread(&self) -> bool {
        self.reread.swap(false, Ordering::AcqRel)
    }

    /// Whether the pane did something lately; asked once per refresh.
    pub(crate) fn take_active(&self) -> bool {
        self.active
            .try_update(Ordering::AcqRel, Ordering::Acquire, |left| {
                left.checked_sub(1)
            })
            .is_ok()
    }

    /// Whether a look was requested since the last one; clears the request.
    pub(crate) fn take_request(&self) -> bool {
        self.requested.swap(false, Ordering::AcqRel)
    }

    /// The foreground, and its revision: it changes whenever the foreground
    /// does.
    #[must_use]
    pub(crate) fn current(&self) -> (u64, Foreground) {
        self.record
            .lock()
            .map_or((0, Foreground::Unknown), |record| record.clone())
    }

    /// Take `foreground` as current. Returns whether it changed.
    pub(crate) fn set(&self, foreground: Foreground) -> bool {
        let Ok(mut record) = self.record.lock() else {
            return false;
        };
        if record.1 == foreground {
            return false;
        }
        record.0 = record.0.wrapping_add(1);
        record.1 = foreground;
        true
    }
}

/// What a pane's terminal shows now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Terminal {
    /// The terminal's foreground process group, `None` when it cannot be read.
    pub(crate) group: Option<i32>,
    /// The pane shell's own group.
    pub(crate) own_group: Option<i32>,
    /// The pane runs a launched program, whose group is its job.
    pub(crate) launched: bool,
}

/// The foreground after `previous`, given what the terminal shows. With
/// `refresh`, a job whose group is unchanged has its commands read again;
/// otherwise it is kept as it was. `members` lists a group's processes and
/// `commands` turns them into the job's command lines.
pub(crate) fn next(
    previous: &Foreground,
    terminal: Terminal,
    refresh: bool,
    members: impl FnOnce(i32) -> Result<Vec<ProcessEntry>, Unobservable>,
    commands: impl FnOnce(&[ProcessEntry], i32) -> Vec<String>,
) -> Foreground {
    let Some(group) = terminal.group.filter(|group| *group > 0) else {
        return Foreground::Unknown;
    };
    if !terminal.launched && terminal.own_group == Some(group) {
        return Foreground::Shell;
    }
    if !refresh
        && let Foreground::Job { group: known, .. } = previous
        && *known == group
    {
        return previous.clone();
    }
    match members(group) {
        Err(Unobservable) => Foreground::Unknown,
        Ok(entries) => {
            let commands = commands(&entries, group);
            if commands.is_empty() {
                Foreground::Shell
            } else {
                Foreground::Job { group, commands }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(pid: u32, group: i32, command: &str) -> ProcessEntry {
        ProcessEntry {
            pid,
            pgid: group,
            state: "S".into(),
            command: command.into(),
        }
    }

    fn commands(entries: &[ProcessEntry], group: i32) -> Vec<String> {
        entries
            .iter()
            .filter(|entry| entry.pgid == group)
            .map(|entry| entry.command.clone())
            .collect()
    }

    fn job(group: i32, command: &str) -> Foreground {
        Foreground::Job {
            group,
            commands: vec![command.into()],
        }
    }

    const SHELL: Terminal = Terminal {
        group: Some(10),
        own_group: Some(10),
        launched: false,
    };

    fn running(group: i32) -> Terminal {
        Terminal {
            group: Some(group),
            ..SHELL
        }
    }

    #[test]
    fn the_shells_own_group_runs_nothing_and_another_group_is_a_job() {
        let unread = |_| -> Result<Vec<ProcessEntry>, Unobservable> {
            panic!("the shell's group is not read")
        };
        assert_eq!(
            next(&Foreground::Unknown, SHELL, true, unread, commands),
            Foreground::Shell
        );
        assert_eq!(
            next(
                &Foreground::Shell,
                running(20),
                false,
                |_| Ok(vec![entry(20, 20, "claude")]),
                commands
            ),
            job(20, "claude")
        );
        // A launched program's group is its job even when it is the pane's own.
        let launched = Terminal {
            launched: true,
            ..SHELL
        };
        assert_eq!(
            next(
                &Foreground::Shell,
                launched,
                false,
                |_| Ok(vec![entry(10, 10, "claude")]),
                commands
            ),
            job(10, "claude")
        );
    }

    /// A job stays the job it was while its group does: through a group that
    /// cannot be read, and until its commands are read again.
    #[test]
    fn an_unobservable_group_is_unknown_and_never_ends_the_job() {
        let claude = job(20, "claude");
        assert_eq!(
            next(&claude, running(20), true, |_| Err(Unobservable), commands),
            Foreground::Unknown
        );
        assert_eq!(
            next(
                &claude,
                Terminal {
                    group: None,
                    ..SHELL
                },
                false,
                |_| Err(Unobservable),
                commands
            ),
            Foreground::Unknown
        );
        let unread = |_| -> Result<Vec<ProcessEntry>, Unobservable> {
            panic!("an unchanged group waits for its refresh")
        };
        assert_eq!(next(&claude, running(20), false, unread, commands), claude);
        // The refresh sees what the job runs now.
        assert_eq!(
            next(
                &claude,
                running(20),
                true,
                |_| Ok(vec![entry(20, 20, "claude --resume")]),
                commands
            ),
            job(20, "claude --resume")
        );
        // A group with no live process left runs nothing.
        assert_eq!(
            next(&claude, running(30), false, |_| Ok(Vec::new()), commands),
            Foreground::Shell
        );
    }

    #[test]
    fn revisions_change_with_the_foreground_and_requests_coalesce() {
        let foreground = PaneForeground::new();
        assert!(foreground.take_request(), "a new pane is looked at");
        assert!(!foreground.take_request());
        foreground.request();
        foreground.request();
        assert!(foreground.take_request());
        assert!(!foreground.take_request());
        assert!(!foreground.take_reread());
        foreground.request_reread();
        assert!(foreground.take_request(), "a reread is a request");
        assert!(foreground.take_reread());
        assert!(!foreground.take_reread());

        for _ in 0..ACTIVE_REFRESHES {
            assert!(foreground.take_active());
        }
        assert!(!foreground.take_active());
        foreground.request();
        assert!(foreground.take_active());

        let (revision, state) = foreground.current();
        assert_eq!(state, Foreground::Shell);
        assert!(!foreground.set(Foreground::Shell));
        assert!(foreground.set(job(20, "claude")));
        assert!(!foreground.set(job(20, "claude")));
        let (next_revision, state) = foreground.current();
        assert_eq!(state, job(20, "claude"));
        assert_ne!(next_revision, revision);
    }
}
