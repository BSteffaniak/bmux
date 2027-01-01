//! Which old logs to delete, and which belong to a process that still runs.

use std::io;
use std::path::{Path, PathBuf};
use switchy_fs::sync::{File, OpenOptions};
// simulation-safe: only names the type; every reading is `switchy_time`'s
use std::time::{Duration, SystemTime};

use crate::{DiagnosticLogManifest, MANIFEST_FILE_NAME, shared};

/// A run holds this file in its directory locked for as long as its process
/// lives. The operating system lets go of it when the process ends, however it
/// ends, so unlike a process id it never speaks for a later process.
const LOCK_FILE_NAME: &str = "run.lock";

/// Added to the name of a run directory that is being deleted.
const DELETED_EXTENSION: &str = "deleted";

/// A run directory without a manifest is one that is just being made, or was
/// left half made. It counts as left behind after this long.
const UNFINISHED_AFTER: Duration = Duration::from_hours(24);

/// Where bmux cannot ask whether a process runs, an unlocked run that never
/// ended counts as dead this long after its last write.
#[cfg(any(not(unix), feature = "simulator"))]
const SILENT_AFTER: Duration = Duration::from_hours(30 * 24);

/// What may stay.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    /// `None` keeps logs of any age.
    pub retention: Option<Duration>,
    /// `0` keeps logs of any size.
    pub max_total_bytes: u64,
}

/// The logs that share one limit.
#[derive(Debug, Clone)]
pub enum Scope {
    /// The run directories in `runs_dir`. `own` is this process's, `prefix`
    /// that of its segments.
    Runs {
        runs_dir: PathBuf,
        own: PathBuf,
        prefix: String,
    },
    /// The [`SharedLog`](crate::SharedLog) whose first segment is `first`. It
    /// limits its size itself, so only segments that are too old go.
    File { first: PathBuf },
}

#[derive(Debug)]
struct Candidate {
    path: PathBuf,
    is_dir: bool,
    last_write: SystemTime,
    bytes: u64,
}

/// Take the lock that marks `run_dir` as a live process's. It must be held
/// before the run's manifest exists; see [`is_live`].
///
/// `None` where files cannot be locked. The run then has no lock file, and is
/// known by its process id.
pub fn lock_run(run_dir: &Path) -> Option<File> {
    let path = run_dir.join(LOCK_FILE_NAME);
    let file = open_lock(&path).ok()?;
    if file.try_lock().is_ok() {
        return Some(file);
    }
    let _ = switchy_fs::sync::remove_file(path);
    None
}

/// Delete the logs beyond `limits`, oldest first, and return which single
/// files went.
///
/// `active` names the segment being written. It is asked after the segments
/// were listed, so a segment opened meanwhile is not taken for an old one.
///
/// Waits for other processes that prune the same logs, so call it on a thread
/// that nothing waits for.
pub fn prune(
    scope: &Scope,
    limits: Limits,
    active: impl FnOnce() -> Option<String>,
) -> Vec<PathBuf> {
    if limits.retention.is_none() && limits.max_total_bytes == 0 {
        return Vec::new();
    }
    // Two at once would each delete enough for both. Where files cannot be
    // locked, that is the lesser harm.
    let _turn = open_lock(&scope.lock_path()).and_then(|file| file.lock().map(|()| file));
    let (mut total, mut candidates) = scope.collect(active);
    candidates.sort_by_key(|candidate| candidate.last_write);
    let mut deleted = Vec::new();
    for candidate in candidates {
        let expired = limits
            .retention
            .is_some_and(|retention| older_than(candidate.last_write, retention));
        let too_much = limits.max_total_bytes > 0 && total > limits.max_total_bytes;
        if !expired && !too_much {
            break;
        }
        let removed = if candidate.is_dir {
            delete_run(&candidate.path)
        } else {
            switchy_fs::sync::remove_file(&candidate.path)
        };
        if removed.is_ok() {
            total = total.saturating_sub(candidate.bytes);
            if !candidate.is_dir {
                deleted.push(candidate.path);
            }
        }
    }
    deleted
}

