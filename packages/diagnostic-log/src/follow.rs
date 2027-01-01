//! Reads a log on while it is written, from segment to segment.

use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use switchy_fs::sync::{self as fs, File};

use crate::{LATEST_LINK_NAME, shared};

/// Follows the newest log of a scope: the latest run of a segmented log if
/// there is one, else a [`SharedLog`](crate::SharedLog).
///
/// It only goes forward: to later segments of the same log, one after the
/// other, and to runs that began since. So nothing is returned twice, whichever
/// file was written to last.
#[derive(Debug)]
pub struct LogFollower {
    /// Where the segmented log's `latest` link is.
    root_dir: PathBuf,
    /// The first segment of the shared log.
    shared: PathBuf,
    /// The runs followed so far, the current one last. None while it is the
    /// shared log.
    runs: Vec<PathBuf>,
    segment: Segment,
    file: File,
    /// How much of the segment was returned.
    offset: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Segment {
    number: u64,
    path: PathBuf,
}

impl LogFollower {
    /// Follow from the start of the newest segment. `None` if there is no log.
    ///
    /// # Errors
    ///
    /// The segment cannot be opened.
    pub fn start(root_dir: PathBuf, shared: PathBuf) -> io::Result<Option<Self>> {
        let run = latest_run(&root_dir)
            .and_then(|run| Some((run_segments(&run).pop()?, vec![run])))
            .or_else(|| Some((shared_segments(&shared).pop()?, Vec::new())));
        let Some((segment, runs)) = run else {
            return Ok(None);
        };
        Ok(Some(Self {
            file: File::open(&segment.path)?,
            root_dir,
            shared,
            runs,
            segment,
            offset: 0,
        }))
    }

    /// The segment that is read.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.segment.path
    }

    /// What was written since the last call, or since the segment began.
    ///
    /// # Errors
    ///
    /// The segment cannot be read.
    pub fn read(&mut self) -> io::Result<Vec<u8>> {
        let mut text = Vec::new();
        loop {
            // Asked first: once there is a next segment, nobody writes to this
            // one any more, and it is read to its end.
            let next = self.next();
            self.read_segment(&mut text)?;
            let Some((next, run)) = next else {
                return Ok(text);
            };
            // It may just have been pruned. The next call finds a later one.
            let Ok(mut file) = File::open(&next.path) else {
                return Ok(text);
            };
            self.offset = if run.is_none() && self.runs.is_empty() {
                carried_over(&mut self.file, &mut file)?
            } else {
                0
            };
            self.runs.extend(run);
            self.segment = next;
            self.file = file;
        }
    }

    fn read_segment(&mut self, text: &mut Vec<u8>) -> io::Result<()> {
        self.file.seek(SeekFrom::Start(self.offset))?;
        self.offset += self.file.read_to_end(text)? as u64;
        // Somebody emptied the file, or deleted it and another one has its name.
        if fs::metadata(&self.segment.path).is_ok_and(|file| file.len() < self.offset) {
            self.file = File::open(&self.segment.path)?;
            self.offset = self.file.read_to_end(text)? as u64;
        }
        Ok(())
    }

    /// The segment after this one, with its run if that is a new one.
    fn next(&self) -> Option<(Segment, Option<PathBuf>)> {
        let mut segments = self
            .runs
            .last()
            .map_or_else(|| shared_segments(&self.shared), |run| run_segments(run));
        if let Some(later) = segments
            .iter()
            .position(|segment| segment.number > self.segment.number)
        {
            return Some((segments.swap_remove(later), None));
        }
        if let Some(run) = latest_run(&self.root_dir)
            && !self.runs.contains(&run)
            && let Some(first) = run_segments(&run).into_iter().next()
        {
            return Some((first, Some(run)));
        }
        // The newest segment of a shared log is only gone if somebody deleted
        // the log. It then begins anew with the first number.
        (self.runs.is_empty() && !switchy_fs::exists(&self.segment.path))
            .then(|| segments.pop())
            .flatten()
            .map(|segment| (segment, None))
    }
}

/// The directory of the run that began last.
fn latest_run(root_dir: &Path) -> Option<PathBuf> {
    fs::canonicalize(root_dir.join(LATEST_LINK_NAME)).ok()
}

