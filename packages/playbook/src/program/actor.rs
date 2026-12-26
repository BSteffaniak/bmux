//! The task that runs one program against its pane.
//!
//! What a playbook checks must not depend on how fast anything ran, so nothing
//! here waits for quiet. A step is over when two things came back: a marker
//! that the engine sent into the pane after its input (so the program has read
//! everything sent before), and the terminal's answer to a query the program
//! wrote after its output (so the pane shows everything written before). A
//! program on manual time reacts only once the marker is in, all at once, which
//! makes its bytes the same however its input was split on the way.

use std::collections::{BTreeMap, VecDeque};
use std::time::{Duration, Instant};

use bmux_error::{Result, bail};
use switchy_async::io::{AsyncReadExt as _, AsyncWriteExt as _};
use switchy_async::sync::{mpsc, oneshot};

use super::input::{Decoded, Decoder, Event, OUTPUT_QUERY};
use super::machine::Machine;
use super::model::End;
use super::step::ProgramSignal;
use super::wire::{FromPane, MAX_BYTES, ToPane};
use crate::rt::PrivateStream;

/// What a step does to a program.
#[derive(Debug)]
pub enum Change {
    Advance(u64),
    Data(BTreeMap<String, String>),
    Signal(ProgramSignal),
    Slow { ms: u64, bytes: usize },
    Crash,
    Exit(i32),
}

enum Command {
    Change(Change, Reply),
    /// Finish everything up to the marker of this number.
    Settle(u64, Reply),
}

type Reply = oneshot::Sender<Result<bool>>;

/// A running program. Dropping it closes the pane process's socket.
pub struct Program {
    commands: mpsc::UnboundedSender<Command>,
    task: crate::rt::JoinHandle<()>,
}

impl Drop for Program {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Program {
    /// Run `machine` in the pane at the other end of `stream`, whose greeting
    /// was read already. It shows nothing before it settles for the first time.
    pub fn run(stream: PrivateStream, machine: Machine, real_time: Option<u64>) -> Self {
        let (commands, receiver) = mpsc::unbounded_channel();
        let actor = Actor {
            pane: Pane {
                stream,
                buffer: Vec::new(),
                decoder: Decoder::default(),
                pending: VecDeque::new(),
                marker: 0,
                answers: 0,
                gone: false,
                failure: None,
            },
            machine,
            real_time: real_time.map(|clock| (clock, Instant::now())),
            started: false,
        };
        let task = crate::rt::spawn(actor.run(receiver));
        Self { commands, task }
    }

    /// Apply `change`; false when the program is gone.
    pub async fn change(&self, change: Change) -> Result<bool> {
        self.ask(|reply| Command::Change(change, reply)).await
    }

    /// Wait until the program did all that the input before marker `number`
    /// makes it do and its pane shows it; false when the program is gone.
    pub async fn settle(&self, number: u64) -> Result<bool> {
        self.ask(|reply| Command::Settle(number, reply)).await
    }

    async fn ask(&self, command: impl FnOnce(Reply) -> Command) -> Result<bool> {
        let (reply, answer) = oneshot::channel();
        if self.commands.send(command(reply)).is_err() {
            bail!("the program's task ended");
        }
        match answer.await {
            Ok(result) => result,
            Err(_) => bail!("the program's task ended"),
        }
    }
}

enum Input {
    Event(Event),
    Size(u16, u16),
    Signal(i32),
}

/// The pane process's socket, and what came from it.
struct Pane {
    stream: PrivateStream,
    buffer: Vec<u8>,
    decoder: Decoder,
    pending: VecDeque<Input>,
    /// The last marker that came in.
    marker: u64,
    /// How many output queries the terminal answered.
    answers: u64,
    gone: bool,
    /// Why the pane process ended, if it could not go on.
    failure: Option<String>,
}

impl Pane {
    /// Take in the next message. Dropping the future loses nothing.
    async fn receive(&mut self) -> Result<()> {
        loop {
            if let Some(message) = FromPane::take(&mut self.buffer)? {
                self.take_in(message);
                return Ok(());
            }
            let mut bytes = [0; 4096];
            match self.stream.read(&mut bytes).await {
                Ok(0) => {}
                Ok(read) => {
                    self.buffer.extend_from_slice(&bytes[..read]);
                    continue;
                }
                Err(error) if is_gone(&error) => {}
                Err(error) => return Err(error.into()),
            }
            self.gone = true;
            return Ok(());
        }
    }

