//! The worker of a process plugin that speaks protocol 2
//! (`process_protocol = 2`): both sides ask and answer, several at a time.
//!
//! It is started, activated, replaced and stopped as the worker of protocol 1
//! is ([`super::process_worker`]). What differs:
//!
//! - Every frame says which invocation or call it belongs to, so an
//!   invocation does not wait for the ones before it. One that waits for the
//!   host does not keep the plugin from serving another, such as the one its
//!   own call led to.
//! - The plugin calls the host with the rights of the invocation it does it
//!   for ([`ProcessHost`]), or with its own while it is active. A call ends
//!   with its invocation.
//! - Nothing is served before the plugin's activation succeeded: other
//!   invocations wait for that. A call of the plugin to itself would wait for
//!   ever then, and is refused.
//! - Time in which an invocation waits for the host, queues for its turn in the
//!   plugin or waits for something else there does not count as its own.
//! - Whoever waits for an invocation may stop waiting. The plugin is told, and
//!   its answer is dropped. It must still answer in time: until then the
//!   invocation counts as open.
//! - Frames, open calls and undelivered events are bounded. A plugin that
//!   breaks a bound it could keep is replaced. From one that does not read
//!   what it asked for nothing more is taken until it does.
use super::process_worker::{
    Backoff, CHECK_INTERVAL, LAST_OUTPUT_WAIT, Limits, Program, Purpose, StderrTail, Wake,
    invocation_id, kept_activation, lock, refused,
};
use super::{ProcessPublisher, ProcessRuntimeMetrics, summarize_stderr, summarize_stderr_suffix};
use crate::{OperationSignal, PluginDeclaration};
use bmux_plugin_sdk::abi::MAX_BUFFER_BYTES;
use bmux_plugin_sdk::{
    BoundHostServicePort, CORE_INVOCATION_CAPABILITY, CapabilityAccessDeniedHint,
    HostServiceOwnedRequest, PROCESS_RUNTIME_MAGIC_V2, PROCESS_RUNTIME_MAX_FRAME_BYTES,
    PROCESS_RUNTIME_MAX_OPEN_CALLS, PROCESS_RUNTIME_STREAM_WINDOW,
    PROCESS_RUNTIME_TRANSPORT_STDIO_V2, PluginError, PluginInvocationId, ProcessHostCall,
    ProcessHostFrame, ProcessInvocationRequest, ProcessInvocationResponse, ProcessPluginFrame,
    ProcessTurn, Result, ServiceCancellation, ServiceError, ServiceEvent, ServiceEventSink,
    ServiceEventSinkHandle, ServiceResponse, ServiceStreamContext, decode_process_plugin_frame,
    encode_process_host_frame,
};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufReader, ErrorKind, Read as _, Write as _};
use std::num::NonZeroUsize;
// simulation-safe: plugins that are programs of their own, which a run never loads
use std::process::{Child, ChildStdin, ChildStdout};
use std::task::{Context, Poll, Waker};
use std::time::Duration;
use switchy_async::task::JoinHandle;
use switchy_log::{debug, info, warn};
use switchy_thread::sync::{
    Arc, Condvar, Mutex, PoisonError, Weak,
    atomic::{AtomicBool, Ordering},
    mpsc,
};
use switchy_thread::thread;
use switchy_time::Instant;

/// Where a process plugin's calls to its host go, and with whose rights.
#[derive(Debug, Clone)]
pub struct ProcessHost {
    pub port: BoundHostServicePort,
    /// Where the calls run.
    pub runtime: switchy_async::runtime::Handle,
}

/// What a process plugin's invocation has besides its request. Protocol 1 has
/// no use for any of it.
#[derive(Debug, Clone, Default)]
pub struct ProcessInvocation {
    /// Where the plugin's calls go while it serves this. Without one they go
    /// where its own go, once it is active.
    pub host: Option<ProcessHost>,
    /// Ends the wait for the answer.
    pub cancellation: Option<ServiceCancellation>,
    /// Takes the events of a streaming operation.
    pub events: Option<ServiceEventSinkHandle>,
}

/// What a worker is started and held to, from its plugin's manifest.
#[derive(Debug, Clone)]
pub(super) struct Declared {
    /// Every capability the plugin may name in a call.
    pub capabilities: BTreeSet<String>,
    /// How many invocations may run at a time, not counting those that wait
    /// for the host or stream.
    pub running: usize,
}

impl Declared {
    pub fn by(declaration: &PluginDeclaration) -> Self {
        Self {
            capabilities: declaration
                .required_capabilities
                .iter()
                .chain(&declaration.optional_capabilities)
                .chain(&declaration.provided_capabilities)
                .map(ToString::to_string)
                .collect(),
            running: declaration
                .concurrency
                .permit_limit()
                .map_or(usize::MAX, NonZeroUsize::get),
        }
    }
}

/// A plugin's worker, whichever process currently is it.
#[derive(Debug)]
pub(super) struct DuplexWorker(Arc<Shared>);

#[derive(Debug)]
struct Shared {
    program: Program,
    declared: Arc<Declared>,
    limits: Limits,
    publisher: Arc<ProcessPublisher>,
    metrics: Arc<ProcessRuntimeMetrics>,
    /// Never held while anything is waited for.
    state: Mutex<State>,
    wake: Arc<Wake>,
}

#[derive(Debug, Default)]
struct State {
    process: Option<Arc<Process>>,
    /// The request that activated the plugin, and the host of its own calls,
    /// while it is active: what every later process is sent first.
    activation: Option<(ProcessInvocationRequest, ProcessInvocation)>,
    /// Whether an activation is under way that may yet fail. Nothing else
    /// starts a process then.
    activating: bool,
    /// Whether a supervisor thread runs.
    supervised: bool,
    /// Whether the plugin stops or stopped.
    stopping: bool,
    backoff: Backoff,
}

impl DuplexWorker {
    pub fn new(
        program: Program,
        declared: Declared,
        limits: Limits,
        publisher: Arc<ProcessPublisher>,
        metrics: Arc<ProcessRuntimeMetrics>,
    ) -> Self {
        Self(Arc::new(Shared {
            program,
            declared: Arc::new(declared),
            limits,
            publisher,
            metrics,
            state: Mutex::default(),
            wake: Arc::default(),
        }))
    }

    /// Send `request` and wait for its answer. There is none for a plugin
    /// whose process is gone when it is deactivated, or had to be killed for
    /// that.
    pub fn invoke(
        &self,
        request: &ProcessInvocationRequest,
        with: &ProcessInvocation,
    ) -> Result<Option<ProcessInvocationResponse>> {
        match Purpose::of(request) {
            Purpose::Deactivate => self.0.deactivate(request, with),
            Purpose::Activate => {
                {
                    let mut state = lock(&self.0.state);
                    state.stopping = false;
                    state.activation = None;
                    state.activating = true;
                }
                let response = self.0.serve(request, with);
                if response
                    .as_ref()
                    .is_ok_and(|response| refused(response).is_none())
                {
                    self.supervise(request, with);
                } else {
                    let process = {
                        let mut state = lock(&self.0.state);
                        state.activating = false;
                        state.process.take()
                    };
                    if let Some(process) = process {
                        process.stop("the plugin did not activate");
                    }
                }
                response.map(Some)
            }
            Purpose::Serve => self.0.serve(request, with).map(Some),
        }
    }

