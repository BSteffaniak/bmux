//! The window's end of a BMUX attachment: turns what the window reports into the attachment's
//! input, and keeps what was last shown to resolve it against.
use bmux_error::{Context as _, Result};
use bmux_frontend_runtime::presentation::PresentationIdentity;
use bterm_native_platform::PlatformEvent;

use super::PaneAt;
use super::input_backlog::InputBacklog;
use super::pane_binding::{live_pane_binding, same_live_pane};
use super::pointer::{accumulate_scroll, held_position, link_modifier, pointer_position};
use super::startup::{self, AttachThread, StartupPhase};
use super::{AttachWorker, PresentationViewport};
use crate::window::NativeOutput;
use crate::zoom_label::{Of, Zoomed};

pub(super) struct BmuxWorker {
    /// What the window's renderer declared it draws besides cells, read before each frame.
    pub(super) pictures:
        std::sync::Arc<std::sync::Mutex<bmux_tui::native_picture::PictureCapabilities>>,
    pub(super) view_binding: Option<String>,
    /// Connects from before the window opens, then runs the attachment.
    pub(super) connecting: Option<AttachThread>,
    /// Offers sessions to choose from, unless the command line named what to open.
    pub(super) start: Option<super::start::StartLink>,
    /// Whether the companion is this bundle's own, which follows configuration changes.
    pub(super) managed: bool,
    pub(super) configuration: Option<crate::configuration::ResolvedConfiguration>,
    pub(super) native_reload:
        std::sync::Arc<std::sync::Mutex<Option<crate::configuration::NativeConfiguration>>>,
    pub(super) frozen_configuration: bool,
    pub(super) config: Option<bmux_config::BmuxConfig>,
    pub(super) target: String,
    pub(super) handle: Option<bmux_cli::attach::NativeAttachHandle>,
    pub(super) pane_zoom:
        Option<crate::pane_zoom::session::PaneZoomSession<bmux_cli::attach::NativeAttachEvent>>,
    pub(super) positioned_sizing: crate::positioned_zoom_sizing::PositionedZoomSizing,
    pub(super) committed_geometry: Option<(PresentationIdentity, PresentationViewport, [f32; 2])>,
    /// The geometry committed last, also while none is: where a held button moves and is
    /// released during a resize.
    pub(super) last_geometry: Option<(PresentationIdentity, PresentationViewport, [f32; 2])>,
    /// Where the pointer is, or was when it left with a button held.
    pub(super) pointer: Option<bmux_frontend_runtime::input::PhysicalPoint>,
    /// Whether it left the window with a button held.
    pub(super) pointer_left: bool,
    /// The buttons held whose press the attachment got, the latest last: it gets their
    /// releases, and no others.
    pub(super) held: Vec<bmux_frontend_runtime::input::PointerButton>,
    pub(super) scroll_remainder: [f64; 2],
    pub(super) modifiers: bmux_frontend_runtime::input::Modifiers,
    /// The last frame delivered, for the hyperlink under a ctrl-click (cmd-click on macOS).
    pub(super) delivered: Option<(
        PresentationIdentity,
        std::sync::Arc<bmux_tui::presentation::PreparedPresentation>,
    )>,
    /// Events held back while the attachment's queue is full (see [`InputBacklog`]).
    pub(super) backlog: InputBacklog,
    /// Alerts the attachment admitted, for the window.
    pub(super) alerts: crate::alerts::AlertInbox,
    /// The shown tab's title, followed on the attach thread.
    pub(super) title: crate::window_title::TitleSlot,
    /// How the output shown last is bent by shaders.
    pub(super) glass: bmux_shader_control::Glass,
    /// What plugins and the window's shaders tell each other.
    pub(super) shaders: Option<crate::window_shaders::Link>,
}

impl AttachWorker for BmuxWorker {
    fn set_picture_capabilities(
        &mut self,
        capabilities: bmux_tui::native_picture::PictureCapabilities,
    ) {
        *self
            .pictures
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = capabilities;
    }

