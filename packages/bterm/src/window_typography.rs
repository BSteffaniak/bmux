//! Window-owned typography policy and bounded, debounced local preference IO.
//! Target state is not committed presentation or interaction authority.
use std::time::{Duration, Instant};

use bmux_error::Result;
use bterm_native_platform::input::InputEvent;
use bterm_native_renderer::text::{
    MAX_LOGICAL_FONT_SIZE, MAX_RASTER_PIXEL_SIZE, RendererTypography,
};

use crate::{
    configuration::NativeConfiguration,
    typography::TypographyConfiguration,
    zoom::{Drawable, ScopedZoomAction, ZoomAction, ZoomController, ZoomInputMatcher, ZoomScope},
    zoom_label::{Of, Zoomed},
    zoom_preferences::{PreferenceStore, ZoomPreferences},
};

pub(crate) struct WindowTypography {
    pub(crate) settings: TypographyConfiguration,
    controller: ZoomController,
    drawable: Option<[f32; 2]>,
    matcher: ZoomInputMatcher,
    store: Option<PreferenceStore>,
    remember: bool,
    /// Whether a zoom shows its number.
    pub(crate) show_scale: bool,
    pending: Option<(Instant, f64)>,
    saving: Option<(std::sync::mpsc::Receiver<Result<()>>, f64)>,
    retries: u8,
}

impl WindowTypography {
    pub(crate) fn new(native: NativeConfiguration, store: Option<PreferenceStore>) -> Result<Self> {
        native.typography.validate()?;
        let remember = native.zoom.remember;
        let show_scale = native.zoom.show_scale;
        let (store, remembered) = match store {
            Some(store) if remember => match store.load() {
                Ok(saved) => (Some(store), saved.map(|saved| saved.target_scale)),
                Err(error) => {
                    eprintln!("bterm: cannot restore zoom preferences (saving disabled): {error}");
                    (None, None)
                }
            },
            Some(store) => (Some(store), None),
            None => (None, None),
        };
        Ok(Self {
            settings: native.typography,
            matcher: ZoomInputMatcher::new(&native.zoom)?,
            controller: ZoomController::new(native.zoom, remembered)?,
            drawable: None,
            store,
            remember,
            show_scale,
            pending: None,
            saving: None,
            retries: 0,
        })
    }

    #[cfg(test)]
    pub(crate) fn input(&mut self, input: &InputEvent, now: Instant) -> Result<bool> {
        Ok(self.scoped_input(input, now)?.is_some())
    }

    /// Apply window actions here; return pane actions unchanged to the local-view
    /// controller. Matching (including held-key ownership) happens exactly once.
    pub(crate) fn scoped_input(
        &mut self,
        input: &InputEvent,
        now: Instant,
    ) -> Result<Option<ScopedZoomAction>> {
        let Some(action) = self.matcher.input(input) else {
            return Ok(None);
        };
        if action.scope == ZoomScope::Pane {
            return Ok(Some(action));
        }
        self.zoom(action.action, now)?;
        Ok(Some(action))
    }

    pub(crate) fn reconfigure(
        &mut self,
        native: NativeConfiguration,
        now: Instant,
        dpi_scale: f32,
        validate: impl FnOnce(&RendererTypography) -> Result<()>,
    ) -> Result<()> {
        native.typography.validate()?;
        native.zoom.validate()?;
        let old_controller = self.controller.clone();
        let old_settings = self.settings.clone();
        self.controller.reconfigure(native.zoom.clone(), now)?;
        self.settings = native.typography;
        self.follow_drawable();
        // No renderer or input state is published until the full resolved
        // candidate has passed the renderer's transactional validation.
        if let Err(error) = validate(&self.resolved(now, dpi_scale)) {
            self.controller = old_controller;
            self.settings = old_settings;
            return Err(error);
        }
        self.matcher.reconfigure(&native.zoom)?;
        self.remember = native.zoom.remember;
        self.show_scale = native.zoom.show_scale;
        if !self.remember {
            self.pending = None;
        } else if self.store.is_some() {
            self.pending = Some((
                now + Duration::from_millis(250),
                self.controller.target_scale(),
            ));
        }
        Ok(())
    }

    pub(crate) fn reset_input(&mut self) {
        self.matcher.reset();
    }

    /// Takes the smallest and largest font sizes, in logical pixels, that the window can draw
    /// [`Self::unzoomed`] in.
    pub(crate) fn set_drawable(&mut self, sizes: [f32; 2]) {
        self.drawable = Some(sizes);
        self.follow_drawable();
    }

    fn follow_drawable(&mut self) {
        if let Some(sizes) = self.drawable {
            let [smallest, largest] =
                sizes.map(|size| f64::from(size) / f64::from(self.settings.size));
            self.controller.set_drawable(Drawable { smallest, largest });
        }
    }