    /// Keep the plugin's worker running from now on, until it is deactivated
    /// or gone.
    fn supervise(&self, request: &ProcessInvocationRequest, with: &ProcessInvocation) {
        let mut state = lock(&self.0.state);
        // Later activations are nobody's to cancel, and stream nothing.
        let own = ProcessInvocation {
            host: with.host.clone(),
            ..ProcessInvocation::default()
        };
        state.activation = Some((kept_activation(request), own));
        state.activating = false;
        if std::mem::replace(&mut state.supervised, true) {
            return;
        }
        drop(state);
        let shared = Arc::downgrade(&self.0);
        let wake = Arc::clone(&self.0.wake);
        thread::spawn(move || {
            while let Some(wait) = shared.upgrade().and_then(|shared| shared.tend()) {
                wake.wait(wait);
            }
        });
    }
}

impl Drop for Shared {
    fn drop(&mut self) {
        self.wake.signal();
    }
}

impl Shared {
    fn serve(
        &self,
        request: &ProcessInvocationRequest,
        with: &ProcessInvocation,
    ) -> Result<ProcessInvocationResponse> {
        let mut retried = false;
        loop {
            let process = self.running(Purpose::of(request))?;
            let answer = process
                .begin(request, with, &self.limits, self.declared.running)
                .and_then(|exchange| exchange.wait(&process, &self.limits));
            let failure = match answer {
                Ok(response) => {
                    if Purpose::of(request) == Purpose::Serve {
                        process.served.store(true, Ordering::Relaxed);
                    }
                    return Ok(response);
                }
                Err(failure) => failure,
            };
            let undelivered = matches!(failure, Failure::Undelivered(_));
            let error = self.fail(&process, &failure);
            if !undelivered || retried {
                return Err(error);
            }
            // It waited for an activation that failed, and that nothing repeats.
            if Purpose::of(request) == Purpose::Serve
                && lock(&process.link.open).activating
                && lock(&self.state).activation.is_none()
            {
                return Err(protocol(&Failure::Inactive));
            }
            // Nothing came of it, so it may be sent again.
            retried = true;
            self.metrics
                .persistent_retries
                .fetch_add(1, Ordering::Relaxed);
            warn!(
                plugin_id = self.program.plugin_id,
                %error,
                "process plugin did not get a request; its worker is replaced"
            );
        }
    }

    /// The running process, started when there is none. An active plugin's
    /// activation is the first thing a new one is asked.
    fn running(&self, purpose: Purpose) -> Result<Arc<Process>> {
        let mut state = lock(&self.state);
        if purpose == Purpose::Serve && state.stopping {
            return Err(protocol(&Failure::Stopping));
        }
        let activates = purpose == Purpose::Activate;
        if let Some(process) = &state.process {
            if process.runs() {
                if activates {
                    lock(&process.link.open).activating = true;
                }
                return Ok(Arc::clone(process));
            }
            let process = Arc::clone(process);
            drop(state);
            let _ = self.fail(&process, &Failure::Exited);
            state = lock(&self.state);
            if let Some(process) = &state.process {
                // Another invocation was faster.
                if activates {
                    lock(&process.link.open).activating = true;
                }
                return Ok(Arc::clone(process));
            }
        }
        if state.activating && !activates {
            return Err(protocol(&Failure::Inactive));
        }
        state.backoff.check()?;
        let process = Process::start(
            &self.program,
            &self.declared,
            Arc::clone(&self.publisher),
            Arc::clone(&self.wake),
        )
        .inspect_err(|_| state.backoff.failed(false, &self.limits))?;
        let process = Arc::new(process);
        // Before anybody else can reach the process.
        lock(&process.link.open).activating = activates || state.activation.is_some();
        let activation = state.activation.as_mut().map(|(request, with)| {
            if let ProcessInvocationRequest::Lifecycle { invocation_id, .. } = request {
                *invocation_id = PluginInvocationId::new();
            }
            process.begin(request, with, &self.limits, usize::MAX)
        });
        state.process = Some(Arc::clone(&process));
        drop(state);
        let Some(activation) = activation else {
            return Ok(process);
        };
        let failure = match activation.and_then(|exchange| exchange.wait(&process, &self.limits)) {
            Ok(response) => match refused(&response) {
                None => return Ok(process),
                Some(reason) => Failure::Refused(reason),
            },
            Err(failure) => failure,
        };
        Err(self.fail(&process, &failure))
    }

    /// The error for `failure`, after dropping `process` if that ended its
    /// usefulness.
    fn fail(&self, process: &Arc<Process>, failure: &Failure) -> PluginError {
        let ended = matches!(
            failure,
            Failure::Undelivered(_) | Failure::Unanswered(_) | Failure::Exited
        );
        if ended {
            process.settle();
        }
        let stderr = process.stderr.latest();
        let error = match failure {
            Failure::TimedOut => PluginError::ProcessPluginTimeout {
                plugin_id: self.program.plugin_id.clone(),
                command: self.program.command.clone(),
                timeout_ms: Box::new(self.limits.answer.as_millis()),
                details: format!(
                    "it did not answer; stderr: {}",
                    summarize_stderr(stderr.as_bytes())
                ),
            },
            Failure::Cancelled
            | Failure::Stopping
            | Failure::Activating
            | Failure::Inactive
            | Failure::Busy
            | Failure::Crowded
            | Failure::Oversized(_) => return protocol(failure),
            _ => PluginError::ServiceProtocol {
                details: format!("{failure}{}", summarize_stderr_suffix(stderr.as_bytes())),
            },
        };
        let dropped = {
            let mut state = lock(&self.state);
            let current = state
                .process
                .take_if(|current| Arc::ptr_eq(current, process));
            if current.is_some() {
                let settled = process.served.load(Ordering::Relaxed)
                    || process.started.elapsed() >= self.limits.settled_after;
                state.backoff.failed(settled, &self.limits);
            }
            drop(state);
            current.is_some()
        };
        process.stop(&error.to_string());
        if dropped {
            self.report(failure, &error);
            self.wake.signal();
        }
        error
    }

