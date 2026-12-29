//! `bmux remote exec`, `bmux remote result`, and `bmux remote serve-command`
//! at the other end of a host's program.
use super::reach::{self, Found, READY, Unreached};
use super::screen;
use super::stdio::{self, To, Writer};
use super::{flag, option, positional};
use bmux_cli_output::printable_line;
use bmux_error::{Result, bail, ensure};
use bmux_plugin_sdk::NativeCommandContext;
use bmux_plugin_sdk::rt;
use bmux_plugin_sdk::rt::signal::{Signal, SignalKind, ignored};
use bmux_remote_transport::command::client::{self, Event, Input, Output, Stopper};
use bmux_remote_transport::command::{
    self, Ending, Outcome, Refused, Run, Size, Stop, Terminal, Why,
};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::time::Duration;
use switchy_async::io::{AsyncReadExt as _, AsyncWriteExt as _};
use switchy_async::sync::mpsc;

/// bmux itself failed, as `ssh` says it: [`Said`] tells more.
pub(super) const FAILED: i32 = 255;
const NOT_EXECUTABLE: i32 = 126;
const NOT_FOUND: i32 = 127;
/// What [`Ending::Unknown`] means. Nobody may take it for an end.
const UNSEEN: &str = "nobody saw how it ended, and it may still run there";
/// Added to the signal that ended a command, as shells do.
const SIGNALLED: i32 = 128;

const USAGE: &str = "usage: bmux remote exec [--terminal] [--key KEY] [--dir DIR] \
                     [--env NAME[=VALUE]]... [--id ID] [--result FILE] HOST [--] COMMAND [ARG]...";

/// What was asked for.
#[derive(Debug, PartialEq, Eq)]
struct Arguments {
    host: String,
    /// The key it must have.
    key: Option<String>,
    run: Run,
    /// The command gets a terminal there.
    terminal: bool,
    result: Option<PathBuf>,
}

/// What was given as a host's key. A wrong one is an error: it must not pass for
/// none.
fn host_key(key: &str) -> Result<String> {
    reach::as_key(key).ok_or_else(|| {
        bmux_error::err!("{key:?} is no key of a host; see host_key in `bmux remote hosts --json`")
    })
}

/// Options come before the command, whose own words are left as they are.
fn arguments(args: &[String], variable: impl Fn(&str) -> Option<String>) -> Result<Arguments> {
    let mut host = None;
    let mut key = None;
    let mut run = Run::default();
    let mut terminal = false;
    let mut result = None;
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        if arg == "--" || !arg.starts_with('-') {
            if host.is_none() {
                ensure!(arg != "--", "{USAGE}");
                host = Some(arg.clone());
                continue;
            }
            if arg != "--" {
                run.command.push(arg.clone());
            }
            run.command.extend(rest.by_ref().cloned());
            break;
        }
        let (name, value) = arg
            .split_once('=')
            .map_or((arg.as_str(), None), |(name, value)| {
                (name, Some(value.to_owned()))
            });
        let mut value = || {
            value
                .clone()
                .or_else(|| rest.next().cloned())
                .ok_or_else(|| bmux_error::err!("{name} needs a value\n{USAGE}"))
        };
        match name {
            "--terminal" if arg == name => terminal = true,
            "--key" => key = Some(host_key(&value()?)?),
            "--dir" => run.directory = Some(value()?),
            "--id" => run.id = value()?,
            "--result" => result = Some(value()?.into()),
            "--env" => {
                let set = value()?;
                let (name, value) = if let Some((name, value)) = set.split_once('=') {
                    (name.to_owned(), value.to_owned())
                } else {
                    // Its value never shows in a list of processes.
                    let value = variable(&set).ok_or_else(|| {
                        bmux_error::err!("--env {set}: no such variable is set here")
                    })?;
                    (set, value)
                };
                run.environment.insert(name, value);
            }
            _ => bail!("unknown option {name}; a command starting with - goes after --\n{USAGE}"),
        }
    }
    let Some(host) = host.filter(|_| !run.command.is_empty()) else {
        bail!("{USAGE}");
    };
    if run.id.is_empty() {
        run.id = switchy_uuid::new_v4().to_string();
    }
    ensure!(
        command::valid_id(&run.id),
        "an id has 1 to {} letters, digits, -, _ and .",
        command::MAX_ID
    );
    Ok(Arguments {
        host,
        key,
        run,
        terminal,
        result,
    })
}

