//! Commands on a terminal of their own, with real programs on real ones.
use super::super::client::Screen;
use super::super::wire::MAX_DATA;
use super::super::{OUTPUT_WINDOW, Size, Terminal};
use super::*;

const SIZE: Size = Size {
    columns: 91,
    rows: 27,
};

fn like(kind: &str) -> Terminal {
    Terminal {
        size: SIZE,
        kind: Some(kind.to_owned()),
        ..Terminal::default()
    }
}

/// A command on a terminal, all of whose output is shown at once.
struct Window {
    input: Input,
    screen: Screen,
    output: Output<DuplexStream>,
    seen: String,
}

impl Window {
    async fn open(world: &World, id: &str, command: &[&str], terminal: Terminal) -> Self {
        let (input, output) = client::run_on_terminal(world.stream(), run(id, command), terminal)
            .await
            .unwrap()
            .unwrap();
        Self {
            screen: input.screen().unwrap(),
            input,
            output,
            seen: String::new(),
        }
    }

    async fn shell(world: &World, id: &str, script: &str) -> Self {
        Self::open(world, id, &["sh", "-c", script], like("xterm-256color")).await
    }

    async fn next(&mut self) -> Option<Ending> {
        match self.output.next().await.unwrap() {
            Event::Output(bytes) => {
                let _ = self.screen.shown(bytes.len()).await;
                self.seen.push_str(&String::from_utf8_lossy(&bytes));
            }
            Event::Alive => {}
            Event::Error(bytes) => panic!("errors are output: {bytes:?}"),
            Event::Ended(ending) => return Some(ending),
        }
        None
    }

    async fn see(&mut self, text: &str) {
        while !self.seen.contains(text) {
            let ended = self.next().await;
            assert_eq!(ended, None, "{text} never came: {}", self.seen);
        }
    }

    async fn end(&mut self) -> Ending {
        loop {
            if let Some(ending) = self.next().await {
                return ending;
            }
        }
    }
}

#[test]
fn a_command_finds_the_terminal_it_was_asked_from() {
    block_on(async {
        let world = World::new();
        let terminal = Terminal {
            environment: [("COLORTERM".to_owned(), "truecolor".to_owned())].into(),
            ..like("xterm-256color")
        };
        // Bash as `sh` sets `COLUMNS` itself once a program has run.
        let script = "columns=${COLUMNS-none}; test -t 0 && test -t 1 && test -t 2 && stty size; \
                      echo \"$TERM $COLORTERM $columns\"; echo err >&2; exit 3";
        let mut window = Window::open(&world, "tty", &["sh", "-c", script], terminal).await;
        assert!(window.output.host().terminal);
        assert_eq!(window.output.host().role.as_deref(), Some("full"));
        assert_eq!(window.end().await, Ending::Exited { code: 3 });
        assert_eq!(
            window.seen,
            "27 91\r\nxterm-256color truecolor none\r\nerr\r\n"
        );
        let outcome = world.outcome("tty").await.unwrap();
        assert_eq!(outcome.ending, Some(Ending::Exited { code: 3 }));

        // One id runs once, whichever way.
        let again = client::run_on_terminal(world.stream(), run("tty", &["true"]), like("dumb"));
        let refused = again.await.unwrap().err().unwrap();
        assert_eq!(refused.why, Why::IdUsed);
        let nothing = run("no", &["no-such-program-anywhere"]);
        let nothing = client::run_on_terminal(world.stream(), nothing, like("dumb"));
        let refused = nothing.await.unwrap().err().unwrap();
        assert_eq!(refused.why, Why::NoProgram);
    });
}

#[test]
fn a_kind_the_host_does_not_know_is_the_usual_one() {
    // Without the lookup nothing is known of kinds, and none is replaced.
    let lookup = std::process::Command::new("infocmp").arg("dumb").output();
    if lookup.is_err() {
        return;
    }
    block_on(async {
        let world = World::new();
        for (id, kind, told) in [
            ("a", "vt100", "vt100"),
            ("b", "no-such-terminal", "xterm-256color"),
            ("c", "-V", "xterm-256color"),
        ] {
            let command = ["sh", "-c", "echo \"<$TERM>\""];
            let mut window = Window::open(&world, id, &command, like(kind)).await;
            window.end().await;
            assert_eq!(window.seen.trim(), format!("<{told}>"));
        }
    });
}

