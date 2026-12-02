//! Prompt host registration and async submission.
//!
//! The prompt **data types** are defined in [`bmux_plugin_sdk::prompt`].
//! This module adds the process-global host channel that connects prompt
//! callers (plugins, async tasks) to the attach loop.
//!
//! The attach loop registers itself as the host on startup via
//! [`register_host`].  Plugin code submits prompts via [`submit`] or the
//! async [`request`].

use std::error::Error;
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

use switchy_async::sync::{mpsc, oneshot};

pub use bmux_plugin_sdk::prompt::{
    PromptEvent, PromptField, PromptFormField, PromptFormFieldKind, PromptFormLayout,
    PromptFormSection, PromptFormValue, PromptOption, PromptPolicy, PromptRequest, PromptResponse,
    PromptSearchMatchMode, PromptValidation, PromptValue, PromptWidth,
};

// ── Host request envelope ────────────────────────────────────────────────────

#[derive(Debug)]
pub struct PromptHostRequest {
    pub request: PromptRequest,
    pub response_tx: oneshot::Sender<PromptResponse>,
    pub event_tx: Option<mpsc::UnboundedSender<PromptEvent>>,
}

// ── Error ────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum PromptSubmitError {
    HostUnavailable,
    HostDisconnected,
    Full,
    TooLarge,
    OwnerClosed,
}

impl fmt::Display for PromptSubmitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::HostUnavailable => f.write_str("prompt host unavailable"),
            Self::HostDisconnected => f.write_str("prompt host disconnected"),
            Self::Full => f.write_str("prompt queue full"),
            Self::TooLarge => f.write_str("prompt exceeds size bound"),
            Self::OwnerClosed => f.write_str("prompt owner closed"),
        }
    }
}

impl Error for PromptSubmitError {}

// ── Host registration ────────────────────────────────────────────────────────

#[derive(Clone)]
struct PromptHostRegistration {
    id: u64,
    sender: mpsc::UnboundedSender<PromptHostRequest>,
}

static HOST_REGISTRY: OnceLock<Mutex<Option<PromptHostRegistration>>> = OnceLock::new();
static HOST_REGISTRATION_SEQUENCE: AtomicU64 = AtomicU64::new(1);

fn host_registry() -> &'static Mutex<Option<PromptHostRegistration>> {
    HOST_REGISTRY.get_or_init(|| Mutex::new(None))
}

#[derive(Debug)]
pub struct PromptHostGuard {
    id: u64,
}

impl Drop for PromptHostGuard {
    fn drop(&mut self) {
        if let Ok(mut slot) = host_registry().lock()
            && slot
                .as_ref()
                .is_some_and(|registration| registration.id == self.id)
        {
            *slot = None;
        }
    }
}

/// Register the attach loop as the prompt host.
///
/// Only one host can be registered at a time.  Dropping the returned guard
/// unregisters the host.
pub fn register_host(sender: mpsc::UnboundedSender<PromptHostRequest>) -> PromptHostGuard {
    let id = HOST_REGISTRATION_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    if let Ok(mut slot) = host_registry().lock() {
        *slot = Some(PromptHostRegistration { id, sender });
    }
    PromptHostGuard { id }
}

/// Submit a prompt request and receive a oneshot receiver for the response.
///
/// # Errors
///
/// Returns [`PromptSubmitError::HostUnavailable`] if no host is registered,
/// or [`PromptSubmitError::HostDisconnected`] if the channel is closed.
pub fn submit(
    request: PromptRequest,
) -> std::result::Result<oneshot::Receiver<PromptResponse>, PromptSubmitError> {
    submit_inner(request, None)
}

/// Submit a prompt request and receive live prompt events.
///
/// # Errors
///
/// Returns [`PromptSubmitError::HostUnavailable`] if no host is registered,
/// or [`PromptSubmitError::HostDisconnected`] if the channel is closed.
pub fn submit_with_events(
    request: PromptRequest,
) -> std::result::Result<
    (
        oneshot::Receiver<PromptResponse>,
        mpsc::UnboundedReceiver<PromptEvent>,
    ),
    PromptSubmitError,
