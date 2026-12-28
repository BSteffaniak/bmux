//! The session's one connection to its ingress, shared by the tasks that ask it things.
//!
//! Requests go out in the order they are made and are answered independently, so asking for the
//! way to a machine that is asleep holds up nothing else.

use bmux_client::{ClientError, ServerEvent, StreamingBmuxClient};
use bmux_ipc::{InvokeServiceKind, Request, Response, ResponsePayload, transport};
use bmux_plugin_sdk::{
    TransportFailure, TypedDispatchClient, TypedDispatchClientError, TypedDispatchClientResult,
};
use std::time::Duration;
use switchy_async::sync::{mpsc, oneshot};

/// A request to the ingress, and where its answer goes.
pub struct Invocation {
    pub request: Request,
    pub reply: oneshot::Sender<Result<Response, ClientError>>,
    /// How long to wait for the answer, if not as long as the connection usually does.
    limit: Option<Duration>,
}

/// Requests to the ingress. The connection closes once no copy of this is left.
#[derive(Clone)]
pub struct Ingress {
    invocations: mpsc::UnboundedSender<Invocation>,
    checked_contracts: bool,
    limit: Option<Duration>,
}

impl Ingress {
    /// Another copy, whose requests wait up to `limit` for their answers.
    pub fn waiting(&self, limit: Duration) -> Self {
        Self {
            limit: Some(limit),
            ..self.clone()
        }
    }

    /// Shares `client`. The receiver gets each control revision the ingress applies (once
    /// watched, see `cluster-control-watch`), and ends when the connection does.
    pub fn share(client: StreamingBmuxClient) -> (Self, mpsc::UnboundedReceiver<u64>) {
        let (invocations, receiver) = mpsc::unbounded_channel();
        let (revisions, revision_receiver) = mpsc::unbounded_channel();
        let ingress = Self {
            invocations,
            checked_contracts: client.requires_service_contracts(),
            limit: None,
        };
        drop(switchy_async::task::spawn(run(client, receiver, revisions)));
        (ingress, revision_receiver)
    }
}

async fn run(
    mut client: StreamingBmuxClient,
    mut invocations: mpsc::UnboundedReceiver<Invocation>,
    revisions: mpsc::UnboundedSender<u64>,
) {
    loop {
        switchy_async::select! {
            invocation = invocations.recv() => {
                let Some(Invocation { request, reply, limit }) = invocation else {
                    return;
                };
                let usual = limit.map(|limit| client.set_request_timeout(limit));
                let started = client.start_request(request).await;
                if let Some(usual) = usual {
                    client.set_request_timeout(usual);
                }
                match started {
                    Ok(response) => drop(switchy_async::task::spawn(async move {
                        let _ = reply.send(response.await);
                    })),
                    Err(error) => {
                        let _ = reply.send(Err(error));
                    }
                }
            }
            event = client.event_receiver().recv() => {
                let Some(event) = event else {
                    return;
                };
                if let ServerEvent::PluginBusEvent { kind, payload } = event
                    && kind == bmux_cluster_plugin_api::CONTROL_APPLIED_KIND
                    && let Ok(revision) = bmux_ipc::decode::<u64>(&payload)
                    && revisions.send(revision).is_err()
                {
                    return;
                }
            }
        }
    }
}

impl TypedDispatchClient for Ingress {
    fn requires_service_contracts(&self) -> bool {
        self.checked_contracts
    }

    fn invoke_service_raw(
        &mut self,
        capability: &str,
        kind: InvokeServiceKind,
        interface_id: &str,
        operation: &str,
        payload: Vec<u8>,
    ) -> impl Future<Output = TypedDispatchClientResult<Vec<u8>>> + Send {
        let (interface, operation) = (interface_id.to_string(), operation.to_string());
        let (reply, replied) = oneshot::channel();
        // A connection that ended drops the invocation, and with it the reply.
        let _ = self.invocations.send(Invocation {
            request: Request::InvokeService {
                capability: capability.to_string(),
                kind,
                interface_id: interface.clone(),
                operation: operation.clone(),
                payload,
            },
            reply,
            limit: self.limit,
        });
        async move {
            let response = replied.await.unwrap_or_else(|_| {
                Err(ClientError::Transport(transport::IpcTransportError::Io(
                    std::io::Error::new(
                        std::io::ErrorKind::BrokenPipe,
                        "ingress connection closed",
                    ),
                )))
            });
            match response {
                Ok(Response::Ok(ResponsePayload::ServiceInvoked { payload })) => Ok(payload),
                Ok(Response::Ok(_)) => Err(TypedDispatchClientError::unexpected_response(
                    interface,
                    operation,
                    "expected service invoked",
                )),
                Ok(Response::Err(error)) => Err(TypedDispatchClientError::server_code(
                    interface,
                    operation,
                    error.code,
                    format!("{:?}: {}", error.code, error.message),
                )),
                Err(error) => Err(TypedDispatchClientError::transport_failure(
                    interface,
                    operation,
                    transport_failure(&error),
                    error.to_string(),
                )),
            }
        }
    }
}

const fn transport_failure(error: &ClientError) -> TransportFailure {
    match error {
        ClientError::Timeout(after) => TransportFailure::Timeout {
            after: Some(*after),
        },
        ClientError::Transport(_) => {
            TransportFailure::ConnectionLost(std::io::ErrorKind::BrokenPipe)
        }
        _ => TransportFailure::Other,
    }
}

#[cfg(test)]
impl Ingress {
    /// An ingress whose requests the receiver answers.
    pub fn by_hand() -> (Self, mpsc::UnboundedReceiver<Invocation>) {
        let (invocations, receiver) = mpsc::unbounded_channel();
        let ingress = Self {
            invocations,
            checked_contracts: false,
            limit: None,
        };
        (ingress, receiver)
    }

    /// An ingress that answers nothing; the receiver tells the operation of each request.
    pub fn silent() -> (Self, mpsc::UnboundedReceiver<String>) {
        let (ingress, mut receiver) = Self::by_hand();
        let (asked_tx, asked) = mpsc::unbounded_channel();
        drop(switchy_async::task::spawn(async move {
            let mut unanswered = Vec::new();
            while let Some(invocation) = receiver.recv().await {
                if let Request::InvokeService { operation, .. } = &invocation.request {
                    let _ = asked_tx.send(operation.clone());
                }
                unanswered.push(invocation);
            }
        }));
        (ingress, asked)
    }
}
