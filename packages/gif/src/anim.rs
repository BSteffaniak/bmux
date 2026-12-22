//! Animation encoding: full RGBA frames in, the smallest GIF frames that show them.
//!
//! Each frame is compared with the one before it (only inside the damage
//! rectangles a caller supplies, when it does). Only the bounding box of the
//! changed pixels is written, with unchanged pixels transparent so the previous
//! frame shows through; a frame identical to the previous one extends its delay
//! instead. Palettes are exact whenever the drawn pixels have few enough colours,
//! so most terminal and UI animations are reproduced losslessly.
//!
//! Frames are written one behind: a frame is final once the next one shows
//! whether its delay grows (a duplicate follows) or whether it must clear its
//! area for pixels that become transparent. Memory stays at two canvases plus
//! the frame being held, however long the animation. With worker threads, frames
//! are compressed while the caller draws the next ones and written in order:
//! a bounded number of them is in memory as well.

use std::collections::VecDeque;
use std::io::Write;
use switchy_thread::sync::{Arc, Mutex, PoisonError, mpsc};

use super::encode::{EncodeError, Encoder, Repeat, min_code_size};
use super::quantize::{ColorMap, Dither, Quantizer};
use super::{Disposal, FrameInfo, WorkerPool, lzw};

/// A rectangle of the logical screen, in pixels.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Rect {
    pub left: u16,
    pub top: u16,
    pub width: u16,
    pub height: u16,
}

impl Rect {
    #[must_use]
    pub const fn new(left: u16, top: u16, width: u16, height: u16) -> Self {
        Self {
            left,
            top,
            width,
            height,
        }
    }

    /// Whether the rectangle holds no pixel.
    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.width == 0 || self.height == 0
    }

    /// The smallest rectangle holding both; an empty rectangle adds nothing.
    #[must_use]
    pub fn union(self, other: Self) -> Self {
        if self.is_empty() {
            return other;
        }
        if other.is_empty() {
            return self;
        }
        let left = self.left.min(other.left);
        let top = self.top.min(other.top);
        let right = self.right().max(other.right());
        let bottom = self.bottom().max(other.bottom());
        // Both edges lie within u16 coordinates plus a u16 extent, so the
        // differences from the u16 origin fit.
        Self {
            left,
            top,
            width: u16::try_from(right - u32::from(left)).unwrap_or(u16::MAX),
            height: u16::try_from(bottom - u32::from(top)).unwrap_or(u16::MAX),
        }
    }

    /// The part of the rectangle on a `width` x `height` screen.
    #[must_use]
    pub fn clip(self, width: u16, height: u16) -> Self {
        let right = self.right().min(u32::from(width));
        let bottom = self.bottom().min(u32::from(height));
        if u32::from(self.left) >= right || u32::from(self.top) >= bottom {
            return Self::default();
        }
        Self {
            left: self.left,
            top: self.top,
            width: u16::try_from(right - u32::from(self.left)).unwrap_or(0),
            height: u16::try_from(bottom - u32::from(self.top)).unwrap_or(0),
        }
    }

    const fn right(self) -> u32 {
        self.left as u32 + self.width as u32
    }

    const fn bottom(self) -> u32 {
        self.top as u32 + self.height as u32
    }

    fn area(self) -> usize {
        usize::from(self.width) * usize::from(self.height)
    }
}

/// The bounding box of a set of pixels, grown one pixel or span at a time.
#[derive(Clone, Copy)]
struct Bounds {
    left: usize,
    top: usize,
    right: usize,
    bottom: usize,
}

impl Bounds {
    const EMPTY: Self = Self {
        left: usize::MAX,
        top: usize::MAX,
        right: 0,
        bottom: 0,
    };

    const fn is_empty(&self) -> bool {
        self.left >= self.right
    }

    /// Add the pixels `left..right` of row `y`.
    fn add_span(&mut self, y: usize, left: usize, right: usize) {
        self.left = self.left.min(left);
        self.right = self.right.max(right);
        self.top = self.top.min(y);
        self.bottom = self.bottom.max(y + 1);
    }

    /// The bounds as a rectangle; they lie on a screen of u16 dimensions.
    fn rect(&self) -> Rect {
        if self.is_empty() {
            return Rect::default();
        }
        let narrow = |value: usize| u16::try_from(value).unwrap_or(u16::MAX);
        Rect {
            left: narrow(self.left),
            top: narrow(self.top),
            width: narrow(self.right - self.left),
            height: narrow(self.bottom - self.top),
        }
    }
}