    /// The font sizes last told to [`Self::set_drawable`].
    pub(crate) const fn drawable(&self) -> Option<[f32; 2]> {
        self.drawable
    }

    /// Whether nothing is to move by itself.
    pub(crate) const fn still(&self) -> bool {
        self.controller.still()
    }

    /// The window's zoom once it settles.
    pub(crate) fn zoomed(&self) -> Zoomed {
        Zoomed {
            of: Of::Window,
            scale: self.controller.shown_scale(),
            base: f64::from(self.settings.size),
            limit: self.controller.limit(),
        }
    }

    /// Zoom the window.
    pub(crate) fn zoom(&mut self, action: ZoomAction, now: Instant) -> Result<()> {
        if self
            .controller
            .apply(action, f64::from(self.settings.size), now)?
            && self.remember
            && self.store.is_some()
        {
            self.retries = 0;
            self.pending = Some((
                now + Duration::from_millis(250),
                self.controller.target_scale(),
            ));
        }
        Ok(())
    }

    /// The typography at a zoom of one.
    pub(crate) fn unzoomed(&self) -> RendererTypography {
        RendererTypography {
            font_size: self.settings.size,
            family: self.settings.family.clone(),
            fallback: self.settings.fallback.clone(),
            line_height: self.settings.line_height,
            letter_spacing: self.settings.letter_spacing,
        }
    }

    pub(crate) fn resolved(&self, now: Instant, dpi_scale: f32) -> RendererTypography {
        // Logical and physical raster sizes are independently bounded. DPI is
        // not user zoom; preserve the requested target when a display caps it.
        let lower = 1.0_f64.max(1.0 / f64::from(dpi_scale));
        let largest = f64::from(MAX_LOGICAL_FONT_SIZE)
            .min(f64::from(MAX_RASTER_PIXEL_SIZE) / f64::from(dpi_scale));
        let upper = largest.min(if self.settings.letter_spacing > 0.0 {
            f64::from(self.settings.size) * 128.0 / f64::from(self.settings.letter_spacing)
        } else {
            f64::INFINITY
        });
        let size =
            (f64::from(self.settings.size) * self.controller.shown(now)).clamp(lower, upper) as f32;
        RendererTypography {
            font_size: size,
            family: self.settings.family.clone(),
            fallback: self.settings.fallback.clone(),
            line_height: self.settings.line_height,
            letter_spacing: self.settings.letter_spacing * (size / self.settings.size),
        }
    }

    pub(crate) fn animating(&self, now: Instant) -> bool {
        self.controller.needs_frame(now)
    }

    fn record_save(&mut self, result: Result<()>, target: f64, now: Instant) {
        if let Err(error) = result {
            eprintln!("bterm: cannot save zoom preference: {error}");
            // Never let an old failed save overwrite a newer window target.
            if self.remember && self.pending.is_none() && self.retries < 3 {
                self.retries += 1;
                self.pending = Some((
                    now + Duration::from_millis(100 * u64::from(self.retries)),
                    target,
                ));
            }
        } else {
            self.retries = 0;
        }
    }

    fn start_save(&mut self, now: Instant) {
        if self.saving.is_some() {
            return;
        }
        if let (Some(store), Some((_, target_scale))) = (self.store.clone(), self.pending.take()) {
            let (sender, receiver) = std::sync::mpsc::sync_channel(1);
            match std::thread::Builder::new()
                .name("bterm-zoom-preference".into())
                .spawn(move || {
                    let _ = sender.send(store.save(ZoomPreferences { target_scale }));
                }) {
                Ok(_) => self.saving = Some((receiver, target_scale)),
                Err(error) => self.record_save(Err(error.into()), target_scale, now),
            }
        }
    }

    pub(crate) fn poll_save(&mut self, now: Instant) {
        if let Some((receiver, target)) = self.saving.take() {
            match receiver.try_recv() {
                Ok(result) => self.record_save(result, target, now),
                Err(std::sync::mpsc::TryRecvError::Empty) => self.saving = Some((receiver, target)),
                Err(std::sync::mpsc::TryRecvError::Disconnected) => self.record_save(
                    Err(bmux_error::err!("zoom preference worker disconnected")),
                    target,
                    now,
                ),
            }
        }
        if self.pending.is_some_and(|(due, _)| now >= due) {
            self.start_save(now);
        }
    }

    pub(crate) fn save_pending(&self) -> bool {
        self.pending.is_some() || self.saving.is_some()
    }

    pub(crate) fn flush(&mut self) {
        self.flush_within(Duration::from_millis(200));
    }

