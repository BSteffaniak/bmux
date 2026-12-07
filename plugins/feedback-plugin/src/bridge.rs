//! The connection to Bcode's session bridge, on plug-rt.
//!
//! `bcode_session_bridge`'s client reads its connection on a task it starts with
//! `tokio::spawn`, and `bcode_session_bridge_runtime` starts an installed Bcode's bridge with
//! `tokio::process`: both need a Tokio runtime in the image that calls them, which a dynamic
//! library does not have. This module speaks the same versioned line protocol, with the wire
//! types of `bcode_session_bridge::models`, reading the connection on a plug-rt task and
//! starting the installed bridge as a plug-rt child process, so it works in both packaging
//! modes. Runtime selection is still Bcode's own ([`bcode_session_bridge_runtime::resolve`]).
//!
//! A Bcode embedded in the bmux server (bundled builds with `embedded-bcode`) serves its bridge
//! in-process and hands back Bcode's own client; requests to it go through that client.

use std::collections::{BTreeMap, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use bcode_session_bridge::FeedbackSubmission;
use bcode_session_bridge::models::bcode_feedback_models::{
    AttachFeedbackRequest, FeedbackId, FeedbackItem, RecordFeedbackRequest,
};
use bcode_session_bridge::models::{
    BridgeEvent, BridgeFrame, BridgeRequest, BridgeResponse, BridgeResult, ClientFrame,
    ToolDescriptor, ToolOutcome, VersionRange,
};
use bcode_session_bridge_runtime::{RuntimeOptions, Selection};
use bmux_plugin_sdk::rt;
use switchy_async::io::{
    AsyncBufReadExt as _, AsyncRead, AsyncWrite, AsyncWriteExt as _, BufReader,
};
use switchy_async::sync::{mpsc, oneshot};

/// Events buffered before the reader waits for the worker.
const EVENT_BUFFER: usize = 256;
/// How long a bridge that closed while starting gets to finish writing its diagnostics.
const STARTUP_STDERR_WAIT: Duration = Duration::from_secs(2);
/// Most of a failed bridge's last diagnostic lines kept to explain it.
const STARTUP_STDERR_LINES: usize = 20;

/// A failed bridge request: the bridge's stable code when it rejected the request, and a
/// message for people.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestError {
    code: Option<String>,
    message: String,
}

impl RequestError {
    fn closed() -> Self {
        Self {
            code: None,
            message: "the Bcode session bridge closed".to_owned(),
        }
    }

    fn unexpected() -> Self {
        Self {
            code: None,
            message: "the Bcode session bridge sent an unexpected response".to_owned(),
        }
    }

    fn write(error: &std::io::Error) -> Self {
        Self {
            code: None,
            message: format!("could not write to the Bcode session bridge: {error}"),
        }
    }

    /// The bridge's stable error code, when the bridge rejected the request; `None` when the
    /// transport failed.
    #[must_use]
    pub fn code(&self) -> Option<&str> {
        self.code.as_deref()
    }
}

impl std::fmt::Display for RequestError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl From<bcode_session_bridge::models::BridgeError> for RequestError {
    fn from(error: bcode_session_bridge::models::BridgeError) -> Self {
        Self {
            message: error.to_string(),
            code: Some(error.code),
        }
    }
}

impl From<bcode_session_bridge::BridgeClientError> for RequestError {
    fn from(error: bcode_session_bridge::BridgeClientError) -> Self {
        Self {
            code: error.code().map(str::to_owned),
            message: error.to_string(),
        }
    }
}

type Routes = Arc<Mutex<BTreeMap<u64, oneshot::Sender<BridgeResult>>>>;
type Writer = Box<dyn AsyncWrite + Send + Unpin>;

/// A connection this module reads and writes itself.
struct Driven {
    writer: switchy_async::sync::Mutex<Option<Writer>>,
    routes: Routes,
    next_id: AtomicU64,
    reader: rt::JoinHandle<()>,
    /// The installed bridge process, killed when the connection is dropped.
    _process: Option<rt::process::Child>,
}