/// How frames get their colours.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PaletteMode {
    /// A palette per frame, holding only the colours that frame draws: exact
    /// whenever they number at most 256 (255 when the frame also keeps pixels
    /// of the previous one); otherwise built by `quantizer` and applied with
    /// `dither`.
    PerFrame {
        quantizer: Quantizer,
        dither: Dither,
    },
    /// One global palette for every frame: RGB triples, at most 255 colours (the
    /// next index is transparency). Each pixel takes its nearest entry, with
    /// `dither`.
    Global { palette: Vec<u8>, dither: Dither },
}

/// How an [`AnimationEncoder`] writes frames.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AnimationOptions {
    /// Loop count.
    pub repeat: Repeat,
    /// Where colours come from.
    pub palette: PaletteMode,
    /// Write only the changed rectangle of each frame, unchanged pixels
    /// transparent; otherwise every frame covers the whole screen.
    pub deltas: bool,
    /// Extend the previous frame's delay for a frame identical to it; otherwise
    /// such a frame is written as a one-pixel frame that changes nothing.
    pub merge_duplicates: bool,
    /// Unchanged pixels inside a frame's rectangle are left transparent only
    /// in runs (along a row) at least this long; shorter runs are drawn again,
    /// which compresses better when changes are scattered, as in scrolling
    /// text. 1 leaves every unchanged pixel transparent.
    pub min_keep_run: u16,
    /// Threads palettizing and compressing frames while the caller goes on (0
    /// or 1: the caller's own does it). The output is the same for every
    /// count; more threads hold more frames in memory. Not used by
    /// [`AnimationEncoder::with_pool`].
    pub threads: usize,
}

impl Default for AnimationOptions {
    fn default() -> Self {
        Self {
            repeat: Repeat::Infinite,
            palette: PaletteMode::PerFrame {
                quantizer: Quantizer::Wu,
                dither: Dither::None,
            },
            deltas: true,
            merge_duplicates: true,
            min_keep_run: 8,
            threads: 1,
        }
    }
}

/// A pixel with alpha reduced to one bit: opaque pixels have alpha 255 and
/// transparent ones are all zero, so equal values look the same.
const TRANSPARENT: u32 = 0;

fn normalize(pixel: [u8; 4]) -> u32 {
    if pixel[3] == 0 {
        TRANSPARENT
    } else {
        u32::from_le_bytes([pixel[0], pixel[1], pixel[2], 0xff])
    }
}

/// A frame decided but not yet written.
struct Pending {
    rect: Rect,
    /// The rectangle's pixels; [`TRANSPARENT`] keeps what is shown there.
    pixels: Vec<u32>,
    /// Display time in centiseconds (split into several frames beyond u16).
    delay: u64,
    dispose: Disposal,
    /// When the frame started, for [`AnimationEncoder::add_frame_at`].
    start: u64,
}

/// Where and how long a frame shows, whatever its pixels.
#[derive(Clone, Copy)]
struct Show {
    rect: Rect,
    delay: u64,
    dispose: Disposal,
}

impl Pending {
    const fn show(&self) -> Show {
        Show {
            rect: self.rect,
            delay: self.delay,
            dispose: self.dispose,
        }
    }
}

/// How a frame's display time is given.
#[derive(Clone, Copy)]
enum Timing {
    Delay(u16),
    At(u64),
}

/// Encodes an animation from full RGBA frames, writing only what changes.
pub struct AnimationEncoder<W: Write> {
    encoder: Encoder<W>,
    width: u16,
    height: u16,
    options: AnimationOptions,
    /// The global palette's colour map.
    global: Option<ColorMap>,
    /// The previous frame (one-bit alpha), all transparent before the first.
    previous: Vec<u32>,
    /// The frame being added; equal to `previous` outside its changes.
    current: Vec<u32>,
    started: bool,
    pending: Option<Pending>,
    scratch: Scratch,
    pipeline: Option<Pipeline>,
}

