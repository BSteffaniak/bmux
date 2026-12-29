//! The full bmux attach client, drawn natively into a surface the app owns.
//!
//! The same reducer, plugin UI and retained presentation as bterm, over a paired
//! host's connection, rendered by bterm's wgpu renderer.
//!
//! The app hands over a surface when it has one ([`NativeTerminalView::attach_surface`])
//! and takes it back before the platform destroys it
//! ([`NativeTerminalView::detach_surface`]). The attachment starts with the first
//! surface, sized from it, and outlives later surface losses: frames that arrive
//! without a surface are kept, and the newest is drawn when a surface returns.
//!
//! An attachment that ended keeps no memory of its own. How much of it goes back to the
//! system is up to the app's allocator: glibc keeps freed memory in an arena per thread, so
//! a program on glibc that attaches again and again (Android has its own allocator) should
//! limit them (`MALLOC_ARENA_MAX=2`).

use std::{
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    thread::JoinHandle,
};

use bmux_cli::attach::{
    ActionDispatchPort, EmbedderFrontend, EventBus, NativeAttachEvent, NativeAttachHandle,
    NativeAttachHost, NativeClipboardRequest, NativePanePointer,
};
use bmux_config::{BmuxConfig, ConfigPaths, MouseSelectionReleaseBehavior};
use bmux_frontend_runtime::{
    input::{
        ImeEvent, InputEvent, KeyEvent, KeyPhase, LogicalKey, Modifiers, NamedKey, PhysicalKey,
        PointerButton,
    },
    presentation::PreparedDelivery,
};
use bterm_native_renderer::{NativeRenderer, PhysicalSize, RendererOptions, SurfaceTarget};

use bmux_tabs_plugin_api::{
    personal_view::PersonalViewProjection, tabs_local_view::TabSelection, tabs_state::TabEntry,
};
use switchy_uuid::Uuid;

use crate::{MobileCoreError, PairedHostStore, Result, paired_host::runtime};

/// A drawable surface handed over by the app, with its size in physical pixels.
pub struct NativeSurface {
    pub target: SurfaceTarget,
    pub width: u32,
    pub height: u32,
    /// Physical pixels per logical pixel (Android's display density).
    pub scale: f32,
}

/// A tab on the host (see [`NativeTerminalView::list_tabs`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NativeTab {
    pub id: String,
    /// Its personal label in this attachment's view when it has one.
    pub name: String,
    pub active: bool,
    pub workspace: String,
    /// Whether it is in this attachment's own view (its tab bar), rather than
    /// only running on the host.
    pub in_view: bool,
    /// The action ([`NativeTerminalView::run_action`]) that shows it here,
    /// switching workspace when it lives in another one.
    pub action: String,
}

/// Where the attachment is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NativeViewStatus {
    /// Waiting for the first surface, which sizes the attachment.
    AwaitingSurface,
    Connecting,
    Attached,
    /// The attachment ended normally (detached, or the session closed).
    Ended,
    Failed(String),
}

/// Keys the app sends by name (an extra-keys row, a hardware keyboard).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NativeKey {
    Enter,
    Tab,
    Backspace,
    Delete,
    Escape,
    Up,
    Down,
    Left,
    Right,
    Home,
    End,
    PageUp,
    PageDown,
    Insert,
    Function(u8),
}

/// The platform's clipboard. Called on the attachment's thread; each call
/// returns once the platform finished (or refused) it.
pub trait NativeClipboard: Send + Sync {
    /// # Errors
    /// The platform refused the write.
    fn write_text(&self, text: String) -> std::result::Result<(), String>;
    /// The clipboard's text, if it holds any.
    ///
    /// # Errors
    /// The platform refused the read.
    fn read_text(&self) -> std::result::Result<Option<String>, String>;
}

/// What a touch (or mouse) did at a point.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum NativePointerAction {
    /// A finger or button went down.
    Press,
    /// It lifted.
    Release,
    /// It moved while down.
    Drag,
    /// Scroll by physical pixels (a finger drag or wheel); positive `y` scrolls
    /// toward earlier content, as a finger moving down does, and positive `x`
    /// toward what is further left, as a finger moving right does.
    Scroll { x: f64, y: f64 },
}

/// One attachment to a paired host, drawn into the app's surface.
pub struct NativeTerminalView {
    hosts: Arc<PairedHostStore>,
    alias: String,
    session: Option<String>,
    paths: ConfigPaths,
    /// Logical points; the renderer scales by display density.
    font_size: Mutex<f32>,
    shared: Arc<Shared>,
    handle: Mutex<Option<NativeAttachHandle>>,
    worker: Mutex<Option<JoinHandle<()>>>,
    /// Whether this view sizes the session it shows. A phone watches at the size
    /// another client gave the session (a desktop in use keeps its layout) until
    /// someone types on it; from then on its size counts, as a desktop's does.
    engaged: Arc<AtomicBool>,
    /// This device's name in other clients' "sized by" hints.
    label: Mutex<Option<String>>,
    clipboard: Mutex<Option<Arc<dyn NativeClipboard>>>,
    /// The app's own frontend in the attachment: actions it dispatches act on
    /// this view (switch tab, split, zoom), as a plugin frontend's would.
    actions: Arc<Mutex<Option<ActionDispatchPort>>>,
    /// This client's own tab view, as the attachment's tab bar shows it.
    view: Arc<Mutex<Option<ViewFeed>>>,
}