/// How a run went, for a program and for people.
struct Said {
    result: Value,
    code: i32,
    message: Option<String>,
}

/// `message` may hold a host's words: they never reach the terminal as they are.
fn said(state: &str, code: i32, message: Option<String>) -> Said {
    let message = message.map(|message| printable_line(&message).into_owned());
    let mut result = json!({ "state": state });
    if let Some(message) = &message {
        result["message"] = json!(message);
    }
    Said {
        result,
        code,
        message,
    }
}

fn ended(ending: Ending) -> Said {
    match ending {
        Ending::Exited { code } => {
            let mut said = said("exited", code, None);
            said.result["code"] = json!(code);
            said
        }
        Ending::Signalled { signal } => {
            let mut said = said("signalled", SIGNALLED + signal, None);
            said.result["signal"] = json!(signal);
            said
        }
        Ending::Unknown => said("unknown", FAILED, Some(UNSEEN.to_owned())),
    }
}

/// The command never ran, and this is no answer of the host's.
fn not_started(why: &str, message: String) -> Said {
    let mut said = said("not-started", FAILED, Some(message));
    said.result["why"] = json!(why);
    said
}

fn refused(refused: &Refused) -> Said {
    let code = match refused.why {
        Why::NoProgram => NOT_FOUND,
        Why::NotStarted => NOT_EXECUTABLE,
        _ => FAILED,
    };
    let mut said = said("not-started", code, Some(refused.message.clone()));
    said.result["why"] = json!(refused.why);
    said
}

pub async fn exec(context: &NativeCommandContext) -> Result<i32> {
    let arguments = match arguments(&context.arguments, |name| switchy_env::var(name).ok()) {
        Ok(arguments) => arguments,
        Err(error) => {
            switchy_process::eprintln!("bmux: {error:#}");
            return Ok(FAILED);
        }
    };
    let (host, id) = (arguments.host.clone(), arguments.run.id.clone());
    let paths = super::paths(context);
    let here = arguments.terminal.then(screen::here).transpose();
    let mut said = match here {
        Ok(terminal) => {
            run(
                &paths,
                arguments.host,
                arguments.key,
                arguments.run,
                terminal,
            )
            .await
        }
        Err(error) => not_started("no-terminal", error),
    };
    if let Some(message) = &said.message {
        switchy_process::eprintln!("bmux: {message}");
    }
    if let Some(file) = arguments.result {
        said.result["host"] = json!(host);
        said.result["id"] = json!(id);
        if let Err(error) = switchy_fs::sync::write(&file, format!("{}\n", said.result)) {
            switchy_process::eprintln!("bmux: can't write {}: {error}", file.display());
        }
    }
    Ok(said.code)
}

fn unreachable(error: &Unreached, message: String) -> Said {
    let mut said = said("unreachable", FAILED, Some(message));
    said.result["why"] = json!(error.why);
    said
}

/// Whether the host refused because it knows no terminals.
async fn knows_no_terminal(paths: &bmux_config::ConfigPaths, found: &Found) -> bool {
    let Ok(stream) = found.open(paths).await else {
        return false;
    };
    client::about(stream)
        .await
        .is_ok_and(|about| !about.terminal)
}

