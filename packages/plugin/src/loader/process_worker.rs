//! The long-running worker of a process plugin
//! (`process_persistent_worker = true`).
//!
//! One process serves a plugin's invocations, one at a time:
//!
//! - An answer belongs to the invocation whose id it carries. Any other answer
//!   is dropped.
//! - Taking a request and answering it share one deadline. A worker that
//!   misses it is dropped: what it still does or says concerns nobody.
//! - A request is sent a second time only when the worker did not get all of
//!   it. After that it may have taken effect.
//! - A worker started for an activated plugin is activated before anything
//!   else. One that ends or is dropped is replaced at once, and after repeated
//!   failures with a growing delay.
//! - Deactivating a plugin does not wait for what its worker is doing: after a
//!   moment to finish, the worker is killed, and nothing new is begun.
//! - What it writes to stderr goes to the log, line by line.
use super::{
    PROCESS_ACTIVATE_HOOK, PROCESS_DEACTIVATE_HOOK, ProcessPublisher, ProcessRuntimeMetrics,
    process_plugin_timeout, summarize_stderr, summarize_stderr_suffix,
};
use bmux_plugin_sdk::{
    PROCESS_RUNTIME_ENV_PERSISTENT_WORKER, PROCESS_RUNTIME_ENV_PLUGIN_ID,
    PROCESS_RUNTIME_ENV_PROTOCOL, PROCESS_RUNTIME_TRANSPORT_STDIO_V1, PluginError,
    PluginInvocationId, ProcessInvocationRequest, ProcessInvocationResponse, Result,
    decode_process_invocation_response, encode_process_invocation_request,
};
use std::collections::VecDeque;
use std::io::{BufRead as _, BufReader, ErrorKind, Read as _, Write as _};
use std::path::PathBuf;
use std::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command, Stdio};
use std::time::Duration;
use switchy_log::{debug, info, warn};
use switchy_thread::sync::{
    Arc, Condvar, Mutex, MutexGuard, PoisonError, TryLockError, Weak, atomic::Ordering, mpsc,
};
use switchy_thread::thread;
use switchy_time::Instant;

/// How often a supervisor looks at a worker that seems to run. A worker's end
/// is normally seen at once, by the end of its stdout; only one whose own
/// children keep that open is found this way.
pub(super) const CHECK_INTERVAL: Duration = Duration::from_secs(5);
/// How long the last output of a worker that ended may take to be read.
pub(super) const LAST_OUTPUT_WAIT: Duration = Duration::from_millis(200);
/// A longer line on stderr is logged in parts.
const STDERR_LINE_BYTES: u64 = 8 * 1024;
/// How much of the latest stderr is kept for error messages.
const STDERR_TAIL_BYTES: usize = 8 * 1024;

/// The times a worker is held to.
#[derive(Debug, Clone, Copy)]
pub(super) struct Limits {
    /// For taking and answering one request.
    pub answer: Duration,
    /// The delay after a second failure in a row. It doubles with each more;
    /// after a first one there is none.
    pub first_delay: Duration,
    pub longest_delay: Duration,
    /// A worker that ran this long did not fail to start.
    pub settled_after: Duration,
    /// For finishing the request under way when the plugin is deactivated.
    pub stopping: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            answer: process_plugin_timeout(),
            first_delay: Duration::from_millis(250),
            longest_delay: Duration::from_secs(30),
            settled_after: Duration::from_secs(60),
            stopping: Duration::from_secs(1),
        }
    }
}

impl Limits {
    /// How long to wait before the next start after `failures` in a row.
    fn delay(&self, failures: u32) -> Duration {
        let Some(doublings) = failures.checked_sub(2) else {
            return Duration::ZERO;
        };
        self.first_delay
            .saturating_mul(2_u32.saturating_pow(doublings))
            .min(self.longest_delay)
    }
}

/// The program a worker runs.
#[derive(Debug, Clone)]
pub(super) struct Program {
    pub plugin_id: String,
    pub command: String,
    pub args: Vec<String>,
    pub current_dir: Option<PathBuf>,
}