/// This attachment's tab view, and its local tab selection (newer than the view's
/// `active` flags), as its tab bar follows them.
struct ViewFeed {
    view: switchy_async::sync::watch::Receiver<Arc<PersonalViewProjection>>,
    selection: Option<switchy_async::sync::watch::Receiver<Arc<TabSelection>>>,
}

struct Shared {
    output: Mutex<Output>,
    status: Mutex<NativeViewStatus>,
}

#[derive(Default)]
struct Output {
    renderer: Option<NativeRenderer>,
    /// The newest frame, drawn again whenever a surface (re)appears.
    latest: Option<PreparedDelivery>,
    columns: u16,
    rows: u16,
    /// Bumped on every resize and suspension; the attach runtime rejects input
    /// and frames from older generations.
    generation: u64,
    frames_drawn: u64,
    frames_received: u64,
    /// Scroll left over below one cell, carried into the next scroll.
    scroll_remainder: [f64; 2],
    /// The surface's size in physical pixels.
    size: PhysicalSize,
}

/// What the app shows about the view.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NativeViewSnapshot {
    pub status: NativeViewStatus,
    pub columns: u16,
    pub rows: u16,
    pub frames_drawn: u64,
    /// Frames the attach client produced, drawn or not.
    pub frames_received: u64,
    /// Whether this view's size counts for the session yet (someone typed on it);
    /// until then it watches at the size another client gave the session.
    pub engaged: bool,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn backend(error: impl std::fmt::Display) -> MobileCoreError {
    MobileCoreError::TerminalBackendFailure(error.to_string())
}

impl NativeTerminalView {
    /// A view of saved host `alias` (and `session` on it, or the host's default).
    /// `storage_root` is the app-private directory; the attach client keeps its
    /// configuration, state and runtime files beneath it.
    #[must_use]
    pub fn new(
        hosts: Arc<PairedHostStore>,
        alias: String,
        session: Option<String>,
        storage_root: &Path,
        font_size: f32,
    ) -> Self {
        let root: PathBuf = storage_root.join("attach");
        let paths = ConfigPaths::new(
            root.join("config"),
            root.join("runtime"),
            root.join("data"),
            root.join("state"),
        );
        Self {
            hosts,
            alias,
            session,
            paths,
            font_size: Mutex::new(font_size.clamp(MIN_FONT_SIZE, MAX_FONT_SIZE)),
            shared: Arc::new(Shared {
                output: Mutex::new(Output::default()),
                status: Mutex::new(NativeViewStatus::AwaitingSurface),
            }),
            handle: Mutex::new(None),
            worker: Mutex::new(None),
            engaged: Arc::new(AtomicBool::new(false)),
            label: Mutex::new(None),
            clipboard: Mutex::new(None),
            actions: Arc::new(Mutex::new(None)),
            view: Arc::new(Mutex::new(None)),
        }
    }

    /// Draw into `surface` from now on. The first surface starts the attachment;
    /// a later one (after [`Self::detach_surface`]) resumes drawing at its size.
    ///
    /// # Errors
    /// Returns renderer creation failures (no usable GPU adapter, bad surface).
    pub fn attach_surface(&self, surface: NativeSurface) -> Result<()> {
        let size = PhysicalSize {
            width: surface.width,
            height: surface.height,
        };
        let renderer = switchy_async::owned::block_on(NativeRenderer::new(
            surface.target,
            RendererOptions {
                size,
                scale_factor: surface.scale,
                font_size: *lock(&self.font_size),
                ..RendererOptions::default()
            },
        ))
        .map_err(backend)?;
        let (columns, rows) = grid_for(size, renderer.cell_size())?;
        let (generation, first) = {
            let mut output = lock(&self.shared.output);
            output.renderer = Some(renderer);
            output.size = size;
            output.columns = columns;
            output.rows = rows;
            output.generation += 1;
            let first = output.generation == 1;
            // A frame kept while there was no surface is better than a blank one.
            if let Some(latest) = output.latest.clone() {
                draw(&mut output, &latest).map_err(backend)?;
            }
            (output.generation, first)
        };
        if first {
            self.start(columns, rows, generation)
        } else {
            self.send(NativeAttachEvent::Resize {
                columns,
                rows,
                viewport_generation: generation,
            })
        }
    }

    /// Copy and paste through `clipboard` (bmux copies a selection when a drag
    /// that made it lifts). Takes effect when the attachment starts.
    pub fn set_clipboard(&self, clipboard: Arc<dyn NativeClipboard>) {
        *lock(&self.clipboard) = Some(clipboard);
    }

    /// Paste the clipboard into the session, as a terminal paste.
    ///
    /// # Errors
    /// Returns an error when the attachment is not running.
    pub fn paste(&self) -> Result<()> {
        self.engage()?;
        self.send(NativeAttachEvent::PasteFromClipboard)
    }