> {
    let (event_tx, event_rx) = mpsc::unbounded_channel();
    let response_rx = submit_inner(request, Some(event_tx))?;
    Ok((response_rx, event_rx))
}

fn submit_inner(
    request: PromptRequest,
    event_tx: Option<mpsc::UnboundedSender<PromptEvent>>,
) -> std::result::Result<oneshot::Receiver<PromptResponse>, PromptSubmitError> {
    let guard = host_registry()
        .lock()
        .map_err(|_| PromptSubmitError::HostDisconnected)?;
    let sender = guard
        .as_ref()
        .map(|registration| registration.sender.clone())
        .ok_or(PromptSubmitError::HostUnavailable)?;
    drop(guard);

    let (response_tx, response_rx) = oneshot::channel();
    sender
        .send(PromptHostRequest {
            request,
            response_tx,
            event_tx,
        })
        .map_err(|_| PromptSubmitError::HostDisconnected)?;
    Ok(response_rx)
}

/// Submit a prompt request and wait for the response.
///
/// # Errors
///
/// Returns [`PromptSubmitError::HostUnavailable`] if no host is registered,
/// or [`PromptSubmitError::HostDisconnected`] if the channel is closed or
/// the host drops the response sender.
pub async fn request(
    request: PromptRequest,
) -> std::result::Result<PromptResponse, PromptSubmitError> {
    let response_rx = submit(request)?;
    response_rx
        .await
        .map_err(|_| PromptSubmitError::HostDisconnected)
}

/// Submit a prompt request and receive response and event receivers.
///
/// # Errors
///
/// Returns [`PromptSubmitError::HostUnavailable`] if no host is registered,
/// or [`PromptSubmitError::HostDisconnected`] if the channel is closed.
pub fn request_with_events(
    request: PromptRequest,
) -> std::result::Result<
    (
        oneshot::Receiver<PromptResponse>,
        mpsc::UnboundedReceiver<PromptEvent>,
    ),
    PromptSubmitError,
> {
    submit_with_events(request)
}

/// The activation service a dynamic plugin's [`PromptPort`] reaches over
/// plug-rt (see [`crate::activation_ports`]).
pub const PROMPT_SERVICE: &str = "bmux.prompt";

/// Event frames one remote prompt may leave undelivered.
const REMOTE_EVENT_WINDOW: u32 = 64;

/// Explicit bounded frontend prompt port. Keep one port/inbox per activation;
/// clones share only that owner's channel, never a process-global host slot.
///
/// In process the port holds the activation's channel. Inside a dynamic
/// plugin it names the activation's plug-rt scope, and the host serves the
/// same channel to it ([`crate::activation_ports`]); both behave alike.
#[derive(Clone)]
pub struct PromptPort(PromptRoute);

#[derive(Clone)]
enum PromptRoute {
    Local {
        owner: bmux_plugin_runtime::ActivationScope,
        sender: mpsc::BoundedSender<ScopedPromptRequest>,
    },
    Remote {
        scope: u64,
    },
}

pub struct PromptInbox {
    owner: bmux_plugin_runtime::ActivationScope,
    receiver: mpsc::BoundedReceiver<ScopedPromptRequest>,
}

struct ScopedPromptRequest {
    request: PromptRequest,
    response: oneshot::Sender<PromptResponse>,
    events: Option<mpsc::BoundedSender<PromptEvent>>,
}

/// Retains lifecycle admission while a displayed prompt awaits completion.
/// Responding consumes it; dropping it disconnects the requesting caller.
pub struct AdmittedPrompt {
    owner: bmux_plugin_runtime::ActivationScope,
    request: ScopedPromptRequest,
    _admission: bmux_plugin_runtime::AdmissionGuard,
}