impl Drop for Driven {
    fn drop(&mut self) {
        self.reader.abort();
    }
}

#[derive(Clone)]
enum Link {
    Driven(Arc<Driven>),
    /// An embedded Bcode's in-process bridge, through Bcode's own client.
    Bcode(bcode_session_bridge::BridgeClient),
}

/// A connected, version-negotiated session bridge. Cloning shares the connection.
#[derive(Clone)]
pub struct Bridge {
    link: Link,
}

enum EventSource {
    Driven(mpsc::BoundedReceiver<BridgeEvent>),
    Bcode(bcode_session_bridge::BridgeEvents),
}

/// Unsolicited events from the bridge, in arrival order. Ends when the bridge closes.
pub struct Events(EventSource);

impl Events {
    /// The next event, or `None` once the bridge closed.
    pub async fn recv(&mut self) -> Option<BridgeEvent> {
        match &mut self.0 {
            EventSource::Driven(receiver) => receiver.recv().await,
            EventSource::Bcode(events) => events.recv().await,
        }
    }
}

/// A connected bridge and the Bcode serving it.
pub struct Attached {
    pub bridge: Bridge,
    pub events: Events,
    /// Which Bcode serves, such as "installed Bcode".
    pub runtime: &'static str,
    /// Why it was chosen, such as "`BCODE_BIN` names it".
    pub reason: String,
}

/// Choose the Bcode for `options` and connect to its session bridge.
///
/// # Errors
/// A message saying what to do: no usable Bcode, a version mismatch, or a bridge that failed
/// to start or answer.
pub async fn attach(options: &RuntimeOptions) -> Result<Attached, String> {
    let selection = bcode_session_bridge_runtime::resolve(
        options.mode,
        options.auto_preference,
        &options.named,
        options.embedded.is_some(),
        &options.naming_hint,
    )
    .map_err(|error| error.to_string())?;
    match selection {
        Selection::Installed { executable, reason } => {
            let (bridge, events) = start_installed(options, &executable).await?;
            Ok(Attached {
                bridge,
                events,
                runtime: "installed Bcode",
                reason,
            })
        }
        Selection::Embedded { reason } => {
            let embedded = options.embedded.as_ref().ok_or_else(|| {
                format!(
                    "This {} has no embedded Bcode: install Bcode, or use the installed runtime.",
                    options.app
                )
            })?;
            let attached = embedded
                .attach(options)
                .await
                .map_err(|error| error.to_string())?;
            Ok(Attached {
                bridge: Bridge {
                    link: Link::Bcode(attached.client),
                },
                events: Events(EventSource::Bcode(attached.events)),
                runtime: "embedded Bcode",
                reason,
            })
        }
    }
}

/// Start `executable session-bridge --stdio` without the private environment, as a plug-rt
/// child process, and negotiate. Its diagnostics go to the log, and its last lines explain a
/// bridge that closes while starting.
async fn start_installed(
    options: &RuntimeOptions,
    executable: &Path,
) -> Result<(Bridge, Events), String> {
    let mut command = rt::process::Command::new(executable);
    command
        .args(["session-bridge", "--stdio"])
        .stdin(rt::process::Stdio::piped())
        .stdout(rt::process::Stdio::piped())
        .stderr(rt::process::Stdio::piped())
        .kill_on_drop(true);
    for name in &options.private_env {
        command.env_remove(name);
    }
    command.envs(&options.env);
    if let Some(directory) = &options.directory {
        command.current_dir(directory);
    }
    let mut child = command
        .spawn()
        .map_err(|error| format!("Could not start Bcode ({}): {error}", executable.display()))?;
    let (Some(stdin), Some(stdout), Some(stderr)) =
        (child.stdin.take(), child.stdout.take(), child.stderr.take())
    else {
        return Err("Bcode's session bridge has no pipes".to_owned());
    };
    let recent = Arc::new(Mutex::new(VecDeque::new()));
    let diagnostics = rt::spawn_named("feedback-bcode-stderr", {
        let recent = Arc::clone(&recent);
        async move {
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                switchy_log::info!(%line, "bmux.feedback: Bcode session bridge");
                let mut recent = recent.lock().unwrap_or_else(PoisonError::into_inner);
                if recent.len() == STARTUP_STDERR_LINES {
                    recent.pop_front();
                }
                recent.push_back(line);
            }
        }
    });
    match connect(stdout, stdin, Some(child), &options.app, options.versions).await {
        Ok(connected) => Ok(connected),
        Err(error) if error.code() == Some("version_mismatch") => Err(format!(
            "{} cannot use this Bcode ({}). Update whichever side the message names.",
            options.app,
            error.message.replace("the application", &options.app)
        )),
        Err(error) => {
            let _ = rt::time::timeout(STARTUP_STDERR_WAIT, diagnostics).await;
            let mut recent = recent.lock().unwrap_or_else(PoisonError::into_inner);
            Err(explain_startup_failure(
                &format!("Could not start Bcode's session bridge: {error}"),
                executable,
                recent.make_contiguous(),
                options,
            ))
        }
    }
}