impl Program {
    /// Start it as a worker that speaks `transport`, with its pipes.
    pub fn spawn(&self, transport: &str) -> Result<(Child, ChildStdin, ChildStdout, ChildStderr)> {
        let mut command = Command::new(&self.command);
        if let Some(current_dir) = &self.current_dir {
            command.current_dir(current_dir);
        }
        let mut child = command
            .args(&self.args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .env(PROCESS_RUNTIME_ENV_PROTOCOL, transport)
            .env(PROCESS_RUNTIME_ENV_PLUGIN_ID, &self.plugin_id)
            .env(PROCESS_RUNTIME_ENV_PERSISTENT_WORKER, "1")
            .spawn()
            .map_err(|error| PluginError::ProcessPluginSpawn {
                plugin_id: self.plugin_id.clone(),
                command: self.command.clone(),
                details: error.to_string(),
            })?;
        let (Some(stdin), Some(stdout), Some(stderr)) =
            (child.stdin.take(), child.stdout.take(), child.stderr.take())
        else {
            let _ = child.kill();
            let _ = child.wait();
            return Err(PluginError::ServiceProtocol {
                details: "persistent process pipe missing".to_string(),
            });
        };
        Ok((child, stdin, stdout, stderr))
    }
}

/// How often a worker failed in a row, and when the next start may be.
#[derive(Debug, Default)]
pub(super) struct Backoff {
    failures: u32,
    not_before: Option<Instant>,
}

impl Backoff {
    /// How long until the next start.
    pub fn wait(&self) -> Duration {
        self.not_before.map_or(Duration::ZERO, |at| {
            at.saturating_duration_since(Instant::now())
        })
    }

    /// Refuse a start before its time.
    pub fn check(&self) -> Result<()> {
        let wait = self.wait();
        if wait.is_zero() {
            return Ok(());
        }
        Err(PluginError::ServiceProtocol {
            details: format!(
                "persistent process worker failed {} times in a row; it starts again in {}ms",
                self.failures,
                wait.as_millis()
            ),
        })
    }

    pub fn failed(&mut self, had_settled: bool, limits: &Limits) {
        self.failures = if had_settled {
            1
        } else {
            self.failures.saturating_add(1)
        };
        self.not_before = Some(Instant::now() + limits.delay(self.failures));
    }
}

/// A plugin's worker, whichever process currently is it.
#[derive(Debug)]
pub(super) struct PersistentWorker(Arc<Shared>);

#[derive(Debug)]
struct Shared {
    program: Program,
    limits: Limits,
    publisher: Arc<ProcessPublisher>,
    metrics: Arc<ProcessRuntimeMetrics>,
    /// Held for a whole invocation: a worker serves one at a time.
    state: Mutex<State>,
    /// Reaches whoever holds `state`.
    interrupt: Interrupt,
    wake: Arc<Wake>,
}

#[derive(Debug, Default)]
struct State {
    process: Option<WorkerProcess>,
    /// The request that activated the plugin, while it is active: what every
    /// later process is sent first.
    activation: Option<ProcessInvocationRequest>,
    /// Whether a supervisor thread runs.
    supervised: bool,
    backoff: Backoff,
}

/// Wakes the supervisor before its next look.
#[derive(Debug, Default)]
pub(super) struct Wake {
    woken: Mutex<bool>,
    changed: Condvar,
}

impl Wake {
    pub fn signal(&self) {
        *lock(&self.woken) = true;
        self.changed.notify_all();
    }

    pub fn wait(&self, at_most: Duration) {
        let (mut woken, _) = self
            .changed
            .wait_timeout_while(lock(&self.woken), at_most, |woken| !*woken)
            .unwrap_or_else(PoisonError::into_inner);
        *woken = false;
    }
}

/// Ends the exchange under way when the plugin stops. It is apart from
/// [`State`], which that exchange has locked.
#[derive(Debug, Default)]
struct Interrupt {
    state: Mutex<InterruptState>,
    changed: Condvar,
}

#[derive(Debug, Default)]
struct InterruptState {
    /// Whether the plugin stops or stopped: nothing but its deactivation is
    /// sent any more.
    stopping: bool,
    /// The exchange under way, except a deactivation.
    exchange: Option<mpsc::Sender<Step>>,
}

/// An exchange that can be interrupted, until dropped.
struct Interruptible<'a>(&'a Interrupt);

