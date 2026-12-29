//! Signals to a script.
//!
//! `signals_cases.txt` holds scripts, and what Node 24 prints for them and how it ends.
#![cfg(unix)]
#![allow(clippy::disallowed_methods, clippy::disallowed_types)] // The files and processes of tests.

use std::io::{BufRead as _, BufReader, Read as _};
use std::os::unix::process::ExitStatusExt as _;
use std::process::{Child, ChildStdout, Command, ExitStatus, Stdio};
use std::time::Duration;

use bmux_test_tmp::FixtureDir;
use rustix::process::{Pid, Signal, kill_process};

/// Before each case.
const TOOLS: &str = "const cp = require('child_process'), fs = require('fs'), log = console.log;\n";
const NAMES: [(i32, &str); 6] = [
    (1, "SIGHUP"),
    (2, "SIGINT"),
    (6, "SIGABRT"),
    (9, "SIGKILL"),
    (15, "SIGTERM"),
    (if cfg!(target_os = "macos") { 31 } else { 12 }, "SIGUSR2"),
];

/// A directory that is gone after the test.
struct Directory(FixtureDir);

impl Directory {
    fn new(name: &str) -> Self {
        let name = format!("bmux-js-{name}-{}", std::process::id());
        Self(FixtureDir::create(&name).unwrap())
    }
}

impl Drop for Directory {
    fn drop(&mut self) {
        let _ = self.0.remove();
    }
}

/// Scripts and the shells they start have to notice SIGINT and SIGQUIT, also if the tests ignore
/// them, as all that a shell starts with `&` does: programs inherit that, but not a handler.
fn hear_signals() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        for signal in [2, 3] {
            let is_on = std::sync::Arc::new(true.into());
            signal_hook::flag::register_conditional_default(signal, is_on).unwrap();
        }
    });
}

fn program() -> Command {
    hear_signals();
    let mut program = Command::new(env!("CARGO_BIN_EXE_bmux-js"));
    program.env("NO_COLOR", "1");
    program
}

/// How it ended, in the words of the cases.
fn ended(status: ExitStatus) -> String {
    let Some(number) = status.signal() else {
        return format!("exit {}\n", status.code().unwrap());
    };
    let name = NAMES.iter().find(|(known, _)| *known == number);
    name.map_or_else(
        || format!("signal {number}\n"),
        |(_, name)| format!("signal {name}\n"),
    )
}

#[test]
fn listeners_are_called_as_by_node() {
    let directory = Directory::new("signals");
    let mut failed = Vec::new();
    for case in include_str!("signals_cases.txt").split("### ").skip(1) {
        let (name, rest) = case.split_once('\n').unwrap();
        let (code, expected) = rest.split_once("---\n").unwrap();
        let mut expected = expected.to_string();
        if cfg!(target_os = "macos") {
            // They have other numbers there.
            for (linux, macos) in [
                ("SIGUSR2 12", "SIGUSR2 31"),
                ("'SIGUSR2', 12", "'SIGUSR2', 31"),
                ("SIGCONT 18", "SIGCONT 19"),
            ] {
                expected = expected.replace(linux, macos);
            }
        }
        let file = directory.0.path().join("case.js");
        std::fs::write(&file, format!("{TOOLS}{code}")).unwrap();
        let output = program()
            .args(["--time-limit", "120"])
            .arg(&file)
            .env("BMUX_TEST_DIRECTORY", directory.0.path())
            .stdin(Stdio::null())
            .output()
            .unwrap();
        let found = [&output.stdout, &output.stderr].map(|text| String::from_utf8_lossy(text));
        let found = found.concat() + &ended(output.status);
        if found != expected {
            failed.push(format!("{name}\nexpected:\n{expected}found:\n{found}"));
        }
    }
    assert!(failed.is_empty(), "{}", failed.join("\n"));
}

/// A script that said `ready`.
struct Running {
    child: Child,
    output: BufReader<ChildStdout>,
}

impl Running {
    fn new(code: &str) -> Self {
        let mut child = program()
            .args(["--time-limit", "120", "-e", code])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let output = BufReader::new(child.stdout.take().unwrap());
        let mut running = Self { child, output };
        assert_eq!(running.line(), "ready\n");
        running
    }

    fn line(&mut self) -> String {
        let mut line = String::new();
        self.output.read_line(&mut line).unwrap();
        line
    }

