//! Simulated machines with `bmux` installed, and the commands people run on them.

use std::{
    collections::BTreeMap,
    io,
    ops::Not as _,
    path::{Path, PathBuf},
    time::Duration,
};

use switchy_async::io::AsyncReadExt as _;
use switchy_async::process::Command;
use switchy_fs::{
    directories::DirectoryLocations,
    simulator::{CrashPolicy, Filesystem, init_standard_fs, with_filesystem},
};
use switchy_local_socket::simulator as sockets;
use switchy_process::Stdio;
use switchy_pty::simulator::{
    Config, Faults, Personality, Process, configure, register_program, signal_process,
};
use switchy_pty::{PtySize, Signal, SpawnCommand};
use switchy_thread::sync::{Arc, Mutex, PoisonError};

use crate::{ssh, window::Window};

/// Where `bmux` is installed.
pub const BMUX: &str = "/usr/local/bin/bmux";
/// What a `bmux` that is asked something about the server, or is it, is called here.
const SERVER: &str = "bmux server";
/// Where a machine keeps its name.
const HOST_NAME: &str = "/etc/hostname";
/// The home of the one who uses the machine.
const HOME: &str = "/home/sim";
/// What a machine does not keep when it goes down.
const VOLATILE: [&str; 2] = ["/run", "/tmp"];
/// How long a command may take.
const COMMAND: Duration = Duration::from_mins(5);
/// The environment of a login on the machine.
const LOGIN: [(&str, &str); 7] = [
    ("COLORTERM", "truecolor"),
    ("HOME", HOME),
    ("LANG", "en_US.UTF-8"),
    ("PATH", "/usr/local/bin:/usr/bin:/bin"),
    ("SHELL", "/bin/sh"),
    ("TERM", "xterm-256color"),
    ("USER", "sim"),
];

/// How a command ended.
pub struct Ran {
    pub code: Option<i32>,
    /// What it wrote to standard output.
    pub said: String,
    /// What it wrote to standard error.
    pub error: String,
}

/// What a process runs, and on which machine.
struct Placed {
    program: &'static str,
    machine: String,
}

/// Each process of the run, by its id. (No id is used twice.)
#[derive(Default)]
struct Processes(Mutex<BTreeMap<u32, Placed>>);

/// Note that `process` runs `program` on the machine it was started on.
fn place(process: &Process, program: &'static str) {
    if let Some(machine) = switchy_network::current_node() {
        switchy_simulation::state::<Processes>()
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(process.pid(), Placed { program, machine });
    }
}

/// What the run's machines run on, and the programs they have.
pub struct System(Personality);

impl System {
    /// Draw one.
    pub fn draw() -> Self {
        switchy_time::simulator::set_step_multiplier(1);
        sim_support::watch_run();
        // The command line asks the host's build which system it is for, which on every host
        // simulations run on is a Unix.
        let personality = if crate::one_in(2) {
            Personality::Linux
        } else {
            Personality::MacOs
        };
        configure(Config {
            personality,
            pid_reuse: 0.0,
            faults: Faults::default(),
        });
        sockets::set_personality(if personality == Personality::MacOs {
            sockets::Personality::MacOs
        } else {
            sockets::Personality::Linux
        });
        sockets::set_buffer(1 << (4 + crate::draw(12)));
        register_program("bmux", |process| {
            let serves = process.args().iter().any(|word| word == "server");
            place(process, if serves { SERVER } else { "bmux" });
            switchy_process::simulator::run_program(
                process,
                || i32::from(bmux_cli::program::main()),
            )
        });
        register_program("sh", |process| {
            place(process, "sh");
            if process.args().iter().any(|word| word == "-c") {
                return switchy_process::simulator::run_program(process, ssh::reach);
            }
            shell(process)
        });
        register_program("ssh", |process| {
            place(process, "ssh");
            switchy_process::simulator::run_program(process, ssh::main)
        });
        register_program("hostname", |process| {
            let name = switchy_network::current_node().unwrap_or_default();
            i32::from(process.write(format!("{name}\n").as_bytes()).is_err())
        });
        Self(personality)
    }

    /// Its name.
    pub fn name(&self) -> String {
        format!("{:?}", self.0).to_lowercase()
    }
}

/// A machine people run `bmux` on: a disk and a place on the network of its own.
pub struct Machine {
    name: &'static str,
    disk: Arc<Filesystem>,
    /// Whether it has a desktop, and so a clipboard.
    desktop: bool,
    /// Whether windows on it show the sidebar, unless a crash may have undone that.
    sidebar: Mutex<Option<bool>>,
}

