//! Both sides against each other over a stream in memory, with real programs;
//! and each side against a peer that sends anything at all.
use super::client::{self, Event, Input, Output};
use super::host::{GRACE, Host};
use super::records::{CAPACITY, Caller, Records};
use super::wire::{Frame, FrameReader, Kind, write_frame};
use super::{Ending, INPUT_WINDOW, Outcome, Refused, Run, Stop, Stopped, Why, valid_id};
use crate::trust::Role;
use bmux_plugin_runtime::background::BackgroundTasks;
use bmux_plugin_runtime::rt::{self, io::HostIo};
use proptest::prelude::*;
use std::future::Future;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};
use switchy_async::io::{AsyncReadExt as _, AsyncWriteExt as _, DuplexStream, duplex};
use switchy_fs::standard::temp_dir::{TempDir, tempdir};
use switchy_uuid::Uuid;

mod terminal;

/// Only a guard against a hang.
const HANG: Duration = Duration::from_secs(30);

fn granted<F: Future>(future: F) -> impl Future<Output = F::Output> {
    BackgroundTasks::new()
        .with_host_io(std::iter::once(&HostIo::Process).collect())
        .scoped(async { rt::time::timeout(HANG, future).await.expect("it hangs") })
}

struct World {
    host: Host,
    caller: Caller,
    allowed: Result<(), Refused>,
    root: TempDir,
}

impl World {
    fn new() -> Self {
        let root = tempdir().unwrap();
        let records = Records::open(root.path()).unwrap();
        Self {
            host: Host::new(records, Some(root.path().to_owned())),
            caller: caller(1),
            allowed: Ok(()),
            root,
        }
    }

    fn stream(&self) -> DuplexStream {
        let (near, far) = duplex(4096);
        let (host, caller) = (self.host.clone(), self.caller.clone());
        let allowed = self.allowed.clone();
        drop(rt::spawn(async move {
            host.serve(far, &caller, allowed).await;
        }));
        near
    }

    async fn run(&self, id: &str, command: &[&str]) -> Result<Running, Refused> {
        client::run(self.stream(), run(id, command)).await.unwrap()
    }

    async fn shell(&self, id: &str, script: &str) -> Running {
        self.run(id, &["sh", "-c", script]).await.unwrap()
    }

    async fn outcome(&self, id: &str) -> Option<Outcome> {
        client::outcome(self.stream(), id).await.unwrap().unwrap()
    }

    /// The outcome of `id` once it ended.
    async fn ended(&self, id: &str) -> Outcome {
        loop {
            let outcome = self.outcome(id).await.unwrap();
            if outcome.ending.is_some() {
                return outcome;
            }
            rt::time::sleep(Duration::from_millis(5)).await;
        }
    }
}

type Running = (Input, Output<DuplexStream>);

fn caller(number: u128) -> Caller {
    Caller {
        principal: Uuid::from_u128(number),
        key: format!("key-{number}"),
        name: "laptop".to_owned(),
        role: Role::Full,
    }
}