    fn send(&self, signal: Signal) {
        send(&self.child, signal);
    }

    /// The rest of what it prints, and how it ended.
    fn end(mut self) -> (String, String) {
        let mut rest = String::new();
        self.output.read_to_string(&mut rest).unwrap();
        (rest, ended(self.child.wait().unwrap()))
    }
}

fn send(child: &Child, signal: Signal) {
    kill_process(Pid::from_child(child), signal).unwrap();
}

/// Unlike Node, which only `SIGKILL` ends then.
#[test]
fn a_script_that_never_comes_to_an_interrupt_ends_with_a_later_one() {
    let endless =
        "process.on('SIGINT', () => console.log('no')).on('SIGTERM', () => console.log('no'));
        console.log('ready'); for (;;);";
    let running = Running::new(endless);
    for signal in [Signal::TERM, Signal::INT, Signal::INT, Signal::TERM] {
        running.send(signal);
    }
    std::thread::sleep(Duration::from_millis(2100));
    running.send(Signal::TERM);
    std::thread::sleep(Duration::from_millis(100));
    running.send(Signal::INT);
    assert_eq!(
        running.end(),
        (String::new(), "signal SIGINT\n".to_string())
    );
}

/// The program that is waited for may use Ctrl-C itself.
#[test]
fn a_script_that_waits_for_a_program_is_not_ended() {
    let mut running = Running::new(
        "process.on('SIGINT', () => console.log('listener'));
        console.log('ready'); require('child_process').execSync('sleep 3'); console.log('waited');
        setTimeout(() => {}, 100)",
    );
    running.send(Signal::INT);
    std::thread::sleep(Duration::from_millis(2200));
    running.send(Signal::INT);
    assert_eq!(running.line(), "waited\n");
    let (rest, end) = running.end();
    assert_eq!(rest, "listener\nlistener\n");
    assert_eq!(end, "exit 0\n");
}

#[cfg(target_os = "linux")]
mod terminal {
    use std::fs::File;
    use std::io::Write as _;
    use std::os::fd::OwnedFd;
    use std::sync::mpsc;