/// Why a bridge `executable` closed before it answered, from its last `diagnostics`: a Bcode
/// too old to have the bridge says so, and anything else carries its last words.
fn explain_startup_failure(
    error: &str,
    executable: &Path,
    diagnostics: &[String],
    options: &RuntimeOptions,
) -> String {
    if diagnostics
        .iter()
        .any(|line| line.contains("unrecognized subcommand"))
    {
        return format!(
            "The Bcode at {} is too old for {}: it has no session bridge. Update it, or name a \
             newer Bcode with {}.",
            executable.display(),
            options.app,
            options.naming_hint
        );
    }
    diagnostics
        .iter()
        .rev()
        .find(|line| !line.trim().is_empty())
        .map_or_else(
            || error.to_owned(),
            |last| format!("{error} ({}: {})", executable.display(), last.trim()),
        )
}

/// Speak the bridge protocol over `reader`/`writer` and negotiate a version in `versions`.
async fn connect<R, W>(
    reader: R,
    writer: W,
    process: Option<rt::process::Child>,
    client_name: &str,
    versions: VersionRange,
) -> Result<(Bridge, Events), RequestError>
where
    R: AsyncRead + Send + Unpin + 'static,
    W: AsyncWrite + Send + Unpin + 'static,
{
    let routes = Routes::default();
    let (events, receiver) = mpsc::channel(EVENT_BUFFER);
    let reader = rt::spawn_named(
        "feedback-bcode-bridge",
        read_frames(reader, Arc::clone(&routes), events),
    );
    let driven = Arc::new(Driven {
        writer: switchy_async::sync::Mutex::new(Some(Box::new(writer))),
        routes,
        next_id: AtomicU64::new(1),
        reader,
        _process: process,
    });
    let response = send(
        &driven,
        BridgeRequest::Hello {
            client_name: client_name.to_owned(),
            versions,
        },
    )
    .await?;
    let BridgeResponse::Hello(_) = response else {
        return Err(RequestError::unexpected());
    };
    Ok((
        Bridge {
            link: Link::Driven(driven),
        },
        Events(EventSource::Driven(receiver)),
    ))
}

async fn send(driven: &Driven, request: BridgeRequest) -> Result<BridgeResponse, RequestError> {
    let id = driven.next_id.fetch_add(1, Ordering::Relaxed);
    let mut line = serde_json::to_vec(&ClientFrame { id, request })
        .map_err(|error| RequestError::write(&std::io::Error::other(error)))?;
    line.push(b'\n');
    let (route, response) = oneshot::channel();
    driven
        .routes
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(id, route);
    let written = {
        let mut writer = driven.writer.lock().await;
        match writer.as_mut() {
            Some(writer) => match writer.write_all(&line).await {
                Ok(()) => writer.flush().await,
                Err(error) => Err(error),
            },
            None => Err(std::io::Error::from(std::io::ErrorKind::BrokenPipe)),
        }
    };
    if let Err(error) = written {
        driven
            .routes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&id);
        return Err(if error.kind() == std::io::ErrorKind::BrokenPipe {
            RequestError::closed()
        } else {
            RequestError::write(&error)
        });
    }
    match response.await.map_err(|_| RequestError::closed())? {
        BridgeResult::Ok(response) => Ok(*response),
        BridgeResult::Error(error) => Err(error.into()),
    }
}

