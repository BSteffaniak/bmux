//! The shaders a theme asks windows to draw: `[plugins."bmux.shaders"]`.
//!
//! They go to the view's own client, which may be a window that draws shaders. It knows them
//! and checks their values; clients that draw none are sent them too and leave them alone.

use std::collections::BTreeMap;

use bmux_shaders_plugin_api::shaders_theme_v1::{ThemeShader, ThemeShaders};
use bmux_shaders_plugin_api::shaders_types::{Animation, AnimationMode};
use serde::Deserialize;

/// The extension's name among a theme's plugins.
pub const EXTENSION: &str = "bmux.shaders";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Extension {
    #[serde(default)]
    stack: Vec<Shader>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Shader {
    #[serde(rename = "shader")]
    name: String,
    target: Option<String>,
    preset: Option<String>,
    #[serde(default)]
    params: BTreeMap<String, bmux_toml::Value>,
    #[serde(default)]
    animation: Motion,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Motion {
    mode: Option<Mode>,
    fps: Option<f64>,
    settle_ms: Option<u32>,
    settle_after_idle_ms: Option<u32>,
    pause_unfocused: Option<bool>,
    battery_fps: Option<f64>,
    #[serde(rename = "reduce_motion")]
    reduce: Option<bool>,
    max_flicker_hz: Option<f64>,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum Mode {
    Static,
    OnChange,
    Animated,
}

/// What a theme with these plugin extensions asks for. One that cannot be read asks for none:
/// the rest of the theme still counts.
pub fn of_theme(plugins: &BTreeMap<String, bmux_toml::Value>) -> ThemeShaders {
    let Some(extension) = plugins.get(EXTENSION) else {
        return ThemeShaders::default();
    };
    read(extension).unwrap_or_else(|error| {
        switchy_log::warn!(%error, "the theme's shaders are left out");
        ThemeShaders::default()
    })
}

pub fn read(extension: &bmux_toml::Value) -> Result<ThemeShaders, String> {
    let extension: Extension =
        bmux_toml::from_value(extension.clone()).map_err(|error| error.to_string())?;
    let stack = extension
        .stack
        .into_iter()
        .map(|shader| ThemeShader {
            shader: shader.name,
            target: shader.target,
            preset: shader.preset,
            params: shader
                .params
                .into_iter()
                .map(|(name, value)| (name, written(&value)))
                .collect(),
            animation: Animation {
                mode: shader.animation.mode.map(|mode| match mode {
                    Mode::Static => AnimationMode::Static,
                    Mode::OnChange => AnimationMode::OnChange,
                    Mode::Animated => AnimationMode::Animated,
                }),
                fps: shader.animation.fps,
                settle_ms: shader.animation.settle_ms,
                settle_after_idle_ms: shader.animation.settle_after_idle_ms,
                pause_unfocused: shader.animation.pause_unfocused,
                battery_fps: shader.animation.battery_fps,
                reduce_motion: shader.animation.reduce,
                max_flicker_hz: shader.animation.max_flicker_hz,
            },
        })
        .collect();
    Ok(ThemeShaders { stack })
}

/// A value as a command line has it: text without its quotes.
fn written(value: &bmux_toml::Value) -> String {
    value
        .as_str()
        .map_or_else(|| value.to_string(), str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn theme(text: &str) -> BTreeMap<String, bmux_toml::Value> {
        [(EXTENSION.to_owned(), bmux_toml::from_str(text).unwrap())].into()
    }

    #[test]
    fn a_theme_names_shaders_with_values() {
        let shaders = of_theme(&theme(
            r##"
            [[stack]]
            shader = "crt"
            preset = "amber"
            params = { curvature = 0.1, tint = "#ffb000", glow = true, offset = [0.0, 1.5] }
            animation = { mode = "on-change", fps = 24.0 }
            "##,
        ));
        let shader = &shaders.stack[0];
        assert_eq!(shader.params["curvature"], "0.1");
        assert_eq!(shader.params["tint"], "#ffb000");
        assert_eq!(shader.params["glow"], "true");
        assert_eq!(shader.params["offset"], "[0.0, 1.5]");
        assert_eq!(shader.animation.mode, Some(AnimationMode::OnChange));
        assert_eq!(of_theme(&BTreeMap::new()), ThemeShaders::default());
        assert_eq!(of_theme(&theme("stak = 1")), ThemeShaders::default());
    }
}
