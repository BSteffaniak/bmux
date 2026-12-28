//! `[bterm.shaders]`.

use std::collections::BTreeMap;

use bmux_render_shaders::{AnimationOverride, Preset, RawValue, StackEntry};
use serde::{Deserialize, Serialize};

/// Settings for one shader wherever it is used.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ShaderSettings {
    /// One of the shader's own presets.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preset: Option<String>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub params: BTreeMap<String, RawValue>,
    pub animation: AnimationOverride,
}

/// Shaders drawn over the window and its panes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ShaderConfiguration {
    /// Off draws no shader, whoever asks for one.
    pub enabled: bool,
    /// What is drawn, in this order; panes before the window.
    pub stack: Vec<StackEntry>,
    /// Also draw the shaders that the theme asks for, below the stack.
    pub from_theme: bool,
    /// Stacks to switch to by name.
    pub presets: BTreeMap<String, Preset>,
    /// Settings of single shaders, by name, below what the stack says.
    pub shader: BTreeMap<String, ShaderSettings>,
    /// How every shader moves, below what is said for single ones.
    pub animation: AnimationOverride,
    /// GPU milliseconds a frame that one shader may take. One that takes longer for
    /// `budget_frames` frames in a row is switched off until it changes. 0 is no limit.
    pub budget_ms: f32,
    pub budget_frames: u32,
    /// Draw shaders of more than one pass also where the processor does the work of the GPU.
    pub on_software: bool,
}

impl Default for ShaderConfiguration {
    fn default() -> Self {
        Self {
            enabled: true,
            stack: Vec::new(),
            from_theme: true,
            presets: BTreeMap::new(),
            shader: BTreeMap::new(),
            animation: AnimationOverride::default(),
            budget_ms: 12.0,
            budget_frames: 90,
            on_software: false,
        }
    }
}

impl ShaderConfiguration {
    /// What is wrong with it. Values of parameters are checked with their shader.
    #[must_use]
    pub fn problems(&self) -> Vec<String> {
        let mut problems = Vec::new();
        let mut check = |place: String, animation: &AnimationOverride| {
            for problem in animation.problems() {
                problems.push(format!("{place}.animation: {problem}"));
            }
        };
        check("bterm.shaders".into(), &self.animation);
        for (name, settings) in &self.shader {
            check(format!("bterm.shaders.shader.{name}"), &settings.animation);
        }
        let stacks = std::iter::once(("bterm.shaders.stack".to_owned(), &self.stack)).chain(
            self.presets
                .iter()
                .map(|(name, preset)| (format!("bterm.shaders.presets.{name}"), &preset.stack)),
        );
        for (place, stack) in stacks {
            for (index, entry) in stack.iter().enumerate() {
                check(format!("{place}[{index}]"), &entry.animation);
            }
        }
        if !(self.budget_ms >= 0.0 && self.budget_ms.is_finite()) {
            problems.push("bterm.shaders.budget_ms is not 0 or more".into());
        }
        problems
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_reads_as_documented_and_refuses_nonsense() {
        let configuration: ShaderConfiguration = bmux_toml::from_str(
            r#"
            budget_ms = 4.0
            [[stack]]
            shader = "crt"
            preset = "amber"
            [[stack]]
            shader = "focus-dim"
            target = "unfocused-panes"
            [presets.calm]
            stack = [{ shader = "vignette" }]
            [shader.crt]
            params = { curvature = 0.0 }
            animation = { fps = 20 }
            [animation]
            pause_unfocused = false
        "#,
        )
        .unwrap();
        assert!(configuration.enabled && configuration.from_theme);
        assert_eq!(configuration.stack.len(), 2);
        assert_eq!(configuration.presets["calm"].stack[0].shader, "vignette");
        assert_eq!(configuration.problems(), [""; 0]);
        assert!(bmux_toml::from_str::<ShaderConfiguration>("stak = []").is_err());
        let wrong: ShaderConfiguration =
            bmux_toml::from_str("budget_ms = -1.0\nanimation = { fps = -3.0 }").unwrap();
        assert_eq!(wrong.problems().len(), 2, "{:?}", wrong.problems());
    }
}
