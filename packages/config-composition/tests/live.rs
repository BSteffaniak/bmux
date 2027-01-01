//! A configuration that follows its files: what is noticed, what is taken, what is refused.
use bmux_config_composition::{
    ErrorKind, Layer, Layered, LiveSource, LoadContext, Loader, Problem, Reading, Reload,
    ReloadRules, Reloader, Requirement, SearchBoundary, SearchPolicy, Timing, dotted, keys,
};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use switchy_fs::sync as fs;
use switchy_thread::sync::{Condvar, Mutex};

#[derive(Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Settings {
    #[serde(default)]
    size: u8,
    #[serde(default)]
    port: u16,
    #[serde(default)]
    name: String,
}

struct Dir(PathBuf);
impl Dir {
    fn new() -> Self {
        // Steps of a simulated clock are of a length of their own in each run, up to days.
        #[cfg(feature = "simulator")]
        switchy_time::simulator::set_step_multiplier(1);
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let path = std::env::temp_dir().join(format!(
            "bmux-live-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&path).unwrap();
        Self(fs::canonicalize(path).unwrap())
    }
    fn file(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
    /// Write a file at a time of its own: filesystems count time in steps, of up to 16 ms, and
    /// a write in the step of the last look goes unseen until the confirming reading.
    fn write(&self, name: &str, text: &str) {
        switchy_thread::thread::sleep(Duration::from_millis(20));
        fs::write(self.file(name), text).unwrap();
    }
}
impl Drop for Dir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn rules() -> ReloadRules {
    ReloadRules::new()
        .with(&[], Reload::Live)
        .with(&["port"], Reload::Restart)
}
fn loader(dir: &Dir) -> Loader {
    let file = |name: &str| Layer::File {
        path: dir.file(name),
        requirement: Requirement::Optional,
    };
    Loader::builder()
        .layer("global", file("global.toml"))
        .layer("local", file("local.toml"))
        .build()
        .unwrap()
}
fn context(dir: &Path) -> LoadContext {
    LoadContext::new(dir.to_owned(), BTreeMap::new()).unwrap()
}
fn source(dir: &Dir) -> Layered<Settings> {
    Layered::new(loader(dir), context(&dir.0), rules())
}

/// A reloader and a clock that only moves when told.
struct Bench<S: LiveSource> {
    reloader: Reloader<S>,
    now: Instant,
}
impl<S: LiveSource> Bench<S> {
    fn new(source: S) -> Self {
        Self {
            reloader: Reloader::open(source, Timing::default()).unwrap(),
            now: Instant::now(),
        }
    }
    fn pass(&mut self, millis: u64) {
        self.now += Duration::from_millis(millis);
        self.reloader.poll(self.now);
    }
    /// Notice a change, and let it settle.
    fn settle(&mut self) {
        self.pass(250);
        self.pass(100);
    }
}

#[test]
fn an_edit_is_published_once_with_the_next_number() {
    let dir = Dir::new();
    dir.write("global.toml", "size = 1\n");
    let mut bench = Bench::new(source(&dir));
    let live = bench.reloader.live();
    let mut subscription = live.subscribe();
    let first = live.current();
    assert_eq!((first.number(), first.size), (1, 1));

    dir.write("global.toml", "size = 22\n");
    bench.settle();
    let update = subscription.try_changed().unwrap();
    assert!(update.is_new && update.problem.is_none());
    assert_eq!((update.snapshot.number(), update.snapshot.size), (2, 22));
    assert_eq!(first.size, 1, "a held snapshot stays as it is");

    // The same settings written differently are no news.
    dir.write("global.toml", "# comment\nsize = 22\n");
    bench.settle();
    bench.pass(5000);
    assert!(subscription.try_changed().is_none());
    assert_eq!(live.number(), 2);
}

#[test]
fn an_invalid_edit_keeps_the_last_good_one_and_says_where_without_the_value() {
    let dir = Dir::new();
    dir.write("global.toml", "size = 1\n");
    dir.write("local.toml", "name = 'mine'\n");
    let mut bench = Bench::new(source(&dir));
    let live = bench.reloader.live();
    let mut subscription = live.subscribe();
    let file = dir.file("local.toml").display().to_string();

    for (text, kind, expected) in [
        (
            "name = 'mine'\n\nsize = 'hunter2'\n",
            ErrorKind::Decode,
            format!("{file}:3:1: size: expected u8"),
        ),
        (
            "name = 'mine'\nsize = = hunter2\n",
            ErrorKind::Parse,
            format!("{file}:2:8: the text is not valid"),
        ),
        (
            "hunter2 = 1\nsize = 300\n",
            ErrorKind::Decode,
            format!("{file}:1:1: hunter2: no such setting"),
        ),
    ] {
        dir.write("local.toml", text);
        bench.settle();
        let update = subscription.try_changed().unwrap();
        let problem = update.problem.unwrap();
        assert!(!update.is_new);
        assert_eq!((problem.kind, problem.to_string()), (kind, expected));
        assert!(!format!("{problem:?}").contains("hunter2"));
        assert_eq!(
            (live.current().size, live.current().name.as_str()),
            (1, "mine")
        );
    }
    assert!(live.problem().is_some());
    // Reading it again finds the same problem, which is told once.
    bench.pass(5000);
    assert!(subscription.try_changed().is_none());

    // Put back as it was: no new snapshot, but the problem is gone.
    dir.write("local.toml", "name = 'mine'\n");
    bench.settle();
    let update = subscription.try_changed().unwrap();
    assert!(!update.is_new && update.problem.is_none());
    assert_eq!(live.number(), 1);
}

#[test]
fn an_edit_of_a_file_that_a_failed_reading_did_not_reach_is_noticed() {
    let dir = Dir::new();
    dir.write("global.toml", "size = 1\n");
    dir.write("local.toml", "name = 'a'\n");
    let mut bench = Bench::new(source(&dir));
    let live = bench.reloader.live();
    fs::remove_file(dir.file("global.toml")).unwrap();
    fs::create_dir(dir.file("global.toml")).unwrap();
    bench.settle();
    assert_eq!(live.problem().unwrap().kind, ErrorKind::NotRegular);
    let mut subscription = live.subscribe();
    dir.write("local.toml", "name = 'bb'\n");
    bench.settle();
    assert!(subscription.try_changed().is_some(), "it was read again");
    fs::remove_dir(dir.file("global.toml")).unwrap();
    bench.settle();
    let current = live.current();
    assert_eq!((current.size, current.name.as_str()), (0, "bb"));
}

#[test]
fn a_source_can_appear_and_go() {
    let dir = Dir::new();
    dir.write("global.toml", "size = 1\n");
    let mut bench = Bench::new(source(&dir));
    let live = bench.reloader.live();
    dir.write("local.toml", "size = 2\n");
    bench.settle();
    assert_eq!((live.number(), live.current().size), (2, 2));
    fs::remove_file(dir.file("local.toml")).unwrap();
    bench.settle();
    assert_eq!((live.number(), live.current().size), (3, 1));
    // An editor that saves by renaming a new file into place.
    dir.write("global.toml.new", "size = 7\n");
    fs::rename(dir.file("global.toml.new"), dir.file("global.toml")).unwrap();
    bench.settle();
    assert_eq!((live.number(), live.current().size), (4, 7));
}

#[test]
fn a_required_source_that_goes_is_a_problem_not_a_default() {
    let dir = Dir::new();
    dir.write("only.toml", "size = 1\n");
    let loader = Loader::builder()
        .file("only", Some(&dir.file("only.toml")), Requirement::Required)
        .build()
        .unwrap();
    let mut bench = Bench::new(Layered::<Settings>::new(loader, context(&dir.0), rules()));
    let live = bench.reloader.live();
    fs::remove_file(dir.file("only.toml")).unwrap();
    bench.settle();
    assert_eq!((live.number(), live.current().size), (1, 1));
    assert_eq!(
        live.problem().unwrap().to_string(),
        format!(
            "{}: the file does not exist",
            dir.file("only.toml").display()
        )
    );
}

/// Counts how often its files are read.
struct Counted(Layered<Settings>, Arc<AtomicUsize>);
impl LiveSource for Counted {
    type Value = Settings;
    fn read(&mut self) -> Reading {
        self.1.fetch_add(1, Ordering::Relaxed);
        self.0.read()
    }
    fn decode(
        &self,
        document: &bmux_config_composition::Document,
    ) -> Result<Settings, Box<Problem>> {
        self.0.decode(document)
    }
    fn rules(&self) -> Arc<ReloadRules> {
        self.0.rules()
    }
}

/// Reads while an editor has just emptied the file and not written it yet, when told to.
struct MidWrite(Layered<Settings>, PathBuf, Arc<AtomicUsize>);
impl LiveSource for MidWrite {
    type Value = Settings;
    fn read(&mut self) -> Reading {
        if self.2.swap(0, Ordering::Relaxed) == 0 {
            return self.0.read();
        }
        let text = fs::read(&self.1).unwrap();
        fs::write(&self.1, "").unwrap();
        let reading = self.0.read();
        switchy_thread::thread::sleep(Duration::from_millis(20));
        fs::write(&self.1, text).unwrap();
        reading
    }
    fn decode(
        &self,
        document: &bmux_config_composition::Document,
    ) -> Result<Settings, Box<Problem>> {
        self.0.decode(document)
    }
    fn rules(&self) -> Arc<ReloadRules> {
        self.0.rules()
    }
}

#[test]
fn a_file_emptied_to_be_written_anew_is_not_taken_for_an_empty_one() {
    let dir = Dir::new();
    dir.write("global.toml", "size = 1\n");
    let mid_write = Arc::new(AtomicUsize::new(0));
    let mut bench = Bench::new(MidWrite(
        source(&dir),
        dir.file("global.toml"),
        mid_write.clone(),
    ));
    let live = bench.reloader.live();
    dir.write("global.toml", "size = 22\n");
    bench.pass(250);
    mid_write.store(1, Ordering::Relaxed);
    bench.pass(100);
    assert_eq!((live.number(), live.current().size), (1, 1));
    bench.settle();
    assert_eq!((live.number(), live.current().size), (2, 22));
    // Nor by the reading that confirms the last one.
    mid_write.store(1, Ordering::Relaxed);
    bench.pass(5000);
    assert_eq!(mid_write.load(Ordering::Relaxed), 0);
    bench.settle();
    assert_eq!((live.number(), live.current().size), (2, 22));
}

#[test]
fn a_burst_of_writes_is_read_once_and_an_endless_one_now_and_then() {
    let dir = Dir::new();
    dir.write("global.toml", "size = 0\n");
    let reads = Arc::new(AtomicUsize::new(0));
    let mut bench = Bench::new(Counted(source(&dir), reads.clone()));
    let live = bench.reloader.live();
    let count = || reads.load(Ordering::Relaxed);
    bench.pass(0);
    assert_eq!(count(), 1);
    // The states in between are incomplete on purpose.
    for step in 0..10 {
        dir.write("global.toml", &format!("size = '{}", "x".repeat(step)));
        bench.pass(50);
    }
    dir.write("global.toml", "size = 9\n");
    bench.pass(50);
    assert_eq!((count(), live.number()), (1, 1));
    bench.pass(100);
    assert_eq!((count(), live.number(), live.current().size), (2, 2, 9));
    assert!(live.problem().is_none());

    for step in 0..60_usize {
        dir.write("global.toml", &format!("size = 3 #{}\n", "x".repeat(step)));
        bench.pass(50);
    }
    assert_eq!(live.current().size, 3, "3 s of writes do not hold it off");
    assert!(count() <= 4, "{} reads", count());
}

#[test]
fn reading_takes_no_disk_access() {
    let dir = Dir::new();
    dir.write("global.toml", "size = 1\n");
    let reads = Arc::new(AtomicUsize::new(0));
    let bench = Bench::new(Counted(source(&dir), reads.clone()));
    let live = bench.reloader.live();
    let mut subscription = live.subscribe();
    // With the files gone and nobody polling, the handle still answers, as before.
    fs::remove_dir_all(&dir.0).unwrap();
    for _ in 0..1000 {
        assert_eq!(live.current().size, 1);
        assert!(subscription.try_changed().is_none());
    }
    assert_eq!(reads.load(Ordering::Relaxed), 1);
}

#[test]
fn a_setting_that_needs_a_restart_is_reported_and_the_rest_taken() {
    let dir = Dir::new();
    dir.write("global.toml", "size = 1\nport = 80\n");
    let mut bench = Bench::new(source(&dir));
    let live = bench.reloader.live();
    dir.write("global.toml", "size = 2\nport = 8080\n");
    bench.settle();
    let current = live.current();
    assert_eq!((current.size, current.port), (2, 80));
    assert_eq!(current.awaiting_restart(), [keys(&["port"])]);
    // Invalid is invalid, also where the value would not have been taken.
    dir.write("global.toml", "size = 3\nport = -1\n");
    bench.settle();
    assert_eq!(dotted(&live.problem().unwrap().key), "port");
    assert_eq!(live.current().size, 2);
    // Taken back, nothing waits.
    dir.write("global.toml", "size = 2\nport = 80\n");
    bench.settle();
    assert!(live.current().awaiting_restart().is_empty());
    assert!(live.problem().is_none());
}

#[test]
fn a_check_of_the_program_is_found_in_its_file() {
    let dir = Dir::new();
    dir.write("global.toml", "size = 1\n");
    let source = source(&dir).check(|settings| {
        if settings.size > 10 {
            return Err(Problem::new(ErrorKind::Decode, "at most 10")
                .about(keys(&["size"]))
                .into());
        }
        Ok(())
    });
    let mut bench = Bench::new(source);
    dir.write("global.toml", "\nsize = 11\n");
    bench.settle();
    assert_eq!(
        bench.reloader.live().problem().unwrap().to_string(),
        format!(
            "{}:2:1: size: at most 10",
            dir.file("global.toml").display()
        )
    );
}

#[test]
fn only_what_the_capture_looked_at_is_watched() {
    let dir = Dir::new();
    fs::create_dir_all(dir.file("a/b/c")).unwrap();
    dir.write("a/.root", "");
    dir.write("a/settings.toml", "size = 1\n");
    let loader = Loader::builder()
        .layer(
            "project",
            Layer::AncestorSearch {
                start: None,
                file_name: "settings.toml".into(),
                max_depth: 20,
                policy: SearchPolicy {
                    boundary: SearchBoundary::Marker(".root".into()),
                    ..SearchPolicy::default()
                },
            },
        )
        .build()
        .unwrap();
    let mut bench = Bench::new(Layered::<Settings>::new(
        loader,
        context(&dir.file("a/b/c")),
        rules(),
    ));
    let live = bench.reloader.live();
    let watched: Vec<_> = bench
        .reloader
        .watched()
        .paths()
        .map(|path| path.strip_prefix(&dir.0).unwrap().to_owned())
        .collect();
    assert_eq!(
        watched,
        [
            "a",
            "a/.root",
            "a/b",
            "a/b/.root",
            "a/b/c",
            "a/b/c/.root",
            "a/b/c/settings.toml",
            "a/b/settings.toml",
            "a/settings.toml",
        ]
        .map(PathBuf::from)
    );
    // Above the marker nothing is looked for, and other files of a searched directory are
    // nobody's business.
    dir.write("settings.toml", "size = 9\n");
    dir.write("a/b/other.toml", "size = 9\n");
    let before = bench.reloader.watched().clone();
    assert!(before == before.look_again());
    // A place that was empty is one of the sources.
    dir.write("a/b/settings.toml", "size = 2\n");
    bench.settle();
    assert_eq!(live.current().size, 2);
}

#[test]
fn fragments_come_and_go_with_their_directory_entries() {
    let dir = Dir::new();
    let loader = Loader::builder()
        .layer(
            "fragments",
            Layer::Fragments {
                directory: dir.file("conf.d"),
                extension: "toml".into(),
                requirement: Requirement::Optional,
            },
        )
        .build()
        .unwrap();
    let mut bench = Bench::new(Layered::<Settings>::new(loader, context(&dir.0), rules()));
    let live = bench.reloader.live();
    fs::create_dir(dir.file("conf.d")).unwrap();
    dir.write("conf.d/1.toml", "size = 1\n");
    bench.settle();
    assert_eq!(live.current().size, 1);
    // Written right after the reading, the directory can still have the same time, as on ext4.
    // Then only the confirming reading finds the file.
    fs::write(dir.file("conf.d/2.toml"), "size = 2\n").unwrap();
    bench.settle();
    bench.pass(2000);
    assert_eq!(live.current().size, 2);
    // Later it has another time, and the next look is enough.
    dir.write("conf.d/3.toml", "size = 3\n");
    bench.settle();
    assert_eq!(live.current().size, 3);
}

#[cfg(unix)]
#[test]
fn a_symbolic_link_that_leads_elsewhere_is_a_change() {
    let dir = Dir::new();
    dir.write("one", "size = 1\n");
    dir.write("two", "size = 2\n");
    fs::symlink("one", dir.file("global.toml")).unwrap();
    let mut bench = Bench::new(source(&dir));
    fs::remove_file(dir.file("global.toml")).unwrap();
    fs::symlink("two", dir.file("global.toml")).unwrap();
    bench.settle();
    assert_eq!(bench.reloader.live().current().size, 2);
}

#[cfg(unix)]
#[test]
fn a_link_that_leads_nowhere_is_a_problem_and_a_removed_one_is_not() {
    use switchy_fs::sync::symlink;
    // The file itself, and a directory on the way to it.
    for (link, target, file) in [
        ("local.toml", "store/a.toml", "store/a.toml"),
        ("etc", "store", "store/local.toml"),
    ] {
        let dir = Dir::new();
        fs::create_dir(dir.file("store")).unwrap();
        dir.write(file, "size = 1\n");
        symlink(dir.file(target), dir.file(link)).unwrap();
        let path = dir.file(if link == "etc" {
            "etc/local.toml"
        } else {
            link
        });
        let layer = Layer::File {
            path: path.clone(),
            requirement: Requirement::Optional,
        };
        let loader = Loader::builder().layer("local", layer).build().unwrap();
        let mut bench = Bench::new(Layered::<Settings>::new(loader, context(&dir.0), rules()));
        let live = bench.reloader.live();

        fs::rename(dir.file("store"), dir.file("gone")).unwrap();
        bench.settle();
        assert_eq!((live.number(), live.current().size), (1, 1), "{link}");
        assert_eq!(
            live.problem().unwrap().to_string(),
            format!("{}: it is a link that leads nowhere", path.display())
        );
        // The target is back.
        fs::rename(dir.file("gone"), dir.file("store")).unwrap();
        bench.settle();
        assert_eq!((live.number(), live.problem()), (1, None), "{link}");
        // Now somebody means it.
        fs::rename(dir.file("store"), dir.file("gone")).unwrap();
        bench.settle();
        assert!(live.problem().is_some());
        fs::remove_file(dir.file(link)).unwrap();
        bench.settle();
        assert_eq!((live.current().size, live.problem()), (0, None), "{link}");
    }
}

#[test]
fn consumers_wait_for_a_new_number_in_threads_and_futures() {
    let dir = Dir::new();
    dir.write("global.toml", "size = 1\n");
    let reloader = Reloader::open(source(&dir), Timing::default()).unwrap();
    let live = reloader.live();
    let watcher = reloader.watch().unwrap();
    let threads: Vec<_> = (0..2)
        .map(|_| {
            let mut subscription = live.subscribe();
            switchy_thread::thread::spawn(move || {
                subscription
                    .changed_within(Duration::from_secs(20))
                    .map(|update| update.snapshot.size)
            })
        })
        .collect();
    let waiting = live.clone();
    let future = switchy_thread::thread::spawn(move || block_on(waiting.newer_than(1)).size);
    dir.write("global.toml", "size = 22\n");
    for thread in threads {
        assert_eq!(thread.join().unwrap(), Some(22));
    }
    assert_eq!(future.join().unwrap(), 22);
    drop(watcher);
    // Without its watcher the configuration stays as it is.
    let mut subscription = live.subscribe();
    dir.write("global.toml", "size = 3\n");
    assert!(
        subscription
            .changed_within(Duration::from_millis(600))
            .is_none()
    );
}

#[test]
fn whoever_changed_a_file_need_not_wait_for_the_next_look() {
    let dir = Dir::new();
    dir.write("global.toml", "size = 1\n");
    let hour = Duration::from_secs(3600);
    let rarely = Timing {
        interval: hour,
        quiet: hour,
        gather: hour,
        confirm: hour,
        untold: hour,
    };
    let reloader = Reloader::open(source(&dir), rarely).unwrap();
    let live = reloader.live();
    let watcher = reloader.watch().unwrap();
    let next = |text: &str| {
        dir.write("global.toml", text);
        assert!(watcher.read_now(Duration::from_secs(20)));
        (live.current().size, live.problem().is_some())
    };
    assert_eq!(next("size = 2\n"), (2, false));
    assert_eq!(next("size =\n"), (2, true));
    assert_eq!(next("size = 3\n"), (3, false));
}

// Not in simulator builds: these watch real files, which the kernel tells of.
/// Rarely looks by the clock, so that what is seen soon was told.
#[cfg(all(target_os = "linux", not(feature = "simulator")))]
fn rests() -> Timing {
    Timing {
        untold: Duration::from_secs(3600),
        ..Timing::default()
    }
}
#[cfg(all(target_os = "linux", not(feature = "simulator")))]
fn told<S: LiveSource + Send + 'static>(reloader: Reloader<S>) -> bmux_config_composition::Watcher
where
    S::Value: Send + Sync + 'static,
{
    reloader
        .watch_told(|wake| {
            let mut watcher = bmux_path_watch::PathWatcher::new(move || wake.wake())?;
            Ok(Box::new(move |paths| watcher.follow(paths.aspects())))
        })
        .unwrap()
}

#[cfg(all(target_os = "linux", not(feature = "simulator")))]
#[test]
fn a_change_the_system_tells_of_is_taken_without_a_look_by_the_clock() {
    let dir = Dir::new();
    dir.write("global.toml", "size = 1\n");
    let reloader = Reloader::open(source(&dir), rests()).unwrap();
    let live = reloader.live();
    let mut subscription = live.subscribe();
    let watcher = told(reloader);
    // Past the confirming reading there is no look but for what is told.
    switchy_thread::thread::sleep(Duration::from_millis(2300));
    let mut next = |change: &dyn Fn()| {
        change();
        let update = subscription
            .changed_within(Duration::from_secs(20))
            .unwrap();
        (update.snapshot.size, update.problem.is_some())
    };
    assert_eq!(next(&|| dir.write("global.toml", "size = 2\n")), (2, false));
    assert_eq!(next(&|| dir.write("local.toml", "size = 3\n")), (3, false));
    assert_eq!(next(&|| dir.write("local.toml", "size =\n")), (3, true));
    let replace = || {
        dir.write("new", "size = 4\n");
        fs::rename(dir.file("new"), dir.file("local.toml")).unwrap();
    };
    assert_eq!(next(&replace), (4, false));
    let remove = || fs::remove_file(dir.file("local.toml")).unwrap();
    assert_eq!(next(&remove), (2, false));
    drop(watcher);
}

/// As a version control system does it that goes to another state.
#[cfg(all(target_os = "linux", not(feature = "simulator")))]
#[test]
fn files_that_change_together_are_told_once() {
    let dir = Dir::new();
    dir.write("global.toml", "size = 1\n");
    dir.write("local.toml", "name = 'one'\n");
    let reloader = Reloader::open(source(&dir), rests()).unwrap();
    let live = reloader.live();
    let mut subscription = live.subscribe();
    let watcher = told(reloader);
    switchy_thread::thread::sleep(Duration::from_millis(2300));
    for (name, text) in [
        ("global.toml", "size = 2\n"),
        ("local.toml", "name = 'two'\n"),
    ] {
        fs::remove_file(dir.file(name)).unwrap();
        fs::write(dir.file(name), text).unwrap();
    }
    let update = subscription
        .changed_within(Duration::from_secs(20))
        .unwrap();
    let settings = (update.snapshot.size, update.snapshot.name.as_str());
    assert_eq!(settings, (2, "two"));
    // Not even the confirming reading finds another.
    let another = subscription.changed_within(Duration::from_millis(2500));
    assert!(another.is_none());
    drop(watcher);
}

#[cfg(all(target_os = "linux", not(feature = "simulator")))]
#[test]
fn a_file_is_told_to_be_empty_only_once_it_stays_so() {
    let dir = Dir::new();
    dir.write("global.toml", "size = 1\n");
    let reloader = Reloader::open(source(&dir), rests()).unwrap();
    let live = reloader.live();
    let mut subscription = live.subscribe();
    let watcher = told(reloader);
    // Whoever writes it takes a while between emptying and filling it.
    dir.write("global.toml", "");
    switchy_thread::thread::sleep(Duration::from_millis(200));
    dir.write("global.toml", "size = 2\n");
    let update = subscription
        .changed_within(Duration::from_secs(20))
        .unwrap();
    assert_eq!(update.snapshot.size, 2);
    dir.write("global.toml", "");
    let update = subscription
        .changed_within(Duration::from_secs(20))
        .unwrap();
    assert_eq!(update.snapshot.size, 0);
    drop(watcher);
}

/// A follower that hears of everything if `complete`, counting how often it is asked.
fn follower(complete: bool, asked: &Arc<AtomicUsize>) -> bmux_config_composition::Follow {
    let asked = asked.clone();
    Box::new(move |_| {
        asked.fetch_add(1, Ordering::Relaxed);
        complete
    })
}

#[test]
fn without_word_of_every_change_the_clock_goes_on() {
    let hour = Duration::from_secs(3600);
    for heard in [Some(false), None] {
        let dir = Dir::new();
        dir.write("global.toml", "size = 1\n");
        let timing = Timing {
            untold: hour,
            ..Timing::default()
        };
        let reloader = Reloader::open(source(&dir), timing).unwrap();
        let mut subscription = reloader.live().subscribe();
        let asked = Arc::default();
        let watcher = reloader
            .watch_told(|_| match heard {
                Some(complete) => Ok(follower(complete, &asked)),
                None => Err(std::io::ErrorKind::Unsupported.into()),
            })
            .unwrap();
        dir.write("global.toml", "size = 2\n");
        let update = subscription
            .changed_within(Duration::from_secs(20))
            .unwrap();
        assert_eq!(update.snapshot.size, 2, "{heard:?}");
        drop(watcher);
        assert!(asked.load(Ordering::Relaxed) <= 1);
    }
}

/// What the kernel lets one person watch, which editors use up, too. A user namespace has limits
/// of its own, so nobody else runs into these.
#[cfg(all(target_os = "linux", not(feature = "simulator")))]
#[test]
fn a_change_is_taken_where_no_more_can_be_watched() {
    for (limit, most) in [("max_inotify_instances", 0), ("max_inotify_watches", 2)] {
        let limited = |program: &[&str]| {
            std::process::Command::new("unshare")
                .args(["--user", "--map-root-user", "sh", "-c"])
                .arg(format!(
                    "echo {most} > /proc/sys/user/{limit} && exec \"$@\""
                ))
                .arg("sh")
                .args(program)
                .output()
        };
        if !limited(&["true"]).is_ok_and(|done| done.status.success()) {
            eprintln!("not tested: this machine lets nobody have a namespace");
            return;
        }
        let this = std::env::current_exe().unwrap();
        let test = ["--exact", "--ignored", "limited_to_few_watches"];
        let done = limited(&[&[this.to_str().unwrap()][..], &test].concat()).unwrap();
        let said = String::from_utf8_lossy(&done.stdout);
        assert!(
            done.status.success() && said.contains("1 passed"),
            "{limit}: {said}{}",
            String::from_utf8_lossy(&done.stderr)
        );
    }
}

#[cfg(all(target_os = "linux", not(feature = "simulator")))]
#[test]
#[ignore = "run by a_change_is_taken_where_no_more_can_be_watched, where few can be watched"]
fn limited_to_few_watches() {
    let dir = Dir::new();
    dir.write("global.toml", "size = 1\n");
    let reloader = Reloader::open(source(&dir), rests()).unwrap();
    let mut subscription = reloader.live().subscribe();
    let hears = match bmux_path_watch::PathWatcher::new(|| {}) {
        Ok(mut watcher) => watcher.follow([(dir.file("global.toml").as_path(), true)]),
        Err(_) => false,
    };
    assert!(!hears, "more can be watched");
    let watcher = told(reloader);
    for size in 2..5 {
        dir.write("global.toml", &format!("size = {size}\n"));
        let update = subscription
            .changed_within(Duration::from_secs(20))
            .unwrap();
        assert_eq!(update.snapshot.size, size);
    }
    drop(watcher);
}

/// Settings whose rules somebody else changes.
struct Ruled {
    source: Layered<Settings>,
    rules: Arc<std::sync::Mutex<(Arc<ReloadRules>, Option<bmux_config_composition::Wake>)>>,
}
impl LiveSource for Ruled {
    type Value = Settings;
    fn read(&mut self) -> Reading {
        self.source.read()
    }
    fn decode(
        &self,
        document: &bmux_config_composition::Document,
    ) -> Result<Settings, Box<Problem>> {
        self.source.decode(document)
    }
    fn rules(&self) -> Arc<ReloadRules> {
        self.rules.lock().unwrap().0.clone()
    }
    fn tell_of_rules(&mut self, wake: bmux_config_composition::Wake) -> bool {
        self.rules.lock().unwrap().1 = Some(wake);
        true
    }
}

#[test]
fn other_rules_are_taken_when_the_source_tells_of_them() {
    let dir = Dir::new();
    dir.write("global.toml", "port = 1\n");
    let rules = Arc::new(std::sync::Mutex::new((Arc::new(rules()), None)));
    let ruled = Ruled {
        source: source(&dir),
        rules: rules.clone(),
    };
    let timing = Timing {
        untold: Duration::from_secs(3600),
        confirm: Duration::from_millis(50),
        ..Timing::default()
    };
    let reloader = Reloader::open(ruled, timing).unwrap();
    let live = reloader.live();
    let mut subscription = live.subscribe();
    dir.write("global.toml", "port = 2\n");
    let asked = Arc::default();
    let watcher = reloader.watch_told(|_| Ok(follower(true, &asked))).unwrap();
    let update = subscription
        .changed_within(Duration::from_secs(20))
        .unwrap();
    assert_eq!(update.snapshot.port, 1);
    assert_eq!(update.snapshot.awaiting_restart().len(), 1);
    // Past the confirming reading.
    switchy_thread::thread::sleep(Duration::from_millis(300));
    let wake = {
        let mut shared = rules.lock().unwrap();
        shared.0 = Arc::new(ReloadRules::new().with(&[], Reload::Live));
        shared.1.clone().unwrap()
    };
    wake.wake();
    let update = subscription
        .changed_within(Duration::from_secs(20))
        .unwrap();
    assert_eq!(update.snapshot.port, 2);
    drop(watcher);
    // It may be called for longer than there is somebody to look.
    wake.wake();
}

/// The smallest executor: no async runtime is needed to wait.
fn block_on<F: Future>(future: F) -> F::Output {
    #[derive(Default)]
    struct Woken(Mutex<bool>, Condvar);
    impl std::task::Wake for Woken {
        fn wake(self: Arc<Self>) {
            *self.0.lock().unwrap() = true;
            self.1.notify_one();
        }
    }
    let woken = Arc::new(Woken::default());
    let waker = Arc::clone(&woken).into();
    let mut future = std::pin::pin!(future);
    loop {
        if let std::task::Poll::Ready(value) = future
            .as_mut()
            .poll(&mut std::task::Context::from_waker(&waker))
        {
            return value;
        }
        let again = woken.0.lock().unwrap();
        *woken.1.wait_while(again, |woken| !*woken).unwrap() = false;
    }
}
