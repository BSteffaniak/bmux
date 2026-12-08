//! Host side of plug-rt QUIC: `switchy_p2p` iroh endpoints, incoming
//! connections, connections and streams owned by the host's runtime on
//! behalf of a plugin scope (a child of `host_io`).
//!
//! Every operation names its objects by id and is refused for an object of
//! another scope. Iroh runs each endpoint's tasks on the host runtime, which
//! `open` enters. An endpoint's secret key lives only inside its iroh
//! endpoint, which drops it when the object is closed.
use super::super::quic_local::{
    LocalEndpoint, accept, bind, check, checked_code, close_reason, connect, contract,
    incoming_addr, observation, observed_event, paths, relay_info, routes, set_alpns,
    stopped_outcome, wire_addr,
};
use super::super::quic_wire::{IncomingAddr, ObserveBatch, QuicInfo};
use super::{Object, OpenRequest, Opening, PlugRtHost, State, Stream, lock, settled};
use std::{io, task::Poll};
use switchy_p2p::iroh::{IrohConnection, IrohIncoming, IrohRecvStream, IrohSendStream};
use switchy_p2p::observe::Observer;
use switchy_p2p::{
    Connection as _, ConnectionEvent, Endpoint as _, EndpointEvent, Incoming as _, RecvStream as _,
    SendStream as _, StreamError,
};

/// A stream half and why its latest operation failed, which the plugin
/// reads back structured ([`OpenRequest::QuicStreamError`]): errors cross
/// the boundary only as a kind and a message.
pub(super) struct Tracked<S> {
    pub(super) stream: S,
    error: Option<StreamError>,
}

impl<S> Tracked<S> {
    pub(super) fn new(stream: S) -> Box<Self> {
        Box::new(Self {
            stream,
            error: None,
        })
    }

    /// `polled`, remembering the stream error in it.
    pub(super) fn track<T>(&mut self, polled: Poll<io::Result<T>>) -> Poll<io::Result<T>> {
        if let Poll::Ready(Err(error)) = &polled {
            self.remember(error);
        }
        polled
    }

    /// Why the latest failure failed: a failure without a stream error
    /// forgets an earlier one, so it is never read back as this one's.
    fn remember(&mut self, error: &io::Error) {
        self.error = StreamError::of(error).cloned();
    }
}

/// What an observer subscription watches.
pub(super) enum Observing {
    Endpoint(Observer<EndpointEvent>),
    Connection(Observer<ConnectionEvent>),
}

/// The events `observer` records after `after` (waiting for one), or none
/// once it stopped recording.
async fn next_batch<E>(observer: Observer<E>, after: Option<u64>) -> ObserveBatch
where
    E: Clone + Send + serde::Serialize + 'static,
{
    let fresh = |seq: u64| after.is_none_or(|after| seq > after);
    let mut events = observer.replay();
    loop {
        match events.next().await {
            Some(Ok(observed)) if fresh(observed.seq) => break,
            Some(_) => {}
            None => break,
        }
    }
    ObserveBatch {
        events: observer
            .history()
            .into_iter()
            .filter(|observed| fresh(observed.seq))
            .map(observed_event)
            .collect(),
        closed: observer.is_closed(),
    }
}

/// One QUIC object.
pub(super) enum QuicObject {
    Endpoint(LocalEndpoint),
    /// Taken by the accept, refuse or ignore that consumes it.
    Incoming(Option<Box<IrohIncoming>>),
    Connection(IrohConnection),
    /// A new stream's halves, split into two objects when settled.
    Pair(Box<(IrohSendStream, IrohRecvStream)>),
    /// A subscription to an endpoint's or connection's observer.
    Observing(Box<Observing>),
}

/// How an operation proceeds.
pub(super) enum Step {
    Ready(Box<Object>),
    Opening(Opening),
}

impl QuicObject {
    pub(super) fn info(&self) -> QuicInfo {
        match self {
            Self::Endpoint(endpoint) => QuicInfo::Endpoint {
                id: *endpoint.id().as_bytes(),
                addr: wire_addr(&endpoint.addr()),
                bound: endpoint.bound_sockets(),
                relay: relay_info(endpoint),
                contract: Some(contract(endpoint)),
            },
            Self::Incoming(incoming) => QuicInfo::Incoming {
                remote: incoming
                    .as_ref()
                    .map_or(IncomingAddr::Other, |incoming| incoming_addr(incoming)),
            },
            Self::Connection(connection) => QuicInfo::Connection {
                alpn: connection.protocol(),
                remote_id: *connection.remote_id().as_bytes(),
                stable_id: connection.stable_id(),
                close_reason: connection.close_reason().map(close_reason),
                paths: paths(connection),
                routes: routes(connection),
            },
            Self::Pair(..) => QuicInfo::Settled {
                value: serde_json::Value::Null,
            },
            Self::Observing(_) => QuicInfo::Observing,
        }
    }
}

fn quic(object: Object) -> Step {
    Step::Ready(Box::new(object))
}

