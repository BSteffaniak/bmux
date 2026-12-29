//! Which shaders are drawn, over what and in which order: the part of a configuration that is
//! the same whoever writes it, a user, a theme or a saved preset.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::{AnimationOverride, RawValue, TargetKind};

/// What a stack entry is drawn over.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Default)]
pub enum TargetSelector {
    /// The whole window, after the panes' shaders.
    #[default]
    Window,
    AllPanes,
    FocusedPane,
    UnfocusedPanes,
    /// One pane, by whatever identifies panes to the window: `pane:NAME`.
    Pane(String),
}

impl TargetSelector {
    /// The kind a shader must support to be drawn here.
    #[must_use]
    pub const fn kind(&self) -> TargetKind {
        match self {
            Self::Window => TargetKind::Window,
            _ => TargetKind::Pane,
        }
    }
}

impl std::fmt::Display for TargetSelector {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Window => formatter.write_str("window"),
            Self::AllPanes => formatter.write_str("all-panes"),
            Self::FocusedPane => formatter.write_str("focused-pane"),
            Self::UnfocusedPanes => formatter.write_str("unfocused-panes"),
            Self::Pane(pane) => write!(formatter, "pane:{pane}"),
        }
    }
}

impl std::str::FromStr for TargetSelector {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, String> {
        Ok(match text {
            "window" => Self::Window,
            "all-panes" => Self::AllPanes,
            "focused-pane" => Self::FocusedPane,
            "unfocused-panes" => Self::UnfocusedPanes,
            _ => match text.strip_prefix("pane:") {
                Some(pane) if !pane.is_empty() => Self::Pane(pane.to_owned()),
                _ => {
                    return Err(format!(
                        "`{text}` is no target; there are window, all-panes, focused-pane, \
                         unfocused-panes and pane:NAME"
                    ));
                }
            },
        })
    }
}

impl Serialize for TargetSelector {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for TargetSelector {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer)?
            .parse()
            .map_err(serde::de::Error::custom)
    }
}

const fn yes() -> bool {
    true
}

/// One shader of a stack.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StackEntry {
    /// A built-in shader, one from a shader directory or a plugin (`PLUGIN-ID/NAME` where its
    /// name alone means another one), or a path.
    pub shader: String,
    #[serde(default)]
    pub target: TargetSelector,
    #[serde(default = "yes")]
    pub enabled: bool,
    /// One of the shader's own presets, below `params`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preset: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub params: BTreeMap<String, RawValue>,
    #[serde(default)]
    pub animation: AnimationOverride,
}

impl StackEntry {
    #[must_use]
    pub fn new(shader: impl Into<String>, target: TargetSelector) -> Self {
        Self {
            shader: shader.into(),
            target,
            enabled: true,
            preset: None,
            params: BTreeMap::new(),
            animation: AnimationOverride::default(),
        }
    }
}

/// A named stack.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Preset {
    #[serde(default)]
    pub about: String,
    pub stack: Vec<StackEntry>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stack_reads_and_writes_the_same() {
        let text = r##"
            about = "Old"
            [[stack]]
            shader = "crt"
            preset = "amber"
            params = { curvature = 0.1, tint = "#ffb000" }
            animation = { mode = "animated", fps = 24.0 }
            [[stack]]
            shader = "~/dim.glsl"
            target = "unfocused-panes"
            enabled = false
        "##;
        let preset: Preset = bmux_toml::from_str(text).unwrap();
        assert_eq!(preset.stack[0].target, TargetSelector::Window);
        assert!(preset.stack[0].enabled && !preset.stack[1].enabled);
        let again = bmux_toml::to_string(&preset).unwrap();
        assert_eq!(bmux_toml::from_str::<Preset>(&again).unwrap(), preset);
        let wrong = bmux_toml::from_str::<Preset>("[[stack]]\nshader='a'\ntarget='pane:'");
        assert!(wrong.unwrap_err().to_string().contains("focused-pane"));
    }
}
