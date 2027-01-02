//! An idle bmux sleeps, with every plugin of this build loaded: its server and an attached client
//! are left alone, and the kernel says how often each of their threads woke.
#![cfg(all(target_os = "linux", feature = "bundled-plugin-playbook"))]

#[path = "support/packaging.rs"]
mod packaging;
#[allow(dead_code)] // Only what the packager uses and the binary under test.
mod support;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::Duration;

use bmux_snapshot_plugin_api::envelope::{CombinedSnapshotEnvelope, SectionV1};

/// Wake-ups a second of the server and the client together, whatever their cause, with room for a
/// busy machine. The timers have a limit of their own.
const LIMIT: f64 = 20.0;
/// The threads that write the logs, which this test alone keeps busy.
const LOG_THREADS: [&str; 2] = ["tracing-appende", "bmux-stderr-log"];
/// How often a second the timers made at one place may end. A task that looks every second is
/// over it. Load makes timers end later, never more often.
const TIMER_LIMIT: f64 = 0.5;
/// What starts with the server is done after this long.
const SETTLE: Duration = Duration::from_secs(8);
const WINDOW: Duration = Duration::from_secs(8);
const WINDOWS: usize = 5;

/// A bmux of its own inside a hidden terminal.
struct Idle {
    root: PathBuf,
    /// A server and a client, or a server alone.
    roles: usize,
}

impl Idle {
    /// Start with the configuration `configure` makes, which may keep files in the directory
    /// it is given.
    fn start(configure: impl FnOnce(&Path) -> String) -> Self {
        let client = ["--runtime", "default", "--target", "local"];
        Self::run(&client, 2, &[], configure)
    }

    /// Only a server, with these variables besides, as Bterm starts its own.
    fn server(besides: &[(&str, String)]) -> Self {
        let server = ["server", "start", "--foreground-internal"];
        Self::run(&server, 1, besides, |_| String::new())
    }

    fn run(
        program: &[&str],
        roles: usize,
        besides: &[(&str, String)],
        configure: impl FnOnce(&Path) -> String,
    ) -> Self {
        let id = switchy_uuid::Uuid::new_v4().simple();
        let idle = Self {
            root: bmux_test_tmp::root().join(format!("bmi-{}", &id[..8])),
            roles,
        };
        let bmux = support::bmux_binary();
        let mut args: Vec<String> = ["start", "--size", "80x24", "--timeout", "120"]
            .map(str::to_owned)
            .into();
        for outer in ["outer", "inner"] {
            for dir in ["config", "runtime", "data", "state", "logs", "xdg"] {
                use std::os::unix::fs::DirBuilderExt as _;
                std::fs::DirBuilder::new()
                    .recursive(true)
                    .mode(0o700)
                    .create(idle.root.join(outer).join(dir))
                    .expect("create test directory");
            }
        }
        std::fs::write(
            idle.root.join("inner/config/bmux.toml"),
            configure(&idle.root),
        )
        .expect("write the configuration");
        std::fs::write(
            idle.root.join("inner/state/start.json"),
            r#"{"on_launch": "continue"}"#,
        )
        .expect("write it");
        // One that does not come back whole, so that there is something to tell whoever attaches.
        let saved = idle.saved();
        std::fs::create_dir_all(&saved).expect("create the snapshot's directory");
        let unreadable = CombinedSnapshotEnvelope::build(vec![SectionV1 {
            id: "bmux.clients/follow-state".to_owned(),
            version: 1,
            bytes: b"bad".to_vec(),
        }])
        .expect("a snapshot");
        std::fs::write(
            saved.join("bmux-snapshot-v1.json"),
            serde_json::to_vec(&unreadable).expect("encode it"),
        )
        .expect("write it");
        for (name, value) in idle.variables("inner") {
            args.extend(["--env".to_owned(), format!("{name}={value}")]);
        }
        for (name, value) in besides {
            args.extend(["--env".to_owned(), format!("{name}={value}")]);
        }
        args.push("--".to_owned());
        args.push(bmux.to_str().expect("UTF-8 path").to_owned());
        args.extend(program.iter().map(|&argument| argument.to_owned()));
        let started = idle.drive(&args);
        let said = [&started.stdout[..], &started.stderr].concat();
        let said = String::from_utf8_lossy(&said);
        // It counts as started, too, when it ended at once.
        let runs = started.status.success() && !said.contains("program EXITED");
        assert!(runs, "bmux does not run: {said}");
        idle
    }

    /// Where the server saves its layout.
    fn saved(&self) -> PathBuf {
        self.root.join("inner/data/runtime")
    }

