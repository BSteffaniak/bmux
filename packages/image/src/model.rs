//! Core data model for terminal image protocol support.

use serde::{Deserialize, Serialize};

// ---------------------------------------------------------------------------
// Protocol identification
// ---------------------------------------------------------------------------

/// Which terminal image protocol produced (or should consume) an image.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ImageProtocol {
    Sixel,
    KittyGraphics,
    ITerm2,
}

// ---------------------------------------------------------------------------
// Pixel buffer (decoded image data, protocol-agnostic)
// ---------------------------------------------------------------------------

/// Raw pixel format.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum PixelFormat {
    /// 3 bytes per pixel (R, G, B).
    Rgb8,
    /// 4 bytes per pixel (R, G, B, A).
    Rgba8,
    /// Compressed PNG bytes.
    Png,
}

/// A decoded pixel buffer, independent of any terminal protocol.
#[cfg_attr(not(all(test, feature = "kitty")), derive(Clone))]
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PixelBuffer {
    pub width: u32,
    pub height: u32,
    pub format: PixelFormat,
    /// Raw pixel data, or PNG-compressed bytes when `format == Png`.
    pub data: Vec<u8>,
}

// ---------------------------------------------------------------------------
// Image payload (may carry raw protocol bytes, decoded pixels, or both)
// ---------------------------------------------------------------------------

/// How the image data is represented in transit / storage.
#[cfg_attr(not(all(test, feature = "kitty")), derive(Clone))]
#[derive(Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImagePayload {
    /// Original protocol bytes (sixel DCS body, kitty APC body, iTerm2 OSC
    /// body).  Present in client-decode and passthrough modes.
    pub raw: Option<crate::bytes::ImageBytes>,
    /// Decoded pixel buffer.  Present in server-decode mode.
    pub pixels: Option<PixelBuffer>,
}

// Test-only operation accounting: thread-local so parallel tests cannot affect
// each other. Production keeps the derived Clone implementations unchanged.
#[cfg(all(test, feature = "kitty"))]
pub(crate) mod test_work {
    use std::cell::Cell;

    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct Counts {
        pub hash_bytes: usize,
        // Operand bytes presented to exact equality, not a claim about libc's
        // short-circuiting implementation or elapsed time.
        pub equality_bytes: usize,
        pub clone_bytes: usize,
        pub payload_clones: usize,
    }

    thread_local! {
        #[allow(clippy::missing_const_for_thread_local)] // Const already; misreported on Android.
        static COUNTS: Cell<Counts> = const { Cell::new(Counts {
            hash_bytes: 0,
            equality_bytes: 0,
            clone_bytes: 0,
            payload_clones: 0,
        }) };
    }

    pub fn update(operation: impl FnOnce(&mut Counts)) {
        COUNTS.with(|counts| {
            let mut value = counts.get();
            operation(&mut value);
            counts.set(value);
        });
    }

    pub fn take() -> Counts {
        COUNTS.with(|counts| counts.replace(Counts::default()))
    }
}

#[cfg(all(test, feature = "kitty"))]
impl Clone for PixelBuffer {
    fn clone(&self) -> Self {
        test_work::update(|counts| {
            counts.clone_bytes += self.data.len();
            counts.payload_clones += 1;
        });
        Self {
            width: self.width,
            height: self.height,
            format: self.format,
            data: self.data.clone(),
        }
    }
}

#[cfg(all(test, feature = "kitty"))]
impl Clone for ImagePayload {
    fn clone(&self) -> Self {
        // The bytes are shared: only the pixels are copied, and count themselves.
        if self.raw.is_some() {
            test_work::update(|counts| counts.payload_clones += 1);
        }
        Self {
            raw: self.raw.clone(),
            pixels: self.pixels.clone(),
        }
    }
}

// ---------------------------------------------------------------------------
// Image position & size (pane-local coordinates)
// ---------------------------------------------------------------------------

/// Position within a pane's inner content area (0-indexed cell coordinates).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImagePosition {
    pub row: u16,
    pub col: u16,
}

/// How many cells an image occupies.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageCellSize {
    pub rows: u16,
    pub cols: u16,
}

/// Original pixel dimensions of the image source.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImagePixelSize {
    pub width: u32,
    pub height: u32,
}

// ---------------------------------------------------------------------------
// PaneImage — a single image placed within a pane
// ---------------------------------------------------------------------------

/// A fully-described image placed within a pane's content area.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneImage {
    /// Monotonically increasing per-pane identifier.
    pub id: u64,
    /// Which protocol produced this image.
    pub protocol: ImageProtocol,
    /// The image data (raw bytes, decoded pixels, or both).
    pub payload: ImagePayload,
    /// Where the image is placed (pane-local cell coordinates).
    pub position: ImagePosition,
    /// How many cells the image occupies.
    pub cell_size: ImageCellSize,
    /// Original pixel dimensions.
    pub pixel_size: ImagePixelSize,
}

