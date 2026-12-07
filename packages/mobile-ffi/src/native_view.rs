//! The natively drawn attachment over FFI. `UniFFI` carries everything but the
//! drawing surface: an Android `Surface` becomes an `ANativeWindow` only through
//! JNI, so the app hands it over with `NativeSurfaceBridge.attachSurface`, naming the
//! view by [`NativeTerminalViewFfi::id`].

use std::{
    collections::BTreeMap,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicU64, Ordering},
    },
};

use bmux_frontend_runtime::input::Modifiers;
use bmux_mobile_core::{
    NativeClipboard, NativeKey, NativePointerAction, NativeTerminalView, NativeViewStatus,
};

use crate::{MobileApiFfi, MobileFfiError};

/// Views the JNI surface bridge can reach, by id. Weak: the app's handle owns the view.
fn views() -> &'static Mutex<BTreeMap<u64, Weak<NativeTerminalView>>> {
    static VIEWS: Mutex<BTreeMap<u64, Weak<NativeTerminalView>>> = Mutex::new(BTreeMap::new());
    &VIEWS
}

#[cfg(target_os = "android")]
fn view(id: u64) -> Option<Arc<NativeTerminalView>> {
    let mut views = views().lock().ok()?;
    let view = views.get(&id).and_then(Weak::upgrade);
    if view.is_none() {
        views.remove(&id);
    }
    view
}

/// One natively drawn attachment. Hand it a surface through
/// `NativeSurfaceBridge.attachSurface(id, surface, ...)`.
#[derive(uniffi::Object)]
pub struct NativeTerminalViewFfi {
    id: u64,
    view: Arc<NativeTerminalView>,
}

#[derive(Clone, Copy, Debug, uniffi::Enum)]
pub enum NativeKeyFfi {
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
    Function { number: u8 },
}

// Four independent modifier keys; a record of flags is the clearest FFI shape for them.
#[allow(clippy::struct_excessive_bools)]
#[derive(Clone, Copy, Debug, Default, uniffi::Record)]
pub struct NativeModifiersFfi {
    pub shift: bool,
    pub control: bool,
    pub alt: bool,
    pub meta: bool,
}

/// A touch or mouse event; see `NativeTerminalViewFfi::pointer`.
#[derive(Clone, Copy, Debug, uniffi::Enum)]
pub enum NativePointerActionFfi {
    Press,
    Release,
    Drag,
    /// Physical pixels; positive `y` scrolls toward earlier content.
    Scroll {
        x: f64,
        y: f64,
    },
}

/// A tab on the host.
#[derive(Clone, Debug, uniffi::Record)]
pub struct NativeTabFfi {
    pub id: String,
    pub name: String,
    pub active: bool,
    pub workspace: String,
    /// In this view's own tab bar, not only running on the host.
    pub in_view: bool,
    /// Show it here with `run_action(action)`, switching workspace if needed.
    pub action: String,
}

#[derive(Clone, Debug, uniffi::Enum)]
pub enum NativeViewStatusFfi {
    AwaitingSurface,
    Connecting,
    Attached,
    Ended,
    Failed { message: String },
}

#[derive(Clone, Debug, uniffi::Record)]
pub struct NativeViewSnapshotFfi {
    pub status: NativeViewStatusFfi,
    pub columns: u16,
    pub rows: u16,
    pub frames_drawn: u64,
    pub frames_received: u64,
    /// Whether this view sizes the session yet: false while it only watches.
    pub engaged: bool,
}

const fn to_modifiers(value: NativeModifiersFfi) -> Modifiers {
    Modifiers {
        shift: value.shift,
        control: value.control,
        alt: value.alt,
        super_key: value.meta,
    }
}

#[uniffi::export]
// UniFFI generated bindings pass owned values for Rust String/Record inputs.
#[allow(clippy::needless_pass_by_value)]
impl MobileApiFfi {
    /// A natively drawn attachment to saved host `host` (and `session`, or the
    /// host's default). It connects when the app hands it its first surface.
    ///
    /// # Errors
    ///
    /// Returns an error when the API's state is unavailable.
    pub fn open_native_terminal(
        &self,
        host: String,
        session: Option<String>,
        font_size: f32,
    ) -> Result<Arc<NativeTerminalViewFfi>, MobileFfiError> {
        static NEXT_ID: AtomicU64 = AtomicU64::new(1);
        let view = Arc::new(
            self.inner
                .open_native_terminal(host, session, font_size)
                .map_err(MobileFfiError::from)?,
        );
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        views()
            .lock()
            .map_err(|_| MobileFfiError::InvalidArgument("native views unavailable".into()))?
            .insert(id, Arc::downgrade(&view));
        Ok(Arc::new(NativeTerminalViewFfi { id, view }))
    }
}