    /// Count and log what happened to the worker, with the markers
    /// `perf-tools` looks for.
    fn report(&self, failure: &Failure, error: &PluginError) {
        let (counter, kind) = if matches!(failure, Failure::TimedOut) {
            (&self.metrics.persistent_timeouts, "persistent-timeout")
        } else {
            (&self.metrics.persistent_respawns, "persistent-respawn")
        };
        counter.fetch_add(1, Ordering::Relaxed);
        warn!(
            plugin_id = self.program.plugin_id,
            command = self.program.command,
            %error,
            metrics = ?self.metrics.snapshot(),
            "[bmux-runtime-fault-json]{{\"kind\":\"{kind}\"}} [bmux-runtime-fault:{kind}] process plugin worker is replaced"
        );
    }

    /// Let nothing new begin, end what still runs after a moment, and say so to
    /// the plugin.
    fn deactivate(
        &self,
        request: &ProcessInvocationRequest,
        with: &ProcessInvocation,
    ) -> Result<Option<ProcessInvocationResponse>> {
        let (process, activation) = {
            let mut state = lock(&self.state);
            state.stopping = true;
            // Nothing restarts it from here on.
            (state.process.clone(), state.activation.take())
        };
        let Some(process) = process.filter(|process| process.runs()) else {
            debug!(
                plugin_id = self.program.plugin_id,
                "process plugin has no worker to deactivate"
            );
            lock(&self.state).process = None;
            return Ok(None);
        };
        // Who still waits to be served need not wait any longer.
        lock(&process.link.open).closing = true;
        process.link.changed.notify_all();
        let own = activation.map(|(_, activation)| activation);
        let with = if with.host.is_some() {
            with.clone()
        } else {
            own.unwrap_or_default()
        };
        let idle = process.link.drained(self.limits.stopping) || {
            process.link.cancel_all();
            process.link.drained(self.limits.stopping)
        };
        let answer = if idle {
            process
                .begin(request, &with, &self.limits, usize::MAX)
                .and_then(|exchange| exchange.wait(&process, &self.limits))
        } else {
            warn!(
                plugin_id = self.program.plugin_id,
                "process plugin is still busy while it stops; its worker is killed"
            );
            Err(Failure::Stopping)
        };
        lock(&self.state).process = None;
        process.stop("the plugin was stopped");
        match answer {
            Ok(response) => Ok(Some(response)),
            Err(Failure::Undelivered(_) | Failure::Stopping) => Ok(None),
            Err(failure) => Err(self.fail(&process, &failure)),
        }
    }

    /// Replace a worker that ended, owes an answer for too long or stopped
    /// reading. Returns
    /// when to look again, or `None` when the plugin is no longer active.
    fn tend(&self) -> Option<Duration> {
        let process = {
            let mut state = lock(&self.state);
            if state.activation.is_none() || state.stopping {
                state.supervised = false;
                return None;
            }
            state.process.clone()
        };
        if let Some(process) = &process {
            if process.link.overdue(self.limits.answer)
                || process.link.backlog.unread(self.limits.answer)
            {
                let _ = self.fail(process, &Failure::TimedOut);
            } else if process.runs() {
                return Some(CHECK_INTERVAL);
            }
        }
        match self.running(Purpose::Serve) {
            Ok(_) => {
                info!(
                    plugin_id = self.program.plugin_id,
                    "process plugin worker started again"
                );
                Some(CHECK_INTERVAL)
            }
            Err(error) => {
                let wait = lock(&self.state).backoff.wait();
                debug!(plugin_id = self.program.plugin_id, %error, "process plugin worker did not start");
                Some(wait.max(Duration::from_millis(1)))
            }
        }
    }
}

fn protocol(failure: &Failure) -> PluginError {
    let details = failure.to_string();
    match failure {
        Failure::Stopping
        | Failure::Activating
        | Failure::Inactive
        | Failure::Busy
        | Failure::Oversized(_) => PluginError::RejectedBeforeDispatch { details },
        _ => PluginError::ServiceProtocol { details },
    }
}

/// Why a request has no answer.
#[derive(Debug, switchy_error_derive::Error)]
enum Failure {
    /// The process did not get the whole request, so nothing came of it.
    #[error("the plugin's worker did not get the request: {0}")]
    Undelivered(String),
    #[error("the plugin's worker did not answer in time")]
    TimedOut,
    #[error("the plugin's worker ended without answering: {0}")]
    Unanswered(String),
    #[error("the plugin's worker exited between requests")]
    Exited,
    #[error("the plugin's worker did not activate: {0}")]
    Refused(String),
    #[error("the invocation was cancelled")]
    Cancelled,
    #[error("the plugin is stopping")]
    Stopping,
    #[error(
        "the plugin is still being activated; a call that its activation itself leads back to it is not served"
    )]
    Activating,
    #[error("the plugin did not activate")]
    Inactive,
    #[error("the plugin serves as many invocations as it may")]
    Busy,
    #[error(
        "another handler of the plugin, such as one that streams, did not let this one run in time"
    )]
    Crowded,
    #[error("the request is too large for a process plugin: {0}")]
    Oversized(String),
}

/// One worker process, killed when dropped.
#[derive(Debug)]
struct Process {
    child: Mutex<Child>,
    link: Arc<Link>,
    stderr: Arc<StderrTail>,
    started: Instant,
    /// Whether it answered anything besides its activation.
    served: AtomicBool,
}

impl Process {
    fn start(
        program: &Program,
        declared: &Arc<Declared>,
        publisher: Arc<ProcessPublisher>,
        wake: Arc<Wake>,
    ) -> Result<Self> {
        let (child, stdin, stdout, stderr) = program.spawn(PROCESS_RUNTIME_TRANSPORT_STDIO_V2)?;
        let (outgoing, frames) = mpsc::channel();
        let backlog = Arc::new(Backlog::default());
        let written = Arc::clone(&backlog);
        thread::spawn(move || write_frames(stdin, &frames, &written));
        let link = Arc::new(Link {
            plugin_id: program.plugin_id.clone(),
            declared: Arc::clone(declared),
            outgoing,
            backlog,
            open: Mutex::default(),
            changed: Condvar::new(),
        });
        let reading = Arc::clone(&link);
        thread::spawn(move || {
            let end = reading.read(stdout, &publisher);
            reading.end(&end);
            wake.signal();
        });
        let tail = Arc::new(StderrTail::default());
        let following = Arc::clone(&tail);
        let plugin_id = program.plugin_id.clone();
        thread::spawn(move || following.follow(stderr, &plugin_id));
        Ok(Self {
            child: Mutex::new(child),
            link,
            stderr: tail,
            started: Instant::now(),
            served: AtomicBool::new(false),
        })
    }

    fn runs(&self) -> bool {
        matches!(lock(&self.child).try_wait(), Ok(None)) && lock(&self.link.open).ended.is_none()
    }

