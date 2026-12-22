//! Frozen wire fixtures for IPC frames.
//!
//! Each fixture is a whole frame as a peer sends it: the payload encoded with
//! [`bmux_ipc::encode`] (positional, so it locks variant order: the enums are
//! append-only), wrapped in an [`Envelope`] and framed with [`encode_frame`].
//!
//! Regenerate after an intended wire change with
//! `BMUX_BLESS=1 cargo nextest run -p bmux_ipc --test wire_fixtures`.

use bmux_ipc::frame::{decode_frame_exact, encode_frame};
use bmux_ipc::{
    Envelope, EnvelopeKind, ErrorCode, ErrorResponse, Event, IncompatibilityReason,
    InvokeServiceKind, NegotiatedProtocol, ProtocolContract, ProtocolRevisionRange, Request,
    Response, ResponsePayload, ServicePipelinePayload, ServicePipelineRequest, ServicePipelineStep,
    ServicePipelineStepResult, StreamProvenance,
};
use bmux_test_support::wire_fixture::{self, WireCodec};
use std::collections::BTreeMap;
use std::path::Path;
use switchy_uuid::Uuid;

/// Request id of every request and response fixture.
const REQUEST_ID: u64 = 42;
/// Request id the server puts on pushed events.
const EVENT_REQUEST_ID: u64 = 0;

const PRINCIPAL: Uuid = Uuid::from_u128(0x0123_4567_89ab_cdef_0123_4567_89ab_cdef);
const SERVER_PRINCIPAL: Uuid = Uuid::from_u128(0xfedc_ba98_7654_3210_fedc_ba98_7654_3210);

/// One framed IPC message. Its request id is fixed by its kind, so a frozen
/// frame carrying another id fails the re-encoding comparison.
#[derive(Debug, PartialEq)]
enum Message {
    Request(Request),
    Response(Response),
    Event(Event),
}

const CODEC: WireCodec<Message> = WireCodec {
    extension: "bin",
    encode: encode_message,
    decode: decode_message,
};

fn encode_message(message: &Message) -> Vec<u8> {
    let (request_id, kind, payload) = match message {
        Message::Request(request) => (REQUEST_ID, EnvelopeKind::Request, bmux_ipc::encode(request)),
        Message::Response(response) => (
            REQUEST_ID,
            EnvelopeKind::Response,
            bmux_ipc::encode(response),
        ),
        Message::Event(event) => (
            EVENT_REQUEST_ID,
            EnvelopeKind::Event,
            bmux_ipc::encode(event),
        ),
    };
    let payload = payload.expect("encode IPC payload");
    encode_frame(&Envelope::new(request_id, kind, payload)).expect("encode IPC frame")
}

fn decode_message(bytes: &[u8]) -> Result<Message, String> {
    let envelope = decode_frame_exact(bytes).map_err(|err| err.to_string())?;
    let payload = &envelope.payload;
    match envelope.kind {
        EnvelopeKind::Request => bmux_ipc::decode(payload).map(Message::Request),
        EnvelopeKind::Response => bmux_ipc::decode(payload).map(Message::Response),
        EnvelopeKind::Event => bmux_ipc::decode(payload).map(Message::Event),
    }
    .map_err(|err| err.to_string())
}

fn invoke_service() -> Request {
    Request::InvokeService {
        capability: "example.service".to_owned(),
        kind: InvokeServiceKind::Query,
        interface_id: "example.service/list@1".to_owned(),
        operation: "list".to_owned(),
        payload: vec![1, 2, 3, 4],
    }
}

fn plugin_bus_event() -> Event {
    Event::PluginBusEvent {
        kind: "example.bus/event".to_owned(),
        payload: vec![1, 2],
    }
}

fn requests() -> Vec<(&'static str, Request)> {
    vec![
        (
            "request_hello",
            Request::Hello {
                contract: ProtocolContract {
                    wire_epoch: 1,
                    revisions: ProtocolRevisionRange::new(1, 3),
                    capabilities: vec!["core.control".to_owned(), "core.events".to_owned()],
                },
                client_name: "fixture".to_owned(),
                principal_id: PRINCIPAL,
            },
        ),
        ("request_ping", Request::Ping),
        ("request_who_am_i_principal", Request::WhoAmIPrincipal),
        ("request_server_status", Request::ServerStatus),
        ("request_server_stop", Request::ServerStop),
        ("request_invoke_service", invoke_service()),
        (
            "request_invoke_service_pipeline",
            Request::InvokeServicePipeline {
                pipeline: ServicePipelineRequest {
                    inputs: BTreeMap::from([("limit".to_owned(), serde_json::json!(10))]),
                    steps: vec![
                        ServicePipelineStep {
                            capability: "example.service".to_owned(),
                            kind: InvokeServiceKind::Query,
                            interface_id: "example.service/list@1".to_owned(),
                            operation: "list".to_owned(),
                            payload: ServicePipelinePayload::Encoded {
                                payload: vec![9, 8, 7],
                            },
                        },
                        ServicePipelineStep {
                            capability: "example.service".to_owned(),
                            kind: InvokeServiceKind::Command,
                            interface_id: "example.service/apply@1".to_owned(),
                            operation: "apply".to_owned(),
                            payload: ServicePipelinePayload::JsonTemplate {
                                value: serde_json::json!({"limit": "${limit}"}),
                                field_order: Some(vec!["limit".to_owned()]),
                            },
                        },
                    ],
                },
            },
        ),
        (
            "request_emit_on_plugin_bus",
            Request::EmitOnPluginBus {
                kind: "example.bus/state".to_owned(),
                payload: vec![0xde, 0xad],
            },
        ),
        ("request_subscribe_events", Request::SubscribeEvents),
        (
            "request_poll_events",
            Request::PollEvents { max_events: 64 },
        ),
        ("request_enable_event_push", Request::EnableEventPush),
        (
            "request_device_seal_broker",
            Request::DeviceSealBroker {
                payload: vec![5, 6],
            },
        ),
        (
            "request_device_seal_broker_response",
            Request::DeviceSealBrokerResponse {
                request_id: PRINCIPAL,
                ok: false,
                payload: vec![7],
                error: Some("denied".to_owned()),
            },
        ),
        (
            "request_current_stream_provenance",
            Request::CurrentStreamProvenance,
        ),
        (
            "request_invoke_service_as_plugin",
            Request::InvokeServiceAsPlugin {
                caller_plugin_id: "example.plugin".to_owned(),
                capability: "example.service".to_owned(),
                kind: InvokeServiceKind::Command,
                interface_id: "example.service/apply@1".to_owned(),
                operation: "apply".to_owned(),
                payload: vec![1],
            },
        ),
        (
            "request_with_deadline",
            Request::WithDeadline {
                budget_ms: 1_500,
                request: Box::new(invoke_service()),
            },
        ),
        (
            "request_no_reply",
            Request::NoReply {
                request: Box::new(invoke_service()),
            },
        ),
    ]
}