    fn pane_zoom_action(
        &mut self,
        action: crate::zoom::ZoomAction,
        at: PaneAt,
        base_size: f64,
        now: std::time::Instant,
    ) -> Result<Option<Zoomed>> {
        if action == crate::zoom::ZoomAction::Consume {
            return Ok(None);
        }
        let Some((identity, viewport, cell)) = self.committed_geometry else {
            return Ok(None);
        };
        let point = match at {
            PaneAt::Focus => None,
            PaneAt::Cell(point) => Some(point),
            PaneAt::Pointer => {
                let Some(point) = self
                    .pointer
                    .and_then(|point| pointer_position(point, viewport, cell, &self.glass))
                else {
                    return Ok(None);
                };
                Some(point)
            }
        };
        let Some(target) = self
            .handle
            .as_ref()
            .and_then(|handle| handle.pane_zoom_target(point))
        else {
            return Ok(None);
        };
        if target.identity != identity {
            return Ok(None);
        }
        // Attach-local identity only: not eligible for durable restore. Include
        // execution incarnation so a replacement source never inherits local intent.
        let binding = crate::pane_zoom::PaneViewBinding::new(
            &format!(
                "{}/{}/{}",
                target.identity.epoch, target.identity.attached_id, target.view_id
            ),
            &format!("{}/{}", target.pane_id, target.execution_id),
        )?;
        let Some(session) = &mut self.pane_zoom else {
            return Ok(None);
        };
        let scale = f64::from(target.scale_millis) / 1000.0;
        if action != crate::zoom::ZoomAction::Edit {
            session.action(
                crate::pane_zoom::session::PaneZoomRequest {
                    binding: binding.clone(),
                    target: bmux_cli::attach::NativeAttachEvent::SetPaneZoom {
                        target,
                        scale_millis: target.scale_millis,
                    },
                    current_scale: scale,
                    restore: self
                        .view_binding
                        .as_deref()
                        .map(|namespace| {
                            crate::pane_zoom::PaneViewRestoreToken::for_committed_pane(
                                namespace,
                                &target.pane_id.to_string(),
                            )
                        })
                        .transpose()?,
                    action,
                    base_size,
                },
                now,
            )?;
        }
        let (scale, limit) = session.shown(&binding).unwrap_or((scale, None));
        let area = target.area;
        Ok(Some(Zoomed {
            of: Of::Pane([
                f64::from(area.x) + f64::from(area.width) / 2.0,
                f64::from(area.y) + f64::from(area.height) / 2.0,
            ]),
            scale,
            base: base_size,
            limit,
        }))
    }

    fn pane_zoom_range(
        &mut self,
        range: std::ops::RangeInclusive<u16>,
        now: std::time::Instant,
    ) -> Result<()> {
        if let Some(handle) = &self.handle {
            // Contention is retryable; do not enqueue intent against an unpublished cap.
            if handle.set_pane_zoom_max_scale(*range.end()).is_err() {
                return Ok(());
            }
        }
        if let Some(session) = &mut self.pane_zoom {
            session.set_range(range, now)?;
        }
        Ok(())
    }

    fn tick_pane_zoom(&mut self, now: std::time::Instant) -> Result<bool> {
        if self.committed_geometry.is_none() {
            return Ok(false);
        }
        let (Some(session), Some(handle)) = (&mut self.pane_zoom, &self.handle) else {
            return Ok(false);
        };
        let sizing_pending = self.positioned_sizing.tick(
            now,
            |point| handle.pane_zoom_target(Some(point)),
            |target| handle.try_set_pane_zoom(target, target.scale_millis),
        );
        if let Some(namespace) = &self.view_binding {
            if let Some(target) = handle.pane_zoom_target(None)
                && self
                    .committed_geometry
                    .is_some_and(|(identity, _, _)| identity == target.identity)
            {
                let event = bmux_cli::attach::NativeAttachEvent::SetPaneZoom {
                    target,
                    scale_millis: target.scale_millis,
                };
                let binding = live_pane_binding(&event)?;
                let token = crate::pane_zoom::PaneViewRestoreToken::for_committed_pane(
                    namespace,
                    &target.pane_id.to_string(),
                )?;
                session.observe(
                    binding,
                    event,
                    f64::from(target.scale_millis) / 1000.0,
                    token,
                )?;
            }
            session.poll_restore(|previous| {
                use crate::pane_zoom::session::TargetRefresh;
                use bmux_cli::attach::NativePaneZoomRefresh;
                let bmux_cli::attach::NativeAttachEvent::SetPaneZoom {
                    target: previous_target,
                    ..
                } = previous
                else {
                    return TargetRefresh::Gone;
                };
                let target = match handle.refresh_pane_zoom_status(previous_target) {
                    NativePaneZoomRefresh::Pending => return TargetRefresh::Pending,
                    NativePaneZoomRefresh::Gone => return TargetRefresh::Gone,
                    NativePaneZoomRefresh::Ready { target, .. } => target,
                };
                if !self
                    .committed_geometry
                    .is_some_and(|(identity, _, _)| identity == target.identity)
                {
                    return TargetRefresh::Pending;
                }
                let current = bmux_cli::attach::NativeAttachEvent::SetPaneZoom {
                    target,
                    scale_millis: target.scale_millis,
                };
                if !same_live_pane(previous, &current) {
                    return TargetRefresh::Gone;
                }
                TargetRefresh::Ready {
                    target: current,
                    scale: f64::from(target.scale_millis) / 1000.0,
                }
            })?;
        }
        // The CLI token is retained, never re-resolved from focus or hover.
        // Its reducer is the final source/commit validation authority.
        if let Err(error) = session.tick_bound(
            now,
            |event| {
                use crate::pane_zoom::session::TargetRefresh;
                let bmux_cli::attach::NativeAttachEvent::SetPaneZoom { target, .. } = event else {
                    return TargetRefresh::Gone;
                };
                use bmux_cli::attach::NativePaneZoomRefresh;
                let current = match handle.refresh_pane_zoom_status(target) {
                    NativePaneZoomRefresh::Pending => return TargetRefresh::Pending,
                    NativePaneZoomRefresh::Gone => return TargetRefresh::Gone,
                    NativePaneZoomRefresh::Ready { target, .. } => target,
                };
                if !self
                    .committed_geometry
                    .is_some_and(|(identity, _, _)| identity == current.identity)
                {
                    return TargetRefresh::Pending;
                }
                TargetRefresh::Ready {
                    scale: f64::from(current.scale_millis) / 1000.0,
                    target: bmux_cli::attach::NativeAttachEvent::SetPaneZoom {
                        target: current,
                        scale_millis: current.scale_millis,
                    },
                }
            },
            |event, scale| {
                let bmux_cli::attach::NativeAttachEvent::SetPaneZoom { target, .. } = event else {
                    bmux_error::bail!("not a pane zoom request");
                };
                let scale_millis = crate::pane_zoom::scale_millis((scale * 1000.0).round());
                let receipt = handle.try_set_pane_zoom(*target, scale_millis)?;
                let observe: crate::pane_zoom::session::RequestReceipt = Box::new(move || {
                    use crate::pane_zoom::session::RequestStatus;
                    use bmux_cli::attach::NativePaneZoomRequestStatus as Native;
                    match receipt.status() {
                        Native::Pending => RequestStatus::Pending,
                        Native::Applied => RequestStatus::Applied,
                        Native::Rejected => RequestStatus::Rejected,
                    }
                });
                Ok(observe)
            },
        ) {
            // A full queue is not a presentation commit or a reason to lose the
            // final sample. Retain local intent and retry on the next wake.
            eprintln!("bterm: pane zoom publication deferred: {error}");
        }
        Ok(sizing_pending || session.needs_tick(now) || session.save_pending())
    }

