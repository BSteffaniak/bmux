//! The asking side: one request on a stream a host serves (see [`super`]).
use super::halves::{Reading, Writing, split};
use super::wire::{Frame, FrameReader, Kind, MAX_DATA, write_frame};
use super::{
    About, Answer, Ask, Ending, INPUT_WINDOW, OUTPUT_WINDOW, Outcome, Refused, Run, Size, Stop,
    Terminal,
};
use bmux_plugin_runtime::rt;
use bmux_plugin_runtime::rt::io::Duplex;
use std::io;
use switchy_async::io::AsyncWriteExt as _;
use switchy_async::sync::{Semaphore, mpsc};
use switchy_thread::sync::Arc;

type Frames<S> = FrameReader<Reading<S>>;

fn unexpected() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "the host answered something else",
    )
}

async fn ask<S: Duplex>(stream: S, ask: &Ask) -> io::Result<(Answer, Frames<S>, Writing<S>)> {
    let frame = Frame::json(Kind::Ask, ask)?;
    let (read, mut write) = split(stream);
    let mut read = FrameReader::new(read);
    write_frame(&mut write, &frame).await?;
    let answer = read.read().await?;
    if answer.kind != Kind::Answer {
        return Err(unexpected());
    }
    Ok((answer.parse()?, read, write))
}

/// What the host says of itself.
///
/// # Errors
///
/// * The stream's, or [`io::ErrorKind::InvalidData`] for an unreadable answer
pub async fn about(stream: impl Duplex) -> io::Result<About> {
    match ask(stream, &Ask::About).await?.0 {
        Answer::About(about) => Ok(about),
        _ => Err(unexpected()),
    }
}

/// What became of the command this device ran as `id`; `None` when the host
/// ran none, or forgot it. The inner error is the host's: it can't tell.
///
/// # Errors
///
/// * As [`about`]
pub async fn outcome(
    stream: impl Duplex,
    id: &str,
) -> io::Result<Result<Option<Outcome>, Refused>> {
    match ask(stream, &Ask::Outcome { id: id.to_owned() }).await?.0 {
        Answer::Outcome { outcome } => Ok(Ok(outcome)),
        Answer::Refused(refused) => Ok(Err(refused)),
        _ => Err(unexpected()),
    }
}

/// Run a command. The inner error is the host's: the command was not started.
///
/// Dropping both halves abandons it: the host ends it.
///
/// # Errors
///
/// * [`io::ErrorKind::InvalidInput`] when the command is too long to ask for
/// * As [`about`]: whether the command started is unknown then ([`outcome`])
pub async fn run<S: Duplex>(
    stream: S,
    run: Run,
) -> io::Result<Result<(Input, Output<S>), Refused>> {
    start(stream, &Ask::Run(run)).await
}

/// Run a command on a terminal of its own there: what it writes comes as
/// [`Event::Output`], and [`Input::screen`] must say what of it was shown.
///
/// A host that knows no terminals refuses with [`Why::Invalid`](super::Why):
/// [`About::terminal`] tells it from other reasons.
///
/// # Errors
///
/// * As [`run`]
pub async fn run_on_terminal<S: Duplex>(
    stream: S,
    run: Run,
    terminal: Terminal,
) -> io::Result<Result<(Input, Output<S>), Refused>> {
    start(stream, &Ask::Terminal { run, terminal }).await
}

async fn start<S: Duplex>(
    stream: S,
    command: &Ask,
) -> io::Result<Result<(Input, Output<S>), Refused>> {
    let (answer, read, mut write) = ask(stream, command).await?;
    let about = match answer {
        Answer::Started(about) => about,
        Answer::Refused(refused) => return Ok(Err(refused)),
        _ => return Err(unexpected()),
    };
    let (frames, mut queued) = mpsc::channel::<Frame>(2);
    drop(rt::spawn_named("remote-command-input", async move {
        while let Some(frame) = queued.recv().await {
            // The reading half says that the stream ended.
            if write_frame(&mut write, &frame).await.is_err() {
                return;
            }
        }
        let _ = write.shutdown().await;
    }));
    let credit = Arc::new(Semaphore::new(INPUT_WINDOW));
    let room =
        matches!(command, Ask::Terminal { .. }).then(|| Arc::new(Semaphore::new(OUTPUT_WINDOW)));
    Ok(Ok((
        Input {
            stopper: Stopper(frames.clone()),
            room: room.clone(),
            credit: Arc::clone(&credit),
        },
        Output {
            read,
            about,
            credit,
            room,
            _frames: frames,
        },
    )))
}

fn gone() -> io::Error {
    io::ErrorKind::BrokenPipe.into()
}

/// A running command's input. Dropping it does not end the input: [`Self::end`]
/// does.
pub struct Input {
    stopper: Stopper,
    credit: Arc<Semaphore>,
    room: Option<Arc<Semaphore>>,
}