/// Delete the run of a dead process. It is renamed first: if this process is
/// killed halfway, the next one sees that the rest is to go too.
fn delete_run(path: &Path) -> io::Result<()> {
    if is_being_deleted(path) {
        return switchy_fs::sync::remove_dir_all(path);
    }
    let doomed = path.with_added_extension(DELETED_EXTENSION);
    switchy_fs::sync::remove_dir_all(match switchy_fs::sync::rename(path, &doomed) {
        Ok(()) => &doomed,
        Err(_) => path,
    })
}

fn is_being_deleted(path: &Path) -> bool {
    path.extension()
        .is_some_and(|extension| extension == DELETED_EXTENSION)
}

impl Scope {
    fn lock_path(&self) -> PathBuf {
        match self {
            Self::Runs { runs_dir, .. } => runs_dir.with_file_name("prune.lock"),
            // Hidden, so that who looks for segments by their prefix does not
            // find it.
            Self::File { first } => {
                let name = first.file_name().unwrap_or_default().to_string_lossy();
                first.with_file_name(format!(".{name}.prune.lock"))
            }
        }
    }

    /// The size of all logs, and those that may be deleted.
    fn collect(&self, active: impl FnOnce() -> Option<String>) -> (u64, Vec<Candidate>) {
        let mut total = 0_u64;
        let mut candidates = Vec::new();
        match self {
            Self::Runs {
                runs_dir,
                own,
                prefix,
            } => {
                for run in entries(runs_dir).into_iter().filter(|entry| entry.is_dir) {
                    total = total.saturating_add(run.bytes);
                    if run.path != *own && !is_live(&run) {
                        candidates.push(run);
                    }
                }
                let files = entries(own);
                if let Some(active) = active() {
                    let active = own.join(active);
                    candidates.extend(
                        files
                            .into_iter()
                            .filter(|entry| is_segment(entry, prefix) && entry.path != active),
                    );
                }
            }
            Self::File { first } => {
                let mut segments = shared::segments(first).unwrap_or_default();
                // Written to by any process.
                segments.pop();
                candidates.extend(
                    segments
                        .into_iter()
                        .filter_map(|segment| candidate(segment.path)),
                );
            }
        }
        (total, candidates)
    }
}

fn file_name(entry: &Candidate) -> Option<&str> {
    entry.path.file_name()?.to_str()
}

fn is_segment(entry: &Candidate, prefix: &str) -> bool {
    !entry.is_dir
        && file_name(entry)
            .and_then(|name| {
                name.strip_prefix(prefix)?
                    .strip_prefix('_')?
                    .strip_suffix(".log")
            })
            .is_some_and(|index| index.bytes().all(|byte| byte.is_ascii_digit()))
}

/// Whether the process that writes `run` may still run.
///
/// A run is locked before it gets its manifest. So one with a manifest and a
/// lock file that nobody holds is dead, and stays so: no run is started twice.
fn is_live(run: &Candidate) -> bool {
    if is_being_deleted(&run.path) {
        return false;
    }
    let recent = !older_than(run.last_write, UNFINISHED_AFTER);
    let manifest = run.path.join(MANIFEST_FILE_NAME);
    if recent && !switchy_fs::exists(&manifest) {
        return true;
    }
    match File::open(run.path.join(LOCK_FILE_NAME)) {
        Ok(lock) => match lock.try_lock_shared() {
            Ok(()) => false,
            // When in doubt, it lives.
            Err(_) => true,
        },
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            is_live_without_lock(run, &manifest, recent)
        }
        Err(_) => true,
    }
}

/// For the runs of bmux versions that did not lock them, and on file systems
/// without locks. A later process with the same id keeps such a run until it
/// ends too.
fn is_live_without_lock(run: &Candidate, manifest: &Path, recent: bool) -> bool {
    let manifest = switchy_fs::sync::read(manifest)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<DiagnosticLogManifest>(&bytes).ok());
    match manifest {
        Some(manifest) => manifest.ended_epoch_ms.is_none() && process_runs(manifest.pid, run),
        // It may just be being written.
        None => recent,
    }
}

