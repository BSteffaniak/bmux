//! A large image on its way to a Kitty host, in parts between frames.
//!
//! Sent within a frame, an image of several megabytes would hold up every frame after it. When
//! paced, a frame only announces it: the compositor registers the content, and leaves out its
//! placement. The parts follow between frames, which carry text meanwhile but no other graphics
//! command, because Kitty allows none between the chunks of one transmission. Once it is
//! complete, the next frame places it as content the host already has.
use std::io::Write;

use super::KittyHostState;
use super::residency::ContentBytes;
use crate::codec::kitty::transmit_chunk;
use crate::model::KittyFormat;
use bmux_tui::geometry::Rect;

/// Most bytes of new images one frame sends within itself when paced (64 KiB on the wire).
pub(super) const INLINE_BYTES: usize = 48 * 1024;

#[derive(Clone, Debug)]
pub(super) struct Transfer {
    pub content_id: u64,
    pub host_id: u32,
    pub format: KittyFormat,
    pub size: (u32, u32),
    pub bytes: ContentBytes,
    /// Where the next chunk starts.
    pub next: usize,
}

/// The image is not on the host yet, and a later frame places it.
pub(super) fn awaited() -> std::io::Error {
    std::io::ErrorKind::WouldBlock.into()
}

/// Whether placing an image ended with [`awaited`].
pub(crate) fn is_awaited(error: &std::io::Error) -> bool {
    error.kind() == std::io::ErrorKind::WouldBlock
}

/// End a transmission the host has only part of: its last chunk, empty, then its removal.
pub(super) fn end(out: &mut impl Write, host_id: u32) -> std::io::Result<()> {
    write!(
        out,
        "\x1b_Ga=t,i={host_id},m=0,q=2;\x1b\\\x1b_Ga=d,d=I,i={host_id},q=2\x1b\\"
    )
}

impl KittyHostState {
    /// Send large images in parts between frames (see the module documentation).
    pub(crate) const fn set_paced(&mut self, paced: bool) {
        self.paced = paced;
    }

    /// Whether an image is on its way to the host: no graphics command may be written.
    pub(crate) const fn transferring(&self) -> bool {
        self.transfer.is_some()
    }

    /// Let the image placed next be sent within the frame whatever its size.
    pub(crate) const fn send_next_whole(&mut self) {
        self.inline_left = usize::MAX;
    }

    /// Whether an image of `length` bytes, `resident` if the host has it, starts a transfer
    /// rather than being sent within the frame.
    ///
    /// # Errors
    /// Returns [`awaited`] when the image is on its way, or waits behind another one.
    pub(super) fn admit(&mut self, resident: Option<u64>, length: usize) -> std::io::Result<bool> {
        let transferring = self.transfer.as_ref().map(|transfer| transfer.content_id);
        if resident.is_some() {
            return if resident == transferring {
                Err(awaited())
            } else {
                Ok(false)
            };
        }
        if !self.paced || length <= self.inline_left {
            self.inline_left = if self.inline_left == usize::MAX {
                0
            } else {
                self.inline_left.saturating_sub(length)
            };
            return Ok(false);
        }
        if transferring.is_some() {
            return Err(awaited());
        }
        Ok(true)
    }

    /// This frame leaves out the image for `area`: what is shown there stays.
    pub(crate) fn await_image(&mut self, area: Rect) {
        self.awaited.push(area);
    }

    /// Write the transfer's next chunks, about `length` bytes and at least one chunk. Whether
    /// the transfer is complete.
    pub(crate) fn write_part(
        &mut self,
        out: &mut impl Write,
        length: usize,
    ) -> std::io::Result<bool> {
        let Some(transfer) = self.transfer.as_mut() else {
            return Ok(true);
        };
        let mut written = 0;
        loop {
            let (chunk, next) = transmit_chunk(
                transfer.host_id,
                transfer.format,
                transfer.bytes.bytes(),
                transfer.size,
                transfer.next,
                || false,
            )?;
            out.write_all(b"\x1b_")?;
            out.write_all(&chunk)?;
            out.write_all(b"\x1b\\")?;
            written += chunk.len() + 4;
            let Some(next) = next else {
                self.transfer = None;
                return Ok(true);
            };
            transfer.next = next;
            if written >= length {
                return Ok(false);
            }
        }
    }

    /// Give up the transfer, if any, leaving the host ready for other graphics commands.
    pub(crate) fn end_transfer(&mut self, out: &mut impl Write) -> std::io::Result<()> {
        let Some(transfer) = self.transfer.take() else {
            return Ok(());
        };
        end(out, transfer.host_id)?;
        self.resources.remove(&transfer.content_id);
        self.content_bytes.remove(&transfer.content_id);
        self.residency.remove(transfer.content_id);
        self.transmitted.retain(|_, host| *host != transfer.host_id);
        Ok(())
    }
}