/// The segments of a run, oldest first.
fn run_segments(run: &Path) -> Vec<Segment> {
    let mut segments = fs::read_dir_sorted(run)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|entry| {
            let path = entry.path();
            let name = path.file_name()?.to_str()?.strip_suffix(".log")?;
            let number = name.rsplit_once('_')?.1.parse().ok()?;
            Some(Segment { number, path })
        })
        .collect::<Vec<_>>();
    segments.sort_unstable_by_key(|segment| segment.number);
    segments
}

fn shared_segments(first: &Path) -> Vec<Segment> {
    shared::segments(first)
        .unwrap_or_default()
        .into_iter()
        .map(|segment| Segment {
            number: segment.number,
            path: segment.path,
        })
        .collect()
}

/// How much of the start of `next` is the end of `old`: a shared log carries
/// the newest lines of a segment that is too long over to the next one.
fn carried_over(old: &mut File, next: &mut File) -> io::Result<u64> {
    next.seek(SeekFrom::Start(0))?;
    let mut lines = Vec::new();
    next.read_to_end(&mut lines)?;
    let Some(first) = line_end(&lines) else {
        return Ok(0);
    };
    let old_length = old.metadata()?.len();
    // With a byte before it, to see where a line begins, and room for a last
    // line that is not whole, which is not carried over.
    let length = (lines.len() as u64).saturating_add(64 * 1024);
    old.seek(SeekFrom::Start(old_length.saturating_sub(length)))?;
    let mut end = Vec::new();
    old.take(length).read_to_end(&mut end)?;
    end.truncate(
        end.iter()
            .rposition(|byte| *byte == b'\n')
            .map_or(0, |at| at + 1),
    );
    let mut begin = 0;
    while let Some(line) = line_end(&end[begin..]) {
        if end[begin..begin + line] == lines[..first] && lines.starts_with(&end[begin..]) {
            return Ok((end.len() - begin) as u64);
        }
        begin += line;
    }
    Ok(0)
}