    /// Run a bmux action in this view, as a keybinding would
    /// (`plugin:bmux.tabs:switch-tab ID`, `plugin:bmux.tabs:new-tab`, ...).
    ///
    /// # Errors
    /// Returns an error when the attachment is not running or refuses it.
    pub fn run_action(&self, action: &str) -> Result<()> {
        let port = lock(&self.actions)
            .clone()
            .ok_or_else(|| backend("the attachment is not running"))?;
        port.dispatch(action).map_err(backend)
    }

    /// Every tab on the host, workspace by workspace in the host's order, the one
    /// this attachment shows marked active. Within a workspace this attachment's
    /// view has arranged, its members come first, in its order and under their
    /// personal labels, then the workspace's other tabs.
    ///
    /// # Errors
    /// Returns an error when the host is unreachable or the catalog fails.
    pub fn list_tabs(&self) -> Result<Vec<NativeTab>> {
        let catalog = runtime().block_on(async {
            let (mut client, _host_use) = self.hosts.open_client(&self.alias).await?;
            bmux_tabs_plugin_api::tabs_catalog_v1::client::list_tabs(&mut client)
                .await
                .map_err(backend)?
                .map_err(backend)
        })?;
        let (view, selected) = lock(&self.view).as_ref().map_or((None, None), |feed| {
            (
                Some(Arc::clone(&feed.view.borrow())),
                feed.selection
                    .as_ref()
                    .and_then(|selection| selection.borrow().context_id),
            )
        });
        Ok(view_tabs(catalog, view.as_deref(), selected))
    }

    /// Call this device `label` in other clients' "sized by" hints (the name it
    /// paired under). Takes effect when the attachment starts.
    pub fn set_label(&self, label: &str) {
        *lock(&self.label) = Some(label.to_string());
    }

    /// Start the attachment at `columns` x `rows` before there is a surface (tests,
    /// attaching in the background). Frames are kept, not drawn, until
    /// [`Self::attach_surface`] hands one over, which then resizes to fit it.
    ///
    /// # Errors
    /// Returns an error when the attachment already started or cannot start.
    pub fn start_headless(&self, columns: u16, rows: u16) -> Result<()> {
        if columns == 0 || rows == 0 {
            return Err(MobileCoreError::InvalidTerminalSize {
                rows,
                cols: columns,
            });
        }
        let generation = {
            let mut output = lock(&self.shared.output);
            if output.generation != 0 {
                return Err(backend("the attachment already started"));
            }
            output.columns = columns;
            output.rows = rows;
            output.generation = 1;
            output.generation
        };
        self.start(columns, rows, generation)
    }

    /// A touch or mouse event at physical pixel `(x, y)` of the surface. Mapped to
    /// a cell of the newest drawn frame, as bterm maps its pointer; dropped when no
    /// current frame is on the surface (nothing to aim at).
    ///
    /// # Errors
    /// Returns an error when the attachment is not running.
    pub fn pointer(&self, x: f64, y: f64, action: NativePointerAction) -> Result<()> {
        let event = {
            let mut output = lock(&self.shared.output);
            let Some(cell) = output.renderer.as_ref().map(NativeRenderer::cell_size) else {
                return Ok(());
            };
            let Some(identity) = output
                .latest
                .as_ref()
                .map(|latest| latest.identity)
                .filter(|identity| identity.viewport_generation == output.generation)
            else {
                return Ok(());
            };
            let Some(point) = cell_point(x, y, cell, output.columns, output.rows) else {
                return Ok(());
            };
            let modifiers = Modifiers::default();
            let event = match action {
                NativePointerAction::Press | NativePointerAction::Release => {
                    NativePanePointer::Mouse {
                        button: PointerButton::Left,
                        phase: if action == NativePointerAction::Press {
                            KeyPhase::Press
                        } else {
                            KeyPhase::Release
                        },
                        modifiers,
                    }
                }
                NativePointerAction::Drag => NativePanePointer::Motion {
                    drag: Some(PointerButton::Left),
                    modifiers,
                },
                NativePointerAction::Scroll { x, y } => {
                    let (delta_x, delta_y) = accumulate_scroll(
                        &mut output.scroll_remainder,
                        x / f64::from(cell[0]),
                        y / f64::from(cell[1]),
                    );
                    if delta_x == 0 && delta_y == 0 {
                        return Ok(());
                    }
                    NativePanePointer::Scroll {
                        delta_x,
                        delta_y,
                        modifiers,
                    }
                }
            };
            drop(output);
            NativeAttachEvent::PointerAt {
                identity,
                point,
                event,
            }
        };
        self.send(event)
    }

    /// The newest frame's rows as text (cells' symbols), top to bottom.
    #[must_use]
    pub fn screen_text(&self) -> Vec<String> {
        let latest = lock(&self.shared.output)
            .latest
            .as_ref()
            .map(|latest| Arc::clone(&latest.prepared));
        let Some(prepared) = latest else {
            return Vec::new();
        };
        let buffer = prepared.buffer();
        let area = buffer.area();
        (area.y..area.y.saturating_add(area.height))
            .filter_map(|row| buffer.row_symbols(row))
            .collect()
    }

