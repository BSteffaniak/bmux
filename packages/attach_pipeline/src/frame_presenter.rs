//! Frames painted straight into a `bmux_tui` terminal by the attach renderer.
//!
//! A [`FramePresenter`] owns the terminal a client presents through: the attach renderer paints
//! each frame into it in place, over the frame it shows (see [`crate::canvas`]), and the terminal
//! encodes only what changed. Styles, the cursor, synchronized output and row moves come from the
//! terminal, not the renderer. Images are the terminal's image scene: the presenter's image
//! compositor, the one encoder of image protocol bytes, writes it through the terminal's output
//! hooks, after the frame's cells.
//!
//! Every client presents this way. A headless client's terminal encodes nothing; it keeps the
//! frame and its change for observers, which mirror the change the terminal made (see
//! [`FramePresenter::shown_changes`]).

#[cfg(image_protocols)]
use std::cell::RefCell;
#[cfg(image_protocols)]
use std::io::Write;

use bmux_tui::buffer::Buffer;
use bmux_tui::geometry::Rect;
use bmux_tui::link::LinkTable;
use bmux_tui::paint::{LocalRect, PaintCx};
use bmux_tui::pointer::PointerShapeCapability;
use bmux_tui::terminal::{FrameChanges, ScrollRegionAcceleration, Terminal, TryDrawError};

use crate::canvas::{Canvas, FrameOutput};
use crate::projection::ProjectionFailure;

/// Presents frames through a `bmux_tui` terminal.
pub struct FramePresenter {
    terminal: Terminal<Vec<u8>>,
    /// Encodes the terminal's image scene for the host.
    #[cfg(image_protocols)]
    images: Images,
    /// A frame was presented since the presenter was made or last forgot: the next frame can be
    /// painted over it rather than over a blank screen.
    shown: bool,
    /// What the last call to [`Self::present`] did to the frame shown before it.
    last: Last,
    /// Storage of a written frame's bytes given back with [`Self::recycle`].
    spare_output: Vec<u8>,
}

impl Default for FramePresenter {
    fn default() -> Self {
        Self::new()
    }
}

/// The host's image protocols and the compositor that writes them: the only encoder of image
/// protocol bytes, fed the terminal's image scene through its output hooks.
#[cfg(image_protocols)]
#[derive(Default)]
struct Images {
    compositor: bmux_image::tui::TuiImageCompositor,
    /// The host's image capabilities and limits; without them, no image is written.
    host: Option<(
        bmux_image::host_caps::HostImageCapabilities,
        bmux_image::ImageConfig,
    )>,
    /// The capabilities or limits changed since a frame was last written: the next frame writes
    /// the scene with them, releasing what they no longer allow.
    reconfigured: bool,
    /// Why images were left out since a frame last wrote all of a changed scene: each reason is
    /// logged once, not for every frame of a program that keeps drawing such images.
    reported: std::collections::BTreeSet<String>,
    /// The host does not show the scene as last presented: an image is being sent in parts, or
    /// was, and waits to be placed.
    #[cfg(feature = "image-kitty")]
    owed: bool,
}

/// One frame's image output: the compositor it works on once it is written, committed with it.
#[cfg(image_protocols)]
struct ImageFrame<'images> {
    images: &'images Images,
    staged: RefCell<Option<bmux_image::tui::TuiImageCompositor>>,
    /// The payloads of the frame's images that were checked already.
    checked: RefCell<Vec<bmux_tui::image::ImagePayload>>,
    /// What this frame left out of its images, once it wrote a changed scene.
    left_out: RefCell<Option<LeftOut>>,
}

/// Images left out of a frame, and why.
#[cfg(image_protocols)]
type LeftOut = Vec<(
    Option<bmux_tui::image::ImageKey>,
    bmux_image::tui::TuiImageError,
)>;

#[cfg(image_protocols)]
impl ImageFrame<'_> {
    /// The compositor this frame writes with, staged from the committed one on first use.
    fn staged(&self) -> std::cell::RefMut<'_, bmux_image::tui::TuiImageCompositor> {
        std::cell::RefMut::map(self.staged.borrow_mut(), |staged| {
            staged.get_or_insert_with(|| self.images.compositor.clone())
        })
    }

    /// Before the frame's cells: when the image scene changed (or the frame is full), clear raster
    /// footprints the change may leave; whether every cell must be repainted.
    fn prepare_output(
        &self,
        writer: &mut Vec<u8>,
        delta: Option<&bmux_tui::image_scene::ImageSceneDelta>,
    ) -> std::io::Result<bmux_tui::terminal::Repaint> {
        if self.images.host.is_none()
            || (!self.images.reconfigured && delta.is_some_and(delta_is_empty))
        {
            return Ok(bmux_tui::terminal::Repaint::Changes);
        }
        let changed = delta.filter(|_| !self.images.reconfigured);
        self.staged().prepare_output_regions(writer, changed)
    }

    /// After the frame's cells: write the image scene, keeping the frame's cursor. The scene is
    /// written when the frame repainted every cell or changed the scene; otherwise only a raster
    /// image the frame's cells were written over needs writing again (Kitty keeps placements
    /// apart from the cells).
    ///
    /// An image that cannot be written is left out; the frame's cells and its other images are
    /// not held back by it.
    fn render(
        &self,
        writer: &mut Vec<u8>,
        scene: &bmux_tui::image_scene::ImageScene,
        delta: &bmux_tui::image_scene::ImageSceneDelta,
        written: &bmux_tui::terminal::Written<'_>,
        (cols, rows): (u16, u16),
    ) -> std::io::Result<()> {
        let Some((capabilities, config)) = &self.images.host else {
            return Ok(());
        };
        let raster = capabilities.preferred_protocol()
            != Some(bmux_image::model::ImageProtocol::KittyGraphics);
        let terminal = bmux_image::compositor::PaneRect {
            x: 0,
            y: 0,
            w: cols,
            h: rows,
        };
        #[cfg(feature = "image-kitty")]
        let owed = self.images.owed && {
            // Text goes on between the parts of an image, other graphics wait for the last one.
            if !self.images.reconfigured && self.images.compositor.transfer_wanted(scene, terminal)
            {
                return Ok(());
            }
            true
        };
        #[cfg(not(feature = "image-kitty"))]
        let owed = false;
        let needed = self.images.reconfigured
            || owed
            || matches!(written, bmux_tui::terminal::Written::All)
            || !delta_is_empty(delta)
            || (raster
                && scene
                    .placements()
                    .any(|image| written.touches(image.destination.intersection(image.clip))));
        if !needed {
            return Ok(());
        }
        writer.write_all(b"\x1b7")?;
        let mut staged = self.staged();
        staged.set_checked(self.checked.take());
        let changed = self.images.reconfigured || !delta_is_empty(delta);
        if changed {
            staged.retry_left_out();
        }
        if raster
            && !self.images.reconfigured
            && !matches!(written, bmux_tui::terminal::Written::All)
        {
            staged.keep_rasters(scene, terminal, |area| written.touches(area));
        }
        let left_out = staged.render_showable(writer, scene, terminal, capabilities, config);
        if changed || !left_out.is_empty() {
            self.left_out.replace(Some(left_out));
        }
        writer.write_all(b"\x1b8")
    }
}