impl Input {
    /// Send `bytes`, as fast as the command takes them. The [`Output`] must be
    /// read meanwhile.
    ///
    /// # Errors
    ///
    /// * [`io::ErrorKind::BrokenPipe`] when the command or the stream ended
    pub async fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        for chunk in bytes.chunks(MAX_DATA) {
            let length = u32::try_from(chunk.len()).map_err(io::Error::other)?;
            let credit = self.credit.acquire_many(length).await.map_err(|_| gone())?;
            self.stopper
                .send(Frame::new(Kind::Input, chunk.to_vec()))
                .await?;
            credit.forget();
        }
        Ok(())
    }

    /// The input ends here.
    ///
    /// # Errors
    ///
    /// * As [`Self::write`]
    pub async fn end(self) -> io::Result<()> {
        self.stopper
            .send(Frame::new(Kind::InputEnd, Vec::new()))
            .await
    }

    /// Ends the command, also while [`Self::write`] waits.
    #[must_use]
    pub fn stopper(&self) -> Stopper {
        self.stopper.clone()
    }

    /// The terminal the command runs on; `None` when it has none.
    #[must_use]
    pub fn screen(&self) -> Option<Screen> {
        Some(Screen {
            stopper: self.stopper(),
            room: self.room.clone()?,
        })
    }
}

/// The terminal a command runs on, as this end sees it.
#[derive(Clone)]
pub struct Screen {
    stopper: Stopper,
    /// Output the host may still send.
    room: Arc<Semaphore>,
}

impl Screen {
    /// This end has another size now.
    ///
    /// # Errors
    ///
    /// * As [`Input::write`]
    pub async fn resize(&self, size: Size) -> io::Result<()> {
        self.stopper.send(Frame::resize(size)).await
    }

    /// `bytes` more of the output were shown: the host may send as many again.
    ///
    /// # Errors
    ///
    /// * As [`Input::write`]
    pub async fn shown(&self, bytes: usize) -> io::Result<()> {
        self.room.add_permits(bytes);
        self.stopper.send(Frame::credit(bytes)).await
    }

    /// Ask whether the host is still there: it answers [`Event::Alive`].
    ///
    /// # Errors
    ///
    /// * As [`Input::write`]
    pub async fn ping(&self) -> io::Result<()> {
        self.stopper.send(Frame::new(Kind::Ping, Vec::new())).await
    }
}

/// Asks that a running command ends.
#[derive(Clone)]
pub struct Stopper(mpsc::BoundedSender<Frame>);

impl Stopper {
    async fn send(&self, frame: Frame) -> io::Result<()> {
        self.0.send(frame).await.map_err(|_| gone())
    }

    /// Signal the command and all it started; what is left of them after
    /// [`GRACE`](super::host::GRACE) is killed. [`Output`] still tells how it ended.
    ///
    /// # Errors
    ///
    /// * [`io::ErrorKind::BrokenPipe`] when the stream ended
    pub async fn stop(&self, stop: Stop) -> io::Result<()> {
        self.send(Frame::json(Kind::Stop, &stop)?).await
    }
}

/// What a running command does.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    /// It wrote to its output.
    Output(Vec<u8>),
    /// It wrote to its error output.
    Error(Vec<u8>),
    /// The host is there ([`Screen::ping`]).
    Alive,
    /// It ended; nothing follows.
    Ended(Ending),
}

/// What a running command writes, and how it ends.
pub struct Output<S> {
    read: Frames<S>,
    about: About,
    credit: Arc<Semaphore>,
    room: Option<Arc<Semaphore>>,
    /// The stream stays open for as long as this is read.
    _frames: mpsc::BoundedSender<Frame>,
}

impl<S: Duplex> Output<S> {
    /// The host the command runs on.
    #[must_use]
    pub const fn host(&self) -> &About {
        &self.about
    }

    /// The next event. Nothing is lost when the wait is given up.
    ///
    /// # Errors
    ///
    /// * The connection was lost: how the command ends is not known here, the
    ///   host will know ([`outcome`])
    pub async fn next(&mut self) -> io::Result<Event> {
        loop {
            let frame = self.read.read().await?;
            return match frame.kind {
                Kind::Credit => {
                    // More than a host can owe is not believed.
                    let room = INPUT_WINDOW.saturating_sub(self.credit.available_permits());
                    self.credit.add_permits(frame.credited()?.min(room));
                    continue;
                }
                Kind::Output => {
                    self.take(frame.payload.len())?;
                    Ok(Event::Output(frame.payload))
                }
                Kind::Pong => Ok(Event::Alive),
                Kind::Error => {
                    self.take(frame.payload.len())?;
                    Ok(Event::Error(frame.payload))
                }
                Kind::End => {
                    self.credit.close();
                    Ok(Event::Ended(frame.parse()?))
                }
                _ => Err(unexpected()),
            };
        }
    }
}

impl<S> Output<S> {
    /// A host that sends more than there is room for would fill the memory.
    fn take(&self, bytes: usize) -> io::Result<()> {
        let Some(room) = &self.room else {
            return Ok(());
        };
        let bytes = u32::try_from(bytes).map_err(|_| unexpected())?;
        room.try_acquire_many(bytes)
            .map_err(|_| unexpected())?
            .forget();
        Ok(())
    }
}

impl<S> Drop for Output<S> {
    /// Whoever waits to send input is told.
    fn drop(&mut self) {
        self.credit.close();
    }
}
