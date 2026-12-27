//! Version 2 of the process protocol (`process_protocol = 2`): both sides ask
//! and answer.
//!
//! A frame is [`PROCESS_RUNTIME_MAGIC_V2`], a big-endian `u32` length and a
//! service-codec value: a [`ProcessHostFrame`] on the plugin's stdin, a
//! [`ProcessPluginFrame`] on its stdout. Requests and answers are those of
//! version 1, whose `protocol_version` says 2 here. Frames of several
//! invocations and calls mix; those of one stay in order.

use crate::{
    PluginError, PluginInvocationId, ProcessInvocationRequest, ProcessInvocationResponse, Result,
    ServiceKind, ServiceResponse, decode_service_message, encode_service_message,
};
use serde::{Deserialize, Serialize};

pub const PROCESS_RUNTIME_PROTOCOL_V2: u16 = 2;
pub const PROCESS_RUNTIME_MAGIC_V2: &[u8] = b"BMUXPRC2";
pub const PROCESS_RUNTIME_TRANSPORT_STDIO_V2: &str = "stdio-v2";
/// The most bytes a frame has after its header, in either direction. One
/// payload within it has [`crate::abi::MAX_BUFFER_BYTES`] at most.
pub const PROCESS_RUNTIME_MAX_FRAME_BYTES: usize = 4 * 1024 * 1024;
/// How many calls a plugin may have open, and how many invocations a host.
pub const PROCESS_RUNTIME_MAX_OPEN_CALLS: usize = 64;
/// How many events of one stream may be under way before the side that takes
/// them asks for more (`Credit`).
pub const PROCESS_RUNTIME_STREAM_WINDOW: u32 = 16;

/// What the host writes. Variants and fields are only ever appended.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ProcessHostFrame {
    /// Serve `request`, and answer it with [`ProcessPluginFrame::Answer`].
    Invoke {
        request: ProcessInvocationRequest,
        /// Whether the caller takes events ([`ProcessPluginFrame::Event`]).
        streaming: bool,
    },
    /// The answer to the plugin's call. Nothing more comes for it.
    HostAnswer {
        call: u64,
        response: ServiceResponse,
    },
    /// An event of the plugin's streaming call.
    HostEvent {
        call: u64,
        #[serde(with = "bmux_codec::serde_bytes_vec")]
        payload: Vec<u8>,
    },
    /// Nobody waits for this invocation any more. It is answered all the same.
    Cancel { invocation_id: PluginInvocationId },
    /// The caller of this invocation can take `frames` more events.
    Credit {
        invocation_id: PluginInvocationId,
        frames: u32,
    },
}

/// What a plugin writes. Variants and fields are only ever appended.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ProcessPluginFrame {
    /// The answer to an invocation, or a publication.
    Answer(ProcessInvocationResponse),
    /// Ask the host.
    HostCall(ProcessHostCall),
    /// The plugin does not wait for this call any more. It gets no answer.
    Cancel { call: u64 },
    /// An event of the streaming operation this invocation asked for.
    Event {
        invocation_id: PluginInvocationId,
        #[serde(with = "bmux_codec::serde_bytes_vec")]
        payload: Vec<u8>,
    },
    /// The plugin can take `frames` more events of this call.
    Credit { call: u64, frames: u32 },
    /// How an invocation stands to the plugin's others. One counts as running
    /// from the time it is sent, so a plugin that serves everything at once
    /// never says this.
    Turn {
        invocation_id: PluginInvocationId,
        turn: ProcessTurn,
    },
}

/// Whether an invocation's time runs ([`ProcessPluginFrame::Turn`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ProcessTurn {
    /// The plugin works on it.
    Runs,
    /// It waits until the plugin is done with others.
    Queued,
    /// It waits for something that is neither the host nor the plugin.
    Waits,
}

/// A call to a service through the host.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProcessHostCall {
    /// Names the call in later frames. No two open calls have the same.
    pub call: u64,
    /// The invocation it is made for, whose rights it has and with which it
    /// ends. Without one it has the rights of the plugin alone.
    pub invocation_id: Option<PluginInvocationId>,
    pub capability: String,
    pub kind: ServiceKind,
    pub interface: String,
    pub operation: String,
    #[serde(with = "bmux_codec::serde_bytes_vec")]
    pub payload: Vec<u8>,
    /// How long the plugin waits for the answer.
    pub timeout_ms: Option<u64>,
    /// Whether to send the operation's events ([`ProcessHostFrame::HostEvent`]).
    pub streaming: bool,
}

