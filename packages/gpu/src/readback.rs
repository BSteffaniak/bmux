//! Reading GPU results back without stopping for them.

use crate::GpuContext;
use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::{Duration, Instant};
use switchy_error_derive::Error;
use wgpu::{BufferUsages, COPY_BUFFER_ALIGNMENT, COPY_BYTES_PER_ROW_ALIGNMENT};

const PENDING: u8 = 0;
const READY: u8 = 1;
const FAILED: u8 = 2;

/// How long to sleep between looks for an answer another thread is passing on.
const PASSING_ON: Duration = Duration::from_micros(20);

/// Why a readback gave nothing.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum ReadbackError {
    /// The GPU did not finish in time.
    #[error("the GPU did not finish within {0:?}")]
    Timeout(Duration),
    /// The device was lost, or refused to map the buffer.
    #[error("the GPU result could not be read: {0}")]
    Failed(String),
    /// The ticket was already taken, or is another ring's.
    #[error("no such readback")]
    Unknown,
}

/// One readback in flight.
#[derive(Debug, PartialEq, Eq)]
#[must_use = "the ring's buffer stays taken until the ticket is read or discarded"]
pub struct Ticket {
    slot: usize,
    serial: u64,
}

/// Bytes read back.
#[derive(Clone, Copy)]
pub struct Readback<'a> {
    /// The bytes, rows of a texture padded to [`Self::bytes_per_row`].
    pub bytes: &'a [u8],
    /// Distance between the starts of a texture's rows; the whole length for a buffer.
    pub bytes_per_row: usize,
    /// The part of each row that holds data.
    pub row_bytes: usize,
}

impl fmt::Debug for Readback<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Readback")
            .field("bytes", &self.bytes.len())
            .field("bytes_per_row", &self.bytes_per_row)
            .field("row_bytes", &self.row_bytes)
            .finish()
    }
}

impl<'a> Readback<'a> {
    /// The rows without their padding.
    pub fn rows(&self) -> impl Iterator<Item = &'a [u8]> {
        self.bytes
            .chunks(self.bytes_per_row.max(1))
            .map(move |row| &row[..self.row_bytes.min(row.len())])
    }

    /// Everything without padding, copied.
    #[must_use]
    pub fn to_vec(&self) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(self.bytes.len());
        for row in self.rows() {
            bytes.extend_from_slice(row);
        }
        bytes
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum State {
    Free,
    /// The copy is in an encoder.
    Recorded,
    /// Submitted, and asked to be mapped.
    Mapping,
    /// As `Mapping`, but nobody wants it any more.
    Discarded,
}

struct Slot {
    buffer: Option<wgpu::Buffer>,
    state: State,
    serial: u64,
    /// What the map callback found; a new one per readback, so a late callback cannot
    /// speak for the next.
    mapped: Arc<AtomicU8>,
    submission: Option<wgpu::SubmissionIndex>,
    size: u64,
    bytes_per_row: usize,
    row_bytes: usize,
}

/// `N` buffers taking turns to carry results back.
///
/// Record a copy into an encoder, submit it,
/// tell the ring ([`Self::submitted`]), then read it when it is there: this frame with
/// [`Self::wait`], or a later one with [`Self::take`]. With every buffer taken, a copy is
/// refused and the renderer skips it or waits.
pub struct ReadbackRing<const N: usize> {
    context: GpuContext,
    label: &'static str,
    slots: [Slot; N],
    serial: u64,
}

impl<const N: usize> fmt::Debug for ReadbackRing<N> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ReadbackRing")
            .field("label", &self.label)
            .field("slots", &self.slots.each_ref().map(|slot| slot.state))
            .finish_non_exhaustive()
    }
}

impl<const N: usize> ReadbackRing<N> {
    /// A ring on `context`. Buffers are made when first needed and grow as they must.
    #[must_use]
    pub fn new(context: &GpuContext, label: &'static str) -> Self {
        Self {
            context: context.clone(),
            label,
            slots: std::array::from_fn(|_| Slot {
                buffer: None,
                state: State::Free,
                serial: 0,
                mapped: Arc::default(),
                submission: None,
                size: 0,
                bytes_per_row: 0,
                row_bytes: 0,
            }),
            serial: 0,
        }
    }

    /// Whether a copy would find a buffer, as far as the device has said when it was last
    /// polled: a discarded result keeps its buffer until the GPU is done with it.
    #[must_use]
    pub fn has_room(&mut self) -> bool {
        self.reclaim();
        self.slots.iter().any(|slot| slot.state == State::Free)
    }