    use rustix::pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt};
    use rustix::termios::{LocalModes, Winsize, tcgetattr, tcsetwinsize};

    use super::*;

    /// Ends the program if the test does not get on, which then fails instead of waiting. It must not
    /// be waited for while this is there: its number is its own until then.
    struct Watch(#[allow(dead_code)] mpsc::Sender<()>); // It tells by its end.

    impl Watch {
        fn new(child: &Child) -> Self {
            let id = Pid::from_child(child);
            let (tell, end) = mpsc::channel();
            std::thread::spawn(move || {
                if end.recv_timeout(Duration::from_secs(60)) == Err(mpsc::RecvTimeoutError::Timeout)
                {
                    let _ = kill_process(id, Signal::KILL);
                }
            });
            Self(tell)
        }
    }

    /// The end that a person has, and that of programs.
    fn pair() -> (OwnedFd, File) {
        // Programs do not get the first, so they see its end if a test fails.
        let flags = OpenptFlags::RDWR | OpenptFlags::NOCTTY | OpenptFlags::CLOEXEC;
        let screen = openpt(flags).unwrap();
        grantpt(&screen).unwrap();
        unlockpt(&screen).unwrap();
        let path = ptsname(&screen, Vec::new()).unwrap();
        let mut other = File::options();
        let other = other.read(true).write(true).open(path.to_str().unwrap());
        (screen, other.unwrap())
    }

    fn run(other: &File, home: &Directory, arguments: &[&str]) -> Child {
        let stream = || Stdio::from(other.try_clone().unwrap());
        program()
            .args(["--time-limit", "30"])
            .args(arguments)
            .env("HOME", home.0.path())
            .env("TERM", "xterm-256color")
            .stdin(stream())
            .stdout(stream())
            .stderr(stream())
            .spawn()
            .unwrap()
    }

    #[test]
    fn it_is_as_before_after_a_signal_ends_the_script() {
        let (screen, other) = pair();
        let shows = || {
            let modes = tcgetattr(&other).unwrap().local_modes;
            modes.contains(LocalModes::ECHO | LocalModes::ICANON)
        };
        let code = "process.once('SIGWINCH', () => console.log('size')).once('SIGTERM', () => console.log('heard'));
            process.stdin.setRawMode(true); setTimeout(() => {}, 100000); console.log('ready')";
        let home = Directory::new("raw");
        let mut child = run(&other, &home, &["-e", code]);
        let mut lines = BufReader::new(File::from(screen));
        let mut line = || {
            let mut line = String::new();
            lines.read_line(&mut line).unwrap();
            line.trim_end().to_string()
        };
        assert_eq!(line(), "ready");
        // The terminal stays as it is for who listens, and after one that ends nobody.
        send(&child, Signal::WINCH);
        assert_eq!(line(), "size");
        send(&child, Signal::WINCH);
        send(&child, Signal::TERM);
        assert_eq!(line(), "heard");
        assert!(!shows());
        send(&child, Signal::TERM);
        assert_eq!(ended(child.wait().unwrap()), "signal SIGTERM\n");
        assert!(shows());
    }

    /// Programs that read keys without waiting for events, as `readline-sync` does, and `readline`
    /// do not get what is the other's. (Node 24 gives the first an error, `EAGAIN`.)
    #[test]
    fn it_is_read_in_turn_with_and_without_events() {
        let (screen, other) = pair();
        let home = Directory::new("turns");
        // With `TERM=dumb` there is less to see.
        let code = "const fs = require('fs'), { TTY } = process.binding('tty_wrap'); process.env.TERM = 'dumb';
            const ask = (text) => new Promise((done) => {
                const rl = require('readline').createInterface(process.stdin, process.stdout);
                rl.question(text, (answer) => { rl.close(); done(answer); });
            });
            const key = () => {
                const terminal = new TTY(0, false), bytes = Buffer.alloc(16);
                terminal.setRawMode(true); process.stdout.write('key? ');
                const count = fs.readSync(0, bytes); terminal.setRawMode(false);
                return bytes.toString('utf8', 0, count);
            };
            (async () => { for (let i = 0; i < 2; i++) console.log([await ask('line? '), key()]); })();";
        let mut child = run(&other, &home, &["-e", code]);
        let _watch = Watch::new(&child);
        let mut screen = File::from(screen);
        for (keys, shown) in [
            ("", "line? "),
            ("one\r", "one\r\r\nkey? "),
            ("k", "[ 'one', 'k' ]\r\nline? "),
            ("two\r", "two\r\r\nkey? "),
            ("\x1b[A", "[ 'two', '\\x1B[A' ]\r\n"),
        ] {
            screen.write_all(keys.as_bytes()).unwrap();
            let mut seen = vec![0; shown.len()];
            screen.read_exact(&mut seen).unwrap();
            assert_eq!(String::from_utf8_lossy(&seen), shown, "{keys:?}");
        }
        assert_eq!(ended(child.wait().unwrap()), "exit 0\n");
    }

    /// Also after those signals that nobody listens for. (SIGQUIT, too, but the system then writes a
    /// file of its memory.)
    #[test]
    fn it_is_as_before_however_a_script_ends() {
        let ends = [
            ("process.exit(3)", None, "exit 3\n"),
            ("setTimeout(() => null.x)", None, "exit 1\n"),
            ("Promise.reject(1)", None, "exit 1\n"),
            ("", Some(Signal::INT), "signal SIGINT\n"),
            ("", Some(Signal::TERM), "signal SIGTERM\n"),
            ("", Some(Signal::HUP), "signal SIGHUP\n"),
        ];
        for (code, signal, end) in ends {
            let (screen, other) = pair();
            let shows = || {
                let modes = tcgetattr(&other).unwrap().local_modes;
                modes.contains(LocalModes::ECHO | LocalModes::ICANON)
            };
            let code = format!(
                "require('readline').createInterface(process.stdin, process.stdout);
                process.stdin.once('data', () => {{ {code} }}); console.log('ready')"
            );
            let home = Directory::new("ends");
            let mut child = run(&other, &home, &["-e", &code]);
            let watch = Watch::new(&child);
            let mut lines = BufReader::new(File::from(screen.try_clone().unwrap()));
            let mut line = String::new();
            lines.read_line(&mut line).unwrap();
            assert_eq!(line, "ready\r\n");
            assert!(!shows());
            match signal {
                Some(signal) => send(&child, signal),
                None => File::from(screen).write_all(b"k").unwrap(),
            }
            drop(watch);
            assert_eq!(ended(child.wait().unwrap()), end, "{code}");
            assert!(shows(), "{end}");
        }
    }

    /// What Node prints for it, too.
    #[test]
    fn a_person_answers_edits_and_leaves() {
        let (screen, other) = pair();
        let size = Winsize {
            ws_row: 24,
            ws_col: 80,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        tcsetwinsize(&other, size).unwrap();
        let home = Directory::new("lines");
        let code = "const rl = require('readline').createInterface({ input: process.stdin, output: process.stdout });
            rl.question('name? ', (n) => { console.log('hi', n); rl.setPrompt('> '); rl.prompt(); });
            rl.on('line', (l) => { console.log('got', l); rl.prompt(); }).on('close', () => console.log('closed'));";
        let mut child = run(&other, &home, &["-e", code]);
        let _watch = Watch::new(&child);
        let mut screen = File::from(screen);
        for (keys, shown) in [
            ("", "\x1b[1G\x1b[0Jname? \x1b[7G"),
            ("bob\r", "bob\r\r\nhi bob\r\n\x1b[1G\x1b[0J> \x1b[3G"),
            ("ab\x1b[D", "ab\x1b[1D"),
            ("X\r", "X\x1b[1C\r\r\ngot aXb\r\n\x1b[1G\x1b[0J> \x1b[3G"),
            ("\x1b[A", "\x1b[1G\x1b[0J> aXb\x1b[6G"),
            ("\r", "\r\r\ngot aXb\r\n\x1b[1G\x1b[0J> \x1b[3G"),
            ("\x04", "closed\r\n"),
        ] {
            screen.write_all(keys.as_bytes()).unwrap();
            let mut seen = vec![0; shown.len()];
            screen.read_exact(&mut seen).unwrap();
            assert_eq!(String::from_utf8_lossy(&seen), shown, "{keys:?}");
        }
        assert_eq!(ended(child.wait().unwrap()), "exit 0\n");
        let modes = tcgetattr(&other).unwrap().local_modes;
        assert!(modes.contains(LocalModes::ECHO | LocalModes::ICANON));
    }

    #[test]
    fn a_prompt_calls_listeners_and_still_stops_what_runs() {
        let (screen, other) = pair();
        let size = Winsize {
            ws_row: 24,
            ws_col: 80,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        tcsetwinsize(&other, size).unwrap();
        let home = Directory::new("prompt");
        let mut child = run(&other, &home, &[]);
        let watch = Watch::new(&child);
        drop(other);
        let mut keys = File::from(screen.try_clone().unwrap());
        let mut screen = File::from(screen);
        let mut shown = String::new();
        let mut until = |text: &str| {
            let mut bytes = [0; 4096];
            let end = loop {
                if let Some(at) = shown.find(text) {
                    break at + text.len();
                }
                let count = screen.read(&mut bytes);
                let count = count.unwrap_or_else(|error| panic!("{text}: {error}: {shown:?}"));
                shown += &String::from_utf8_lossy(&bytes[..count]);
            };
            shown.drain(..end);
        };
        until("leaves");
        // What a signal does to who does not listen would stop a listener that takes its time.
        let listen = "for (const s of ['SIGTERM', 'SIGINT']) process.on(s, (n, i) => { \
            const end = Date.now() + 50; while (Date.now() < end); console.log('heard', n, i + 1); }); 40 + 2\r";
        keys.write_all(listen.as_bytes()).unwrap();
        until("42\r\n");
        // Before the prompt is there again, SIGINT would stop the input.
        until("\x1b[?2004h");
        // They come from others, not by keys.
        send(&child, Signal::TERM);
        until("heard SIGTERM 16");
        until("\x1b[?2004h");
        send(&child, Signal::INT);
        until("heard SIGINT 3");
        keys.write_all(b"console.log('st' + 'art'); for (;;);\r")
            .unwrap();
        until("start\r\n");
        send(&child, Signal::INT);
        until("Interrupted");
        // What was started before runs on at the prompt.
        keys.write_all(b"require('fs').readFile('/dev/null', () => console.log('do' + 'ne'))\r")
            .unwrap();
        until("done\r\n");
        keys.write_all(b"process.removeAllListeners('SIGTERM'); 50 + 1\r")
            .unwrap();
        until("51\r\n");
        send(&child, Signal::TERM);
        // It ends by that alone, or by the time limit with another code.
        drop(watch);
        assert_eq!(ended(child.wait().unwrap()), "exit 143\n");
    }
}