/// Frames being compressed on a pool, in the order they will be written.
struct Pipeline {
    pool: Arc<WorkerPool>,
    shared: Arc<PipelineShared>,
    done: mpsc::Sender<(u64, Option<Encoded>)>,
    results: mpsc::Receiver<(u64, Option<Encoded>)>,
    /// Submitted frames not yet written, oldest first.
    waiting: VecDeque<Waiting>,
    /// The number of the oldest waiting frame.
    first: u64,
    /// Pixels held by frames not yet compressed.
    pixels: usize,
}

struct Waiting {
    show: Show,
    pixels: usize,
    encoded: Option<Encoded>,
}

struct PipelineShared {
    palette: PaletteMode,
    /// Colour map and buffers, one set per frame compressed at once.
    states: Mutex<Vec<(Option<ColorMap>, Scratch)>>,
    global: Option<ColorMap>,
}

/// Answers for a frame even if compressing it panics.
struct Answer {
    number: u64,
    encoded: Option<Encoded>,
    done: mpsc::Sender<(u64, Option<Encoded>)>,
}

impl Answer {
    fn give(mut self, encoded: Encoded) {
        self.encoded = Some(encoded);
    }
}

impl Drop for Answer {
    fn drop(&mut self) {
        // Nobody listens once the encoder was dropped before finishing.
        let _ = self.done.send((self.number, self.encoded.take()));
    }
}

impl Pipeline {
    /// Pixels (4 bytes each) of frames waiting to be compressed, at most,
    /// besides one frame: 128 MiB.
    const MAX_PIXELS: usize = 32 * 1024 * 1024;

    fn new(pool: Arc<WorkerPool>, palette: PaletteMode, global: Option<ColorMap>) -> Self {
        let (done, results) = mpsc::channel();
        Self {
            pool,
            shared: Arc::new(PipelineShared {
                palette,
                states: Mutex::default(),
                global,
            }),
            done,
            results,
            waiting: VecDeque::new(),
            first: 0,
            pixels: 0,
        }
    }

    /// Whether another frame has to wait for one to be written.
    fn is_full(&self) -> bool {
        self.waiting.len() >= self.pool.threads() * 2
            || (self.pixels > Self::MAX_PIXELS && !self.waiting.is_empty())
    }

    fn submit(&mut self, pending: Pending) {
        let number = self.first + self.waiting.len() as u64;
        let show = pending.show();
        let pixels = pending.pixels.len();
        self.pixels += pixels;
        self.waiting.push_back(Waiting {
            show,
            pixels,
            encoded: None,
        });
        let shared = Arc::clone(&self.shared);
        let answer = Answer {
            number,
            encoded: None,
            done: self.done.clone(),
        };
        self.pool.submit(move || {
            let state = shared
                .states
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .pop();
            let (mut global, mut scratch) =
                state.unwrap_or_else(|| (shared.global.clone(), Scratch::default()));
            let encoded = encode_frame(&pending, &shared.palette, global.as_mut(), &mut scratch);
            // Free the pixels before the next frame takes their place.
            drop(pending);
            shared
                .states
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push((global, scratch));
            answer.give(encoded);
        });
    }

    /// The oldest frame once compressed; `None` when it is not and `wait` is
    /// unset, or when no frame waits.
    fn next(&mut self, wait: bool) -> Result<Option<(Show, Encoded)>, EncodeError> {
        const PANICKED: EncodeError = EncodeError::InvalidInput("a worker thread panicked");
        loop {
            let Some(front) = self.waiting.front_mut() else {
                return Ok(None);
            };
            if let Some(encoded) = front.encoded.take() {
                let show = front.show;
                self.waiting.pop_front();
                self.first += 1;
                return Ok(Some((show, encoded)));
            }
            let (number, encoded) = if wait {
                self.results.recv().map_err(|_| PANICKED)?
            } else if let Ok(result) = self.results.try_recv() {
                result
            } else {
                return Ok(None);
            };
            let waiting = usize::try_from(number - self.first)
                .ok()
                .and_then(|index| self.waiting.get_mut(index))
                .ok_or(PANICKED)?;
            self.pixels -= waiting.pixels;
            waiting.encoded = Some(encoded.ok_or(PANICKED)?);
        }
    }
}