    fn reconfigure_pane_zoom(
        &mut self,
        policy: crate::zoom::ZoomConfiguration,
        now: std::time::Instant,
    ) -> Result<()> {
        if let Some(session) = &mut self.pane_zoom {
            session.reconfigure(policy, now)?;
        }
        Ok(())
    }

    fn flush_pane_zoom(&mut self) {
        if let Some(session) = &mut self.pane_zoom {
            session.flush();
        }
    }

    fn take_native_configuration(&mut self) -> Option<crate::configuration::NativeConfiguration> {
        self.native_reload.lock().ok()?.take()
    }

    fn input_queue_metrics(&self) -> Option<bmux_cli::attach::QueueMetricsSnapshot> {
        self.handle
            .as_ref()
            .map(bmux_cli::attach::NativeAttachHandle::input_queue_metrics)
    }

    fn take_alerts(&mut self) -> Vec<crate::alerts::Alert> {
        self.alerts.take()
    }

    fn take_title(&mut self) -> Option<String> {
        self.title.take()
    }

    fn hovering_link(&self, viewport: PresentationViewport) -> bool {
        BmuxWorker::hovering_link(self, viewport)
    }

    fn start(&mut self, output: NativeOutput, viewport: PresentationViewport) -> Result<()> {
        let delivery = output.clone();
        // Frames go into the window's latest-wins mailbox and the attachment goes on
        // forwarding input; the window settles each receipt after actual output.
        let (handle, mut host) = bmux_cli::attach::NativeAttachHost::channel_with_receipts(
            viewport.columns,
            viewport.rows,
            viewport.generation,
            move |prepared, receipt| delivery.present(prepared, receipt),
        )?;
        let clipboard = output.clone();
        // The window's renderer draws projected pictures itself, and textures of its GPU
        // context; the attachment prepares each frame for what the renderer now there declared.
        let pictures = std::sync::Arc::clone(&self.pictures);
        host.set_picture_capabilities_source(move || {
            *pictures
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        });
        let configuration = self.configuration.clone();
        if let Some(configuration) = &configuration {
            let captured = configuration.clone();
            let native_reload = std::sync::Arc::clone(&self.native_reload);
            let last_native = std::sync::Mutex::new(captured.native.clone());
            let frozen = self.frozen_configuration || !self.managed;
            host.set_config_loader(move || {
                if frozen {
                    return Ok(captured.bmux.clone());
                }
                let next = captured.reload().map_err(|error| bmux_config::ConfigError::ReadError { error: error.to_string() })?;
                if next.bmux_toml != captured.bmux_toml
                    || next.native.window != captured.native.window
                    || next.native.companion != captured.native.companion {
                    return Err(bmux_config::ConfigError::ReadError { error: "BMUX/runtime or window creation policy changed; reopen with the newly selected configuration generation".into() });
                }
                let mut previous = last_native.lock().map_err(|_| bmux_config::ConfigError::ReadError { error: "native configuration history unavailable".into() })?;
                if *previous != next.native {
                    *native_reload.lock().map_err(|_| bmux_config::ConfigError::ReadError { error: "native reload handoff unavailable".into() })? = Some(next.native.clone());
                    *previous = next.native;
                }
                Ok(next.bmux)
            });
        }
        host.set_clipboard(move |request| clipboard.clipboard_request(request));
        let inbox = self.alerts.clone();
        let alert_wake = output.clone();
        host.set_alert_handler(move |admitted| {
            inbox.post(admitted);
            alert_wake.wake()
        });
        let title = self.title.clone();
        let title_wake = output.clone();
        let shaders = self.shaders.clone();
        if let Some(link) = shaders.clone() {
            let window = output.clone();
            host.set_services_tap(move |services| {
                let window = window.clone();
                link.connected(services, move || {
                    let _ = window.wake();
                });
            });
        }
        host.set_presentation_events_tap(move |events| {
            if let Some(link) = shaders {
                let window = title_wake.clone();
                link.follow(&events, move || {
                    let _ = window.wake();
                });
            }
            crate::window_title::follow(&events, title, move || {
                let _ = title_wake.wake();
            });
        });
        self.handle = Some(handle);
        let config = self
            .config
            .take()
            .context("BMUX frontend was already started")?;
        let window = output.clone();
        self.connecting
            .as_ref()
            .context("BMUX frontend has no companion to attach to")?
            .open(
                startup::Attachment {
                    host,
                    output,
                    config,
                    target: self.target.clone(),
                },
                window,
            );
        Ok(())
    }

