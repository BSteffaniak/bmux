//! Input too large for one message on its way to a pane.
//!
//! Keys go to a pane one way: nobody waits for an answer, so a refusal is never heard. That is
//! right for a key and wrong for a large paste: the server refuses a message over its size
//! limit, and the paste was gone without a word. Large input is therefore sent in parts, each
//! only after the pane has taken the one before, so it arrives whole and in order at the speed
//! the pane's program reads. A program that reads nothing for a while (it is busy, or a shell
//! runs something else) only delays it: the server says how much it took, and the rest is
//! offered again until it reads on. Whatever else is sent to that pane meanwhile waits behind
//! it; other panes are not affected.
//!
//! When a part is refused, the connection is lost or the session is left, the rest is dropped,
//! what was typed after it is dropped too (a command line must not run half a paste), and the
//! caller tells the user.
//!
//! A server without `pane-runtime-partial-input-v1` cannot say that a program is not reading.
//! It gets input that fits one message whole and one way (its program reads all of it later),
//! and only larger input in answered parts, which end when the program pauses.
use super::background_call::{BackgroundCall, RecvError};
use crate::pane_runtime_client::{StreamingAttachInputExt, start_pipelined_typed_call};
use bmux_client::{ClientError, StreamingBmuxClient};
use bmux_pane_runtime_plugin_api::pane_runtime_commands::{self as commands, PaneCommandError};
use bmux_pane_runtime_plugin_api::pane_runtime_partial_input_v1 as partial_input;
use std::collections::VecDeque;
use std::task::Poll;
use std::time::Duration;
use switchy_uuid::Uuid;

/// The size of a part. The connection's other input waits while one part is written, so a part
/// is far below the server's limit of 64 KiB for one message.
pub(super) const PART: usize = 8 * 1024;

/// The most a server takes in one message.
const MESSAGE: usize = 64 * 1024;

/// The most input kept for all panes together.
const LIMIT: usize = 16 * 1024 * 1024;

/// How long a program that reads nothing is left alone before it is offered the rest again:
/// twice as long each time, up to [`LONGEST_PAUSE`].
const PAUSE: Duration = Duration::from_millis(50);
const LONGEST_PAUSE: Duration = Duration::from_secs(1);

/// How long leaving a session waits for the pane's answer to one message.
const LEAVE_WAIT: Duration = Duration::from_millis(500);

const PASTE_START: &[u8] = b"\x1b[200~";
const PASTE_END: &[u8] = b"\x1b[201~";

#[derive(Clone, Copy, PartialEq, Eq)]
enum PartKind {
    /// Of large input.
    Large,
    /// The last one of a bracketed paste.
    PasteEnd,
    /// Only the end marker, for a program left in the middle of a stopped paste.
    EndMarker,
    /// Small input that waited behind large input.
    Typed,
}

struct Part {
    /// What the pane has not taken yet.
    bytes: Vec<u8>,
    kind: PartKind,
}

/// What became of the part sent last.
enum Reply {
    /// The pane took this many bytes of it.
    Taken(usize),
    Refused(Refusal),
    /// The server only takes whole messages.
    TakesWholeMessages,
    /// Nothing was sent: the program was left alone for a while.
    Paused,
}

impl Part {
    fn opens_paste(&self) -> bool {
        self.kind == PartKind::Large && self.bytes.starts_with(PASTE_START)
    }
}

struct Transfer {
    session: Uuid,
    pane: Uuid,
    /// The first one is on its way while `in_flight`.
    parts: VecDeque<Part>,
    call: BackgroundCall<Reply>,
    in_flight: bool,
    /// How long the program is left alone the next time it reads nothing.
    pause: Duration,
    /// The program was sent the start of a bracketed paste and not yet its end.
    paste_open: bool,
    /// The pane refused the end of a stopped paste: it is sent again before the next input.
    waiting: bool,
}

/// Why a part did not arrive.
struct Refusal {
    reason: String,
    /// The pane is gone, and what it was sent with it.
    gone: bool,
}

/// Input over [`PART`] bytes on its way to panes, and what waits behind it.
#[derive(Default)]
pub(super) struct PaneTransfers {
    transfers: Vec<Transfer>,
    /// The connection's server only takes whole messages.
    whole_messages: bool,
}