impl<W: Write> AnimationEncoder<W> {
    /// Write the header for a `width` x `height` animation.
    ///
    /// # Errors
    /// Returns an error if a global palette has more than 255 colours, a sample
    /// factor is out of range, the screen is too large to hold in memory, or
    /// writing fails.
    pub fn new(
        writer: W,
        width: u16,
        height: u16,
        options: AnimationOptions,
    ) -> Result<Self, EncodeError> {
        let pool = (options.threads > 1).then(|| Arc::new(WorkerPool::new(options.threads, None)));
        Self::build(writer, width, height, options, pool)
    }

    /// [`Self::new`], compressing frames on `pool` instead of
    /// [`AnimationOptions::threads`] threads.
    ///
    /// # Errors
    /// As [`Self::new`].
    pub fn with_pool(
        writer: W,
        width: u16,
        height: u16,
        options: AnimationOptions,
        pool: Arc<WorkerPool>,
    ) -> Result<Self, EncodeError> {
        Self::build(writer, width, height, options, Some(pool))
    }

    fn build(
        writer: W,
        width: u16,
        height: u16,
        options: AnimationOptions,
        pool: Option<Arc<WorkerPool>>,
    ) -> Result<Self, EncodeError> {
        let mut header_palette = Vec::new();
        let global = match &options.palette {
            PaletteMode::PerFrame { quantizer, .. } => {
                if let Quantizer::NeuQuant { sample_factor } = quantizer
                    && !(1..=30).contains(sample_factor)
                {
                    return Err(EncodeError::InvalidInput(
                        "the sample factor must be between 1 and 30",
                    ));
                }
                None
            }
            PaletteMode::Global { palette, .. } => {
                let colors = palette.as_chunks::<3>().0;
                if colors.len() > 255 {
                    return Err(EncodeError::TooManyColors);
                }
                if colors.is_empty() {
                    return Err(EncodeError::MissingPalette);
                }
                header_palette = colors.concat();
                // The index after the colours is transparency.
                header_palette.extend_from_slice(&[0, 0, 0]);
                Some(ColorMap::new(colors))
            }
        };
        let mut encoder = Encoder::new(writer, width, height, &header_palette)?;
        encoder.set_repeat(options.repeat)?;
        let pixels = usize::from(width) * usize::from(height);
        let canvas = || -> Result<Vec<u32>, EncodeError> {
            let mut canvas = Vec::new();
            canvas
                .try_reserve_exact(pixels)
                .map_err(|_| EncodeError::InvalidInput("out of memory"))?;
            canvas.resize(pixels, TRANSPARENT);
            Ok(canvas)
        };
        // A pool that could not start any thread leaves the work to the caller.
        let pipeline = pool
            .filter(|pool| pool.threads() > 0)
            .map(|pool| Pipeline::new(pool, options.palette.clone(), global.clone()));
        Ok(Self {
            encoder,
            width,
            height,
            global,
            previous: canvas()?,
            current: canvas()?,
            options,
            started: false,
            pending: None,
            scratch: Scratch::default(),
            pipeline,
        })
    }

    /// Add a frame of `width * height` RGBA pixels shown for `delay` hundredths
    /// of a second. Alpha is one bit: zero is transparent, anything else opaque.
    /// Returns whether the frame differs from the previous one (the first frame
    /// always does).
    ///
    /// # Errors
    /// Returns an error if `rgba` has the wrong length or writing fails.
    pub fn add_frame(&mut self, rgba: &[u8], delay: u16) -> Result<bool, EncodeError> {
        self.submit(rgba, None, Timing::Delay(delay))
    }

    /// [`Self::add_frame`] for a frame that differs from the previous one only
    /// inside `damage`: pixels elsewhere are not read. Ignored for the first frame.
    ///
    /// # Errors
    /// Returns an error if `rgba` has the wrong length or writing fails.
    pub fn add_frame_with_damage(
        &mut self,
        rgba: &[u8],
        delay: u16,
        damage: &[Rect],
    ) -> Result<bool, EncodeError> {
        self.submit(rgba, Some(damage), Timing::Delay(delay))
    }

    /// Add a frame that starts at `at` hundredths of a second on the caller's
    /// clock; it lasts until the next frame's start, or the end given to
    /// [`Self::finish_at`]. Delays follow absolute times, so rounding never
    /// accumulates. `damage` is as for [`Self::add_frame_with_damage`].
    ///
    /// # Errors
    /// Returns an error if `rgba` has the wrong length or writing fails.
    pub fn add_frame_at(
        &mut self,
        rgba: &[u8],
        damage: Option<&[Rect]>,
        at: u64,
    ) -> Result<bool, EncodeError> {
        self.submit(rgba, damage, Timing::At(at))
    }