#[uniffi::export]
// UniFFI generated bindings pass owned values for Rust String/Record inputs.
#[allow(clippy::needless_pass_by_value)]
impl NativeTerminalViewFfi {
    /// The id `NativeSurfaceBridge.attachSurface` names this view by.
    #[must_use]
    pub const fn id(&self) -> u64 {
        self.id
    }

    /// Draw text at `font_size` logical points (a pinch zoom); returns the size in
    /// effect, clamped to a readable range.
    ///
    /// # Errors
    ///
    /// Returns renderer failures.
    pub fn set_font_size(&self, font_size: f32) -> Result<f32, MobileFfiError> {
        self.view
            .set_font_size(font_size)
            .map_err(MobileFfiError::from)
    }

    /// Run a bmux action in this view, as a keybinding would
    /// (`plugin:bmux.tabs:switch-tab ID`, `plugin:bmux.tabs:new-tab`, ...).
    ///
    /// # Errors
    ///
    /// Returns an error when the attachment is not running or refuses it.
    pub fn run_action(&self, action: String) -> Result<(), MobileFfiError> {
        self.view.run_action(&action).map_err(MobileFfiError::from)
    }

    /// Every tab on the host, in workspace order. Blocks on the network: call it
    /// off the main thread.
    ///
    /// # Errors
    ///
    /// Returns an error when the host is unreachable or the catalog fails.
    pub fn list_tabs(&self) -> Result<Vec<NativeTabFfi>, MobileFfiError> {
        self.view
            .list_tabs()
            .map(|tabs| {
                tabs.into_iter()
                    .map(|tab| NativeTabFfi {
                        id: tab.id,
                        name: tab.name,
                        active: tab.active,
                        workspace: tab.workspace,
                        in_view: tab.in_view,
                        action: tab.action,
                    })
                    .collect()
            })
            .map_err(MobileFfiError::from)
    }

    /// Copy and paste through the app's clipboard. Takes effect when the
    /// attachment starts, with the first surface.
    pub fn set_clipboard(&self, clipboard: Arc<dyn NativeClipboardFfi>) {
        self.view
            .set_clipboard(Arc::new(ForeignClipboard(clipboard)));
    }

    /// Paste the clipboard into the session.
    ///
    /// # Errors
    ///
    /// Returns an error when the attachment is not running.
    pub fn paste(&self) -> Result<(), MobileFfiError> {
        self.view.paste().map_err(MobileFfiError::from)
    }

    /// Call this device `label` (its name) in other clients' "sized by" hints.
    /// Takes effect when the attachment starts, with the first surface.
    pub fn set_label(&self, label: String) {
        self.view.set_label(&label);
    }

    /// The surface changed size.
    ///
    /// # Errors
    ///
    /// Returns an error when there is no surface or the attachment is gone.
    pub fn resize_surface(&self, width: u32, height: u32) -> Result<(), MobileFfiError> {
        self.view
            .resize_surface(width, height)
            .map_err(MobileFfiError::from)
    }

    /// Stop drawing before the platform destroys the surface.
    pub fn detach_surface(&self) {
        self.view.detach_surface();
    }

    /// Committed text from the keyboard, a paste, or the IME.
    ///
    /// # Errors
    ///
    /// Returns an error when the attachment is not running.
    pub fn send_text(&self, text: String) -> Result<(), MobileFfiError> {
        self.view.send_text(&text).map_err(MobileFfiError::from)
    }

