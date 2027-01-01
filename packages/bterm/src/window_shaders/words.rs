//! Between what the shaders plugin's messages say and what the window decides with.

use std::collections::BTreeMap;

use bmux_render_shaders::{
    AnimationMode, AnimationOverride, ParameterKind, RawValue, ShaderPackage, StackEntry,
    TargetKind, TargetSelector,
};
use bmux_shader_control::{Answer, Chosen, Command, Control, Entry, Place};
use bmux_shaders_plugin_api::shaders_late_types::{Given, LookAnswer, SlowAnswer};
use bmux_shaders_plugin_api::{
    shaders_chosen_v1 as choice, shaders_theme_v1 as theme, shaders_types as wire,
};

/// What a command asks of the window.
#[derive(Debug, Clone, PartialEq)]
pub enum Order {
    Do(Command),
    Save(String),
}

fn target(text: Option<&str>) -> Result<Option<TargetSelector>, String> {
    text.map(str::parse).transpose()
}

#[allow(clippy::cast_possible_truncation)] // Rates, which need no more precision.
fn animation_override(wire: &wire::Animation) -> AnimationOverride {
    let narrow = |rate: Option<f64>| rate.map(|rate| rate as f32);
    AnimationOverride {
        mode: wire.mode.as_ref().map(|mode| match mode {
            wire::AnimationMode::Static => AnimationMode::Static,
            wire::AnimationMode::OnChange => AnimationMode::OnChange,
            wire::AnimationMode::Animated => AnimationMode::Animated,
        }),
        fps: narrow(wire.fps),
        settle_ms: wire.settle_ms,
        settle_after_idle_ms: wire.settle_after_idle_ms,
        pause_unfocused: wire.pause_unfocused,
        battery_fps: narrow(wire.battery_fps),
        reduce_motion: wire.reduce_motion,
        max_flicker_hz: narrow(wire.max_flicker_hz),
        fade_ms: None,
    }
}

/// Reads a command.
///
/// # Errors
/// A target is not one.
pub fn order(command: &wire::ShaderCommand) -> Result<Order, String> {
    use wire::ShaderCommand as Wire;
    Ok(Order::Do(match command {
        Wire::Enable { shader, target: at } => Command::Enable {
            shader: shader.clone(),
            target: target(at.as_deref())?,
        },
        Wire::Disable { shader, target: at } => Command::Disable {
            shader: shader.clone(),
            target: target(at.as_deref())?,
        },
        Wire::Toggle { shader, target: at } => Command::Toggle {
            shader: shader.clone(),
            target: target(at.as_deref())?,
        },
        Wire::Retarget { shader, from, to } => Command::Retarget {
            shader: shader.clone(),
            from: target(from.as_deref())?,
            to: to.parse()?,
        },
        Wire::MoveEntry {
            shader,
            target: at,
            later,
        } => Command::Move {
            shader: shader.clone(),
            target: target(at.as_deref())?,
            later: *later,
        },
        Wire::Set {
            shader,
            target: at,
            values,
        } => Command::Set {
            shader: shader.clone(),
            target: target(at.as_deref())?,
            values: values
                .iter()
                .map(|value| {
                    (
                        value.name.clone(),
                        value.value.as_deref().map(RawValue::parse),
                    )
                })
                .collect(),
        },
        Wire::ShaderPreset {
            shader,
            target: at,
            preset,
        } => Command::ShaderPreset {
            shader: shader.clone(),
            target: target(at.as_deref())?,
            preset: preset.clone(),
        },
        Wire::Animate {
            shader,
            target: at,
            animation,
        } => Command::Animation {
            shader: shader.clone(),
            target: target(at.as_deref())?,
            animation: animation_override(animation),
        },
        Wire::All { on } => Command::All { on: *on },
        Wire::Preset { name } => Command::Preset { name: name.clone() },
        Wire::NextPreset => Command::NextPreset,
        Wire::SavePreset { name } => return Ok(Order::Save(name.clone())),
        Wire::Reset => Command::Reset,
    }))
}

/// What is to be done with a look whose frames come late.
pub fn answer(given: &Given) -> Result<Command, String> {
    Ok(Command::Answer {
        shader: given.shader.clone(),
        target: target(given.target.as_deref())?,
        answer: match given.answer {
            SlowAnswer::Ask => None,
            SlowAnswer::Lighter => Some(Answer::Lighter),
            SlowAnswer::Keep => Some(Answer::Keep),
            // The control knows which choice that is for.
            SlowAnswer::Off => Some(Answer::Off { chosen_at: 0 }),
        },
    })
}