    /// Write the last frame and the trailer, and return the writer.
    ///
    /// # Errors
    /// Returns an error if writing fails.
    pub fn finish(mut self) -> Result<W, EncodeError> {
        if let Some(pending) = self.pending.take() {
            self.write(pending)?;
        }
        while let Some((show, encoded)) = self.next_compressed(true)? {
            self.emit(show, &encoded)?;
        }
        self.encoder.finish()
    }

    /// [`Self::finish`], with the last frame lasting until `end` (on the clock of
    /// [`Self::add_frame_at`]).
    ///
    /// # Errors
    /// Returns an error if writing fails.
    pub fn finish_at(mut self, end: u64) -> Result<W, EncodeError> {
        if let Some(pending) = self.pending.as_mut() {
            pending.delay = end.saturating_sub(pending.start);
        }
        self.finish()
    }

    fn submit(
        &mut self,
        rgba: &[u8],
        damage: Option<&[Rect]>,
        timing: Timing,
    ) -> Result<bool, EncodeError> {
        let screen = Rect::new(0, 0, self.width, self.height);
        if rgba.len() != screen.area() * 4 {
            return Err(EncodeError::InvalidInput(
                "too much or too little pixel data for the given width and height",
            ));
        }
        let first = !self.started;
        self.started = true;
        let (changed, cleared) = match damage {
            Some(damage) if !first => {
                let mut changed = Bounds::EMPTY;
                let mut cleared = Bounds::EMPTY;
                for &rect in damage {
                    self.ingest(
                        rgba,
                        rect.clip(self.width, self.height),
                        &mut changed,
                        &mut cleared,
                    );
                }
                (changed, cleared)
            }
            _ => {
                let mut changed = Bounds::EMPTY;
                let mut cleared = Bounds::EMPTY;
                self.ingest(rgba, screen, &mut changed, &mut cleared);
                (changed, cleared)
            }
        };

        let plan = if first {
            // The first frame covers the screen, so nothing depends on how a
            // viewer initialises it.
            Some(self.plan(screen, Rect::default()))
        } else if changed.is_empty() {
            (!self.options.merge_duplicates).then(|| Pending {
                rect: Rect::new(0, 0, 1, 1),
                pixels: vec![TRANSPARENT],
                delay: 0,
                dispose: Disposal::Keep,
                start: 0,
            })
        } else {
            let (mut draw, mut redraw) = if self.options.deltas {
                (changed.rect(), Rect::default())
            } else {
                (screen, screen)
            };
            if !cleared.is_empty() {
                // Pixels become transparent: the frame before clears its area,
                // grown to cover them, and this frame redraws what remains there.
                if let Some(pending) = self.pending.as_mut() {
                    let grown = pending.rect.union(cleared.rect());
                    pending.pixels.clear();
                    copy_rect(&self.previous, self.width, grown, &mut pending.pixels);
                    pending.rect = grown;
                    pending.dispose = Disposal::Background;
                    redraw = grown;
                    draw = draw.union(grown);
                }
            }
            Some(self.plan(draw, redraw))
        };

        let differs = first || !changed.is_empty();
        let Some(mut plan) = plan else {
            // A duplicate: the frame shown lasts longer.
            if let (Timing::Delay(delay), Some(pending)) = (timing, self.pending.as_mut()) {
                pending.delay += u64::from(delay);
            }
            return Ok(false);
        };
        if let Some(mut pending) = self.pending.take() {
            if let Timing::At(at) = timing {
                pending.delay = at.saturating_sub(pending.start);
            }
            self.write(pending)?;
        }
        match timing {
            Timing::Delay(delay) => plan.delay = u64::from(delay),
            Timing::At(at) => plan.start = at,
        }
        self.pending = Some(plan);

        // Restore `previous == current`.
        let changed = changed.rect();
        let width = usize::from(self.width);
        for y in usize::from(changed.top)..usize::from(changed.top) + usize::from(changed.height) {
            let start = y * width + usize::from(changed.left);
            let end = start + usize::from(changed.width);
            self.previous[start..end].copy_from_slice(&self.current[start..end]);
        }
        Ok(differs)
    }