    fn variables(&self, which: &str) -> Vec<(&'static str, String)> {
        let dir = |name: &str| self.root.join(which).join(name).display().to_string();
        vec![
            ("BMUX_NO_BASE_CONFIG", "1".to_owned()),
            ("BMUX_CONFIG_DIR", dir("config")),
            ("BMUX_RUNTIME_DIR", dir("runtime")),
            ("BMUX_DATA_DIR", dir("data")),
            ("BMUX_STATE_DIR", dir("state")),
            ("BMUX_LOG_DIR", dir("logs")),
            // Has each plugin timer that ends name the code that made it.
            ("BMUX_LOG_LEVEL", "trace".to_owned()),
            // Neither the desktop nor its clipboard.
            ("BMUX_CLIPBOARD_BACKEND", "command".to_owned()),
            ("XDG_RUNTIME_DIR", dir("xdg")),
            ("WAYLAND_DISPLAY", "bmux-test-none".to_owned()),
            ("DISPLAY", String::new()),
        ]
    }

    fn drive(&self, args: &[String]) -> Output {
        Command::new(support::bmux_binary())
            .arg("drive")
            .args(args)
            .current_dir(&self.root)
            .envs(self.variables("outer"))
            .env("BMUX_DRIVE_HOME", self.root.join("outer"))
            .output()
            .expect("run bmux drive")
    }

    /// The bmux processes under test: those that run with the inner folders.
    fn processes(&self) -> Vec<PathBuf> {
        let mark = format!(
            "BMUX_RUNTIME_DIR={}",
            self.root.join("inner/runtime").display()
        );
        std::fs::read_dir("/proc")
            .expect("read /proc")
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| {
                let bmux = std::fs::read_link(path.join("exe"))
                    .is_ok_and(|exe| exe.to_string_lossy().contains("bmux"));
                bmux && std::fs::read(path.join("environ")).is_ok_and(|environ| {
                    environ
                        .split(|byte| *byte == 0)
                        .any(|it| it == mark.as_bytes())
                })
            })
            .collect()
    }

    /// How often each thread of those processes went to sleep by itself so far.
    fn sleeps(&self) -> BTreeMap<PathBuf, (String, u64)> {
        let threads = self.processes().into_iter().flat_map(|process| {
            std::fs::read_dir(process.join("task"))
                .into_iter()
                .flatten()
                .flatten()
                .map(|task| task.path())
        });
        threads
            .filter_map(|task| Some((task.clone(), thread(&task)?)))
            .collect()
    }
}

/// A thread's name with its process's command, and how often it went to sleep by itself: its
/// voluntary context switches without the waits for memory the system had taken from it (major
/// page faults), which count as such. A machine short of memory causes hundreds of them in a
/// second, and nothing woke.
fn thread(task: &Path) -> Option<(String, u64)> {
    let status = std::fs::read_to_string(task.join("status")).ok()?;
    let command = std::fs::read(task.join("cmdline")).ok()?;
    let command = String::from_utf8_lossy(&command).replace('\0', " ");
    let role = if command.contains("server") {
        "server"
    } else {
        "client"
    };
    let field = |name: &str| status.lines().find_map(|line| line.strip_prefix(name));
    let switches: u64 = field("voluntary_ctxt_switches:")?.trim().parse().ok()?;
    // The tenth field after the name, which is in parentheses and may have spaces.
    let stat = std::fs::read_to_string(task.join("stat")).ok()?;
    let faults: u64 = (stat.rsplit_once(')')?.1.split_whitespace().nth(9)?)
        .parse()
        .ok()?;
    let sleeps = switches.saturating_sub(faults);
    Some((format!("{role} {}", field("Name:")?.trim()), sleeps))
}

