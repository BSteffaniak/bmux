//! Where an export's frames go: a GIF written here, or a video encoded by
//! ffmpeg.

use super::video::{Container, Recipe, Shape, VideoEncoder, select};
use super::{gif_centiseconds, io};
use bmux_error::{Context, Result};
use bmux_raster::gif::{AnimationEncoder, AnimationOptions, Rect, WorkerPool};
use bmux_recording_plugin_api::{RecordingExportFormat, RecordingExportSettings};
use std::fs::File;
use std::path::PathBuf;
use std::sync::Arc;

/// What will be written, where.
pub(super) enum SinkPlan {
    Gif(PathBuf),
    Video(Recipe, PathBuf),
}

impl SinkPlan {
    /// A video when `format` is one and an allowed encoder works here;
    /// otherwise a GIF, under a `.gif` name.
    pub(super) fn choose(
        format: RecordingExportFormat,
        settings: &RecordingExportSettings,
        shape: Shape,
        output: PathBuf,
    ) -> Self {
        let container = match format {
            RecordingExportFormat::Auto | RecordingExportFormat::Gif => return Self::Gif(output),
            RecordingExportFormat::Mp4 => Container::Mp4,
            RecordingExportFormat::Webm => Container::WebM,
            RecordingExportFormat::Asciicast => {
                unreachable!("an asciicast has no frames to draw")
            }
        };
        match select(settings, container, shape, &output) {
            Ok(recipe) => {
                switchy_log::info!(
                    encoder = recipe.encoder(),
                    "recording export: video encoder chosen"
                );
                Self::Video(recipe, output)
            }
            Err(error) => {
                let gif = output.with_extension("gif");
                switchy_log::warn!(
                    output = %gif.display(),
                    "recording export: writing a GIF instead of {}: {error:#}",
                    container.extension()
                );
                Self::Gif(gif)
            }
        }
    }

    pub(super) fn open(
        self,
        width: u16,
        height: u16,
        workers: &Arc<WorkerPool>,
    ) -> Result<FrameSink> {
        let output = match self {
            Self::Gif(output) => output,
            Self::Video(recipe, output) => {
                let encoder = Box::new(VideoEncoder::new(&recipe, &output)?);
                return Ok(FrameSink::Video { encoder, output });
            }
        };
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .open(&output)
            .with_context(|| format!("failed opening export output {}", output.display()))?;
        // Only each frame's changed rectangle is written, with exact palettes
        // wherever its colours fit; identical frames extend the one before.
        // Frames are palettized and compressed on the workers; the bytes are
        // the same for any count.
        let encoder = AnimationEncoder::with_pool(
            io::BufWriter::new(file),
            width,
            height,
            AnimationOptions::default(),
            Arc::clone(workers),
        )
        .context("failed creating gif encoder")?;
        Ok(FrameSink::Gif {
            encoder: Box::new(encoder),
            last_start_cs: None,
            output,
        })
    }
}

pub(super) enum FrameSink {
    Gif {
        encoder: Box<AnimationEncoder<io::BufWriter<File>>>,
        last_start_cs: Option<u64>,
        output: PathBuf,
    },
    Video {
        encoder: Box<VideoEncoder>,
        output: PathBuf,
    },
}

impl FrameSink {
    /// Show `pixels` from sample `index`, at `time_ns`, on. `damage` is where
    /// they may differ from the frame before (`None`: anywhere). Returns
    /// whether they do, as far as known.
    pub(super) fn show(
        &mut self,
        pixels: &[u8],
        damage: Option<&[Rect]>,
        index: u32,
        time_ns: u64,
    ) -> Result<bool> {
        match self {
            Self::Gif {
                encoder,
                last_start_cs,
                ..
            } => {
                let start_cs = gif_centiseconds(time_ns);
                let changed = encoder
                    .add_frame_at(pixels, damage, start_cs)
                    .context("failed writing gif frame")?;
                if changed {
                    *last_start_cs = Some(start_cs);
                }
                Ok(changed)
            }
            Self::Video { encoder, .. } => {
                if index > 0 && damage.is_some_and(<[Rect]>::is_empty) {
                    return Ok(false);
                }
                encoder
                    .show(pixels, u64::from(index))
                    .context("failed encoding a video frame")?;
                Ok(true)
            }
        }
    }

    /// End after `samples` samples, at `total_ns`. Returns the file written.
    pub(super) fn finish(self, samples: u32, total_ns: u64) -> Result<PathBuf> {
        match self {
            Self::Gif {
                encoder,
                last_start_cs,
                output,
            } => {
                // The last frame lasts at least two centiseconds; viewers play
                // shorter delays as a tenth of a second.
                let end_cs = last_start_cs.map_or(0, |start| {
                    gif_centiseconds(total_ns).max(start.saturating_add(2))
                });
                encoder
                    .finish_at(end_cs)
                    .context("failed finishing gif")?
                    .into_inner()
                    .map_err(io::IntoInnerError::into_error)
                    .context("failed writing gif")?;
                Ok(output)
            }
            Self::Video { encoder, output } => {
                encoder
                    .finish(u64::from(samples))
                    .context("failed finishing the video")?;
                Ok(output)
            }
        }
    }
}