/// # Errors
///
/// Returns an error when `frame` cannot be encoded or is over
/// [`PROCESS_RUNTIME_MAX_FRAME_BYTES`].
pub fn encode_process_host_frame(frame: &ProcessHostFrame) -> Result<Vec<u8>> {
    encode_frame(&encode_service_message(frame)?)
}

/// # Errors
///
/// Returns an error when `frame` cannot be encoded or is over
/// [`PROCESS_RUNTIME_MAX_FRAME_BYTES`].
pub fn encode_process_plugin_frame(frame: &ProcessPluginFrame) -> Result<Vec<u8>> {
    encode_frame(&encode_service_message(frame)?)
}

/// # Errors
///
/// Returns an error when `bytes` are not one whole frame of a plugin.
pub fn decode_process_plugin_frame(bytes: &[u8]) -> Result<ProcessPluginFrame> {
    decode_service_message(decode_frame(bytes)?)
}

/// # Errors
///
/// Returns an error when `bytes` are not one whole frame of a host.
pub fn decode_process_host_frame(bytes: &[u8]) -> Result<ProcessHostFrame> {
    decode_service_message(decode_frame(bytes)?)
}

fn refused(details: impl Into<String>) -> PluginError {
    PluginError::ServiceProtocol {
        details: details.into(),
    }
}

fn encode_frame(payload: &[u8]) -> Result<Vec<u8>> {
    let length = u32::try_from(payload.len())
        .ok()
        .filter(|_| payload.len() <= PROCESS_RUNTIME_MAX_FRAME_BYTES)
        .ok_or_else(|| {
            refused(format!(
                "a process runtime frame of {} bytes is over the limit of {PROCESS_RUNTIME_MAX_FRAME_BYTES}",
                payload.len()
            ))
        })?;
    let mut frame = Vec::with_capacity(PROCESS_RUNTIME_MAGIC_V2.len() + 4 + payload.len());
    frame.extend_from_slice(PROCESS_RUNTIME_MAGIC_V2);
    frame.extend_from_slice(&length.to_be_bytes());
    frame.extend_from_slice(payload);
    Ok(frame)
}

fn decode_frame(bytes: &[u8]) -> Result<&[u8]> {
    let (length, payload) = bytes
        .strip_prefix(PROCESS_RUNTIME_MAGIC_V2)
        .and_then(<[u8]>::split_first_chunk::<4>)
        .ok_or_else(|| refused("not a BMUXPRC2 frame"))?;
    if usize::try_from(u32::from_be_bytes(*length)) != Ok(payload.len()) {
        return Err(refused("a BMUXPRC2 frame has another length than it says"));
    }
    Ok(payload)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_round_trip_and_keep_to_their_length_and_limit() {
        let frame = encode_process_plugin_frame(&ProcessPluginFrame::HostCall(ProcessHostCall {
            call: 7,
            invocation_id: None,
            capability: "example.read".into(),
            kind: ServiceKind::Query,
            interface: "example/v1".into(),
            operation: "get".into(),
            payload: vec![1, 2, 3],
            timeout_ms: Some(5),
            streaming: false,
        }))
        .unwrap();
        assert!(matches!(
            decode_process_plugin_frame(&frame).unwrap(),
            ProcessPluginFrame::HostCall(ProcessHostCall { call: 7, payload, .. })
                if payload == [1, 2, 3]
        ));
        assert!(decode_process_plugin_frame(&frame[..frame.len() - 1]).is_err());
        assert!(crate::decode_process_runtime_frame(&frame).is_err());

        let event = |bytes| ProcessHostFrame::HostEvent {
            call: 1,
            payload: vec![0; bytes],
        };
        assert!(encode_process_host_frame(&event(crate::abi::MAX_BUFFER_BYTES)).is_ok());
        let refused =
            encode_process_host_frame(&event(PROCESS_RUNTIME_MAX_FRAME_BYTES)).unwrap_err();
        assert!(refused.to_string().contains("over the limit"), "{refused}");
    }
}