impl PaneTransfers {
    /// Send `bytes` to `pane`: at once and one way, or in parts when they are large or
    /// something large is still on its way there. `Ok(Err(reason))` when there is no room for
    /// them; nothing of them is sent then.
    pub(super) async fn send(
        &mut self,
        client: &mut StreamingBmuxClient,
        session: Uuid,
        pane: Uuid,
        bytes: Vec<u8>,
    ) -> Result<Result<(), String>, ClientError> {
        let index = self
            .transfers
            .iter()
            .position(|transfer| transfer.session == session && transfer.pane == pane);
        let one_way = if self.whole_messages { MESSAGE } else { PART };
        if index.is_none() && bytes.len() <= one_way {
            client
                .send_one_way_pane_direct_input(session, pane, bytes)
                .await?;
            return Ok(Ok(()));
        }
        let kept: usize = self
            .transfers
            .iter()
            .flat_map(|transfer| &transfer.parts)
            .map(|part| part.bytes.len())
            .sum();
        if kept.saturating_add(bytes.len()) > LIMIT {
            return Ok(Err(format!(
                "Not sent: more than {} MiB are waiting to be read",
                LIMIT / (1024 * 1024)
            )));
        }
        let index = index.unwrap_or_else(|| {
            self.transfers.push(Transfer {
                session,
                pane,
                parts: VecDeque::new(),
                call: BackgroundCall::new(),
                in_flight: false,
                pause: PAUSE,
                paste_open: false,
                waiting: false,
            });
            self.transfers.len() - 1
        });
        let transfer = &mut self.transfers[index];
        transfer.waiting = false;
        transfer.push(bytes);
        transfer.advance(client, self.whole_messages).await;
        Ok(Ok(()))
    }

    /// The next answer to a part; pending while none is on its way.
    pub(super) async fn answered(&mut self) -> PartAnswer {
        std::future::poll_fn(|context| {
            for (index, transfer) in self.transfers.iter_mut().enumerate() {
                let answer = std::pin::pin!(transfer.call.finished()).poll(context);
                if let Poll::Ready(result) = answer {
                    return Poll::Ready(PartAnswer { index, result });
                }
            }
            Poll::Pending
        })
        .await
    }

    /// Go on after `answer`: send the next part, or stop. Returns what to tell the user.
    pub(super) async fn proceed(
        &mut self,
        client: &mut StreamingBmuxClient,
        answer: PartAnswer,
    ) -> Option<String> {
        let transfer = &mut self.transfers[answer.index];
        let mut notice = None;
        match answer.result {
            Ok(Reply::Taken(count)) => notice = transfer.took(count),
            Ok(Reply::Paused) => {}
            Ok(Reply::Refused(refusal)) => notice = transfer.stop(&refusal.reason, refusal.gone),
            Ok(Reply::TakesWholeMessages) => {
                self.whole_messages = true;
                transfer.in_flight = false;
                let left: usize = transfer.parts.iter().map(|part| part.bytes.len()).sum();
                if left <= MESSAGE {
                    let bytes = transfer.parts.drain(..).flat_map(|part| part.bytes);
                    let sent = client
                        .send_one_way_pane_direct_input(
                            transfer.session,
                            transfer.pane,
                            bytes.collect(),
                        )
                        .await;
                    if let Err(error) = sent {
                        notice = Some(format!("Paste stopped: {error}"));
                    }
                }
            }
            Err(_) => notice = transfer.stop("no answer", false),
        }
        transfer.advance(client, self.whole_messages).await;
        if transfer.finished() {
            self.transfers.remove(answer.index);
        }
        notice
    }

    /// The view leaves the session it shows, after which the client may not write there: drop
    /// what is left, and end the bracketed pastes programs are in the middle of. A program that
    /// is not reading now gets its end marker only when this attachment writes to it again.
    /// Returns what to tell the user.
    pub(super) async fn leave(&mut self, client: &mut StreamingBmuxClient) -> Option<String> {
        let mut notice = None;
        for transfer in &mut self.transfers {
            // Its answer says whether the program is in the middle of a paste.
            transfer.await_answer().await;
            transfer.call.cancel();
            let was_waiting = transfer.waiting;
            notice = transfer.stop("its session was left", false).or(notice);
            if !was_waiting {
                transfer.waiting = false;
                transfer.advance(client, self.whole_messages).await;
                transfer.await_answer().await;
                transfer.call.cancel();
                transfer.in_flight = false;
            }
            transfer.waiting = true;
        }
        self.transfers.retain(|transfer| !transfer.finished());
        notice
    }

    /// The connection is gone, and with it the parts it carried. Returns what to tell the user.
    pub(super) fn connection_lost(&mut self) -> Option<String> {
        let mut notice = None;
        for transfer in &mut self.transfers {
            transfer.call.cancel();
            notice = transfer.stop("the connection was lost", false).or(notice);
            // Its end is sent once the pane is sent something again.
            transfer.waiting = true;
        }
        self.transfers.retain(|transfer| !transfer.finished());
        self.whole_messages = false;
        notice
    }
}

/// How the pane answered one part.
pub(super) struct PartAnswer {
    index: usize,
    result: Result<Reply, RecvError>,
}

impl Transfer {
    fn push(&mut self, mut bytes: Vec<u8>) {
        if bytes.len() <= PART {
            // Not to one that is on its way.
            if (!self.in_flight || self.parts.len() > 1)
                && let Some(last) = self.parts.back_mut()
                && last.kind == PartKind::Typed
                && last.bytes.len() + bytes.len() <= PART
            {
                last.bytes.append(&mut bytes);
                return;
            }
            self.parts.push_back(Part {
                bytes,
                kind: PartKind::Typed,
            });
            return;
        }
        let bracketed = bytes.starts_with(PASTE_START);
        let count = bytes.len().div_ceil(PART);
        for (index, part) in bytes.chunks(PART).enumerate() {
            self.parts.push_back(Part {
                bytes: part.to_vec(),
                kind: if bracketed && index + 1 == count {
                    PartKind::PasteEnd
                } else {
                    PartKind::Large
                },
            });
        }
    }