    /// The target of the hyperlink (OSC 8) drawn at physical pixel `(x, y)` of the
    /// newest frame, when it is one a browser or mail app opens (http, https,
    /// mailto): a program in a pane cannot make a tap launch anything else.
    #[must_use]
    pub fn link_at(&self, x: f64, y: f64) -> Option<String> {
        let [column, row] = {
            let output = lock(&self.shared.output);
            let cell = output.renderer.as_ref().map(NativeRenderer::cell_size)?;
            cell_point(x, y, cell, output.columns, output.rows)?
        };
        // Inside the grid, so both fit a cell coordinate.
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        self.link_at_cell(column.floor() as u16, row.floor() as u16)
    }

    /// As [`Self::link_at`], for the cell at `column`, `row` (from 0).
    #[must_use]
    pub fn link_at_cell(&self, column: u16, row: u16) -> Option<String> {
        let output = lock(&self.shared.output);
        let prepared = output
            .latest
            .as_ref()
            .filter(|latest| latest.identity.viewport_generation == output.generation)
            .map(|latest| Arc::clone(&latest.prepared));
        drop(output);
        let prepared = prepared?;
        let uri = &prepared
            .link_at(bmux_tui::geometry::Point::new(column, row))?
            .uri;
        openable_link(uri).then(|| uri.clone())
    }

    /// The surface changed size (rotation, keyboard, split screen).
    ///
    /// # Errors
    /// Returns an error when there is no surface or the attachment is gone.
    pub fn resize_surface(&self, width: u32, height: u32) -> Result<()> {
        let size = PhysicalSize { width, height };
        let (columns, rows, generation) = {
            let mut output = lock(&self.shared.output);
            let renderer = output
                .renderer
                .as_mut()
                .ok_or_else(|| backend("no surface to resize"))?;
            renderer.resize(size);
            let (columns, rows) = grid_for(size, renderer.cell_size())?;
            output.size = size;
            output.columns = columns;
            output.rows = rows;
            output.generation += 1;
            (columns, rows, output.generation)
        };
        self.send(NativeAttachEvent::Resize {
            columns,
            rows,
            viewport_generation: generation,
        })
    }

    /// Draw text at `font_size` logical points (clamped to a readable range): a
    /// pinch zoom. The newest frame is redrawn at once; the session follows with a
    /// grid of the cells that now fit. Returns the size in effect.
    ///
    /// # Errors
    /// Returns renderer failures (the font cannot be drawn at that size).
    pub fn set_font_size(&self, font_size: f32) -> Result<f32> {
        let font_size = if font_size.is_finite() {
            font_size.clamp(MIN_FONT_SIZE, MAX_FONT_SIZE)
        } else {
            *lock(&self.font_size)
        };
        *lock(&self.font_size) = font_size;
        let resized = {
            let mut output = lock(&self.shared.output);
            let size = output.size;
            let Some(renderer) = output.renderer.as_mut() else {
                return Ok(font_size);
            };
            let mut typography = renderer.typography().clone();
            if (typography.font_size - font_size).abs() < f32::EPSILON {
                return Ok(font_size);
            }
            typography.font_size = font_size;
            renderer.set_typography(typography).map_err(backend)?;
            let (columns, rows) = grid_for(size, renderer.cell_size())?;
            if let Some(latest) = output.latest.clone() {
                draw(&mut output, &latest).map_err(backend)?;
            }
            let changed = (columns, rows) != (output.columns, output.rows);
            output.columns = columns;
            output.rows = rows;
            if changed {
                output.generation += 1;
            }
            changed.then_some((columns, rows, output.generation))
        };
        if let Some((columns, rows, generation)) = resized {
            self.send(NativeAttachEvent::Resize {
                columns,
                rows,
                viewport_generation: generation,
            })?;
        }
        Ok(font_size)
    }

    /// Stop drawing; the platform is about to destroy the surface. Returns only
    /// after the renderer has let go of it.
    pub fn detach_surface(&self) {
        let generation = {
            let mut output = lock(&self.shared.output);
            output.renderer = None;
            output.generation += 1;
            output.generation
        };
        let _ = self.send(NativeAttachEvent::Suspend {
            viewport_generation: generation,
        });
    }

    /// Committed text: typed characters, a paste, or the keyboard's commit.
    ///
    /// # Errors
    /// Returns an error when the attachment is not running.
    pub fn send_text(&self, text: &str) -> Result<()> {
        if text.is_empty() {
            return Ok(());
        }
        self.engage()?;
        self.send(NativeAttachEvent::Input(InputEvent::Ime(ImeEvent::Commit(
            text.to_string(),
        ))))
    }

