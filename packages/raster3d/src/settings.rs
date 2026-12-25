//! Where a program's settings come from when it names none itself.

use std::sync::OnceLock;

use bmux_render_policy::Settings;

static SETTINGS: OnceLock<Settings> = OnceLock::new();

/// Take `settings` for every view of this process whose program gives it none, instead of
/// reading the user's configuration.
///
/// A program gives a view its own with
/// [`Raster3dBuilder::settings`](crate::Raster3dBuilder::settings). Answers whether they were taken: only the first are, and none once a
/// view has been drawn for a display.
pub fn install_settings(settings: Settings) -> bool {
    SETTINGS.set(settings).is_ok()
}

/// The process's settings.
pub fn current() -> &'static Settings {
    SETTINGS.get_or_init(from_user)
}

#[cfg(feature = "user-config")]
fn from_user() -> Settings {
    let config = bmux_config::BmuxConfig::load().unwrap_or_else(|error| {
        switchy_log::warn!("3D scenes use default settings, as the configuration failed: {error}");
        bmux_config::BmuxConfig::default()
    });
    let consumer = bmux_render_policy::Consumer::Raster3d;
    config.rendering.settings(consumer)
}

#[cfg(not(feature = "user-config"))]
fn from_user() -> Settings {
    Settings::default()
}