/// Route responses to their requests and forward events. Lines this version cannot decode are
/// skipped rather than ending the connection.
async fn read_frames<R>(reader: R, routes: Routes, events: mpsc::BoundedSender<BridgeEvent>)
where
    R: AsyncRead + Unpin,
{
    let mut lines = BufReader::new(reader).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        match serde_json::from_str::<BridgeFrame>(&line) {
            Ok(BridgeFrame::Response { id, result }) => {
                let route = routes
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .remove(&id);
                if let Some(route) = route {
                    let _ = route.send(result);
                }
            }
            // A worker that dropped its event stream still gets its responses.
            Ok(BridgeFrame::Event { event }) => {
                let _ = events.send(event).await;
            }
            Err(_) => {}
        }
    }
    // Dropping the routes fails every waiting request as closed.
    routes
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clear();
}

impl Bridge {
    async fn request(&self, request: BridgeRequest) -> Result<BridgeResponse, RequestError> {
        match &self.link {
            Link::Driven(driven) => send(driven, request).await,
            Link::Bcode(client) => client.request(request).await.map_err(Into::into),
        }
    }

    /// Register this application's tools under `provider_id`, replacing earlier ones.
    /// Invocations arrive as [`BridgeEvent::ToolInvoke`].
    ///
    /// # Errors
    /// Bcode's refusal or a transport failure.
    pub async fn register_tools(
        &self,
        provider_id: &str,
        tools: Vec<ToolDescriptor>,
    ) -> Result<(), RequestError> {
        match self
            .request(BridgeRequest::RegisterTools {
                provider_id: provider_id.to_owned(),
                tools,
                profiles: Vec::new(),
            })
            .await?
        {
            BridgeResponse::ToolsRegistered { .. } => Ok(()),
            _ => Err(RequestError::unexpected()),
        }
    }

    /// Answer a tool invocation.
    ///
    /// # Errors
    /// The bridge's rejection, such as a second answer, or a transport failure.
    pub async fn tool_result(
        &self,
        invocation_id: &str,
        outcome: ToolOutcome,
    ) -> Result<(), RequestError> {
        match self
            .request(BridgeRequest::ToolResult {
                invocation_id: invocation_id.to_owned(),
                outcome,
            })
            .await?
        {
            BridgeResponse::Done => Ok(()),
            _ => Err(RequestError::unexpected()),
        }
    }

    /// Record feedback and start its triage, claiming the intake session for this
    /// application's tools.
    ///
    /// # Errors
    /// The bridge's rejection, or a transport failure.
    pub async fn feedback_submit(
        &self,
        item: RecordFeedbackRequest,
        instructions: Option<String>,
    ) -> Result<FeedbackSubmission, RequestError> {
        match self
            .request(BridgeRequest::FeedbackSubmit {
                item,
                instructions,
                claim: true,
                skip_triage: false,
            })
            .await?
        {
            BridgeResponse::FeedbackSubmitted {
                item,
                intake,
                triage_error,
            } => Ok(FeedbackSubmission {
                item,
                intake,
                triage_error,
            }),
            _ => Err(RequestError::unexpected()),
        }
    }

    /// Read one feedback item.
    ///
    /// # Errors
    /// `not_found`, or a transport failure.
    pub async fn feedback_get(&self, id: FeedbackId) -> Result<FeedbackItem, RequestError> {
        self.feedback_item(BridgeRequest::FeedbackGet { id }).await
    }