/// Run `run` on `host`, on a terminal there if it is to be the one `here`.
async fn run(
    paths: &bmux_config::ConfigPaths,
    host: String,
    key: Option<String>,
    run: Run,
    here: Option<Terminal>,
) -> Said {
    let unreachable = |error: Unreached| unreachable(&error, format!("{host}: {}", error.message));
    let found = match reach::find(paths, &host, key.as_deref()).await {
        Ok(found) => found,
        Err(error) => return self::unreachable(&error, error.message.clone()),
    };
    let stream = match found.open(paths).await {
        Ok(stream) => stream,
        Err(error) => return unreachable(error),
    };
    let id = run.id.clone();
    let lost = |error: &std::io::Error| {
        said(
            "lost",
            FAILED,
            Some(format!(
                "lost the connection to {host} ({error}); `bmux remote result {host} {id}` tells \
                 what became of the command"
            )),
        )
    };
    let size = here.as_ref().map(|terminal| terminal.size);
    let running = match here {
        Some(terminal) => client::run_on_terminal(stream, run, terminal).await,
        None => client::run(stream, run).await,
    };
    let (input, output) = match running {
        Ok(Ok(running)) => running,
        Ok(Err(why)) => {
            if size.is_some() && why.why == Why::Invalid && knows_no_terminal(paths, &found).await {
                return not_started(
                    reach::TOO_OLD,
                    format!(
                        "the bmux on {host} is too old to give commands a terminal; update it there"
                    ),
                );
            }
            return refused(&why);
        }
        Err(error) if error.kind() == std::io::ErrorKind::InvalidInput => {
            return unreachable(error.to_string().into());
        }
        Err(error) => return lost(&error),
    };
    found.learn(paths, output.host());
    match relay(&host, size, input, output).await {
        Ok(ending) => ended(ending),
        Err(error) => lost(&error),
    }
}

/// Carry the streams of the command and of this process until it ends. A
/// command on a terminal found this one to have the size `began`.
async fn relay<S: rt::io::Duplex>(
    host: &str,
    began: Option<Size>,
    input: Input,
    mut output: Output<S>,
) -> std::io::Result<Ending> {
    if let (Some(began), Some(screen)) = (began, input.screen()) {
        return screen::relay(host, began, input, screen, output, terminal_signals).await;
    }
    let stopper = input.stopper();
    let (gave_up, mut giving_up) = mpsc::channel(1);
    drop(rt::spawn_named(
        "remote-exec-signals",
        signals(stopper.clone(), gave_up),
    ));
    drop(rt::spawn_named("remote-exec-input", send(input)));
    let writer = Writer::new();
    let read = async {
        let mut wanted = true;
        loop {
            let (to, bytes) = match output.next().await? {
                Event::Output(bytes) => (To::Output, bytes),
                Event::Error(bytes) => (To::Error, bytes),
                Event::Alive => continue,
                Event::Ended(ending) => {
                    writer.finish().await;
                    return Ok(ending);
                }
            };
            if wanted && !writer.write(to, bytes).await {
                // Nobody reads the output any more: a pipe's writer is ended
                // for that, and so is this.
                wanted = false;
                let _ = stopper.stop(Stop::Terminate).await;
            }
        }
    };
    switchy_async::select! {
        ending = read => ending,
        Some(()) = giving_up.recv() => Err(std::io::Error::other("the host did not confirm the end")),
    }
}

/// Send standard input, then its end.
async fn send(mut input: Input) {
    let mut chunks = stdio::input();
    while let Some(chunk) = chunks.recv().await {
        match chunk {
            Ok(chunk) => {
                if input.write(&chunk).await.is_err() {
                    return;
                }
            }
            // Half an input must not pass for all of it.
            Err(error) => {
                switchy_process::eprintln!("bmux: can't read the input: {error}");
                let _ = input.stopper().stop(Stop::Terminate).await;
                return;
            }
        }
    }
    let _ = input.end().await;
}

/// Pass on what asks this process to end. The second time the command is
/// killed, and if even that is not confirmed soon, it is given up.
async fn signals(stopper: Stopper, gave_up: mpsc::BoundedSender<()>) {
    pass_on(&stopper, |stop| stop, None, None).await;
    let _ = gave_up.send(()).await;
}