    fn start_offer(&mut self) -> Option<bmux_start_screen::StartScreen> {
        self.start.as_ref()?.offer()
    }

    fn start_decided(&mut self, decision: super::start::Decision) {
        if let Some(start) = &self.start {
            start.decide(decision);
        }
    }

    fn startup_phase(&self) -> Option<StartupPhase> {
        self.connecting.as_ref().map(AttachThread::phase)
    }

    fn event(&mut self, event: PlatformEvent, viewport: PresentationViewport) -> Result<()> {
        use bmux_cli::attach::NativeAttachEvent;
        let event = self.attach_event(event, viewport);
        if let (Some(handle), Some(event)) = (&self.handle, event) {
            // The platform's latency trace of this key, when tracing (none otherwise).
            let trace = matches!(
                event,
                NativeAttachEvent::Input(bmux_frontend_runtime::input::InputEvent::Key(_))
            )
            .then(bterm_native_platform::stats::take_key_trace)
            .flatten();
            self.backlog.deliver_traced(handle, event, trace);
        }
        Ok(())
    }

    fn input_backlogged(&self) -> bool {
        !self.backlog.is_empty()
    }

    fn accessibility(
        &mut self,
        identity: bmux_frontend_runtime::presentation::PresentationIdentity,
        action: bterm_native_platform::accessibility::AccessibilityAction,
    ) -> Result<()> {
        if let Some(handle) = &self.handle {
            self.backlog.deliver(
                handle,
                bmux_cli::attach::NativeAttachEvent::Accessibility {
                    epoch: identity.epoch,
                    attached_id: identity.attached_id,
                    viewport_generation: identity.viewport_generation,
                    revision: identity.revision,
                    semantic_id: action.semantic_id,
                    action: action.action,
                },
            );
        }
        Ok(())
    }

    fn presented(
        &mut self,
        identity: PresentationIdentity,
        viewport: PresentationViewport,
        cell: [f32; 2],
    ) {
        if identity.viewport_generation != viewport.generation {
            self.invalidate_presentation();
            return;
        }
        if self.committed_geometry.is_some_and(|(previous, _, _)| {
            previous.epoch != identity.epoch || previous.attached_id != identity.attached_id
        }) && let Some(session) = &mut self.pane_zoom
        {
            session.clear();
        }
        if self.last_geometry.is_some_and(|(previous, _, _)| {
            previous.epoch != identity.epoch || previous.attached_id != identity.attached_id
        }) {
            // The presses went to another attachment.
            self.held.clear();
        }
        self.committed_geometry = Some((identity, viewport, cell));
        self.last_geometry = self.committed_geometry;
    }

    fn shown_at(&mut self, cell: [f32; 2]) {
        if let Some((_, _, shown)) = &mut self.committed_geometry {
            *shown = cell;
            self.last_geometry = self.committed_geometry;
        }
    }