/// What was answered for the entries of the stack.
pub fn answers(control: &Control) -> Vec<LookAnswer> {
    let said = |entry: &Entry| {
        Some(LookAnswer {
            key: entry.key.clone(),
            answer: match entry.answer.as_ref()? {
                Answer::Lighter => SlowAnswer::Lighter,
                Answer::Keep => SlowAnswer::Keep,
                Answer::Off { .. } => SlowAnswer::Off,
            },
        })
    };
    control.entries().iter().filter_map(said).collect()
}

/// One shader of a stack; none when it is for something that is no target.
fn stack_entry(shader: &theme::ThemeShader) -> Option<StackEntry> {
    let target = target(shader.target.as_deref())
        .inspect_err(|error| eprintln!("bterm: the look's {}: {error}", shader.shader))
        .ok()?;
    Some(StackEntry {
        preset: shader.preset.clone(),
        params: values(shader),
        animation: animation_override(&shader.animation),
        ..StackEntry::new(shader.shader.clone(), target.unwrap_or_default())
    })
}

/// The values one shader of a look asks for.
pub fn values(shader: &theme::ThemeShader) -> BTreeMap<String, RawValue> {
    let values = shader.params.iter();
    values
        .map(|(name, value)| (name.clone(), RawValue::parse(value)))
        .collect()
}

/// Whether one shader of a look is for all of the window, or for what `package` is made for when
/// it does not say.
pub fn is_for_window(shader: &theme::ThemeShader, package: &ShaderPackage) -> bool {
    match target(shader.target.as_deref()) {
        Ok(None) => package.manifest.targets.contains(&TargetKind::Window),
        Ok(Some(target)) => target == TargetSelector::Window,
        Err(_) => false,
    }
}

/// The stack a theme asks for.
pub fn theme_stack(theme: &theme::ThemeShaders) -> Vec<StackEntry> {
    theme.stack.iter().filter_map(stack_entry).collect()
}

/// The stack somebody chose for this window, if one did.
pub fn chosen(choice: &choice::Choice) -> Option<Chosen> {
    let chosen = choice.chosen.as_ref()?;
    let stack = chosen.stack.iter().filter_map(|one| {
        Some(StackEntry {
            enabled: one.enabled,
            ..stack_entry(&one.shader)?
        })
    });
    Some(Chosen {
        on: chosen.on,
        stack: stack.collect(),
        at: chosen.chosen_at,
    })
}

/// What an entry does right now, which the stack does not say.
#[derive(Debug, Clone, Default)]
pub struct Doing {
    pub active: bool,
    pub moving: bool,
    /// Milliseconds of GPU time for each pass, over all panes.
    pub cost: Vec<f32>,
    /// Why it cannot be drawn on this device.
    pub refused: Option<String>,
}

fn animation(policy: &bmux_render_shaders::Animation) -> wire::Animation {
    wire::Animation {
        mode: Some(match policy.mode {
            AnimationMode::Static => wire::AnimationMode::Static,
            AnimationMode::OnChange => wire::AnimationMode::OnChange,
            AnimationMode::Animated => wire::AnimationMode::Animated,
        }),
        fps: Some(policy.fps.into()),
        settle_ms: Some(policy.settle_ms),
        settle_after_idle_ms: Some(policy.settle_after_idle_ms),
        pause_unfocused: Some(policy.pause_unfocused),
        battery_fps: Some(policy.battery_fps.into()),
        reduce_motion: Some(policy.reduce_motion),
        max_flicker_hz: Some(policy.max_flicker_hz.into()),
    }
}