    fn take_in(&mut self, message: FromPane) {
        match message {
            // Only a size, should it come again.
            FromPane::Hello { cols, rows } | FromPane::Size { cols, rows } => {
                self.pending.push_back(Input::Size(cols, rows));
            }
            FromPane::Signal(signal) => self.pending.push_back(Input::Signal(signal)),
            FromPane::Failed(reason) => self.failure = Some(reason),
            FromPane::Input(bytes) => {
                self.decoder.push(&bytes);
                self.decode(false);
            }
        }
    }

    /// Decode what came in; with `whole` a key ends at its end.
    fn decode(&mut self, whole: bool) {
        for decoded in self.decoder.take(whole) {
            match decoded {
                Decoded::Event(event) => self.pending.push_back(Input::Event(event)),
                Decoded::Marker(number) => self.marker = self.marker.max(number),
                Decoded::OutputTaken => self.answers += 1,
            }
        }
    }

    async fn send(&mut self, message: ToPane) -> Result<()> {
        if self.gone {
            return Ok(());
        }
        let sent = async {
            self.stream.write_all(&message.encode()).await?;
            self.stream.flush().await
        };
        match sent.await {
            // What it said last can still be read.
            Err(error) if is_gone(&error) => self.wait_until_gone().await,
            sent => Ok(sent?),
        }
    }

    /// Return once the terminal took everything written so far.
    async fn fence_output(&mut self) -> Result<()> {
        let answers = self.answers;
        self.send(ToPane::Write(OUTPUT_QUERY.to_vec())).await?;
        while !self.gone && self.answers == answers {
            self.receive().await?;
        }
        Ok(())
    }

    async fn wait_until_gone(&mut self) -> Result<()> {
        while !self.gone {
            self.receive().await?;
        }
        Ok(())
    }
}

fn is_gone(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::BrokenPipe
            | std::io::ErrorKind::ConnectionReset
            | std::io::ErrorKind::ConnectionAborted
            | std::io::ErrorKind::NotConnected
            | std::io::ErrorKind::UnexpectedEof
    )
}

struct Actor {
    pane: Pane,
    machine: Machine,
    /// The clock at the start and when that was, for a program on real time.
    real_time: Option<(u64, Instant)>,
    started: bool,
}

/// What wakes the task up.
enum Wake {
    Command(Option<Command>),
    Pane(Result<()>),
    Time,
}

impl Actor {
    async fn run(mut self, mut commands: mpsc::UnboundedReceiver<Command>) {
        loop {
            let due = self.until_due();
            let wake = switchy_async::select! {
                command = commands.recv() => Wake::Command(command),
                received = self.pane.receive(), if !self.pane.gone => Wake::Pane(received),
                () = sleep_for(due) => Wake::Time,
            };
            let result = match wake {
                Wake::Command(None) => return,
                Wake::Command(Some(Command::Change(change, reply))) => {
                    let result = self.change(change).await;
                    let _ = reply.send(self.outcome(result));
                    continue;
                }
                Wake::Command(Some(Command::Settle(number, reply))) => {
                    let result = self.settle(number).await;
                    let _ = reply.send(self.outcome(result));
                    continue;
                }
                Wake::Pane(Err(error)) => Err(error),
                // On manual time input waits for its marker.
                Wake::Pane(Ok(())) | Wake::Time => self.live().await,
            };
            if let Err(error) = result {
                // The next step finds the program gone.
                switchy_log::warn!(%error, "a playbook program lost its pane");
                self.pane.gone = true;
            }
        }
    }

    /// How long a program on real time has nothing to do; none when it waits
    /// for input only.
    fn until_due(&self) -> Option<Duration> {
        let due = self.machine.next_due()?;
        let now = self.clock().filter(|_| self.started && !self.pane.gone)?;
        Some(Duration::from_millis(due.saturating_sub(now)))
    }