    fn flush_within(&mut self, limit: Duration) {
        // Filesystem IO is never performed on the event thread. A stalled disk
        // must not make closing a window an unbounded join of a blocking task.
        let deadline = Instant::now() + limit;
        loop {
            if self.saving.is_none() {
                self.start_save(Instant::now());
            }
            let Some((receiver, target)) = self.saving.take() else {
                break;
            };
            match receiver.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                Ok(result) => self.record_save(result, target, Instant::now()),
                Err(_) => {
                    eprintln!(
                        "bterm: zoom preference flush exceeded {limit:?}; latest target may not be retained"
                    );
                    break;
                }
            }
            if Instant::now() >= deadline {
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::zoom::ZoomConfiguration;

    fn native() -> NativeConfiguration {
        let mut native = NativeConfiguration::default();
        native.typography.size = 16.0;
        native.typography.letter_spacing = 0.5;
        native.zoom.animation.enabled = false;
        native
    }

    #[test]
    fn zoom_scales_spacing_and_dpi_independently() {
        let mut window = WindowTypography::new(native(), None).unwrap();
        let now = Instant::now();
        window
            .controller
            .apply(ZoomAction::SetScale(2.0), 16.0, now)
            .unwrap();
        let first = window.resolved(now, 1.0);
        let retina = window.resolved(now, 2.0);
        assert_eq!(first.font_size, 32.0);
        assert_eq!(first.letter_spacing, 1.0);
        assert_eq!(first, retina);
    }

    #[test]
    fn extreme_requests_preserve_target_but_cap_logical_and_physical_size() {
        let settings = native();
        let mut window = WindowTypography::new(settings, None).unwrap();
        let now = Instant::now();
        window
            .controller
            .apply(ZoomAction::SetScale(1000.0), 16.0, now)
            .unwrap();
        assert_eq!(window.resolved(now, 1.0).font_size, 2048.0);
        assert_eq!(window.resolved(now, 2.0).font_size, 1024.0);
        assert_eq!(window.controller.target_scale(), 1000.0);
        window
            .controller
            .apply(ZoomAction::SetScale(0.5), 16.0, now)
            .unwrap();
        assert_eq!(window.resolved(now, 2.0).font_size, 8.0);
    }

    #[test]
    fn a_smaller_window_shows_less_and_keeps_what_is_wanted() {
        let mut window = WindowTypography::new(native(), None).unwrap();
        let now = Instant::now();
        window
            .controller
            .apply(ZoomAction::SetScale(20.0), 16.0, now)
            .unwrap();
        window.set_drawable([4.0, 80.0]);
        assert_eq!(window.resolved(now, 1.0).font_size, 80.0);
        // Limits are sizes: another font size reaches them at another zoom.
        let mut larger = native();
        larger.typography.size = 32.0;
        window.reconfigure(larger, now, 1.0, |_| Ok(())).unwrap();
        assert_eq!(window.resolved(now, 1.0).font_size, 80.0);
        window.set_drawable([4.0, 1000.0]);
        assert_eq!(window.resolved(now, 1.0).font_size, 640.0);
    }

    #[test]
    fn pane_scoped_input_is_consumed_without_changing_window_scale() {
        use crate::zoom::{ScopedZoomAction, ZoomScope};
        use bterm_native_platform::input::{InputEvent, Modifiers, ScrollDelta};
        let mut policy = native();
        policy.zoom.wheel.scope = ZoomScope::Pane;
        let mut window = WindowTypography::new(policy, None).unwrap();
        let now = Instant::now();
        let before = window.resolved(now, 1.0);
        let event = InputEvent::Scroll {
            delta: ScrollDelta::Lines { x: 0.0, y: 1.0 },
            modifiers: Modifiers {
                super_key: cfg!(target_os = "macos"),
                control: !cfg!(target_os = "macos"),
                alt: true,
                ..Modifiers::default()
            },
        };
        assert_eq!(
            window.scoped_input(&event, now).unwrap(),
            Some(ScopedZoomAction {
                scope: ZoomScope::Pane,
                action: ZoomAction::Steps(0.1),
            })
        );
        assert_eq!(window.resolved(now, 1.0), before);
        assert!(!window.save_pending());
    }

    #[test]
    fn failed_native_reload_keeps_old_typography_and_target() {
        let mut window = WindowTypography::new(native(), None).unwrap();
        let now = Instant::now();
        window
            .controller
            .apply(ZoomAction::SetScale(1.5), 16.0, now)
            .unwrap();
        let before = window.resolved(now, 2.0);
        let mut candidate = native();
        candidate.typography.size = 22.0;
        assert!(
            window
                .reconfigure(candidate, now, 2.0, |_| {
                    bmux_error::bail!("injected raster preparation failure")
                })
                .is_err()
        );
        assert_eq!(window.resolved(now, 2.0), before);
        assert_eq!(window.controller.target_scale(), 1.5);
    }

    #[test]
    fn native_reload_preserves_zoom_and_updates_base_and_spacing() {
        let mut window = WindowTypography::new(native(), None).unwrap();
        let now = Instant::now();
        window
            .controller
            .apply(ZoomAction::SetScale(1.5), 16.0, now)
            .unwrap();
        let mut candidate = native();
        candidate.typography.size = 20.0;
        window.reconfigure(candidate, now, 2.0, |_| Ok(())).unwrap();
        assert_eq!(window.resolved(now, 2.0).font_size, 30.0);
        assert_eq!(window.resolved(now, 2.0).letter_spacing, 0.75);
    }

    #[test]
    fn failed_save_retries_are_bounded_and_do_not_replace_newer_targets() {
        let mut window = WindowTypography::new(native(), None).unwrap();
        let now = Instant::now();
        for _ in 0..3 {
            window.record_save(Err(bmux_error::err!("contended lock")), 1.5, now);
            assert_eq!(window.pending.take().unwrap().1, 1.5);
        }
        window.record_save(Err(bmux_error::err!("contended lock")), 1.5, now);
        assert!(window.pending.is_none());
        window.pending = Some((now, 2.0));
        window.record_save(Err(bmux_error::err!("old failed save")), 1.5, now);
        assert_eq!(window.pending.unwrap().1, 2.0);
        window.record_save(Ok(()), 1.5, now);
        assert_eq!(window.retries, 0);
    }

    #[test]
    fn pending_save_flush_has_a_deadline() {
        let mut window = WindowTypography::new(native(), None).unwrap();
        let (_sender, receiver) = std::sync::mpsc::sync_channel(1);
        window.saving = Some((receiver, 1.5));
        let now = Instant::now();
        // The sender is never used: without a deadline this flush would block
        // forever, so returning at all is the proof.
        window.flush();
        assert!(now.elapsed() < bmux_test_support::wait::HANG_GUARD);
        assert!(window.saving.is_none());
    }

    #[test]
    fn saved_window_target_restores_new_windows_without_mutating_existing_ones() {
        use crate::configuration::{ConfigOptions, SourcePolicy};
        use crate::runtime_paths::BtermPaths;
        let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let configuration = ConfigOptions {
            policy: SourcePolicy::Explicit,
            ..Default::default()
        }
        .capture_selected_with_environment(
            BtermPaths::from_root(root.path().to_path_buf()).unwrap(),
            root.path().to_path_buf(),
            std::collections::BTreeMap::new(),
        )
        .unwrap()
        .resolve()
        .unwrap();
        let store = PreferenceStore::for_configuration(&configuration, "test-view").unwrap();
        let mut first = WindowTypography::new(native(), Some(store.clone())).unwrap();
        let second = WindowTypography::new(native(), Some(store.clone())).unwrap();
        let now = Instant::now();
        assert!(
            first
                .input(
                    &InputEvent::Key(bterm_native_platform::input::KeyEvent {
                        physical: bterm_native_platform::input::PhysicalKey::Code(
                            bmux_frontend_runtime::input::KeyCode::Equal
                        ),
                        location: bmux_frontend_runtime::input::KeyLocation::Standard,
                        unmodified: None,
                        logical: bterm_native_platform::input::LogicalKey::Character("=".into()),
                        phase: bterm_native_platform::input::KeyPhase::Press,
                        modifiers: bterm_native_platform::input::Modifiers {
                            super_key: cfg!(target_os = "macos"),
                            control: !cfg!(target_os = "macos"),
                            shift: !cfg!(target_os = "macos"),
                            ..Default::default()
                        },
                        text: None,
                    }),
                    now
                )
                .unwrap()
        );
        assert_eq!(first.controller.target_scale(), 1.1);
        assert_eq!(second.controller.target_scale(), 1.0);
        // What is saved, not how fast this machine's disk is.
        first.flush_within(bmux_test_support::wait::HANG_GUARD);
        assert_eq!(store.load().unwrap().unwrap().target_scale, 1.1);
        let restored = WindowTypography::new(native(), Some(store)).unwrap();
        assert_eq!(restored.controller.target_scale(), 1.1);
        assert_eq!(second.controller.target_scale(), 1.0);
    }

    #[test]
    fn disabled_remember_never_opens_a_store() {
        let mut settings = native();
        settings.zoom = ZoomConfiguration {
            remember: false,
            ..Default::default()
        };
        let window = WindowTypography::new(settings, None).unwrap();
        assert!(!window.save_pending());
        assert!(window.store.is_none());
    }
}