impl Interrupt {
    fn stopping(&self) -> bool {
        lock(&self.state).stopping
    }

    fn begin(
        &self,
        exchange: mpsc::Sender<Step>,
    ) -> std::result::Result<Interruptible<'_>, Failure> {
        let mut state = lock(&self.state);
        if state.stopping {
            return Err(Failure::Stopping);
        }
        state.exchange = Some(exchange);
        drop(state);
        Ok(Interruptible(self))
    }

    /// Let nothing new begin, and end what still runs after `grace`. Returns
    /// whether something had to be ended.
    fn stop(&self, grace: Duration) -> bool {
        lock(&self.state).stopping = true;
        let exchange = self
            .changed
            .wait_timeout_while(lock(&self.state), grace, |state| state.exchange.is_some())
            .unwrap_or_else(PoisonError::into_inner)
            .0
            .exchange
            .clone();
        exchange.is_some_and(|exchange| exchange.send(Step::Interrupted).is_ok())
    }

    fn resume(&self) {
        lock(&self.state).stopping = false;
    }
}

impl Drop for Interruptible<'_> {
    fn drop(&mut self) {
        lock(&self.0.state).exchange = None;
        self.0.changed.notify_all();
    }
}

/// Every value kept under these locks is whole after each change.
pub(super) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What a request is to the worker's life.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Purpose {
    Activate,
    Deactivate,
    Serve,
}

impl Purpose {
    pub fn of(request: &ProcessInvocationRequest) -> Self {
        match request {
            ProcessInvocationRequest::Lifecycle { symbol, .. }
                if symbol == PROCESS_ACTIVATE_HOOK =>
            {
                Self::Activate
            }
            ProcessInvocationRequest::Lifecycle { symbol, .. }
                if symbol == PROCESS_DEACTIVATE_HOOK =>
            {
                Self::Deactivate
            }
            _ => Self::Serve,
        }
    }
}

impl PersistentWorker {
    pub fn new(
        program: Program,
        limits: Limits,
        publisher: Arc<ProcessPublisher>,
        metrics: Arc<ProcessRuntimeMetrics>,
    ) -> Self {
        Self(Arc::new(Shared {
            program,
            limits,
            publisher,
            metrics,
            state: Mutex::default(),
            interrupt: Interrupt::default(),
            wake: Arc::default(),
        }))
    }

    /// Send `request` and wait for its answer. There is none for a plugin
    /// whose process is gone when it is deactivated, or had to be killed for
    /// that.
    pub fn invoke(
        &self,
        request: &ProcessInvocationRequest,
    ) -> Result<Option<ProcessInvocationResponse>> {
        if Purpose::of(request) == Purpose::Deactivate
            && self.0.interrupt.stop(self.0.limits.stopping)
        {
            warn!(
                plugin_id = self.0.program.plugin_id,
                "process plugin is still busy while it stops; its worker is killed"
            );
        }
        let mut state = lock(&self.0.state);
        let result = self.0.invoke(&mut state, request);
        if state.activation.is_some() && !state.supervised {
            state.supervised = true;
            let shared = Arc::downgrade(&self.0);
            let wake = Arc::clone(&self.0.wake);
            thread::spawn(move || supervise(&shared, &wake));
        }
        let ended = state.process.is_none();
        drop(state);
        if ended {
            self.0.wake.signal();
        }
        result
    }

    /// Run `look` on the current process, if there is one.
    #[cfg(all(test, unix))]
    pub fn with_child<R>(&self, look: impl FnOnce(&mut Child) -> R) -> Option<R> {
        lock(&self.0.state)
            .process
            .as_mut()
            .map(|process| look(&mut process.child))
    }
}

/// Keep an activated plugin's worker running until the plugin is deactivated
/// or gone.
fn supervise(shared: &Weak<Shared>, wake: &Wake) {
    while let Some(wait) = shared.upgrade().and_then(|shared| shared.tend()) {
        wake.wait(wait);
    }
}

impl Drop for Shared {
    fn drop(&mut self) {
        self.wake.signal();
    }
}