impl Machine {
    /// Install the one called `name`.
    pub fn install(name: &'static str) -> io::Result<Self> {
        let home = PathBuf::from(HOME);
        let disk = Arc::new(Filesystem::with_directory_locations(DirectoryLocations {
            config: Some(home.join(".config")),
            data: Some(home.join(".local/share")),
            data_local: Some(home.join(".local/share")),
            home: Some(home),
        }));
        with_filesystem(&disk, || fill(name))?;
        let desktop = crate::clipboard::one_in(3).not();
        ssh::install(name, &disk, login(desktop));
        Ok(Self {
            name,
            disk,
            desktop,
            sidebar: Mutex::new(Some(false)),
        })
    }

    /// Its name.
    pub const fn name(&self) -> &'static str {
        self.name
    }

    /// Whether it has a desktop, and so a clipboard.
    pub const fn desktop(&self) -> bool {
        self.desktop
    }

    /// Whether windows on it show the sidebar: `None` if nobody can tell.
    pub fn sidebar(&self) -> Option<bool> {
        *self.sidebar.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Windows on it show the sidebar from now on, or do not.
    pub fn keep_sidebar(&self, shown: Option<bool>) {
        *self.sidebar.lock().unwrap_or_else(PoisonError::into_inner) = shown;
    }

    /// Do `work` on this machine, which what it starts is then on too.
    pub fn on<T>(&self, work: impl FnOnce() -> T) -> T {
        switchy_network::with_node(self.name, || with_filesystem(&self.disk, work))
    }

    /// Run `bmux` with `args`, as from a login shell with its output captured.
    pub async fn bmux(&self, args: &[&str]) -> io::Result<Ran> {
        let mut command = Command::new(BMUX);
        command
            .args(args)
            .env_clear()
            .envs(login(self.desktop))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = self.on(|| command.spawn())?;
        let (stdout, stderr) = (child.stdout.take(), child.stderr.take());
        let ran = async {
            let (said, error, status) =
                switchy_async::join!(read(stdout), read(stderr), child.wait());
            Ok(Ran {
                code: status?.code(),
                said: said?,
                error: error?,
            })
        };
        switchy_async::time::timeout(COMMAND, ran)
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "it never ended"))?
    }

    /// Open a terminal window of `size` with `bmux` run with `args` in it.
    pub fn window(&self, args: &[&str], size: PtySize) -> io::Result<Window> {
        let mut command = SpawnCommand::new(BMUX);
        command.args(args).env_clear().cwd(HOME);
        for (name, value) in login(self.desktop) {
            command.env(name, value);
        }
        self.on(|| Window::open(&command, size))
    }

    /// End every `bmux` on it, as `kill -9` does.
    pub async fn kill_bmux(&self) {
        self.kill(|placed| ["bmux", SERVER].contains(&placed.program))
            .await;
    }

    /// End the `bmux` server on it, as `kill -9` does.
    pub async fn kill_server(&self) {
        self.kill(|placed| placed.program == SERVER).await;
    }

    /// Cut its power, and give it back: nothing on it runs any more, nobody was told, and its
    /// disk has what was made durable, and some of what was not.
    pub async fn lose_power(&self) -> io::Result<()> {
        switchy_network::node_down(self.name);
        self.kill(|_| true).await;
        self.disk.crash(&CrashPolicy::power_loss());
        self.keep_sidebar(None);
        with_filesystem(&self.disk, || {
            for directory in VOLATILE {
                switchy_fs::sync::remove_dir_all(directory)?;
                switchy_fs::sync::create_dir_all(directory)?;
            }
            Ok::<_, io::Error>(())
        })?;
        self.on(bmux_clipboard::restart_desktop)
            .map_err(io::Error::other)?;
        switchy_network::node_up(self.name);
        Ok(())
    }

    /// End the processes on it that are `among` those meant.
    async fn kill(&self, among: impl Fn(&Placed) -> bool) {
        let pids = self.processes(&among);
        for pid in &pids {
            // It may have ended meanwhile.
            let _ = signal_process(*pid, Signal::Kill);
        }
        while self.processes(&among).iter().any(|pid| pids.contains(pid)) {
            switchy_async::time::sleep(Duration::from_millis(1)).await;
        }
    }

    /// The end of each log on the machine's disk, for whoever looks into a failed run.
    pub fn logs(&self) -> String {
        /// How many lines of each.
        const LINES: usize = 400;

        with_filesystem(&self.disk, || {
            let mut logs = String::new();
            for file in switchy_fs::sync::walk_dir_sorted("/").unwrap_or_default() {
                let path = file.path();
                if path.extension().is_none_or(|extension| extension != "log") {
                    continue;
                }
                let text = switchy_fs::sync::read_to_string(&path).unwrap_or_default();
                let lines: Vec<&str> = text.lines().collect();
                let end = lines[lines.len().saturating_sub(LINES)..].join("\n");
                logs.extend(["== ", &path.to_string_lossy(), "\n", &end, "\n"]);
            }
            logs
        })
    }

    /// The programs that run on it, each with its process's id.
    pub fn running(&self) -> Vec<(&'static str, u32)> {
        let processes = switchy_simulation::state::<Processes>();
        let running = self.processes(|_| true);
        let processes = processes.0.lock().unwrap_or_else(PoisonError::into_inner);
        running
            .into_iter()
            .filter_map(|pid| Some((processes.get(&pid)?.program, pid)))
            .collect()
    }

    /// The processes on it that are `among` those meant.
    fn processes(&self, among: impl Fn(&Placed) -> bool) -> Vec<u32> {
        let processes = switchy_simulation::state::<Processes>();
        let processes = processes.0.lock().unwrap_or_else(PoisonError::into_inner);
        sim_support::kernel::running()
            .map(|process| process.pid)
            .filter(|pid| {
                processes
                    .get(pid)
                    .is_some_and(|placed| placed.machine == self.name && among(placed))
            })
            .collect()
    }
}