/// Whether a frame changed no image.
#[cfg(image_protocols)]
const fn delta_is_empty(delta: &bmux_tui::image_scene::ImageSceneDelta) -> bool {
    delta.upserted.is_empty() && delta.removed.is_empty()
}

#[cfg(image_protocols)]
impl Images {
    /// Log why a frame left images out, once for each reason.
    fn report(&mut self, left_out: &LeftOut) {
        if left_out.is_empty() {
            self.reported.clear();
        }
        for (key, error) in left_out {
            let reason = match error {
                bmux_image::tui::TuiImageError::InvalidPayload { reason, .. } => reason.clone(),
                error => error.to_string(),
            };
            if self.reported.insert(reason.clone()) {
                let image = key.as_ref().map(bmux_tui::image::ImageKey::as_str);
                switchy_log::warn!(image, %reason, "image not shown: the frame leaves it out");
            }
        }
    }

    /// Commit a frame's staged compositor when the frame was written, or mark what a failed
    /// one may have written for repair.
    fn settle(
        &mut self,
        staged: Option<bmux_image::tui::TuiImageCompositor>,
        written: bool,
        failed: bool,
    ) {
        if written {
            // A written frame wrote what the host needed (a headless one writes nothing).
            self.reconfigured = false;
            if let Some(staged) = staged {
                self.compositor = staged;
                #[cfg(feature = "image-kitty")]
                {
                    self.owed = self.compositor.transferring();
                }
            }
        } else if failed && let Some(staged) = staged {
            self.compositor.invalidate_after_failed_output(&staged);
        }
    }
}

/// What presenting a frame did to the frame shown before it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Last {
    /// Nothing is known (nothing presented, a frame not presented).
    Unknown,
    /// Nothing changed.
    Unchanged,
    /// It was painted in place over it: the terminal holds what changed.
    Over,
    /// It was painted whole, over a blank screen.
    Full,
}

/// What the last frame presented changed in the frame shown before it, so the same frame can be
/// kept elsewhere (an observer's copy) by applying the change instead of painting it again.
pub enum ShownChanges<'presenter> {
    /// Nothing is known: no frame was presented.
    Unknown,
    /// Nothing changed.
    Unchanged,
    /// The frame's moves and changed cells, and the cells it shows.
    Changed {
        cells: &'presenter Buffer,
        changes: FrameChanges<'presenter>,
        /// The targets of the hyperlinks the cells name.
        links: &'presenter LinkTable,
    },
    /// The frame was painted whole: these are its cells, and their hyperlinks' targets.
    All {
        cells: &'presenter Buffer,
        links: &'presenter LinkTable,
    },
}

/// What presenting a frame produced.
#[derive(Debug)]
pub enum Presented {
    /// Bytes to write to the host, the whole frame (empty for a terminal that encodes nothing).
    Frame(Vec<u8>),
    /// Nothing changed on the host.
    Unchanged,
    /// The frame holds what a terminal frame cannot show; nothing was presented, and the next
    /// frame repaints in full.
    Unsupported(ProjectionFailure),
}

/// A frame to present.
#[derive(Clone, Copy, Debug)]
pub struct FrameSpec {
    /// The frame starts from a blank screen, as the renderer's full frames do.
    pub full: bool,
    pub size: (u16, u16),
    /// The host has left and right margins (DECSLRM), so a narrower pane scrolls inside them.
    pub margins: bool,
    /// The frame is shown on a host terminal; otherwise it is only kept for observers.
    pub host: bool,
}

/// A presented frame: what the render returned, what presenting produced, and what the frame
/// produced beside its cells.
#[derive(Debug)]
pub struct PresentedFrame<T> {
    pub result: T,
    pub presented: Presented,
    pub output: FrameOutput,
}

/// Why a frame was not painted: the render failed, or the frame cannot be shown.
enum Abandoned<E> {
    Render(E),
    Unsupported,
}

impl FramePresenter {
    /// A presenter that has shown nothing yet: its first frame repaints in full.
    #[must_use]
    pub fn new() -> Self {
        let mut terminal = Terminal::new(Vec::new(), Rect::new(0, 0, 0, 0));
        // Attach clients present pointer shapes themselves.
        terminal.set_pointer_capability(PointerShapeCapability::Unsupported);
        Self {
            terminal,
            #[cfg(image_protocols)]
            images: Images::default(),
            shown: false,
            last: Last::Unknown,
            spare_output: Vec::new(),
        }
    }