impl Shared {
    fn invoke(
        &self,
        state: &mut State,
        request: &ProcessInvocationRequest,
    ) -> Result<Option<ProcessInvocationResponse>> {
        let purpose = Purpose::of(request);
        match purpose {
            Purpose::Activate => self.interrupt.resume(),
            Purpose::Serve if self.interrupt.stopping() => {
                return Err(PluginError::ServiceProtocol {
                    details: Failure::Stopping.to_string(),
                });
            }
            Purpose::Deactivate | Purpose::Serve => {}
        }
        if purpose != Purpose::Serve {
            // Nothing restarts it from here on, unless it is activated.
            state.activation = None;
        }
        if purpose == Purpose::Deactivate && !state.runs() {
            debug!(
                plugin_id = self.program.plugin_id,
                "process plugin has no worker to deactivate"
            );
            state.process = None;
            return Ok(None);
        }
        let frame = encode_process_invocation_request(request)?;
        let interrupt = (purpose != Purpose::Deactivate).then_some(&self.interrupt);
        let mut retried = false;
        loop {
            let process = self.running(state)?;
            let answer = process.exchange(
                &frame,
                invocation_id(request),
                self.limits.answer,
                interrupt,
            );
            let failure = match answer {
                Ok(response) => {
                    process.served |= purpose == Purpose::Serve;
                    if purpose == Purpose::Activate && refused(&response).is_none() {
                        state.activation = Some(kept_activation(request));
                    }
                    if purpose == Purpose::Deactivate {
                        // It has nothing left to do.
                        state.process = None;
                    }
                    return Ok(Some(response));
                }
                Err(failure) => failure,
            };
            let undelivered = matches!(failure, Failure::Undelivered(_));
            let error = self.fail(state, &failure);
            if undelivered && purpose == Purpose::Deactivate {
                return Ok(None);
            }
            if !undelivered || retried {
                return Err(error);
            }
            retried = true;
            self.metrics
                .persistent_retries
                .fetch_add(1, Ordering::Relaxed);
            warn!(
                plugin_id = self.program.plugin_id,
                command = self.program.command,
                error = %error,
                metrics = ?self.metrics.snapshot(),
                "[bmux-runtime-fault-json]{{\"kind\":\"persistent-retry\"}} [bmux-runtime-fault:persistent-retry] persistent process worker write failed; recycling worker"
            );
        }
    }

