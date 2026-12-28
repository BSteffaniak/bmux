//! `tty` on a terminal: one made for the test, which the script opens like a file.
#![allow(clippy::disallowed_methods, clippy::disallowed_types)] // The files of tests.
#![cfg(target_os = "linux")]

mod support;

use std::fs::File;
use std::io::{Read as _, Write as _};
use std::os::fd::OwnedFd;
use std::thread;
use std::time::Duration;

use bmux_js_host::Limits;
use rustix::pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt};
use rustix::termios::{LocalModes, Winsize, tcgetattr, tcsetwinsize};
use support::{Run, run_with};

fn size(columns: u16, rows: u16) -> Winsize {
    Winsize {
        ws_row: rows,
        ws_col: columns,
        ws_xpixel: 0,
        ws_ypixel: 0,
    }
}

/// A terminal of 80 by 24: this end, which has the keys and the screen, and the path of the
/// other.
fn terminal() -> (OwnedFd, String) {
    let screen = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY).unwrap();
    grantpt(&screen).unwrap();
    unlockpt(&screen).unwrap();
    let path = ptsname(&screen, Vec::new()).unwrap();
    tcsetwinsize(&screen, size(80, 24)).unwrap();
    (screen, path.into_string().unwrap())
}

fn run(path: &str, code: &str) -> Run {
    let limits = Limits {
        run_time: Some(Duration::from_secs(30)),
        ..Limits::default()
    };
    let code = format!(
        "const fs = require('fs'), tty = require('tty'); const open = () => fs.openSync(process.argv[1], fs.constants.O_RDWR | fs.constants.O_NOCTTY); {code}"
    );
    let argv = vec!["bmux".to_string(), path.to_string()];
    run_with(limits, argv, |host| host.run_code(&code))
}

#[test]
fn keys_are_read_one_by_one_and_the_terminal_is_as_before() {
    let (screen, path) = terminal();
    let other = File::options().read(true).write(true).open(&path).unwrap();
    let is_cooked = |file: &File| {
        let modes = tcgetattr(file).unwrap().local_modes;
        modes.contains(LocalModes::ICANON | LocalModes::ECHO | LocalModes::ISIG)
    };
    assert!(is_cooked(&other));
    let mut keys = File::from(screen);
    let seen = other.try_clone().unwrap();
    let typing = thread::spawn(move || {
        while is_cooked(&seen) {
            thread::sleep(Duration::from_millis(5));
        }
        // No line ends, and Ctrl-C is a key like others.
        keys.write_all(b"a\x03\r").unwrap();
        keys
    });
    let run = run(
        &path,
        "const input = new tty.ReadStream(open()); let all = '';
         console.log(input.isTTY, input.isRaw, input.setRawMode(true) === input, input.isRaw, tty.isatty(input.fd));
         input.on('data', (key) => { all += key; if (all.length >= 3) { console.log(JSON.stringify(all)); input.pause(); process.exit(); } });",
    );
    let keys = typing.join().unwrap();
    assert_eq!(
        (run.out.as_str(), run.err.as_str()),
        ("true false true true true\n\"a\\u0003\\r\"\n", "")
    );
    assert!(is_cooked(&other));
    drop(keys);
}

/// As `readline-sync` does.
#[test]
fn keys_are_read_without_events_with_the_handle_of_a_terminal() {
    let (screen, path) = terminal();
    let other = File::options().read(true).write(true).open(&path).unwrap();
    let is_cooked = |file: &File| {
        let modes = tcgetattr(file).unwrap().local_modes;
        modes.contains(LocalModes::ICANON | LocalModes::ECHO)
    };
    let mut keys = File::from(screen);
    let seen = other.try_clone().unwrap();
    let typing = thread::spawn(move || {
        keys.write_all(b"a line\n").unwrap();
        while is_cooked(&seen) {
            thread::sleep(Duration::from_millis(5));
        }
        keys.write_all(b"k").unwrap();
        keys
    });
    let run = run(
        &path,
        "const { TTY, isTTY } = process.binding('tty_wrap'); const fd = open(), terminal = new TTY(fd, false);
         const bytes = Buffer.alloc(64), read = (size) => JSON.stringify(bytes.toString('utf8', 0, fs.readSync(fd, bytes, 0, size)));
         const size = []; console.log(isTTY(fd), terminal.getWindowSize(size), size, read(64));
         console.log(terminal.setRawMode(true), read(1), terminal.setRawMode(false));
         const stream = new tty.ReadStream(open()); console.log(stream._handle instanceof TTY, stream._handle.setRawMode(false)); stream.destroy();
         const context = {}, none = new TTY(99, context); console.log(context.code, none.setRawMode(true) < 0, none.getWindowSize([]) < 0);",
    );
    let keys = typing.join().unwrap();
    assert_eq!(
        (run.out.as_str(), run.err.as_str()),
        (
            "true 0 [ 80, 24 ] \"a line\\n\"\n0 \"k\" 0\ntrue 0\nEINVAL true true\n",
            ""
        )
    );
    assert!(is_cooked(&other));
    drop(keys);
}

#[test]
fn a_screen_has_a_size_and_takes_text() {
    let (screen, path) = terminal();
    // What nobody has open cannot be read.
    let _other = File::options().read(true).write(true).open(&path).unwrap();
    let mut screen = File::from(screen);
    let resized = screen.try_clone().unwrap();
    let resizing = thread::spawn(move || {
        // Until the script said that it listens.
        let mut seen = Vec::new();
        let mut buffer = [0; 256];
        while !seen.ends_with(b"!") {
            let count = screen.read(&mut buffer).unwrap();
            seen.extend_from_slice(&buffer[..count]);
        }
        tcsetwinsize(&resized, size(100, 40)).unwrap();
        // It is a terminal for as long as somebody has this end.
        (String::from_utf8(seen).unwrap(), resized)
    });
    // Time passes only by waiting there, so the script waits in the real one too.
    let run = run(
        &path,
        "const out = new tty.WriteStream(open()); out.on('error', console.log);
         console.log(out.isTTY, out.columns, out.rows, out.getWindowSize(), out.hasColors(256, { TERM: 'xterm-256color' }));
         out.on('resize', () => { console.log('resize', out.getWindowSize()); clearInterval(waiting); out.columns = 7; console.log(out.getWindowSize()); out.destroy(); });
         const pause = new Int32Array(new SharedArrayBuffer(4));
         const waiting = setInterval(() => Atomics.wait(pause, 0, 0, 20), 20);
         out.write('hi\\n'); out.cursorTo(3, 1); out.clearLine(0, () => out.write('!'));",
    );
    assert_eq!(
        (run.out.as_str(), run.err.as_str()),
        (
            "true 80 24 [ 80, 24 ] true\nresize [ 100, 40 ]\n[ 7, 40 ]\n",
            ""
        )
    );
    let (seen, _screen) = resizing.join().unwrap();
    assert_eq!(seen, "hi\r\n\x1b[2;4H\x1b[2K!");
}
