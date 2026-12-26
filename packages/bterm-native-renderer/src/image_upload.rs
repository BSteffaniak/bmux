//! Textures of images made on another thread than the window's, which only draws them.
//!
//! The pixels go to the texture a strip at a time as they are decoded. The image is never in
//! memory whole: copying one of 64 MiB holds the queue, and with it a window's submit, for
//! milliseconds, and so does giving its memory back to the system, on whichever thread.
use crate::device::ErrorScopes;
use crate::gpu::{IDLE_TEXTURE_LIFE, new_image_texture};
use crate::images::{self, Source};
use crate::renderer::RenderError;
use bmux_tui::image::{ImagePayload, ImagePixelFormat};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Instant;

/// The pixels written at once, at least a row: a fraction of a millisecond.
const STRIP_BYTES: usize = 1 << 20;
/// Strips after which the GPU is given what was written: it frees their memory once done.
const STRIPS_A_SUBMIT: u32 = 4;

/// Fills textures for the images a window shows.
pub(crate) struct Uploads {
    device: wgpu::Device,
    queue: wgpu::Queue,
    /// A texture whose image was replaced, for the next one of its size, and when that was.
    spare: Mutex<Option<(wgpu::Texture, Instant)>>,
}

impl Uploads {
    pub(crate) fn new(device: &wgpu::Device, queue: &wgpu::Queue) -> Self {
        Self {
            device: device.clone(),
            queue: queue.clone(),
            spare: Mutex::new(None),
        }
    }

    /// A texture holding the premultiplied pixels of `source`, for the window to draw. What
    /// the queue was given is done by the time a frame submitted after this returns is drawn.
    /// Given up with an error once `cancelled`; no one has seen the texture then.
    pub(crate) fn texture(
        &self,
        source: &Source,
        mut cancelled: impl FnMut() -> bool,
    ) -> Result<wgpu::Texture, RenderError> {
        let (width, height, _) = images::validate(&source.payload)?;
        let stride = width as usize * 4;
        let rows = (STRIP_BYTES / stride).clamp(1, height as usize);
        // What this thread asks of the device fails here, not the renderer.
        let errors = ErrorScopes::begin(&self.device);
        let texture = self
            .take_spare([width, height], source.mips)
            .unwrap_or_else(|| new_image_texture(&self.device, [width, height], source.mips));
        let mut waiting = 0;
        let mut write = |first: u32, pixels: &[u8]| {
            self.queue.write_texture(
                wgpu::TexelCopyTextureInfo {
                    texture: &texture,
                    mip_level: 0,
                    origin: wgpu::Origin3d {
                        x: 0,
                        y: first,
                        z: 0,
                    },
                    aspect: wgpu::TextureAspect::All,
                },
                pixels,
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(width * 4),
                    rows_per_image: None,
                },
                wgpu::Extent3d {
                    width,
                    height: (pixels.len() / stride) as u32,
                    depth_or_array_layers: 1,
                },
            );
            waiting += 1;
            if waiting == STRIPS_A_SUBMIT {
                self.queue.submit([]);
                waiting = 0;
            }
        };
        let mut strip = vec![0; rows * stride];
        match &source.payload {
            ImagePayload::Png { bytes, .. } => {
                images::check_png_size(bytes, width, height)?;
                bmux_raster::decode_png_strips(
                    bytes,
                    (width, height),
                    images::MAX_IMAGE_BYTES as u64,
                    &mut strip,
                    cancelled,
                    |first, pixels| {
                        images::premultiply(pixels);
                        write(first, pixels);
                    },
                )
                .map_err(RenderError::Image)?;
            }
            ImagePayload::Pixels { bytes, format, .. } => {
                let channels = match format {
                    ImagePixelFormat::Rgb8 => 3,
                    ImagePixelFormat::Rgba8 | ImagePixelFormat::Rgba8Opaque => 4,
                };
                let source_strip = rows * width as usize * channels;
                for (index, pixels) in bytes.chunks(source_strip).enumerate() {
                    if cancelled() {
                        return Err(RenderError::Image("no longer wanted".into()));
                    }
                    let first = (index * rows) as u32;
                    let strip = &mut strip[..pixels.len() / channels * 4];
                    match format {
                        ImagePixelFormat::Rgb8 => images::widen(pixels, strip),
                        ImagePixelFormat::Rgba8 => {
                            strip.copy_from_slice(pixels);
                            images::premultiply(strip);
                        }
                        ImagePixelFormat::Rgba8Opaque => {
                            write(first, pixels);
                            continue;
                        }
                    }
                    write(first, strip);
                }
            }
        }
        self.queue.submit([]);
        errors
            .finish()
            .map_or(Ok(texture), |error| Err(RenderError::Image(error)))
    }

    fn spare(&self) -> MutexGuard<'_, Option<(wgpu::Texture, Instant)>> {
        self.spare.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn take_spare(&self, size: [u32; 2], mips: bool) -> Option<wgpu::Texture> {
        let fits = |texture: &wgpu::Texture| {
            [texture.width(), texture.height()] == size && has_mips(texture) == mips
        };
        self.spare()
            .take_if(|(texture, _)| fits(texture))
            .map(|(texture, _)| texture)
    }

    /// Keep `texture`, which no frame draws any more, for the next image of its size.
    pub(crate) fn keep(&self, texture: wgpu::Texture) {
        let older = self.spare().replace((texture, Instant::now()));
        drop(older);
    }

    /// Bytes of the texture kept.
    pub(crate) fn kept_bytes(&self) -> u64 {
        self.spare().as_ref().map_or(0, |(texture, _)| {
            let [width, height] = [texture.width(), texture.height()].map(u64::from);
            let bytes = width * height * 4;
            if has_mips(texture) {
                bytes + bytes / 3
            } else {
                bytes
            }
        })
    }

    pub(crate) fn forget_kept(&self) {
        let kept = self.spare().take();
        drop(kept);
    }

    /// Give back the texture kept once it is unused for some seconds; when that is, if there is
    /// one still.
    pub(crate) fn release_idle(&self, now: Instant) -> Option<Instant> {
        let mut spare = self.spare();
        let due = spare
            .as_ref()
            .map(|(_, since)| *since + IDLE_TEXTURE_LIFE)?;
        if due > now {
            return Some(due);
        }
        let kept = spare.take();
        drop(spare);
        drop(kept);
        None
    }
}

/// Whether an image's texture has the levels to be shown smaller than it is.
pub(crate) fn has_mips(texture: &wgpu::Texture) -> bool {
    texture
        .usage()
        .contains(wgpu::TextureUsages::RENDER_ATTACHMENT)
}
