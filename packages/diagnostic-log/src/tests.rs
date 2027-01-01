use super::*;
#[cfg(not(feature = "simulator"))]
use std::process::{Child, Command, Stdio};
use switchy_fs::tempdir;

/// Taken to start a process, and by who tests that a lock was let go of: until it runs its own
/// program, a new process holds every lock of this one.
#[cfg(not(feature = "simulator"))]
pub fn process_starts() -> std::sync::MutexGuard<'static, ()> {
    static STARTS: std::sync::Mutex<()> = std::sync::Mutex::new(());
    STARTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn test_config(root_dir: PathBuf) -> DiagnosticLogConfig {
    // Steps of a simulated clock are of a length of their own in each run, up to days.
    #[cfg(feature = "simulator")]
    switchy_time::simulator::set_step_multiplier(1);
    DiagnosticLogConfig {
        root_dir,
        kind: "test".to_owned(),
        file_prefix: "test".to_owned(),
        run_id: "run-1".to_owned(),
        mode: DiagnosticLogMode::Segmented,
        segment_bytes: 1024 * 1024,
        retention_days: 0,
        max_total_bytes: 0,
        prune_interval: Duration::ZERO,
        subject_id: None,
    }
}

fn read_manifest(run_dir: &Path) -> DiagnosticLogManifest {
    serde_json::from_slice(
        &switchy_fs::sync::read(run_dir.join(MANIFEST_FILE_NAME)).expect("read manifest"),
    )
    .expect("parse manifest")
}

/// The log files in `dir`, sorted by name. `latest.log` is a link.
fn logs(dir: &Path) -> Vec<PathBuf> {
    let mut files = switchy_fs::sync::read_dir_sorted(dir)
        .into_iter()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|extension| extension == "log"))
        .filter(|path| !path.ends_with(LATEST_LOG_LINK_NAME))
        .collect::<Vec<_>>();
    files.sort();
    files
}

fn size(files: &[PathBuf]) -> u64 {
    files
        .iter()
        .map(|file| switchy_fs::sync::metadata(file).map_or(0, |metadata| metadata.len()))
        .sum()
}

