//! A size-limited log that several processes append to.

use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use switchy_fs::sync::{self as fs, File, OpenOptions};

/// How much a [`SharedLog`] keeps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SegmentLimit {
    /// A segment that a write would take past this many bytes is left for a
    /// new one.
    pub bytes: u64,
    /// The newest segments kept, the one written to included.
    pub segments: usize,
}

/// Appends to a log's newest segment, in step with any other process that does.
///
/// They are `events.jsonl`, then `events.1.jsonl`, `events.2.jsonl` and so on.
/// Older segments are removed. Of a newest one larger than the limit, such as a
/// file from before there was a limit, the end is carried over.
///
/// A segment is never renamed: who follows one keeps reading what it opened,
/// and finds the next by its name.
///
/// Each write must pass whole lines; they stay together in one segment. A
/// write waits for the disk and for other processes' writes, so loggers go
/// through a [`BackgroundWriter`](crate::BackgroundWriter).
#[derive(Debug)]
pub struct SharedLog {
    path: PathBuf,
    limit: SegmentLimit,
    /// The segment last written to, and its number.
    open: Option<(u64, File)>,
}

#[derive(Debug)]
pub struct Segment {
    pub number: u64,
    pub path: PathBuf,
    bytes: u64,
}

impl SharedLog {
    /// The log whose first segment is `path`. Nothing is created or removed
    /// before the first write.
    #[must_use]
    pub const fn new(path: PathBuf, limit: SegmentLimit) -> Self {
        Self {
            path,
            limit,
            open: None,
        }
    }

    fn append(&mut self, lines: &[u8]) -> io::Result<()> {
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(lock_path(&self.path))?;
        // Some network filesystems have no locks. An append is still better
        // than a lost event there.
        let locked = lock.lock().is_ok();
        let result = self.append_locked(lines);
        if locked {
            let _ = lock.unlock();
        }
        result
    }

    fn append_locked(&mut self, lines: &[u8]) -> io::Result<()> {
        let mut older = segments(&self.path)?;
        if let Some(last) = older.pop_if(|last| last.bytes > self.limit.bytes) {
            older.extend(self.carry_over(&last)?);
        }
        let (number, bytes) = match older.pop() {
            None => (0, 0),
            Some(last) if crate::exceeds(self.limit.bytes, last.bytes, lines.len()) => {
                let next = last.number.saturating_add(1);
                older.push(last);
                (next, 0)
            }
            Some(last) => (last.number, last.bytes),
        };
        let reusable = self
            .open
            .take()
            .filter(|(open, file)| *open == number && is_still_at_path(file, bytes));
        let mut file = match reusable {
            Some((_, file)) => file,
            None => OpenOptions::new()
                .create(true)
                .append(true)
                .open(segment_path(&self.path, number))?,
        };
        // Before the write, which may need the space.
        let outdated = older.len().saturating_sub(self.limit.segments.max(1) - 1);
        for (position, segment) in older.iter().enumerate() {
            if position < outdated || segment.bytes > self.limit.bytes {
                // Tried again by the next write if it fails.
                let _ = fs::remove_file(&segment.path);
            }
        }
        file.write_all(lines)?;
        self.open = Some((number, file));
        Ok(())
    }

    /// Replace the oversized segment `last` by a next one with its newest
    /// lines, as many as fit; by none if not even one does.
    fn carry_over(&self, last: &Segment) -> io::Result<Option<Segment>> {
        // An unreadable segment stays: better no new event than no old ones.
        let lines = newest_lines(&last.path, self.limit.bytes)?;
        if lines.is_empty() {
            fs::remove_file(&last.path)?;
            return Ok(None);
        }
        let number = last.number.saturating_add(1);
        let path = segment_path(&self.path, number);
        // It takes a segment's name once complete, so that a crash leaves
        // either the old one or both, never a part.
        let part = part_path(&self.path);
        let mut stored = fs::write(&part, &lines);
        if stored.is_err() {
            // The disk may be full because of the old segment, whose lines
            // are at hand.
            let _ = fs::remove_file(&part);
            fs::remove_file(&last.path)?;
            stored = fs::write(&part, &lines);
        }
        stored.and_then(|()| fs::rename(&part, &path))?;
        // If this fails, the next write removes it: it is an older segment
        // larger than the limit.
        let _ = fs::remove_file(&last.path);
        Ok(Some(Segment {
            number,
            path,
            bytes: lines.len() as u64,
        }))
    }
}