    /// Copy a file or directory into a feedback item.
    ///
    /// # Errors
    /// `attachment_rejected`, `not_found`, or a transport failure.
    pub async fn feedback_attach(
        &self,
        attachment: AttachFeedbackRequest,
    ) -> Result<FeedbackItem, RequestError> {
        self.feedback_item(BridgeRequest::FeedbackAttach { attachment })
            .await
    }

    async fn feedback_item(&self, request: BridgeRequest) -> Result<FeedbackItem, RequestError> {
        match self.request(request).await? {
            BridgeResponse::Feedback { item } => Ok(item),
            _ => Err(RequestError::unexpected()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bcode_without_the_bridge_is_reported_as_too_old() {
        let options = RuntimeOptions {
            naming_hint: "`bcode`".into(),
            ..RuntimeOptions::new("bmux")
        };
        let message = explain_startup_failure(
            "closed",
            Path::new("/old/bcode"),
            &["error: unrecognized subcommand 'session-bridge'".into()],
            &options,
        );
        assert!(message.contains("too old for bmux"), "{message}");
        assert!(message.contains("`bcode`"), "{message}");
    }

    #[test]
    fn other_startup_failures_carry_the_bridge_s_last_words() {
        let message = explain_startup_failure(
            "closed",
            Path::new("/usr/bin/bcode"),
            &[
                "starting".into(),
                "config error: bad key".into(),
                "  ".into(),
            ],
            &RuntimeOptions::new("bmux"),
        );
        assert_eq!(message, "closed (/usr/bin/bcode: config error: bad key)");
    }

    /// Responses reach their requests by id, events arrive on the event stream, and a bridge
    /// that closes fails the requests still waiting.
    #[switchy_async::test]
    async fn requests_are_routed_and_a_closed_bridge_fails_them() {
        let (client_side, bridge_side) = switchy_async::io::duplex(64 * 1024);
        let (client_read, client_write) = switchy_async::io::split(client_side);
        let (bridge_read, mut bridge_write) = switchy_async::io::split(bridge_side);
        let bridge = rt::spawn(async move {
            let mut lines = BufReader::new(bridge_read).lines();
            let mut seen = Vec::new();
            while let Ok(Some(line)) = lines.next_line().await {
                let frame: ClientFrame = serde_json::from_str(&line).unwrap();
                let reply = match &frame.request {
                    BridgeRequest::Hello { .. } => serde_json::json!({
                        "frame": "response", "id": frame.id, "ok": {
                            "kind": "hello", "version": 3,
                            "bridge_versions": {"min": 1, "max": 3},
                            "bcode_version": "test",
                        },
                    }),
                    BridgeRequest::RegisterTools { .. } => {
                        let event = serde_json::json!({
                            "frame": "event",
                            "event": {"event": "tools_lost", "reason": "restarted"},
                        });
                        bridge_write
                            .write_all(format!("{event}\n").as_bytes())
                            .await
                            .unwrap();
                        serde_json::json!({
                            "frame": "response", "id": frame.id, "error": {
                                "code": "client_tools_rejected", "message": "no",
                            },
                        })
                    }
                    // The bridge closes without answering.
                    _ => break,
                };
                seen.push(frame.id);
                bridge_write
                    .write_all(format!("{reply}\n").as_bytes())
                    .await
                    .unwrap();
            }
            seen
        });
        let (client, mut events) = connect(
            client_read,
            client_write,
            None,
            "bmux",
            VersionRange::supported(),
        )
        .await
        .unwrap();
        let rejected = client.register_tools("bmux", Vec::new()).await.unwrap_err();
        assert_eq!(rejected.code(), Some("client_tools_rejected"));
        assert!(matches!(
            events.recv().await,
            Some(BridgeEvent::ToolsLost { .. })
        ));
        let closed = client.feedback_get(FeedbackId(1)).await.unwrap_err();
        assert_eq!(closed.code(), None);
        assert_eq!(bridge.await.unwrap(), [1, 2]);
    }
}