    /// A named key with modifiers.
    ///
    /// # Errors
    ///
    /// Returns an error when the attachment is not running.
    pub fn send_key(
        &self,
        key: NativeKeyFfi,
        modifiers: NativeModifiersFfi,
    ) -> Result<(), MobileFfiError> {
        let key = match key {
            NativeKeyFfi::Enter => NativeKey::Enter,
            NativeKeyFfi::Tab => NativeKey::Tab,
            NativeKeyFfi::Backspace => NativeKey::Backspace,
            NativeKeyFfi::Delete => NativeKey::Delete,
            NativeKeyFfi::Escape => NativeKey::Escape,
            NativeKeyFfi::Up => NativeKey::Up,
            NativeKeyFfi::Down => NativeKey::Down,
            NativeKeyFfi::Left => NativeKey::Left,
            NativeKeyFfi::Right => NativeKey::Right,
            NativeKeyFfi::Home => NativeKey::Home,
            NativeKeyFfi::End => NativeKey::End,
            NativeKeyFfi::PageUp => NativeKey::PageUp,
            NativeKeyFfi::PageDown => NativeKey::PageDown,
            NativeKeyFfi::Insert => NativeKey::Insert,
            NativeKeyFfi::Function { number } => NativeKey::Function(number),
        };
        self.view
            .send_key(key, to_modifiers(modifiers))
            .map_err(MobileFfiError::from)
    }

    /// A character key with modifiers held (Ctrl+C).
    ///
    /// # Errors
    ///
    /// Returns an error when the attachment is not running.
    pub fn send_character(
        &self,
        character: String,
        modifiers: NativeModifiersFfi,
    ) -> Result<(), MobileFfiError> {
        self.view
            .send_character(&character, to_modifiers(modifiers))
            .map_err(MobileFfiError::from)
    }

    /// A touch or mouse event at physical pixel `(x, y)` of the surface.
    ///
    /// # Errors
    ///
    /// Returns an error when the attachment is not running.
    pub fn pointer(
        &self,
        x: f64,
        y: f64,
        action: NativePointerActionFfi,
    ) -> Result<(), MobileFfiError> {
        let action = match action {
            NativePointerActionFfi::Press => NativePointerAction::Press,
            NativePointerActionFfi::Release => NativePointerAction::Release,
            NativePointerActionFfi::Drag => NativePointerAction::Drag,
            NativePointerActionFfi::Scroll { x, y } => NativePointerAction::Scroll { x, y },
        };
        self.view
            .pointer(x, y, action)
            .map_err(MobileFfiError::from)
    }

    /// The web or mail link drawn at physical pixel `(x, y)`, if any.
    #[must_use]
    pub fn link_at(&self, x: f64, y: f64) -> Option<String> {
        self.view.link_at(x, y)
    }

    /// The newest frame's rows as text, for diagnostics and tests.
    #[must_use]
    pub fn screen_text(&self) -> Vec<String> {
        self.view.screen_text()
    }

    /// Where the view is.
    #[must_use]
    pub fn snapshot(&self) -> NativeViewSnapshotFfi {
        let snapshot = self.view.snapshot();
        NativeViewSnapshotFfi {
            status: match snapshot.status {
                NativeViewStatus::AwaitingSurface => NativeViewStatusFfi::AwaitingSurface,
                NativeViewStatus::Connecting => NativeViewStatusFfi::Connecting,
                NativeViewStatus::Attached => NativeViewStatusFfi::Attached,
                NativeViewStatus::Ended => NativeViewStatusFfi::Ended,
                NativeViewStatus::Failed(message) => NativeViewStatusFfi::Failed { message },
            },
            columns: snapshot.columns,
            rows: snapshot.rows,
            frames_drawn: snapshot.frames_drawn,
            frames_received: snapshot.frames_received,
            engaged: snapshot.engaged,
        }
    }

    /// Detach and wait for the attachment to end. (Not `close`: `UniFFI`'s own
    /// `close` frees the object.)
    pub fn detach(&self) {
        self.view.close();
        if let Ok(mut views) = views().lock() {
            views.remove(&self.id);
        }
    }
}

/// The platform clipboard, implemented by the app (Android's `ClipboardManager`).
#[uniffi::export(with_foreign)]
pub trait NativeClipboardFfi: Send + Sync {
    /// Put `text` on the clipboard; false when the platform refused.
    fn write_text(&self, text: String) -> bool;
    /// The clipboard's text, if it holds any.
    fn read_text(&self) -> Option<String>;
}

struct ForeignClipboard(Arc<dyn NativeClipboardFfi>);

impl NativeClipboard for ForeignClipboard {
    fn write_text(&self, text: String) -> Result<(), String> {
        if self.0.write_text(text) {
            Ok(())
        } else {
            Err("the clipboard refused the copy".into())
        }
    }

