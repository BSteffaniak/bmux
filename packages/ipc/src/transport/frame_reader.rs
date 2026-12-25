//! Reads frames from a byte stream, taking many small frames with one read.
//!
//! Every byte received lives in the [`FrameReader`], never in the future that received it, so a
//! read dropped part way (a `select!` or a timeout) loses nothing: the next read goes on from
//! where it stopped.

use super::{IpcReadTiming, IpcTransportError};
use crate::Envelope;
use crate::frame::{
    FrameDecodeError, MAX_COMPRESSED_FRAME_SIZE, MAX_FRAME_PAYLOAD_SIZE, decode_compressed_payload,
    decode_envelope_payload,
};
use std::io;
use std::ops::Range;
use switchy_async::io::{AsyncRead, AsyncReadExt, ReadBuf};
use switchy_time::Instant;

const HEADER_BYTES: usize = 4;

/// Most bytes one read takes. Frames up to this long (with their header) are decoded in place.
pub(super) const READ_BUFFER_BYTES: usize = 64 * 1024;

/// Frames that fit the read buffer, in a row, after which the buffer kept for longer ones is
/// released.
const RELEASE_LARGE_AFTER: u8 = 64;

/// A frame longer than the read buffer, being read into [`FrameReader::large`].
#[derive(Debug, Clone, Copy)]
struct LargeFrame {
    len: usize,
    filled: usize,
}

/// A frame received whole.
enum Received {
    /// This range of the read buffer.
    Buffered(Range<usize>),
    /// The first this many bytes of the buffer for long frames.
    Large(usize),
}

/// The receiving state of one stream: bytes read ahead, and the frame in progress.
#[derive(Default)]
pub(super) struct FrameReader {
    /// `READ_BUFFER_BYTES` long, or empty before the first read.
    buffer: Vec<u8>,
    /// The unread bytes of `buffer`.
    start: usize,
    end: usize,
    /// Reused for every frame longer than `buffer`; as long as the longest of them.
    large: Vec<u8>,
    large_frame: Option<LargeFrame>,
    frames_since_large: u8,
    /// Whether frames carry the compression byte (see `encode_frame_compressed`).
    compressed: bool,
}

impl std::fmt::Debug for FrameReader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never the bytes themselves: they are what the peer sent.
        f.debug_struct("FrameReader")
            .field("buffered", &(self.end - self.start))
            .field("large_frame", &self.large_frame)
            .field("compressed", &self.compressed)
            .finish_non_exhaustive()
    }
}

impl FrameReader {
    /// Expect the compressed frame format from the next frame on, frames already read ahead
    /// included.
    pub(super) const fn enable_compression(&mut self) {
        self.compressed = true;
    }

    /// Receive the next frame. Cancellation safe: see the module.
    pub(super) async fn recv<T>(&mut self, stream: &mut T) -> Result<Envelope, IpcTransportError>
    where
        T: AsyncRead + Unpin,
    {
        let received = self.receive(stream).await?;
        Ok(self.decode(received)?)
    }

    /// [`Self::recv`], timed. Reading the clock is a system call on some machines.
    pub(super) async fn recv_with_timing<T>(
        &mut self,
        stream: &mut T,
    ) -> Result<(Envelope, IpcReadTiming), IpcTransportError>
    where
        T: AsyncRead + Unpin,
    {
        let started = Instant::now();
        let received = self.receive(stream).await?;
        let read = Instant::now();
        let envelope = self.decode(received)?;
        Ok((
            envelope,
            IpcReadTiming {
                socket_read_us: (read - started).as_micros(),
                frame_decode_us: read.elapsed().as_micros(),
            },
        ))
    }

    async fn receive<T>(&mut self, stream: &mut T) -> Result<Received, IpcTransportError>
    where
        T: AsyncRead + Unpin,
    {
        loop {
            if let Some(received) = self.next_received()? {
                return Ok(received);
            }
            self.fill(stream).await?;
        }
    }

    fn decode(&mut self, received: Received) -> Result<Envelope, FrameDecodeError> {
        let payload = match received {
            Received::Buffered(range) => &self.buffer[range],
            Received::Large(len) => &self.large[..len],
        };
        let decoded = if self.compressed {
            decode_compressed_payload(payload)
        } else {
            decode_envelope_payload(payload)
        };
        self.release_large_when_unused();
        decoded
    }