/// The same for a command on a terminal, for which this process is that
/// terminal: it closes, which ends a shell too. Nobody may be left to ask a
/// second time.
async fn terminal_signals(stopper: Stopper, gave_up: mpsc::BoundedSender<()>) {
    // As long as the host takes at most to end it, and a little for the way.
    let patience = command::host::GRACE * 3;
    let quit = unless_ignored(SignalKind::Quit);
    pass_on(&stopper, |_| Stop::Hangup, quit, Some(patience)).await;
    let _ = gave_up.send(()).await;
}

/// Returns once the end of the command is not to be waited for any longer:
/// that is `patience` after the first signal, or soon after the second.
async fn pass_on(
    stopper: &Stopper,
    stop_for: impl Fn(Stop) -> Stop,
    mut quit: Option<Signal>,
    patience: Option<Duration>,
) {
    let (mut interrupt, mut terminate, mut hangup) = (
        unless_ignored(SignalKind::Interrupt),
        Signal::new(SignalKind::Terminate).ok(),
        unless_ignored(SignalKind::Hangup),
    );
    let mut asked = false;
    loop {
        let waited = async {
            match patience.filter(|_| asked) {
                Some(patience) => rt::time::sleep(patience).await,
                None => std::future::pending().await,
            }
        };
        let stop = switchy_async::select! {
            () = next(&mut interrupt) => Stop::Interrupt,
            () = next(&mut terminate) => Stop::Terminate,
            () = next(&mut hangup) => Stop::Hangup,
            () = next(&mut quit) => Stop::Terminate,
            () = waited => return,
        };
        if !asked {
            asked = true;
            // Not waited for: the connection may be stuck, and the next signal counts.
            let (stopper, stop) = (stopper.clone(), stop_for(stop));
            drop(rt::spawn_named("remote-exec-stop", async move {
                let _ = stopper.stop(stop).await;
            }));
            continue;
        }
        let kill = stopper.stop(Stop::Kill);
        let _ = rt::time::timeout(command::host::GRACE, kill).await;
        rt::time::sleep(command::host::GRACE).await;
        return;
    }
}

/// Listen for `kind`, unless `nohup` or a script's `&` had it ignored: then it is
/// not meant for the command.
fn unless_ignored(kind: SignalKind) -> Option<Signal> {
    (!matches!(ignored(kind), Ok(true)))
        .then(|| Signal::new(kind).ok())
        .flatten()
}

pub(super) async fn next(signal: &mut Option<Signal>) {
    if let Some(signal) = signal
        && signal.recv().await.is_some()
    {
        return;
    }
    std::future::pending::<()>().await;
}

pub async fn result(context: &NativeCommandContext) -> Result<i32> {
    let args = &context.arguments;
    let names = positional(args, &["--key"]);
    let [host, id] = names.as_slice() else {
        bail!("usage: bmux remote result [--key KEY] HOST ID [--json]");
    };
    let key = option(args, "--key")
        .map(|key| host_key(&key))
        .transpose()?;
    ensure!(command::valid_id(id), "{id} can't be the id of a command");
    let paths = super::paths(context);
    let asked = async {
        let found: Found = reach::find(&paths, host, key.as_deref())
            .await
            .map_err(|error| error.message)?;
        let stream = found
            .open(&paths)
            .await
            .map_err(|error| format!("{host}: {}", error.message))?;
        told(host, client::outcome(stream, id).await)
    };
    let outcome = match asked.await {
        Ok(outcome) => outcome,
        Err(error) => {
            switchy_process::eprintln!("{}", no_answer(&error));
            return Ok(FAILED);
        }
    };
    if flag(args, "--json") {
        super::json_line(&outcome_json(host, id, outcome.as_ref()))?;
    } else {
        switchy_process::println!("{}", outcome_line(outcome.as_ref()));
    }
    Ok(i32::from(outcome.is_none()))
}

/// `error` may hold the host's words.
fn no_answer(error: &str) -> String {
    format!("bmux: {}", printable_line(error))
}