    fn seen_through(&mut self, glass: &bmux_shader_control::Glass) {
        if self.glass != *glass {
            self.glass = glass.clone();
        }
    }

    fn set_shader_link(&mut self, link: crate::window_shaders::Link) {
        self.shaders = Some(link);
    }

    fn presented_output(
        &mut self,
        delivery: &bmux_frontend_runtime::presentation::PreparedDelivery,
    ) {
        self.positioned_sizing
            .observe(delivery.identity, &delivery.prepared);
        self.delivered = Some((delivery.identity, std::sync::Arc::clone(&delivery.prepared)));
    }

    fn invalidate_presentation(&mut self) {
        self.committed_geometry = None;
        self.delivered = None;
        self.scroll_remainder = [0.0; 2];
    }

    fn seems_seen(&mut self, seen: bool) {
        if let Some(handle) = &self.handle {
            self.backlog.deliver(
                handle,
                bmux_cli::attach::NativeAttachEvent::Visibility {
                    visible: seen,
                    guessed: !seen,
                },
            );
        }
    }

    fn retry_presentation(&mut self, viewport_generation: u64) -> Result<()> {
        if let Some(handle) = &self.handle {
            self.backlog.deliver(
                handle,
                bmux_cli::attach::NativeAttachEvent::RetryPresentation {
                    viewport_generation,
                },
            );
        }
        Ok(())
    }

    fn detach(&mut self) {
        if let Some(session) = &mut self.pane_zoom {
            session.clear();
        }
        self.committed_geometry = None;
        if let Some(handle) = self.handle.take() {
            let _ = handle.try_send(bmux_cli::attach::NativeAttachEvent::Close);
        }
        self.start = None;
        self.connecting = None;
    }

    fn check(&mut self) -> Result<bool> {
        if let Some(handle) = &self.handle {
            self.backlog.flush(handle);
        }
        if let Some(connecting) = &self.connecting
            && let Some(result) = connecting.ended()?
        {
            self.connecting = None;
            result?;
            return Ok(true);
        }
        Ok(false)
    }
}

impl BmuxWorker {
    /// What the attachment is told of `event`, if anything.
    fn attach_event(
        &mut self,
        event: PlatformEvent,
        viewport: PresentationViewport,
    ) -> Option<bmux_cli::attach::NativeAttachEvent> {
        use bmux_cli::attach::NativeAttachEvent;
        match event {
            PlatformEvent::Input(bmux_frontend_runtime::input::InputEvent::PointerMoved {
                position,
            }) => {
                self.pointer = Some(position);
                self.pointer_left = false;
                let (identity, point) = self.pointer_target(viewport, !self.held.is_empty())?;
                Some(NativeAttachEvent::PointerAt {
                    identity,
                    point,
                    event: bmux_cli::attach::NativePanePointer::Motion {
                        drag: self.held.last().copied(),
                        modifiers: self.modifiers,
                    },
                })
            }
            PlatformEvent::Input(bmux_frontend_runtime::input::InputEvent::PointerLeft) => {
                self.pointer_left = !self.held.is_empty();
                if !self.pointer_left {
                    self.pointer = None;
                }
                None
            }
            PlatformEvent::Input(bmux_frontend_runtime::input::InputEvent::PointerButton {
                button,
                phase,
                modifiers,
            }) => {
                self.modifiers = modifiers;
                if button == bmux_frontend_runtime::input::PointerButton::Left
                    && phase == bmux_frontend_runtime::input::KeyPhase::Press
                    && link_modifier(modifiers)
                    && let Some(uri) = self.link_under_pointer(viewport)
                {
                    // The click opens the link; the pane never sees it.
                    crate::links::open_link(&uri);
                    return None;
                }
                let release = phase == bmux_frontend_runtime::input::KeyPhase::Release;
                let held = self.held.contains(&button);
                self.held.retain(|other| *other != button);
                // A release ends what its press began, wherever the pointer is by now.
                let target = if release && !held {
                    None
                } else {
                    self.pointer_target(viewport, release)
                };
                if release && self.pointer_left && self.held.is_empty() {
                    self.pointer_left = false;
                    self.pointer = None;
                }
                let (identity, point) = target?;
                if !release {
                    self.held.push(button);
                }
                Some(NativeAttachEvent::PointerAt {
                    identity,
                    point,
                    event: bmux_cli::attach::NativePanePointer::Mouse {
                        button,
                        phase,
                        modifiers,
                    },
                })
            }
            PlatformEvent::Input(bmux_frontend_runtime::input::InputEvent::Scroll {
                delta,
                modifiers,
            }) => {
                self.modifiers = modifiers;
                match (self.committed_geometry, self.pointer) {
                    (Some((identity, committed, cell)), Some(pointer))
                        if committed.generation == viewport.generation =>
                    {
                        pointer_position(pointer, committed, cell, &self.glass).and_then(|point| {
                            let [x, y] = bterm_native_platform::input::scroll_lines(
                                delta,
                                cell.map(f64::from),
                            );
                            let (delta_x, delta_y) =
                                accumulate_scroll(&mut self.scroll_remainder, x, y);
                            (delta_x != 0 || delta_y != 0).then_some(NativeAttachEvent::PointerAt {
                                identity,
                                point,
                                event: bmux_cli::attach::NativePanePointer::Scroll {
                                    delta_x,
                                    delta_y,
                                    modifiers,
                                },
                            })
                        })
                    }
                    _ => None,
                }
            }
            PlatformEvent::Input(bmux_frontend_runtime::input::InputEvent::Key(key)) => {
                self.modifiers = key.modifiers;
                Some(NativeAttachEvent::Input(
                    bmux_frontend_runtime::input::InputEvent::Key(key),
                ))
            }
            PlatformEvent::PasteRequested => Some(NativeAttachEvent::PasteFromClipboard),
            PlatformEvent::CopyRequested => Some(NativeAttachEvent::CopySelection),
            PlatformEvent::Input(input) => Some(NativeAttachEvent::Input(input)),
            PlatformEvent::Occluded(occluded) => Some(NativeAttachEvent::Visibility {
                visible: !occluded,
                guessed: false,
            }),
            PlatformEvent::Suspended => Some(NativeAttachEvent::Suspend {
                viewport_generation: viewport.generation,
            }),
            PlatformEvent::Resized(_) | PlatformEvent::Resumed => Some(NativeAttachEvent::Resize {
                columns: viewport.columns,
                rows: viewport.rows,
                viewport_generation: viewport.generation,
            }),
            // `Focused` too: the input event of the same change says it.
            _ => None,
        }
    }