#[test]
fn the_terminal_follows_every_size() {
    block_on(async {
        let world = World::new();
        // It looks: some shells lose a WINCH that comes while its trap runs.
        let script = "echo ready; while :; do now=$(stty size); \
                      [ \"$now\" = \"$was\" ] || echo \"$now\"; was=$now; sleep 0.02; done";
        let mut window = Window::shell(&world, "sizes", script).await;
        window.see("ready").await;
        for (columns, rows, shown) in [
            (1, 1, "1 1\r\n"),
            (500, 200, "200 500\r\n"),
            // One that does not know its size.
            (0, 0, "24 80\r\n"),
            (2, 3, "3 2\r\n"),
        ] {
            window.seen.clear();
            window.screen.resize(Size { columns, rows }).await.unwrap();
            window.see(shown).await;
        }
        // Many at once: the last one stays.
        for columns in 10..200 {
            window
                .screen
                .resize(Size { columns, rows: 9 })
                .await
                .unwrap();
        }
        window.see("9 199\r\n").await;
    });
}

#[test]
fn a_size_for_a_command_that_just_ended_does_not_cost_its_end() {
    block_on(async {
        let world = World::new();
        let (read, mut write) = switchy_async::io::split(world.stream());
        let mut read = FrameReader::new(read);
        let ask = super::super::Ask::Terminal {
            run: run("ended", &["sh", "-c", "exit 4"]),
            terminal: like("dumb"),
        };
        let ask = Frame::json(Kind::Ask, &ask).unwrap();
        write_frame(&mut write, &ask).await.unwrap();
        assert_eq!(read.read().await.unwrap().kind, Kind::Answer);
        // It ended, which nobody told here yet.
        let outcome = world.ended("ended").await;
        assert_eq!(outcome.ending, Some(Ending::Exited { code: 4 }));
        let size = Frame::resize(SIZE);
        write_frame(&mut write, &size).await.unwrap();
        while read.read().await.unwrap().kind != Kind::End {}
        // The host reads on, or what carries the stream drops the end with it.
        for _ in 0..200 {
            write_frame(&mut write, &size).await.unwrap();
            rt::time::sleep(Duration::from_millis(1)).await;
        }
    });
}

#[test]
fn a_flood_waits_for_the_screen_and_ctrl_c_does_not() {
    block_on(async {
        let world = World::new();
        let (mut input, mut output) =
            client::run_on_terminal(world.stream(), run("flood", &["yes"]), like("dumb"))
                .await
                .unwrap()
                .unwrap();
        let screen = input.screen().unwrap();
        // Nothing is shown, so the host sends one window and no more: that would
        // be an error here. A piece that finds no room for all of it waits.
        let mut waiting = 0;
        while waiting <= OUTPUT_WINDOW - MAX_DATA {
            match output.next().await.unwrap() {
                Event::Output(bytes) => waiting += bytes.len(),
                other => panic!("{other:?}"),
            }
        }
        // The host is heard all the same. It answers once no output is on its way.
        screen.ping().await.unwrap();
        loop {
            match output.next().await.unwrap() {
                Event::Output(bytes) => {
                    waiting += bytes.len();
                    screen.ping().await.unwrap();
                }
                Event::Alive => break,
                other @ (Event::Error(_) | Event::Ended(_)) => panic!("{other:?}"),
            }
        }
        assert!(waiting <= OUTPUT_WINDOW, "{waiting}");
        input.write(b"\x03").await.unwrap();
        screen.shown(waiting).await.unwrap();
        loop {
            match output.next().await.unwrap() {
                Event::Output(bytes) => screen.shown(bytes.len()).await.unwrap(),
                Event::Alive => {}
                Event::Ended(ending) => {
                    assert_eq!(ending, Ending::Signalled { signal: 2 });
                    break;
                }
                other @ Event::Error(_) => panic!("{other:?}"),
            }
        }
    });
}