    fn clock(&self) -> Option<u64> {
        let (clock, started) = self.real_time?;
        let passed = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        Some(clock.saturating_add(passed))
    }

    /// Between steps only a program on real time does anything.
    async fn live(&mut self) -> Result<()> {
        if self.started && self.real_time.is_some() {
            self.pane.decode(true);
            self.react().await?;
            self.write().await?;
        }
        Ok(())
    }

    /// What a step is told: whether the program is still there.
    fn outcome(&mut self, result: Result<()>) -> Result<bool> {
        if let Some(reason) = self.pane.failure.take() {
            bail!("the program's pane process failed: {reason}");
        }
        result.map(|()| !self.pane.gone)
    }

    /// Let the program's time pass. Its output goes out on the way and others
    /// get their turn, so that no step is too large and a deadline still ends
    /// it.
    async fn advance_to(&mut self, now: u64) -> Result<()> {
        while !self.machine.advance_part(now) {
            self.send_output().await?;
            if self.pane.gone {
                break;
            }
            switchy_async::task::yield_now().await;
        }
        Ok(())
    }

    async fn send_output(&mut self) -> Result<()> {
        for bytes in self.machine.take_output().chunks(MAX_BYTES) {
            self.pane.send(ToPane::Write(bytes.to_vec())).await?;
        }
        Ok(())
    }

    async fn react(&mut self) -> Result<()> {
        if let Some(now) = self.clock() {
            self.advance_to(now).await?;
        }
        while let Some(input) = self.pane.pending.pop_front() {
            match input {
                Input::Event(event) => self.machine.input(event),
                Input::Size(cols, rows) => self.machine.resize(cols, rows),
                Input::Signal(number) => {
                    if let Some(signal) = signal_of(number) {
                        self.machine.signal(signal);
                    }
                }
            }
        }
        Ok(())
    }

    /// Write what is due, and see a program that ended to its end.
    async fn write(&mut self) -> Result<()> {
        self.send_output().await?;
        let Some(end) = self.machine.end().filter(|_| !self.pane.gone) else {
            return Ok(());
        };
        // What the pane shows of the end comes after all of the program's own.
        self.pane.fence_output().await?;
        self.pane
            .send(match end {
                End::Exit(code) => ToPane::Exit(code),
                End::Signal(signal) => ToPane::EndBy(number_of(signal)),
            })
            .await?;
        self.pane.wait_until_gone().await
    }

    async fn change(&mut self, change: Change) -> Result<()> {
        if self.pane.gone {
            bail!("the program has ended");
        }
        match change {
            Change::Advance(ms) => {
                if self.real_time.is_some() {
                    bail!(
                        "the program runs on real time; start it without time=real to advance it"
                    );
                }
                let until = self.machine.now().saturating_add(ms);
                self.advance_to(until).await?;
            }
            Change::Data(values) => {
                self.react().await?;
                self.machine.set_data(values);
            }
            Change::Slow { ms, bytes } => {
                self.react().await?;
                self.machine.set_slow(ms, bytes);
            }
            Change::Exit(code) => self.machine.exit(code),
            Change::Crash => {
                self.pane.send(ToPane::Crash).await?;
                return self.pane.wait_until_gone().await;
            }
            Change::Signal(signal) => {
                let number = number_of(signal);
                self.pane.send(ToPane::Raise(number)).await?;
                let arrived = |input: &Input| matches!(input, Input::Signal(n) if *n == number);
                while !self.pane.gone && !self.pane.pending.iter().any(arrived) {
                    self.pane.receive().await?;
                }
                if self.pane.gone {
                    return Ok(());
                }
                self.react().await?;
            }
        }
        self.write().await
    }

    async fn settle(&mut self, number: u64) -> Result<()> {
        while !self.pane.gone && self.pane.marker < number {
            self.pane.receive().await?;
            if self.started && self.real_time.is_some() {
                self.react().await?;
                self.write().await?;
            }
        }
        if self.pane.gone {
            return Ok(());
        }
        if !self.started {
            // Its size is final now, so the program's first screen is the one
            // it keeps. Input to the pane's previous program is not its own.
            self.pane
                .pending
                .retain(|input| matches!(input, Input::Size(..)));
            if let Some((_, since)) = &mut self.real_time {
                *since = Instant::now();
            }
            self.started = true;
            self.react().await?;
            self.machine.start();
        }
        self.react().await?;
        self.write().await?;
        self.pane.fence_output().await
    }
}