    /// The running process, started (and activated) when there is none.
    fn running<'a>(&self, state: &'a mut State) -> Result<&'a mut WorkerProcess> {
        if !state.runs() {
            if state.process.is_some() {
                let _ = self.fail(state, &Failure::Exited);
            }
            state.backoff.check()?;
            match WorkerProcess::start(&self.program, &self.publisher, &self.wake) {
                Ok(process) => state.process = Some(process),
                Err(error) => {
                    state.backoff.failed(false, &self.limits);
                    return Err(error);
                }
            }
            self.reactivate(state)?;
        }
        state
            .process
            .as_mut()
            .ok_or_else(|| PluginError::ServiceProtocol {
                details: "persistent process worker unavailable".to_string(),
            })
    }

    /// Activate a new process of an active plugin, as the host did the first.
    fn reactivate(&self, state: &mut State) -> Result<()> {
        let (Some(activation), Some(process)) = (&mut state.activation, &state.process) else {
            return Ok(());
        };
        if let ProcessInvocationRequest::Lifecycle { invocation_id, .. } = activation {
            *invocation_id = PluginInvocationId::new();
        }
        let frame = encode_process_invocation_request(activation)?;
        let answer = process.exchange(
            &frame,
            invocation_id(activation),
            self.limits.answer,
            Some(&self.interrupt),
        );
        let failure = match answer {
            Ok(response) => match refused(&response) {
                None => return Ok(()),
                Some(reason) => Failure::Refused(reason),
            },
            Err(failure) => failure,
        };
        let error = self.fail(state, &failure);
        // Not active, it is of no use, whatever went wrong.
        state.drop_process(&self.limits);
        Err(error)
    }

    /// The error for `failure`, after dropping the process if that ended its
    /// usefulness.
    fn fail(&self, state: &mut State, failure: &Failure) -> PluginError {
        let Some(process) = &state.process else {
            return PluginError::ServiceProtocol {
                details: failure.to_string(),
            };
        };
        if matches!(
            failure,
            Failure::Undelivered(_) | Failure::Unanswered(_) | Failure::Exited
        ) {
            process.settle();
        }
        let stderr = process.stderr.latest();
        let error = match failure {
            Failure::TimedOut(what) => PluginError::ProcessPluginTimeout {
                plugin_id: self.program.plugin_id.clone(),
                command: self.program.command.clone(),
                timeout_ms: Box::new(self.limits.answer.as_millis()),
                details: format!("{what}; stderr: {}", summarize_stderr(stderr.as_bytes())),
            },
            _ => PluginError::ServiceProtocol {
                details: format!("{failure}{}", summarize_stderr_suffix(stderr.as_bytes())),
            },
        };
        self.report(failure, &error);
        // An answer that means nothing still had its bounds: the next frame
        // can be read. And a request that was not begun left the process as it
        // was.
        if !matches!(failure, Failure::Undecodable(_) | Failure::Stopping) {
            state.drop_process(&self.limits);
        }
        error
    }

    /// Count and log what happened to the worker, with the markers
    /// `perf-tools` looks for.
    fn report(&self, failure: &Failure, error: &PluginError) {
        match failure {
            Failure::TimedOut(_) => {
                self.metrics
                    .persistent_timeouts
                    .fetch_add(1, Ordering::Relaxed);
                warn!(
                    plugin_id = self.program.plugin_id,
                    command = self.program.command,
                    error = %error,
                    metrics = ?self.metrics.snapshot(),
                    "[bmux-runtime-fault-json]{{\"kind\":\"persistent-timeout\"}} [bmux-runtime-fault:persistent-timeout] persistent process worker read timed out; recycling worker"
                );
            }
            Failure::Exited | Failure::Unanswered(_) => {
                self.metrics
                    .persistent_respawns
                    .fetch_add(1, Ordering::Relaxed);
                warn!(
                    plugin_id = self.program.plugin_id,
                    command = self.program.command,
                    error = %error,
                    metrics = ?self.metrics.snapshot(),
                    "[bmux-runtime-fault-json]{{\"kind\":\"persistent-respawn\"}} [bmux-runtime-fault:persistent-respawn] persistent process worker exited; respawning"
                );
            }
            // The caller logs these: it knows whether it tries again.
            Failure::Undelivered(_)
            | Failure::Undecodable(_)
            | Failure::Refused(_)
            | Failure::Stopping
            | Failure::Interrupted => {}
        }
    }

    /// Replace a worker that ended. Returns when to look again, or `None`
    /// when the plugin is no longer active.
    fn tend(&self) -> Option<Duration> {
        let mut state = match self.state.try_lock() {
            Ok(state) => state,
            Err(TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
            // An invocation has the worker. It wakes the supervisor if the
            // worker is gone afterwards.
            Err(TryLockError::WouldBlock) => return Some(CHECK_INTERVAL),
        };
        if state.activation.is_none() || self.interrupt.stopping() {
            state.supervised = false;
            return None;
        }
        if state.runs() {
            return Some(CHECK_INTERVAL);
        }
        // The end of a process found here is not counted yet, so its delay is
        // not known: `running` counts it first.
        if state.process.is_some() || state.backoff.wait().is_zero() {
            match self.running(&mut state) {
                Ok(_) => {
                    info!(
                        plugin_id = self.program.plugin_id,
                        "process plugin worker started again"
                    );
                    return Some(CHECK_INTERVAL);
                }
                Err(error) => warn!(
                    plugin_id = self.program.plugin_id,
                    error = %error,
                    "process plugin worker did not start again"
                ),
            }
        }
        Some(state.backoff.wait())
    }
}

impl State {
    /// Whether there is a process that can take a request.
    fn runs(&mut self) -> bool {
        self.process.as_mut().is_some_and(WorkerProcess::runs)
    }

    fn drop_process(&mut self, limits: &Limits) {
        if let Some(process) = self.process.take() {
            let settled = process.served || process.started.elapsed() >= limits.settled_after;
            drop(process);
            self.backoff.failed(settled, limits);
        }
    }
}

/// The activation to repeat: its data, without this invocation's authority.
pub(super) fn kept_activation(request: &ProcessInvocationRequest) -> ProcessInvocationRequest {
    let mut request = request.clone();
    if let ProcessInvocationRequest::Lifecycle { context, .. } = &mut request {
        context.host_kernel_bridge = None;
        context.host_service_port = None;
    }
    request
}