#[test]
fn a_wide_paste_arrives_whole() {
    block_on(async {
        let world = World::new();
        let paste: Vec<u8> = (0..1_500_000_usize)
            .map(|at| b"abcdefghijklmnopqrstuvwxyz\r"[at % 27])
            .collect();
        let script = format!("stty raw -echo; echo ready; head -c {} >paste", paste.len());
        let mut window = Window::shell(&world, "paste", &script).await;
        window.see("ready").await;
        let Window {
            mut input, output, ..
        } = window;
        let (mut output, sent) = (output, paste.clone());
        let sending = rt::spawn(async move {
            input.write(&sent).await.unwrap();
            input
        });
        assert_eq!(rest(&mut output).await.1, Ending::Exited { code: 0 });
        drop(sending.await.unwrap());
        let arrived = std::fs::read(world.root.path().join("paste")).unwrap();
        assert!(arrived == paste, "{} of {}", arrived.len(), paste.len());
    });
}

/// An interactive shell with a job in the foreground, which has a process group
/// of its own: the ids of both.
async fn busy_shell(world: &World, id: &str) -> (Window, [String; 2]) {
    let mut window = Window::open(world, id, &["sh", "-i"], like("dumb")).await;
    let line = b"echo \"shell=$$.\"; sh -c 'echo \"job=$$.\"; exec sleep 1000'\r";
    window.input.write(line).await.unwrap();
    let number = |seen: &str, name: &str| {
        seen.split(name)
            .filter_map(|rest| rest.split_once('.'))
            .map(|(number, _)| number.to_owned())
            .find(|number| number.parse::<u32>().is_ok())
    };
    loop {
        if let (Some(shell), Some(job)) =
            (number(&window.seen, "shell="), number(&window.seen, "job="))
        {
            return (window, [shell, job]);
        }
        assert_eq!(window.next().await, None, "{}", window.seen);
    }
}

#[test]
fn a_lost_connection_hangs_up_a_shell_and_its_job() {
    block_on(async {
        let world = World::new();
        let (window, pids) = busy_shell(&world, "lost").await;
        drop(window);
        let outcome = world.ended("lost").await;
        assert_eq!(outcome.stopped, Some(Stopped::ConnectionLost));
        for pid in &pids {
            gone(pid).await;
        }
        // It heeded the hangup: what doesn't is killed.
        assert_ne!(outcome.ending, Some(Ending::Signalled { signal: 9 }));
    });
}

#[test]
fn stopping_reaches_a_shell_and_its_job() {
    block_on(async {
        let world = World::new();
        for (id, stop) in [("hangup", Stop::Hangup), ("kill", Stop::Kill)] {
            let (mut window, pids) = busy_shell(&world, id).await;
            window.input.stopper().stop(stop).await.unwrap();
            window.end().await;
            for pid in &pids {
                gone(pid).await;
            }
            let outcome = world.outcome(id).await.unwrap();
            assert_eq!(outcome.stopped, Some(Stopped::Asked));
        }
    });
}

#[test]
fn what_is_typed_makes_the_signals() {
    block_on(async {
        let world = World::new();
        let (mut window, _) = busy_shell(&world, "typed").await;
        // The job ends, and the shell goes on.
        window.input.write(b"\x03").await.unwrap();
        let line = b"echo \"still $((40 + 2))\"\r";
        window.input.write(line).await.unwrap();
        window.see("still 42").await;
        window.input.write(b"exit 7\r").await.unwrap();
        assert_eq!(window.end().await, Ending::Exited { code: 7 });
    });
}

#[test]
fn a_host_that_sends_more_than_there_is_room_for_is_not_read_on() {
    block_on(async {
        let (near, mut far) = duplex(1 << 20);
        let started = super::super::Answer::Started(super::super::host::about(true, None));
        let started = Frame::json(Kind::Answer, &started).unwrap();
        write_frame(&mut far, &started).await.unwrap();
        for _ in 0..=OUTPUT_WINDOW / 32_768 {
            let frame = Frame::new(Kind::Output, vec![b'x'; 32_768]);
            write_frame(&mut far, &frame).await.unwrap();
        }
        let (_input, mut output) =
            client::run_on_terminal(near, run("x", &["y"]), Terminal::default())
                .await
                .unwrap()
                .unwrap();
        let error = loop {
            if let Err(error) = output.next().await {
                break error;
            }
        };
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
    });
}
