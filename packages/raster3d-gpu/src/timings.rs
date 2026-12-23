//! How long the GPU takes for a frame, where it can say.

use std::time::Duration;

use bmux_gpu::wgpu;
use bmux_gpu::{GpuContext, ReadbackRing, Ticket};

/// Frames whose time may be on its way at once; those beyond go unmeasured.
const FRAMES: usize = 4;

#[derive(Debug)]
struct Pending {
    ticket: Ticket,
    submitted: bool,
}

/// Timestamps at the start and the end of each frame.
#[derive(Debug)]
pub struct Timings {
    queries: wgpu::QuerySet,
    resolved: wgpu::Buffer,
    ring: ReadbackRing<FRAMES>,
    pending: Vec<Pending>,
    period: f64,
    last: Option<Duration>,
}

/// Where one frame's timestamps go.
pub const START: u32 = 0;
pub const END: u32 = 1;

impl Timings {
    /// `None` when the device has no timestamps.
    pub fn new(context: &GpuContext) -> Option<Self> {
        context.granted().timestamps.then(|| {
            let device = context.device();
            Self {
                queries: device.create_query_set(&wgpu::QuerySetDescriptor {
                    label: Some("raster3d timings"),
                    ty: wgpu::QueryType::Timestamp,
                    count: 2,
                }),
                resolved: device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some("raster3d timings"),
                    size: 256,
                    usage: wgpu::BufferUsages::QUERY_RESOLVE | wgpu::BufferUsages::COPY_SRC,
                    mapped_at_creation: false,
                }),
                ring: ReadbackRing::new(context, "raster3d timings"),
                pending: Vec::new(),
                period: f64::from(context.queue().get_timestamp_period()),
                last: None,
            }
        })
    }

    pub const fn queries(&self) -> &wgpu::QuerySet {
        &self.queries
    }

    /// After the frame's last pass.
    pub fn record(&mut self, encoder: &mut wgpu::CommandEncoder) {
        encoder.resolve_query_set(&self.queries, 0..2, &self.resolved, 0);
        if let Some(ticket) = self.ring.copy_buffer(encoder, &self.resolved, 0, 16) {
            self.pending.push(Pending {
                ticket,
                submitted: false,
            });
        }
    }

    pub fn submitted(&mut self, submission: &wgpu::SubmissionIndex) {
        for pending in &mut self.pending {
            if !pending.submitted {
                self.ring.submitted(&pending.ticket, submission.clone());
                pending.submitted = true;
            }
        }
    }

    /// The time of the newest frame known.
    pub fn latest(&mut self) -> Option<Duration> {
        for pending in std::mem::take(&mut self.pending) {
            if !pending.submitted {
                self.pending.push(pending);
                continue;
            }
            let read = self.ring.take(pending.ticket, |read| {
                let mut words = read.bytes.chunks_exact(8).map(|word| {
                    word.try_into().map_or(0, u64::from_le_bytes)
                });
                [words.next().unwrap_or(0), words.next().unwrap_or(0)]
            });
            match read {
                Ok(Ok([start, end])) => {
                    #[allow(clippy::cast_precision_loss)] // A frame's ticks are few.
                    let ticks = end.saturating_sub(start) as f64;
                    self.last = Some(Duration::from_secs_f64(ticks * self.period * 1e-9));
                }
                Ok(Err(ticket)) => self.pending.push(Pending {
                    ticket,
                    submitted: true,
                }),
                Err(_) => {}
            }
        }
        self.last
    }
}