/// A host that can't tell answered: no connection was lost.
fn told(
    host: &str,
    answer: std::io::Result<std::result::Result<Option<Outcome>, Refused>>,
) -> std::result::Result<Option<Outcome>, String> {
    match answer {
        Ok(Ok(outcome)) => Ok(outcome),
        Ok(Err(refused)) => Err(format!("{host}: {refused}")),
        Err(error) => Err(format!("lost the connection to {host}: {error}")),
    }
}

fn known_json(outcome: &Outcome) -> Value {
    let mut result = outcome.ending.map_or_else(
        || json!({ "state": "running" }),
        |ending| ended(ending).result,
    );
    result["started_at"] = json!(outcome.started_at);
    result["ended_at"] = json!(outcome.ended_at);
    result["stopped"] = json!(outcome.stopped);
    result
}

fn outcome_json(host: &str, id: &str, outcome: Option<&Outcome>) -> Value {
    let mut result = outcome.map_or_else(|| json!({ "state": "none" }), known_json);
    result["host"] = json!(host);
    result["id"] = json!(id);
    result
}

fn outcome_line(outcome: Option<&Outcome>) -> String {
    use bmux_remote_transport::command::Stopped;
    let Some(outcome) = outcome else {
        return "no command ran there by that id, or it is long ago".to_owned();
    };
    let Some(ending) = outcome.ending else {
        return "still running".to_owned();
    };
    let ended = match ending {
        Ending::Exited { code } => format!("exited with {code}"),
        Ending::Signalled { signal } => format!("ended by signal {signal}"),
        Ending::Unknown => UNSEEN.to_owned(),
    };
    let why = match outcome.stopped {
        Some(Stopped::Asked) => ", after it was asked to end",
        Some(Stopped::ConnectionLost) => ", after the connection was lost",
        _ => "",
    };
    ended + why
}