/// Why a lifecycle answer is not a success, if it is not.
pub(super) fn refused(response: &ProcessInvocationResponse) -> Option<String> {
    match response {
        ProcessInvocationResponse::Lifecycle { status: 0, .. }
        | ProcessInvocationResponse::Error {
            status: Some(0), ..
        } => None,
        ProcessInvocationResponse::Lifecycle { status, .. } => Some(format!("status {status}")),
        ProcessInvocationResponse::Error { details, .. } => Some(details.clone()),
        other => Some(format!("unexpected answer {other:?}")),
    }
}

pub(super) const fn invocation_id(request: &ProcessInvocationRequest) -> &PluginInvocationId {
    match request {
        ProcessInvocationRequest::Command { invocation_id, .. }
        | ProcessInvocationRequest::Lifecycle { invocation_id, .. }
        | ProcessInvocationRequest::Event { invocation_id, .. }
        | ProcessInvocationRequest::Service { invocation_id, .. } => invocation_id,
    }
}

/// Why a request has no answer.
#[derive(Debug, switchy_error_derive::Error)]
enum Failure {
    /// The process did not get the whole request, so nothing came of it.
    #[error("failed writing persistent process request frame: {0}")]
    Undelivered(String),
    #[error("persistent process worker timed out: {0}")]
    TimedOut(&'static str),
    #[error("persistent process worker ended without answering: {0}")]
    Unanswered(String),
    #[error("persistent process worker exited between requests")]
    Exited,
    #[error("failed decoding persistent process response frame: {0}")]
    Undecodable(String),
    #[error("persistent process worker did not activate: {0}")]
    Refused(String),
    /// The request was not begun.
    #[error("the plugin is stopping")]
    Stopping,
    #[error("the plugin was stopped before its worker answered")]
    Interrupted,
}

/// What an exchange waits for.
#[derive(Debug)]
enum Step {
    /// Whether the process got the whole request.
    Written(std::io::Result<()>),
    Answered(Answer),
    Interrupted,
}

/// A whole request frame, and where to say how writing it went.
type Outgoing = (Vec<u8>, mpsc::Sender<Step>);

/// One worker process, killed when dropped.
#[derive(Debug)]
struct WorkerProcess {
    child: Child,
    /// To the thread that writes its stdin: a write blocks for as long as the
    /// process does not read.
    requests: mpsc::Sender<Outgoing>,
    answers: Arc<Answers>,
    stderr: Arc<StderrTail>,
    started: Instant,
    /// Whether it answered anything besides its activation.
    served: bool,
}

impl WorkerProcess {
    fn start(
        program: &Program,
        publisher: &Arc<ProcessPublisher>,
        wake: &Arc<Wake>,
    ) -> Result<Self> {
        let (child, stdin, stdout, stderr) = program.spawn(PROCESS_RUNTIME_TRANSPORT_STDIO_V1)?;
        let (requests, outgoing) = mpsc::channel();
        thread::spawn(move || write_requests(stdin, &outgoing));
        let answers = Arc::new(Answers::default());
        let reading = Arc::clone(&answers);
        let (publisher, wake) = (Arc::clone(publisher), Arc::clone(wake));
        let plugin_id = program.plugin_id.clone();
        thread::spawn(move || {
            reading.read(stdout, &plugin_id, &publisher);
            wake.signal();
        });
        let tail = Arc::new(StderrTail::default());
        let following = Arc::clone(&tail);
        let plugin_id = program.plugin_id.clone();
        thread::spawn(move || following.follow(stderr, &plugin_id));
        Ok(Self {
            child,
            requests,
            answers,
            stderr: tail,
            started: Instant::now(),
            served: false,
        })
    }