    /// A named key press, with modifiers.
    ///
    /// # Errors
    /// Returns an error when the attachment is not running.
    pub fn send_key(&self, key: NativeKey, modifiers: Modifiers) -> Result<()> {
        self.engage()?;
        let named = match key {
            NativeKey::Enter => NamedKey::Enter,
            NativeKey::Tab => NamedKey::Tab,
            NativeKey::Backspace => NamedKey::Backspace,
            NativeKey::Delete => NamedKey::Delete,
            NativeKey::Escape => NamedKey::Escape,
            NativeKey::Up => NamedKey::Up,
            NativeKey::Down => NamedKey::Down,
            NativeKey::Left => NamedKey::Left,
            NativeKey::Right => NamedKey::Right,
            NativeKey::Home => NamedKey::Home,
            NativeKey::End => NamedKey::End,
            NativeKey::PageUp => NamedKey::PageUp,
            NativeKey::PageDown => NamedKey::PageDown,
            NativeKey::Insert => NamedKey::Insert,
            NativeKey::Function(number) => NamedKey::Function(number),
        };
        for phase in [KeyPhase::Press, KeyPhase::Release] {
            self.send(NativeAttachEvent::Input(InputEvent::Key(KeyEvent {
                physical: PhysicalKey::Unidentified,
                location: bmux_frontend_runtime::input::KeyLocation::Standard,
                unmodified: None,
                logical: LogicalKey::Named(named),
                phase,
                modifiers,
                text: None,
            })))?;
        }
        Ok(())
    }

    /// A character key with modifiers held (Ctrl+C, Alt+F).
    ///
    /// # Errors
    /// Returns an error when the attachment is not running.
    pub fn send_character(&self, character: &str, modifiers: Modifiers) -> Result<()> {
        self.engage()?;
        for phase in [KeyPhase::Press, KeyPhase::Release] {
            self.send(NativeAttachEvent::Input(InputEvent::Key(KeyEvent {
                physical: PhysicalKey::Unidentified,
                location: bmux_frontend_runtime::input::KeyLocation::Standard,
                unmodified: None,
                logical: LogicalKey::Character(character.to_string()),
                phase,
                modifiers,
                text: (phase == KeyPhase::Press && !modifiers.control && !modifiers.alt)
                    .then(|| character.to_string()),
            })))?;
        }
        Ok(())
    }

    /// Where the view is, for the app to show.
    #[must_use]
    pub fn snapshot(&self) -> NativeViewSnapshot {
        let output = lock(&self.shared.output);
        NativeViewSnapshot {
            status: lock(&self.shared.status).clone(),
            columns: output.columns,
            rows: output.rows,
            frames_drawn: output.frames_drawn,
            frames_received: output.frames_received,
            engaged: self.engaged(),
        }
    }

    /// Detach and wait for the attachment to end.
    pub fn close(&self) {
        let _ = self.send(NativeAttachEvent::Close);
        lock(&self.handle).take();
        let worker = lock(&self.worker).take();
        if let Some(worker) = worker {
            let _ = worker.join();
        }
        lock(&self.shared.output).renderer = None;
    }

    /// Whether this view's size counts for the session yet (someone typed on it).
    #[must_use]
    pub fn engaged(&self) -> bool {
        self.engaged.load(Ordering::Acquire)
    }

    /// The first keystroke makes this view's size count: report it (a resize at the
    /// current size, which the attach client sends as this view's first report) just
    /// before the keystroke, so the session takes this size as it would on attach.
    fn engage(&self) -> Result<()> {
        if self.engaged.swap(true, Ordering::AcqRel) {
            return Ok(());
        }
        let (columns, rows, generation) = {
            let mut output = lock(&self.shared.output);
            output.generation += 1;
            (output.columns, output.rows, output.generation)
        };
        self.send(NativeAttachEvent::Resize {
            columns,
            rows,
            viewport_generation: generation,
        })
    }

    fn send(&self, event: NativeAttachEvent) -> Result<()> {
        lock(&self.handle)
            .as_ref()
            .ok_or_else(|| backend("the attachment is not running"))?
            .try_send(event)
            .map_err(backend)
    }