    /// Send the next part, unless one is on its way.
    async fn advance(&mut self, client: &mut StreamingBmuxClient, whole_messages: bool) {
        if self.call.running() || self.waiting {
            return;
        }
        let Some(part) = self.parts.front() else {
            return;
        };
        self.in_flight = true;
        let (session, pane, bytes) = (self.session, self.pane, part.bytes.clone());
        let answer = start_pipelined_typed_call(client, move |mut capture| async move {
            let answer = if whole_messages {
                commands::client::pane_direct_input(&mut capture, session, pane, bytes)
                    .await
                    .map(|answer| answer.map(|_| Reply::Taken(usize::MAX)))
            } else {
                partial_input::client::write_some(&mut capture, session, pane, bytes)
                    .await
                    .map(|answer| answer.map(|count| Reply::Taken(count as usize)))
            };
            match answer {
                Ok(Ok(reply)) => reply,
                Ok(Err(error)) => Reply::Refused(error.into()),
                Err(error) if !whole_messages && error.is_service_absent() => {
                    Reply::TakesWholeMessages
                }
                Err(error) => Reply::Refused(Refusal {
                    reason: error.to_string(),
                    gone: false,
                }),
            }
        })
        .await;
        self.call.run(answer);
    }

    /// The pane took `count` bytes of the part on its way. Returns what to tell the user.
    fn took(&mut self, count: usize) -> Option<String> {
        self.in_flight = false;
        let part = self.parts.front_mut()?;
        if count == 0 && !part.bytes.is_empty() {
            let pause = self.pause;
            self.pause = (pause * 2).min(LONGEST_PAUSE);
            self.call.run(async move {
                switchy_async::time::sleep(pause).await;
                Reply::Paused
            });
            // Once a pause, when it is clear that it is one.
            return (pause < LONGEST_PAUSE && self.pause == LONGEST_PAUSE)
                .then(|| "The pane is not reading: the rest of the input waits".to_owned());
        }
        self.pause = PAUSE;
        self.paste_open |= part.opens_paste();
        part.bytes.drain(..count.min(part.bytes.len()));
        if part.bytes.is_empty()
            && let Some(part) = self.parts.pop_front()
            && matches!(part.kind, PartKind::PasteEnd | PartKind::EndMarker)
        {
            self.paste_open = false;
        }
        None
    }

    /// Wait a moment for the answer to the part on its way, and note what the pane took.
    async fn await_answer(&mut self) {
        if !self.in_flight {
            return;
        }
        match switchy_async::time::timeout(LEAVE_WAIT, self.call.finished()).await {
            Ok(Ok(Reply::Taken(count))) => drop(self.took(count)),
            Ok(Ok(Reply::TakesWholeMessages)) => self.in_flight = false,
            // Unknown: the program may have been sent it.
            Ok(Ok(Reply::Refused(_) | Reply::Paused) | Err(_)) | Err(_) => {}
        }
    }

    /// Drop what is left after a refusal, except the end marker a program in the middle of a
    /// bracketed paste still needs: without it, it would take all later keys as pasted.
    fn stop(&mut self, reason: &str, gone: bool) -> Option<String> {
        let unsure = std::mem::take(&mut self.in_flight);
        let refused_end = unsure
            && self
                .parts
                .front()
                .is_some_and(|part| part.kind == PartKind::EndMarker);
        // The program may have been sent the part that got no answer.
        self.paste_open |= unsure && self.parts.front().is_some_and(Part::opens_paste);
        self.pause = PAUSE;
        let kinds: Vec<PartKind> = self.parts.drain(..).map(|part| part.kind).collect();
        if self.paste_open && !gone {
            // Refused again: the client may not write there now. The next input to the pane
            // tries again.
            self.waiting = refused_end;
            self.parts.push_back(Part {
                bytes: PASTE_END.to_vec(),
                kind: PartKind::EndMarker,
            });
        }
        let typed = kinds.contains(&PartKind::Typed);
        if kinds
            .iter()
            .any(|kind| matches!(kind, PartKind::Large | PartKind::PasteEnd))
        {
            let typed = if typed {
                "; what was typed after it was not sent"
            } else {
                ""
            };
            Some(format!("Paste stopped: {reason}{typed}"))
        } else {
            typed.then(|| format!("Not sent: {reason}"))
        }
    }

    fn finished(&self) -> bool {
        self.parts.is_empty() && !self.call.running()
    }
}

impl From<PaneCommandError> for Refusal {
    fn from(error: PaneCommandError) -> Self {
        let (reason, gone) = match error {
            PaneCommandError::SessionNotFound | PaneCommandError::PaneNotFound => {
                ("the pane is gone".to_owned(), true)
            }
            PaneCommandError::Denied { reason } | PaneCommandError::Failed { reason } => {
                (reason, false)
            }
        };
        Self { reason, gone }
    }
}