/// Pruning happens on another thread.
fn eventually(what: &str, mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !condition() {
        assert!(Instant::now() < deadline, "{what}");
        switchy_thread::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn writes_segment_manifest() {
    let temp = tempdir().expect("tempdir");
    let (mut writer, handle) =
        DiagnosticLogWriter::start(test_config(temp.path().to_path_buf())).expect("start writer");
    writer.write_all(b"hello\n").expect("write log");
    writer.flush().expect("flush log");
    drop(handle);

    let run_dir = temp.path().join("runs/run-1");
    assert!(switchy_fs::exists(run_dir.join("test_000000.log")));
    let manifest = read_manifest(&run_dir);
    assert_eq!(manifest.segments, vec!["test_000000.log"]);
    assert!(manifest.ended_epoch_ms.is_some());
    let log = switchy_fs::sync::read_to_string(run_dir.join("test_000000.log")).expect("read log");
    assert!(log.contains("diagnostic_log.started kind=test run_id=run-1"));
    assert!(log.contains("hello\n"));
}

/// Whether this user may make links: on Windows only administrators may, and everyone in its
/// developer mode.
fn links_can_be_made(dir: &Path) -> bool {
    #[cfg(windows)]
    return std::os::windows::fs::symlink_file("target", dir.join("probe")).is_ok();
    #[cfg(not(windows))]
    switchy_fs::sync::symlink("target", dir.join("probe")).is_ok()
}

#[test]
fn the_latest_links_lead_to_the_newest_run_and_segment() {
    let temp = tempdir().expect("tempdir");
    if !links_can_be_made(temp.path()) {
        eprintln!("skipped: this user may make no links");
        return;
    }
    let root = temp.path().join("logs");
    for run in ["run-1", "run-2"] {
        let mut config = test_config(root.clone());
        config.run_id = run.to_owned();
        config.segment_bytes = 256;
        let (mut writer, handle) = DiagnosticLogWriter::start(config).expect("start writer");
        for number in 0..20 {
            // In one piece: a segment may end after any write.
            let line = format!("{run} line {number:02} {}\n", "x".repeat(40));
            writer.write_all(line.as_bytes()).expect("write log");
        }
        writer.flush().expect("flush log");
        drop(handle);

        let segments = logs(&root.join("runs").join(run));
        assert!(segments.len() > 1, "{segments:?}");
        let newest =
            switchy_fs::sync::read_to_string(segments.last().unwrap()).expect("read the segment");
        assert!(newest.contains(&format!("{run} line 19")), "{newest}");
        let latest = root.join(LATEST_LINK_NAME).join(LATEST_LOG_LINK_NAME);
        let latest = switchy_fs::sync::read_to_string(latest).expect("read through the links");
        assert_eq!(latest, newest);
    }
}

#[test]
fn control_handle_updates_manifest_subject() {
    let temp = tempdir().expect("tempdir");
    let (_writer, handle) =
        DiagnosticLogWriter::start(test_config(temp.path().to_path_buf())).expect("start writer");
    let control = handle.control();
    control.set_subject_id("subject-1");
    let run_dir = temp.path().join("runs/run-1");
    eventually("the running process's manifest has the subject", || {
        switchy_fs::sync::read_to_string(run_dir.join(MANIFEST_FILE_NAME))
            .is_ok_and(|manifest| manifest.contains("subject-1"))
    });
    control.set_subject_id("subject-2");
    drop(handle);

    let manifest = read_manifest(&run_dir);
    assert_eq!(manifest.subject_id.as_deref(), Some("subject-2"));
    assert!(manifest.ended_epoch_ms.is_some());
}

#[test]
fn a_control_handle_does_not_wait_for_a_write() {
    let temp = tempdir().expect("tempdir");
    let (writer, handle) =
        DiagnosticLogWriter::start(test_config(temp.path().to_path_buf())).expect("start writer");
    let control = handle.control();
    // As while the disk does not answer.
    let write = writer.inner.lock().unwrap();
    let (finished, done) = mpsc::channel();
    switchy_thread::thread::spawn(move || {
        control.set_subject_id("subject-1");
        finished.send(control.active_path()).unwrap();
    });
    let path = done
        .recv_timeout(Duration::from_secs(30))
        .expect("it waited for the write");
    drop(write);
    assert_eq!(path, Some(temp.path().join("runs/run-1")));
}

// Not in simulator builds: that writer has a real thread.
#[cfg(not(feature = "simulator"))]
#[test]
fn non_blocking_guard_flushes_before_manifest_finalization() {
    let temp = tempdir().expect("tempdir");
    let (writer, handle) =
        DiagnosticLogWriter::start(test_config(temp.path().to_path_buf())).expect("start writer");
    let (mut non_blocking_writer, guard) = moosicbox_log_runtime::writer::non_blocking(writer);
    non_blocking_writer
        .write_all(b"queued\n")
        .expect("queue log");
    drop(non_blocking_writer);
    drop(guard);
    drop(handle);

    let run_dir = temp.path().join("runs/run-1");
    let log = switchy_fs::sync::read_to_string(run_dir.join("test_000000.log")).expect("read log");
    assert!(log.contains("queued\n"));
    let manifest = read_manifest(&run_dir);
    assert!(manifest.ended_epoch_ms.is_some());
    assert!(manifest.total_segment_bytes > 0);
}

#[test]
fn unified_mode_writes_single_file() {
    let temp = tempdir().expect("tempdir");
    let mut config = test_config(temp.path().to_path_buf());
    config.mode = DiagnosticLogMode::Unified;
    let (mut writer, _handle) = DiagnosticLogWriter::start(config).expect("start writer");
    writer.write_all(b"hello\n").expect("write log");
    writer.flush().expect("flush log");
    assert_eq!(
        switchy_fs::sync::read_to_string(temp.path().join("test.log")).expect("read log"),
        "hello\n"
    );
}

#[test]
fn many_rotations_stay_within_the_limit_and_keep_the_newest_segments() {
    let temp = tempdir().unwrap();
    let mut config = test_config(temp.path().to_path_buf());
    config.segment_bytes = 200;
    config.max_total_bytes = 2000;
    let (mut writer, handle) = DiagnosticLogWriter::start(config).unwrap();
    for number in 0..1000 {
        writeln!(writer, "line {number:04}").unwrap();
    }
    writer.flush().unwrap();
    let run_dir = temp.path().join("runs/run-1");
    eventually("the own old segments go while the process runs", || {
        size(&logs(&run_dir)) <= 2000
    });
    // The manifest follows the files.
    eventually("the manifest names what is left", || {
        let names = logs(&run_dir)
            .iter()
            .map(|path| path.file_name().unwrap().to_str().unwrap().to_owned())
            .collect::<Vec<_>>();
        switchy_fs::sync::read(run_dir.join(MANIFEST_FILE_NAME))
            .ok()
            .and_then(|bytes| serde_json::from_slice::<DiagnosticLogManifest>(&bytes).ok())
            .is_some_and(|manifest| manifest.segments == names)
    });
    drop(handle);
    let files = logs(&run_dir);
    assert!(files.len() > 2, "more went than had to: {files:?}");
    let newest = switchy_fs::sync::read_to_string(files.last().unwrap()).unwrap();
    assert!(newest.ends_with("line 0999\n"), "{newest}");
}

#[test]
fn a_long_running_process_prunes_at_the_interval() {
    let temp = tempdir().unwrap();
    let mut config = test_config(temp.path().to_path_buf());
    config.max_total_bytes = 5000;
    config.prune_interval = Duration::from_millis(20);
    let (_writer, _handle) = DiagnosticLogWriter::start(config).unwrap();
    // It came after the pruning at the start, or that one spares it.
    for number in 0..3 {
        let mut other = test_config(temp.path().to_path_buf());
        other.run_id = format!("other-{number}");
        let (mut writer, handle) = DiagnosticLogWriter::start(other).unwrap();
        writer.write_all(&[b'x'; 6000]).unwrap();
        writer.flush().unwrap();
        let dir = handle.active_path().unwrap();
        assert!(switchy_fs::exists(&dir), "a live run was deleted");
        drop((writer, handle));
        eventually("the dead run goes", || !switchy_fs::exists(&dir));
    }
}

#[test]
fn a_rotation_survives_the_loss_of_the_directory() {
    let temp = tempdir().unwrap();
    let mut config = test_config(temp.path().to_path_buf());
    config.segment_bytes = 10;
    let (mut writer, _handle) = DiagnosticLogWriter::start(config).unwrap();
    // Windows does not delete a file that is open.
    if switchy_fs::sync::remove_dir_all(temp.path().join("runs")).is_ok() {
        writer.write_all(b"after\n").unwrap();
        writer.flush().unwrap();
        let files = logs(&temp.path().join("runs/run-1"));
        assert_eq!(switchy_fs::sync::read(&files[0]).unwrap(), b"after\n");
    }
}

#[test]
fn a_segment_takes_half_of_the_total_at_most() {
    let mut config = test_config(PathBuf::new());
    for (segment, total, expected) in [
        (8, 64, (8, 8)),
        (8, 20, (8, 2)),
        (8, 16, (8, 2)),
        (8, 15, (7, 2)),
        (8, 10, (5, 2)),
        (8, 1, (1, 1)),
        (0, 10, (5, 2)),
        (
            8,
            0,
            (8, usize::try_from(u64::MAX / 8).unwrap_or(usize::MAX)),
        ),
        (0, 0, (u64::MAX, 1)),
    ] {
        config.segment_bytes = segment;
        config.max_total_bytes = total;
        let limit = config.segment_limit();
        assert_eq!((limit.bytes, limit.segments), expected, "{segment} {total}");
    }
}

/// With a total of less than two full segments, a new segment must not cost
/// the one that just filled up.
#[test]
fn a_small_total_keeps_the_newest_lines_when_a_segment_is_full() {
    for mode in [DiagnosticLogMode::Unified, DiagnosticLogMode::Segmented] {
        let temp = tempdir().unwrap();
        let mut config = test_config(temp.path().to_path_buf());
        config.mode = mode;
        config.segment_bytes = 8000;
        // The manifest of a run counts too, but is small against it.
        config.max_total_bytes = 10_000;
        let dir = match mode {
            DiagnosticLogMode::Segmented => temp.path().join("runs/run-1"),
            _ => temp.path().to_path_buf(),
        };
        let (mut writer, _handle) = DiagnosticLogWriter::start(config).unwrap();
        for number in 0..500 {
            writeln!(writer, "line {number:094}").unwrap();
            writer.flush().unwrap();
            if mode == DiagnosticLogMode::Segmented && number % 40 == 0 {
                eventually("old segments go", || size(&logs(&dir)) <= 10_000);
            }
            // 40 lines are 4000 bytes: they fit the segment before this one.
            // Segments are named in their order; `test.log` is the first.
            let oldest = number.max(40) - 40;
            let text = logs(&dir)
                .iter()
                .map(|path| switchy_fs::sync::read_to_string(path).unwrap_or_default())
                .collect::<String>();
            for kept in oldest..=number {
                assert!(
                    text.contains(&format!("line {kept:094}\n")),
                    "{mode:?}: line {kept} is gone after {number}"
                );
            }
        }
        eventually("the total is kept", || size(&logs(&dir)) <= 10_000);
    }
}

#[cfg_attr(
    feature = "simulator",
    expect(
        clippy::redundant_clone,
        reason = "the part that uses it again is left out"
    )
)]
#[test]
fn a_unified_log_is_bounded_and_loses_its_old_segments() {
    let temp = tempdir().unwrap();
    let mut config = test_config(temp.path().to_path_buf());
    config.mode = DiagnosticLogMode::Unified;
    config.segment_bytes = 200;
    config.max_total_bytes = 2000;
    let (mut writer, handle) = DiagnosticLogWriter::start(config.clone()).unwrap();
    for number in 0..1000 {
        writeln!(writer, "line {number:04}").unwrap();
        assert!(size(&logs(temp.path())) <= 2000);
    }
    assert_eq!(logs(temp.path()).len(), 10);
    drop((writer, handle));
    // Simulated files take their times from the clock only.
    #[cfg(not(feature = "simulator"))]
    {
        let old = switchy_time::now() - Duration::from_hours(3 * 24);
        for path in logs(temp.path()) {
            let file = std::fs::File::options().append(true).open(path).unwrap();
            file.set_modified(old).unwrap();
        }
        config.retention_days = 2;
        let (_writer, _handle) = DiagnosticLogWriter::start(config).unwrap();
        // But for the newest, which others may write to.
        eventually("the old segments go", || logs(temp.path()).len() == 1);
        let left = switchy_fs::sync::read_to_string(&logs(temp.path())[0]).unwrap();
        assert!(left.ends_with("line 0999\n"), "{left}");
    }
}