    fn start(&self, columns: u16, rows: u16, generation: u64) -> Result<()> {
        let shared = Arc::clone(&self.shared);
        let (handle, mut host) =
            NativeAttachHost::channel(columns, rows, generation, move |delivery| {
                let mut output = lock(&shared.output);
                // Without a surface the frame waits for the next one.
                output.latest = Some(delivery.clone());
                output.frames_received += 1;
                // Drawn while holding the output: the renderer is in it.
                let drawn = if output.renderer.is_some() {
                    draw(&mut output, &delivery)
                } else {
                    Ok(())
                };
                drop(output);
                drawn.map_err(|error| bmux_error::err!("{error}"))
            })
            .map_err(backend)?;
        host.set_config_paths(self.paths.clone());
        let engaged = Arc::clone(&self.engaged);
        host.set_viewport_guard(move || engaged.load(Ordering::Acquire));
        let label = lock(&self.label).clone();
        if let Some(label) = label {
            host.set_client_label(label);
        }
        // A lost connection reopens the paired host, as the first open did.
        let reconnect_hosts = Arc::clone(&self.hosts);
        let reconnect_alias = self.alias.clone();
        host.set_reconnect(move || {
            let (hosts, alias) = (Arc::clone(&reconnect_hosts), reconnect_alias.clone());
            async move {
                // The attachment's own use covers the new connection.
                hosts
                    .open_client(&alias)
                    .await
                    .map(|(client, _host_use)| client)
                    .map_err(|error| bmux_error::err!("{error}"))
            }
        });
        let clipboard = lock(&self.clipboard).clone();
        if let Some(clipboard) = clipboard {
            host.set_clipboard(move |request| match request {
                NativeClipboardRequest::WriteText(text) => clipboard
                    .write_text(text)
                    .map(|()| None)
                    .map_err(|error| bmux_error::err!("{error}")),
                NativeClipboardRequest::ReadText => clipboard
                    .read_text()
                    .map_err(|error| bmux_error::err!("{error}")),
                // A phone has no primary selection.
                NativeClipboardRequest::WritePrimary(_) | NativeClipboardRequest::ReadPrimary => {
                    Err(bmux_error::err!("no primary selection"))
                }
            });
        }
        *lock(&self.handle) = Some(handle);
        *lock(&self.shared.status) = NativeViewStatus::Connecting;

        let shared = Arc::clone(&self.shared);
        let hosts = Arc::clone(&self.hosts);
        let alias = self.alias.clone();
        let target = self.session.clone().unwrap_or_default();
        let paths = self.paths.clone();
        let actions = Arc::clone(&self.actions);
        let view = Arc::clone(&self.view);
        host.set_presentation_events_tap(move |events| {
            *lock(&view) = follow_view(&events);
        });
        let worker = std::thread::Builder::new()
            .name("bmux-native-attach".into())
            .spawn(move || {
                let outcome = attach(&hosts, &alias, &target, &paths, host, &shared, &actions);
                *lock(&shared.status) = match outcome {
                    Ok(()) => NativeViewStatus::Ended,
                    Err(error) => NativeViewStatus::Failed(error),
                };
            })
            .map_err(backend)?;
        *lock(&self.worker) = Some(worker);
        Ok(())
    }
}

impl Drop for NativeTerminalView {
    fn drop(&mut self) {
        self.close();
    }
}

/// Run one attachment to the end on the calling thread: the attach client's
/// plugin state is thread-local, so it is initialized where it is polled.
fn attach(
    hosts: &PairedHostStore,
    alias: &str,
    target: &str,
    paths: &ConfigPaths,
    mut host: NativeAttachHost,
    shared: &Shared,
    actions: &Mutex<Option<ActionDispatchPort>>,
) -> std::result::Result<(), String> {
    for dir in [
        &paths.config_dir,
        &paths.runtime_dir,
        &paths.data_dir,
        &paths.state_dir,
    ] {
        std::fs::create_dir_all(dir).map_err(|error| format!("{}: {error}", dir.display()))?;
    }
    let mut config = BmuxConfig::default();
    // A touch selection is copied when the finger lifts: a phone has no copy key.
    config.behavior.mouse.selection_release = MouseSelectionReleaseBehavior::Copy;
    bmux_cli::attach::initialize_native_runtime_state(
        &config,
        paths,
        crate::paired_host::runtime_owner(),
    )
    .map_err(|error| format!("{error:#}"))?;
    let ((_prompts, action_port), frontend) =
        EmbedderFrontend::new().map_err(|error| format!("{error:#}"))?;
    let retirement = frontend.retirement();
    host.set_embedder_frontend(frontend);
    *lock(actions) = Some(action_port);
    let outcome = runtime().block_on(async {
        let (client, _host_use) = hosts
            .open_client(alias)
            .await
            .map_err(|error| error.to_string())?;
        *lock(&shared.status) = NativeViewStatus::Attached;
        // The use lasts the attachment, reconnects included.
        bmux_cli::attach::run_native_with_client(client, target, config, host)
            .await
            .map(|_| ())
            .map_err(|error| format!("{error:#}"))
    });
    lock(actions).take();
    // The attachment ended: its frontend's scope tree goes with it.
    if let Err(error) = runtime().block_on(retirement.retire()) {
        switchy_log::debug!(%error, "mobile.native_view.frontend_retire_failed");
    }
    outcome
}

/// This attachment's tab view, from the state its tab bar follows.
fn follow_view(events: &EventBus) -> Option<ViewFeed> {
    let kind = &bmux_tabs_plugin_api::personal_view::STATE_KIND;
    let selection = events
        .subscribe_state::<TabSelection>(&bmux_tabs_plugin_api::tabs_local_view::STATE_KIND)
        .ok()
        .map(|(_, feed)| feed);
    if let Ok((_, view)) = events.subscribe_state::<PersonalViewProjection>(kind) {
        return Some(ViewFeed { view, selection });
    }
    events.register_state_channel(
        kind.clone(),
        PersonalViewProjection {
            view_id: Uuid::nil(),
            name: String::new(),
            is_default: true,
            view_revision: 0,
            binding_revision: 0,
            active_workspace_id: Uuid::nil(),
            workspaces: Vec::new(),
            last_removed: None,
            following: None,
        },
    );
    events
        .subscribe_state::<PersonalViewProjection>(kind)
        .ok()
        .map(|(_, view)| ViewFeed { view, selection })
}

