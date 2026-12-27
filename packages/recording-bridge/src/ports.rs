//! The recording host ports a host offers its plugins, in both packaging
//! modes.
//!
//! - The **bridge** ([`offer_bridge`], [`take_bridge`]): the host's recording
//!   configuration and sink slot, offered to the recording plugin alone. In
//!   process the plugin takes the [`RecordingBridge`]; a dynamic one reaches
//!   it as [`SINK_SERVICE`] ([`RemoteBridge`]).
//! - The **producer sink** ([`offer_producer`], [`take_producer`]): where the
//!   host's recording producers write. In process it is the host's
//!   [`SinkCell`] itself; inside a dynamic library each record reaches the
//!   same cell through [`PRODUCER_SERVICE`], answered while the call opens,
//!   so a checked record waits for its result exactly as in process.
use switchy_thread::sync::Arc;

use bmux_plugin::host_ports::{self, Route};
use bmux_plugin_runtime::rt::services::{ScopeServices, ServiceOutcome, StreamEvents};
use bmux_plugin_sdk::PluginCommandError;
use bmux_plugin_sdk::definition::ActivationCapabilities;
use bmux_recording_protocol::RecordingEventKind;
use bmux_recording_runtime::{RecordMeta, RecordingSink, RecordingSinkHandle};
use serde::{Deserialize, Serialize};

use crate::{RecordingBridge, RecordingPayload, RemoteBridge, SINK_SERVICE, SinkCell};

/// The activation service a dynamic producer's sink reaches.
pub const PRODUCER_SERVICE: &str = "bmux.recording-producer";

fn protocol(error: PluginCommandError) -> bmux_plugin_sdk::PluginError {
    bmux_plugin_sdk::PluginError::ServiceProtocol {
        details: error.message,
    }
}

/// The bridge, offered as an activation capability.
struct OfferedBridge(RecordingBridge);

/// Offer `bridge` to the activation of `capabilities`.
///
/// # Errors
/// It was already offered.
pub fn offer_bridge(
    capabilities: &ActivationCapabilities,
    bridge: &RecordingBridge,
) -> Result<(), PluginCommandError> {
    host_ports::offer(
        capabilities,
        SINK_SERVICE,
        OfferedBridge(bridge.clone()),
        bridge.services(),
    )
}

/// An activation binder offering `bridge` to every activation it is bound
/// to (a host binds it to the recording plugin alone: the sink receives pane
/// input).
#[must_use]
pub fn bridge_binder(bridge: RecordingBridge) -> Arc<bmux_plugin::ActivationBinder> {
    Arc::new(move |_scope, capabilities| offer_bridge(capabilities, &bridge).map_err(protocol))
}

/// How the recording plugin reaches the bridge its host offered.
#[derive(Debug)]
pub enum BridgeRoute {
    /// The bridge itself (in process).
    Local(RecordingBridge),
    /// The bridge served to this dynamic library's instance scope.
    Remote(RemoteBridge),
}

/// The bridge the host offered the activation of `capabilities`, if any.
#[must_use]
pub fn take_bridge(capabilities: &ActivationCapabilities) -> Option<BridgeRoute> {
    match host_ports::take::<OfferedBridge>(capabilities, SINK_SERVICE)? {
        Route::Local(OfferedBridge(bridge)) => Some(BridgeRoute::Local(bridge)),
        Route::Remote { scope } => RemoteBridge::for_instance(scope).map(BridgeRoute::Remote),
    }
}

impl std::fmt::Debug for RecordingBridge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RecordingBridge").finish_non_exhaustive()
    }
}

/// The producers' sink, offered as an activation capability.
struct OfferedProducer(Arc<SinkCell>);

/// Offer `sink` to the activation of `capabilities` as its producer sink.
///
/// # Errors
/// It was already offered.
pub fn offer_producer(
    capabilities: &ActivationCapabilities,
    sink: &Arc<SinkCell>,
) -> Result<(), PluginCommandError> {
    host_ports::offer(
        capabilities,
        PRODUCER_SERVICE,
        OfferedProducer(Arc::clone(sink)),
        Arc::new(HostProducer(Arc::clone(sink))),
    )
}

/// An activation binder offering `sink` as the producer sink of every
/// activation it is bound to.
#[must_use]
pub fn producer_binder(sink: Arc<SinkCell>) -> Arc<bmux_plugin::ActivationBinder> {
    Arc::new(move |_scope, capabilities| offer_producer(capabilities, &sink).map_err(protocol))
}

/// The producer sink the host offered the activation of `capabilities`, if
/// any: a handle that records through the host's sink while one is
/// installed, in either packaging mode.
#[must_use]
pub fn take_producer(capabilities: &ActivationCapabilities) -> Option<RecordingSinkHandle> {
    Some(
        match host_ports::take::<OfferedProducer>(capabilities, PRODUCER_SERVICE)? {
            Route::Local(OfferedProducer(cell)) => RecordingSinkHandle::from_arc(cell),
            Route::Remote { scope } => {
                RecordingSinkHandle::from_arc(Arc::new(RemoteProducer { scope }))
            }
        },
    )
}

#[derive(Serialize, Deserialize)]
enum ProducerRequest {
    Accepts {
        kind: RecordingEventKind,
        meta: RecordMeta,
    },
    Record {
        kind: RecordingEventKind,
        payload: RecordingPayload,
        meta: RecordMeta,
        checked: bool,
    },
}

/// A dynamic producer's sink: each call is answered while it opens.
struct RemoteProducer {
    scope: u64,
}