async fn sleep_for(duration: Option<Duration>) {
    match duration {
        Some(duration) => crate::rt::sleep(duration).await,
        None => std::future::pending().await,
    }
}

#[cfg(unix)]
const fn number_of(signal: ProgramSignal) -> i32 {
    match signal {
        ProgramSignal::Hup => libc::SIGHUP,
        ProgramSignal::Int => libc::SIGINT,
        ProgramSignal::Quit => libc::SIGQUIT,
        ProgramSignal::Kill => libc::SIGKILL,
        ProgramSignal::Usr1 => libc::SIGUSR1,
        ProgramSignal::Usr2 => libc::SIGUSR2,
        ProgramSignal::Term => libc::SIGTERM,
        ProgramSignal::Segv => libc::SIGSEGV,
    }
}

/// Programs do not start on other systems.
#[cfg(not(unix))]
const fn number_of(_signal: ProgramSignal) -> i32 {
    0
}

fn signal_of(number: i32) -> Option<ProgramSignal> {
    ProgramSignal::ALL
        .into_iter()
        .find(|signal| number_of(*signal) == number)
}

/// How the pane runtime calls a signal: as the system describes it.
#[cfg(unix)]
pub fn signal_description(signal: ProgramSignal) -> String {
    // SAFETY: strsignal takes any number and returns a terminated string or
    // null; for the signals here it is a constant one, or this thread's own.
    let text = unsafe { libc::strsignal(number_of(signal)) };
    if text.is_null() {
        return signal.name().to_owned();
    }
    // SAFETY: as above, and copied at once.
    unsafe { std::ffi::CStr::from_ptr(text) }
        .to_string_lossy()
        .into_owned()
}

#[cfg(not(unix))]
pub fn signal_description(signal: ProgramSignal) -> String {
    signal.name().to_owned()
}

#[cfg(all(test, unix))]
mod tests {
    use super::super::{builtin, step::DEFAULT_CLOCK_MS};
    use super::*;

    /// A program whose pane process is played by the test.
    fn start() -> (Program, switchy_async::io::DuplexStream) {
        let (engine, pane) = switchy_async::io::duplex(MAX_BYTES);
        let model = builtin::model("log").unwrap();
        let mut machine = Machine::new(model, DEFAULT_CLOCK_MS, 0, BTreeMap::new());
        machine.resize(80, 24);
        machine.start();
        (Program::run(Box::new(engine), machine, None), pane)
    }

    #[switchy_async::test]
    async fn a_step_says_why_its_pane_process_failed() {
        let (program, mut pane) = start();
        let failed = FromPane::Failed("malformed".to_owned()).encode();
        pane.write_all(&failed).await.unwrap();
        drop(pane);
        let error = program.settle(1).await.unwrap_err().to_string();
        assert!(error.contains("malformed"), "{error}");
        // Told once; from then on the program is only gone.
        assert!(!program.settle(2).await.unwrap());
    }

    #[switchy_async::test]
    async fn a_large_advance_arrives_whole_in_messages_of_bounded_size() {
        let (program, mut pane) = start();
        let advance = program.change(Change::Advance(2_000_000));
        let read = async {
            let (mut buffer, mut output) = (Vec::new(), Vec::new());
            let mut bytes = vec![0; 4096];
            // One line every 100 ms.
            while output.iter().filter(|byte| **byte == b'\n').count() < 20_000 {
                let read = pane.read(&mut bytes).await.unwrap();
                buffer.extend_from_slice(&bytes[..read]);
                while let Some(message) = ToPane::take(&mut buffer).unwrap() {
                    let ToPane::Write(written) = message else {
                        panic!("{message:?}");
                    };
                    assert!(written.len() <= MAX_BYTES);
                    output.extend(written);
                }
            }
        };
        let (advanced, ()) = switchy_async::join!(advance, read);
        assert!(advanced.unwrap());
    }
}
