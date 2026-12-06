//! Frozen wire-compatibility fixtures for `bmux_ipc` frames.
//!
//! Locks canonical encoded `Envelope` bytes so accidental breaking changes in
//! `bmux_codec` or `bmux_ipc::frame` fail loudly.
//!
//! To regenerate after an intentional protocol version bump, run:
//! `BMUX_REGEN_WIRE_FIXTURES=1 cargo test -p bmux_ipc --test wire_fixtures`

use bmux_ipc::frame::{decode_frame_exact, encode_frame};
use bmux_ipc::{
    Envelope, EnvelopeKind, ErrorCode, ErrorResponse, Event, InvokeServiceKind, Request, Response,
    ResponsePayload,
};
use std::env;
use std::fs;
use std::path::PathBuf;

fn fixtures_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("wire_fixtures")
}

fn canonical_envelopes() -> Vec<(&'static str, Envelope)> {
    vec![
        (
            "ping_request",
            Envelope::new(
                1,
                EnvelopeKind::Request,
                bmux_codec::to_vec(&Request::Ping).expect("encode Ping"),
            ),
        ),
        (
            "who_am_i_principal_request",
            Envelope::new(
                2,
                EnvelopeKind::Request,
                bmux_codec::to_vec(&Request::WhoAmIPrincipal).expect("encode WhoAmIPrincipal"),
            ),
        ),
        (
            "server_status_request",
            Envelope::new(
                3,
                EnvelopeKind::Request,
                bmux_codec::to_vec(&Request::ServerStatus).expect("encode ServerStatus"),
            ),
        ),
        (
            "pong_response",
            Envelope::new(
                1,
                EnvelopeKind::Response,
                bmux_codec::to_vec(&Response::Ok(ResponsePayload::Pong)).expect("encode Pong"),
            ),
        ),
        (
            "server_started_event",
            Envelope::new(
                0,
                EnvelopeKind::Event,
                bmux_codec::to_vec(&Event::ServerStarted).expect("encode ServerStarted"),
            ),
        ),
        (
            "invoke_service_request",
            Envelope::new(
                4,
                EnvelopeKind::Request,
                bmux_codec::to_vec(&Request::InvokeService {
                    capability: "bmux.sessions".to_owned(),
                    kind: InvokeServiceKind::Query,
                    interface_id: "bmux.sessions/list@1".to_owned(),
                    operation: "list_sessions".to_owned(),
                    payload: vec![1, 2, 3, 4],
                })
                .expect("encode InvokeService"),
            ),
        ),
        (
            "error_response",
            Envelope::new(
                4,
                EnvelopeKind::Response,
                bmux_codec::to_vec(&Response::Err(ErrorResponse {
                    code: ErrorCode::NotFound,
                    message: "not found".to_owned(),
                }))
                .expect("encode ErrorResponse"),
            ),
        ),
    ]
}

#[test]
fn ipc_wire_fixtures_match_frozen_bytes_and_round_trip() {
    let dir = fixtures_dir();
    fs::create_dir_all(&dir).expect("create wire_fixtures directory");
    let regen = env::var("BMUX_REGEN_WIRE_FIXTURES").is_ok_and(|v| v != "0");

    for (name, envelope) in canonical_envelopes() {
        let encoded = encode_frame(&envelope).expect("encode IPC frame");
        let path = dir.join(format!("{name}.bin"));

        if regen {
            fs::write(&path, &encoded).expect("write wire fixture");
            continue;
        }

        let frozen = fs::read(&path).unwrap_or_else(|err| {
            panic!(
                "missing wire fixture {} ({err}); run with BMUX_REGEN_WIRE_FIXTURES=1",
                path.display()
            )
        });

        let decoded_frozen = decode_frame_exact(&frozen)
            .unwrap_or_else(|err| panic!("failed to decode frozen fixture {name}: {err}"));
        assert_eq!(
            decoded_frozen, envelope,
            "frozen wire fixture {name} decoded to unexpected Envelope"
        );
        assert_eq!(
            encoded, frozen,
            "encoded bytes for {name} drifted from frozen wire fixture"
        );
    }
}
