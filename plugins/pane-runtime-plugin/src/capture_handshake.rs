//! Bounded pane-owned capture handshake carried over the owning PTY, not core IPC.
//! Public nonce and acknowledgment never contain private input.
//!
//! A request names the pane execution's `BMUX_SHELL_MARKER` first
//! (`OSC 633;bmux-input-capture-v1;<marker>;<nonce or phase:nonce> BEL`): only
//! a process started in the pane knows it, so output it merely prints (a
//! file, a remote host's) cannot block the pane's input or suppress its
//! recording.
use bmux_pane_runtime_plugin_api::attach_runtime_commands::InputCaptureAckV1;
use switchy_uuid::Uuid;

use super::private_input::BarrierProgress;

const PREFIX: &[u8] = b"\x1b]633;bmux-input-capture-v1;";
const MAX_REQUEST_BYTES: usize = 128;

/// A pane execution's handshake parser. Without a marker it accepts nothing.
#[derive(Default)]
pub(crate) struct CaptureHandshake {
    pending: Vec<u8>,
    marker: Option<String>,
}

/// Whether `given` is the execution's marker, compared in constant time.
fn marker_matches(expected: &str, given: &str) -> bool {
    let (expected, given) = (expected.as_bytes(), given.as_bytes());
    expected.len() == given.len()
        && expected
            .iter()
            .zip(given)
            .fold(0_u8, |diff, (a, b)| diff | (a ^ b))
            == 0
}

impl CaptureHandshake {
    /// The parser of the execution started with `marker` as its
    /// `BMUX_SHELL_MARKER`.
    pub(crate) fn with_marker(marker: impl Into<String>) -> Self {
        Self {
            pending: Vec::new(),
            marker: Some(marker.into()),
        }
    }

