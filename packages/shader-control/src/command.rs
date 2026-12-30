//! What can be asked of a window's shaders while it runs.

use std::collections::BTreeMap;

use bmux_render_shaders::{AnimationOverride, RawValue, TargetSelector};

use crate::Answer;

/// A change to what a window draws. It lasts until the window closes or [`Command::Reset`].
///
/// Where a command names a shader without a target, it means every entry of that shader.
#[derive(Debug, Clone, PartialEq)]
pub enum Command {
    /// Draws a shader, adding it to the stack if it is not there.
    Enable {
        shader: String,
        target: Option<TargetSelector>,
    },
    Disable {
        shader: String,
        target: Option<TargetSelector>,
    },
    Toggle {
        shader: String,
        target: Option<TargetSelector>,
    },
    /// Draws an entry over something else.
    Retarget {
        shader: String,
        from: Option<TargetSelector>,
        to: TargetSelector,
    },
    /// Moves an entry one place up (drawn later) or down.
    Move {
        shader: String,
        target: Option<TargetSelector>,
        later: bool,
    },
    /// Changes parameters. `None` takes a value back to what the configuration says.
    Set {
        shader: String,
        target: Option<TargetSelector>,
        values: BTreeMap<String, Option<RawValue>>,
    },
    /// Takes one of the shader's own presets, forgetting values set before.
    ShaderPreset {
        shader: String,
        target: Option<TargetSelector>,
        preset: Option<String>,
    },
    Animation {
        shader: String,
        target: Option<TargetSelector>,
        animation: AnimationOverride,
    },
    /// Switches all shaders on or off, keeping the stack.
    All {
        /// `None` is whichever it is not now.
        on: Option<bool>,
    },
    /// Takes a named stack instead of the configured one.
    Preset { name: String },
    /// Takes the named stack after the current one, and after the last none.
    NextPreset,
    /// Says what to do with a shader whose frames come late here. `None` is to ask again.
    Answer {
        shader: String,
        target: Option<TargetSelector>,
        answer: Option<Answer>,
    },
    /// Forgets every change made while running.
    Reset,
}

/// Why a command was not carried out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandError {
    /// No entry of the stack is this shader on this target.
    NotInStack(String),
    NoSuchShader(String),
    NoSuchPreset(String),
    /// The shader cannot be drawn over this.
    WrongTarget(String, TargetSelector),
    /// Values that cannot be used, and why.
    Values(Vec<String>),
}

impl std::fmt::Display for CommandError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotInStack(shader) => {
                write!(formatter, "{shader} is not in the stack; enable it first")
            }
            Self::NoSuchShader(shader) => write!(formatter, "there is no shader {shader}"),
            Self::NoSuchPreset(preset) => write!(formatter, "there is no preset {preset}"),
            Self::WrongTarget(shader, target) => {
                write!(formatter, "{shader} cannot be drawn over {target}")
            }
            Self::Values(problems) => formatter.write_str(&problems.join("; ")),
        }
    }
}

impl std::error::Error for CommandError {}