// ---------------------------------------------------------------------------
// Delta transport (incremental IPC updates)
// ---------------------------------------------------------------------------

/// Incremental update sent from server to client.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ImageDelta {
    /// Images added since the last delta.
    pub added: Vec<PaneImage>,
    /// Image IDs removed since the last delta.
    pub removed: Vec<u64>,
    /// Monotonic sequence number for tracking.
    pub sequence: u64,
}

// ---------------------------------------------------------------------------
// Kitty-specific stateful types
// ---------------------------------------------------------------------------

/// Kitty image data format.
#[cfg(feature = "kitty")]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum KittyFormat {
    Rgb,
    Rgba,
    Png,
}

/// A transmitted (uploaded) image in the kitty protocol.
#[cfg(feature = "kitty")]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct KittyTransmittedImage {
    pub image_id: u32,
    pub format: KittyFormat,
    pub data: Vec<u8>,
    pub width: u32,
    pub height: u32,
}

/// A kitty image placement.
#[cfg(feature = "kitty")]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct KittyPlacement {
    pub image_id: u32,
    pub placement_id: u32,
    pub position: ImagePosition,
    /// Requested display extent in terminal cells (zero means automatic).
    #[serde(default)]
    pub cell_size: ImageCellSize,
    pub source_rect: Option<KittySourceRect>,
    pub z_index: i32,
    /// Which replies the program asked to suppress (`q`): 0 none, 1 successes, 2 all.
    #[serde(default)]
    pub quiet: u8,
    /// Whether the cursor stays where it is (`C=1`, and always for placements not made at it).
    #[serde(default)]
    pub keeps_cursor: bool,
}

/// Where a Kitty transmission's bytes are (`t`).
#[cfg(feature = "kitty")]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum KittyMedium {
    /// In the command's payload (`t=d`).
    #[default]
    Direct,
    /// In a file the payload names (`t=f`).
    File,
    /// In a temporary file the payload names, deleted once read (`t=t`).
    TempFile,
    /// In a shared memory object the payload names, unlinked once read (`t=s`).
    SharedMemory,
}

/// How a Kitty transmission is to be loaded and answered, beside its image data.
#[cfg(feature = "kitty")]
#[derive(Clone, Debug, Default)]
pub struct KittyTransmitDetails {
    pub medium: KittyMedium,
    /// The bytes are zlib-compressed (`o=z`).
    pub compressed: bool,
    /// Bytes to read from a file or shared memory object (`S`), when given.
    pub size: Option<u64>,
    /// Where to start reading a file or shared memory object (`O`).
    pub offset: u64,
    /// Which replies the program asked to suppress (`q`): 0 none, 1 successes, 2 all.
    pub quiet: u8,
    /// Where to show the image once loaded (`a=T`), at the cursor.
    pub display: Option<KittyPlacement>,
}

/// Sub-region of a kitty image to display.
#[cfg(feature = "kitty")]
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct KittySourceRect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

/// How showing an image moves the text cursor from the cell at the image's top left.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CursorMove {
    pub down: u16,
    pub right: u16,
    /// Whether a cursor that would pass the last column goes to the start of the next line,
    /// rather than staying in the last column.
    pub wraps: bool,
}

impl CursorMove {
    /// The movement as a program would write it, for a cursor in `column` of a screen `columns`
    /// wide and `rows` high. Moving down scrolls at the bottom as line feeds do.
    #[must_use]
    pub fn sequence(self, column: usize, (columns, rows): (usize, usize)) -> Vec<u8> {
        let wraps = self.wraps && column + usize::from(self.right) >= columns;
        // To the bottom, and then a screenful: past that nothing more of the image is seen, and
        // the size is the program's word.
        let down = (usize::from(self.down) + usize::from(wraps)).min(rows.saturating_mul(2));
        let mut sequence = b"\x1bD".repeat(down);
        if wraps {
            sequence.push(b'\r');
        } else if self.right > 0 {
            sequence.extend_from_slice(format!("\x1b[{}C", self.right).as_bytes());
        }
        sequence
    }
}

// ---------------------------------------------------------------------------
// Image events (emitted by the interceptor)
// ---------------------------------------------------------------------------