impl Drop for Idle {
    fn drop(&mut self) {
        for process in self.processes() {
            // Only this test's own server and client run with these folders.
            if let Some(pid) = process.file_name() {
                let _ = Command::new("kill").arg(pid).status();
            }
        }
        let _ = self.drive(&["stop", "--no-screen"].map(str::to_owned));
        if !std::thread::panicking() {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }
}

/// What woke during one window, a second, busiest thread first.
fn window(idle: &Idle) -> Vec<(f64, String)> {
    let before = idle.sleeps();
    std::thread::sleep(WINDOW);
    let after = idle.sleeps();
    let roles: std::collections::BTreeSet<_> = after
        .values()
        .filter_map(|(name, _)| name.split(' ').next())
        .collect();
    assert_eq!(roles.len(), idle.roles, "all of them run: {after:?}");
    // A thread that began meanwhile is counted whole.
    let mut woke: Vec<_> = after
        .into_iter()
        .map(|(task, (name, now))| {
            let earlier = before.get(&task).map_or(0, |(_, earlier)| *earlier);
            #[allow(clippy::cast_precision_loss)] // A few thousand at most.
            let times = now.saturating_sub(earlier) as f64;
            (times / WINDOW.as_secs_f64(), name)
        })
        .filter(|(rate, name)| {
            *rate > 0.0 && !LOG_THREADS.iter().any(|thread| name.ends_with(thread))
        })
        .collect();
    woke.sort_by(|a, b| b.0.total_cmp(&a.0));
    woke
}

fn total(woke: &[(f64, String)]) -> f64 {
    woke.iter().map(|(rate, _)| rate).sum()
}

/// Everything the server and the client logged so far.
fn logs(idle: &Idle) -> String {
    let mut logs = String::new();
    let mut folders = vec![idle.root.join("inner/logs")];
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(folder).expect("read the logs").flatten() {
            // Links to the latest logs would have them counted again.
            let kind = entry.file_type().expect("a log's kind");
            if kind.is_dir() {
                folders.push(entry.path());
            } else if kind.is_file() {
                let bytes = std::fs::read(entry.path()).unwrap_or_default();
                logs.push_str(&String::from_utf8_lossy(&bytes));
                logs.push('\n');
            }
        }
    }
    logs
}

/// How often the timers made at each place have ended so far, as the logs tell.
fn timers(idle: &Idle) -> BTreeMap<String, u32> {
    let mut ended = BTreeMap::new();
    for line in logs(idle).lines() {
        if let Some((_, place)) = line.split_once("timer ended, made at ") {
            *ended.entry(place.trim().to_owned()).or_default() += 1;
        }
    }
    ended
}

#[test]
fn an_idle_server_with_every_plugin_and_its_client_sleep() {
    let idle = Idle::start(|_| String::new());
    std::thread::sleep(SETTLE);
    let kept = std::fs::read_dir(idle.saved())
        .expect("list the saved files")
        .filter(|file| {
            let name = file.as_ref().expect("a saved file").file_name();
            let name = name.to_string_lossy();
            name.contains(".unrestored-") || name.contains(".leftover-")
        })
        .count();
    // A build without the plugins that save and read it restores nothing.
    let restores = cfg!(all(
        feature = "bundled-plugin-snapshot",
        feature = "bundled-plugin-clients"
    ));
    assert_eq!(
        kept,
        usize::from(restores),
        "the server has to say what it did not restore"
    );
    let (started, before) = (std::time::Instant::now(), timers(&idle));
    // The middle one of several windows: a busy machine disturbs some of them, and something that
    // polls with pauses is quiet in some.
    let mut windows: Vec<_> = (0..WINDOWS).map(|_| window(&idle)).collect();
    windows.sort_by(|a, b| total(a).total_cmp(&total(b)));
    let woke = &windows[WINDOWS / 2];
    let (after, seconds) = (timers(&idle), started.elapsed().as_secs_f64());
    assert!(!after.is_empty(), "the logs tell which timers ended");
    let mut ended: Vec<_> = after
        .into_iter()
        .map(|(place, now)| {
            let earlier = before.get(&place).copied().unwrap_or(0);
            (f64::from(now.saturating_sub(earlier)) / seconds, place)
        })
        .filter(|(rate, _)| *rate > 0.0)
        .collect();
    ended.sort_by(|a, b| b.0.total_cmp(&a.0));
    println!("timers ended a second: {ended:#.1?}");
    let polls: Vec<_> = ended
        .iter()
        .filter(|(rate, _)| *rate > TIMER_LIMIT)
        .collect();
    assert!(polls.is_empty(), "something polls: {polls:#.1?}");
    let threads: String = woke
        .iter()
        .map(|(rate, name)| format!("\n{rate:6.1}/s {name}"))
        .collect();
    let totals: Vec<_> = windows
        .iter()
        .map(|it| format!("{:.1}", total(it)))
        .collect();
    let report = format!(
        "wake-ups a second in each window: {}, the middle one:{threads}",
        totals.join(", ")
    );
    println!("{report}");
    assert!(
        total(woke) <= LIMIT,
        "an idle bmux has {LIMIT} wake-ups a second at most; {report}"
    );
}

/// A plugin that runs in the server and has nothing to do.
const EXAMPLE: &str = "example.live";
const COPIES: usize = 50;
/// How many wake-ups a second the copies may add together: none have a cause, and one timer in
/// each that ends every five seconds is over it.
const COPIES_LIMIT: f64 = 5.0;