// Validate encoded size without allocating a second unbounded payload buffer.
struct PromptSizeBudget(usize);

impl std::io::Write for PromptSizeBudget {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if bytes.len() > self.0 {
            return Err(std::io::Error::other("prompt payload exceeds bound"));
        }
        self.0 -= bytes.len();
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn validate_prompt_size(value: &impl serde::Serialize) -> Result<(), PromptSubmitError> {
    serde_json::to_writer(PromptSizeBudget(1024 * 1024), value)
        .map_err(|_| PromptSubmitError::TooLarge)
}

impl PromptPort {
    ///
    /// # Errors
    /// Returns an explicit error for unavailable/closed owners, invalid input,
    /// capacity limits, or failed dispatch/cleanup; no alternate host is selected.
    pub fn channel(
        owner: bmux_plugin_runtime::ActivationScope,
        capacity: usize,
    ) -> Result<(Self, PromptInbox), PromptSubmitError> {
        if !(1..=1024).contains(&capacity) {
            return Err(PromptSubmitError::Full);
        }
        let _admission = owner
            .try_admit()
            .map_err(|_| PromptSubmitError::OwnerClosed)?;
        let (sender, receiver) = mpsc::channel(capacity);
        Ok((
            Self(PromptRoute::Local {
                owner: owner.clone(),
                sender,
            }),
            PromptInbox { owner, receiver },
        ))
    }

    /// The prompt port the host serves the activation of plug-rt instance
    /// scope `scope`, inside a dynamic plugin. `None` when this image is not
    /// a dynamic plugin or the host bound that activation no prompt port.
    #[must_use]
    pub fn remote(scope: u64) -> Option<Self> {
        bmux_plugin_runtime::rt::services::scope_service_provided(scope, PROMPT_SERVICE)
            .then_some(Self(PromptRoute::Remote { scope }))
    }

    ///
    /// # Errors
    /// Returns an explicit error for unavailable/closed owners, invalid input,
    /// capacity limits, or failed dispatch/cleanup; no alternate host is selected.
    pub fn submit(
        &self,
        request: PromptRequest,
    ) -> Result<oneshot::Receiver<PromptResponse>, PromptSubmitError> {
        self.submit_with_events(request, None)
    }

    ///
    /// # Errors
    /// Returns an explicit error for unavailable/closed owners, invalid input,
    /// capacity limits, or failed dispatch/cleanup; no alternate host is selected.
    pub fn submit_with_events(
        &self,
        request: PromptRequest,
        events: Option<mpsc::BoundedSender<PromptEvent>>,
    ) -> Result<oneshot::Receiver<PromptResponse>, PromptSubmitError> {
        validate_prompt_size(&request)?;
        let (owner, sender) = match &self.0 {
            PromptRoute::Local { owner, sender } => (owner, sender),
            PromptRoute::Remote { scope } => return submit_remote(*scope, &request, events),
        };
        let _admission = owner
            .try_admit()
            .map_err(|_| PromptSubmitError::OwnerClosed)?;
        let (response, receiver) = oneshot::channel();
        sender
            .try_send(ScopedPromptRequest {
                request,
                response,
                events,
            })
            .map_err(|error| match error {
                mpsc::error::TrySendError::Full(_) => PromptSubmitError::Full,
                mpsc::error::TrySendError::Closed(_) => PromptSubmitError::HostDisconnected,
            })?;
        Ok(receiver)
    }