    /// Takes a free buffer of at least `size` bytes.
    fn reserve(&mut self, size: u64, bytes_per_row: usize, row_bytes: usize) -> Option<Ticket> {
        self.reclaim();
        // The least recently used one, so that the driver is surely done with it.
        let at = (0..N)
            .filter(|&at| self.slots[at].state == State::Free)
            .min_by_key(|&at| self.slots[at].serial)?;
        self.serial += 1;
        let slot = &mut self.slots[at];
        if slot
            .buffer
            .as_ref()
            .is_none_or(|buffer| buffer.size() < size)
        {
            slot.buffer = Some(
                self.context
                    .device()
                    .create_buffer(&wgpu::BufferDescriptor {
                        label: Some(self.label),
                        size: size.next_multiple_of(COPY_BUFFER_ALIGNMENT).max(256),
                        usage: BufferUsages::COPY_DST | BufferUsages::MAP_READ,
                        mapped_at_creation: false,
                    }),
            );
        }
        slot.state = State::Recorded;
        slot.serial = self.serial;
        slot.mapped = Arc::default();
        slot.submission = None;
        slot.size = size;
        slot.bytes_per_row = bytes_per_row;
        slot.row_bytes = row_bytes;
        Some(Ticket {
            slot: at,
            serial: self.serial,
        })
    }

    /// Records copying `size` bytes of `source` from `offset`, both multiples of 4. `None`
    /// when every buffer is taken.
    pub fn copy_buffer(
        &mut self,
        encoder: &mut wgpu::CommandEncoder,
        source: &wgpu::Buffer,
        offset: u64,
        size: u64,
    ) -> Option<Ticket> {
        let bytes = usize::try_from(size).ok()?;
        let ticket = self.reserve(size, bytes, bytes)?;
        let buffer = self.slots[ticket.slot].buffer.as_ref()?;
        encoder.copy_buffer_to_buffer(source, offset, buffer, 0, size);
        Some(ticket)
    }