    /// Queue `request`, which counts as open from then on.
    fn begin(
        &self,
        request: &ProcessInvocationRequest,
        with: &ProcessInvocation,
        limits: &Limits,
        running: usize,
    ) -> std::result::Result<Exchange, Failure> {
        let id = invocation_id(request).clone();
        let frame = encode_process_host_frame(&ProcessHostFrame::Invoke {
            request: request.clone(),
            streaming: with.events.is_some(),
        })
        .map_err(|error| Failure::Oversized(error.to_string()))?;
        let (sender, steps) = mpsc::channel();
        let stopped = Arc::new(Stopped::default());
        let invocation = Invocation {
            steps: sender.clone(),
            stopped: Arc::clone(&stopped),
            host: with.host.clone(),
            window: with
                .events
                .is_some()
                .then_some(PROCESS_RUNTIME_STREAM_WINDOW),
            activates: Purpose::of(request) == Purpose::Activate,
            turn: ProcessTurn::Runs,
            turn_since: Instant::now(),
            given_up: None,
        };
        self.link.admit(request, invocation, limits, running)?;
        let cancelled = if let Some(cancellation) = &with.cancellation {
            let waker = Waker::from(Arc::new(CancelStep(Mutex::new(sender.clone()))));
            let waiter = cancellation.waiter();
            if waiter
                .poll_cancelled(&Context::from_waker(&waker))
                .is_ready()
            {
                self.link.forget(&id);
                return Err(Failure::Cancelled);
            }
            Some(waiter)
        } else {
            None
        };
        let exchange = Exchange {
            link: Arc::clone(&self.link),
            id,
            steps,
            stopped,
            events: with.events.clone(),
            cancellation: with.cancellation.clone(),
            _cancelled: cancelled,
        };
        if self.link.outgoing.send((frame, Some(sender))).is_err() {
            return Err(Failure::Undelivered("its stdin is closed".to_string()));
        }
        Ok(exchange)
    }

    /// Wait shortly for the last output of a process that ended.
    fn settle(&self) {
        let deadline = Instant::now() + LAST_OUTPUT_WAIT;
        let left = || deadline.saturating_duration_since(Instant::now());
        drop(
            self.link
                .changed
                .wait_timeout_while(lock(&self.link.open), left(), |open| open.ended.is_none()),
        );
        self.stderr.settle(left());
    }

    /// Kill it, and tell everybody who still waits for it `why`.
    fn stop(&self, why: &str) {
        {
            let mut child = lock(&self.child);
            let _ = child.kill();
            let _ = child.wait();
        }
        // Its own children may keep its stdout open.
        self.link.end(why);
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        self.stop("the plugin was unloaded");
    }
}

/// A whole frame, and where to say how writing it went.
type Outgoing = (Vec<u8>, Option<mpsc::Sender<Step>>);

/// How many bytes the plugin asked for may wait until it reads them, before
/// nothing more is taken from it.
const MAX_BACKLOG_BYTES: usize = 2 * PROCESS_RUNTIME_MAX_FRAME_BYTES;

/// What was sent to the plugin on its own account, and not written yet.
#[derive(Debug, Default)]
struct Backlog {
    state: Mutex<BacklogState>,
    changed: Condvar,
}

#[derive(Debug, Default)]
struct BacklogState {
    bytes: usize,
    /// When it last grew beyond the limit, or shrank.
    changed: Option<Instant>,
    /// Whether nobody reads it any more.
    ended: bool,
    /// The streams to the plugin that wait for room.
    waiting: Vec<Waker>,
}

impl BacklogState {
    const fn full(&self) -> bool {
        self.bytes > MAX_BACKLOG_BYTES && !self.ended
    }
}

impl Backlog {
    fn add(&self, bytes: usize) {
        let mut state = lock(&self.state);
        let had_room = !state.full();
        state.bytes += bytes;
        if had_room {
            state.changed = Some(Instant::now());
        }
    }

    /// Whether it is full, and the plugin read nothing of it for `limit`.
    fn unread(&self, limit: Duration) -> bool {
        let state = lock(&self.state);
        state.full() && state.changed.is_some_and(|at| at.elapsed() >= limit)
    }

    fn change(&self, change: impl FnOnce(&mut BacklogState)) {
        let waiting = {
            let mut state = lock(&self.state);
            change(&mut state);
            if state.full() {
                return;
            }
            std::mem::take(&mut state.waiting)
        };
        self.changed.notify_all();
        waiting.into_iter().for_each(Waker::wake);
    }

    fn written(&self, bytes: usize) {
        self.change(|state| {
            state.bytes = state.bytes.saturating_sub(bytes);
            state.changed = Some(Instant::now());
        });
    }

    fn end(&self) {
        self.change(|state| state.ended = true);
    }

    fn wait_for_room(&self) {
        drop(
            self.changed
                .wait_while(lock(&self.state), |state| state.full()),
        );
    }

    fn poll_room(&self, cx: &Context<'_>) -> Poll<()> {
        let mut state = lock(&self.state);
        if !state.full() {
            return Poll::Ready(());
        }
        if !state
            .waiting
            .iter()
            .any(|waker| waker.will_wake(cx.waker()))
        {
            state.waiting.push(cx.waker().clone());
        }
        Poll::Pending
    }
}

/// Write frames until the process stops reading or is dropped.
fn write_frames(mut stdin: ChildStdin, frames: &mpsc::Receiver<Outgoing>, backlog: &Backlog) {
    let mut failed = None;
    while let Ok((frame, report)) = frames.recv() {
        if failed.is_none() {
            failed = stdin
                .write_all(&frame)
                .and_then(|()| stdin.flush())
                .err()
                .map(|error| error.to_string());
        }
        if let Some(report) = report {
            let _ = report.send(Step::Written(failed.clone().map_or(Ok(()), Err)));
        } else {
            backlog.written(frame.len());
        }
    }
}

/// What an exchange waits for.
#[derive(Debug)]
enum Step {
    /// Whether the process got the whole request.
    Written(std::result::Result<(), String>),
    Answered(ProcessInvocationResponse),
    Event(Vec<u8>),
    /// The plugin works on it: a call of its own began or ended.
    Active,
    Turn(ProcessTurn),
    Cancelled,
    Ended(String),
}

/// Turns the wake of a cancelled invocation into a step of its exchange.
struct CancelStep(Mutex<mpsc::Sender<Step>>);

impl std::task::Wake for CancelStep {
    fn wake(self: Arc<Self>) {
        let _ = lock(&self.0).send(Step::Cancelled);
    }
}

/// Reaches an exchange that waits for its consumer to take an event, and so
/// for no [`Step`].
#[derive(Debug, Default)]
struct Stopped(Mutex<StoppedState>);

#[derive(Debug, Default)]
struct StoppedState {
    why: Option<Why>,
    delivering: Option<Waker>,
}

#[derive(Debug, Clone)]
enum Why {
    Cancelled,
    Ended(String),
}