/// Where the first line of `text` ends, its newline included.
fn line_end(text: &[u8]) -> Option<usize> {
    text.iter().position(|byte| *byte == b'\n').map(|at| at + 1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        DiagnosticLogConfig, DiagnosticLogHandle, DiagnosticLogMode, DiagnosticLogWriter,
        SegmentLimit, SharedLog,
    };
    use std::io::Write as _;
    use std::time::Duration;
    #[cfg(not(feature = "simulator"))]
    use std::time::SystemTime;
    use switchy_fs::{TempDir, tempdir};

    const LIMIT: SegmentLimit = SegmentLimit {
        bytes: 20,
        segments: 3,
    };

    struct Logs(TempDir);

    impl Logs {
        fn new() -> Self {
            Self(tempdir().unwrap())
        }

        fn command_log(&self) -> PathBuf {
            self.0.path().join("bmux.log")
        }

        fn follow(&self) -> LogFollower {
            LogFollower::start(self.0.path().join("server"), self.command_log())
                .unwrap()
                .unwrap()
        }

        #[cfg_attr(
            not(unix),
            expect(dead_code, reason = "only the test with links has a server's log")
        )]
        fn server(&self, run_id: &str) -> (DiagnosticLogWriter, DiagnosticLogHandle) {
            DiagnosticLogWriter::start(DiagnosticLogConfig {
                root_dir: self.0.path().join("server"),
                kind: "server".into(),
                file_prefix: "server".into(),
                run_id: run_id.into(),
                mode: DiagnosticLogMode::Segmented,
                segment_bytes: 20,
                retention_days: 0,
                max_total_bytes: 0,
                prune_interval: Duration::ZERO,
                subject_id: None,
            })
            .unwrap()
        }
    }

    fn read(follower: &mut LogFollower) -> String {
        String::from_utf8(follower.read().unwrap()).unwrap()
    }

    #[test]
    fn there_may_be_no_log() {
        let logs = Logs::new();
        let started = LogFollower::start(logs.0.path().join("server"), logs.command_log());
        assert!(started.unwrap().is_none());
    }

    #[test]
    fn a_shared_log_is_followed_through_its_segments() {
        let logs = Logs::new();
        let mut log = SharedLog::new(logs.command_log(), LIMIT);
        log.write_all(b"line 0\n").unwrap();
        let mut follower = logs.follow();
        assert_eq!(read(&mut follower), "line 0\n");
        assert_eq!(read(&mut follower), "");
        // Over several segments between two calls: the rest of the first, the
        // whole second and the start of the third.
        let mut written = String::new();
        for number in 1..6 {
            let line = format!("line {number}\n");
            log.write_all(line.as_bytes()).unwrap();
            written.push_str(&line);
        }
        assert_eq!(read(&mut follower), written);
        assert_eq!(follower.path(), logs.0.path().join("bmux.2.log"));
        assert_eq!(read(&mut follower), "");
    }

    // Simulated files take their times from the clock only.
    #[cfg(not(feature = "simulator"))]
    #[test]
    fn an_older_file_that_is_written_to_is_not_read_again() {
        let logs = Logs::new();
        fs::write(logs.command_log(), "from an older bmux\n").unwrap();
        let next = logs.0.path().join("bmux.1.log");
        fs::write(&next, "new 1\n").unwrap();
        fs::write(logs.0.path().join("bmux.10.log"), "new 2\n").unwrap();
        let old = std::fs::File::options()
            .append(true)
            .open(logs.command_log());
        old.unwrap()
            .set_modified(SystemTime::now() + Duration::from_secs(60))
            .unwrap();
        let mut follower = logs.follow();
        assert_eq!(read(&mut follower), "new 2\n");
        assert_eq!(read(&mut follower), "");
    }

    #[test]
    fn lines_carried_over_to_the_next_segment_are_not_returned_again() {
        // The old file ends with a whole line, or with a part of one.
        for part in ["", "part"] {
            let logs = Logs::new();
            let old = format!("1st, too old to stay\n2nd line\n3rd line\n{part}");
            fs::write(logs.command_log(), &old).unwrap();
            let mut follower = logs.follow();
            assert_eq!(read(&mut follower), old);
            let mut log = SharedLog::new(logs.command_log(), LIMIT);
            log.write_all(b"n\n").unwrap();
            log.write_all(b"next segment\n").unwrap();
            assert_eq!(read(&mut follower), "n\nnext segment\n");
            assert!(!switchy_fs::exists(logs.command_log()));
        }
    }

    #[test]
    fn a_log_that_somebody_deleted_is_followed_anew() {
        let logs = Logs::new();
        let mut log = SharedLog::new(logs.command_log(), LIMIT);
        for _ in 0..3 {
            log.write_all(b"a long first line\n").unwrap();
        }
        let mut follower = logs.follow();
        read(&mut follower);
        for segment in shared_segments(&logs.command_log()) {
            fs::remove_file(segment.path).unwrap();
        }
        assert_eq!(read(&mut follower), "");
        log.write_all(b"anew\n").unwrap();
        assert_eq!(read(&mut follower), "anew\n");
        // The same name again.
        fs::remove_file(logs.command_log()).unwrap();
        log.write_all(b"2\n").unwrap();
        assert_eq!(read(&mut follower), "2\n");
    }

    // Links take a privilege on Windows.
    #[cfg(unix)]
    #[test]
    fn a_server_log_is_followed_through_its_segments_and_to_the_next_run() {
        let logs = Logs::new();
        fs::write(logs.command_log(), "a command\n").unwrap();
        let mut follower = logs.follow();
        assert_eq!(read(&mut follower), "a command\n");
        let (mut writer, handle) = logs.server("one");
        writer.write_all(b"one 1\n").unwrap();
        writer.write_all(b"one, second segment\n").unwrap();
        writer.flush().unwrap();
        let text = read(&mut follower);
        assert!(text.starts_with("diagnostic_log.started kind=server run_id=one"));
        assert!(text.ends_with("\none 1\none, second segment\n"), "{text}");
        // Commands go on writing to their log, and nobody reads it here.
        fs::write(logs.command_log(), "a command\nanother\n").unwrap();
        assert_eq!(read(&mut follower), "");
        // The link is gone for a moment, or the run is.
        let latest = logs.0.path().join("server").join(LATEST_LINK_NAME);
        fs::remove_file(&latest).unwrap();
        assert_eq!(read(&mut follower), "");

        writer.write_all(b"one, at the very end\n").unwrap();
        drop((writer, handle));
        let (mut writer, _handle) = logs.server("two");
        writer.write_all(b"two 1\n").unwrap();
        writer.flush().unwrap();
        let text = read(&mut follower);
        assert!(text.starts_with("one, at the very end\ndiagnostic_log.started"));
        assert!(text.ends_with("\ntwo 1\n"), "{text}");
        assert_eq!(read(&mut follower), "");
    }
}