fn responses() -> Vec<(&'static str, Response)> {
    vec![
        ("response_pong", ResponsePayload::Pong),
        (
            "response_principal_identity",
            ResponsePayload::PrincipalIdentity {
                principal_id: PRINCIPAL,
                server_control_principal_id: SERVER_PRINCIPAL,
                force_local_permitted: true,
            },
        ),
        (
            "response_server_status",
            ResponsePayload::ServerStatus {
                running: true,
                principal_id: PRINCIPAL,
                server_control_principal_id: SERVER_PRINCIPAL,
            },
        ),
        (
            "response_events_subscribed",
            ResponsePayload::EventsSubscribed,
        ),
        (
            "response_event_batch",
            ResponsePayload::EventBatch {
                events: vec![Event::ServerStarted, plugin_bus_event()],
            },
        ),
        (
            "response_event_push_enabled",
            ResponsePayload::EventPushEnabled,
        ),
        ("response_server_stopping", ResponsePayload::ServerStopping),
        (
            "response_plugin_bus_emitted",
            ResponsePayload::PluginBusEmitted { emitted: true },
        ),
        (
            "response_service_invoked",
            ResponsePayload::ServiceInvoked {
                payload: vec![4, 3, 2, 1],
            },
        ),
        (
            "response_service_pipeline_invoked",
            ResponsePayload::ServicePipelineInvoked {
                results: vec![ServicePipelineStepResult {
                    payload: vec![1, 1],
                    metadata: BTreeMap::from([("rows".to_owned(), serde_json::json!([1, 2]))]),
                }],
            },
        ),
        (
            "response_hello_negotiated",
            ResponsePayload::HelloNegotiated {
                negotiated: NegotiatedProtocol {
                    wire_epoch: 1,
                    revision: 3,
                    capabilities: vec!["core.control".to_owned()],
                },
            },
        ),
        (
            "response_hello_incompatible",
            ResponsePayload::HelloIncompatible {
                reason: IncompatibilityReason::NoCommonRevision {
                    client_min: 1,
                    client_max: 2,
                    server_min: 3,
                    server_max: 4,
                },
            },
        ),
        (
            "response_device_seal_brokered",
            ResponsePayload::DeviceSealBrokered { payload: vec![8] },
        ),
        (
            "response_device_seal_broker_response_accepted",
            ResponsePayload::DeviceSealBrokerResponseAccepted,
        ),
        (
            "response_current_stream_provenance",
            ResponsePayload::CurrentStreamProvenance {
                provenance: StreamProvenance::Admitted {
                    subject_id: PRINCIPAL,
                    connection_id: SERVER_PRINCIPAL,
                },
            },
        ),
    ]
    .into_iter()
    .map(|(name, payload)| (name, Response::Ok(payload)))
    .chain(std::iter::once((
        "response_error",
        Response::Err(ErrorResponse {
            code: ErrorCode::PermissionDenied,
            message: "not allowed".to_owned(),
        }),
    )))
    .collect()
}

fn events() -> Vec<(&'static str, Event)> {
    vec![
        ("event_server_started", Event::ServerStarted),
        ("event_server_stopping", Event::ServerStopping),
        ("event_plugin_bus_event", plugin_bus_event()),
        (
            "event_device_seal_broker_request",
            Event::DeviceSealBrokerRequest {
                request_id: PRINCIPAL,
                target_client_id: SERVER_PRINCIPAL,
                payload: vec![3],
            },
        ),
    ]
}

fn fixtures() -> Vec<(&'static str, Message)> {
    let requests = requests()
        .into_iter()
        .map(|(name, request)| (name, Message::Request(request)));
    let responses = responses()
        .into_iter()
        .map(|(name, response)| (name, Message::Response(response)));
    let events = events()
        .into_iter()
        .map(|(name, event)| (name, Message::Event(event)));
    requests.chain(responses).chain(events).collect()
}

#[test]
fn ipc_frames_match_frozen_fixtures() {
    wire_fixture::verify(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/wire_fixtures"),
        &CODEC,
        &fixtures(),
    );
}