impl Stopped {
    fn stop(&self, why: Why) {
        let delivering = {
            let mut state = lock(&self.0);
            state.why.get_or_insert(why);
            state.delivering.take()
        };
        if let Some(delivering) = delivering {
            delivering.wake();
        }
    }

    fn check(&self, waker: &Waker) -> std::result::Result<(), Failure> {
        let why = {
            let mut state = lock(&self.0);
            state.delivering = Some(waker.clone());
            state.why.clone()
        };
        match why {
            None => Ok(()),
            Some(Why::Cancelled) => Err(Failure::Cancelled),
            Some(Why::Ended(why)) => Err(Failure::Unanswered(why)),
        }
    }
}

/// One invocation the process was asked to serve. Dropped before its answer,
/// it is cancelled.
struct Exchange {
    link: Arc<Link>,
    id: PluginInvocationId,
    steps: mpsc::Receiver<Step>,
    stopped: Arc<Stopped>,
    events: Option<ServiceEventSinkHandle>,
    cancellation: Option<ServiceCancellation>,
    /// Sends [`Step::Cancelled`] for as long as it is kept.
    _cancelled: Option<bmux_plugin_sdk::CancellationWaiter>,
}

impl Exchange {
    /// Wait for the answer. A plugin has `limits.answer` to work on it, not
    /// counting while it waits ([`ProcessTurn`], or for the host), unless it
    /// streams: a stream may be quiet for as long as somebody follows it.
    ///
    /// Only while the plugin is active does a supervisor see the end of a `process` whose
    /// children keep its stdout open. So this looks for itself before it goes on waiting.
    fn wait(
        self,
        process: &Process,
        limits: &Limits,
    ) -> std::result::Result<ProcessInvocationResponse, Failure> {
        let mut written = false;
        let mut exited = false;
        let mut turn = ProcessTurn::Runs;
        let mut deadline = Instant::now() + limits.answer;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.steps.recv_timeout(left) {
                Ok(Step::Written(Ok(()))) => written = true,
                Ok(Step::Written(Err(error))) => return Err(Failure::Undelivered(error)),
                Ok(Step::Answered(response)) => return Ok(response),
                Ok(Step::Event(payload)) => {
                    self.deliver(payload)?;
                    deadline = Instant::now() + limits.answer;
                }
                Ok(Step::Active) => deadline = Instant::now() + limits.answer,
                Ok(Step::Turn(now)) => {
                    turn = now;
                    deadline = Instant::now() + limits.answer;
                }
                Ok(Step::Cancelled) => return Err(Failure::Cancelled),
                Ok(Step::Ended(why)) if written => return Err(Failure::Unanswered(why)),
                Ok(Step::Ended(why)) => return Err(self.whether_written(why)),
                Err(_) if exited => return Err(Failure::Unanswered("it exited".to_string())),
                Err(_) if !process.runs() => {
                    // Its last output may still be read.
                    exited = true;
                    deadline = Instant::now() + LAST_OUTPUT_WAIT;
                }
                // Whose turn it is has a time of its own, unless that one
                // streams. So this waits for as long as anything happens.
                Err(_) if turn == ProcessTurn::Queued => {
                    let silent = lock(&self.link.open).heard.elapsed();
                    match limits.answer.checked_sub(silent) {
                        Some(left) if !left.is_zero() => deadline = Instant::now() + left,
                        _ => return Err(Failure::Crowded),
                    }
                }
                Err(_) if turn == ProcessTurn::Waits || self.may_be_quiet() => {
                    deadline = Instant::now() + limits.answer;
                }
                Err(_) => return Err(Failure::TimedOut),
            }
        }
    }

    /// Whether the end of the process left the request without an effect. Only
    /// a request known not to have arrived may be sent again.
    fn whether_written(&self, why: String) -> Failure {
        let deadline = Instant::now() + LAST_OUTPUT_WAIT;
        loop {
            match self
                .steps
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            {
                Ok(Step::Written(Err(error))) => return Failure::Undelivered(error),
                Ok(Step::Written(Ok(()))) | Err(_) => return Failure::Unanswered(why),
                Ok(_) => {}
            }
        }
    }

    fn may_be_quiet(&self) -> bool {
        self.events.is_some() || lock(&self.link.open).waits_for_host(&self.id)
    }

    /// Hand one event to the consumer once it can take it, and let the plugin
    /// send another one in its place.
    fn deliver(&self, payload: Vec<u8>) -> std::result::Result<(), Failure> {
        let Some(events) = &self.events else {
            return Ok(());
        };
        let signal = OperationSignal::new();
        let waker = signal.waker();
        let mut context = Context::from_waker(&waker);
        let cancelled = self.cancellation.as_ref().map(ServiceCancellation::waiter);
        let delivered = loop {
            self.stopped.check(&waker)?;
            if cancelled
                .as_ref()
                .is_some_and(|cancelled| cancelled.poll_cancelled(&context).is_ready())
            {
                return Err(Failure::Cancelled);
            }
            match events.poll_ready(&mut context) {
                Poll::Ready(Ok(())) => {
                    break events.emit_event(ServiceEvent {
                        invocation_id: self.id.clone(),
                        payload,
                    });
                }
                Poll::Ready(Err(error)) => break Err(error),
                // A consumer that goes away ends its sink, which wakes this. So
                // does the end of the plugin or of its worker.
                Poll::Pending => signal.wait_blocking().map_err(|_| Failure::Cancelled)?,
            }
        };
        if delivered.is_err() {
            return Err(Failure::Cancelled);
        }
        self.link.return_credit(&self.id);
        Ok(())
    }
}

impl Drop for Exchange {
    fn drop(&mut self) {
        self.link.give_up(&self.id);
    }
}

/// What the host and one process owe each other.
#[derive(Debug)]
struct Link {
    plugin_id: String,
    declared: Arc<Declared>,
    /// To the thread that writes the process's stdin: a write blocks for as
    /// long as the process does not read.
    outgoing: mpsc::Sender<Outgoing>,
    backlog: Arc<Backlog>,
    open: Mutex<Open>,
    /// Signalled when an invocation or a call ends.
    changed: Condvar,
}

#[derive(Debug)]
struct Open {
    invocations: BTreeMap<PluginInvocationId, Invocation>,
    /// The plugin's calls to the host, by the number it gave them.
    calls: BTreeMap<u64, Call>,
    /// Where the calls go that belong to no invocation.
    own: Option<ProcessHost>,
    /// Whether the plugin has yet to answer its activation.
    activating: bool,
    /// Whether the plugin stops: only its deactivation is still sent.
    closing: bool,
    /// When the plugin last did something, or got the answer to a call.
    heard: Instant,
    /// Why nothing more comes, once that is so.
    ended: Option<String>,
}

impl Default for Open {
    fn default() -> Self {
        Self {
            invocations: BTreeMap::new(),
            calls: BTreeMap::new(),
            own: None,
            activating: false,
            closing: false,
            heard: Instant::now(),
            ended: None,
        }
    }
}

