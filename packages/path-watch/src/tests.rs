use super::PathWatcher;
use std::fs;
use std::io::Write as _;
use std::os::unix::fs::{PermissionsExt as _, symlink};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{Receiver, channel};
use std::time::Duration;

/// Long enough for a busy machine.
const TOLD: Duration = Duration::from_secs(20);
/// Long enough to notice what should not be told, on most runs.
const UNTOLD: Duration = Duration::from_millis(100);

struct Dir(PathBuf);
impl Dir {
    fn new() -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let path = bmux_test_tmp::root().join(format!(
            "bmux-path-watch-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }
    fn at(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
    fn write(&self, name: &str, text: &str) {
        fs::create_dir_all(self.at(name).parent().unwrap()).unwrap();
        fs::write(self.at(name), text).unwrap();
    }
}
impl Drop for Dir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Bench {
    watcher: PathWatcher,
    told: Receiver<()>,
    paths: Vec<(PathBuf, bool)>,
}
impl Bench {
    fn new(paths: &[(PathBuf, bool)]) -> Self {
        let (tell, told) = channel();
        let mut bench = Self {
            watcher: PathWatcher::new(move || {
                let _ = tell.send(());
            })
            .unwrap(),
            told,
            paths: paths.to_vec(),
        };
        assert!(bench.follow());
        bench
    }
    fn file(path: PathBuf) -> Self {
        Self::new(&[(path, true)])
    }
    fn follow(&mut self) -> bool {
        let paths = self.paths.iter();
        self.watcher
            .follow(paths.map(|(path, contents)| (path.as_path(), *contents)))
    }
    /// `change` is told; follow what is there now.
    fn hears(&mut self, what: &str, change: impl FnOnce()) {
        change();
        assert!(self.told.recv_timeout(TOLD).is_ok(), "{what} is not told");
        assert!(self.follow(), "after {what}");
        self.is_quiet(what);
    }
    fn ignores(&self, what: &str, change: impl FnOnce()) {
        change();
        assert!(self.told.recv_timeout(UNTOLD).is_err(), "{what} is told");
    }
    /// Take what else the last change told.
    fn is_quiet(&self, what: &str) {
        for _ in 0..100 {
            if self.told.recv_timeout(UNTOLD).is_err() {
                return;
            }
        }
        panic!("{what} is told on and on");
    }
}

#[test]
fn a_file_is_heard_of_however_it_is_written() {
    let dir = Dir::new();
    dir.write("file", "one");
    let file = dir.at("file");
    let mut bench = Bench::file(file.clone());
    bench.hears("a write", || dir.write("file", "two"));
    bench.hears("an appended write", || {
        let mut open = fs::OpenOptions::new().append(true).open(&file).unwrap();
        open.write_all(b"three").unwrap();
    });
    bench.hears("a replacement", || {
        dir.write("new", "four");
        fs::rename(dir.at("new"), &file).unwrap();
    });
    bench.hears("a write after it", || dir.write("file", "five"));
    bench.hears("a backup's name", || {
        fs::rename(&file, dir.at("file~")).unwrap();
    });
    bench.hears("the file written anew", || dir.write("file", "six"));
    bench.hears("a removal", || fs::remove_file(&file).unwrap());
    bench.hears("the file's return", || dir.write("file", "seven"));
    bench.hears("its rights", || {
        fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
    });
}

#[test]
fn nothing_is_told_of_the_file_s_neighbours() {
    let dir = Dir::new();
    dir.write("file", "one");
    dir.write("other", "one");
    let bench = Bench::file(dir.at("file"));
    bench.ignores("a write to another file", || dir.write("other", "two"));
    bench.ignores("another file", || dir.write("third", ""));
    bench.ignores("its removal", || fs::remove_file(dir.at("third")).unwrap());
    bench.ignores("reading", || drop(fs::read(dir.at("file")).unwrap()));
}

#[test]
fn a_path_is_followed_while_its_directories_come_and_go() {
    let dir = Dir::new();
    let mut bench = Bench::file(dir.at("a/b/file"));
    bench.hears("the first directory", || {
        fs::create_dir(dir.at("a")).unwrap();
    });
    bench.hears("the second", || fs::create_dir(dir.at("a/b")).unwrap());
    bench.hears("the file", || dir.write("a/b/file", "one"));
    bench.hears("a directory moved away", || {
        fs::rename(dir.at("a"), dir.at("away")).unwrap();
    });
    bench.ignores("a write to where it went", || {
        dir.write("away/b/file", "two");
    });
    bench.hears("its return", || {
        fs::rename(dir.at("away"), dir.at("a")).unwrap();
    });
    bench.hears("a write", || dir.write("a/b/file", "three"));
    bench.hears("everything removed", || {
        fs::remove_dir_all(dir.at("a")).unwrap();
    });
}

#[test]
fn links_on_the_way_and_what_they_lead_to_are_followed() {
    let dir = Dir::new();
    dir.write("store/one/file", "one");
    dir.write("store/two/file", "two");
    fs::create_dir(dir.at("home")).unwrap();
    symlink("../store/one", dir.at("home/current")).unwrap();
    symlink(dir.at("home/current/file"), dir.at("link")).unwrap();
    let mut bench = Bench::file(dir.at("link"));
    bench.hears("a write behind both links", || {
        dir.write("store/one/file", "three");
    });
    bench.ignores("a write to what no link leads to", || {
        dir.write("store/two/file", "four");
    });
    bench.hears("a link led elsewhere", || {
        symlink("../store/two", dir.at("home/next")).unwrap();
        fs::rename(dir.at("home/next"), dir.at("home/current")).unwrap();
    });
    bench.hears("a write there", || dir.write("store/two/file", "five"));
    bench.ignores("a write to where it led", || {
        dir.write("store/one/file", "six");
    });
    bench.hears("what it leads to is gone", || {
        fs::rename(dir.at("store/two"), dir.at("store/three")).unwrap();
    });
    bench.hears("and back", || {
        fs::rename(dir.at("store/three"), dir.at("store/two")).unwrap();
    });
    // Around in a circle.
    bench.hears("a link to itself", || {
        fs::remove_file(dir.at("link")).unwrap();
        symlink("link", dir.at("link")).unwrap();
    });
}

#[test]
fn of_a_directory_the_entries_matter_only_if_asked() {
    let dir = Dir::new();
    dir.write("list/one", "");
    dir.write("marker/one", "");
    let mut bench = Bench::new(&[(dir.at("list"), true), (dir.at("marker"), false)]);
    bench.hears("a new entry", || dir.write("list/two", ""));
    bench.ignores("a write to an entry", || dir.write("list/two", "more"));
    bench.ignores("an entry of the other", || dir.write("marker/two", ""));
    bench.hears("the other's removal", || {
        fs::remove_dir_all(dir.at("marker")).unwrap();
    });
}

/// Programs that keep somebody's configuration put links to it in its place, and swap those.
#[test]
fn what_a_link_takes_the_place_of_is_followed() {
    let dir = Dir::new();
    dir.write("home/.config/bmux/file", "one");
    dir.write("store/1/file", "two");
    dir.write("store/2/file", "three");
    let config = dir.at("home/.config/bmux");
    let mut bench = Bench::new(&[
        (config.join("file"), true),
        (config.join("more"), true), // It is not there.
    ]);
    let swap = |to: &str, link: &Path| {
        symlink(dir.at(to), dir.at("next")).unwrap();
        fs::rename(dir.at("next"), link).unwrap();
    };
    bench.hears("a link in place of the file", || {
        swap("store/1/file", &config.join("file"));
    });
    bench.hears("another link", || {
        swap("store/2/file", &config.join("file"));
    });
    bench.hears("a write there", || dir.write("store/2/file", "four"));
    let _inside = fs::File::open(&config).unwrap();
    bench.hears("the directory's removal", || {
        fs::remove_dir_all(&config).unwrap();
    });
    bench.hears("a link in place of the directory", || {
        symlink(dir.at("store/1"), &config).unwrap();
    });
    bench.hears("a write behind it", || dir.write("store/1/file", "five"));
    bench.hears("another one in its place", || swap("store/2", &config));
    bench.hears("a write behind that", || dir.write("store/2/file", "six"));
    bench.hears("what was missing", || dir.write("store/2/more", ""));
}

/// Somebody's home, and the folder for temporary files, are busy all the time.
#[test]
fn what_happens_beside_the_way_does_not_wake() {
    let dir = Dir::new();
    dir.write("home/config/file", "one");
    symlink("home/config", dir.at("link")).unwrap();
    // First with something missing in the busy directory, so that its names were asked for.
    let mut bench = Bench::file(dir.at("home/later/file"));
    bench.paths = vec![
        (dir.at("home/config/file"), true),
        (dir.at("link/file"), true),
        (dir.at("home/config/absent"), true),
    ];
    // One look lets go of what the last asked for.
    assert!(bench.follow());
    bench.is_quiet("the start");
    let before = bench.watcher.0.woke();
    for count in 0..200 {
        dir.write(&format!("beside-{count}"), "");
        dir.write(&format!("home/config/deep/{count}"), "");
        fs::remove_file(dir.at(&format!("beside-{count}"))).unwrap();
        std::thread::sleep(Duration::from_millis(1));
    }
    let woke = bench.watcher.0.woke() - before;
    assert!(woke < 5, "it woke {woke} times");
    bench.hears("the absent one", || dir.write("home/config/absent", ""));
    bench.hears("a write", || dir.write("home/config/file", "two"));
}

/// While a program is not configured, only the directory its own would be in is asked.
#[test]
fn what_is_missing_does_not_wake_for_the_home_it_is_in() {
    let dir = Dir::new();
    fs::create_dir_all(dir.at("home/.config")).unwrap();
    let mut bench = Bench::file(dir.at("home/.config/bmux/file"));
    let before = bench.watcher.0.woke();
    for count in 0..50 {
        dir.write(&format!("home/{count}"), "");
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(bench.watcher.0.woke(), before);
    bench.ignores("another program's", || {
        dir.write("home/.config/other/file", "");
    });
    bench.hears("its own", || dir.write("home/.config/bmux/file", ""));
}

/// The system tells of a removed directory itself only once nobody is in it.
#[test]
fn a_directory_removed_while_somebody_is_in_it_is_told() {
    let dir = Dir::new();
    dir.write("a/file", "one");
    let _inside = fs::File::open(dir.at("a")).unwrap();
    let mut bench = Bench::file(dir.at("a/file"));
    bench.hears("the file's removal", || {
        fs::remove_file(dir.at("a/file")).unwrap();
    });
    bench.hears("the directory's removal", || {
        fs::remove_dir(dir.at("a")).unwrap();
    });
    bench.hears("its return", || dir.write("a/file", "two"));
}

#[test]
fn a_file_with_a_second_name_or_in_use_is_heard_of() {
    let dir = Dir::new();
    dir.write("file", "one");
    fs::hard_link(dir.at("file"), dir.at("second")).unwrap();
    let _open = fs::File::open(dir.at("file")).unwrap();
    let mut bench = Bench::file(dir.at("file"));
    bench.hears("a replacement", || {
        dir.write("new", "two");
        fs::rename(dir.at("new"), dir.at("file")).unwrap();
    });
    let _open = fs::File::open(dir.at("file")).unwrap();
    bench.hears("a removal", || fs::remove_file(dir.at("file")).unwrap());
    bench.hears("its return", || dir.write("file", "three"));
}

#[test]
fn what_is_no_longer_followed_is_not_told() {
    let dir = Dir::new();
    dir.write("one", "");
    dir.write("two", "");
    let mut bench = Bench::file(dir.at("one"));
    bench.paths = vec![(dir.at("two"), true)];
    assert!(bench.follow());
    bench.ignores("the first", || dir.write("one", "more"));
    bench.hears("the second", || dir.write("two", "more"));
}

#[test]
fn what_cannot_be_heard_is_said() {
    let (tell, told) = channel::<()>();
    let mut watcher = PathWatcher::new(move || {
        let _ = tell.send(());
    })
    .unwrap();
    assert!(!watcher.follow([(Path::new("relative"), true)]));
    // The kernel's own files change without a word.
    assert!(!watcher.follow([(Path::new("/proc/uptime"), true)]));
    assert!(watcher.follow([]));
    drop(watcher);
    // Its thread ended with it.
    assert!(told.recv_timeout(TOLD).is_err());
}

#[test]
fn a_directory_that_cannot_be_read_hides_only_what_is_in_it() {
    let dir = Dir::new();
    dir.write("closed/open/file", "one");
    dir.write("closed/file", "one");
    let closed = dir.at("closed");
    let rights = |mode| fs::set_permissions(&closed, fs::Permissions::from_mode(mode)).unwrap();
    rights(0o311);
    if fs::read_dir(&closed).is_ok() {
        rights(0o755);
        return; // Root reads everything.
    }
    let (tell, told) = channel();
    let mut watcher = PathWatcher::new(move || {
        let _ = tell.send(());
    })
    .unwrap();
    // One that is there tells itself.
    assert!(watcher.follow([(dir.at("closed/file").as_path(), true)]));
    assert!(!watcher.follow([(dir.at("closed/absent/file").as_path(), true)]));
    let file = dir.at("closed/open/file");
    assert!(watcher.follow([(file.as_path(), true)]));
    fs::rename(dir.at("closed/open"), dir.at("closed/moved")).unwrap();
    assert!(told.recv_timeout(TOLD).is_ok());
    rights(0o755);
}