    /// Copy `rect` of `rgba` into `current`, growing `changed` by the pixels that
    /// differ from `previous` and `cleared` by those that became transparent.
    fn ingest(&mut self, rgba: &[u8], rect: Rect, changed: &mut Bounds, cleared: &mut Bounds) {
        let width = usize::from(self.width);
        let (left, right) = (
            usize::from(rect.left),
            usize::from(rect.left) + usize::from(rect.width),
        );
        for y in usize::from(rect.top)..usize::from(rect.top) + usize::from(rect.height) {
            let row = y * width;
            let source = &rgba[(row + left) * 4..(row + right) * 4];
            let previous = &self.previous[row + left..row + right];
            let current = &mut self.current[row + left..row + right];
            let mut first = usize::MAX;
            let mut last = 0;
            let mut became_transparent = (usize::MAX, 0);
            for (x, ((pixel, &old), new)) in source
                .as_chunks::<4>()
                .0
                .iter()
                .zip(previous)
                .zip(current.iter_mut())
                .enumerate()
            {
                let value = normalize(*pixel);
                *new = value;
                if value != old {
                    first = first.min(x);
                    last = x + 1;
                    if value == TRANSPARENT {
                        became_transparent.0 = became_transparent.0.min(x);
                        became_transparent.1 = x + 1;
                    }
                }
            }
            if first < last {
                changed.add_span(y, left + first, left + last);
            }
            if became_transparent.0 < became_transparent.1 {
                cleared.add_span(y, left + became_transparent.0, left + became_transparent.1);
            }
        }
    }

    /// The frame drawing `rect` of `current`: pixels inside `redraw` (cleared by
    /// the previous frame's disposal) and changed pixels are drawn, the rest kept.
    fn plan(&self, rect: Rect, redraw: Rect) -> Pending {
        let width = usize::from(self.width);
        let mut pixels = Vec::with_capacity(rect.area());
        let redraw_rows =
            usize::from(redraw.top)..usize::from(redraw.top) + usize::from(redraw.height);
        let redraw_cols =
            usize::from(redraw.left)..usize::from(redraw.left) + usize::from(redraw.width);
        let min_run = usize::from(self.options.min_keep_run.max(1));
        for y in usize::from(rect.top)..usize::from(rect.top) + usize::from(rect.height) {
            let start = y * width + usize::from(rect.left);
            let end = start + usize::from(rect.width);
            let current = &self.current[start..end];
            let previous = &self.previous[start..end];
            let row_start = pixels.len();
            if redraw_rows.contains(&y) {
                for (x, (&new, &old)) in current.iter().zip(previous).enumerate() {
                    let x = usize::from(rect.left) + x;
                    pixels.push(if redraw_cols.contains(&x) || new != old {
                        new
                    } else {
                        TRANSPARENT
                    });
                }
            } else {
                pixels.extend(
                    current
                        .iter()
                        .zip(previous)
                        .map(|(&new, &old)| if new == old { TRANSPARENT } else { new }),
                );
            }
            if min_run > 1 {
                redraw_short_keeps(&mut pixels[row_start..], current, min_run);
            }
        }
        Pending {
            rect,
            pixels,
            delay: 0,
            dispose: Disposal::Keep,
            start: 0,
        }
    }

    /// Compress and write a final frame, or hand it to the pool and write those
    /// it has finished.
    fn write(&mut self, pending: Pending) -> Result<(), EncodeError> {
        let Some(pipeline) = self.pipeline.as_mut() else {
            let encoded = encode_frame(
                &pending,
                &self.options.palette,
                self.global.as_mut(),
                &mut self.scratch,
            );
            return self.emit(pending.show(), &encoded);
        };
        pipeline.submit(pending);
        loop {
            let full = self.pipeline.as_ref().is_some_and(Pipeline::is_full);
            let Some((show, encoded)) = self.next_compressed(full)? else {
                return Ok(());
            };
            self.emit(show, &encoded)?;
        }
    }

    fn next_compressed(&mut self, wait: bool) -> Result<Option<(Show, Encoded)>, EncodeError> {
        self.pipeline
            .as_mut()
            .map_or(Ok(None), |pipeline| pipeline.next(wait))
    }