#[cfg(all(unix, not(feature = "simulator")))]
fn process_runs(pid: u32, _run: &Candidate) -> bool {
    use rustix::{io::Errno, process};
    i32::try_from(pid)
        .ok()
        .and_then(process::Pid::from_raw)
        .is_some_and(|pid| process::test_kill_process(pid) != Err(Errno::SRCH))
}

#[cfg(any(not(unix), feature = "simulator"))]
fn process_runs(_pid: u32, run: &Candidate) -> bool {
    !older_than(run.last_write, SILENT_AFTER)
}

fn older_than(time: SystemTime, age: Duration) -> bool {
    switchy_time::now()
        .duration_since(time)
        .is_ok_and(|elapsed| elapsed > age)
}

fn open_lock(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)
}

/// What is in `dir`, links not followed. A directory has the size of its
/// files, and the time of the last write to one of them: appending to a file
/// does not change its directory's own time.
fn entries(dir: &Path) -> Vec<Candidate> {
    switchy_fs::sync::read_dir_sorted(dir)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|entry| candidate(entry.path()))
        .collect()
}

fn candidate(path: PathBuf) -> Option<Candidate> {
    let metadata = switchy_fs::sync::symlink_metadata(&path).ok()?;
    let is_dir = metadata.is_dir();
    let mut last_write = metadata.modified().ok()?;
    let mut bytes = metadata.len();
    if is_dir {
        bytes = 0;
        for file in entries(&path) {
            bytes = bytes.saturating_add(file.bytes);
            last_write = last_write.max(file.last_write);
        }
    }
    Some(Candidate {
        path,
        is_dir,
        last_write,
        bytes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use switchy_fs::{TempDir, tempdir};

    const DAY: Duration = Duration::from_hours(24);

    struct Runs(TempDir);

    impl Runs {
        fn new() -> Self {
            Self(tempdir().unwrap())
        }

        fn dir(&self, name: &str) -> PathBuf {
            self.0.path().join("runs").join(name)
        }

        /// A run of 100 bytes and its manifest, last written to `age` ago.
        #[cfg(not(feature = "simulator"))]
        fn add(
            &self,
            name: &str,
            pid: u32,
            ended: bool,
            locked: bool,
            age: Duration,
        ) -> Option<File> {
            let dir = self.dir(name);
            switchy_fs::sync::create_dir_all(&dir).unwrap();
            let lock = locked.then(|| lock_run(&dir).unwrap());
            let manifest = DiagnosticLogManifest {
                format_version: 1,
                kind: "test".into(),
                run_id: name.into(),
                pid,
                subject_id: None,
                started_epoch_ms: 0,
                ended_epoch_ms: ended.then_some(1),
                segments: vec!["test_000000.log".into()],
                total_segment_bytes: 100,
                dropped_events: 0,
            };
            let manifest = serde_json::to_vec(&manifest).unwrap();
            switchy_fs::sync::write(dir.join(MANIFEST_FILE_NAME), manifest).unwrap();
            switchy_fs::sync::write(dir.join("test_000000.log"), [b'x'; 100]).unwrap();
            self.set_age(name, age);
            lock
        }

        /// Not in simulator builds, as the tests that need it: simulated files take their times
        /// from the clock only.
        #[cfg(not(feature = "simulator"))]
        fn set_age(&self, name: &str, age: Duration) {
            let time = SystemTime::now() - age;
            for entry in std::fs::read_dir(self.dir(name)).unwrap() {
                let file = std::fs::File::options()
                    .write(true)
                    .open(entry.unwrap().path());
                file.unwrap().set_modified(time).unwrap();
            }
            #[cfg(unix)]
            std::fs::File::open(self.dir(name))
                .unwrap()
                .set_modified(time)
                .unwrap();
        }

        fn prune(&self, retention: Option<Duration>, max_total_bytes: u64) {
            let scope = Scope::Runs {
                runs_dir: self.0.path().join("runs"),
                own: self.dir("own"),
                prefix: "test".into(),
            };
            let limits = Limits {
                retention,
                max_total_bytes,
            };
            prune(&scope, limits, || None);
        }

        fn left(&self) -> Vec<String> {
            let mut names = switchy_fs::sync::read_dir_sorted(self.0.path().join("runs"))
                .unwrap()
                .into_iter()
                .map(|entry| entry.file_name().into_string().unwrap())
                .collect::<Vec<_>>();
            names.sort();
            names
        }
    }

    /// The process id of a child that ended.
    #[cfg(all(unix, not(feature = "simulator")))]
    fn ended_pid() -> u32 {
        let starting = crate::tests::process_starts();
        let mut child = switchy_process::Command::new("true").spawn().unwrap();
        drop(starting);
        child.wait().unwrap();
        child.id()
    }

    // Directories cannot be given a time on Windows with std alone.
    #[cfg(all(unix, not(feature = "simulator")))]
    #[test]
    fn a_live_run_stays_however_old_and_a_dead_one_goes_though_its_pid_is_in_use() {
        let _no_starts = crate::tests::process_starts();
        let runs = Runs::new();
        let own_pid = switchy_process::id();
        let live = runs.add("live", own_pid, false, true, DAY * 30);
        drop(runs.add("dead", own_pid, false, true, DAY * 30));
        drop(runs.add("recent", own_pid, false, true, DAY));
        runs.prune(Some(DAY * 7), 0);
        assert_eq!(runs.left(), ["live", "recent"]);
        runs.prune(Some(DAY * 7), 1);
        assert_eq!(runs.left(), ["live"]);
        drop(live);
        runs.prune(Some(DAY * 7), 1);
        assert_eq!(runs.left(), [""; 0]);
    }

    #[cfg(all(unix, not(feature = "simulator")))]
    #[test]
    fn a_run_from_before_the_lock_is_known_by_its_process() {
        let runs = Runs::new();
        runs.add("ended", switchy_process::id(), true, false, DAY * 30);
        runs.add("killed", ended_pid(), false, false, DAY * 30);
        runs.add("live", switchy_process::id(), false, false, DAY * 30);
        runs.prune(Some(DAY * 7), 1);
        assert_eq!(runs.left(), ["live"]);
    }

    #[test]
    fn a_run_being_made_is_not_dead() {
        let runs = Runs::new();
        switchy_fs::sync::create_dir_all(runs.dir("made")).unwrap();
        switchy_fs::sync::create_dir_all(runs.dir("unlocked")).unwrap();
        switchy_fs::sync::write(runs.dir("unlocked").join(LOCK_FILE_NAME), "").unwrap();
        switchy_fs::sync::write(runs.dir("unlocked").join("test_000000.log"), "started").unwrap();
        runs.prune(Some(DAY), 1);
        assert_eq!(runs.left(), ["made", "unlocked"]);
    }

    #[test]
    fn a_run_left_half_deleted_goes_at_the_next_pruning() {
        let runs = Runs::new();
        switchy_fs::sync::create_dir_all(runs.dir("half.deleted")).unwrap();
        switchy_fs::sync::write(runs.dir("half.deleted").join("test_000000.log"), "rest").unwrap();
        runs.prune(None, 1);
        assert_eq!(runs.left(), [""; 0]);
    }

    #[cfg(all(unix, not(feature = "simulator")))]
    #[test]
    fn a_run_left_half_made_goes_after_a_day() {
        let runs = Runs::new();
        switchy_fs::sync::create_dir_all(runs.dir("left")).unwrap();
        runs.set_age("left", DAY * 2);
        runs.prune(Some(DAY), 0);
        assert_eq!(runs.left(), [""; 0]);
    }

    #[cfg(not(feature = "simulator"))]
    #[test]
    fn the_run_written_to_last_stays_longest() {
        let _no_starts = crate::tests::process_starts();
        let runs = Runs::new();
        for (name, days) in [("b", 1), ("a", 3), ("c", 2)] {
            drop(runs.add(name, 0, true, true, DAY * days));
        }
        let size = entries(&runs.dir("b"))
            .iter()
            .map(|file| file.bytes)
            .sum::<u64>();
        // The directories are new on Windows, so only the count is the same.
        runs.prune(None, size * 2);
        assert_eq!(runs.left().len(), 2);
        #[cfg(unix)]
        assert_eq!(runs.left(), ["b", "c"]);
        runs.prune(None, 0);
        assert_eq!(runs.left().len(), 2);
    }
}