impl RemoteProducer {
    fn call(&self, request: &ProducerRequest) -> Result<Result<bool, String>, String> {
        let bytes = crate::encode(request)?;
        let answer = host_ports::query(self.scope, PRODUCER_SERVICE, &bytes)
            .ok_or_else(|| "recording producer host unavailable".to_string())?;
        crate::decode(&answer)
    }
}

impl RecordingSink for RemoteProducer {
    fn record(&self, kind: RecordingEventKind, payload: RecordingPayload, meta: RecordMeta) {
        // An unchecked record has nobody to report a failure to.
        let _ = self.call(&ProducerRequest::Record {
            kind,
            payload,
            meta,
            checked: false,
        });
    }

    fn accepts(&self, kind: RecordingEventKind, meta: RecordMeta) -> bool {
        matches!(
            self.call(&ProducerRequest::Accepts { kind, meta }),
            Ok(Ok(true))
        )
    }

    fn record_checked(
        &self,
        kind: RecordingEventKind,
        payload: RecordingPayload,
        meta: RecordMeta,
    ) -> Result<(), String> {
        self.call(&ProducerRequest::Record {
            kind,
            payload,
            meta,
            checked: true,
        })?
        .map(drop)
    }
}

/// The host side of [`PRODUCER_SERVICE`]: records into the host's sink on
/// the caller's thread, as an in-process producer does.
struct HostProducer(Arc<SinkCell>);

impl ScopeServices for HostProducer {
    fn provides(&self, name: &str) -> bool {
        name == PRODUCER_SERVICE
    }

    fn open(&self, name: &str, request: Vec<u8>, events: StreamEvents) -> Option<ServiceOutcome> {
        if name != PRODUCER_SERVICE {
            return None;
        }
        let answer: Result<bool, String> = match crate::decode(&request).ok()? {
            ProducerRequest::Accepts { kind, meta } => Ok(self.0.accepts(kind, meta)),
            ProducerRequest::Record {
                kind,
                payload,
                meta,
                checked: false,
            } => {
                self.0.record(kind, payload, meta);
                Ok(true)
            }
            ProducerRequest::Record {
                kind,
                payload,
                meta,
                checked: true,
            } => self.0.record_checked(kind, payload, meta).map(|()| true),
        };
        Some(host_ports::answer(&events, crate::encode(&answer).ok()?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SinkSlot;
    use bmux_plugin_runtime::background::BackgroundTasks;
    use bmux_plugin_runtime::rt::host::PlugRtHost;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Counting(Arc<AtomicUsize>);

    impl RecordingSink for Counting {
        fn record(&self, _: RecordingEventKind, _: RecordingPayload, _: RecordMeta) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }

        fn record_checked(
            &self,
            kind: RecordingEventKind,
            payload: RecordingPayload,
            meta: RecordMeta,
        ) -> Result<(), String> {
            self.record(kind, payload, meta);
            Ok(())
        }
    }

    fn event() -> (RecordingEventKind, RecordingPayload, RecordMeta) {
        (
            RecordingEventKind::PaneOutputRaw,
            RecordingPayload::Bytes { data: vec![1] },
            RecordMeta::default(),
        )
    }

    #[test]
    fn an_in_process_producer_records_into_the_host_cell_while_installed() {
        let capabilities = ActivationCapabilities::default();
        let cell = Arc::new(SinkCell::default());
        offer_producer(&capabilities, &cell).unwrap();
        let producer = take_producer(&capabilities).expect("offered");
        let calls = Arc::new(AtomicUsize::new(0));
        let (kind, payload, meta) = event();
        producer.0.record(kind, payload.clone(), meta);
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        cell.install(RecordingSinkHandle::new(Counting(calls.clone())))
            .unwrap();
        producer.0.record(kind, payload.clone(), meta);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        cell.remove().unwrap();
        assert!(producer.0.record_checked(kind, payload, meta).is_err());
    }

    #[test]
    fn an_in_process_recording_plugin_takes_the_bridge_itself() {
        let capabilities = ActivationCapabilities::default();
        let bridge = RecordingBridge::new(b"config".to_vec(), Arc::new(SinkCell::default()));
        offer_bridge(&capabilities, &bridge).unwrap();
        let Some(BridgeRoute::Local(taken)) = take_bridge(&capabilities) else {
            panic!("the bridge is taken in process");
        };
        assert_eq!(taken.config(), b"config");
    }

    /// A dynamic producer's records reach the host cell through the plug-rt
    /// service, and a checked record reports the host sink's result.
    #[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_dynamic_producer_records_through_the_host_service() {
        let host = PlugRtHost::new(switchy_async::runtime::Handle::current(), "test.producer");
        let client: &'static bmux_plugin_runtime::rt::guest::Client = Box::leak(Box::new(
            unsafe { bmux_plugin_runtime::rt::guest::Client::adopt(host.table()) }.unwrap(),
        ));
        let cell = Arc::new(SinkCell::default());
        host.bind_scope(51, BackgroundTasks::new());
        host.bind_scope_services(51, PRODUCER_SERVICE, Arc::new(HostProducer(cell.clone())));
        let calls = Arc::new(AtomicUsize::new(0));
        cell.install(RecordingSinkHandle::new(Counting(calls.clone())))
            .unwrap();
        let (kind, payload, meta) = event();
        let request = crate::encode(&ProducerRequest::Record {
            kind,
            payload,
            meta,
            checked: true,
        })
        .unwrap();
        let mut call = client.scope_service_open(51, PRODUCER_SERVICE, &request, 1);
        let bmux_plugin_runtime::rt::services::StreamItem::Event(answer) =
            call.next().await.unwrap()
        else {
            panic!("the host answers while the call opens");
        };
        assert_eq!(
            crate::decode::<Result<bool, String>>(&answer).unwrap(),
            Ok(true)
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        host.unbind_scope(51);
    }
}