    fn runs(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None)) && lock(&self.answers.state).ended.is_none()
    }

    /// Send one request and wait for its answer, both within `limit` and until
    /// `interrupt` ends it.
    fn exchange(
        &self,
        frame: &[u8],
        id: &PluginInvocationId,
        limit: Duration,
        interrupt: Option<&Interrupt>,
    ) -> Answer {
        let deadline = Instant::now() + limit;
        let (sender, steps) = mpsc::channel();
        let _interruptible = interrupt
            .map(|interrupt| interrupt.begin(sender.clone()))
            .transpose()?;
        self.answers
            .expect(id, sender.clone())
            .map_err(Failure::Undelivered)?;
        self.requests
            .send((frame.to_vec(), sender))
            .map_err(|_| Failure::Undelivered("its stdin is closed".to_string()))?;
        let (mut written, mut answered) = (false, None);
        loop {
            match steps.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                Ok(Step::Written(Ok(()))) => written = true,
                Ok(Step::Written(Err(error))) => {
                    return Err(Failure::Undelivered(error.to_string()));
                }
                // Whether it got the request decides what a missing answer
                // means, so that is waited for too.
                Ok(Step::Answered(answer)) => answered = Some(answer),
                Ok(Step::Interrupted) => return Err(Failure::Interrupted),
                Err(_) if written => return Err(Failure::TimedOut("it did not answer")),
                Err(_) => return Err(Failure::TimedOut("it did not take the request")),
            }
            if written && let Some(answer) = answered.take() {
                return answer;
            }
        }
    }

    /// Wait shortly for the last output of a process that ended.
    fn settle(&self) {
        let deadline = Instant::now() + LAST_OUTPUT_WAIT;
        let left = || deadline.saturating_duration_since(Instant::now());
        let answers = &self.answers;
        drop(
            answers
                .changed
                .wait_timeout_while(lock(&answers.state), left(), |state| state.ended.is_none()),
        );
        self.stderr.settle(left());
    }
}