impl PlugRtHost {
    /// Run `f` on QUIC object `id` of `scope`.
    fn with_quic<R>(
        &self,
        scope: u64,
        id: u64,
        f: impl FnOnce(&mut QuicObject) -> io::Result<R>,
    ) -> io::Result<R> {
        let entry = self.owned_entry(scope, id)?;
        let mut state = lock(&entry.state);
        match &mut *state {
            State::Open(object) => match object.as_mut() {
                Object::Quic(quic) => f(quic),
                _ => Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "not a QUIC object",
                )),
            },
            State::Opening(_) => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "the object is still opening",
            )),
        }
    }

    fn quic_endpoint(&self, scope: u64, id: u64) -> io::Result<LocalEndpoint> {
        self.with_quic(scope, id, |object| match object {
            QuicObject::Endpoint(endpoint) => Ok(endpoint.clone()),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "not an endpoint",
            )),
        })
    }

    fn quic_connection(&self, scope: u64, id: u64) -> io::Result<IrohConnection> {
        self.with_quic(scope, id, |object| match object {
            QuicObject::Connection(connection) => Ok(connection.clone()),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "not a connection",
            )),
        })
    }

    fn quic_incoming(&self, scope: u64, id: u64) -> io::Result<IrohIncoming> {
        self.with_quic(scope, id, |object| match object {
            QuicObject::Incoming(incoming) => {
                incoming.take().map(|incoming| *incoming).ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "incoming connection already used",
                    )
                })
            }
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "not an incoming connection",
            )),
        })
    }

    /// Run `f` on QUIC stream `id` of `scope`.
    fn with_quic_stream<R>(
        &self,
        scope: u64,
        id: u64,
        f: impl FnOnce(&mut Stream) -> io::Result<R>,
    ) -> io::Result<R> {
        let entry = self.owned_entry(scope, id)?;
        let mut state = lock(&entry.state);
        match &mut *state {
            State::Open(object) => match object.as_mut() {
                Object::Stream(stream @ (Stream::QuicSend(_) | Stream::QuicRecv(_))) => f(stream),
                _ => Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "not a QUIC stream",
                )),
            },
            State::Opening(_) => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "the object is still opening",
            )),
        }
    }

    pub(super) fn open_quic(&self, scope: u64, request: OpenRequest) -> io::Result<Step> {
        Ok(match request {
            OpenRequest::QuicBind(config) => {
                // A bad configuration fails the open, not the bind.
                check(&config)?;
                Step::Opening(Box::pin(async move {
                    bind(&config)
                        .await
                        .map(|endpoint| Object::Quic(Box::new(QuicObject::Endpoint(endpoint))))
                }))
            }
            OpenRequest::QuicAccept { endpoint } => {
                let endpoint = self.quic_endpoint(scope, endpoint)?;
                Step::Opening(Box::pin(async move {
                    Ok(match endpoint.accept().await {
                        Some(incoming) => {
                            Object::Quic(Box::new(QuicObject::Incoming(Some(Box::new(incoming)))))
                        }
                        // The endpoint closed.
                        None => settled(&()),
                    })
                }))
            }
            OpenRequest::QuicIncomingAccept { incoming } => {
                let incoming = self.quic_incoming(scope, incoming)?;
                Step::Opening(Box::pin(async move {
                    Ok(match accept(incoming).await {
                        Ok(connection) => {
                            Object::Quic(Box::new(QuicObject::Connection(connection)))
                        }
                        Err(error) => settled(&error),
                    })
                }))
            }
            OpenRequest::QuicIncomingRefuse { incoming, reason } => {
                let incoming = self.quic_incoming(scope, incoming)?;
                match reason {
                    Some(reason) => incoming.refuse_with(&reason),
                    None => incoming.refuse(),
                }
                quic(settled(&()))
            }
            OpenRequest::QuicIncomingIgnore { incoming } => {
                self.quic_incoming(scope, incoming)?.ignore();
                quic(settled(&()))
            }
            OpenRequest::QuicConnect {
                endpoint,
                addr,
                alpn,
                transport,
                tag,
            } => {
                let endpoint = self.quic_endpoint(scope, endpoint)?;
                Step::Opening(Box::pin(async move {
                    Ok(
                        match connect(&endpoint, &addr, &alpn, &transport, tag).await {
                            Ok(connection) => {
                                Object::Quic(Box::new(QuicObject::Connection(connection)))
                            }
                            Err(error) => settled(&error),
                        },
                    )
                }))
            }
            OpenRequest::QuicSetAlpns { endpoint, alpns } => {
                let endpoint = self.quic_endpoint(scope, endpoint)?;
                set_alpns(&endpoint, alpns)?;
                quic(settled(&()))
            }
            OpenRequest::QuicOnline { endpoint } => {
                let endpoint = self.quic_endpoint(scope, endpoint)?;
                Step::Opening(Box::pin(async move {
                    endpoint.online().await;
                    Ok(settled(&()))
                }))
            }
            OpenRequest::QuicEndpointClose { endpoint } => {
                let endpoint = self.quic_endpoint(scope, endpoint)?;
                Step::Opening(Box::pin(async move {
                    endpoint.close().await;
                    Ok(settled(&()))
                }))
            }
            OpenRequest::QuicOpenBi { connection } => {
                let connection = self.quic_connection(scope, connection)?;
                Step::Opening(Box::pin(async move {
                    Ok(match connection.open_bi().await {
                        Ok((send, recv)) => {
                            Object::Quic(Box::new(QuicObject::Pair(Box::new((send, recv)))))
                        }
                        Err(error) => settled(&Err::<(), _>(close_reason(error))),
                    })
                }))
            }
            OpenRequest::QuicAcceptBi { connection } => {
                let connection = self.quic_connection(scope, connection)?;
                Step::Opening(Box::pin(async move {
                    Ok(match connection.accept_bi().await {
                        Ok((send, recv)) => {
                            Object::Quic(Box::new(QuicObject::Pair(Box::new((send, recv)))))
                        }
                        Err(error) => settled(&Err::<(), _>(close_reason(error))),
                    })
                }))
            }
            OpenRequest::QuicClose {
                connection,
                code,
                reason,
            } => {
                let code = checked_code(code)?;
                self.quic_connection(scope, connection)?
                    .close(code, &reason);
                quic(settled(&()))
            }
            OpenRequest::QuicClosed { connection } => {
                let connection = self.quic_connection(scope, connection)?;
                Step::Opening(Box::pin(async move {
                    Ok(settled(&close_reason(connection.closed().await)))
                }))
            }
            OpenRequest::QuicReset { stream, code } => {
                let code = checked_code(code)?;
                let result = self.with_quic_stream(scope, stream, |stream| match stream {
                    Stream::QuicSend(send) => Ok(send.stream.reset(code).map_err(|error| {
                        send.remember(&error);
                        error.to_string()
                    })),
                    _ => Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "not a send stream",
                    )),
                })?;
                quic(settled(&result))
            }
            OpenRequest::QuicStop { stream, code } => {
                let code = checked_code(code)?;
                let result = self.with_quic_stream(scope, stream, |stream| match stream {
                    Stream::QuicRecv(recv) => Ok(recv.stream.stop(code).map_err(|error| {
                        recv.remember(&error);
                        error.to_string()
                    })),
                    _ => Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "not a receive stream",
                    )),
                })?;
                quic(settled(&result))
            }
            OpenRequest::QuicStopped { stream } => {
                let stopped = self.with_quic_stream(scope, stream, |stream| match stream {
                    Stream::QuicSend(send) => Ok(send.stream.stopped()),
                    _ => Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "not a send stream",
                    )),
                })?;
                Step::Opening(Box::pin(async move {
                    Ok(settled(&stopped_outcome(stopped.await)))
                }))
            }
            OpenRequest::QuicObserve { object } => {
                let observed = self.with_quic(scope, object, |object| match object {
                    QuicObject::Endpoint(endpoint) => {
                        Ok(observation(&endpoint.observer(), endpoint.details()))
                    }
                    QuicObject::Connection(connection) => {
                        Ok(observation(&connection.observer(), connection.details()))
                    }
                    _ => Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "not an endpoint or connection",
                    )),
                })?;
                quic(settled(&observed))
            }
            OpenRequest::QuicObserveSubscribe { object } => {
                let observing = self.with_quic(scope, object, |object| match object {
                    QuicObject::Endpoint(endpoint) => Ok(Observing::Endpoint(endpoint.observer())),
                    QuicObject::Connection(connection) => {
                        Ok(Observing::Connection(connection.observer()))
                    }
                    _ => Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "not an endpoint or connection",
                    )),
                })?;
                quic(Object::Quic(Box::new(QuicObject::Observing(Box::new(
                    observing,
                )))))
            }
            OpenRequest::QuicObserveNext { observer, after } => {
                let batch: Opening =
                    match self.with_quic(scope, observer, |object| match object {
                        QuicObject::Observing(observing) => Ok(match observing.as_ref() {
                            Observing::Endpoint(observer) => Observing::Endpoint(observer.clone()),
                            Observing::Connection(observer) => {
                                Observing::Connection(observer.clone())
                            }
                        }),
                        _ => Err(io::Error::new(
                            io::ErrorKind::InvalidInput,
                            "not an observer subscription",
                        )),
                    })? {
                        Observing::Endpoint(observer) => {
                            Box::pin(async move { Ok(settled(&next_batch(observer, after).await)) })
                        }
                        Observing::Connection(observer) => {
                            Box::pin(async move { Ok(settled(&next_batch(observer, after).await)) })
                        }
                    };
                Step::Opening(batch)
            }
            OpenRequest::QuicStreamError { stream } => {
                let error = self.with_quic_stream(scope, stream, |stream| {
                    Ok(match stream {
                        Stream::QuicSend(half) => half.error.clone(),
                        Stream::QuicRecv(half) => half.error.clone(),
                        _ => None,
                    })
                })?;
                quic(settled(
                    &error.and_then(|error| serde_json::to_value(error).ok()),
                ))
            }
            other_request => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("not a QUIC request: {:?}", other_request.capability()),
                ));
            }
        })
    }
}