    /// Write a compressed frame, splitting delays beyond u16.
    fn emit(&mut self, show: Show, encoded: &Encoded) -> Result<(), EncodeError> {
        let mut remaining = show.delay;
        let delay = hold(&mut remaining);
        let info = FrameInfo {
            left: show.rect.left,
            top: show.rect.top,
            width: show.rect.width,
            height: show.rect.height,
            delay,
            dispose: if remaining == 0 {
                show.dispose
            } else {
                Disposal::Keep
            },
            transparent: encoded.transparent,
            interlaced: false,
            needs_user_input: false,
        };
        self.encoder.write_compressed(
            info,
            encoded.palette.as_deref(),
            encoded.min_code_size,
            &encoded.data,
        )?;
        // The rest of a long hold: frames that change nothing, the last one
        // carrying the disposal.
        while remaining > 0 {
            let delay = hold(&mut remaining);
            let rect = if remaining == 0 && show.dispose != Disposal::Keep {
                show.rect
            } else {
                Rect::new(0, 0, 1, 1)
            };
            let indices = vec![0; rect.area()];
            let info = FrameInfo {
                left: rect.left,
                top: rect.top,
                width: rect.width,
                height: rect.height,
                delay,
                dispose: if remaining == 0 {
                    show.dispose
                } else {
                    Disposal::Keep
                },
                transparent: Some(0),
                interlaced: false,
                needs_user_input: false,
            };
            self.encoder
                .write_indexed(info, Some(&[0, 0, 0]), &indices)?;
        }
        Ok(())
    }
}

/// Draw again (with `current`, the colours shown there already) the runs of
/// kept pixels in `row` shorter than `min_run`.
fn redraw_short_keeps(row: &mut [u32], current: &[u32], min_run: usize) {
    let mut start = 0;
    while start < row.len() {
        if row[start] != TRANSPARENT {
            start += 1;
            continue;
        }
        let end = row[start..]
            .iter()
            .position(|&pixel| pixel != TRANSPARENT)
            .map_or(row.len(), |run| start + run);
        if end - start < min_run {
            row[start..end].copy_from_slice(&current[start..end]);
        }
        start = end;
    }
}

/// Take the next frame delay from a hold in centiseconds: at most u16, and
/// never leaving one centisecond, which viewers would play as a tenth of a second.
fn hold(remaining: &mut u64) -> u16 {
    let mut delay = (*remaining).min(u64::from(u16::MAX));
    if *remaining - delay == 1 {
        delay -= 1;
    }
    *remaining -= delay;
    u16::try_from(delay).unwrap_or(u16::MAX)
}

/// `rect` of a canvas, row by row.
fn copy_rect(canvas: &[u32], width: u16, rect: Rect, out: &mut Vec<u32>) {
    let width = usize::from(width);
    for y in usize::from(rect.top)..usize::from(rect.top) + usize::from(rect.height) {
        let start = y * width + usize::from(rect.left);
        out.extend_from_slice(&canvas[start..start + usize::from(rect.width)]);
    }
}

/// A frame's palette, transparent index and compressed indices.
#[derive(Default)]
struct Encoded {
    palette: Option<Vec<u8>>,
    transparent: Option<u8>,
    min_code_size: u8,
    data: Vec<u8>,
}

/// Buffers reused from frame to frame.
#[derive(Default)]
struct Scratch {
    indices: Vec<u8>,
    colors: ColorSet,
    lzw: lzw::FullEncoder,
}