/// The configuration of a server with `count` copies of the example plugin, kept in `root`: the
/// same library under other names of the same length, as nothing else differs between plugins
/// that have nothing to do.
fn copies(count: usize, root: &Path) -> String {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("workspace root")
        .join("examples/live-plugin/Cargo.toml");
    let library = packaging::package_plugin_dylib(&manifest, "live-idle");
    let sidecar = packaging::sidecar(&library);
    let original = std::fs::read(&library).expect("read the example plugin");
    let mut config = String::new();
    for copy in 0..count {
        // Its commands' names would be taken by another copy, too.
        let names = [
            (EXAMPLE, format!("example.l{copy:03}")),
            ("edition", format!("e{copy:06}")),
            ("pass-on", format!("p{copy:06}")),
        ];
        let mut bytes = original.clone();
        let mut manifest = sidecar.replace(
            &library.display().to_string(),
            &root.join(format!("copy-{copy}.so")).display().to_string(),
        );
        for (name, new) in &names {
            assert_eq!(name.len(), new.len(), "a library keeps its layout");
            replace(&mut bytes, name.as_bytes(), new.as_bytes());
            manifest = manifest.replace(name, new);
        }
        std::fs::write(root.join(format!("copy-{copy}.so")), bytes).expect("write a copy");
        let sidecar = root.join(format!("copy-{copy}.toml"));
        std::fs::write(&sidecar, manifest).expect("write its manifest");
        config.push_str(&format!(
            "[plugins.sources.\"{}\"]\nsource = \"dynamic\"\nmanifest = {:?}\n",
            names[0].1,
            sidecar.display().to_string()
        ));
    }
    config
}

fn replace(bytes: &mut [u8], from: &[u8], to: &[u8]) {
    let mut at = 0;
    while let Some(found) = bytes[at..]
        .windows(from.len())
        .position(|window| window == from)
    {
        at += found;
        bytes[at..at + to.len()].copy_from_slice(to);
        at += to.len();
    }
}

/// The middle one of the wake-ups a second in several windows.
fn middle(idle: &Idle) -> (f64, Vec<(f64, String)>) {
    let mut windows: Vec<_> = (0..WINDOWS).map(|_| window(idle)).collect();
    windows.sort_by(|a, b| total(a).total_cmp(&total(b)));
    let woke = windows.swap_remove(WINDOWS / 2);
    (total(&woke), woke)
}

/// How often an idle bmux wakes does not depend on how many plugins it runs.
#[test]
fn plugins_with_nothing_to_do_cost_no_wakeups() {
    let measure = |count: usize| {
        let idle = Idle::start(|root| copies(count, root));
        std::thread::sleep(SETTLE);
        let logs = logs(&idle);
        let started = (0..count)
            .filter(|copy| {
                logs.contains(&format!("plugin_id=\"example.l{copy:03}\" succeeded=true"))
            })
            .count();
        assert_eq!(started, count, "every copy runs in the server");
        middle(&idle)
    };
    let (one, _) = measure(1);
    let (many, woke) = measure(COPIES);
    println!("wake-ups a second with 1 copy: {one:.1}, with {COPIES}: {many:.1}");
    assert!(
        many - one <= COPIES_LIMIT,
        "{COPIES} plugins with nothing to do add {:.1} wake-ups a second: {woke:#.1?}",
        many - one
    );
}

/// How many wake-ups a second it may add that the server belongs to a window of Bterm, and ends
/// some time after nobody uses it: a look every second alone is over it.
const COMPANION_LIMIT: f64 = 5.0;

/// A server that ends by itself does not look all the time whether it is time to.
#[test]
fn a_companion_wakes_no_more_than_another_server() {
    let ordinary = {
        let idle = Idle::server(&[]);
        std::thread::sleep(SETTLE);
        middle(&idle).0
    };
    let marker = r#"{"selected":"exact-target"}"#;
    let idle = Idle::server(&[
        ("BMUX_MANAGED_TARGET_ID", "a".repeat(64)),
        ("BMUX_MANAGED_TARGET_IDENTITY", marker.to_owned()),
        ("BMUX_MANAGED_IDLE_GRACE_SECONDS", "900".to_owned()),
    ]);
    std::thread::sleep(SETTLE);
    let companion = idle.processes().into_iter().any(|process| {
        let environ = std::fs::read(process.join("environ")).unwrap_or_default();
        String::from_utf8_lossy(&environ).contains(marker)
    });
    assert!(companion, "the server was started as a companion");
    let (woken, woke) = middle(&idle);
    println!("wake-ups a second of a server: {ordinary:.1}, of a companion: {woken:.1}");
    assert!(
        woken - ordinary <= COMPANION_LIMIT,
        "a companion adds {:.1} wake-ups a second: {woke:#.1?}",
        woken - ordinary
    );
}