#[derive(Debug)]
struct Invocation {
    steps: mpsc::Sender<Step>,
    stopped: Arc<Stopped>,
    host: Option<ProcessHost>,
    /// How many events the plugin may send, for a streaming operation.
    window: Option<u32>,
    /// Whether it is the plugin's activation.
    activates: bool,
    /// What the plugin last said, and when.
    turn: ProcessTurn,
    turn_since: Instant,
    /// Since when nobody waits for it.
    given_up: Option<Instant>,
}

#[derive(Debug)]
struct Call {
    /// The invocation it belongs to, or none for one of the plugin's own.
    invocation: Option<PluginInvocationId>,
    task: JoinHandle<()>,
    /// How many events the plugin can take, for a streaming call.
    credit: Arc<Credit>,
}

impl Call {
    fn abort(self) {
        // Dropping the call cancels a provider that streams. Another one may
        // finish what it does; nobody hears of it.
        self.task.abort();
        self.credit.close();
    }
}

impl Open {
    fn waits_for_host(&self, id: &PluginInvocationId) -> bool {
        self.calls
            .values()
            .any(|call| call.invocation.as_ref() == Some(id))
    }

    /// The invocations the plugin works on.
    fn running(&self) -> usize {
        self.invocations
            .iter()
            .filter(|(id, invocation)| {
                invocation.given_up.is_none()
                    && invocation.window.is_none()
                    && invocation.turn != ProcessTurn::Waits
                    && !self.waits_for_host(id)
            })
            .count()
    }

    fn take_calls_of(&mut self, id: &PluginInvocationId) -> Vec<Call> {
        self.calls
            .extract_if(.., |_, call| call.invocation.as_ref() == Some(id))
            .map(|(_, call)| call)
            .collect()
    }
}

impl Link {
    fn send(&self, frame: &ProcessHostFrame) {
        match encode_process_host_frame(frame) {
            Ok(frame) => {
                self.backlog.add(frame.len());
                let _ = self.outgoing.send((frame, None));
            }
            // Payloads are bounded before they get here.
            Err(error) => warn!(plugin_id = self.plugin_id, %error, "frame not sent"),
        }
    }

    /// Open an invocation, once the plugin is active and fewer than `running`
    /// others run.
    fn admit(
        &self,
        request: &ProcessInvocationRequest,
        mut invocation: Invocation,
        limits: &Limits,
        running: usize,
    ) -> std::result::Result<(), Failure> {
        let serves = Purpose::of(request) == Purpose::Serve;
        // A stream may last for as long as somebody follows it.
        let running = if invocation.window.is_some() {
            usize::MAX
        } else {
            running
        };
        let calls_itself = matches!(
            request,
            ProcessInvocationRequest::Service { context, .. }
                if context.request.caller_plugin_id == self.plugin_id
        );
        let mut open = self
            .changed
            .wait_timeout_while(lock(&self.open), limits.answer, |open| {
                let activation = serves && open.activating && !calls_itself;
                open.ended.is_none()
                    && !(serves && open.closing)
                    && (activation || open.running() >= running)
            })
            .unwrap_or_else(PoisonError::into_inner)
            .0;
        if let Some(why) = &open.ended {
            return Err(Failure::Undelivered(why.clone()));
        }
        if serves && open.closing {
            return Err(Failure::Stopping);
        }
        if serves && open.activating {
            return Err(Failure::Activating);
        }
        if open.running() >= running || open.invocations.len() >= PROCESS_RUNTIME_MAX_OPEN_CALLS {
            return Err(Failure::Busy);
        }
        if invocation.activates {
            open.own.clone_from(&invocation.host);
        }
        if invocation.host.is_none() {
            invocation.host.clone_from(&open.own);
        }
        invocation.turn_since = Instant::now();
        open.invocations
            .insert(invocation_id(request).clone(), invocation);
        drop(open);
        Ok(())
    }

    /// Take back an invocation the plugin was not sent.
    fn forget(&self, id: &PluginInvocationId) {
        lock(&self.open).invocations.remove(id);
        self.changed.notify_all();
    }

    /// Nobody waits for `id` any more. If the plugin did not answer it, it is
    /// told, and its calls for it end.
    fn give_up(&self, id: &PluginInvocationId) {
        let mut open = lock(&self.open);
        if open.ended.is_some() {
            return;
        }
        let Some(invocation) = open.invocations.get_mut(id) else {
            return;
        };
        if invocation.given_up.is_some() {
            return;
        }
        invocation.given_up = Some(Instant::now());
        let calls = open.take_calls_of(id);
        drop(open);
        self.changed.notify_all();
        self.send(&ProcessHostFrame::Cancel {
            invocation_id: id.clone(),
        });
        calls.into_iter().for_each(Call::abort);
    }

    /// Stop waiting for everything.
    fn cancel_all(&self) {
        for invocation in lock(&self.open).invocations.values() {
            let _ = invocation.steps.send(Step::Cancelled);
            invocation.stopped.stop(Why::Cancelled);
        }
    }

    /// Whether the plugin answered everything within `limit`.
    fn drained(&self, limit: Duration) -> bool {
        self.changed
            .wait_timeout_while(lock(&self.open), limit, |open| {
                open.ended.is_none() && !open.invocations.is_empty()
            })
            .unwrap_or_else(PoisonError::into_inner)
            .0
            .invocations
            .is_empty()
    }

    /// Whether the plugin owes the answer to a cancelled invocation longer than
    /// `limit`, not counting while that queues behind others.
    fn overdue(&self, limit: Duration) -> bool {
        lock(&self.open)
            .invocations
            .values()
            .filter(|invocation| invocation.turn != ProcessTurn::Queued)
            .filter_map(|invocation| Some(invocation.given_up?.max(invocation.turn_since)))
            .any(|since| since.elapsed() >= limit)
    }

    fn return_credit(&self, id: &PluginInvocationId) {
        if let Some(window) = lock(&self.open)
            .invocations
            .get_mut(id)
            .and_then(|invocation| invocation.window.as_mut())
        {
            *window += 1;
        }
        self.send(&ProcessHostFrame::Credit {
            invocation_id: id.clone(),
            frames: 1,
        });
    }

    /// Nothing more comes from the process: everything it owes fails, and
    /// everything it asked for ends.
    fn end(&self, why: &str) {
        let mut open = lock(&self.open);
        open.own = None;
        let invocations = std::mem::take(&mut open.invocations);
        let calls = std::mem::take(&mut open.calls);
        if open.ended.is_none() {
            open.ended = Some(why.to_string());
        }
        drop(open);
        self.changed.notify_all();
        self.backlog.end();
        // Whoever hears of the end finds the calls ended.
        calls.into_values().for_each(Call::abort);
        for invocation in invocations.into_values() {
            let _ = invocation.steps.send(Step::Ended(why.to_string()));
            invocation.stopped.stop(Why::Ended(why.to_string()));
        }
    }