    /// Select the host's image capabilities and limits: the image scene is written with them.
    #[cfg(image_protocols)]
    pub fn set_image_host(
        &mut self,
        capabilities: bmux_image::host_caps::HostImageCapabilities,
        config: bmux_image::ImageConfig,
    ) {
        let unchanged = self.images.host.as_ref().is_some_and(|(shown, limits)| {
            *shown == capabilities
                && (
                    limits.enabled,
                    limits.max_image_bytes,
                    limits.max_images_per_pane,
                ) == (
                    config.enabled,
                    config.max_image_bytes,
                    config.max_images_per_pane,
                )
        });
        if !unchanged {
            self.images.reconfigured = true;
        }
        self.images.host = Some((capabilities, config));
    }

    /// Send large images to a Kitty host in parts between frames, instead of within the frame that
    /// first shows them: the caller writes them with [`Self::write_image_part`].
    #[cfg(feature = "image-kitty")]
    pub const fn set_paced_images(&mut self, paced: bool) {
        self.images.compositor.set_paced(paced);
    }

    /// Whether the host does not show the last frame's images yet, because one is sent in parts.
    #[cfg(feature = "image-kitty")]
    #[must_use]
    pub const fn images_owed(&self) -> bool {
        self.images.owed
    }

    /// Whether [`Self::write_image_part`] has more to write.
    #[cfg(feature = "image-kitty")]
    #[must_use]
    pub const fn sends_image(&self) -> bool {
        self.images.compositor.transferring()
    }

    /// Append the next part of the image being sent to `out`, about `length` bytes. After the last
    /// one, the next frame places the image: one is due even if nothing else changed.
    #[cfg(feature = "image-kitty")]
    pub fn write_image_part(&mut self, out: &mut Vec<u8>, length: usize) {
        // Writing into memory does not fail.
        let _ = self.images.compositor.write_part(out, length);
    }

    /// Give back the bytes of a frame once written, so a later frame writes into their storage
    /// instead of allocating its own.
    pub fn recycle(&mut self, mut bytes: Vec<u8>) {
        if bytes.capacity() > self.spare_output.capacity() {
            bytes.clear();
            self.spare_output = bytes;
        }
    }

    /// Remove every image the compositor put on the host (when leaving it), writing the removal
    /// to `out`; nothing is written without image capabilities.
    ///
    /// # Errors
    /// Returns what writing to `out` returns; the removal is then repeated by the next frame.
    #[cfg(image_protocols)]
    pub fn release_images(&mut self, out: &mut impl Write) -> std::io::Result<()> {
        let Some((capabilities, _)) = &self.images.host else {
            return Ok(());
        };
        self.images.compositor.cleanup(out, capabilities)?;
        #[cfg(feature = "image-kitty")]
        {
            self.images.owed = false;
        }
        Ok(())
    }

    /// The images the last frame presented left showing: the terminal's committed image scene,
    /// which observers mirror.
    #[must_use]
    pub const fn image_scene(&self) -> &bmux_tui::image_scene::ImageScene {
        self.terminal.image_scene()
    }

    /// Whether the last frame presented left any image showing.
    #[must_use]
    pub fn shows_images(&self) -> bool {
        self.terminal.image_scene().placements().next().is_some()
    }

    /// Select what the host shows beyond colors (styled underlines and the like): frames keep
    /// it, and degrade what the host lacks (a curly underline to a single one).
    pub const fn set_output_features(
        &mut self,
        features: bmux_tui::capabilities::TerminalOutputFeatures,
    ) {
        self.terminal.set_output_features(features);
    }

    /// Show `colors` in place of the host's own default and ANSI colors, also in cells already on
    /// the screen. Cells keep naming the default: only what is written changes.
    pub fn set_default_colors(&mut self, colors: &bmux_tui::capabilities::DefaultColors) {
        self.terminal.set_default_colors(colors);
    }

    /// The colors frames show in place of the host's own, `None` while there are none.
    #[must_use]
    pub const fn default_colors(
        &self,
    ) -> Option<&std::sync::Arc<bmux_tui::capabilities::DefaultColors>> {
        self.terminal.default_colors()
    }

    /// Select whether frames are wrapped in a synchronized update (DEC mode 2026).
    pub const fn set_synchronized_output(&mut self, enabled: bool) {
        self.terminal.set_synchronized_output(enabled);
    }

    /// Select whether frames are encoded (the default); a headless client's are not, and are
    /// kept only for observers.
    pub const fn set_encoding(&mut self, enabled: bool) {
        self.terminal.set_encoding(enabled);
    }