    fn read_text(&self) -> Result<Option<String>, String> {
        Ok(self.0.read_text())
    }
}

/// The last surface hand-over failure, for the app to show.
fn last_surface_error() -> &'static Mutex<Option<String>> {
    static ERROR: Mutex<Option<String>> = Mutex::new(None);
    &ERROR
}

/// Why the last `NativeSurfaceBridge.attachSurface` failed, if it did.
#[uniffi::export]
#[must_use]
pub fn take_native_surface_error() -> Option<String> {
    last_surface_error().lock().ok()?.take()
}

#[cfg(target_os = "android")]
mod android {
    //! `io.bmux.android.terminal.NativeSurfaceBridge`'s native half.

    use std::{ffi::c_void, ptr::NonNull};

    use bmux_mobile_core::NativeSurface;
    use raw_window_handle::{
        AndroidDisplayHandle, AndroidNdkWindowHandle, DisplayHandle, HandleError, HasDisplayHandle,
        HasWindowHandle, RawDisplayHandle, RawWindowHandle, WindowHandle,
    };

    #[link(name = "android")]
    unsafe extern "C" {
        fn ANativeWindow_fromSurface(env: *mut c_void, surface: *mut c_void) -> *mut c_void;
        fn ANativeWindow_release(window: *mut c_void);
    }

    /// An `ANativeWindow` reference, released when the renderer drops it.
    struct AndroidWindow(NonNull<c_void>);

    // SAFETY: an ANativeWindow is reference counted and usable from any thread;
    // this wrapper only hands out its pointer and releases its one reference.
    unsafe impl Send for AndroidWindow {}
    // SAFETY: as above; shared access never mutates the wrapper.
    unsafe impl Sync for AndroidWindow {}

    impl HasWindowHandle for AndroidWindow {
        fn window_handle(&self) -> Result<WindowHandle<'_>, HandleError> {
            let raw = RawWindowHandle::AndroidNdk(AndroidNdkWindowHandle::new(self.0));
            // SAFETY: the window stays valid while this wrapper holds its reference.
            Ok(unsafe { WindowHandle::borrow_raw(raw) })
        }
    }

    impl HasDisplayHandle for AndroidWindow {
        fn display_handle(&self) -> Result<DisplayHandle<'_>, HandleError> {
            let raw = RawDisplayHandle::Android(AndroidDisplayHandle::new());
            // SAFETY: Android's display handle carries no pointer.
            Ok(unsafe { DisplayHandle::borrow_raw(raw) })
        }
    }

    impl Drop for AndroidWindow {
        fn drop(&mut self) {
            // SAFETY: releases the reference ANativeWindow_fromSurface acquired.
            unsafe { ANativeWindow_release(self.0.as_ptr()) };
        }
    }

    /// `NativeSurfaceBridge.attachSurface(viewId: Long, surface: Surface, width: Int,
    /// height: Int, scale: Float): Boolean`. False means see `takeNativeSurfaceError`.
    ///
    /// # Safety
    /// Called by the JVM with a valid `JNIEnv` and a live `android.view.Surface`.
    #[unsafe(no_mangle)]
    pub unsafe extern "system" fn Java_io_bmux_android_terminal_NativeSurfaceBridge_attachSurface(
        env: *mut c_void,
        _class: *mut c_void,
        view_id: i64,
        surface: *mut c_void,
        width: i32,
        height: i32,
        scale: f32,
    ) -> u8 {
        let fail = |message: String| {
            if let Ok(mut error) = super::last_surface_error().lock() {
                *error = Some(message);
            }
            0
        };
        let Some(view) = u64::try_from(view_id).ok().and_then(super::view) else {
            return fail(format!("no native terminal view {view_id}"));
        };
        // SAFETY: the JVM passes a valid env and Surface for this call.
        let Some(window) = NonNull::new(unsafe { ANativeWindow_fromSurface(env, surface) }) else {
            return fail("the surface has no native window".into());
        };
        let surface = NativeSurface {
            target: std::sync::Arc::new(AndroidWindow(window)),
            width: u32::try_from(width).unwrap_or(0),
            height: u32::try_from(height).unwrap_or(0),
            scale,
        };
        match view.attach_surface(surface) {
            Ok(()) => 1,
            Err(error) => fail(error.to_string()),
        }
    }
}