    /// The presentation the pointer is over, and where in it. While a button is held, also from
    /// outside it (the nearest place), and in the one shown last while the next is awaited:
    /// the attachment follows the button it was told of through a resize.
    fn pointer_target(
        &self,
        viewport: PresentationViewport,
        held: bool,
    ) -> Option<(PresentationIdentity, [f64; 2])> {
        let committed = self
            .committed_geometry
            .filter(|(_, committed, _)| committed.generation == viewport.generation);
        let (identity, point) = if held {
            let (identity, shown, cell) = committed.or(self.last_geometry)?;
            (
                identity,
                held_position(self.pointer?, shown, cell, &self.glass)?,
            )
        } else {
            let (identity, shown, cell) = committed?;
            (
                identity,
                pointer_position(self.pointer?, shown, cell, &self.glass)?,
            )
        };
        Some((identity, point))
    }

    /// The URI of the hyperlink under the pointer in the committed frame, if any.
    fn link_under_pointer(&self, viewport: PresentationViewport) -> Option<String> {
        let (identity, committed, cell) = self.committed_geometry?;
        let (delivered, prepared) = self.delivered.as_ref()?;
        if committed.generation != viewport.generation || *delivered != identity {
            return None;
        }
        let [column, row] = pointer_position(self.pointer?, committed, cell, &self.glass)?;
        // Within the viewport, so both fit a cell coordinate.
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let point = bmux_tui::geometry::Point::new(column.floor() as u16, row.floor() as u16);
        if let Some(link) = prepared.link_at(point) {
            return Some(link.uri.clone());
        }
        // A URL the program printed as plain text.
        let buffer = prepared.buffer();
        let area = buffer.area();
        let text: Vec<char> = (area.x..area.right())
            .map(|x| {
                buffer
                    .get(bmux_tui::geometry::Point::new(x, point.y))
                    .filter(|cell| !cell.is_wide_continuation())
                    .and_then(|cell| cell.symbol.as_str().chars().next())
                    .unwrap_or('\0')
            })
            .collect();
        crate::links::plain_url_at(&text, usize::from(point.x.saturating_sub(area.x)))
    }

    /// Whether the pointer is over a link (OSC 8) in the committed frame.
    fn hovering_link(&self, viewport: PresentationViewport) -> bool {
        let Some((identity, committed, cell)) = self.committed_geometry else {
            return false;
        };
        let Some((delivered, prepared)) = self.delivered.as_ref() else {
            return false;
        };
        if committed.generation != viewport.generation || *delivered != identity {
            return false;
        }
        let Some(pointer) = self.pointer else {
            return false;
        };
        let Some([column, row]) = pointer_position(pointer, committed, cell, &self.glass) else {
            return false;
        };
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let point = bmux_tui::geometry::Point::new(column.floor() as u16, row.floor() as u16);
        prepared.link_at(point).is_some()
    }
}

