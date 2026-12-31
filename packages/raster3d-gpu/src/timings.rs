//! How long the GPU takes for a frame, where it can say.

use std::time::Duration;

use bmux_gpu::wgpu;
use bmux_gpu::{GpuContext, PassTimes};

/// The start and the end of each frame.
#[derive(Debug)]
pub struct Timings {
    times: PassTimes<()>,
    last: Option<Duration>,
}

/// Where one frame's timestamps go.
pub const START: u32 = 0;
pub const END: u32 = 1;

impl Timings {
    /// `None` when the device has no timestamps.
    pub fn new(context: &GpuContext) -> Option<Self> {
        Some(Self {
            times: PassTimes::new(context, "raster3d timings", 1)?,
            last: None,
        })
    }

    /// For the next frame. `None` when it goes unmeasured.
    pub fn queries(&mut self) -> Option<&wgpu::QuerySet> {
        self.collect();
        self.times.queries()
    }

    /// After the frame's last pass.
    pub fn record(&mut self, encoder: &mut wgpu::CommandEncoder) {
        self.times.finish(encoder, 1, ());
    }

    pub fn submitted(&mut self, submission: &wgpu::SubmissionIndex) {
        self.times.submitted(submission);
    }

    fn collect(&mut self) {
        self.times.poll();
        while let Some(((), spans)) = self.times.take(|()| true) {
            if let Some(Some(span)) = spans.first() {
                #[allow(clippy::cast_precision_loss)] // A frame's ticks are few.
                let ticks = span.ticks() as f64;
                let time = Duration::from_secs_f64(ticks * self.times.period() * 1e-9);
                self.last = Some(time);
            }
        }
    }

    /// The time of the newest frame known.
    pub fn latest(&mut self) -> Option<Duration> {
        self.collect();
        self.last
    }
}
