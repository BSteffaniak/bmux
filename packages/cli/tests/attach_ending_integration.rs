//! An attached client that a signal ends leaves its terminal as it found it.
#![cfg(unix)]

#[allow(dead_code)]
mod support;

use std::collections::BTreeSet;
use std::time::{Duration, Instant};

use bmux_pty::{PtyCommand, PtyEvent, PtyProcess, PtySize};

/// The modes that `output` leaves on: private modes, and levels of the keyboard protocol.
fn left_on(output: &[u8]) -> (BTreeSet<String>, i32) {
    let (mut modes, mut levels) = (BTreeSet::new(), 0);
    for sequence in String::from_utf8_lossy(output).split("\x1b[").skip(1) {
        let Some(end) = sequence.find(|c: char| c.is_ascii_alphabetic()) else {
            continue;
        };
        let (parameters, last) = (&sequence[..end], &sequence[end..=end]);
        if let Some(numbers) = parameters.strip_prefix('?') {
            for number in numbers.split(';').map(str::to_owned) {
                match last {
                    "h" => modes.insert(number),
                    "l" => modes.remove(&number),
                    _ => continue,
                };
            }
        } else if last == "u" && parameters.starts_with('>') {
            levels += 1;
        } else if last == "u" && parameters.starts_with('<') {
            levels -= 1;
        }
    }
    // The cursor shows and lines wrap from the start.
    for on_at_first in ["7", "25"] {
        modes.remove(on_at_first);
    }
    (modes, levels)
}

/// Whether the cursor was left hidden.
fn cursor_hidden(output: &[u8]) -> bool {
    let output = String::from_utf8_lossy(output);
    output.rfind("\x1b[?25l") > output.rfind("\x1b[?25h")
}

/// Take what the client writes until `done`, or its exit status.
fn until(
    client: &mut PtyProcess,
    output: &mut Vec<u8>,
    what: &str,
    done: impl Fn(&[u8]) -> bool,
) -> Option<bmux_pty::PtyExit> {
    let deadline = Instant::now() + support::HANG_GUARD;
    while !done(output) {
        assert!(
            Instant::now() < deadline,
            "{what}: {}",
            String::from_utf8_lossy(output)
        );
        match client.next_event_timeout(Duration::from_millis(50)) {
            Some(PtyEvent::Output(bytes) | PtyEvent::Stdout(bytes)) => {
                // The client waits for its terminal to say what it is. Off Linux it asks first
                // whether the terminal has the keyboard protocol, in the same write.
                if bytes.windows(4).any(|window| window == b"\x1b[?u") {
                    let writer = client.writer().expect("terminal writer");
                    writer.write(b"\x1b[?0u").expect("answer");
                }
                if bytes.windows(3).any(|window| window == b"\x1b[c") {
                    let writer = client.writer().expect("terminal writer");
                    writer.write(b"\x1b[?62;22c").expect("answer");
                }
                output.extend(bytes);
            }
            Some(PtyEvent::Exited(exit)) => return Some(exit),
            None => {}
        }
    }
    None
}

#[test]
fn a_client_ended_by_a_signal_leaves_the_terminal_as_it_was() {
    let mut server = support::ServerEnv::new("attach-ending");
    server.isolate_shell_config();
    server.start();
    support::assert_success(&server.run(&["session", "new", "ending"]), "create session");
    support::assert_success(
        &server.run(&["new-tab", "--session", "ending", "--name", "lifeboat"]),
        "create tab",
    );
    for (signal, status) in [("-TERM", 143), ("-HUP", 129)] {
        let like = server.command(&["attach", "ending"]);
        // A shell notes the terminal's own settings before and after, and the client's process.
        let mut command = PtyCommand::new("/bin/sh")
            .arg("-c")
            .arg(
                "stty -g > before; sh -c 'echo $$ > client; exec \"$0\" \"$@\"' \"$0\" \"$@\"; \
                 status=$?; stty -g > after; exit $status",
            )
            .arg(like.get_program())
            .args(like.get_args())
            .current_dir(server.root());
        for (key, value) in like.get_envs() {
            command = match value {
                Some(value) => command.env(key, value),
                None => command.env_remove(key),
            };
        }
        let size = PtySize {
            rows: 30,
            cols: 100,
        };
        let mut client = command.spawn(size).expect("start the attach client");
        let mut output = Vec::new();
        let ended = until(&mut client, &mut output, "the attachment", |output| {
            output.windows(8).any(|window| window == b"lifeboat")
        });
        assert!(ended.is_none(), "the client ended: {ended:?}");
        let (modes, levels) = left_on(&output);
        assert!(
            modes.contains("1000") && modes.contains("2004") && levels == 1,
            "nothing to restore: {modes:?}, {levels}"
        );

        let noted = |name| std::fs::read_to_string(server.root().join(name)).expect(name);
        let sent = std::process::Command::new("kill")
            .args([signal, noted("client").trim()])
            .status();
        assert!(sent.expect("run kill").success());
        let exit = until(&mut client, &mut output, "the client's end", |_| false)
            .expect("the client's status");
        assert_eq!(exit.code(), Some(status), "{signal}: {exit:?}");
        // The end may be told before the last output.
        while let Some(PtyEvent::Output(bytes) | PtyEvent::Stdout(bytes)) =
            client.next_event_timeout(Duration::from_millis(200))
        {
            output.extend(bytes);
        }
        assert_eq!(left_on(&output), (BTreeSet::new(), 0), "{signal}");
        assert!(!cursor_hidden(&output), "{signal}");
        assert_eq!(noted("after"), noted("before"), "{signal}");
    }
    server.finish();
}