    /// Read `stdout` to its end, or to a frame that breaks the protocol.
    /// Returns why nothing more is read.
    fn read(self: &Arc<Self>, stdout: ChildStdout, publisher: &ProcessPublisher) -> String {
        let mut reader = BufReader::new(stdout);
        loop {
            self.backlog.wait_for_room();
            let frame = match read_frame(&mut reader) {
                Ok(frame) => frame,
                Err(error) => return error.to_string(),
            };
            let frame = match decode_process_plugin_frame(&frame) {
                Ok(frame) => frame,
                Err(error) => return format!("it wrote an unknown frame: {error}"),
            };
            lock(&self.open).heard = Instant::now();
            let taken = match frame {
                ProcessPluginFrame::Answer(ProcessInvocationResponse::Publish {
                    kind,
                    state,
                    payload,
                    ..
                }) => {
                    if lock(&self.open).ended.is_none() {
                        publisher.publish(&self.plugin_id, &kind, state, &payload);
                    }
                    Ok(())
                }
                ProcessPluginFrame::Answer(response) => {
                    self.answered(response);
                    Ok(())
                }
                ProcessPluginFrame::Event {
                    invocation_id,
                    payload,
                } => self.event(&invocation_id, payload),
                ProcessPluginFrame::HostCall(call) => self.call(call),
                ProcessPluginFrame::Turn {
                    invocation_id,
                    turn,
                } => {
                    self.turn(&invocation_id, turn);
                    Ok(())
                }
                ProcessPluginFrame::Cancel { call } => {
                    self.cancel_call(call);
                    Ok(())
                }
                ProcessPluginFrame::Credit { call, frames } => {
                    if let Some(call) = lock(&self.open).calls.get(&call) {
                        call.credit.add(frames);
                    }
                    Ok(())
                }
            };
            if let Err(broken) = taken {
                return broken.to_string();
            }
        }
    }

    fn turn(&self, id: &PluginInvocationId, turn: ProcessTurn) {
        let mut open = lock(&self.open);
        // It may cross with the invocation's end.
        if let Some(invocation) = open.invocations.get_mut(id) {
            invocation.turn = turn;
            invocation.turn_since = Instant::now();
            let _ = invocation.steps.send(Step::Turn(turn));
        }
        drop(open);
        self.changed.notify_all();
    }

    fn answered(&self, response: ProcessInvocationResponse) {
        let id = match &response {
            ProcessInvocationResponse::Command { invocation_id, .. }
            | ProcessInvocationResponse::Lifecycle { invocation_id, .. }
            | ProcessInvocationResponse::Event { invocation_id, .. }
            | ProcessInvocationResponse::Service { invocation_id, .. } => Some(invocation_id),
            ProcessInvocationResponse::Error { invocation_id, .. } => invocation_id.as_ref(),
            ProcessInvocationResponse::Publish { .. } => None,
        };
        let mut open = lock(&self.open);
        let Some((id, invocation)) = id.and_then(|id| open.invocations.remove_entry(id)) else {
            drop(open);
            warn!(
                plugin_id = self.plugin_id,
                "process plugin answered an invocation it was not asked for; dropped"
            );
            return;
        };
        // After any other answer the process is of no use, and stopped.
        if invocation.activates && refused(&response).is_none() {
            open.activating = false;
        }
        let calls = open.take_calls_of(&id);
        drop(open);
        self.changed.notify_all();
        let _ = invocation.steps.send(Step::Answered(response));
        calls.into_iter().for_each(Call::abort);
    }

    fn event(
        &self,
        id: &PluginInvocationId,
        payload: Vec<u8>,
    ) -> std::result::Result<(), &'static str> {
        let mut open = lock(&self.open);
        // It may cross with the invocation's end.
        let Some(invocation) = open.invocations.get_mut(id) else {
            return Ok(());
        };
        let Some(window) = &mut invocation.window else {
            return Err("it streamed events of an operation that does not stream");
        };
        if payload.len() > MAX_BUFFER_BYTES {
            return Err("it streamed an event over the size limit");
        }
        *window = window
            .checked_sub(1)
            .ok_or("it streamed more events than its caller can take")?;
        let _ = invocation.steps.send(Step::Event(payload));
        drop(open);
        Ok(())
    }

    /// Begin a call to the host, or refuse it.
    fn call(self: &Arc<Self>, call: ProcessHostCall) -> std::result::Result<(), &'static str> {
        let number = call.call;
        let mut open = lock(&self.open);
        if open.calls.contains_key(&number) {
            return Err("it used the number of an open call again");
        }
        let serves = call
            .invocation_id
            .as_ref()
            .and_then(|id| open.invocations.get(id))
            .filter(|invocation| invocation.given_up.is_none());
        let steps = serves.map(|invocation| invocation.steps.clone());
        let host = match (serves, &call.invocation_id) {
            (Some(invocation), _) => invocation.host.clone(),
            (None, Some(_)) => None,
            (None, None) => open.own.clone(),
        };
        let admitted = self.admit_call(&call, open.calls.len()).and_then(|request| {
            host.ok_or_else(|| PluginError::RejectedBeforeDispatch {
                details: "the call belongs to no open invocation, and the plugin has no host of its own now".into(),
            })
            .map(|host| (request, host))
        });
        let (request, host) = match admitted {
            Ok(admitted) => admitted,
            Err(error) => {
                drop(open);
                self.answer_call(number, Err(error));
                return Ok(());
            }
        };
        let credit = Arc::new(Credit::default());
        let frames = PluginFrames {
            link: Arc::downgrade(self),
            call: number,
            credit: Arc::clone(&credit),
        };
        let link = Arc::downgrade(self);
        let streaming = call.streaming;
        let task = host.runtime.clone().spawn(async move {
            let answer = if streaming {
                let stream = ServiceStreamContext {
                    invocation_id: PluginInvocationId::new(),
                    cancellation: ServiceCancellation::new(),
                    events: ServiceEventSinkHandle::new(frames),
                };
                host.port.invoke_stream_async(request, stream).await
            } else {
                host.port.invoke_async(request).await
            };
            if let Some(link) = link.upgrade()
                && link.close_call(number)
            {
                link.answer_call(number, answer);
            }
        });
        // The task finds its call here: the lock is held until it is.
        open.calls.insert(
            number,
            Call {
                invocation: call.invocation_id,
                task,
                credit,
            },
        );
        drop(open);
        self.changed.notify_all();
        if let Some(steps) = steps {
            let _ = steps.send(Step::Active);
        }
        Ok(())
    }

    /// The request of a call the plugin may make.
    fn admit_call(&self, call: &ProcessHostCall, open: usize) -> Result<HostServiceOwnedRequest> {
        if open >= PROCESS_RUNTIME_MAX_OPEN_CALLS {
            return Err(PluginError::RejectedBeforeDispatch {
                details: format!(
                    "the plugin has {PROCESS_RUNTIME_MAX_OPEN_CALLS} open calls, which is the limit"
                ),
            });
        }
        if call.capability != CORE_INVOCATION_CAPABILITY
            && !self.declared.capabilities.contains(&call.capability)
        {
            return Err(PluginError::CapabilityAccessDenied {
                plugin_id: self.plugin_id.clone(),
                capability: call.capability.clone(),
                operation: "call_service",
                hint: Some(CapabilityAccessDeniedHint::declare_required_capability(
                    &call.capability,
                )),
            });
        }
        let request = HostServiceOwnedRequest::new(
            &call.capability,
            call.kind,
            &call.interface,
            &call.operation,
            call.payload.clone(),
        )
        .with_timeout(call.timeout_ms.map(Duration::from_millis));
        request
            .validate()
            .map_err(|error| PluginError::RejectedBeforeDispatch {
                details: error.to_string(),
            })?;
        Ok(request)
    }

    /// Take a call that finished off the list. `false` when it was cancelled.
    fn close_call(&self, number: u64) -> bool {
        let mut open = lock(&self.open);
        let Some(call) = open.calls.remove(&number) else {
            return false;
        };
        open.heard = Instant::now();
        if let Some(invocation) = call.invocation.and_then(|id| open.invocations.get(&id)) {
            let _ = invocation.steps.send(Step::Active);
        }
        drop(open);
        self.changed.notify_all();
        true
    }

    fn cancel_call(&self, number: u64) {
        let mut open = lock(&self.open);
        let Some(call) = open.calls.remove(&number) else {
            return;
        };
        if let Some(invocation) = call
            .invocation
            .as_ref()
            .and_then(|id| open.invocations.get(id))
        {
            let _ = invocation.steps.send(Step::Active);
        }
        drop(open);
        self.changed.notify_all();
        call.abort();
    }

    fn answer_call(&self, call: u64, answer: Result<Vec<u8>>) {
        let response = match answer {
            Ok(payload) => ServiceResponse {
                payload,
                error: None,
            },
            Err(error) => ServiceResponse {
                payload: Vec::new(),
                error: Some(call_error(&error)),
            },
        };
        self.send(&ProcessHostFrame::HostAnswer { call, response });
    }
}