/// The host's side of a host reached by a program.
pub async fn serve(context: &NativeCommandContext) -> Result<i32> {
    let writer = Writer::new();
    writer.write(To::Output, READY.to_vec()).await;
    let (near, far) = switchy_async::io::duplex(64 * 1024);
    let (mut answers, mut requests) = switchy_async::io::split(near);
    drop(rt::spawn_named("remote-serve-input", async move {
        let mut chunks = stdio::input();
        // An error is an end too: the command is ended as for a lost connection.
        while let Some(Ok(chunk)) = chunks.recv().await {
            if requests.write_all(&chunk).await.is_err() {
                return;
            }
        }
        let _ = requests.shutdown().await;
    }));
    let answering = async {
        let mut chunk = vec![0; 64 * 1024];
        while let Ok(read @ 1..) = answers.read(&mut chunk).await {
            if !writer.write(To::Output, chunk[..read].to_vec()).await {
                break;
            }
        }
        // Nobody listens any more.
        drop(answers);
        writer.finish().await;
    };
    let paths = super::paths(context);
    switchy_async::join!(reach::serve(&paths, far), answering);
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    const KEY: &str = "3b6a27bcceb6a42d62a3a8d02a6f0d73653215771de243a63ac048a18b59da29";

    fn parse(args: &[&str]) -> Result<Arguments> {
        let args: Vec<String> = args.iter().map(ToString::to_string).collect();
        arguments(&args, |name| (name == "TOKEN").then(|| "secret".to_owned()))
    }

    #[test]
    fn the_command_is_taken_as_it_is() {
        for args in [
            &["desk", "ls", "--id", "-la", "--", ""][..],
            &["desk", "--", "ls", "--id", "-la", "--", ""],
        ] {
            let parsed = parse(args).unwrap();
            assert_eq!(parsed.host, "desk");
            assert_eq!(parsed.run.command, ["ls", "--id", "-la", "--", ""]);
            assert!(command::valid_id(&parsed.run.id));
        }
        let parsed = parse(&["desk", "--", "--odd", "x"]).unwrap();
        assert_eq!(parsed.run.command, ["--odd", "x"]);
    }

    #[test]
    fn options_come_before_the_command() {
        let parsed = parse(&[
            "--dir=/a b",
            "--env",
            "A=1=2",
            "--env",
            "TOKEN",
            "desk",
            "--id",
            "one",
            "--terminal",
            "--key",
            KEY,
            "--result",
            "/r",
            "true",
        ])
        .unwrap();
        assert!(parsed.terminal);
        assert_eq!(parsed.key.as_deref(), Some(KEY));
        assert_eq!(parsed.host, "desk");
        assert_eq!(parsed.run.command, ["true"]);
        assert_eq!(parsed.run.directory.as_deref(), Some("/a b"));
        assert_eq!(parsed.run.id, "one");
        assert_eq!(parsed.result, Some("/r".into()));
        assert_eq!(
            parsed.run.environment,
            BTreeMap::from([
                ("A".to_owned(), "1=2".to_owned()),
                ("TOKEN".to_owned(), "secret".to_owned()),
            ])
        );
    }

    #[test]
    fn what_makes_no_sense_is_refused() {
        for args in [
            &[][..],
            &["desk"],
            &["desk", "--"],
            &["--", "desk", "ls"],
            &["--dir"],
            &["--nope", "desk", "ls"],
            &["--terminal=yes", "desk", "ls"],
            // What is no key must not pass for none.
            &["--key", "", "desk", "ls"],
            &["--key=desk", "desk", "ls"],
            &["desk", "-la"],
            &["--id", "a/b", "desk", "ls"],
            &["--env", "UNSET", "desk", "ls"],
        ] {
            assert!(parse(args).is_err(), "{args:?}");
        }
    }

    #[test]
    fn every_ending_has_a_code_and_a_state() {
        let exited = ended(Ending::Exited { code: 3 });
        assert_eq!(
            (exited.code, exited.result["state"].as_str()),
            (3, Some("exited"))
        );
        let signalled = ended(Ending::Signalled { signal: 15 });
        assert_eq!(
            (signalled.code, &signalled.result["signal"]),
            (143, &json!(15))
        );
        for (why, code, name) in [
            (Why::NoProgram, 127, "no-program"),
            (Why::NotStarted, 126, "not-started"),
            (Why::NotAllowed, 255, "not-allowed"),
            (Why::Unavailable, 255, "unavailable"),
        ] {
            let said = refused(&Refused {
                why,
                message: "no\u{1b}[31m".to_owned(),
            });
            assert_eq!((said.code, &said.result["why"]), (code, &json!(name)));
            // A host's words never reach the terminal as they are.
            assert!(!said.message.unwrap().contains('\u{1b}'));
        }
    }

    #[switchy_async::test]
    async fn a_host_that_can_not_tell_is_no_lost_connection() {
        let refused = Refused {
            why: Why::Unavailable,
            message: "no\u{1b}[2Jrecord\r".to_owned(),
        };
        let (near, far) = switchy_async::io::duplex(4096);
        let (answer, ()) = switchy_async::join!(
            client::outcome(near, "one"),
            command::host::unavailable(far, refused)
        );
        let error = told("desk", answer).unwrap_err();
        assert!(!error.contains("lost the connection"), "{error}");
        let line = no_answer(&error);
        assert!(line.starts_with("bmux: desk: no"), "{line}");
        assert!(!line.contains(char::is_control), "{line:?}");

        let gone = std::io::Error::from(std::io::ErrorKind::UnexpectedEof);
        let error = told("desk", Err(gone)).unwrap_err();
        assert!(error.contains("lost the connection to desk"), "{error}");
    }

    #[test]
    fn what_nobody_saw_end_may_still_run() {
        let unknown = Outcome {
            started_at: 1,
            ended_at: None,
            ending: Some(Ending::Unknown),
            stopped: None,
        };
        assert!(outcome_line(Some(&unknown)).contains("may still run"));
        let told = outcome_json("desk", "one", Some(&unknown));
        assert_eq!(told["state"], "unknown");
        assert!(told["message"].as_str().unwrap().contains("may still run"));
    }
}