    ///
    /// # Errors
    /// Returns an explicit error for unavailable/closed owners, invalid input,
    /// capacity limits, or failed dispatch/cleanup; no alternate host is selected.
    pub async fn request(
        &self,
        request: PromptRequest,
    ) -> Result<PromptResponse, PromptSubmitError> {
        let response = self.submit(request)?;
        let PromptRoute::Local { owner, .. } = &self.0 else {
            // The host closes a remote call with its scope.
            return response
                .await
                .map_err(|_| PromptSubmitError::HostDisconnected);
        };
        switchy_async::select! {
            _ = owner.cancelled() => Err(PromptSubmitError::OwnerClosed),
            response = response => response.map_err(|_| PromptSubmitError::HostDisconnected),
        }
    }
}

const fn refusal(status: bmux_plugin_runtime::rt::abi::RtStatus) -> PromptSubmitError {
    match status {
        bmux_plugin_runtime::rt::abi::RT_CLOSED => PromptSubmitError::OwnerClosed,
        bmux_plugin_runtime::rt::abi::RT_UNSUPPORTED => PromptSubmitError::HostUnavailable,
        _ => PromptSubmitError::HostDisconnected,
    }
}

/// Open one prompt on the host's port for `scope` and forward its events and
/// answer from a plug-rt task of that scope. Dropping the returned receiver
/// cancels the prompt on the host.
fn submit_remote(
    scope: u64,
    request: &PromptRequest,
    events: Option<mpsc::BoundedSender<PromptEvent>>,
) -> Result<oneshot::Receiver<PromptResponse>, PromptSubmitError> {
    use bmux_plugin_runtime::rt::{self, services::StreamItem};
    let bytes = serde_json::to_vec(request).map_err(|_| PromptSubmitError::TooLarge)?;
    let mut call =
        rt::services::open_scope_service(scope, PROMPT_SERVICE, &bytes, REMOTE_EVENT_WINDOW)
            .ok_or(PromptSubmitError::HostUnavailable)?;
    if let Some(refused) = call.refused() {
        return Err(refusal(refused.0));
    }
    let (mut response_tx, response_rx) = oneshot::channel();
    let _scope = rt::enter_instance(scope);
    drop(rt::spawn_named("bmux-prompt-remote", async move {
        loop {
            let item = switchy_async::select! {
                () = response_tx.closed() => return,
                item = call.next() => item,
            };
            match item {
                Ok(StreamItem::Event(frame)) => {
                    if let (Some(events), Ok(event)) =
                        (&events, serde_json::from_slice::<PromptEvent>(&frame))
                    {
                        // Backpressure reaches the host through the credit window.
                        let _ = events.send(event).await;
                    }
                }
                Ok(StreamItem::Terminal(outcome)) => {
                    match serde_json::from_slice::<Result<PromptResponse, PromptSubmitError>>(
                        &outcome,
                    ) {
                        Ok(Ok(response)) => {
                            let _ = response_tx.send(response);
                        }
                        Ok(Err(error)) => switchy_log::warn!(%error, "prompt refused by host"),
                        Err(error) => switchy_log::warn!(%error, "undecodable prompt outcome"),
                    }
                    return;
                }
                Err(error) => {
                    switchy_log::warn!(%error, "prompt call closed by host");
                    return;
                }
            }
        }
    }));
    Ok(response_rx)
}

/// Serve one remote prompt call on the activation's local `port`: event
/// frames as the prompt emits them, then the encoded answer or refusal.
pub(crate) fn serve_remote(
    port: &PromptPort,
    request: &[u8],
    frames: bmux_plugin_runtime::rt::services::StreamEvents,
) -> bmux_plugin_runtime::rt::services::ServiceOutcome {
    let encode = |outcome: Result<PromptResponse, PromptSubmitError>| {
        serde_json::to_vec(&outcome).unwrap_or_default()
    };
    let started = serde_json::from_slice::<PromptRequest>(request)
        .map_err(|_| PromptSubmitError::TooLarge)
        .and_then(|request| {
            let (event_tx, event_rx) = mpsc::channel(REMOTE_EVENT_WINDOW as usize);
            port.submit_with_events(request, Some(event_tx))
                .map(|response| (response, event_rx))
        });
    let (mut response, mut event_rx) = match started {
        Ok(started) => started,
        Err(error) => {
            let bytes = encode(Err(error));
            return Box::pin(async move { bytes });
        }
    };
    let forward = move |event: PromptEvent| {
        if let Ok(frame) = serde_json::to_vec(&event)
            && let Err(refused) = frames.push(frame)
        {
            switchy_log::debug!(%refused, "remote prompt event not delivered");
        }
    };
    Box::pin(async move {
        let answer = loop {
            switchy_async::select! {
                biased;
                Some(event) = event_rx.recv() => forward(event),
                answer = &mut response => break answer,
            }
        };
        // Events the prompt emitted before answering precede the answer.
        while let Ok(event) = event_rx.try_recv() {
            forward(event);
        }
        encode(answer.map_err(|_| PromptSubmitError::HostDisconnected))
    })
}

impl PromptInbox {
    /// Drain a single queued prompt without suspending the frame loop. Cancelled
    /// requests are skipped; work is bounded by the channel's maximum capacity.
    ///
    /// # Errors
    /// Rejects closed owners and disconnected senders; empty is `Ok(None)`.
    pub fn try_recv(&mut self) -> Result<Option<AdmittedPrompt>, PromptSubmitError> {
        for _ in 0..1024 {
            let admission = self
                .owner
                .try_admit()
                .map_err(|_| PromptSubmitError::OwnerClosed)?;
            match self.receiver.try_recv() {
                Ok(request) if request.response.is_closed() => {}
                Ok(request) => {
                    return Ok(Some(AdmittedPrompt {
                        owner: self.owner.clone(),
                        request,
                        _admission: admission,
                    }));
                }
                Err(mpsc::error::TryRecvError::Empty) => return Ok(None),
                Err(mpsc::error::TryRecvError::Disconnected) => {
                    return Err(PromptSubmitError::HostDisconnected);
                }
            }
        }
        Ok(None)
    }