    /// Hand bytes read ahead to a raw reader of the same stream; false when there are none.
    ///
    /// # Errors
    /// A frame is part read: its bytes no longer line up with the stream's.
    pub(super) fn read_buffered(&mut self, buf: &mut ReadBuf<'_>) -> io::Result<bool> {
        if self.large_frame.is_some() {
            return Err(io::Error::other("a frame of this stream is part read"));
        }
        let taken = (self.end - self.start).min(buf.remaining());
        buf.put_slice(&self.buffer[self.start..self.start + taken]);
        self.start += taken;
        Ok(taken > 0)
    }

    const fn max_len(&self) -> usize {
        if self.compressed {
            MAX_COMPRESSED_FRAME_SIZE
        } else {
            MAX_FRAME_PAYLOAD_SIZE
        }
    }

    /// The length the buffered header declares, or `None` before a whole header is here.
    fn declared_len(&self) -> Result<Option<usize>, FrameDecodeError> {
        let Some(header) = self.buffer[self.start..self.end].first_chunk::<HEADER_BYTES>() else {
            return Ok(None);
        };
        // The length is untrusted: refuse it before allocating for it.
        let actual = u32::from_le_bytes(*header) as usize;
        let max = self.max_len();
        if actual > max {
            return Err(FrameDecodeError::PayloadTooLarge { actual, max });
        }
        Ok(Some(actual))
    }

    /// The next frame if all of it is here, consumed. Starts a long frame once its header is.
    fn next_received(&mut self) -> Result<Option<Received>, FrameDecodeError> {
        if let Some(LargeFrame { len, filled }) = self.large_frame {
            if filled < len {
                return Ok(None);
            }
            self.large_frame = None;
            self.frames_since_large = 0;
            return Ok(Some(Received::Large(len)));
        }
        let Some(len) = self.declared_len()? else {
            return Ok(None);
        };
        let payload = self.start + HEADER_BYTES;
        if HEADER_BYTES + len > READ_BUFFER_BYTES {
            self.start_large(len);
            return Ok(None);
        }
        if self.end < payload + len {
            return Ok(None);
        }
        self.start = payload + len;
        self.frames_since_large = self.frames_since_large.saturating_add(1);
        Ok(Some(Received::Buffered(payload..payload + len)))
    }

    /// Move what is buffered of a long frame to its own buffer. It is longer than the read
    /// buffer, so nothing after it was read.
    fn start_large(&mut self, len: usize) {
        if self.large.len() < len {
            // Free the old one first, and take fresh zeroed pages: only what arrives is written.
            self.large = Vec::new();
            self.large = vec![0; len.next_power_of_two().min(self.max_len()).max(len)];
        }
        let buffered = &self.buffer[self.start + HEADER_BYTES..self.end];
        self.large[..buffered.len()].copy_from_slice(buffered);
        self.large_frame = Some(LargeFrame {
            len,
            filled: buffered.len(),
        });
        self.start = self.end;
    }

    /// Read once: ahead into the read buffer, or a long frame's own bytes.
    async fn fill<T>(&mut self, stream: &mut T) -> Result<(), IpcTransportError>
    where
        T: AsyncRead + Unpin,
    {
        // A read future is ready in the poll that received its bytes, and the counts below
        // move in that same poll: a dropped `fill` received nothing.
        let read = if let Some(LargeFrame { len, filled }) = &mut self.large_frame {
            let read = stream.read(&mut self.large[*filled..*len]).await?;
            *filled += read;
            read
        } else {
            self.make_room();
            let read = stream.read(&mut self.buffer[self.end..]).await?;
            self.end += read;
            read
        };
        if read == 0 {
            return Err(io::Error::from(io::ErrorKind::UnexpectedEof).into());
        }
        Ok(())
    }

    /// Make the read buffer able to hold the frame it begins with.
    fn make_room(&mut self) {
        if self.buffer.is_empty() {
            self.buffer = vec![0; READ_BUFFER_BYTES];
        }
        if self.start == self.end {
            self.start = 0;
            self.end = 0;
        } else if self.start > 0 {
            // Only the beginning of one frame is left here.
            self.buffer.copy_within(self.start..self.end, 0);
            self.end -= self.start;
            self.start = 0;
        }
    }

    fn release_large_when_unused(&mut self) {
        if self.frames_since_large >= RELEASE_LARGE_AFTER && self.large_frame.is_none() {
            self.large = Vec::new();
        }
    }
}

#[cfg(test)]
#[path = "frame_reader_tests.rs"]
mod tests;
