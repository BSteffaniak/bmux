//! A paste into a pane whose program reads nothing for a while arrives byte for byte.
//!
//! The client runs in a terminal of this test; its server is an isolated fixture server, and
//! the program runs in a real pane.
#![cfg(unix)]

#[allow(dead_code)]
mod support;

use std::time::{Duration, Instant};

use bmux_pty::{PtyCommand, PtyEvent, PtyProcess, PtySize};

/// The attach client on its terminal, and all it wrote there.
struct Terminal {
    process: PtyProcess,
    output: Vec<u8>,
}

impl Terminal {
    fn attach(server: &support::ServerEnv, session: &str) -> Self {
        let like = server.command(&["attach", session]);
        let mut command = PtyCommand::new(like.get_program())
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
        Self {
            process: command.spawn(size).expect("start the attach client"),
            output: Vec::new(),
        }
    }

    fn send(&self, bytes: &[u8]) {
        let writer = self.process.writer().expect("terminal writer");
        writer.write(bytes.to_vec()).expect("write to the client");
    }

    /// Take what the client writes until `done`.
    fn until(&mut self, what: &str, done: impl Fn(&[u8]) -> bool) {
        let deadline = Instant::now() + support::HANG_GUARD;
        while !done(&self.output) {
            assert!(
                Instant::now() < deadline,
                "{what}: {}",
                String::from_utf8_lossy(&self.output)
            );
            match self.process.next_event_timeout(Duration::from_millis(50)) {
                Some(PtyEvent::Output(bytes) | PtyEvent::Stdout(bytes)) => {
                    // The client waits for its terminal to say what it is.
                    if bytes.windows(3).any(|window| window == b"\x1b[c") {
                        self.send(b"\x1b[?62;22c");
                    }
                    self.output.extend(bytes);
                }
                Some(PtyEvent::Exited(exit)) => panic!(
                    "{what}: the client ended: {exit:?}: {}",
                    String::from_utf8_lossy(&self.output)
                ),
                None => {}
            }
        }
    }

    fn shows(&mut self, text: &str) {
        let from = self.output.len();
        self.until(text, |output| {
            output[from..]
                .windows(text.len())
                .any(|window| window == text.as_bytes())
        });
    }
}

#[test]
fn a_paste_into_a_program_that_pauses_arrives_whole() {
    let mut server = support::ServerEnv::new("attach-paste");
    server.isolate_shell_config();
    server.start();
    support::assert_success(&server.run(&["session", "new", "paste"]), "create session");
    support::assert_success(
        &server.run(&["new-tab", "--session", "paste", "--name", "lifeboat"]),
        "create tab",
    );
    // Takes bracketed pastes but reads nothing for longer than the server waits for a pane that
    // does not read (two seconds), then `$1` bytes into `$2`.
    let program = server.root().join("pauses.sh");
    std::fs::write(
        &program,
        "stty raw -echo\nprintf '\\033[?2004hpaus%s' ing\nsleep 5\n\
         head -c \"$1\" > \"$2.part\"\nmv \"$2.part\" \"$2\"\nstty sane\nprintf '\\033[?2004l'\n",
    )
    .unwrap();

    let mut terminal = Terminal::attach(&server, "paste");
    terminal.shows("lifeboat");
    // One that fits one message, and one that does not.
    for length in [30 * 1024, 200 * 1024] {
        let mut paste = b"\x1b[200~".to_vec();
        paste.extend(
            (0..length).map(|index| b'a' + u8::try_from((index / 7 + index / 1009) % 26).unwrap()),
        );
        paste.extend(b"\x1b[201~");
        // A key behind the paste stays behind it.
        let expected = [&paste[..], b"x"].concat();
        let got = server.root().join(format!("got-{length}"));
        let command = format!(
            "sh {} {} {}\r",
            program.display(),
            expected.len(),
            got.display()
        );
        terminal.send(command.as_bytes());
        terminal.shows("pausing");
        terminal.send(&paste);
        terminal.send(b"x");
        terminal.until("the paste", |_| got.exists());
        let arrived = std::fs::read(&got).unwrap();
        assert!(
            arrived == expected,
            "{length} bytes: every byte once and in order ({} of {} arrived)",
            arrived
                .iter()
                .zip(&expected)
                .take_while(|(got, sent)| got == sent)
                .count(),
            expected.len()
        );
    }

    drop(terminal);
    server.finish();
}