    /// Paint a frame with `paint`, over the last frame presented, and return the bytes that
    /// change the host to match.
    ///
    /// The frame counts as shown once its bytes are returned; when they do not reach the host,
    /// [`Self::forget`] makes the next frame repaint in full.
    ///
    /// # Errors
    /// Returns the render's error; nothing is presented, and the next frame repaints in full.
    pub fn present<T, E>(
        &mut self,
        spec: &FrameSpec,
        paint: impl FnOnce(&mut Canvas<'_, '_, '_>) -> Result<T, E>,
    ) -> Result<PresentedFrame<T>, E> {
        self.last = Last::Unknown;
        let (cols, rows) = spec.size;
        self.terminal.resize(Rect::new(0, 0, cols, rows));
        if spec.full {
            self.terminal.reset();
        }
        self.terminal
            .set_scroll_region_acceleration(if spec.margins {
                ScrollRegionAcceleration::AutoWithMargins
            } else {
                ScrollRegionAcceleration::Auto
            });
        self.terminal.writer_mut().clear();
        let mut output = if spec.host {
            FrameOutput::for_host()
        } else {
            FrameOutput::default()
        };
        let mut result = None;
        // The image compositor is staged when the frame is written and committed with it.
        #[cfg(image_protocols)]
        let images = ImageFrame {
            images: &self.images,
            staged: RefCell::new(None),
            checked: RefCell::default(),
            left_out: RefCell::default(),
        };
        let drawn = self.terminal.try_draw_over_with_output_hooks(
            |cx| {
                let value = paint(&mut Canvas::new(cx, &mut output)).map_err(Abandoned::Render)?;
                result = Some(value);
                if output.rejection().is_some() {
                    return Err(Abandoned::Unsupported);
                }
                #[cfg(image_protocols)]
                images.checked.replace(output.take_checked_images());
                #[cfg(image_protocols)]
                let reconfigured = images.images.reconfigured;
                // The image sent in parts is there: place it.
                #[cfg(feature = "image-kitty")]
                let reconfigured = reconfigured
                    || (images.images.owed && !images.images.compositor.transferring());
                #[cfg(not(image_protocols))]
                let reconfigured = false;
                Ok(reconfigured)
            },
            |writer, delta| {
                // Raster images leave footprints: their cells are repainted (or, when what reached
                // the host is unknown, the screen is cleared and repainted).
                #[cfg(image_protocols)]
                return images.prepare_output(writer, delta);
                #[cfg(not(image_protocols))]
                {
                    let _ = (writer, delta);
                    Ok(bmux_tui::terminal::Repaint::Changes)
                }
            },
            |writer, scene, delta, written| {
                #[cfg(image_protocols)]
                images.render(writer, scene, delta, written, (cols, rows))?;
                #[cfg(not(image_protocols))]
                let _ = (writer, scene, delta, written);
                Ok(())
            },
        );
        #[cfg(image_protocols)]
        {
            let (staged, left_out) = (images.staged.into_inner(), images.left_out.into_inner());
            if let Some(left_out) = left_out {
                self.images.report(&left_out);
            }
            self.images.settle(
                staged,
                matches!(drawn, Ok(Some(_))),
                matches!(drawn, Err(TryDrawError::Io(_))),
            );
        }
        let presented = self.settle(drawn, &mut output)?;
        let Some(result) = result else {
            unreachable!("a frame that was painted returned the render's result");
        };
        Ok(PresentedFrame {
            result,
            presented,
            output,
        })
    }

    /// What a drawn (or abandoned) frame presented, recording it as the frame shown.
    fn settle<E>(
        &mut self,
        drawn: Result<Option<bmux_tui::terminal::DrawStats>, TryDrawError<Abandoned<E>>>,
        output: &mut FrameOutput,
    ) -> Result<Presented, E> {
        Ok(match drawn {
            Ok(Some(_)) => {
                self.shown = true;
                self.last = if self.terminal.last_changes().is_some() {
                    Last::Over
                } else {
                    Last::Full
                };
                // The next frame writes into a buffer a caller recycled, if any.
                let spare = std::mem::take(&mut self.spare_output);
                Presented::Frame(std::mem::replace(self.terminal.writer_mut(), spare))
            }
            Ok(None) => {
                self.last = Last::Unchanged;
                Presented::Unchanged
            }
            Err(TryDrawError::Rejected(Abandoned::Render(error))) => {
                self.forget();
                return Err(error);
            }
            Err(TryDrawError::Rejected(Abandoned::Unsupported)) => {
                self.forget();
                Presented::Unsupported(output.take_rejection().unwrap_or(
                    ProjectionFailure::Unsupported {
                        reason: "frame rejected",
                    },
                ))
            }
            Err(TryDrawError::Io(error)) => {
                // Frames are written into memory, and images that cannot be are left out: only a
                // fault of the encoder ends here. Nothing is shown, and the next frame is full.
                switchy_log::error!(%error, "a frame could not be written");
                self.forget();
                Presented::Unchanged
            }
        })
    }

    /// Forget what was presented, so the next frame repaints in full: after its bytes failed to
    /// reach the host, or after the host was changed some other way.
    pub fn forget(&mut self) {
        // The host's images are uncertain too: the next frame removes and places them anew.
        #[cfg(image_protocols)]
        self.images.compositor.clear();
        self.terminal.reset();
        self.shown = false;
        self.last = Last::Unknown;
    }

    /// Whether a frame was presented since the presenter was made or last forgot. Until one is,
    /// frames must be full: they are painted over a blank screen.
    #[must_use]
    pub const fn shown(&self) -> bool {
        self.shown
    }

    /// The cells of the last frame presented, unless forgotten.
    #[must_use]
    pub fn shown_cells(&self) -> Option<&Buffer> {
        self.shown
            .then(|| self.terminal.retained_buffer())
            .flatten()
    }

    /// The scrolls the terminal applied presenting the last frame: rows it moved on the host
    /// instead of writing them again.
    #[must_use]
    pub fn applied_scrolls(&self) -> &[bmux_tui::terminal::AppliedScroll] {
        self.terminal.applied_scrolls()
    }

    /// What the last frame presented changed in the one shown before it.
    #[must_use]
    pub fn shown_changes(&self) -> ShownChanges<'_> {
        match (
            self.last,
            self.terminal.retained_buffer(),
            self.terminal.last_changes(),
        ) {
            (Last::Unchanged, _, _) => ShownChanges::Unchanged,
            (Last::Over, Some(cells), Some(changes)) => ShownChanges::Changed {
                cells,
                changes,
                links: self.terminal.retained_links(),
            },
            (Last::Full, Some(cells), _) => ShownChanges::All {
                cells,
                links: self.terminal.retained_links(),
            },
            _ => ShownChanges::Unknown,
        }
    }
}

/// Bring a copy of the frames a presenter shows up to date.
///
/// Paints over the copy of the frame shown before the last one the change the last one made.
/// Returns `false` when the change is unknown (no frame was presented), leaving the copy as it
/// was.
/// Register with `cx`'s frame the hyperlinks the shown cells name: keys are a link's own
/// hash, so copied cells keep naming them.
fn register_links(cx: &mut PaintCx<'_, '_>, links: &LinkTable) {
    for (_, link) in links.iter() {
        let _ = cx.link(&link.uri, link.id.as_deref());
    }
}

