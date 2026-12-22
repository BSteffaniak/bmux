//! The backend that draws on the CPU: the reference every other is compared with.

use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;

use bmux_tui::geometry::Size;
use bmux_tui::image::ImagePayload;

use super::backend::{BackendInfo, RenderBackend, RenderError, Ticket, Wait};
use super::frame::{ColorHold, FrameBuffer};
use super::output::{CellFrame, RenderSpec, Rendered};
use super::scene::SceneList;
use super::tiles::{Outputs, Tiles};

/// Uncollected frames kept before the oldest is dropped.
const MAX_WAITING: usize = 8;

/// Buffers of one kind kept for reuse: more than a presenter that holds the last two frames
/// while the next is drawn needs.
const MAX_SPARE: usize = 4;

/// Draws scenes on the CPU, always the same bits: what tests, digests and snapshots are made
/// with, and what is there where nothing else is.
///
/// It draws the frames waiting when one of them is collected, so
/// [`collect`](RenderBackend::collect) never answers "not yet".
#[derive(Debug, Default)]
pub struct CpuBackend {
    tiles: Tiles,
    submitted: u64,
    waiting: VecDeque<Waiting>,
    /// What the last frame of each stream that holds colours showed.
    holds: BTreeMap<u32, ColorHold>,
    frames: Spares<FrameBuffer>,
    cells: Spares<CellFrame>,
    images: Spares<[u8]>,
}

/// A frame submitted and not collected.
#[derive(Debug)]
struct Waiting {
    ticket: Ticket,
    state: State,
}

#[derive(Debug)]
enum State {
    Submitted(Arc<SceneList>, RenderSpec),
    Drawn(Rendered),
}

impl CpuBackend {
    /// A backend with no buffers yet.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Draw `scene` and make what `spec` asks for.
    fn draw(&mut self, scene: &SceneList, spec: &RenderSpec) -> Rendered {
        let size = scene.pixels();
        let mut frame = spec
            .frame
            .then(|| self.frames.take(|_| true).unwrap_or_default());
        let mut cells = spec
            .cells
            .map(|_| self.cells.take(|_| true).unwrap_or_default());
        let mut image = spec.image.map(|format| {
            let length =
                usize::from(size.width) * usize::from(size.height) * format.bytes_per_pixel();
            self.images
                .take(|bytes| bytes.len() == length)
                .unwrap_or_else(|| std::iter::repeat_n(0, length).collect())
        });
        let hold = spec
            .cells
            .filter(|options| options.hold > 0)
            .map(|options| {
                let hold = self.holds.entry(spec.stream).or_default();
                if hold.threshold() != options.hold {
                    *hold = ColorHold::new(options.hold);
                }
                hold.resize(scene.cells());
                hold
            });
        let outputs = Outputs {
            frame: frame.as_mut().and_then(Arc::get_mut),
            cells: cells.as_mut().and_then(Arc::get_mut).zip(spec.cells),
            hold,
            image: image.as_mut().and_then(Arc::get_mut).zip(spec.image),
        };
        let mut rendered = Rendered::new(self.tiles.draw(scene, outputs));
        if spec.cells.is_some_and(|options| options.hold == 0) {
            self.holds.remove(&spec.stream);
        }
        if let Some(cells) = cells {
            self.cells.keep(&cells);
            rendered = rendered.with_cells(cells);
        }
        if let Some((bytes, format)) = image.zip(spec.image) {
            self.images.keep(&bytes);
            rendered = rendered.with_image(ImagePayload::Pixels {
                bytes,
                width: u32::from(size.width),
                height: u32::from(size.height),
                format,
            });
        }
        if let Some(frame) = frame {
            self.frames.keep(&frame);
            rendered = rendered.with_frame(frame);
        }
        rendered
    }
}

impl RenderBackend for CpuBackend {
    fn info(&self) -> BackendInfo {
        BackendInfo::new("CPU", "1 thread", false)
    }

    fn supports(&self, _spec: &RenderSpec) -> Result<(), RenderError> {
        Ok(())
    }

    fn submit(&mut self, scene: &Arc<SceneList>, spec: &RenderSpec) -> Result<Ticket, RenderError> {
        self.supports(spec)?;
        if let Some(options) = &spec.cells {
            let [columns, rows] = options.encoding.density();
            let (cells, pixels) = (scene.cells(), scene.pixels());
            let wanted = Size::new(
                cells.width.saturating_mul(columns),
                cells.height.saturating_mul(rows),
            );
            if pixels != wanted {
                return Err(RenderError::Unsupported(format!(
                    "{:?} cells need a view of {} x {} pixels, not {} x {}",
                    options.encoding, wanted.width, wanted.height, pixels.width, pixels.height
                )));
            }
        }
        if self.waiting.len() >= MAX_WAITING {
            self.waiting.pop_front();
        }
        self.submitted += 1;
        let ticket = Ticket::new(self.submitted);
        self.waiting.push_back(Waiting {
            ticket,
            state: State::Submitted(Arc::clone(scene), *spec),
        });
        Ok(ticket)
    }

    fn collect(&mut self, ticket: Ticket, _wait: Wait) -> Result<Option<Rendered>, RenderError> {
        let position = self
            .waiting
            .iter()
            .position(|waiting| waiting.ticket == ticket)
            .ok_or(RenderError::UnknownTicket)?;
        for index in 0..self.waiting.len() {
            let drawn = match &self.waiting[index].state {
                State::Submitted(scene, spec) => {
                    let (scene, spec) = (Arc::clone(scene), *spec);
                    self.draw(&scene, &spec)
                }
                State::Drawn(_) => continue,
            };
            self.waiting[index].state = State::Drawn(drawn);
        }
        match self.waiting.remove(position).map(|waiting| waiting.state) {
            Some(State::Drawn(rendered)) => Ok(Some(rendered)),
            _ => Err(RenderError::UnknownTicket),
        }
    }
}

/// Buffers given to callers, taken back once nothing else holds them.
#[derive(Debug)]
struct Spares<T: ?Sized>(VecDeque<Arc<T>>);

impl<T: ?Sized> Default for Spares<T> {
    fn default() -> Self {
        Self(VecDeque::new())
    }
}

impl<T: ?Sized> Spares<T> {
    /// A buffer nobody holds that `fits`. Free ones that do not fit are let go.
    fn take(&mut self, fits: impl Fn(&T) -> bool) -> Option<Arc<T>> {
        self.0
            .retain_mut(|spare| Arc::get_mut(spare).is_none_or(|spare| fits(spare)));
        let free = self
            .0
            .iter_mut()
            .position(|spare| Arc::get_mut(spare).is_some())?;
        self.0.remove(free)
    }

    /// Remember `buffer`, about to be given out.
    fn keep(&mut self, buffer: &Arc<T>) {
        if self.0.len() >= MAX_SPARE {
            self.0.pop_front();
        }
        self.0.push_back(Arc::clone(buffer));
    }
}