    /// Records copying the first mip level and layer of an uncompressed colour texture.
    /// `None` when every buffer is taken or the format has no single texel size.
    pub fn copy_texture(
        &mut self,
        encoder: &mut wgpu::CommandEncoder,
        source: &wgpu::Texture,
    ) -> Option<Ticket> {
        let texel = source.format().block_copy_size(None)?;
        let row = source.width() * texel;
        let padded = row.next_multiple_of(COPY_BYTES_PER_ROW_ALIGNMENT);
        let size = u64::from(padded) * u64::from(source.height());
        let ticket = self.reserve(
            size,
            usize::try_from(padded).ok()?,
            usize::try_from(row).ok()?,
        )?;
        let buffer = self.slots[ticket.slot].buffer.as_ref()?;
        encoder.copy_texture_to_buffer(
            source.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(padded),
                    rows_per_image: None,
                },
            },
            wgpu::Extent3d {
                depth_or_array_layers: 1,
                ..source.size()
            },
        );
        Some(ticket)
    }

    fn slot(&mut self, ticket: &Ticket) -> Option<&mut Slot> {
        self.slots
            .get_mut(ticket.slot)
            .filter(|slot| slot.serial == ticket.serial)
    }

    /// Says that the encoder holding the copy was submitted, as `Queue::submit` returned; the
    /// result is asked for from here on.
    pub fn submitted(&mut self, ticket: &Ticket, submission: wgpu::SubmissionIndex) {
        let Some(slot) = self.slot(ticket) else {
            return;
        };
        if slot.state != State::Recorded {
            return;
        }
        slot.state = State::Mapping;
        slot.submission = Some(submission);
        let mapped = Arc::clone(&slot.mapped);
        if let Some(buffer) = &slot.buffer {
            buffer
                .slice(..slot.size)
                .map_async(wgpu::MapMode::Read, move |result| {
                    let state = if result.is_ok() { READY } else { FAILED };
                    mapped.store(state, Ordering::Release);
                });
        }
    }

    /// Whether [`Self::take`] would have an answer for `ticket`, as far as the device has said
    /// when it was last polled. This does not poll it.
    #[must_use]
    pub fn arrived(&self, ticket: &Ticket) -> bool {
        self.slots.get(ticket.slot).is_none_or(|slot| {
            slot.serial != ticket.serial || slot.mapped.load(Ordering::Acquire) != PENDING
        })
    }

    /// Reads the result if it is there, without waiting: `Ok(Err(ticket))` gives the ticket
    /// back when it is not there yet.
    ///
    /// # Errors
    ///
    /// * The device was lost, or the ticket is not this ring's.
    pub fn take<R>(
        &mut self,
        ticket: Ticket,
        read: impl FnOnce(Readback<'_>) -> R,
    ) -> Result<Result<R, Ticket>, ReadbackError> {
        self.poll(wgpu::PollType::Poll)?;
        self.finish(ticket, read)
    }

    /// Waits up to `timeout` for the result and reads it. After a timeout the ticket is
    /// discarded.
    ///
    /// # Errors
    ///
    /// * The GPU did not finish in time, the device was lost, or the ticket is not this
    ///   ring's.
    pub fn wait<R>(
        &mut self,
        ticket: Ticket,
        timeout: Duration,
        read: impl FnOnce(Readback<'_>) -> R,
    ) -> Result<R, ReadbackError> {
        let submission_index = self
            .slot(&ticket)
            .ok_or(ReadbackError::Unknown)?
            .submission
            .take();
        let start = Instant::now();
        let waited = self.poll(wgpu::PollType::Wait {
            submission_index,
            timeout: Some(timeout),
        });
        if let Err(error) = waited {
            self.discard(ticket);
            return Err(match error {
                ReadbackError::Timeout(_) => ReadbackError::Timeout(timeout),
                error => error,
            });
        }
        // Another thread that polls this device may have taken the answer, and pass it on only
        // after this wait has ended.
        while self.is_mapping(&ticket) && !self.arrived(&ticket) && start.elapsed() < timeout {
            std::thread::sleep(PASSING_ON);
        }
        self.finish(ticket, read)?.map_err(|ticket| {
            self.discard(ticket);
            ReadbackError::Timeout(timeout)
        })
    }

    fn is_mapping(&self, ticket: &Ticket) -> bool {
        self.slots
            .get(ticket.slot)
            .is_some_and(|slot| slot.serial == ticket.serial && slot.state == State::Mapping)
    }

    fn poll(&self, how: wgpu::PollType) -> Result<(), ReadbackError> {
        let polled = self.context.device().poll(how);
        if self.context.is_lost() {
            return Err(ReadbackError::Failed(
                self.context
                    .lost_reason()
                    .unwrap_or_else(|| "the device was lost".into()),
            ));
        }
        match polled {
            Ok(_) => Ok(()),
            Err(wgpu::PollError::Timeout) => Err(ReadbackError::Timeout(Duration::ZERO)),
            Err(error) => Err(ReadbackError::Failed(error.to_string())),
        }
    }

    fn finish<R>(
        &mut self,
        ticket: Ticket,
        read: impl FnOnce(Readback<'_>) -> R,
    ) -> Result<Result<R, Ticket>, ReadbackError> {
        let slot = self.slot(&ticket).ok_or(ReadbackError::Unknown)?;
        if slot.state != State::Mapping {
            return if slot.state == State::Recorded {
                Ok(Err(ticket))
            } else {
                Err(ReadbackError::Unknown)
            };
        }
        match slot.mapped.load(Ordering::Acquire) {
            PENDING => Ok(Err(ticket)),
            READY => {
                let buffer = slot.buffer.as_ref().ok_or(ReadbackError::Unknown)?;
                let result = match buffer.slice(..slot.size).get_mapped_range() {
                    Ok(bytes) => Ok(Ok(read(Readback {
                        bytes: &bytes,
                        bytes_per_row: slot.bytes_per_row,
                        row_bytes: slot.row_bytes,
                    }))),
                    Err(error) => Err(ReadbackError::Failed(error.to_string())),
                };
                buffer.unmap();
                slot.state = State::Free;
                result
            }
            _ => {
                slot.state = State::Free;
                Err(ReadbackError::Failed(
                    "the buffer could not be mapped".into(),
                ))
            }
        }
    }

    /// Gives up on a result. Its buffer comes back once the GPU is done with it.
    #[allow(clippy::needless_pass_by_value)] // Discarding ends the ticket.
    pub fn discard(&mut self, ticket: Ticket) {
        if let Some(slot) = self.slot(&ticket) {
            slot.state = match slot.state {
                State::Mapping => State::Discarded,
                // The copy may still be submitted later; a new buffer avoids its writes.
                State::Recorded => {
                    slot.buffer = None;
                    State::Free
                }
                state => state,
            };
        }
    }

    fn reclaim(&mut self) {
        for slot in &mut self.slots {
            if slot.state != State::Discarded {
                continue;
            }
            match slot.mapped.load(Ordering::Acquire) {
                PENDING => {}
                READY => {
                    if let Some(buffer) = &slot.buffer {
                        buffer.unmap();
                    }
                    slot.state = State::Free;
                }
                _ => slot.state = State::Free,
            }
        }
    }
}