pub fn paint_shown_changes(cx: &mut PaintCx<'_, '_>, shown: &ShownChanges<'_>) -> bool {
    match shown {
        ShownChanges::Unknown => false,
        ShownChanges::Unchanged => true,
        ShownChanges::Changed {
            cells,
            changes,
            links,
        } => {
            register_links(cx, links);
            for (area, rows) in changes.moves() {
                cx.move_cells(LocalRect::terminal(area), rows);
            }
            for (y, run) in changes.runs() {
                cx.copy_cells(cells, y, run);
            }
            true
        }
        ShownChanges::All { cells, links } => {
            register_links(cx, links);
            let area = cells.area();
            for y in area.y..area.bottom() {
                cx.copy_cells(cells, y, area.x..area.right());
            }
            true
        }
    }
}

#[cfg(all(test, feature = "image-kitty"))]
mod paced_tests;
#[cfg(test)]
mod tests {
    use super::{FramePresenter, FrameSpec, Presented, ShownChanges};
    use crate::AttachCursorState;
    use crate::projection::ProjectionFailure;
    use bmux_tui::style::Style;

    fn spec(full: bool) -> FrameSpec {
        FrameSpec {
            full,
            size: (10, 2),
            margins: false,
            host: false,
        }
    }

    fn present(
        presenter: &mut FramePresenter,
        full: bool,
        text: Option<(u16, &str)>,
        cursor: Option<AttachCursorState>,
    ) -> Presented {
        presenter
            .present(&spec(full), |canvas| {
                if let Some((y, text)) = text {
                    canvas.text(0, y, text, Style::new());
                }
                canvas.set_cursor(cursor);
                Ok::<_, ()>(())
            })
            .unwrap()
            .presented
    }

    #[test]
    fn frames_write_what_changed_and_nothing_when_nothing_did() {
        let mut presenter = FramePresenter::new();
        assert!(!presenter.shown());
        let cursor = Some(AttachCursorState {
            x: 1,
            y: 1,
            visible: true,
            style: bmux_tui::frame::CursorStyle::DEFAULT,
        });
        let Presented::Frame(first) = present(&mut presenter, true, Some((0, "hello")), cursor)
        else {
            panic!("the first frame is presented");
        };
        assert!(String::from_utf8_lossy(&first).contains("hello"));
        assert!(presenter.shown());
        assert!(matches!(
            presenter.shown_changes(),
            ShownChanges::All { .. }
        ));
        assert!(matches!(
            present(&mut presenter, false, None, cursor),
            Presented::Unchanged
        ));
        assert!(matches!(presenter.shown_changes(), ShownChanges::Unchanged));
        let Presented::Frame(edit) = present(&mut presenter, false, Some((1, "world")), cursor)
        else {
            panic!("an edit is presented");
        };
        let edit = String::from_utf8_lossy(&edit);
        assert!(
            edit.contains("world") && !edit.contains("hello"),
            "{edit:?}"
        );
        assert!(matches!(
            presenter.shown_changes(),
            ShownChanges::Changed { .. }
        ));
        let moved = Some(AttachCursorState {
            x: 2,
            y: 0,
            visible: true,
            style: bmux_tui::frame::CursorStyle::DEFAULT,
        });
        assert!(matches!(
            present(&mut presenter, false, None, moved),
            Presented::Frame(_)
        ));
    }

    #[test]
    fn rejected_frames_present_nothing_and_forgetting_repaints() {
        let mut presenter = FramePresenter::new();
        assert!(matches!(
            present(&mut presenter, true, Some((0, "kept")), None),
            Presented::Frame(_)
        ));
        let rejected = presenter
            .present(&spec(false), |canvas| {
                canvas.text(0, 1, "half", Style::new());
                canvas.reject(ProjectionFailure::Budget {
                    resource: "operations",
                    used: 2,
                    limit: 1,
                });
                Ok::<_, ()>(())
            })
            .unwrap();
        assert!(matches!(
            rejected.presented,
            Presented::Unsupported(ProjectionFailure::Budget { .. })
        ));
        assert!(!presenter.shown(), "a rejected frame leaves nothing shown");
        let Presented::Frame(repaint) = present(&mut presenter, true, Some((0, "kept")), None)
        else {
            panic!("a full frame after a rejection is presented");
        };
        assert!(String::from_utf8_lossy(&repaint).contains("kept"));
        assert!(
            presenter
                .present(&spec(false), |_| Err::<(), _>("render failed"))
                .is_err(),
            "a failed render presents nothing"
        );
        assert!(!presenter.shown());
    }
}

#[cfg(all(test, feature = "image-kitty", feature = "image-sixel"))]
mod image_tests {
    use super::{FramePresenter, FrameSpec, Presented};
    use bmux_image::host_caps::HostImageCapabilities;
    use bmux_tui::geometry::Rect;
    use bmux_tui::image::{
        ImageFit, ImageKey, ImageLifecycle, ImagePayload, ImagePixelFormat, ImagePlacement,
    };
    use bmux_tui::style::Style;

    fn presenter(kitty: bool) -> FramePresenter {
        let mut presenter = FramePresenter::new();
        presenter.set_image_host(
            HostImageCapabilities {
                kitty_graphics: kitty,
                sixel: !kitty,
                cell_pixel_width: 2,
                cell_pixel_height: 4,
                ..HostImageCapabilities::default()
            },
            bmux_image::ImageConfig::default(),
        );
        presenter
    }

    fn image(destination: Rect) -> ImagePlacement {
        ImagePlacement {
            fit: ImageFit::Stretch,
            allocation: None,
            key: ImageKey::new("picture"),
            payload: ImagePayload::Pixels {
                bytes: vec![200; 8 * 8 * 4].into(),
                width: 8,
                height: 8,
                format: ImagePixelFormat::Rgba8,
            },
            destination,
            clip: destination,
            lifecycle: ImageLifecycle::Frame,
            z: 0,
        }
    }