/// Every catalog tab, grouped by workspace in catalog order: the members `view`
/// arranged for a workspace first (in its order, named by it), then that
/// workspace's other tabs. The attachment's `selected` tab (else the view's) is
/// active. Without a view, the catalog as it is, switched to by plain tab switches.
fn view_tabs(
    catalog: Vec<TabEntry>,
    view: Option<&PersonalViewProjection>,
    selected: Option<Uuid>,
) -> Vec<NativeTab> {
    const SWITCH: &str = "plugin:bmux.tabs:switch-tab";
    // Adds the tab to the view when absent, then selects it, switching workspace.
    const OPEN: &str = "plugin:bmux.tabs:open-tab";
    let Some(view) = view.filter(|view| !view.view_id.is_nil()) else {
        return catalog
            .into_iter()
            .map(|tab| NativeTab {
                action: format!("{SWITCH} {}", tab.id),
                id: tab.id,
                name: tab.name,
                active: tab.active,
                workspace: tab.workspace,
                in_view: false,
            })
            .collect();
    };
    let is_active = |id: Uuid, flagged: bool| selected.map_or(flagged, |selected| selected == id);
    let mut groups: Vec<(Uuid, String, Vec<TabEntry>)> = Vec::new();
    for tab in catalog {
        match groups.iter_mut().find(|group| group.0 == tab.workspace_id) {
            Some(group) => group.2.push(tab),
            None => groups.push((tab.workspace_id, tab.workspace.clone(), vec![tab])),
        }
    }
    let mut tabs = Vec::new();
    for (workspace_id, workspace, mut rest) in groups {
        let members = view
            .workspaces
            .iter()
            .find(|arranged| arranged.workspace_id == workspace_id)
            .map_or(&[][..], |arranged| arranged.members.as_slice());
        for member in members {
            let id = member.context_id.to_string();
            let Some(index) = rest.iter().position(|tab| tab.id == id) else {
                continue;
            };
            rest.remove(index);
            tabs.push(NativeTab {
                action: format!("{OPEN} {id}"),
                id,
                name: member.name.clone(),
                active: is_active(member.context_id, member.active),
                workspace: workspace.clone(),
                in_view: true,
            });
        }
        for tab in rest {
            let active = Uuid::parse_str(&tab.id).is_ok_and(|id| is_active(id, false));
            tabs.push(NativeTab {
                action: format!("{OPEN} {}", tab.id),
                id: tab.id,
                name: tab.name,
                active,
                workspace: workspace.clone(),
                in_view: false,
            });
        }
    }
    tabs
}

fn draw(
    output: &mut Output,
    delivery: &PreparedDelivery,
) -> std::result::Result<(), bterm_native_renderer::RenderError> {
    if let Some(renderer) = output.renderer.as_mut() {
        renderer.present_shared(Arc::clone(&delivery.prepared))?;
        output.frames_drawn += 1;
    }
    Ok(())
}

/// Whether a tap may open `uri`: only what a browser or mail app handles.
fn openable_link(uri: &str) -> bool {
    let scheme = uri.split_once(':').map_or("", |(scheme, _)| scheme);
    ["http", "https", "mailto"]
        .iter()
        .any(|allowed| scheme.eq_ignore_ascii_case(allowed))
}

/// Smallest and largest text sizes a pinch reaches, in logical points.
const MIN_FONT_SIZE: f32 = 6.0;
const MAX_FONT_SIZE: f32 = 40.0;

/// Fractional cell coordinates of physical pixel `(x, y)`, inside the grid.
fn cell_point(x: f64, y: f64, cell: [f32; 2], columns: u16, rows: u16) -> Option<[f64; 2]> {
    if !x.is_finite()
        || !y.is_finite()
        || x < 0.0
        || y < 0.0
        || !cell.iter().all(|size| size.is_finite() && *size > 0.0)
    {
        return None;
    }
    let point = [x / f64::from(cell[0]), y / f64::from(cell[1])];
    (point[0] < f64::from(columns) && point[1] < f64::from(rows)).then_some(point)
}

/// Whole cells to scroll for `x`, `y` more cells, keeping the fraction for later.
fn accumulate_scroll(remainder: &mut [f64; 2], x: f64, y: f64) -> (i16, i16) {
    let mut steps = [0_i16; 2];
    for (axis, delta) in [x, y].into_iter().enumerate() {
        if !delta.is_finite() {
            continue;
        }
        let total = remainder[axis] + delta;
        let whole = total
            .trunc()
            .clamp(f64::from(i16::MIN), f64::from(i16::MAX));
        // Clamped to i16's range just above.
        #[allow(clippy::cast_possible_truncation)]
        {
            steps[axis] = whole as i16;
        }
        remainder[axis] = (total - whole).clamp(-1.0, 1.0);
    }
    steps.into()
}