    ///
    /// # Errors
    /// Returns an explicit error for unavailable/closed owners, invalid input,
    /// capacity limits, or failed dispatch/cleanup; no alternate host is selected.
    pub async fn recv(&mut self) -> Result<AdmittedPrompt, PromptSubmitError> {
        loop {
            let request = switchy_async::select! {
                _ = self.owner.cancelled() => {
                    self.receiver.close();
                    return Err(PromptSubmitError::OwnerClosed);
                }
                request = self.receiver.recv() => request.ok_or(PromptSubmitError::HostDisconnected)?,
            };
            if request.response.is_closed() {
                continue;
            }
            let admission = self
                .owner
                .try_admit()
                .map_err(|_| PromptSubmitError::OwnerClosed)?;
            return Ok(AdmittedPrompt {
                owner: self.owner.clone(),
                request,
                _admission: admission,
            });
        }
    }
}

impl AdmittedPrompt {
    /// Host removes cancelled prompts rather than keeping background modal input
    /// targets after their requesting caller or activation has gone away.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.request.response.is_closed() || self.owner.is_cancelled().unwrap_or(true)
    }

    #[must_use]
    pub const fn request(&self) -> &PromptRequest {
        &self.request.request
    }

    /// Full event queues are explicit failures, not silently lost interaction.
    ///
    /// # Errors
    /// Returns an explicit error for unavailable/closed owners, invalid input,
    /// capacity limits, or failed dispatch/cleanup; no alternate host is selected.
    pub fn emit(&self, event: PromptEvent) -> Result<(), PromptSubmitError> {
        if self
            .owner
            .is_cancelled()
            .map_err(|_| PromptSubmitError::OwnerClosed)?
        {
            return Err(PromptSubmitError::OwnerClosed);
        }
        validate_prompt_size(&event)?;
        let Some(events) = &self.request.events else {
            return Ok(());
        };
        events.try_send(event).map_err(|error| match error {
            mpsc::error::TrySendError::Full(_) => PromptSubmitError::Full,
            mpsc::error::TrySendError::Closed(_) => PromptSubmitError::HostDisconnected,
        })
    }

