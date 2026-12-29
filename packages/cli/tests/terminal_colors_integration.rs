//! Programs in panes hear the colors of the terminal that shows them, and its answers to the
//! client never end up typed into a pane, however late they come.
#![cfg(unix)]

#[allow(dead_code)]
mod support;

use std::time::{Duration, Instant};

use bmux_pty::{PtyCommand, PtyEvent, PtyProcess, PtySize};

/// Dark text on a light ground.
const COLORS: &[u8] = b"\x1b]10;rgb:2020/2020/2020\x1b\\\x1b]11;rgb:fafa/fafa/f0f0\x1b\\";
const ATTRIBUTES: &[u8] = b"\x1b[?62;22c";

/// How a terminal answers. The client waits 100 ms.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Answers {
    AtOnce,
    Late,
    InTwo,
    Never,
}

/// The attach client on its terminal, and all it wrote there.
struct Terminal {
    process: PtyProcess,
    output: Vec<u8>,
    answers: Answers,
}

impl Terminal {
    fn attach(server: &support::ServerEnv, session: &str, answers: Answers) -> Self {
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
            answers,
        }
    }

    fn send(&self, bytes: &[u8]) {
        let writer = self.process.writer().expect("terminal writer");
        writer.write(bytes.to_vec()).expect("write to the client");
    }

    /// Answer the client's questions, as its terminal may.
    fn answer(&self) {
        let pause = || std::thread::sleep(Duration::from_millis(150));
        match self.answers {
            Answers::Never => {}
            Answers::AtOnce => self.send(&[COLORS, ATTRIBUTES].concat()),
            Answers::Late => {
                pause();
                self.send(&[COLORS, ATTRIBUTES].concat());
            }
            Answers::InTwo => {
                self.send(&COLORS[..40]);
                pause();
                self.send(&[&COLORS[40..], ATTRIBUTES].concat());
            }
        }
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
                        self.answer();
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

fn contains(bytes: &[u8], text: &str) -> bool {
    bytes
        .windows(text.len())
        .any(|window| window == text.as_bytes())
}

/// What a program in the pane is told of its background, asked until it is `expected`.
fn background_is(terminal: &mut Terminal, server: &support::ServerEnv, expected: &[&str]) {
    let answer = server.root().join("answer");
    let program = server.root().join("ask.sh");
    std::fs::write(
        &program,
        "stty raw -echo min 0 time 20\nprintf '\\033]11;?\\033\\\\'\n\
         dd bs=64 count=1 2>/dev/null > \"$1.part\"\nmv \"$1.part\" \"$1\"\nstty sane\n",
    )
    .unwrap();
    let deadline = Instant::now() + support::HANG_GUARD;
    loop {
        let _ = std::fs::remove_file(&answer);
        let command = format!("sh {} {}\r", program.display(), answer.display());
        terminal.send(command.as_bytes());
        terminal.until("the pane's answer", |_| answer.exists());
        let told = std::fs::read(&answer).unwrap();
        if expected.iter().any(|expected| contains(&told, expected)) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "{expected:?}: {}",
            String::from_utf8_lossy(&told).escape_debug()
        );
    }
}

#[test]
fn programs_hear_the_terminals_colors_and_late_answers_are_not_typed() {
    let mut server = support::ServerEnv::new("terminal-colors");
    server.isolate_shell_config();
    server.start();
    // Without an answer in time it is that of the profile: which one depends on the terminfo
    // entries of the system.
    let assumed = &["11;rgb:1a1a/1a1a/1a1a", "11;rgb:0000/0000/0000"][..];
    let told = &["11;rgb:fafa/fafa/f0f0"][..];
    for (answers, background) in [
        (Answers::Never, assumed),
        (Answers::Late, assumed),
        (Answers::InTwo, told),
        (Answers::AtOnce, told),
    ] {
        let session = format!("{answers:?}").to_lowercase();
        support::assert_success(&server.run(&["session", "new", &session]), "create session");
        let tab = format!("boat-{session}");
        support::assert_success(
            &server.run(&["new-tab", "--session", &session, "--name", &tab]),
            "create tab",
        );
        let mut terminal = Terminal::attach(&server, &session, answers);
        terminal.shows(&tab);
        // Whatever was typed before is on the same line.
        terminal.send(b"echo sea''horse\r");
        terminal.shows("seahorse");
        assert!(
            !contains(&terminal.output, "fafa"),
            "{answers:?}: {}",
            String::from_utf8_lossy(&terminal.output)
        );
        background_is(&mut terminal, &server, background);
    }
    server.finish();
}