    /// The request after its marker, when it names this execution's marker.
    fn authenticated<'a>(&self, payload: &'a [u8]) -> Option<&'a str> {
        let expected = self.marker.as_deref()?;
        let (marker, request) = std::str::from_utf8(payload).ok()?.split_once(';')?;
        marker_matches(expected, marker).then_some(request)
    }

    /// Strip only complete, versioned control requests; ordinary output is preserved.
    #[cfg(test)]
    pub(crate) fn process(
        &mut self,
        host: &crate::runtime::PaneRuntimeHost,
        bytes: &[u8],
        pane_id: Uuid,
    ) -> (Vec<u8>, Vec<u8>) {
        let (output, replies) = self.process_with_fence(host, bytes, pane_id, || false);
        (output.into_owned(), replies)
    }

    /// Whether some of `bytes`, with none pending before them, may belong to a request: they hold
    /// the start of one, or end inside it.
    fn may_hold_request(bytes: &[u8]) -> bool {
        (1..PREFIX.len()).any(|len| bytes.ends_with(&PREFIX[..len]))
            || memchr::memmem::find(bytes, PREFIX).is_some()
    }

    pub(crate) fn process_with_fence<'bytes>(
        &mut self,
        host: &crate::runtime::PaneRuntimeHost,
        bytes: &'bytes [u8],
        pane_id: Uuid,
        mut settle_writes: impl FnMut() -> bool,
    ) -> (std::borrow::Cow<'bytes, [u8]>, Vec<u8>) {
        // Nearly every read: passed on as it is, not copied escape by escape.
        if self.pending.is_empty() && !Self::may_hold_request(bytes) {
            return (std::borrow::Cow::Borrowed(bytes), Vec::new());
        }
        let mut output = Vec::with_capacity(bytes.len());
        let mut replies = Vec::new();
        let mut rest = bytes;
        loop {
            if self.pending.is_empty() {
                // Nothing before the next escape can begin a request.
                let plain = memchr::memchr(PREFIX[0], rest).unwrap_or(rest.len());
                output.extend_from_slice(&rest[..plain]);
                rest = &rest[plain..];
            }
            let Some((&byte, after)) = rest.split_first() else {
                break;
            };
            rest = after;
            self.pending.push(byte);
            if self.pending.len() <= PREFIX.len() && !PREFIX.starts_with(&self.pending) {
                output.append(&mut self.pending);
                continue;
            }
            if self.pending.len() > MAX_REQUEST_BYTES {
                output.append(&mut self.pending);
                continue;
            }
            if self.pending.len() > PREFIX.len() && byte == 7 {
                let Some(payload) =
                    self.authenticated(&self.pending[PREFIX.len()..self.pending.len() - 1])
                else {
                    // Unmarked or wrongly marked: ordinary (ignored) output.
                    output.append(&mut self.pending);
                    continue;
                };
                if let Some((phase, nonce)) = payload.split_once(':')
                    && matches!(phase, "enter-v2" | "exit-v2")
                    && let Ok(nonce) = Uuid::parse_str(nonce)
                {
                    let entering = phase == "enter-v2";
                    let generation =
                        super::private_input::begin_barrier(host, pane_id, nonce, entering);
                    let deadline = switchy_time::Instant::now() + std::time::Duration::from_secs(2);
                    let mut accepted = false;
                    if let Some(generation) = generation {
                        loop {
                            match super::private_input::barrier_progress(
                                host, pane_id, nonce, generation,
                            ) {
                                // Producer acknowledgments precede the FIFO fence. This
                                // never acknowledges bytes still queued for the PTY writer.
                                BarrierProgress::Ready => {
                                    accepted = settle_writes()
                                        && super::private_input::finish_barrier(
                                            host, pane_id, nonce, generation,
                                        );
                                    break;
                                }
                                // Waiting on would only hold back the pane's output.
                                BarrierProgress::Denied => {
                                    switchy_log::warn!(%pane_id, phase, "private input refused: an attached client cannot take part, or the attached clients changed");
                                    break;
                                }
                                BarrierProgress::Waiting(unanswered)
                                    if switchy_time::Instant::now() >= deadline =>
                                {
                                    switchy_log::warn!(%pane_id, phase, unanswered, "private input refused: attached clients did not answer in time");
                                    break;
                                }
                                BarrierProgress::Waiting(_) => {}
                            }
                            switchy_thread::thread::sleep(std::time::Duration::from_millis(2));
                        }
                        if !accepted {
                            // Input fails open; recording stays suppressed.
                            super::private_input::abort_barrier(host, pane_id, nonce, generation);
                        }
                    }
                    replies.extend_from_slice(
                        format!(
                            "\x1b[200~bmux-input-capture-v2:{nonce}:{pane_id}:{phase}:{}\x1b[201~",
                            if accepted { "ok" } else { "denied" }
                        )
                        .as_bytes(),
                    );
                    self.pending.clear();
                    continue;
                }
                let nonce = Uuid::parse_str(payload).ok();
                if let Some(nonce) = nonce {
                    let ack = InputCaptureAckV1 {
                        nonce,
                        pane_id,
                        recording_suppressed: super::private_input::suppress(host, pane_id),
                    };
                    if let Ok(json) = serde_json::to_vec(&ack) {
                        // Wrapped as bracketed paste so the local private ingress can
                        // consume this secret-free control response before composer routing.
                        replies.extend_from_slice(b"\x1b[200~bmux-input-capture-v1:");
                        replies.extend_from_slice(&json);
                        replies.extend_from_slice(b"\x1b[201~");
                    }
                    self.pending.clear();
                } else {
                    output.append(&mut self.pending);
                }
            }
        }
        (output.into(), replies)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn fragmented_owning_pty_request_returns_typed_nonce_ack_after_barrier() {
        let host = crate::runtime::PaneRuntimeHost::detached();
        let host = &host;
        let nonce = crate::ids::new_uuid();
        let pane = crate::ids::new_uuid();
        let request = format!("\x1b]633;bmux-input-capture-v1;marker;{nonce}\x07");
        let mut parser = CaptureHandshake::with_marker("marker");
        let mut output = Vec::new();
        let mut replies = Vec::new();
        for byte in request.bytes() {
            let (public, reply) = parser.process(host, &[byte], pane);
            output.extend(public);
            replies.extend(reply);
        }
        assert_eq!(output, [] as [u8; 0]);
        let json = replies
            .strip_prefix(b"\x1b[200~bmux-input-capture-v1:")
            .unwrap()
            .strip_suffix(b"\x1b[201~")
            .unwrap();
        let ack: InputCaptureAckV1 = serde_json::from_slice(json).unwrap();
        assert_eq!(ack.nonce, nonce);
        assert_eq!(ack.pane_id, pane);
        assert!(ack.recording_suppressed);
        assert_eq!(
            super::super::private_input::with_capture_barrier(host, pane, |capture| capture),
            Some(false)
        );
    }
    #[test]
    fn unknown_and_oversized_requests_preserve_output_without_suppression() {
        let host = crate::runtime::PaneRuntimeHost::detached();
        let host = &host;
        let pane = crate::ids::new_uuid();
        let nonce = crate::ids::new_uuid();
        for bytes in [
            b"ordinary\x1b[31mtext".to_vec(),
            format!(
                "\x1b]633;bmux-input-capture-v1;marker;{}\x07",
                "x".repeat(200)
            )
            .into_bytes(),
            // Unmarked, wrongly marked, and marked with a prefix of the marker.
            format!("\x1b]633;bmux-input-capture-v1;{nonce}\x07").into_bytes(),
            format!("\x1b]633;bmux-input-capture-v1;other;{nonce}\x07").into_bytes(),
            format!("\x1b]633;bmux-input-capture-v1;mark;{nonce}\x07").into_bytes(),
            format!("\x1b]633;bmux-input-capture-v1;other;enter-v2:{nonce}\x07").into_bytes(),
        ] {
            let (output, replies) =
                CaptureHandshake::with_marker("marker").process(host, &bytes, pane);
            assert_eq!(output, bytes);
            assert_eq!(replies, [] as [u8; 0]);
        }
        assert_eq!(
            super::super::private_input::with_capture_barrier(host, pane, |capture| capture),
            Some(true)
        );
        // Without a marker nothing is accepted.
        let request = format!("\x1b]633;bmux-input-capture-v1;;{nonce}\x07");
        let (output, replies) = CaptureHandshake::default().process(host, request.as_bytes(), pane);
        assert_eq!(output, request.as_bytes());
        assert_eq!(replies, [] as [u8; 0]);
    }

    /// Read whole, split in two at every byte (so also right before and after every escape) and in
    /// reads of every small size, output gives the same bytes and one answer per request.
    #[test]
    fn requests_and_escapes_split_across_reads_give_the_same_output_and_answers() {
        let host = crate::runtime::PaneRuntimeHost::detached();
        let host = &host;
        let pane = crate::ids::new_uuid();
        let nonces = [crate::ids::new_uuid(), crate::ids::new_uuid()];
        let mut bytes = b"plain \x1b[31mred\x1b[m \x1b]633;A\x07".to_vec();
        let mut expected = bytes.clone();
        for (nonce, after) in nonces.iter().zip([
            // An unmarked request, a request cut short by its successor, and lone escapes.
            &b"\x1b]633;bmux-input-capture-v1;other;x\x07 \x1b]633;bmux-input\x1b"[..],
            &b"\x1b_Gf=32;AAAA\x1b\\end\x1b[1mtext"[..],
        ]) {
            bytes.extend_from_slice(
                format!("\x1b]633;bmux-input-capture-v1;marker;{nonce}\x07").as_bytes(),
            );
            bytes.extend_from_slice(after);
            expected.extend_from_slice(after);
            // Plain bytes end the cut-short request before the next one begins.
            bytes.extend_from_slice(b" next ");
            expected.extend_from_slice(b" next ");
        }
        let read = |reads: &mut dyn Iterator<Item = &[u8]>| {
            let mut parser = CaptureHandshake::with_marker("marker");
            let (mut output, mut replies) = (Vec::new(), Vec::new());
            for read in reads {
                let (public, reply) = parser.process(host, read, pane);
                output.extend(public);
                replies.extend(reply);
            }
            assert_eq!(parser.pending, [] as [u8; 0]);
            (output, replies)
        };
        let whole = read(&mut std::iter::once(&bytes[..]));
        assert_eq!(whole.0, expected);
        let answers = String::from_utf8(whole.1.clone()).unwrap();
        assert_eq!(answers.matches("bmux-input-capture-v1:").count(), 2);
        for nonce in nonces {
            assert!(answers.contains(&nonce.to_string()));
        }
        for at in 0..=bytes.len() {
            let (first, second) = bytes.split_at(at);
            assert_eq!(
                read(&mut [first, second].into_iter()),
                whole,
                "split at {at}"
            );
        }
        for size in 1..64 {
            assert_eq!(read(&mut bytes.chunks(size)), whole, "reads of {size}");
        }
    }

    #[test]
    fn an_unacknowledged_marked_barrier_is_denied_and_reopens_input() {
        let host = crate::runtime::PaneRuntimeHost::detached();
        let host = &host;
        let pane = crate::ids::new_uuid();
        let client = crate::ids::new_uuid();
        let nonce = crate::ids::new_uuid();
        super::super::private_input::register_producer(host, pane, client).unwrap();
        let request = format!("\x1b]633;bmux-input-capture-v1;marker;enter-v2:{nonce}\x07");
        let (output, replies) =
            CaptureHandshake::with_marker("marker").process(host, request.as_bytes(), pane);
        assert_eq!(output, [] as [u8; 0]);
        assert!(
            String::from_utf8(replies)
                .unwrap()
                .ends_with(":enter-v2:denied\x1b[201~")
        );
        assert!(
            super::super::private_input::with_producer_admission(host, pane, client, || ())
                .is_some()
        );
        assert_eq!(
            super::super::private_input::with_capture_barrier(host, pane, |capture| capture),
            Some(false)
        );
    }

    /// A client that cannot take part settles the request at once: the wait
    /// for the others would only hold back the pane's output.
    #[test]
    fn a_refused_barrier_is_answered_before_its_deadline() {
        use super::super::private_input;
        let host = crate::runtime::PaneRuntimeHost::detached();
        let pane = crate::ids::new_uuid();
        let (client, silent) = (crate::ids::new_uuid(), crate::ids::new_uuid());
        private_input::register_producer(&host, pane, client).unwrap();
        private_input::register_producer(&host, pane, silent).unwrap();
        let request = format!(
            "\x1b]633;bmux-input-capture-v1;marker;enter-v2:{}\x07",
            crate::ids::new_uuid()
        );
        let reader_host = host.clone();
        let started = switchy_time::Instant::now();
        let reader = switchy_thread::thread::spawn(move || {
            CaptureHandshake::with_marker("marker").process(&reader_host, request.as_bytes(), pane)
        });
        let barrier = loop {
            if let Some(barrier) = private_input::pending_barriers(&host, client).pop() {
                break barrier;
            }
            switchy_thread::thread::sleep(std::time::Duration::from_millis(1));
        };
        private_input::acknowledge_producer(
            &host,
            pane,
            barrier.nonce,
            barrier.generation,
            client,
            false,
        );
        let (_, replies) = reader.join().unwrap();
        assert!(
            String::from_utf8(replies)
                .unwrap()
                .ends_with(":enter-v2:denied\x1b[201~")
        );
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
    }
}
