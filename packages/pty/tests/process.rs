//! Behaviour of processes run on a real pseudo-terminal that only the operating system can show:
//! descriptors and signal handling inherited from the caller. Everything else is checked
//! against both the operating system and the simulator in `conformance.rs`.
#![cfg(all(unix, not(feature = "simulator")))]

use std::time::Duration;

use bmux_pty::{PtyCommand, PtyEvent, PtySize};

fn sh(script: &str) -> PtyCommand {
    PtyCommand::new("/bin/sh").args(["-c", script])
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

#[test]
fn programs_start_with_default_signal_handling_and_no_stray_descriptors() {
    use std::os::fd::AsRawFd as _;
    // An inheritable descriptor in the caller, and an ignored interrupt.
    let (reader, writer) = std::io::pipe().unwrap();
    // SAFETY: fcntl and signal on owned descriptors and a valid signal.
    unsafe {
        let flags = libc::fcntl(writer.as_raw_fd(), libc::F_GETFD);
        libc::fcntl(writer.as_raw_fd(), libc::F_SETFD, flags & !libc::FD_CLOEXEC);
    }
    let leaked = writer.as_raw_fd();
    let previous = unsafe { libc::signal(libc::SIGINT, libc::SIG_IGN) };
    let mut process = sh(&format!(
        "if [ -e /dev/fd/{leaked} ]; then echo leaked; else echo closed; fi; echo ready; while :; do sleep 0.05; done"
    ))
    .spawn(PtySize::new(80, 24))
    .unwrap();
    unsafe { libc::signal(libc::SIGINT, previous) };
    let mut output = Vec::new();
    while !text(&output).contains("ready") {
        if let Some(PtyEvent::Output(bytes)) = process.next_event_timeout(Duration::from_secs(10)) {
            output.extend(bytes);
        }
    }
    assert!(text(&output).contains("closed"), "{:?}", text(&output));
    // Interrupting works although the caller ignores interrupts.
    process.interrupt().unwrap();
    let exit = process
        .events()
        .find_map(|event| match event {
            PtyEvent::Exited(exit) => Some(exit),
            _ => None,
        })
        .unwrap();
    assert_eq!(exit.signal(), Some(libc::SIGINT));
    drop((reader, writer));
}

/// The next exit, and all output until then.
fn rest(process: &mut bmux_pty::PtyProcess) -> (String, bmux_pty::PtyExit) {
    let mut output = Vec::new();
    loop {
        match process.next_event_timeout(Duration::from_secs(30)) {
            Some(PtyEvent::Output(bytes) | PtyEvent::Stdout(bytes)) => output.extend(bytes),
            Some(PtyEvent::Exited(exit)) => return (text(&output), exit),
            None => panic!("it hangs: {}", text(&output)),
        }
    }
}

#[test]
fn a_signal_reaches_a_shells_job_in_a_group_of_its_own() {
    let mut process = PtyCommand::new("/bin/sh")
        .arg("-i")
        .spawn(PtySize::new(80, 24))
        .unwrap();
    let writer = process.writer().unwrap();
    // The job survives its shell unless it is signalled too: it ignores the hangup.
    // Its line has "woke" in two pieces: some shells print the line of a job that was killed.
    let line = "sh -c 'trap \"\" HUP; echo \"job=$$\"; sleep 1000; echo wo\"\"ke; exit 5'\r";
    writer.write(line).unwrap();
    let mut output = Vec::new();
    while !text(&output)
        .split("job=")
        .any(|rest| rest.starts_with(|digit: char| digit.is_ascii_digit()))
    {
        match process.next_event_timeout(Duration::from_secs(30)) {
            Some(PtyEvent::Output(bytes)) => output.extend(bytes),
            other => panic!("{other:?}: {}", text(&output)),
        }
    }
    let control = process.control();
    assert!(control.is_held());
    // The shell ignores this one, the job does not.
    control.signal(bmux_pty::Signal::Terminate).unwrap();
    writer.write("exit 6\r").unwrap();
    let (said, exit) = rest(&mut process);
    assert!(!said.contains("woke"), "{said}");
    assert_eq!(exit.code(), Some(6));
    assert!(!control.is_held());
}

/// The threads of this process named as those of a terminal's writer.
#[cfg(target_os = "linux")]
fn writers() -> usize {
    std::fs::read_dir("/proc/self/task")
        .unwrap()
        .filter_map(|task| std::fs::read_to_string(task.unwrap().path().join("comm")).ok())
        .filter(|name| name.trim() == "bmux-pty-writer")
        .count()
}

#[cfg(target_os = "linux")]
#[test]
fn what_nobody_will_read_is_given_up() {
    let before = writers();
    let mut process = sh("stty raw -echo; echo ready; head -c 1000 >/dev/null")
        .spawn(PtySize::new(80, 24))
        .unwrap();
    let writer = process.writer().unwrap();
    process.next_event_timeout(Duration::from_secs(30));
    for _ in 0..32 {
        writer.write(vec![b'x'; 32_768]).unwrap();
    }
    rest(&mut process);
    drop((writer, process));
    let since = std::time::Instant::now();
    while writers() > before {
        assert!(since.elapsed() < Duration::from_secs(10), "it writes on");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn trying_to_write_never_waits() {
    let mut process = sh("stty raw -echo; echo ready; sleep 0.5; head -c 4000000 | wc -c")
        .spawn(PtySize::new(80, 24))
        .unwrap();
    let writer = process.writer().unwrap();
    assert!(writer.try_write(b"").unwrap());
    let ready = process.next_event_timeout(Duration::from_secs(30));
    assert!(matches!(ready, Some(PtyEvent::Output(_))), "{ready:?}");
    let part = [b'x'; 40_000];
    let (mut taken, mut full) = (0, false);
    while taken < 100 {
        if writer.try_write(&part).unwrap() {
            taken += 1;
        } else {
            full = true;
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    assert!(full, "nothing reads, and still the queue never filled");
    let (said, _) = rest(&mut process);
    assert!(said.contains("4000000"), "{said}");
    // Nobody is left to write to.
    let gone = (0..1_000)
        .find_map(|_| {
            std::thread::sleep(Duration::from_millis(10));
            writer.try_write(b"x").err()
        })
        .expect("writing to the dead fails");
    assert_eq!(gone.kind(), std::io::ErrorKind::BrokenPipe);
}