impl Write for SharedLog {
    fn write(&mut self, lines: &[u8]) -> io::Result<usize> {
        if lines.is_empty() {
            return Ok(0);
        }
        match self.append(lines) {
            // The first write, or somebody removed the directory.
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                if let Some(directory) = self.path.parent() {
                    fs::create_dir_all(directory)?;
                }
                self.append(lines)?;
            }
            result => result?,
        }
        Ok(lines.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Whether the open `file` is the one its path names, which holds `bytes`:
/// somebody may have removed it, and another process begun it anew.
fn is_still_at_path(file: &File, bytes: u64) -> bool {
    // The size of a pipe says nothing.
    file.metadata()
        .is_ok_and(|metadata| !metadata.is_file() || metadata.len() == bytes)
}

/// The last whole lines of the file at `path` that fit `limit` bytes. Reads no
/// more than those and a byte before them.
fn newest_lines(path: &Path, limit: u64) -> io::Result<Vec<u8>> {
    let mut file = File::open(path)?;
    let start = file
        .metadata()?
        .len()
        .saturating_sub(limit.saturating_add(1));
    file.seek(SeekFrom::Start(start))?;
    let mut lines = Vec::new();
    // Bounded: a process that knows no limit may still append.
    file.take(limit.saturating_add(1)).read_to_end(&mut lines)?;
    let end = lines
        .iter()
        .rposition(|byte| *byte == b'\n')
        .map_or(0, |newline| newline + 1);
    lines.truncate(end);
    // The first line began before what was read, or is the byte before.
    let begin = lines
        .iter()
        .position(|byte| *byte == b'\n')
        .map_or(0, |newline| newline + 1);
    lines.drain(..begin);
    Ok(lines)
}

/// The segment that is written to of the [`SharedLog`] whose first one is
/// `path`, or `path` if there is none yet.
///
/// By its number, not by when it was written to: a bmux version that knows no
/// segments may still write to the first.
#[must_use]
pub fn newest_segment(path: &Path) -> PathBuf {
    segments(path)
        .ok()
        .and_then(|mut segments| segments.pop())
        .map_or_else(|| path.to_path_buf(), |segment| segment.path)
}

/// The segments of the log at `path`, oldest first.
pub fn segments(path: &Path) -> io::Result<Vec<Segment>> {
    let directory = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty());
    let mut segments = Vec::new();
    for entry in fs::read_dir_sorted(directory.unwrap_or_else(|| Path::new(".")))? {
        let segment = entry.path();
        let Some(number) = segment_number(path, &segment) else {
            continue;
        };
        // Not the entry's own metadata: on Windows that lags behind for a file
        // that is open.
        if let Ok(metadata) = fs::metadata(&segment)
            && !metadata.is_dir()
        {
            segments.push(Segment {
                number,
                path: segment,
                bytes: metadata.len(),
            });
        }
    }
    segments.sort_unstable_by_key(|segment| segment.number);
    Ok(segments)
}

fn segment_path(path: &Path, number: u64) -> PathBuf {
    if number == 0 {
        return path.to_path_buf();
    }
    let mut name = path.file_stem().unwrap_or_default().to_os_string();
    name.push(format!(".{number}"));
    if let Some(extension) = path.extension() {
        name.push(".");
        name.push(extension);
    }
    path.with_file_name(name)
}

/// The number of the segment at `candidate`, if it is one of the log at `path`.
fn segment_number(path: &Path, candidate: &Path) -> Option<u64> {
    let name = candidate.file_name()?;
    if name == path.file_name()? {
        return Some(0);
    }
    let stem = if path.extension().is_some() {
        candidate.file_stem()?
    } else {
        name
    };
    let number = Path::new(stem).extension()?.to_str()?.parse().ok()?;
    // Refuses other spellings, such as a number with leading zeros.
    (number > 0 && segment_path(path, number).file_name()? == name).then_some(number)
}

fn lock_path(path: &Path) -> PathBuf {
    hidden_path(path, ".lock")
}

/// Where a segment is made that takes more than one step.
fn part_path(path: &Path) -> PathBuf {
    hidden_path(path, ".part")
}

/// Not named like a segment, so that who looks for segments by their common
/// prefix does not find it.
fn hidden_path(path: &Path, suffix: &str) -> PathBuf {
    let mut name = std::ffi::OsString::from(".");
    name.push(path.file_name().unwrap_or_default());
    name.push(suffix);
    path.with_file_name(name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    const SMALL: SegmentLimit = SegmentLimit {
        bytes: 10,
        segments: 2,
    };

    /// The names and contents of the files at `directory`, but for the lock.
    fn files(directory: &Path) -> BTreeMap<String, String> {
        fs::read_dir_sorted(directory)
            .unwrap()
            .into_iter()
            .map(|entry| entry.path())
            .filter(|path| path.extension().is_none_or(|extension| extension != "lock"))
            .map(|path| {
                let name = path.file_name().unwrap().to_str().unwrap().to_owned();
                (name, fs::read_to_string(path).unwrap())
            })
            .collect()
    }

    fn expected<const N: usize>(files: [(&str, &str); N]) -> BTreeMap<String, String> {
        files
            .map(|(name, text)| (name.to_owned(), text.to_owned()))
            .into()
    }

    #[test]
    fn a_full_segment_is_left_for_a_new_one_and_the_oldest_removed() {
        let temp = switchy_fs::tempdir().unwrap();
        let directory = temp.path().join("made/by/the/first/write");
        let mut log = SharedLog::new(directory.join("events.jsonl"), SMALL);
        assert!(!switchy_fs::exists(&directory));
        log.write_all(b"1234\n").unwrap();
        log.write_all(b"6789\n").unwrap();
        assert_eq!(
            files(&directory),
            expected([("events.jsonl", "1234\n6789\n")])
        );
        log.write_all(b"b\n").unwrap();
        assert_eq!(
            files(&directory),
            expected([("events.1.jsonl", "b\n"), ("events.jsonl", "1234\n6789\n")])
        );
        // Whole, though a segment does not hold it.
        log.write_all(b"longer than a segment\n").unwrap();
        assert_eq!(
            files(&directory),
            expected([
                ("events.1.jsonl", "b\n"),
                ("events.2.jsonl", "longer than a segment\n")
            ])
        );
        log.write_all(b"d\n").unwrap();
        // A segment of nothing but a line that long is not carried over.
        assert_eq!(files(&directory), expected([("events.1.jsonl", "b\nd\n")]));
    }

    #[test]
    fn a_crash_while_carrying_over_loses_and_repeats_nothing() {
        let temp = switchy_fs::tempdir().unwrap();
        let path = temp.path().join("events.jsonl");
        // Before the new segment had its name.
        fs::write(&path, "1st\n2nd 5\n3rd\n").unwrap();
        fs::write(part_path(&path), "2nd").unwrap();
        let after = expected([
            ("events.1.jsonl", "2nd 5\n3rd\n"),
            ("events.2.jsonl", "new\n"),
        ]);
        SharedLog::new(path.clone(), SMALL)
            .write_all(b"new\n")
            .unwrap();
        assert_eq!(files(temp.path()), after);
        // Before the old one was removed.
        fs::remove_file(temp.path().join("events.2.jsonl")).unwrap();
        fs::write(&path, "1st\n2nd 5\n3rd\n").unwrap();
        SharedLog::new(path, SMALL).write_all(b"new\n").unwrap();
        assert_eq!(files(temp.path()), after);
    }

    // Windows would fill the hole, and a simulated file is all in memory.
    #[cfg(all(unix, not(feature = "simulator")))]
    #[test]
    fn only_the_end_of_an_oversized_file_is_read() {
        let temp = switchy_fs::tempdir().unwrap();
        let path = temp.path().join("events.jsonl");
        let mut file = File::create(&path).unwrap();
        // Sparse, so it takes no space. Read whole, it would not fit memory.
        file.seek(SeekFrom::Start(1 << 40)).unwrap();
        file.write_all(b"\nlast\n").unwrap();
        drop(file);
        SharedLog::new(path, SMALL).write_all(b"new\n").unwrap();
        assert_eq!(
            files(temp.path()),
            expected([("events.1.jsonl", "last\nnew\n")])
        );
    }

    #[test]
    fn a_file_from_before_the_limit_is_continued_or_its_end_carried_over() {
        for (old, left) in [
            ("old\n", expected([("events.jsonl", "old\nnew\n")])),
            // The end fills a segment, exactly.
            (
                "1st\n2nd 5\n3rd\n",
                expected([
                    ("events.1.jsonl", "2nd 5\n3rd\n"),
                    ("events.2.jsonl", "new\n"),
                ]),
            ),
            // It begins and ends with whole lines, and leaves room.
            (
                "the first\nlast\npart",
                expected([("events.1.jsonl", "last\nnew\n")]),
            ),
            // No line fits.
            (
                "far more than the limit\n",
                expected([("events.jsonl", "new\n")]),
            ),
            ("no line at all", expected([("events.jsonl", "new\n")])),
        ] {
            let temp = switchy_fs::tempdir().unwrap();
            let path = temp.path().join("events.jsonl");
            fs::write(&path, old).unwrap();
            let mut log = SharedLog::new(path, SMALL);
            log.write_all(b"new\n").unwrap();
            assert_eq!(files(temp.path()), left);
        }
    }

    #[test]
    fn only_the_logs_own_segments_are_touched() {
        let temp = switchy_fs::tempdir().unwrap();
        let others = [
            "events.01.jsonl",
            "events.0.jsonl",
            "events.1.json",
            "events.1.jsonl.bak",
            "events.old.jsonl",
            "other.9.jsonl",
        ];
        for name in others {
            fs::write(temp.path().join(name), "far more than the limit\n").unwrap();
        }
        let mut log = SharedLog::new(temp.path().join("events.jsonl"), SMALL);
        for _ in 0..4 {
            log.write_all(b"12345678\n").unwrap();
        }
        let left = files(temp.path());
        assert!(others.iter().all(|name| left.contains_key(*name)));
        assert_eq!(left.len(), others.len() + 2);
        assert!(left.contains_key("events.2.jsonl") && left.contains_key("events.3.jsonl"));
    }

    #[test]
    fn writers_follow_each_other_to_new_segments() {
        let temp = switchy_fs::tempdir().unwrap();
        let path = temp.path().join("events.jsonl");
        let mut one = SharedLog::new(path.clone(), SMALL);
        let mut other = SharedLog::new(path, SMALL);
        one.write_all(b"one 1\n").unwrap();
        other.write_all(b"other 1\n").unwrap();
        // Goes to the segment the other began, not to the one it has open.
        one.write_all(b"2\n").unwrap();
        assert_eq!(
            files(temp.path()),
            expected([
                ("events.1.jsonl", "other 1\n2\n"),
                ("events.jsonl", "one 1\n")
            ])
        );
    }

    #[test]
    fn a_log_removed_under_its_writer_is_begun_anew() {
        let temp = switchy_fs::tempdir().unwrap();
        let directory = temp.path().join("diagnostics");
        let path = directory.join("events.jsonl");
        let mut log = SharedLog::new(path.clone(), SMALL);
        log.write_all(b"1\n").unwrap();
        fs::remove_file(&path).unwrap();
        log.write_all(b"2\n").unwrap();
        assert_eq!(files(&directory), expected([("events.jsonl", "2\n")]));
        // Begun anew by somebody else.
        fs::remove_file(&path).unwrap();
        fs::write(&path, "else\n").unwrap();
        log.write_all(b"3\n").unwrap();
        assert_eq!(files(&directory), expected([("events.jsonl", "else\n3\n")]));
        fs::remove_dir_all(&directory).unwrap();
        log.write_all(b"4\n").unwrap();
        assert_eq!(files(&directory), expected([("events.jsonl", "4\n")]));
    }

    // Not in simulator builds: these are real processes.
    #[cfg(not(feature = "simulator"))]
    mod processes {
        use super::*;
        use crate::{BackgroundWriter, QueueLimit};
        use std::time::Duration;

        const CHILD_PATH: &str = "BMUX_TEST_SHARED_LOG_PATH";
        const CHILD_NAME: &str = "BMUX_TEST_SHARED_LOG_NAME";
        const CHILD_SEGMENTS: &str = "BMUX_TEST_SHARED_LOG_SEGMENTS";
        const PROCESSES: usize = 3;
        const LINES: usize = 2000;
        const OLD_LINES: usize = 3000;
        const SEGMENT_BYTES: u64 = 8 * 1024;

        fn line(process: usize, number: usize) -> String {
            format!("{process} {number} {}\n", "x".repeat(number % 50))
        }

        /// Not a test of its own: what each process of
        /// [`processes_share_a_log_without_losing_or_mixing_lines`] runs.
        #[test]
        fn shared_log_child() {
            let Some(path) = std::env::var_os(CHILD_PATH) else {
                return;
            };
            let process = std::env::var(CHILD_NAME).unwrap().parse().unwrap();
            let limit = SegmentLimit {
                bytes: SEGMENT_BYTES,
                segments: std::env::var(CHILD_SEGMENTS).unwrap().parse().unwrap(),
            };
            // As the runtime does it, so writes hold one line or many.
            let (writer, guard) = BackgroundWriter::start(
                "test-log",
                QueueLimit::default(),
                SharedLog::new(PathBuf::from(path), limit),
                |count| format!("dropped {count}\n").into_bytes(),
            )
            .unwrap();
            for number in 0..LINES {
                writer.write_line(line(process, number));
                if number % 20 == 0 {
                    assert!(writer.flush(Duration::from_secs(60)));
                }
            }
            assert!(writer.flush(Duration::from_secs(60)));
            drop(guard);
        }

        /// Runs the processes at once, and returns the segments they left.
        fn run_processes(directory: &Path, segments_kept: usize) -> Vec<Segment> {
            let path = directory.join("events.jsonl");
            // From before the limit, with lines like those of another process.
            let old: String = (0..OLD_LINES)
                .map(|number| line(PROCESSES, number))
                .collect();
            assert!(old.len() as u64 > 4 * SEGMENT_BYTES);
            fs::write(&path, old).unwrap();
            let children: Vec<_> = (0..PROCESSES)
                .map(|name| {
                    let _starting = crate::tests::process_starts();
                    switchy_process::Command::new(std::env::current_exe().unwrap())
                        .args(["--exact", "shared::tests::processes::shared_log_child"])
                        .env(CHILD_PATH, &path)
                        .env(CHILD_NAME, name.to_string())
                        .env(CHILD_SEGMENTS, segments_kept.to_string())
                        .stdout(switchy_process::Stdio::null())
                        .spawn()
                        .unwrap()
                })
                .collect();
            for mut child in children {
                assert!(child.wait().unwrap().success());
            }
            let left = segments(&path).unwrap();
            assert!(left.iter().all(|segment| segment.bytes <= SEGMENT_BYTES));
            assert!(left.first().unwrap().number > 0, "the old file was kept");
            left
        }

        /// The numbers of each process's lines, in the order of the log, and last
        /// those of the old file's. Fails on a line that is not as it was written.
        fn lines_by_process(segments: &[Segment]) -> Vec<Vec<usize>> {
            let mut lines = vec![Vec::new(); PROCESSES + 1];
            for segment in segments {
                for read in fs::read_to_string(&segment.path)
                    .unwrap()
                    .split_inclusive('\n')
                {
                    let mut words = read.split(' ');
                    let process: usize = words.next().unwrap().parse().unwrap();
                    let number: usize = words.next().unwrap().parse().unwrap();
                    assert_eq!(read, line(process, number));
                    lines[process].push(number);
                }
            }
            lines
        }

        #[test]
        fn processes_share_a_log_without_losing_or_mixing_lines() {
            let temp = switchy_fs::tempdir().unwrap();
            let left = run_processes(temp.path(), usize::MAX);
            assert!(left.len() > 10, "{left:?}");
            let mut lines = lines_by_process(&left);
            // Carried over once, whichever process came first: the newest lines,
            // and as many as fit.
            let carried = lines.pop().unwrap();
            assert_eq!(carried, (carried[0]..OLD_LINES).collect::<Vec<_>>());
            let bytes: usize = carried
                .iter()
                .map(|number| line(PROCESSES, *number).len())
                .sum();
            let one_more = bytes + line(PROCESSES, carried[0] - 1).len();
            assert!(bytes as u64 <= SEGMENT_BYTES && one_more as u64 > SEGMENT_BYTES);
            for lines in lines {
                assert_eq!(lines, (0..LINES).collect::<Vec<_>>());
            }
        }

        #[test]
        fn processes_that_share_a_log_keep_it_within_its_limit() {
            let temp = switchy_fs::tempdir().unwrap();
            let left = run_processes(temp.path(), 2);
            assert_eq!(left.len(), 2, "{left:?}");
            assert_eq!(left[0].number + 1, left[1].number);
            let lines = lines_by_process(&left);
            // The newest lines are the ones kept.
            assert!(lines.iter().any(|lines| lines.last() == Some(&(LINES - 1))));
            for lines in lines {
                assert!(lines.is_sorted_by(|one, next| one + 1 == *next));
            }
        }
    }
}