/// What the test's child processes do, as `BMUX_LOG_TEST_CHILD` tells them.
/// Without it, this is no test.
//
// Not in simulator builds, as all that follows: these are real processes.
#[cfg(not(feature = "simulator"))]
#[test]
fn child() {
    let Some(root) = std::env::var_os("BMUX_LOG_TEST_CHILD") else {
        return;
    };
    let mut config = test_config(root.into());
    config.run_id = std::env::var("BMUX_LOG_TEST_RUN").unwrap();
    config.segment_bytes = 400;
    let line = format!("{} line", config.run_id);
    config.max_total_bytes = 4000;
    let (mut writer, handle) = DiagnosticLogWriter::start(config).unwrap();
    for number in 0..100 {
        writer
            .write_all(format!("{line} {number:03}\n").as_bytes())
            .unwrap();
    }
    writer.flush().unwrap();
    assert!(handle.active_path().unwrap().join("run.lock").exists());
    println!("written");
    // Until the parent closes the pipe, or kills this process.
    let _ = io::stdin().read_line(&mut String::new());
    writer.write_all(b"last\n").unwrap();
    writer.flush().unwrap();
}

#[cfg(not(feature = "simulator"))]
fn start_child(root: &Path, run: &str) -> Child {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args(["--exact", "--nocapture", "tests::child"])
        .env("BMUX_LOG_TEST_CHILD", root)
        .env("BMUX_LOG_TEST_RUN", run)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped());
    let _starting = process_starts();
    command.spawn().unwrap()
}