/// Events produced by [`crate::intercept::ImageInterceptor`] when it detects
/// an image sequence in the PTY output stream.
#[derive(Clone, Debug)]
pub enum ImageEvent {
    /// A complete sixel image was extracted.
    #[cfg(feature = "sixel")]
    SixelImage {
        data: Vec<u8>,
        position: ImagePosition,
        pixel_size: ImagePixelSize,
        /// Byte offset in the filtered output where this image's ESC started.
        /// Used by the caller to feed preceding bytes to the cursor tracker
        /// before capturing the cursor position for image placement.
        filtered_byte_offset: usize,
    },

    /// A kitty graphics command was extracted.
    #[cfg(feature = "kitty")]
    KittyCommand {
        command: KittyCommand,
        /// Byte offset in the filtered output where this command's ESC started.
        filtered_byte_offset: usize,
    },

    /// An iTerm2 inline image was extracted.
    #[cfg(feature = "iterm2")]
    ITerm2Image {
        data: Vec<u8>,
        position: ImagePosition,
        /// Byte offset in the filtered output where this image's ESC started.
        filtered_byte_offset: usize,
    },
}

/// Parsed kitty graphics command.
#[cfg(feature = "kitty")]
#[derive(Clone, Debug)]
pub enum KittyCommand {
    /// Transmit image data (action=t or action=T).
    Transmit {
        image_id: u32,
        format: KittyFormat,
        data: Vec<u8>,
        width: u32,
        height: u32,
        more_chunks: bool,
        details: KittyTransmitDetails,
    },
    /// Place a previously transmitted image (action=p).
    Place(KittyPlacement),
    /// Delete image(s) (action=d).
    Delete {
        /// What to delete (image id, placement id, or all).
        specifier: KittyDeleteSpecifier,
    },
    /// Query (action=q): whether the described image could be loaded; it is not stored.
    Query {
        image_id: u32,
        format: KittyFormat,
        data: Vec<u8>,
        width: u32,
        height: u32,
        details: KittyTransmitDetails,
    },
}

/// What a kitty delete command targets.
#[cfg(feature = "kitty")]
#[derive(Clone, Debug)]
pub enum KittyDeleteSpecifier {
    All,
    AllAndData,
    ByImageId(u32),
    ByImageIdAndData(u32),
    ByPlacementId { image_id: u32, placement_id: u32 },
    ByPlacementIdAndData { image_id: u32, placement_id: u32 },
}

impl ImageEvent {
    /// Get the byte offset in the filtered output where this image started.
    pub fn filtered_byte_offset(&self) -> usize {
        match self {
            #[cfg(feature = "sixel")]
            Self::SixelImage {
                filtered_byte_offset,
                ..
            } => *filtered_byte_offset,
            #[cfg(feature = "kitty")]
            Self::KittyCommand {
                filtered_byte_offset,
                ..
            } => *filtered_byte_offset,
            #[cfg(feature = "iterm2")]
            Self::ITerm2Image {
                filtered_byte_offset,
                ..
            } => *filtered_byte_offset,
            #[allow(unreachable_patterns)]
            _ => unreachable!(),
        }
    }

    /// Set the image position (used by the caller after resolving cursor pos).
    #[allow(unused_variables)]
    pub fn set_position(&mut self, pos: ImagePosition) {
        match self {
            #[cfg(feature = "sixel")]
            Self::SixelImage { position, .. } => *position = pos,
            #[cfg(feature = "kitty")]
            Self::KittyCommand { command, .. } => match command {
                KittyCommand::Place(placement)
                | KittyCommand::Transmit {
                    details:
                        KittyTransmitDetails {
                            display: Some(placement),
                            ..
                        },
                    ..
                } => placement.position = pos,
                _ => {}
            },
            #[cfg(feature = "iterm2")]
            Self::ITerm2Image { position, .. } => *position = pos,
            #[allow(unreachable_patterns)]
            _ => unreachable!(),
        }
    }
}

#[cfg(test)]
mod cursor_move_tests {
    use super::CursorMove;

    #[test]
    fn a_cursor_move_is_written_as_a_program_would() {
        let screen = (10, 4);
        let sequence = |down, right, wraps, column| {
            let bytes = CursorMove { down, right, wraps }.sequence(column, screen);
            String::from_utf8(bytes).unwrap().replace('\x1b', "^")
        };
        assert_eq!(sequence(0, 0, true, 9), "");
        assert_eq!(sequence(2, 0, true, 3), "^D^D");
        assert_eq!(sequence(1, 6, true, 3), "^D^[6C");
        assert_eq!(sequence(1, 7, true, 3), "^D^D\r");
        assert_eq!(sequence(1, 7, false, 3), "^D^[7C");
        // Two screens of rows show nothing of what comes after them.
        assert_eq!(
            sequence(u16::MAX, 1, true, 0),
            format!("{}^[1C", "^D".repeat(8))
        );
    }
}