fn run(id: &str, command: &[&str]) -> Run {
    Run {
        id: id.to_owned(),
        command: command.iter().map(ToString::to_string).collect(),
        ..Run::default()
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
struct Said {
    output: Vec<u8>,
    error: Vec<u8>,
}

async fn rest(output: &mut Output<DuplexStream>) -> (Said, Ending) {
    let mut said = Said::default();
    loop {
        match output.next().await.unwrap() {
            Event::Output(bytes) => said.output.extend(bytes),
            Event::Error(bytes) => said.error.extend(bytes),
            Event::Alive => {}
            Event::Ended(ending) => return (said, ending),
        }
    }
}

/// Read until the command said `line`.
async fn hear(output: &mut Output<DuplexStream>, line: &str) -> String {
    let mut heard = String::new();
    while !heard.contains(line) {
        match output.next().await.unwrap() {
            Event::Output(bytes) => heard.push_str(&String::from_utf8(bytes).unwrap()),
            other => panic!("{other:?}"),
        }
    }
    heard
}

/// Whether a process runs; one that only waits to be reaped does not.
fn runs(pid: &str) -> bool {
    let state = std::process::Command::new("ps")
        .args(["-o", "stat=", "-p", pid.trim()])
        .output()
        .unwrap();
    !matches!(state.stdout.first(), None | Some(b'Z'))
}

async fn gone(pid: &str) {
    while runs(pid) {
        rt::time::sleep(Duration::from_millis(5)).await;
    }
}

const fn exited(code: i32) -> Ending {
    Ending::Exited { code }
}

#[tokio::test(flavor = "multi_thread")]
async fn streams_are_bytes_and_stay_apart() {
    granted(async {
        let world = World::new();
        let (mut input, mut output) = world
            .shell("copy", "cat; printf 'done\\n' >&2; exit 7")
            .await;
        let sent: Vec<u8> = (0..=255).cycle().take(3_000_000).collect();
        let bytes = sent.clone();
        let sending = async move {
            input.write(&bytes).await.unwrap();
            input.end().await.unwrap();
        };
        let ((), (said, ending)) = switchy_async::join!(sending, rest(&mut output));
        assert!(said.output == sent, "every byte, in order");
        assert_eq!(said.error, b"done\n");
        assert_eq!(ending, exited(7));
        let outcome = world.outcome("copy").await.unwrap();
        assert_eq!((outcome.ending, outcome.stopped), (Some(exited(7)), None));
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn arguments_arrive_as_they_were_given() {
    granted(async {
        let world = World::new();
        let words = [
            "",
            " a  b ",
            "$HOME `id` $(id)",
            "'\"\\",
            "--",
            "-n",
            "ü\n*",
            ";exit 1",
        ];
        let mut command = vec!["printf", "%s\\0"];
        command.extend(words);
        let (_input, mut output) = world.run("words", &command).await.unwrap();
        let (said, ending) = rest(&mut output).await;
        assert_eq!(ending, exited(0));
        let expected = words.map(|word| format!("{word}\0")).concat();
        assert_eq!(String::from_utf8(said.output).unwrap(), expected);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn directory_and_variables_are_the_askers() {
    granted(async {
        let world = World::new();
        std::fs::create_dir(world.root.path().join("work")).unwrap();
        let mut ask = run("where", &["sh", "-c", "pwd; echo \"$GREETING\""]);
        ask.directory = Some("work".to_owned());
        ask.environment = [("GREETING".to_owned(), "hi there".to_owned())].into();
        let (_input, mut output) = client::run(world.stream(), ask).await.unwrap().unwrap();
        let said = String::from_utf8(rest(&mut output).await.0.output).unwrap();
        assert!(said.ends_with("/work\nhi there\n"), "{said}");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn what_reads_no_input_is_still_told_to_stop() {
    granted(async {
        let world = World::new();
        let (mut input, mut output) = world.shell("deaf", "echo up; exec sleep 60").await;
        hear(&mut output, "up").await;
        let stopper = input.stopper();
        let sending = async move {
            // Twice what may wait: it can't all be sent before the end. What is
            // left then is dropped, or refused if the end was told already.
            let _ = input.write(&vec![0; 2 * INPUT_WINDOW]).await;
        };
        let stopping = async move {
            rt::time::sleep(Duration::from_millis(50)).await;
            stopper.stop(Stop::Interrupt).await.unwrap();
        };
        let ((), (), (_, ending)) = switchy_async::join!(sending, stopping, rest(&mut output));
        assert_eq!(ending, Ending::Signalled { signal: 2 });
        let outcome = world.outcome("deaf").await.unwrap();
        assert_eq!(outcome.stopped, Some(Stopped::Asked));
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn input_a_command_does_not_want_does_not_hold_it() {
    granted(async {
        let world = World::new();
        let (mut input, mut output) = world.shell("full", "exec <&-; sleep 0.2; exit 3").await;
        let sending = async move { while input.write(&vec![0; 65_536]).await.is_ok() {} };
        let ((), (_, ending)) = switchy_async::join!(sending, rest(&mut output));
        assert_eq!(ending, exited(3));
    })
    .await;
}

/// As `switchy_connect` joins a forwarded stream to what serves it, and a tunnel
/// to its program: a failure in one direction ends both.
fn joined(served: DuplexStream) -> DuplexStream {
    let (near, far) = duplex(4096);
    drop(rt::spawn(async move {
        let (mut from_device, mut to_device) = switchy_async::io::split(far);
        let (mut from_host, mut to_host) = switchy_async::io::split(served);
        let asking = async {
            switchy_async::io::copy(&mut from_device, &mut to_host).await?;
            to_host.shutdown().await
        };
        let answering = async {
            switchy_async::io::copy(&mut from_host, &mut to_device).await?;
            to_device.shutdown().await
        };
        let _ = switchy_async::try_join!(asking, answering);
    }));
    near
}

#[tokio::test(flavor = "multi_thread")]
async fn a_command_that_ends_while_input_comes_is_heard_to_the_end() {
    granted(async {
        let world = World::new();
        for number in 0..5 {
            let script = "head -c 20000 /dev/zero; echo disk full >&2; exit 1";
            let ask = run(&format!("early-{number}"), &["sh", "-c", script]);
            let stream = joined(joined(world.stream()));
            let (mut input, mut output) = client::run(stream, ask).await.unwrap().unwrap();
            // Both ways take a while: input is under way when the command ends,
            // and its output is not all there yet.
            let sending = async move {
                while input.write(&[0; 1024]).await.is_ok() {
                    rt::time::sleep(Duration::from_millis(1)).await;
                }
            };
            let hearing = async {
                rt::time::sleep(Duration::from_millis(100)).await;
                rest(&mut output).await
            };
            let ((), (said, ending)) = switchy_async::join!(sending, hearing);
            assert_eq!(said.output.len(), 20_000);
            assert_eq!(said.error, b"disk full\n");
            assert_eq!(ending, exited(1));
        }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_host_that_can_keep_no_record_says_so() {
    granted(async {
        let world = World::new();
        let (_input, mut output) = world.run("zero", &["true"]).await.unwrap();
        rest(&mut output).await;
        let path = world.root.path().join("connections/commands/commands.json");
        std::fs::write(&path, "not json").unwrap();
        let refused = world.run("one", &["true"]).await.err().unwrap();
        assert_eq!(refused.why, Why::Unavailable);
        assert!(refused.message.contains("unreadable"), "{refused}");
        let unknown = client::outcome(world.stream(), "one").await.unwrap();
        assert!(unknown.unwrap_err().message.contains("unreadable"));
        // Another reason comes first.
        let mut world = world;
        world.allowed = Err(Refused::new(Why::NotAllowed, "no"));
        let refused = world.run("one", &["true"]).await.err().unwrap();
        assert_eq!(refused.why, Why::NotAllowed);

        // So does one that could not even open them.
        let (near, far) = duplex(4096);
        drop(rt::spawn(super::host::unavailable(far, refused)));
        let refused = client::run(near, run("one", &["true"])).await.unwrap();
        assert_eq!(refused.err().unwrap().why, Why::NotAllowed);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn stopping_ends_all_a_command_started() {
    granted(async {
        let world = World::new();
        // One of them ignores the request, and nobody hears it.
        let script = "(trap '' TERM; while :; do sleep 0.1; done) >/dev/null 2>&1 & \
                      echo $!; exec sleep 60";
        let (input, mut output) = world.shell("many", script).await;
        let stubborn = hear(&mut output, "\n").await;
        assert!(runs(&stubborn));
        input.stopper().stop(Stop::Terminate).await.unwrap();
        assert_eq!(rest(&mut output).await.1, Ending::Signalled { signal: 15 });
        gone(&stubborn).await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_command_that_will_not_end_is_killed_after_a_while() {
    granted(async {
        let world = World::new();
        let script = "exec 2>/dev/null; trap 'echo no' TERM; echo up; while :; do sleep 0.1; done";
        let (input, mut output) = world.shell("stubborn", script).await;
        hear(&mut output, "up").await;
        let asked = Instant::now();
        input.stopper().stop(Stop::Terminate).await.unwrap();
        let (said, ending) = rest(&mut output).await;
        assert_eq!(said.output, b"no\n");
        assert_eq!(ending, Ending::Signalled { signal: 9 });
        assert!(asked.elapsed() >= GRACE);

        // Or at once when asked again.
        let (input, mut output) = world.shell("impatient", script).await;
        hear(&mut output, "up").await;
        input.stopper().stop(Stop::Terminate).await.unwrap();
        hear(&mut output, "no").await;
        input.stopper().stop(Stop::Kill).await.unwrap();
        assert_eq!(rest(&mut output).await.1, Ending::Signalled { signal: 9 });
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lost_connection_ends_the_command_and_can_be_asked_about() {
    granted(async {
        let world = World::new();
        let (input, mut output) = world.shell("lost", "echo $$; sleep 60; echo late").await;
        let pid = hear(&mut output, "\n").await;
        let running = world.outcome("lost").await.unwrap();
        assert_eq!((running.ending, running.ended_at), (None, None));
        drop((input, output));
        let outcome = world.ended("lost").await;
        assert_eq!(outcome.ending, Some(Ending::Signalled { signal: 15 }));
        assert_eq!(outcome.stopped, Some(Stopped::ConnectionLost));
        assert!(outcome.ended_at.is_some());
        gone(&pid).await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn what_a_command_detached_outlives_it() {
    granted(async {
        let world = World::new();
        let script = "sleep 60 >/dev/null 2>&1 </dev/null & echo $!";
        let (_input, mut output) = world.shell("detach", script).await;
        let (said, ending) = rest(&mut output).await;
        assert_eq!(ending, exited(0));
        let pid = String::from_utf8(said.output).unwrap();
        assert!(runs(&pid));
        std::process::Command::new("kill")
            .arg(pid.trim())
            .status()
            .unwrap();
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn refusals_say_why_and_run_nothing() {
    granted(async {
        let mut world = World::new();
        let why = |refused: Result<Running, Refused>| refused.err().unwrap().why;
        assert_eq!(
            why(world.run("a", &["no-such-program-here"]).await),
            Why::NoProgram
        );
        assert_eq!(why(world.run("b", &["/"]).await), Why::NotStarted);
        assert_eq!(why(world.run("c", &[]).await), Why::Invalid);
        assert_eq!(why(world.run("not an id", &["true"]).await), Why::Invalid);
        let mut nowhere = run("d", &["true"]);
        nowhere.directory = Some("missing".to_owned());
        let refused = client::run(world.stream(), nowhere).await.unwrap();
        assert_eq!(why(refused), Why::NotStarted);
        // Nothing that was not started has an outcome.
        for id in ["a", "b", "c", "d", "never"] {
            assert_eq!(world.outcome(id).await, None, "{id}");
        }
        // So its id is free, as that says.
        for id in ["a", "b", "d"] {
            let (_input, mut output) = world.run(id, &["true"]).await.unwrap();
            assert_eq!(rest(&mut output).await.1, exited(0));
            assert_eq!(why(world.run(id, &["true"]).await), Why::IdUsed);
            assert_eq!(world.outcome(id).await.unwrap().ending, Some(exited(0)));
        }

        let marker = world.root.path().join("ran");
        let touch = ["touch", marker.to_str().unwrap()];
        world.allowed = Err(Refused::new(Why::NotAllowed, "no"));
        assert_eq!(why(world.run("e", &touch).await), Why::NotAllowed);
        assert!(!client::about(world.stream()).await.unwrap().may_run);
        assert!(!marker.exists());
        // It may be allowed later, by the same id.
        world.allowed = Ok(());
        assert!(client::about(world.stream()).await.unwrap().may_run);
        let (_input, mut output) = world.run("e", &touch).await.unwrap();
        assert_eq!(rest(&mut output).await.1, exited(0));
        assert!(marker.exists());
        // Then never again, but by another device.
        assert_eq!(why(world.run("e", &["true"]).await), Why::IdUsed);
        world.caller = caller(2);
        assert_eq!(world.outcome("e").await, None, "it is another's");
        assert!(world.run("e", &["true"]).await.is_ok());
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn records_name_the_program_and_nothing_it_was_given() {
    granted(async {
        let world = World::new();
        let mut ask = run("quiet", &["/bin/sh", "-c", "cat", "s3cret-argument"]);
        ask.environment = [("TOKEN".to_owned(), "s3cret-variable".to_owned())].into();
        let shown = format!("{ask:?}");
        let (mut input, mut output) = client::run(world.stream(), ask).await.unwrap().unwrap();
        let _ = input.write(b"s3cret-input").await;
        let _ = input.end().await;
        rest(&mut output).await;
        let record = world.host.records().newest(10).unwrap().pop().unwrap();
        assert_eq!(record.program, "sh");
        assert_eq!(record.device_name, "laptop");
        let stored = std::fs::read(world.root.path().join("connections/commands/commands.json"));
        let stored = String::from_utf8(stored.unwrap()).unwrap();
        for text in [stored, shown, format!("{record:?}")] {
            assert!(!text.contains("s3cret"), "{text}");
        }
    })
    .await;
}

#[test]
fn a_command_whose_bmux_ended_has_an_unknown_ending() {
    let root = tempdir().unwrap();
    let locks = |root: &Path| {
        let entries = std::fs::read_dir(root.join("connections/commands")).unwrap();
        entries
            .filter(|entry| {
                let name = entry.as_ref().unwrap().file_name();
                Path::new(&name)
                    .extension()
                    .is_some_and(|end| end == "runs")
            })
            .count()
    };
    let who = caller(1);
    let first = Records::open(root.path()).unwrap();
    first.begin(&who, "one", "sleep").unwrap().unwrap();
    first.begin(&who, "two", "sleep").unwrap().unwrap();
    first.end(&who, "two", exited(0), None).unwrap();
    let second = Records::open(root.path()).unwrap();
    let ending = |records: &Records, id| {
        let outcome = records.outcome(&who.key, id).unwrap();
        outcome.unwrap().ending
    };
    assert_eq!(ending(&second, "one"), None, "the first runs it still");
    drop(first);
    assert_eq!(ending(&second, "one"), Some(Ending::Unknown));
    assert_eq!(ending(&second, "two"), Some(exited(0)));
    second.begin(&who, "three", "sleep").unwrap().unwrap();
    second.end(&who, "three", exited(1), None).unwrap();
    drop(second);
    assert_eq!(locks(root.path()), 0, "locks go with who held them");
}

/// A full disk, as far as the records can tell.
#[cfg(unix)]
#[test]
fn an_ending_that_could_not_be_written_is_told_and_written_later() {
    use std::os::unix::fs::PermissionsExt as _;

    let root = tempdir().unwrap();
    let directory = root.path().join("connections/commands");
    let writable = |mode| {
        std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    let who = caller(1);
    let first = Records::open(root.path()).unwrap();
    let second = Records::open(root.path()).unwrap();
    let ending = |records: &Records, id| {
        let outcome = records.outcome(&who.key, id).unwrap();
        outcome.unwrap().ending
    };
    let fails = |id| {
        first.begin(&who, id, "sleep").unwrap().unwrap();
        writable(0o500);
        first.end(&who, id, exited(3), None).unwrap_err();
        assert_eq!(ending(&first, id), Some(exited(3)));
        assert_eq!(first.newest(1).unwrap()[0].ending, Some(exited(3)));
        writable(0o700);
        assert_eq!(ending(&second, id), None, "it is not written yet");
    };
    // With the next change,
    fails("one");
    first.begin(&who, "next", "sleep").unwrap().unwrap();
    assert_eq!(ending(&second, "one"), Some(exited(3)));
    // the next look,
    fails("two");
    assert_eq!(ending(&first, "two"), Some(exited(3)));
    assert_eq!(ending(&second, "two"), Some(exited(3)));
    fails("three");
    // or at the latest when that bmux ends.
    drop(first);
    assert_eq!(ending(&second, "three"), Some(exited(3)));
    assert_eq!(ending(&second, "next"), Some(Ending::Unknown));
}

#[test]
fn the_oldest_that_ended_are_forgotten() {
    let root = tempdir().unwrap();
    let directory = root.path().join("connections/commands");
    let records = Records::open(root.path()).unwrap();
    let who = caller(1);
    records.begin(&who, "running", "sleep").unwrap().unwrap();
    records.begin(&who, "model", "sleep").unwrap().unwrap();
    records.end(&who, "model", exited(0), None).unwrap();
    // As if many more had run.
    let path = directory.join("commands.json");
    let stored: Vec<serde_json::Value> =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    let mut many = vec![stored[0].clone()];
    many.extend((1..CAPACITY).map(|number| {
        let mut record = stored[1].clone();
        record["id"] = format!("old-{number}").into();
        record
    }));
    std::fs::write(&path, serde_json::to_vec(&many).unwrap()).unwrap();
    records.begin(&who, "new", "sleep").unwrap().unwrap();
    let known = |id| records.outcome(&who.key, id).unwrap().is_some();
    assert!(known("running") && known("old-2") && known("new"));
    assert!(!known("old-1"));
    assert_eq!(records.newest(usize::MAX).unwrap().len(), CAPACITY);
    assert_eq!(records.newest(1).unwrap()[0].id, "new");
}

#[test]
fn a_command_that_was_not_let_run_leaves_its_id_and_others_alone() {
    let root = tempdir().unwrap();
    let records = Records::open(root.path()).unwrap();
    let who = caller(1);
    let barred = Refused::new(Why::NotAllowed, "no");
    records.refuse(&who, "one", "ls", barred.clone()).unwrap();
    assert_eq!(records.outcome(&who.key, "one").unwrap(), None);
    records.begin(&who, "one", "ls").unwrap().unwrap();
    assert!(records.outcome(&who.key, "one").unwrap().is_some());
    // Paired again, it is the same device, which must not run it again.
    let again = Caller {
        principal: Uuid::from_u128(99),
        ..who.clone()
    };
    let twice = records.begin(&again, "one", "ls").unwrap().unwrap_err();
    assert_eq!(twice.why, Why::IdUsed);

    for number in 0..150 {
        let id = format!("barred-{number}");
        records
            .refuse(&caller(2), &id, "ls", barred.clone())
            .unwrap();
    }
    let kept = records.newest(usize::MAX).unwrap();
    assert_eq!(kept.len(), 101);
    assert_eq!(kept.last().unwrap().id, "barred-149");
    assert!(records.outcome(&who.key, "one").unwrap().is_some());
}

#[tokio::test(flavor = "multi_thread")]
async fn more_input_than_was_credited_ends_the_command() {
    granted(async {
        let world = World::new();
        let mut stream = world.stream();
        let ask = super::Ask::Run(run("greedy", &["sleep", "60"]));
        write_frame(&mut stream, &Frame::json(Kind::Ask, &ask).unwrap())
            .await
            .unwrap();
        let chunk = Frame::new(Kind::Input, vec![0; super::wire::MAX_DATA]);
        // The pipe to the command takes some of it.
        for _ in 0..2 * INPUT_WINDOW / super::wire::MAX_DATA {
            if write_frame(&mut stream, &chunk).await.is_err() {
                break;
            }
        }
        assert_eq!(
            world.ended("greedy").await.stopped,
            Some(Stopped::ConnectionLost)
        );
    })
    .await;
}

fn frame() -> impl Strategy<Value = Frame> {
    (
        prop::sample::select(Kind::ALL.to_vec()),
        prop::collection::vec(any::<u8>(), 0..600),
    )
        .prop_map(|(kind, mut payload)| {
            payload.truncate(kind.limit());
            Frame::new(kind, payload)
        })
}

fn block_on<T>(future: impl Future<Output = T>) -> T {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap()
        .block_on(granted(future))
}

/// Frames a peer could send, with some that are JSON of the right kind.
fn hostile() -> impl Strategy<Value = Vec<u8>> {
    let json = prop::sample::select(vec![
        (Kind::Stop, &br#""terminate""#[..]),
        (Kind::Stop, br#""kill""#),
        (
            Kind::Answer,
            br#"{"answer":"about","system":"x","processor":"y","version":"1","may-run":true}"#,
        ),
        (Kind::End, br#"{"how":"exited","code":0}"#),
        (Kind::Credit, &[255; 4]),
        (Kind::Ask, br#"{"ask":"about"}"#),
    ])
    .prop_map(|(kind, payload)| Frame::new(kind, payload.to_vec()));
    let bytes = prop_oneof![
        3 => prop_oneof![frame(), json].prop_map(|frame| encode(&frame)),
        1 => prop::collection::vec(any::<u8>(), 0..40),
    ];
    prop::collection::vec(bytes, 0..12).prop_map(|parts| parts.concat())
}

fn encode(frame: &Frame) -> Vec<u8> {
    let mut bytes = vec![frame.kind as u8];
    bytes.extend(u32::try_from(frame.payload.len()).unwrap().to_be_bytes());
    bytes.extend(&frame.payload);
    bytes
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    /// However the stream cuts them, and however often a read is given up.
    #[test]
    fn frames_arrive_as_they_were_sent(
        frames in prop::collection::vec(frame(), 1..8),
        pipe in 1..700usize,
    ) {
        block_on(async {
            let (mut near, far) = duplex(pipe);
            let sent = frames.clone();
            let sending = rt::spawn(async move {
                for frame in &sent {
                    write_frame(&mut near, frame).await.unwrap();
                    rt::yield_now().await;
                }
            });
            let mut reader = FrameReader::new(far);
            for frame in &frames {
                let read = loop {
                    let given_up = rt::time::timeout(Duration::ZERO, reader.read()).await;
                    if let Ok(read) = given_up {
                        break read;
                    }
                    rt::yield_now().await;
                };
                assert_eq!(&read.unwrap(), frame);
            }
            sending.await.unwrap();
            let end = reader.read().await.unwrap_err();
            assert_eq!(end.kind(), std::io::ErrorKind::UnexpectedEof);
        });
    }

    #[test]
    fn a_length_beyond_the_limit_is_refused_unread(
        kind in prop::sample::select(Kind::ALL.to_vec()),
        beyond in 1..u32::MAX / 2,
    ) {
        block_on(async {
            let length = u32::try_from(kind.limit()).unwrap() + beyond;
            let mut bytes = vec![kind as u8];
            bytes.extend(length.to_be_bytes());
            let error = FrameReader::new(&bytes[..]).read().await.unwrap_err();
            assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
        });
    }

    /// Whatever a device sends, before or after its command started, the host
    /// ends the command, says so on record, and serves the next.
    #[test]
    fn a_host_outlives_any_device(
        started in any::<bool>(),
        terminal in any::<bool>(),
        bytes in hostile(),
    ) {
        block_on(async {
            let world = World::new();
            let mut stream = world.stream();
            if started {
                let run = run("hostile", &["cat"]);
                let ask = if terminal {
                    super::Ask::Terminal { run, terminal: super::Terminal::default() }
                } else {
                    super::Ask::Run(run)
                };
                let ask = Frame::json(Kind::Ask, &ask).unwrap();
                write_frame(&mut stream, &ask).await.unwrap();
            }
            // Read what it says meanwhile, as it may wait for that.
            let (mut read, mut write) = switchy_async::io::split(stream);
            let reading = rt::spawn(async move {
                let _ = read.read_to_end(&mut Vec::new()).await;
            });
            let _ = write.write_all(&bytes).await;
            let _ = write.shutdown().await;
            reading.await.unwrap();
            if started {
                assert!(world.ended("hostile").await.ending.is_some());
            }
            assert!(client::about(world.stream()).await.unwrap().may_run);
        });
    }

    /// Whatever a host sends, the device neither hangs nor panics.
    #[test]
    fn a_device_outlives_any_host(
        started in any::<bool>(),
        terminal in any::<bool>(),
        bytes in hostile(),
    ) {
        block_on(async {
            let (near, mut far) = duplex(1 << 20);
            if started {
                let answer = Frame::json(Kind::Answer, &super::Answer::Started(super::host::about(true, None))).unwrap();
                write_frame(&mut far, &answer).await.unwrap();
            }
            far.write_all(&bytes).await.unwrap();
            far.shutdown().await.unwrap();
            let run = run("x", &["y"]);
            let running = if terminal {
                client::run_on_terminal(near, run, super::Terminal::default()).await
            } else {
                client::run(near, run).await
            };
            if let Ok(Ok((_input, mut output))) = running {
                while let Ok(event) = output.next().await {
                    if matches!(event, Event::Ended(_)) {
                        break;
                    }
                }
            }
        });
    }

    #[test]
    fn an_id_is_safe_wherever_it_is_shown(id in any::<String>()) {
        prop_assert_eq!(
            valid_id(&id),
            !id.is_empty() && id.len() <= 64
                && id.chars().all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
        );
    }
}

/// Requests of a newer bmux still parse, and so do its answers.
#[test]
fn what_is_new_is_passed_over() {
    let ask = r#"{"ask":"run","id":"a","command":["b"],"priority":"high"}"#;
    assert_eq!(
        serde_json::from_str::<super::Ask>(ask).unwrap(),
        super::Ask::Run(run("a", &["b"]))
    );
    // An older host does not say what it has.
    let about = r#"{"system":"x","processor":"y","version":"1","may-run":true}"#;
    let about: super::About = serde_json::from_str(about).unwrap();
    assert!(!about.terminal && about.role.is_none());
    let refused = r#"{"answer":"refused","why":"tired","message":"later"}"#;
    assert_eq!(
        serde_json::from_str::<super::Answer>(refused).unwrap(),
        super::Answer::Refused(Refused::new(Why::Other, "later"))
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn many_run_at_once() {
    granted(async {
        let world = Arc::new(World::new());
        let running: Vec<_> = (0..20)
            .map(|number| {
                let world = Arc::clone(&world);
                rt::spawn(async move {
                    let id = format!("n{number}");
                    let (mut input, mut output) = world.run(&id, &["cat"]).await.unwrap();
                    input.write(id.as_bytes()).await.unwrap();
                    input.end().await.unwrap();
                    let (said, ending) = rest(&mut output).await;
                    assert_eq!(said.output, id.as_bytes());
                    assert_eq!(ending, exited(0));
                })
            })
            .collect();
        for one in running {
            one.await.unwrap();
        }
    })
    .await;
}