#[cfg(not(feature = "simulator"))]
fn wait_until_written(child: &mut Child) {
    use std::io::BufRead as _;
    let output = io::BufReader::new(child.stdout.as_mut().unwrap());
    assert!(
        output.lines().any(|line| line.unwrap().contains("written")),
        "the child failed"
    );
}

#[cfg(not(feature = "simulator"))]
#[test]
fn many_starts_at_once_delete_no_live_run_and_then_every_dead_one() {
    let temp = tempdir().unwrap();
    let runs = temp.path().join("runs");
    let names = (0..12)
        .map(|run| format!("child-{run}"))
        .collect::<Vec<_>>();
    let mut children = names
        .iter()
        .map(|name| start_child(temp.path(), name))
        .collect::<Vec<_>>();
    children.iter_mut().for_each(wait_until_written);
    // Together they are over the limit, which each has enforced at its start.
    for name in &names {
        assert!(!logs(&runs.join(name)).is_empty(), "{name} lost its log");
    }
    // Half are killed without a chance to say that they ended.
    let mut live = children.split_off(6);
    for child in &mut children {
        child.kill().unwrap();
        child.wait().unwrap();
    }
    let mut config = test_config(temp.path().to_path_buf());
    config.max_total_bytes = 1;
    let (_writer, _handle) = DiagnosticLogWriter::start(config).unwrap();
    eventually("the killed runs go", || {
        names[..6].iter().all(|name| !runs.join(name).exists())
    });
    // Before any of the others ends: from then on, its run may go as well.
    for name in &names[6..] {
        let files = logs(&runs.join(name));
        let newest = switchy_fs::sync::read_to_string(files.last().unwrap()).unwrap();
        assert!(newest.ends_with("line 099\n"), "{name}: {newest}");
    }
    for child in &mut live {
        drop(child.stdin.take());
        assert!(child.wait().unwrap().success());
    }
}
