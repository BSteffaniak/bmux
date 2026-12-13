//! Frames as a viewer shows them: each drawn over the screen left by the frames
//! before it, at its offset, after the previous frame's disposal.

use super::decode::Decoder;
use super::{Disposal, Error, FrameInfo};

/// A frame composited onto the logical screen.
#[derive(Debug)]
pub struct ComposedFrame<'a> {
    /// The frame's own placement, timing and disposal.
    pub info: FrameInfo,
    /// The whole screen after drawing the frame, `width * height * 4` RGBA bytes.
    pub rgba: &'a [u8],
}

/// Decodes a GIF into the screens a viewer shows, frame by frame.
///
/// The screen starts transparent. Before each frame, the previous frame's
/// disposal applies: [`Disposal::Background`] clears its rectangle to
/// transparent, [`Disposal::Previous`] restores the screen from before it, and
/// [`Disposal::Keep`] and [`Disposal::Any`] leave it. A frame's transparent
/// pixels (and pixels whose index is beyond its palette) leave the screen as it
/// was; parts of a frame beyond the screen are not drawn.
pub struct Compositor<'a> {
    decoder: Decoder<'a>,
    width: usize,
    height: usize,
    canvas: Vec<u8>,
    /// The screen from before the last frame, for its `Previous` disposal.
    saved: Vec<u8>,
    /// The frame being drawn.
    frame: Vec<u8>,
    /// The last frame drawn, whose disposal applies before the next.
    last: Option<FrameInfo>,
    memory_limit: u64,
}

impl<'a> Compositor<'a> {
    /// Read the header. The screen, and each frame buffer, are bounded by
    /// `memory_limit` bytes (so three times that at most in all).
    ///
    /// # Errors
    /// Returns an error for a malformed header or a screen over the limit.
    pub fn new(bytes: &'a [u8], memory_limit: u64) -> Result<Self, Error> {
        let decoder = Decoder::new(bytes, memory_limit)?;
        let width = usize::from(decoder.width());
        let height = usize::from(decoder.height());
        let len = (width * height * 4) as u64;
        if len > memory_limit {
            return Err(Error::OutOfMemory);
        }
        let mut canvas = Vec::new();
        canvas
            .try_reserve_exact(width * height * 4)
            .map_err(|_| Error::OutOfMemory)?;
        canvas.resize(width * height * 4, 0);
        Ok(Self {
            decoder,
            width,
            height,
            canvas,
            saved: Vec::new(),
            frame: Vec::new(),
            last: None,
            memory_limit,
        })
    }

    /// Logical screen width.
    #[must_use]
    pub const fn width(&self) -> u16 {
        self.decoder.width()
    }

    /// Logical screen height.
    #[must_use]
    pub const fn height(&self) -> u16 {
        self.decoder.height()
    }

    /// Draw the next frame and return the screen; `None` after the last frame.
    ///
    /// # Errors
    /// Returns an error for malformed data or a frame over the memory limit.
    pub fn next_frame(&mut self) -> Result<Option<ComposedFrame<'_>>, Error> {
        let Some(info) = self.decoder.next_frame_info()? else {
            return Ok(None);
        };
        let len = u64::from(info.width) * u64::from(info.height) * 4;
        if len > self.memory_limit {
            return Err(Error::OutOfMemory);
        }
        let len = usize::try_from(len).map_err(|_| Error::OutOfMemory)?;
        self.frame.clear();
        self.frame
            .try_reserve_exact(len)
            .map_err(|_| Error::OutOfMemory)?;
        self.frame.resize(len, 0);
        self.decoder.read_into(&mut self.frame)?;

        if let Some(last) = self.last.take() {
            match last.dispose {
                Disposal::Background => {
                    for row in self.visible_rows(last) {
                        row.fill(0);
                    }
                }
                Disposal::Previous => self.canvas.copy_from_slice(&self.saved),
                Disposal::Keep | Disposal::Any => {}
            }
        }
        if info.dispose == Disposal::Previous {
            self.saved.clone_from(&self.canvas);
        }

        let frame_width = usize::from(info.width) * 4;
        let left = usize::from(info.left);
        let top = usize::from(info.top);
        let visible = self.width.saturating_sub(left).min(usize::from(info.width)) * 4;
        if visible > 0 && frame_width > 0 {
            for (y, source) in self
                .frame
                .chunks_exact(frame_width)
                .enumerate()
                .take(self.height.saturating_sub(top))
            {
                let start = ((top + y) * self.width + left) * 4;
                let target = &mut self.canvas[start..start + visible];
                for (pixel, out) in source[..visible]
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .zip(target.as_chunks_mut::<4>().0)
                {
                    if pixel[3] != 0 {
                        *out = *pixel;
                    }
                }
            }
        }
        self.last = Some(info);
        Ok(Some(ComposedFrame {
            info: FrameInfo {
                interlaced: false,
                ..info
            },
            rgba: &self.canvas,
        }))
    }

    /// The rows of the screen under a frame's rectangle.
    fn visible_rows(&mut self, info: FrameInfo) -> impl Iterator<Item = &mut [u8]> {
        let left = usize::from(info.left).min(self.width);
        let right = (usize::from(info.left) + usize::from(info.width)).min(self.width);
        let top = usize::from(info.top).min(self.height);
        let bottom = (usize::from(info.top) + usize::from(info.height)).min(self.height);
        let width = self.width;
        self.canvas
            .chunks_exact_mut((width * 4).max(1))
            .skip(top)
            .take(bottom - top)
            .map(move |row| &mut row[left * 4..right * 4])
    }
}