    /// Present a frame writing `text` at row `y`; with `images`, the frame declares that image set.
    fn frame(
        presenter: &mut FramePresenter,
        text: Option<(u16, &str)>,
        images: Option<&[ImagePlacement]>,
    ) -> String {
        let spec = FrameSpec {
            full: !presenter.shown(),
            size: (20, 6),
            margins: false,
            host: false,
        };
        let frame = presenter
            .present(&spec, |canvas| {
                if let Some((y, text)) = text {
                    canvas.text(0, y, text, Style::new());
                }
                if let Some(images) = images {
                    canvas.declare_images();
                    for image in images {
                        canvas.image(image.clone());
                    }
                }
                Ok::<_, ()>(())
            })
            .unwrap();
        match frame.presented {
            Presented::Frame(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
            Presented::Unchanged => String::new(),
            Presented::Unsupported(failure) => panic!("unsupported frame: {failure:?}"),
        }
    }

    /// A presenter for a host of each image protocol this build has, and what an image starts
    /// with there.
    fn image_hosts() -> Vec<(FramePresenter, &'static str)> {
        let none = HostImageCapabilities {
            cell_pixel_width: 2,
            cell_pixel_height: 4,
            ..HostImageCapabilities::default()
        };
        let hosts = [
            (
                cfg!(feature = "image-kitty"),
                HostImageCapabilities {
                    kitty_graphics: true,
                    ..none.clone()
                },
                "\x1b_Ga=p",
            ),
            (
                cfg!(feature = "image-sixel"),
                HostImageCapabilities {
                    sixel: true,
                    ..none.clone()
                },
                "\x1bP",
            ),
            (
                cfg!(feature = "image-iterm2"),
                HostImageCapabilities {
                    iterm2_inline: true,
                    ..none
                },
                "\x1b]1337;",
            ),
        ];
        hosts
            .into_iter()
            .filter(|(built, ..)| *built)
            .map(|(_, capabilities, start)| {
                let mut presenter = FramePresenter::new();
                presenter.set_image_host(capabilities, bmux_image::ImageConfig::default());
                (presenter, start)
            })
            .collect()
    }

    /// A picture of 3840 x 2160 pixels: a small file, more pixels than the default limit takes.
    fn large_image(key: &str, destination: Rect) -> ImagePlacement {
        static PNG: std::sync::LazyLock<std::sync::Arc<[u8]>> = std::sync::LazyLock::new(|| {
            bmux_raster::encode_png(3840, 2160, 3, &vec![90; 3840 * 2160 * 3])
                .unwrap()
                .into()
        });
        ImagePlacement {
            key: ImageKey::new(key),
            payload: ImagePayload::Png {
                bytes: std::sync::Arc::clone(&PNG),
                width: 3840,
                height: 2160,
            },
            ..image(destination)
        }
    }

    /// A picture the host cannot be given is left out: the text and the other pictures of the
    /// frame, and of every frame after it, show. Every pane and the status bar are one frame's.
    #[test]
    fn a_picture_over_the_limit_never_holds_the_rest_of_the_frame_back() {
        for (mut presenter, start) in image_hosts() {
            let large = large_image("pane 1", Rect::new(0, 0, 8, 2));
            let small = image(Rect::new(10, 0, 4, 2));
            let both = [large.clone(), small.clone()];

            let first = frame(&mut presenter, Some((3, "beside")), Some(&both));
            assert!(first.contains("beside"), "{start:?}: {first:?}");
            assert_eq!(first.matches(start).count(), 1, "{start:?}: {first:?}");

            // It stays while programs and the status bar write.
            let after = frame(&mut presenter, Some((4, "written after")), None);
            assert!(after.contains("written after"), "{start:?}: {after:?}");
            let status = frame(&mut presenter, Some((5, "status bar")), Some(&both));
            assert!(status.contains("status bar"), "{start:?}: {status:?}");
            assert!(
                !status.contains("beside") && !status.contains(start),
                "only the change is written: {start:?}: {status:?}"
            );

            // Replaced by one the host can be given, it shows.
            let replaced = [image(large.destination), {
                let mut moved = small;
                moved.key = ImageKey::new("pane 2");
                moved
            }];
            let shown = frame(&mut presenter, Some((3, "now")), Some(&replaced));
            assert!(shown.contains("now"), "{start:?}: {shown:?}");
            assert!(shown.contains(start), "{start:?}: {shown:?}");

            // And once more over the limit, then deleted.
            let again = frame(&mut presenter, Some((3, "again")), Some(&both));
            assert!(again.contains("again"), "{start:?}: {again:?}");
            let deleted = frame(&mut presenter, Some((4, "deleted")), Some(&[]));
            assert!(deleted.contains("deleted"), "{start:?}: {deleted:?}");
        }
    }

    /// A full frame (the first one, or after a resize) shows its text beside such a picture too.
    #[test]
    fn a_full_frame_shows_its_text_beside_a_picture_over_the_limit() {
        for (mut presenter, start) in image_hosts() {
            for text in ["first", "second"] {
                presenter.forget();
                let large = large_image("large", Rect::new(0, 0, 8, 2));
                let full = frame(&mut presenter, Some((3, text)), Some(&[large]));
                assert!(full.contains(text), "{start:?}: {full:?}");
            }
        }
    }

    /// Unreadable data, or more pictures than a host is given at once: what is over is left out,
    /// what came before it shows, and so does the text.
    #[test]
    fn whatever_is_wrong_with_a_picture_the_text_shows() {
        for (mut presenter, start) in image_hosts() {
            let mut broken = image(Rect::new(0, 0, 4, 2));
            broken.key = ImageKey::new("a broken one");
            broken.payload = ImagePayload::Png {
                bytes: b"\x89PNG\r\n\x1a\nnothing".to_vec().into(),
                width: 8,
                height: 8,
            };
            let images = [broken, image(Rect::new(6, 0, 4, 2))];
            let shown = frame(&mut presenter, Some((3, "beside")), Some(&images));
            assert!(shown.contains("beside"), "{start:?}: {shown:?}");
            assert!(shown.contains(start), "{start:?}: {shown:?}");

            let many: Vec<_> = (0..1200_u16)
                .map(|index| {
                    let mut one = image(Rect::new(index % 20, index / 20 % 6, 1, 1));
                    one.key = ImageKey::new(format!("many {index:04}"));
                    let [low, high] = index.to_le_bytes();
                    one.payload = ImagePayload::Pixels {
                        bytes: vec![low, high, 0, 255].into(),
                        width: 1,
                        height: 1,
                        format: ImagePixelFormat::Rgba8,
                    };
                    one
                })
                .collect();
            let shown = frame(&mut presenter, Some((3, "among many")), Some(&many));
            assert!(shown.contains("among many"), "{start:?}");
            assert!(shown.matches(start).count() >= 100, "{start:?}");
            let after = frame(&mut presenter, Some((4, "after many")), None);
            assert!(after.contains("after many"), "{start:?}: {after:?}");
        }
    }

    /// Changing the image host is applied by one frame: a headless presenter, whose terminal
    /// writes nothing, presents unchanged frames as unchanged after it.
    #[test]
    fn a_headless_presenter_skips_unchanged_frames_after_setting_its_image_host() {
        let mut presenter = presenter(true);
        presenter.set_encoding(false);
        frame(&mut presenter, Some((0, "hello")), None);
        presenter.set_image_host(
            HostImageCapabilities {
                kitty_graphics: true,
                sixel: false,
                cell_pixel_width: 8,
                cell_pixel_height: 4,
                ..HostImageCapabilities::default()
            },
            bmux_image::ImageConfig::default(),
        );
        let spec = FrameSpec {
            full: false,
            size: (20, 6),
            margins: false,
            host: false,
        };
        let mut present = || {
            presenter
                .present(&spec, |_| Ok::<_, ()>(()))
                .unwrap()
                .presented
        };
        // The frame after the change applies it; the next one changes nothing.
        assert!(matches!(present(), Presented::Frame(_)));
        let unchanged = present();
        assert!(matches!(unchanged, Presented::Unchanged), "{unchanged:?}");
    }

    /// Kitty keeps placements apart from the cells: images are written when the scene changes,
    /// not when cells do, and an image the scene drops is deleted.
    #[test]
    fn kitty_images_are_written_when_the_scene_changes() {
        let mut presenter = presenter(true);
        let picture = [image(Rect::new(2, 1, 4, 2))];
        let first = frame(&mut presenter, Some((0, "hello")), Some(&picture));
        assert!(first.contains("a=t") && first.contains("a=p"), "{first:?}");
        let edit = frame(&mut presenter, Some((4, "world")), None);
        assert!(
            edit.contains("world") && !edit.contains("\u{1b}_G"),
            "{edit:?}"
        );
        let over = frame(&mut presenter, Some((1, "under")), Some(&picture));
        assert!(
            over.contains("under") && !over.contains("\u{1b}_G"),
            "{over:?}"
        );
        assert_eq!(frame(&mut presenter, None, Some(&picture)), "");
        let gone = frame(&mut presenter, None, Some(&[]));
        assert!(gone.contains("a=d"), "{gone:?}");
    }

    /// A raster image that moves is repaired by repainting the cells it covered, not by clearing
    /// the screen and repainting every cell: the frame writes the old footprint's cells and the
    /// image at its new place.
    #[test]
    fn a_moved_raster_image_repaints_only_its_old_footprint() {
        let mut presenter = presenter(false);
        let first = frame(
            &mut presenter,
            Some((5, "status line")),
            Some(&[image(Rect::new(2, 1, 4, 2))]),
        );
        assert!(first.contains("\u{1b}P"), "{first:?}");
        let moved = frame(&mut presenter, None, Some(&[image(Rect::new(10, 1, 4, 2))]));
        assert!(!moved.contains("\u{1b}[2J"), "no screen clear: {moved:?}");
        assert!(
            moved.contains("\u{1b}P"),
            "the image at its new place: {moved:?}"
        );
        assert!(
            !moved.contains("status line"),
            "cells outside the footprint are not rewritten: {moved:?}"
        );
    }

    /// Raster images are part of the cells they cover: one is written again when the frame's
    /// cells are written over it, and not when they are written elsewhere.
    #[test]
    fn raster_images_are_rewritten_when_cells_are_written_over_them() {
        let mut presenter = presenter(false);
        let picture = [image(Rect::new(2, 1, 4, 2))];
        let first = frame(&mut presenter, Some((0, "hello")), Some(&picture));
        assert!(
            first.contains("\u{1b}P"),
            "the picture is written as sixel: {first:?}"
        );
        let elsewhere = frame(&mut presenter, Some((4, "world")), None);
        assert!(
            elsewhere.contains("world") && !elsewhere.contains("\u{1b}P"),
            "{elsewhere:?}"
        );
        let over = frame(&mut presenter, Some((1, "under")), None);
        assert!(
            over.contains("under") && over.contains("\u{1b}P"),
            "{over:?}"
        );
    }

    fn named(key: &str, destination: Rect, value: u8) -> ImagePlacement {
        ImagePlacement {
            key: ImageKey::new(key),
            payload: ImagePayload::Pixels {
                bytes: vec![value; 8 * 8 * 4].into(),
                width: 8,
                height: 8,
                format: ImagePixelFormat::Rgba8,
            },
            ..image(destination)
        }
    }

    /// The cells (row, column) at which `output` writes sixel images, in its order.
    fn sixels(output: &str) -> Vec<(u16, u16)> {
        let mut written = output.split("\u{1b}P").collect::<Vec<_>>();
        written.pop();
        written
            .into_iter()
            .map(|before| {
                let (_, position) = before.rsplit_once("\u{1b}[").unwrap();
                let (row, column) = position.split_once('H').unwrap().0.split_once(';').unwrap();
                (row.parse().unwrap(), column.parse().unwrap())
            })
            .collect()
    }

    /// The Kitty layer of the image placed at each cell (row, column).
    fn layers(output: &str) -> std::collections::BTreeMap<(u16, u16), i32> {
        let placed = output.split("\u{1b}[").filter_map(|command| {
            let (cell, place) = command.split_once("H\u{1b}_Ga=p")?;
            let (row, column) = cell.split_once(';')?;
            let (_, z) = place.split_once(",z=")?;
            let end = z.find([',', '\u{1b}'])?;
            Some((
                (row.parse().unwrap(), column.parse().unwrap()),
                z[..end].parse().unwrap(),
            ))
        });
        placed.collect()
    }

    /// Images overlapping by a cell, each painted over the one before, whatever their keys.
    fn staircase() -> Vec<ImagePlacement> {
        [(9, 40), (10, 80), (2, 120), (11, 160)]
            .into_iter()
            .zip(0..)
            .map(|((id, value), step)| {
                named(
                    &format!("pane:{id}"),
                    Rect::new(step * 3, step, 4, 2),
                    value,
                )
            })
            .collect()
    }

    const STAIRS: [(u16, u16); 4] = [(1, 1), (2, 4), (3, 7), (4, 10)];

    #[test]
    fn raster_images_are_written_in_the_order_they_were_painted() {
        let mut presenter = presenter(false);
        let output = frame(&mut presenter, Some((5, "text")), Some(&staircase()));
        assert_eq!(sixels(&output), STAIRS);
    }

    /// Kitty stacks images of one layer by when they were first sent, so each gets its own.
    #[test]
    fn kitty_images_get_layers_in_the_order_they_were_painted() {
        let mut presenter = presenter(true);
        let mut images = staircase();
        let mut below = named("below", Rect::new(16, 0, 2, 2), 7);
        below.z = -3;
        images.push(below);
        let output = frame(&mut presenter, Some((5, "text")), Some(&images));
        let shown = layers(&output);
        assert_eq!(STAIRS.map(|cell| shown[&cell]), [0, 1, 2, 3], "{output:?}");
        assert_eq!(shown[&(1, 17)], -1, "still below the text");
        // Another order is only that: nothing is sent again.
        images.swap(0, 1);
        let output = frame(&mut presenter, None, Some(&images));
        let shown = layers(&output);
        assert_eq!(STAIRS.map(|cell| shown[&cell]), [1, 0, 2, 3], "{output:?}");
        assert!(!output.contains("a=t"), "{output:?}");
    }

    /// Ten still pictures and a video below them.
    fn video(step: u8, overlapping: u16) -> Vec<ImagePlacement> {
        let video = named("video", Rect::new(0, 0, 4, 2), 100 + step);
        let still = |index: u16| {
            let (x, y) = if index < overlapping {
                (3, 1)
            } else {
                (6 + index, 2)
            };
            named(&format!("still {index}"), Rect::new(x, y, 1, 2), 9)
        };
        std::iter::once(video).chain((0..10).map(still)).collect()
    }

    #[test]
    fn a_video_below_still_images_costs_its_own_pictures() {
        for overlapping in [0, 2] {
            let mut presenter = presenter(false);
            frame(
                &mut presenter,
                Some((5, "text")),
                Some(&video(0, overlapping)),
            );
            for step in 1..4 {
                let output = frame(&mut presenter, None, Some(&video(step, overlapping)));
                let expected: Vec<_> = std::iter::once((1, 1))
                    .chain((0..overlapping).map(|_| (2, 4)))
                    .collect();
                assert_eq!(sixels(&output), expected, "step {step}");
            }
            // Kitty keeps the pictures: placing them again takes few bytes.
            let mut presenter = self::presenter(true);
            frame(
                &mut presenter,
                Some((5, "text")),
                Some(&video(0, overlapping)),
            );
            let output = frame(&mut presenter, None, Some(&video(1, overlapping)));
            assert_eq!(output.matches("a=t").count(), 1, "{output:?}");
            assert!(output.len() < 2500, "{} bytes", output.len());
        }
    }

    /// Writing cells over the corner of an image writes it again, and those over it, but not the
    /// one below, which the cells did not touch.
    #[test]
    fn a_raster_image_written_again_stays_below_those_over_it() {
        let mut presenter = presenter(false);
        let mut images = staircase();
        images.push(named("apart", Rect::new(16, 0, 2, 2), 7));
        frame(&mut presenter, Some((5, "text")), Some(&images));
        let output = frame(&mut presenter, Some((2, "   xy")), None);
        assert_eq!(sixels(&output), &STAIRS[1..], "{output:?}");
        // One removed uncovers what it lay over.
        images.remove(3);
        let output = frame(&mut presenter, None, Some(&images));
        assert_eq!(sixels(&output), &STAIRS[2..3], "{output:?}");
    }

    /// A picture that is left out counts for nothing: the others keep their order, and those over
    /// it are not written again because of it.
    #[test]
    fn a_left_out_picture_does_not_disturb_the_others() {
        let mut images = staircase();
        images.insert(1, large_image("large", Rect::new(0, 0, 20, 5)));
        let mut raster = presenter(false);
        let output = frame(&mut raster, Some((5, "text")), Some(&images));
        assert_eq!(sixels(&output), STAIRS, "{output:?}");
        // Cells written over the last image, and in the large one's place.
        let output = frame(&mut raster, Some((4, "          xy")), None);
        assert_eq!(sixels(&output), &STAIRS[3..], "{output:?}");
        let mut kitty = presenter(true);
        let output = frame(&mut kitty, Some((5, "text")), Some(&images));
        let shown = layers(&output);
        assert!(
            STAIRS.is_sorted_by(|low, high| shown[low] < shown[high]),
            "{output:?}"
        );
    }
}