fn parameters(entry: &Entry) -> Vec<wire::Parameter> {
    let Some(package) = &entry.package else {
        return Vec::new();
    };
    let list = &package.manifest.parameters;
    // Where taking a value back leads, as far as the shader's own preset goes.
    let (plain, _) = package.values(entry.preset.as_deref(), &BTreeMap::new(), false);
    list.iter()
        .enumerate()
        .map(|(index, parameter)| {
            let write = |values: &bmux_render_shaders::ParameterValues| {
                values
                    .get(index)
                    .map(|value| parameter.kind.write(value).to_string())
                    .unwrap_or_default()
            };
            let (kind, [min, max, step], choices) = match &parameter.kind {
                ParameterKind::Float { min, max, step } => (
                    wire::ParameterKind::Float,
                    [*min, *max, *step].map(f64::from),
                    Vec::new(),
                ),
                ParameterKind::Int { min, max, step } => (
                    wire::ParameterKind::Int,
                    [*min, *max, *step].map(f64::from),
                    Vec::new(),
                ),
                ParameterKind::Bool => (wire::ParameterKind::Bool, [0.0; 3], Vec::new()),
                ParameterKind::Color => (wire::ParameterKind::Color, [0.0; 3], Vec::new()),
                ParameterKind::Vec2 { min, max } => (
                    wire::ParameterKind::Vec2,
                    [f64::from(*min), f64::from(*max), 0.0],
                    Vec::new(),
                ),
                ParameterKind::Vec3 { min, max } => (
                    wire::ParameterKind::Vec3,
                    [f64::from(*min), f64::from(*max), 0.0],
                    Vec::new(),
                ),
                ParameterKind::Vec4 { min, max } => (
                    wire::ParameterKind::Vec4,
                    [f64::from(*min), f64::from(*max), 0.0],
                    Vec::new(),
                ),
                ParameterKind::Choice { choices } => {
                    (wire::ParameterKind::Choice, [0.0; 3], choices.clone())
                }
            };
            wire::Parameter {
                name: parameter.name.clone(),
                label: parameter.label.clone(),
                about: parameter.about.clone(),
                group: parameter.group.clone(),
                unit: parameter.unit.clone(),
                kind,
                min,
                max,
                step,
                choices,
                value: write(&entry.values),
                default_value: write(&plain),
            }
        })
        .collect()
}

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Positive and small.
fn microseconds(ms: f32) -> u32 {
    // Tens of them: less is noise, which would make every report differ.
    ((ms * 100.0).max(0.0).round() as u32).saturating_mul(10)
}

fn entry(entry: &Entry, doing: &Doing) -> wire::Entry {
    let manifest = entry.package.as_ref().map(|package| &package.manifest);
    wire::Entry {
        key: entry.key.clone(),
        shader: entry.shader.clone(),
        target: entry.target.to_string(),
        targets: manifest
            .map(|manifest| {
                let name = |kind: &TargetKind| match kind {
                    TargetKind::Window => "window",
                    TargetKind::Pane => "pane",
                };
                manifest
                    .targets
                    .iter()
                    .map(|kind| name(kind).to_owned())
                    .collect()
            })
            .unwrap_or_default(),
        enabled: entry.enabled,
        active: doing.active,
        origin: match entry.place {
            Place::Theme => "theme",
            Place::Configuration => "configuration",
            Place::Preset => "preset",
            Place::Chosen => "chosen",
            Place::Command => "command",
        }
        .to_owned(),
        preset: entry.preset.clone(),
        presets: manifest
            .map(|manifest| manifest.presets.keys().cloned().collect())
            .unwrap_or_default(),
        parameters: parameters(entry),
        animation: animation(&entry.animation),
        moving: doing.moving,
        passes: manifest
            .into_iter()
            .flat_map(|manifest| &manifest.passes)
            .zip(&doing.cost)
            .map(|(pass, ms)| wire::PassCost {
                name: pass.name.clone(),
                gpu_us: microseconds(*ms),
            })
            .collect(),
        problems: entry
            .error
            .iter()
            .map(ToString::to_string)
            .chain(entry.suspension.iter().map(ToString::to_string))
            .chain(doing.refused.clone())
            .chain(entry.problems.iter().cloned())
            .collect(),
    }
}

/// What the window draws, without what only the sender knows: the commands done and the
/// report's number.
pub fn report(
    control: &Control,
    doing: impl Fn(&Entry) -> Doing,
    shaders: &[wire::Available],
    adapter: &str,
) -> wire::Report {
    wire::Report {
        settings_problem: None,
        done: 0,
        failed: Vec::new(),
        on: control.is_on(),
        preset: control.preset().map(ToOwned::to_owned),
        presets: control
            .presets()
            .into_keys()
            .map(ToOwned::to_owned)
            .collect(),
        entries: control
            .entries()
            .iter()
            .map(|one| entry(one, &doing(one)))
            .collect(),
        shaders: shaders.to_vec(),
        adapter: adapter.to_owned(),
        revision: 0,
    }
}