#[cfg(test)]
pub(super) fn worker_without_runtime() -> BmuxWorker {
    BmuxWorker {
        start: None,
        view_binding: None,
        pane_zoom: None,
        connecting: None,
        managed: false,
        config: None,
        configuration: None,
        native_reload: Default::default(),
        frozen_configuration: false,
        target: String::new(),
        handle: None,
        positioned_sizing: Default::default(),
        committed_geometry: None,
        last_geometry: None,
        pointer: None,
        pointer_left: false,
        held: Vec::new(),
        scroll_remainder: [0.0; 2],
        modifiers: bmux_frontend_runtime::input::Modifiers::default(),
        delivered: None,
        backlog: InputBacklog::default(),
        alerts: crate::alerts::AlertInbox::default(),
        title: crate::window_title::TitleSlot::default(),
        glass: bmux_shader_control::Glass::default(),
        shaders: None,
        pictures: Default::default(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bmux_error::bail;

    /// The platform reports a change of focus as input and as a window event; the attachment
    /// is told once.
    #[test]
    fn a_change_of_focus_reaches_the_attachment_once() {
        use bmux_frontend_runtime::input::InputEvent;
        let mut worker = worker_without_runtime();
        let viewport = PresentationViewport {
            columns: 80,
            rows: 24,
            generation: 7,
        };
        let told = [
            PlatformEvent::Input(InputEvent::Focus(true)),
            PlatformEvent::Focused(true),
        ]
        .into_iter()
        .filter_map(|event| worker.attach_event(event, viewport))
        .count();
        assert_eq!(told, 1);
    }

    fn button(
        button: bmux_frontend_runtime::input::PointerButton,
        phase: bmux_frontend_runtime::input::KeyPhase,
    ) -> PlatformEvent {
        PlatformEvent::Input(bmux_frontend_runtime::input::InputEvent::PointerButton {
            button,
            phase,
            modifiers: bmux_frontend_runtime::input::Modifiers::default(),
        })
    }

    fn pointer_at(x: f64, y: f64) -> PlatformEvent {
        PlatformEvent::Input(bmux_frontend_runtime::input::InputEvent::PointerMoved {
            position: bmux_frontend_runtime::input::PhysicalPoint { x, y },
        })
    }

    /// A worker that showed a frame of 80x24 cells of 10x20 pixels, with that viewport.
    fn worker_showing_a_frame() -> (BmuxWorker, PresentationViewport) {
        let mut worker = worker_without_runtime();
        let viewport = PresentationViewport {
            columns: 80,
            rows: 24,
            generation: 7,
        };
        let identity = PresentationIdentity {
            epoch: "11111111-1111-1111-1111-111111111111".parse().unwrap(),
            attached_id: "22222222-2222-2222-2222-222222222222".parse().unwrap(),
            revision: 19,
            viewport_generation: 7,
        };
        worker.presented(identity, viewport, [10.0, 20.0]);
        (worker, viewport)
    }

    /// The release of a press the attachment never got (it opened a link) is not sent; those
    /// of buttons held together all are.
    #[test]
    fn only_releases_of_presses_that_were_sent_are_sent() {
        use bmux_frontend_runtime::input::{KeyPhase, PointerButton};
        let (mut worker, viewport) = worker_showing_a_frame();
        let mut sent = |event| worker.attach_event(event, viewport).is_some();
        assert!(sent(pointer_at(15.0, 30.0)));
        assert!(!sent(button(PointerButton::Left, KeyPhase::Release)));
        assert!(sent(button(PointerButton::Left, KeyPhase::Press)));
        assert!(sent(button(PointerButton::Right, KeyPhase::Press)));
        assert!(sent(button(PointerButton::Right, KeyPhase::Release)));
        assert!(sent(button(PointerButton::Left, KeyPhase::Release)));
        assert!(!sent(button(PointerButton::Left, KeyPhase::Release)));
    }

    /// A drag that leaves the grid or the window goes on at the nearest cell, and its release
    /// is always sent, also between a resize and the first frame of the new size.
    #[test]
    fn a_drag_goes_on_and_ends_outside_the_grid() {
        use bmux_cli::attach::NativeAttachEvent::PointerAt;
        use bmux_frontend_runtime::input::{InputEvent, KeyPhase, PointerButton};
        let (mut worker, viewport) = worker_showing_a_frame();
        let resized = PresentationViewport {
            generation: 8,
            ..viewport
        };
        let left = |phase| button(PointerButton::Left, phase);
        let cell = |event| match event {
            Some(PointerAt {
                identity, point, ..
            }) => Some((
                point.map(|at: f64| at.floor() as u16),
                identity.viewport_generation,
            )),
            _ => None,
        };
        // Outside with nothing held: not the attachment's business.
        assert!(cell(worker.attach_event(pointer_at(-5.0, 30.0), viewport)).is_none());
        assert!(cell(worker.attach_event(left(KeyPhase::Press), viewport)).is_none());
        assert!(cell(worker.attach_event(left(KeyPhase::Release), viewport)).is_none());

        let _ = worker.attach_event(pointer_at(15.0, 30.0), viewport);
        let press = worker.attach_event(left(KeyPhase::Press), viewport);
        assert_eq!(cell(press), Some(([1, 1], 7)));
        let motion = worker.attach_event(pointer_at(-5.0, 9000.0), viewport);
        assert_eq!(cell(motion), Some(([0, 23], 7)));
        let motion = worker.attach_event(pointer_at(803.0, 30.0), viewport);
        assert_eq!(cell(motion), Some(([79, 1], 7)));
        let gone = PlatformEvent::Input(InputEvent::PointerLeft);
        assert!(worker.attach_event(gone, viewport).is_none());
        worker.invalidate_presentation();
        let motion = worker.attach_event(pointer_at(25.0, 50.0), resized);
        assert_eq!(cell(motion), Some(([2, 2], 7)));
        let _ = worker.attach_event(PlatformEvent::Input(InputEvent::PointerLeft), resized);
        let release = worker.attach_event(left(KeyPhase::Release), resized);
        assert_eq!(cell(release), Some(([2, 2], 7)));
        assert!(worker.pointer.is_none() && worker.held.is_empty());
        // Nothing held any more: only the new presentation counts.
        assert!(cell(worker.attach_event(pointer_at(25.0, 50.0), resized)).is_none());
    }

    /// A button is let go of even where no position can be told.
    #[test]
    fn a_release_without_a_position_still_ends_the_drag() {
        use bmux_frontend_runtime::input::{KeyPhase, PointerButton};
        let (mut worker, viewport) = worker_showing_a_frame();
        let _ = worker.attach_event(pointer_at(15.0, 30.0), viewport);
        let press = worker.attach_event(button(PointerButton::Left, KeyPhase::Press), viewport);
        assert!(press.is_some());
        let (identity, _, cell) = worker.committed_geometry.unwrap();
        let empty = PresentationViewport {
            rows: 0,
            ..viewport
        };
        worker.presented(identity, empty, cell);
        let release = worker.attach_event(button(PointerButton::Left, KeyPhase::Release), empty);
        assert!(release.is_none() && worker.held.is_empty());
    }

    /// Whatever the window sends an attachment that already failed, the failure is what ends it.
    #[test]
    fn a_failed_connection_is_reported_and_not_its_closed_queue() {
        let mut worker = worker_without_runtime();
        worker.config = Some(bmux_config::BmuxConfig::default());
        worker.connecting =
            Some(AttachThread::start(|_| bail!("the companion does not answer")).unwrap());
        let (output, _receiver) =
            crate::window::output_channel_with_wake(std::sync::Arc::new(|| Ok(())));
        let viewport = PresentationViewport {
            columns: 80,
            rows: 24,
            generation: 1,
        };
        worker.start(output, viewport).unwrap();
        let mut error = None;
        bmux_test_support::wait::until("the connection to fail", || {
            worker
                .event(PlatformEvent::Focused(true), viewport)
                .unwrap();
            error = worker.check().err();
            error.is_some()
        });
        assert_eq!(error.unwrap().to_string(), "the companion does not answer");
        // The window may still send something before it closes.
        worker.event(PlatformEvent::Resumed, viewport).unwrap();
    }

    #[test]
    fn pointer_geometry_retains_complete_accepted_identity_and_invalidates_on_resize() {
        let mut worker = worker_without_runtime();
        let viewport = PresentationViewport {
            columns: 80,
            rows: 24,
            generation: 7,
        };
        let identity = PresentationIdentity {
            epoch: "11111111-1111-1111-1111-111111111111".parse().unwrap(),
            attached_id: "22222222-2222-2222-2222-222222222222".parse().unwrap(),
            revision: 19,
            viewport_generation: 7,
        };
        worker.presented(identity, viewport, [10.0, 20.0]);
        assert_eq!(
            worker.committed_geometry,
            Some((identity, viewport, [10.0, 20.0]))
        );
        // Scaled as a zoom moves: the same output, its cells another size.
        worker.shown_at([15.0, 30.0]);
        assert_eq!(
            worker.committed_geometry,
            Some((identity, viewport, [15.0, 30.0]))
        );
        worker.invalidate_presentation();
        assert!(worker.committed_geometry.is_none());
        worker.shown_at([15.0, 30.0]);
        assert!(worker.committed_geometry.is_none());
        worker.presented(
            PresentationIdentity {
                viewport_generation: 6,
                ..identity
            },
            viewport,
            [10.0, 20.0],
        );
        assert!(worker.committed_geometry.is_none());
    }
}