impl Drop for WorkerProcess {
    fn drop(&mut self) {
        // What it still has to say must not overwrite its successor's.
        lock(&self.answers.state).retired = true;
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Write requests until the process stops reading or is dropped.
fn write_requests(mut stdin: ChildStdin, requests: &mpsc::Receiver<Outgoing>) {
    while let Ok((frame, report)) = requests.recv() {
        let written = stdin.write_all(&frame).and_then(|()| stdin.flush());
        let failed = written.is_err();
        let _ = report.send(Step::Written(written));
        if failed {
            return;
        }
    }
}

type Answer = std::result::Result<ProcessInvocationResponse, Failure>;

/// What a process writes to its stdout: publications for the event bus and
/// answers for the invocation that waits.
#[derive(Debug, Default)]
struct Answers {
    state: Mutex<AnswersState>,
    changed: Condvar,
}

#[derive(Debug, Default)]
struct AnswersState {
    /// The invocation under way. One at most: the plugin serves one at a time.
    waiting: Option<(PluginInvocationId, mpsc::Sender<Step>)>,
    /// Why nothing more comes, once that is so.
    ended: Option<String>,
    /// Whether the process was dropped.
    retired: bool,
}

impl Answers {
    /// Send the answer to `id` to `waiting` from now on, and no earlier one.
    fn expect(
        &self,
        id: &PluginInvocationId,
        waiting: mpsc::Sender<Step>,
    ) -> std::result::Result<(), String> {
        let mut state = lock(&self.state);
        if let Some(reason) = &state.ended {
            return Err(reason.clone());
        }
        state.waiting = Some((id.clone(), waiting));
        drop(state);
        Ok(())
    }

    /// Read `stdout` to its end. Publications are applied as they arrive, also
    /// between invocations: a long-running plugin publishes on its own.
    fn read(&self, stdout: ChildStdout, plugin_id: &str, publisher: &ProcessPublisher) {
        let mut reader = BufReader::new(stdout);
        let end = loop {
            let frame = match read_framed_payload(&mut reader) {
                Ok(frame) => frame,
                Err(error) => break error.to_string(),
            };
            let mut state = lock(&self.state);
            if state.retired {
                return;
            }
            match decode_process_invocation_response(&frame) {
                Ok(ProcessInvocationResponse::Publish {
                    kind,
                    state: retained,
                    payload,
                    ..
                }) => publisher.publish(plugin_id, &kind, retained, &payload),
                Ok(answer) => state.take(plugin_id, answer),
                Err(error) => {
                    if let Some((_, waiting)) = state.waiting.take() {
                        let _ = waiting
                            .send(Step::Answered(Err(Failure::Undecodable(error.to_string()))));
                    } else {
                        warn!(plugin_id, %error, "process plugin wrote an unknown frame");
                    }
                }
            }
        };
        let mut state = lock(&self.state);
        if let Some((_, waiting)) = state.waiting.take() {
            let _ = waiting.send(Step::Answered(Err(Failure::Unanswered(end.clone()))));
        }
        state.ended = Some(end);
        drop(state);
        self.changed.notify_all();
    }
}

impl AnswersState {
    /// Hand `answer` to the invocation it belongs to.
    fn take(&mut self, plugin_id: &str, answer: ProcessInvocationResponse) {
        let id = match &answer {
            ProcessInvocationResponse::Command { invocation_id, .. }
            | ProcessInvocationResponse::Lifecycle { invocation_id, .. }
            | ProcessInvocationResponse::Event { invocation_id, .. }
            | ProcessInvocationResponse::Service { invocation_id, .. } => Some(invocation_id),
            // Without an id, an error is about a request the plugin could not
            // read, which is the only one there is.
            ProcessInvocationResponse::Error { invocation_id, .. } => invocation_id.as_ref(),
            ProcessInvocationResponse::Publish { .. } => return,
        };
        let awaited = self
            .waiting
            .take_if(|(waiting, _)| id.is_none_or(|id| id == waiting));
        if let Some((_, waiting)) = awaited {
            let _ = waiting.send(Step::Answered(Ok(answer)));
        } else {
            warn!(
                plugin_id,
                invocation_id = id.map_or("", PluginInvocationId::as_str),
                "process plugin answered an invocation nobody waits for; dropped"
            );
        }
    }
}

/// The latest of what a process wrote to stderr.
#[derive(Debug, Default)]
pub(super) struct StderrTail {
    state: Mutex<StderrState>,
    changed: Condvar,
}

#[derive(Debug, Default)]
struct StderrState {
    lines: VecDeque<String>,
    bytes: usize,
    closed: bool,
}

impl StderrTail {
    /// Log every line of `stderr` as it comes.
    pub fn follow(&self, stderr: ChildStderr, plugin_id: &str) {
        let mut reader = BufReader::new(stderr);
        loop {
            let mut line = Vec::new();
            let read = reader
                .by_ref()
                .take(STDERR_LINE_BYTES)
                .read_until(b'\n', &mut line);
            if !matches!(read, Ok(1..)) {
                break;
            }
            let line = String::from_utf8_lossy(&line).trim_end().to_string();
            if !line.is_empty() {
                info!(plugin_id, "process plugin stderr: {line}");
                lock(&self.state).push(line);
            }
        }
        lock(&self.state).closed = true;
        self.changed.notify_all();
    }

    /// Wait at most `limit` for the end of it.
    pub fn settle(&self, limit: Duration) {
        drop(
            self.changed
                .wait_timeout_while(lock(&self.state), limit, |state| !state.closed),
        );
    }

    pub fn latest(&self) -> String {
        let lines: Vec<String> = lock(&self.state).lines.iter().cloned().collect();
        lines.join("\n")
    }
}

impl StderrState {
    fn push(&mut self, line: String) {
        self.bytes += line.len();
        self.lines.push_back(line);
        while self.bytes > STDERR_TAIL_BYTES
            && let Some(oldest) = self.lines.pop_front()
        {
            self.bytes -= oldest.len();
        }
    }
}

/// The next frame on a worker's stdout, waiting for it.
fn read_framed_payload(reader: &mut BufReader<ChildStdout>) -> std::io::Result<Vec<u8>> {
    let mut frame = vec![0_u8; 12];
    reader.read_exact(&mut frame)?;
    if &frame[..8] != bmux_plugin_sdk::PROCESS_RUNTIME_MAGIC_V1 {
        return Err(std::io::Error::new(
            ErrorKind::InvalidData,
            "invalid process frame magic",
        ));
    }
    let payload_len = u32::from_be_bytes([frame[8], frame[9], frame[10], frame[11]]) as usize;
    frame.resize(12 + payload_len, 0);
    reader.read_exact(&mut frame[12..])?;
    Ok(frame)
}

#[cfg(all(test, unix))]
#[path = "process_worker_tests.rs"]
pub(super) mod tests;