    ///
    /// # Errors
    /// Returns an explicit error for unavailable/closed owners, invalid input,
    /// capacity limits, or failed dispatch/cleanup; no alternate host is selected.
    pub fn respond(self, response: PromptResponse) -> Result<(), PromptSubmitError> {
        if self
            .owner
            .is_cancelled()
            .map_err(|_| PromptSubmitError::OwnerClosed)?
        {
            return Err(PromptSubmitError::OwnerClosed);
        }
        validate_prompt_size(&response)?;
        self.request
            .response
            .send(response)
            .map_err(|_| PromptSubmitError::HostDisconnected)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[switchy_async::test]
    #[serial_test::serial]
    async fn request_fails_when_no_host_is_registered() {
        let response = request(PromptRequest::confirm("missing host")).await;
        assert_eq!(response, Err(PromptSubmitError::HostUnavailable));
    }

    #[switchy_async::test]
    #[serial_test::serial]
    async fn request_routes_through_registered_host() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let _guard = register_host(tx);

        let client_task = switchy_async::task::spawn(async {
            request(PromptRequest::confirm("quit session?")).await
        });

        let host_request = rx.recv().await.expect("host should receive request");
        assert_eq!(host_request.request.title, "quit session?");
        host_request
            .response_tx
            .send(PromptResponse::Cancelled)
            .expect("host should send response");

        let response = client_task
            .await
            .expect("request task should complete")
            .expect("request should resolve");
        assert_eq!(response, PromptResponse::Cancelled);
    }

    #[switchy_async::test]
    async fn scoped_prompt_is_bounded_and_does_not_cross_hosts() {
        use bmux_plugin_runtime::{InstanceScope, PluginConcurrencyConfig, PluginRuntimeScopeId};
        let instance =
            InstanceScope::new(PluginRuntimeScopeId::from_uuid(switchy_uuid::Uuid::new_v4()));
        let owner = instance
            .begin_activation(PluginConcurrencyConfig::Concurrent)
            .unwrap();
        owner.mark_active().unwrap();
        let (port, mut inbox) = PromptPort::channel(owner.clone(), 1).unwrap();
        let response = port.submit(PromptRequest::confirm("one")).unwrap();
        assert!(matches!(
            port.submit(PromptRequest::confirm("two")),
            Err(PromptSubmitError::Full)
        ));
        let prompt = inbox.recv().await.unwrap();
        assert_eq!(prompt.request().title, "one");
        prompt.respond(PromptResponse::Cancelled).unwrap();
        assert_eq!(response.await.unwrap(), PromptResponse::Cancelled);
        let response = port.submit(PromptRequest::confirm("stale")).unwrap();
        owner.close().unwrap();
        assert!(matches!(
            inbox.recv().await,
            Err(PromptSubmitError::OwnerClosed)
        ));
        assert!(matches!(
            port.submit(PromptRequest::confirm("closed")),
            Err(PromptSubmitError::OwnerClosed)
        ));
        drop(inbox);
        assert!(response.await.is_err());
        owner.drain().await.unwrap();
        owner.finish().unwrap();
    }

    #[switchy_async::test]
    #[serial_test::serial]
    async fn response_channel_disconnect_is_reported() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let _guard = register_host(tx);
        let response_rx = submit(PromptRequest::confirm("disconnect")).unwrap();
        let host_request = rx.recv().await.expect("host request");
        drop(host_request.response_tx);

        let error = response_rx.await.expect_err("disconnect closes response");
        assert!(error.to_string().contains("channel closed"));
    }

    #[switchy_async::test]
    #[serial_test::serial]
    async fn dropping_host_guard_unregisters_the_host() {
        let (tx, _rx) = mpsc::unbounded_channel();
        let guard = register_host(tx);
        drop(guard);

        let receiver = submit(PromptRequest::confirm("hello"));
        assert!(matches!(receiver, Err(PromptSubmitError::HostUnavailable)));
    }
}