/// Whole cells that fit `size`, at least one each way.
fn grid_for(size: PhysicalSize, cell: [f32; 2]) -> Result<(u16, u16)> {
    let cells = |pixels: u32, cell: f32| -> Result<u16> {
        if !cell.is_finite() || cell <= 0.0 {
            return Err(backend("invalid font cell metrics"));
        }
        let count = (f64::from(pixels) / f64::from(cell))
            .floor()
            .clamp(1.0, f64::from(u16::MAX));
        // Clamped to u16's range just above.
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        Ok(count as u16)
    };
    Ok((cells(size.width, cell[0])?, cells(size.height, cell[1])?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_grid_is_the_whole_cells_that_fit() {
        let size = PhysicalSize {
            width: 1080,
            height: 2000,
        };
        assert_eq!(grid_for(size, [20.0, 40.0]).unwrap(), (54, 50));
    }

    #[test]
    fn a_tiny_surface_still_has_one_cell() {
        let size = PhysicalSize {
            width: 3,
            height: 3,
        };
        assert_eq!(grid_for(size, [20.0, 40.0]).unwrap(), (1, 1));
    }

    #[test]
    fn a_pixel_maps_to_the_cell_under_it_inside_the_grid() {
        assert_eq!(
            cell_point(30.0, 90.0, [20.0, 40.0], 10, 5),
            Some([1.5, 2.25])
        );
        assert_eq!(cell_point(200.0, 10.0, [20.0, 40.0], 10, 5), None);
        assert_eq!(cell_point(-1.0, 10.0, [20.0, 40.0], 10, 5), None);
        assert_eq!(cell_point(f64::NAN, 10.0, [20.0, 40.0], 10, 5), None);
    }

    #[test]
    fn scrolling_carries_fractions_into_whole_cells() {
        let mut remainder = [0.0; 2];
        assert_eq!(accumulate_scroll(&mut remainder, 0.0, 0.6), (0, 0));
        assert_eq!(accumulate_scroll(&mut remainder, 0.0, 0.6), (0, 1));
        assert_eq!(accumulate_scroll(&mut remainder, 0.0, -2.5), (0, -2));
    }

    #[test]
    fn broken_font_metrics_are_refused() {
        let size = PhysicalSize {
            width: 100,
            height: 100,
        };
        assert!(grid_for(size, [0.0, 40.0]).is_err());
        assert!(grid_for(size, [f32::NAN, 40.0]).is_err());
    }

    #[test]
    fn the_drawer_lists_every_workspace_with_this_clients_view_first() {
        use bmux_tabs_plugin_api::personal_view::{PersonalViewMember, PersonalViewWorkspace};
        let tab = |n: u128, name: &str, workspace: u128| TabEntry {
            id: Uuid::from_u128(n).to_string(),
            name: name.into(),
            // Another client's selection: not this one's.
            active: n == 1,
            workspace: format!("ws{workspace}"),
            workspace_id: Uuid::from_u128(workspace),
        };
        let catalog = vec![
            tab(1, "main", 9),
            tab(2, "agents", 9),
            tab(3, "logs", 9),
            tab(4, "build", 8),
            tab(5, "deploy", 8),
        ];
        let member = |n: u128, name: &str, active: bool| PersonalViewMember {
            member_id: Uuid::from_u128(100 + n),
            context_id: Uuid::from_u128(n),
            name: name.into(),
            label: None,
            active,
        };
        let view = PersonalViewProjection {
            view_id: Uuid::from_u128(50),
            name: "default".into(),
            is_default: true,
            view_revision: 1,
            binding_revision: 1,
            active_workspace_id: Uuid::from_u128(9),
            workspaces: vec![PersonalViewWorkspace {
                workspace_id: Uuid::from_u128(9),
                members: vec![member(3, "logs", false), member(2, "my agents", true)],
            }],
            last_removed: None,
            following: None,
        };
        let listed = |tabs: &[NativeTab]| {
            tabs.iter()
                .map(|tab| {
                    (
                        tab.name.clone(),
                        tab.active,
                        tab.workspace.clone(),
                        tab.in_view,
                    )
                })
                .collect::<Vec<_>>()
        };
        let row = |name: &str, active, workspace: &str, in_view| {
            (name.to_string(), active, workspace.to_string(), in_view)
        };
        let tabs = view_tabs(catalog.clone(), Some(&view), None);
        assert_eq!(
            listed(&tabs),
            [
                row("logs", false, "ws9", true),
                row("my agents", true, "ws9", true),
                row("main", false, "ws9", false),
                row("build", false, "ws8", false),
                row("deploy", false, "ws8", false),
            ]
        );
        // Any of them opens in this attachment, switching workspace when needed.
        assert_eq!(
            tabs[3].action,
            format!("plugin:bmux.tabs:open-tab {}", Uuid::from_u128(4))
        );
        // The attachment's own selection is newer than the view's flags.
        let tabs = view_tabs(catalog.clone(), Some(&view), Some(Uuid::from_u128(5)));
        assert_eq!(
            tabs.iter().map(|tab| tab.active).collect::<Vec<_>>(),
            [false, false, false, false, true]
        );
        // No view yet: the catalog, switched to directly.
        let tabs = view_tabs(catalog, None, None);
        assert_eq!(tabs.len(), 5);
        assert!(tabs[0].active && tabs[0].action.contains("switch-tab"));
    }

    #[test]
    fn taps_open_only_web_and_mail_links() {
        assert!(openable_link("https://example.com"));
        assert!(openable_link("HTTP://example.com"));
        assert!(openable_link("mailto:someone@example.com"));
        assert!(!openable_link("file:///etc/passwd"));
        assert!(!openable_link("intent://scan#Intent;end"));
        assert!(!openable_link("javascript:alert(1)"));
        assert!(!openable_link("no-scheme"));
    }
}