fn encode_frame(
    pending: &Pending,
    mode: &PaletteMode,
    global: Option<&mut ColorMap>,
    scratch: &mut Scratch,
) -> Encoded {
    let pixels = &pending.pixels;
    let width = usize::from(pending.rect.width);
    let keeps = pixels.contains(&TRANSPARENT);
    let indices = &mut scratch.indices;
    let (palette, transparent) = match (mode, global) {
        (PaletteMode::Global { dither, .. }, Some(map)) => {
            let transparent = u8::try_from(map.palette().len()).unwrap_or(u8::MAX);
            map.map(pixels, width, *dither, transparent, indices);
            (None, keeps.then_some(transparent))
        }
        (PaletteMode::PerFrame { quantizer, dither }, _) => {
            let limit = if keeps { 255 } else { 256 };
            let colors = &mut scratch.colors;
            if colors.collect(pixels, limit) {
                // Exact: the colours in ascending order, transparency after them.
                let count = colors.len();
                let mut palette = Vec::with_capacity((count + 1) * 3);
                for color in colors.sorted() {
                    let [r, g, b, _] = color.to_le_bytes();
                    palette.extend_from_slice(&[r, g, b]);
                }
                let transparent = u8::try_from(count).unwrap_or(u8::MAX);
                if keeps {
                    palette.extend_from_slice(&[0, 0, 0]);
                }
                indices.clear();
                indices.reserve(pixels.len());
                let mut last = (TRANSPARENT, transparent);
                indices.extend(pixels.iter().map(|&pixel| {
                    if pixel != last.0 {
                        last = (pixel, colors.index_of(pixel).unwrap_or(transparent));
                    }
                    last.1
                }));
                (Some(palette), keeps.then_some(transparent))
            } else {
                let colors = quantizer.palette(pixels, limit);
                let transparent = u8::try_from(colors.len()).unwrap_or(u8::MAX);
                ColorMap::new(&colors).map(pixels, width, *dither, transparent, indices);
                let mut palette = colors.concat();
                if keeps {
                    palette.extend_from_slice(&[0, 0, 0]);
                }
                (Some(palette), keeps.then_some(transparent))
            }
        }
        (PaletteMode::Global { .. }, None) => unreachable!("a global palette mode has its map"),
    };
    let min_code_size = min_code_size(indices);
    let mut data = Vec::with_capacity(indices.len() / 4 + 16);
    scratch.lzw.encode(indices, min_code_size, &mut data);
    Encoded {
        palette,
        transparent,
        min_code_size,
        data,
    }
}

/// The distinct colours of a frame, up to a limit, with their palette indices.
/// Open addressing over 512 slots keyed by the colour; zero marks a free slot,
/// which is free to do because opaque colours are never zero.
pub(super) struct ColorSet {
    slots: Box<[u32; Self::SLOTS]>,
    indices: Box<[u8; Self::SLOTS]>,
    colors: Vec<u32>,
}

impl Default for ColorSet {
    fn default() -> Self {
        Self {
            slots: Box::new([0; Self::SLOTS]),
            indices: Box::new([0; Self::SLOTS]),
            colors: Vec::with_capacity(257),
        }
    }
}

impl ColorSet {
    const SLOTS: usize = 512;

    const fn slot(color: u32) -> usize {
        (color.wrapping_mul(0x9e37_79b1) >> 23) as usize
    }

    /// Collect the opaque colours of `pixels`; `false` once there are more than `limit`.
    pub(super) fn collect(&mut self, pixels: &[u32], limit: usize) -> bool {
        self.slots.fill(0);
        self.colors.clear();
        let mut last = TRANSPARENT;
        for &pixel in pixels {
            if pixel == last || pixel == TRANSPARENT {
                continue;
            }
            last = pixel;
            let mut slot = Self::slot(pixel);
            loop {
                match self.slots[slot] {
                    0 => {
                        if self.colors.len() == limit {
                            return false;
                        }
                        self.slots[slot] = pixel;
                        self.colors.push(pixel);
                        break;
                    }
                    color if color == pixel => break,
                    _ => slot = (slot + 1) % Self::SLOTS,
                }
            }
        }
        true
    }

    fn len(&self) -> usize {
        self.colors.len()
    }

    /// The colours in ascending (r, g, b) order, numbering them as palette indices.
    pub(super) fn sorted(&mut self) -> impl Iterator<Item = u32> + '_ {
        let key = |color: &u32| {
            let [r, g, b, _] = color.to_le_bytes();
            u32::from_be_bytes([0, r, g, b])
        };
        self.colors.sort_unstable_by_key(key);
        for (index, &color) in self.colors.iter().enumerate() {
            let mut slot = Self::slot(color);
            while self.slots[slot] != color {
                slot = (slot + 1) % Self::SLOTS;
            }
            // At most 256 colours.
            self.indices[slot] = u8::try_from(index).unwrap_or(u8::MAX);
        }
        self.colors.iter().copied()
    }

    fn index_of(&self, color: u32) -> Option<u8> {
        let mut slot = Self::slot(color);
        loop {
            match self.slots[slot] {
                0 => return None,
                found if found == color => return Some(self.indices[slot]),
                _ => slot = (slot + 1) % Self::SLOTS,
            }
        }
    }
}