fn call_error(error: &PluginError) -> ServiceError {
    let code = match error {
        PluginError::CapabilityAccessDenied { .. } => "capability_denied",
        PluginError::RejectedBeforeDispatch { .. } => "not_dispatched",
        PluginError::HostTimeout { .. } => ServiceError::DEADLINE_EXCEEDED,
        _ => "failed",
    };
    ServiceError {
        code: code.into(),
        message: error.to_string(),
    }
}

/// How many events of a streaming call the plugin can still take.
#[derive(Debug)]
struct Credit(Mutex<CreditState>);

#[derive(Debug)]
struct CreditState {
    frames: u32,
    closed: bool,
    waiting: Option<Waker>,
}

impl Default for Credit {
    fn default() -> Self {
        Self(Mutex::new(CreditState {
            frames: PROCESS_RUNTIME_STREAM_WINDOW,
            closed: false,
            waiting: None,
        }))
    }
}

impl Credit {
    fn change(&self, change: impl FnOnce(&mut CreditState)) {
        let waiting = {
            let mut state = lock(&self.0);
            change(&mut state);
            state.waiting.take()
        };
        if let Some(waiting) = waiting {
            waiting.wake();
        }
    }

    fn add(&self, frames: u32) {
        self.change(|state| {
            state.frames = state
                .frames
                .saturating_add(frames)
                .min(PROCESS_RUNTIME_STREAM_WINDOW);
        });
    }

    fn close(&self) {
        self.change(|state| state.closed = true);
    }
}

/// The events of a streaming call, on their way to the plugin.
struct PluginFrames {
    link: Weak<Link>,
    call: u64,
    credit: Arc<Credit>,
}

fn stream_ended() -> PluginError {
    PluginError::ServiceProtocol {
        details: "the plugin does not follow this stream any more".into(),
    }
}

impl ServiceEventSink for PluginFrames {
    fn poll_ready(&self, cx: &mut Context<'_>) -> Poll<Result<()>> {
        let mut state = lock(&self.credit.0);
        if state.closed {
            Poll::Ready(Err(stream_ended()))
        } else if state.frames > 0 {
            drop(state);
            let link = self.link.upgrade().ok_or_else(stream_ended)?;
            link.backlog.poll_room(cx).map(Ok)
        } else {
            state.waiting = Some(cx.waker().clone());
            Poll::Pending
        }
    }

    fn emit_event(&self, event: ServiceEvent) -> Result<()> {
        if event.payload.len() > MAX_BUFFER_BYTES {
            return Err(PluginError::ServiceProtocol {
                details: "the event is over the size limit".into(),
            });
        }
        {
            let mut state = lock(&self.credit.0);
            if state.closed {
                return Err(stream_ended());
            }
            state.frames =
                state
                    .frames
                    .checked_sub(1)
                    .ok_or_else(|| PluginError::ServiceProtocol {
                        details: "the plugin takes no more events yet".into(),
                    })?;
        }
        let link = self.link.upgrade().ok_or_else(stream_ended)?;
        link.send(&ProcessHostFrame::HostEvent {
            call: self.call,
            payload: event.payload,
        });
        Ok(())
    }
}

/// The next frame on a worker's stdout, waiting for it.
fn read_frame(reader: &mut BufReader<ChildStdout>) -> std::io::Result<Vec<u8>> {
    let header = PROCESS_RUNTIME_MAGIC_V2.len() + 4;
    let mut frame = vec![0_u8; header];
    reader.read_exact(&mut frame)?;
    let refuse = |what: String| std::io::Error::new(ErrorKind::InvalidData, what);
    if !frame.starts_with(PROCESS_RUNTIME_MAGIC_V2) {
        return Err(refuse(
            "it wrote something that is no BMUXPRC2 frame".into(),
        ));
    }
    let length = frame[PROCESS_RUNTIME_MAGIC_V2.len()..]
        .iter()
        .fold(0_usize, |length, byte| (length << 8) | usize::from(*byte));
    if length > PROCESS_RUNTIME_MAX_FRAME_BYTES {
        return Err(refuse(format!(
            "it wrote a frame of {length} bytes; the limit is {PROCESS_RUNTIME_MAX_FRAME_BYTES}"
        )));
    }
    frame.resize(header + length, 0);
    reader.read_exact(&mut frame[header..])?;
    Ok(frame)
}

#[cfg(all(test, unix))]
#[path = "process_duplex_tests.rs"]
mod tests;