/// The environment of a login on a machine, which may have a `desktop`.
fn login(desktop: bool) -> impl Iterator<Item = (&'static str, &'static str)> {
    LOGIN
        .into_iter()
        .chain(desktop.then_some(("DISPLAY", ":0")))
}

/// End every program that runs on any machine, as when all of them go down.
pub fn power_off() {
    switchy_pty::simulator::kill_all();
}

/// What the shell panes run asks for a line with.
pub const PROMPT: &str = "sim$ ";

/// The shell panes run: it answers each line.
fn shell(process: &mut Process) -> i32 {
    let mut typed = Vec::new();
    let mut buffer = [0_u8; 256];
    if process.write(PROMPT.as_bytes()).is_err() {
        return 1;
    }
    loop {
        match process.read(&mut buffer) {
            Ok(0) | Err(_) => return 0,
            Ok(read) => typed.extend_from_slice(&buffer[..read]),
        }
        while let Some(end) = typed.iter().position(|byte| *byte == b'\n') {
            let line: Vec<u8> = typed.drain(..=end).collect();
            let answer = [b"got:", line.as_slice(), PROMPT.as_bytes()].concat();
            if process.write(&answer).is_err() {
                return 1;
            }
        }
    }
}

/// What people have configured: Ctrl+Alt+G asks for the name of a tab, and goes there.
const CONFIG: &str = r#"
[keybindings.global]
"ctrl+alt+g" = "plugin:bmux.prompted_actions:run go"

[[plugins.settings."bmux.prompted_actions".actions]]
name = "go"
title = "Go to tab"
submit_label = "Go"
command = "plugin:bmux.tabs:switch-tab {tab}"

[[plugins.settings."bmux.prompted_actions".actions.prompts]]
key = "tab"
type = "text"
title = "Name"
"#;

/// Put on the disk of the machine `name` what it comes with, and `bmux`.
fn fill(name: &str) -> io::Result<()> {
    init_standard_fs()?;
    for directory in [HOME, "/usr/local/bin", "/tmp", "/run", "/bin", "/etc"] {
        switchy_fs::sync::create_dir_all(directory)?;
    }
    switchy_fs::sync::write(BMUX, b"the program below")?;
    switchy_fs::sync::set_permissions(BMUX, switchy_fs::Permissions::from_mode(0o755))?;
    switchy_fs::sync::write(HOST_NAME, format!("{name}\n"))?;
    let config = PathBuf::from(HOME).join(".config/bmux");
    switchy_fs::sync::create_dir_all(&config)?;
    let config = config.join("bmux.toml");
    switchy_fs::sync::write(&config, CONFIG)?;
    // They were there long before anyone used the machine.
    for file in [Path::new(BMUX), Path::new(HOST_NAME), &config] {
        switchy_fs::sync::File::open(file)?.sync_all()?;
    }
    switchy_fs::sync::sync_directory("/")?;
    for entry in switchy_fs::sync::walk_dir_sorted("/")? {
        if entry.file_type()?.is_dir() {
            switchy_fs::sync::sync_directory(entry.path())?;
        }
    }
    Ok(())
}

async fn read(stream: Option<impl switchy_async::io::AsyncRead + Unpin>) -> io::Result<String> {
    let mut text = Vec::new();
    if let Some(mut stream) = stream {
        stream.read_to_end(&mut text).await?;
    }
    Ok(String::from_utf8_lossy(&text).into_owned())
}
