//! `shader.toml`: what a shader is made of and what it asks for.

use std::collections::{BTreeMap, BTreeSet};

use serde::Deserialize;

use crate::animation::AnimationOverride;
use crate::diagnostic::{Diagnostic, ShaderError};
use crate::limits::Limits;
use crate::parameter::{Parameter, ParameterKind, RawValue, choice_constants};
use crate::warp::{Warp, WarpKind};

pub const FILE_NAME: &str = "shader.toml";

/// What a shader is drawn over.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TargetKind {
    Window,
    Pane,
}

/// A part of the picture. `Composition` is all of it; the renderer draws any other one into a
/// texture of its own only when a loaded shader reads it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Layer {
    Composition,
    Background,
    Text,
    Cursor,
    Selection,
    Images,
    Decorations,
}

impl Layer {
    pub const ALL: [Self; 7] = [
        Self::Composition,
        Self::Background,
        Self::Text,
        Self::Cursor,
        Self::Selection,
        Self::Images,
        Self::Decorations,
    ];

    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Composition => "composition",
            Self::Background => "background",
            Self::Text => "text",
            Self::Cursor => "cursor",
            Self::Selection => "selection",
            Self::Images => "images",
            Self::Decorations => "decorations",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TextureFormat {
    /// 8 bits a channel. Dark tones are kept apart as sRGB values.
    #[default]
    Rgba8,
    /// Half floats: for light added up above 1, and for slow decay.
    Rgba16f,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Filter {
    #[default]
    Linear,
    Nearest,
}

/// What a texture has past its edges.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Address {
    #[default]
    Clamp,
    Repeat,
    Mirror,
}

/// The size of a texture a pass draws.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Size {
    /// Relative to the target.
    Scale(f32),
    Pixels([u32; 2]),
    /// Pixels for each character cell of the target.
    PerCell([f32; 2]),
}

impl Default for Size {
    fn default() -> Self {
        Self::Scale(1.0)
    }
}

impl Size {
    /// The size for a target of `target` pixels and `grid` cells, at least 1 and at most `max`.
    #[must_use]
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_precision_loss
    )] // Texture sizes, clamped to what a GPU takes.
    pub fn resolve(self, target: [u32; 2], grid: [f32; 2], max: u32) -> [u32; 2] {
        let clamp = |value: f32| (value.round().max(1.0) as u32).min(max.max(1));
        match self {
            Self::Scale(1.0) => target.map(|side| side.clamp(1, max.max(1))),
            Self::Scale(scale) => target.map(|side| clamp(side as f32 * scale)),
            Self::Pixels(size) => size.map(|side| side.clamp(1, max.max(1))),
            Self::PerCell(size) => [clamp(size[0] * grid[0]), clamp(size[1] * grid[1])],
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputSource {
    Layer(Layer),
    /// What an earlier pass drew in this frame.
    Pass(usize),
    /// A feedback buffer: last frame's until a pass has written this frame's.
    Feedback(usize),
    Asset(usize),
}

/// A texture a pass reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Input {
    /// Its name in the shader; `NAME_sampler` is its sampler.
    pub name: String,
    pub source: InputSource,
    pub filter: Filter,
    pub address: Address,
    /// The renderer makes smaller copies, for `textureSampleLevel`.
    pub mipmaps: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Output {
    /// The target itself.
    Target,
    /// A texture for later passes.
    Texture,
    Feedback(usize),
}

/// Whether a pass runs: of each group, one named parameter must be on (or off).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Condition(pub Vec<Vec<(usize, bool)>>);

impl Condition {
    #[must_use]
    pub fn holds(&self, values: &crate::ParameterValues) -> bool {
        self.0.iter().all(|group| {
            group
                .iter()
                .any(|(index, on)| values.get(*index).is_some_and(|value| value.is_on() == *on))
        })
    }
}

/// A number of milliseconds: fixed, or as a parameter has it.
#[derive(Debug, Clone, PartialEq)]
pub enum Duration {
    Fixed(f32),
    /// So many milliseconds for each 1 of the parameter with this index.
    Parameter(usize, f32),
}

impl Duration {
    /// Seconds, under these values.
    #[must_use]
    pub fn seconds(&self, values: &crate::ParameterValues) -> f32 {
        let ms = match self {
            Self::Fixed(ms) => *ms,
            Self::Parameter(index, times) => {
                values.get(*index).map_or(0.0, crate::Value::as_f32) * times
            }
        };
        ms.max(0.0) / 1000.0
    }
}

/// One full-target draw.
#[derive(Debug, Clone, PartialEq)]
pub struct Pass {
    pub name: String,
    /// The source file, as the package names it.
    pub source: String,
    pub inputs: Vec<Input>,
    pub output: Output,
    pub format: TextureFormat,
    pub size: Size,
    /// How many of the target's pixels around a pixel it depends on. 0 is only itself; `None`
    /// is any. A small reach lets the renderer redraw only around what changed.
    pub reach: Option<u32>,
    /// It reads what the manifest's warp has at a pixel, not the pixel itself. `reach` counts
    /// from there.
    pub warped: bool,
    /// For a pass that writes a feedback buffer: how long after its last new input it still
    /// draws something else than before. `None` is for ever.
    pub settles: Option<Duration>,
    /// For a pass that writes a feedback buffer: it runs at most this often. Its `time_delta`
    /// is the time since it ran.
    pub every: Option<Duration>,
    /// When it does not hold, readers of the pass get the pass's first input instead.
    pub when: Condition,
}

/// A texture that keeps what was drawn until the next frame.
#[derive(Debug, Clone, PartialEq)]
pub struct Feedback {
    pub name: String,
    pub format: TextureFormat,
    pub size: Size,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AssetContent {
    /// A PNG file of the package.
    File { path: String, bytes: Vec<u8> },
    /// White noise, the same on every machine: four independent channels.
    Noise { size: u32, seed: u32 },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Asset {
    pub name: String,
    pub content: AssetContent,
}

/// A named set of values.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManifestPreset {
    #[serde(default)]
    pub about: String,
    pub values: BTreeMap<String, RawValue>,
    /// Noise and flicker need a shader to keep moving; a calm preset does not.
    #[serde(default)]
    pub animation: AnimationOverride,
}

/// A checked manifest.
#[derive(Debug, Clone, PartialEq)]
pub struct Manifest {
    pub name: String,
    pub version: String,
    pub description: String,
    pub author: String,
    pub license: String,
    pub targets: Vec<TargetKind>,
    pub parameters: Vec<Parameter>,
    pub passes: Vec<Pass>,
    pub feedback: Vec<Feedback>,
    pub assets: Vec<Asset>,
    pub warp: Warp,
    pub animation: AnimationOverride,
    /// Values to use instead when the user asks for less motion.
    pub reduced: BTreeMap<String, RawValue>,
    pub presets: BTreeMap<String, ManifestPreset>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawManifest {
    shader: RawIdentity,
    #[serde(default)]
    animation: AnimationOverride,
    #[serde(default)]
    reduced: BTreeMap<String, RawValue>,
    #[serde(default)]
    warp: Vec<WarpKind>,
    #[serde(default, rename = "parameter")]
    parameters: Vec<RawParameter>,
    #[serde(default)]
    feedback: Vec<RawFeedback>,
    #[serde(default, rename = "asset")]
    assets: Vec<RawAsset>,
    #[serde(default, rename = "pass")]
    passes: Vec<RawPass>,
    #[serde(default)]
    presets: BTreeMap<String, ManifestPreset>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawIdentity {
    name: String,
    #[serde(default)]
    version: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    author: String,
    #[serde(default, alias = "licence")]
    license: String,
    targets: Option<Vec<TargetKind>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawParameter {
    name: String,
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    label: String,
    #[serde(default)]
    about: String,
    #[serde(default)]
    group: String,
    #[serde(default)]
    unit: String,
    default: RawValue,
    min: Option<f64>,
    max: Option<f64>,
    step: Option<f64>,
    #[serde(default)]
    choices: Vec<String>,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
struct RawSize {
    scale: Option<f32>,
    size: Option<[u32; 2]>,
    per_cell: Option<[f32; 2]>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawFeedback {
    name: String,
    #[serde(default)]
    format: TextureFormat,
    scale: Option<f32>,
    size: Option<[u32; 2]>,
    per_cell: Option<[f32; 2]>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawAsset {
    name: String,
    path: Option<String>,
    noise: Option<u32>,
    #[serde(default)]
    seed: u32,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawPass {
    name: Option<String>,
    source: String,
    #[serde(default = "composition")]
    inputs: Vec<RawInput>,
    output: Option<String>,
    #[serde(default)]
    format: TextureFormat,
    scale: Option<f32>,
    size: Option<[u32; 2]>,
    per_cell: Option<[f32; 2]>,
    reach: Option<u32>,
    #[serde(default)]
    warped: bool,
    settle_ms: Option<RawDuration>,
    every_ms: Option<RawDuration>,
    #[serde(default)]
    when: Vec<String>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum RawDuration {
    Fixed(f32),
    Parameter(String),
    Times(RawTimes),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawTimes {
    parameter: String,
    times: f32,
}

impl RawPass {
    /// Whether it always runs, and draws a texture of the target's size and format.
    fn is_plain(&self) -> bool {
        self.output.is_none()
            && self.format == TextureFormat::default()
            && self
                .scale
                .is_none_or(|scale| (scale - 1.0).abs() < f32::EPSILON)
            && self.size.is_none()
            && self.per_cell.is_none()
            && self.when.is_empty()
    }

    /// Draws `source` over the target.
    fn of(source: &str) -> Self {
        Self {
            name: None,
            source: source.to_owned(),
            inputs: composition(),
            output: None,
            format: TextureFormat::default(),
            scale: None,
            size: None,
            per_cell: None,
            reach: None,
            warped: false,
            settle_ms: None,
            every_ms: None,
            when: Vec::new(),
        }
    }
}

fn composition() -> Vec<RawInput> {
    vec![RawInput::Name(Layer::Composition.name().to_owned())]
}

#[derive(Deserialize)]
#[serde(untagged)]
enum RawInput {
    Name(String),
    Full(RawFullInput),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawFullInput {
    from: String,
    #[serde(rename = "as")]
    name: Option<String>,
    #[serde(default)]
    filter: Filter,
    #[serde(default)]
    address: Address,
    #[serde(default)]
    mipmaps: bool,
}

/// Collects problems, so that one check lists them all.
struct Problems(Vec<Diagnostic>);

impl Problems {
    fn add(&mut self, message: impl Into<String>) {
        self.0.push(Diagnostic::error(FILE_NAME, None, message));
    }
}

/// Names both languages take, that cannot meet the library's `fx_` ones.
fn is_identifier(name: &str) -> bool {
    name.len() <= 64
        && name.starts_with(|first: char| first.is_ascii_lowercase())
        && !name.starts_with("fx_")
        && !name.contains("__")
        && name
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_')
}

/// A file inside the package: relative, without `..`, with `/` between parts.
pub fn is_inside(path: &str) -> bool {
    !path.is_empty()
        && !path.contains(['\\', ':', '\0'])
        && path
            .split('/')
            .all(|part| !part.is_empty() && part != "." && part != "..")
}

fn counts(raw: &RawManifest, limits: &Limits, problems: &mut Problems) {
    for (what, count, limit) in [
        ("parameters", raw.parameters.len(), limits.parameters),
        ("passes", raw.passes.len(), limits.passes),
        ("feedback buffers", raw.feedback.len(), limits.feedback),
        ("assets", raw.assets.len(), limits.assets),
    ] {
        if count > limit {
            problems.add(format!("{count} {what} is more than the {limit} allowed"));
        }
    }
}

/// Reads and checks the text of a `shader.toml`. `read` gives the package's other files. The
/// header of a single file, `own`, may leave out its only pass.
pub fn parse(
    text: &str,
    limits: &Limits,
    own: Option<&str>,
    read: &dyn Fn(&str) -> Result<Vec<u8>, String>,
) -> Result<Manifest, ShaderError> {
    let mut raw: RawManifest =
        bmux_toml::from_str(text).map_err(|error| toml_problem(text, &error))?;
    if raw.passes.is_empty()
        && let Some(own) = own
    {
        raw.passes.push(RawPass::of(own));
    }
    let mut problems = Problems(Vec::new());
    counts(&raw, limits, &mut problems);
    let RawIdentity {
        name,
        version,
        description,
        author,
        license,
        targets,
    } = raw.shader;
    if name.trim().is_empty() || name.len() > 64 || name.chars().any(char::is_control) {
        problems.add("a shader needs a name of at most 64 characters");
    }
    let targets = targets.unwrap_or_else(|| vec![TargetKind::Window, TargetKind::Pane]);
    if targets.is_empty() {
        problems.add("`targets` is empty: name `window`, `pane` or both");
    }

    if raw.passes.is_empty() {
        problems.add("a shader needs at least one [[pass]]");
    }
    if !problems.0.is_empty() {
        return Err(ShaderError::Invalid(problems.0));
    }

    let parameters = parameters(raw.parameters, &mut problems);
    let feedback: Vec<Feedback> = raw
        .feedback
        .into_iter()
        .map(|one| Feedback {
            size: size(
                &one.name,
                &RawSize {
                    scale: one.scale,
                    size: one.size,
                    per_cell: one.per_cell,
                },
                limits,
                &mut problems,
            ),
            name: one.name,
            format: one.format,
        })
        .collect();
    let assets: Vec<Asset> = raw
        .assets
        .into_iter()
        .filter_map(|one| asset(one, limits, read, &mut problems))
        .collect();
    let passes = passes(
        raw.passes,
        &parameters,
        &feedback,
        &assets,
        limits,
        &mut problems,
    );

    let warp = Warp(raw.warp);
    if warp.0.len() > 8 {
        problems.add("a shader has at most 8 warps");
    }
    for name in warp.unknown_parameters(&parameters) {
        problems.add(format!(
            "the warp uses the parameter `{name}`, which does not exist"
        ));
    }
    check_values(
        &raw.animation,
        &raw.presets,
        &raw.reduced,
        &parameters,
        &mut problems,
    );
    if !problems.0.is_empty() {
        return Err(ShaderError::Invalid(problems.0));
    }
    Ok(Manifest {
        name,
        version,
        description,
        author,
        license,
        targets,
        parameters,
        passes,
        feedback,
        assets,
        warp,
        animation: raw.animation,
        reduced: raw.reduced,
        presets: raw.presets,
    })
}

/// Checks the animation, the presets and the values for less motion.
fn check_values(
    animation: &AnimationOverride,
    presets: &BTreeMap<String, ManifestPreset>,
    reduced: &BTreeMap<String, RawValue>,
    parameters: &[Parameter],
    problems: &mut Problems,
) {
    let mut check = |what: &str, animation: &AnimationOverride, values| {
        let found = crate::ParameterValues::defaults(parameters).apply(parameters, values);
        for problem in animation.problems().into_iter().chain(found) {
            problems.add(format!("{what}: {problem}"));
        }
    };
    let none = BTreeMap::new();
    check("animation", animation, &none);
    check("reduced", &AnimationOverride::default(), reduced);
    for (name, preset) in presets {
        check(
            &format!("preset `{name}`"),
            &preset.animation,
            &preset.values,
        );
    }
}

fn toml_problem(text: &str, error: &bmux_toml::Error) -> ShaderError {
    let place = error.span().map(|span| {
        let before = text.get(..span.start).unwrap_or(text);
        let line = before.matches('\n').count() + 1;
        let column = before.chars().rev().take_while(|c| *c != '\n').count() + 1;
        (
            u32::try_from(line).unwrap_or(u32::MAX),
            u32::try_from(column).unwrap_or(u32::MAX),
        )
    });
    Diagnostic::error(FILE_NAME, place, error.message().trim()).into()
}

fn parameters(raw: Vec<RawParameter>, problems: &mut Problems) -> Vec<Parameter> {
    let mut parameters = Vec::new();
    let mut names = BTreeSet::new();
    for one in raw {
        let name = one.name.clone();
        if !is_identifier(&name) {
            problems.add(format!(
                "`{name}` cannot name a parameter: use lower-case letters, digits and single underscores"
            ));
        } else if !names.insert(name.clone()) {
            problems.add(format!("two parameters are named `{name}`"));
        }
        match parameter(one) {
            Ok(parameter) => parameters.push(parameter),
            Err(problem) => problems.add(format!("parameter `{name}`: {problem}")),
        }
    }
    let mut constants = BTreeSet::new();
    for (constant, _) in choice_constants(&parameters) {
        if !constants.insert(constant.clone()) {
            problems.add(format!("two choices give the constant {constant}"));
        }
    }
    parameters
}

#[allow(clippy::cast_possible_truncation)] // Uniforms are 32 bits wide; whole ones are checked.
fn parameter(raw: RawParameter) -> Result<Parameter, String> {
    let bounds = |min: f64, max: f64| {
        let (min, max) = (raw.min.unwrap_or(min), raw.max.unwrap_or(max));
        if min.is_finite() && max.is_finite() && min < max {
            Ok((min as f32, max as f32))
        } else {
            Err(format!("min ({min}) is not below max ({max})"))
        }
    };
    let step = |default: f64| match raw.step {
        Some(step) if !(step > 0.0 && step.is_finite()) => {
            Err(format!("step {step} is not above 0"))
        }
        step => Ok(step.unwrap_or(default)),
    };
    let kind = match raw.kind.as_str() {
        "float" => {
            let (min, max) = bounds(0.0, 1.0)?;
            let step = step(f64::from(max - min) / 100.0)? as f32;
            ParameterKind::Float { min, max, step }
        }
        "int" => {
            let (min, max) = bounds(0.0, 100.0)?;
            // Beyond this, whole numbers are not exact as `f32`.
            let whole = |value: f32| value.clamp(-16_777_216.0, 16_777_216.0) as i32;
            ParameterKind::Int {
                min: whole(min),
                max: whole(max),
                step: whole(step(1.0)? as f32).max(1),
            }
        }
        "bool" => ParameterKind::Bool,
        "color" => ParameterKind::Color,
        "vec2" | "vec3" | "vec4" => {
            let (min, max) = bounds(-1.0, 1.0)?;
            match raw.kind.as_str() {
                "vec2" => ParameterKind::Vec2 { min, max },
                "vec3" => ParameterKind::Vec3 { min, max },
                _ => ParameterKind::Vec4 { min, max },
            }
        }
        "enum" => {
            let usable = |choice: &String| is_identifier(&choice.replace('-', "_"));
            if !(1..=64).contains(&raw.choices.len()) || !raw.choices.iter().all(usable) {
                return Err(
                    "an enum needs 1 to 64 `choices` of lower-case letters, digits, `-` and `_`"
                        .into(),
                );
            }
            ParameterKind::Choice {
                choices: raw.choices.clone(),
            }
        }
        other => {
            return Err(format!(
                "`{other}` is no type; there are float, int, bool, color, vec2, vec3, vec4 and enum"
            ));
        }
    };
    if !raw.choices.is_empty() && !matches!(kind, ParameterKind::Choice { .. }) {
        return Err("only an enum has `choices`".into());
    }
    let default = kind.read(&raw.default)?;
    if let RawValue::Number(_) | RawValue::Integer(_) = raw.default
        && let Ok(given) = raw.default.to_string().parse::<f64>()
        && !matches!(kind, ParameterKind::Choice { .. })
        && (f64::from(default.as_f32()) - given).abs() > 1.0e-3 * given.abs().max(1.0)
    {
        return Err(format!("the default {given} is outside its range"));
    }
    let label = if raw.label.is_empty() {
        let mut label = raw.name.replace('_', " ");
        if let Some(first) = label.get_mut(..1) {
            first.make_ascii_uppercase();
        }
        label
    } else {
        raw.label
    };
    Ok(Parameter {
        name: raw.name,
        label,
        about: raw.about,
        group: raw.group,
        unit: raw.unit,
        kind,
        default,
    })
}

fn size(name: &str, raw: &RawSize, limits: &Limits, problems: &mut Problems) -> Size {
    let side = limits.texture_side;
    let problem = match (raw.scale, raw.size, raw.per_cell) {
        (None, None, None) => return Size::default(),
        (Some(scale), None, None) if scale > 0.0 && scale <= 2.0 => return Size::Scale(scale),
        (None, Some(pixels), None) if pixels.iter().all(|one| (1..=side).contains(one)) => {
            return Size::Pixels(pixels);
        }
        (None, None, Some(pixels)) if pixels.iter().all(|one| *one > 0.0 && *one <= 64.0) => {
            return Size::PerCell(pixels);
        }
        (Some(scale), None, None) => format!("scale {scale} is not above 0 and at most 2"),
        (None, Some(pixels), None) => format!("size {pixels:?} is not 1 to {side} each way"),
        (None, None, Some(pixels)) => format!("per_cell {pixels:?} is not above 0 and at most 64"),
        _ => "give one of `scale`, `size` and `per_cell`".to_owned(),
    };
    problems.add(format!("`{name}`: {problem}"));
    Size::default()
}

fn asset(
    raw: RawAsset,
    limits: &Limits,
    read: &dyn Fn(&str) -> Result<Vec<u8>, String>,
    problems: &mut Problems,
) -> Option<Asset> {
    let content = match (raw.path, raw.noise) {
        (Some(path), None) => {
            if !is_inside(&path) {
                problems.add(format!(
                    "`{path}` is not a file inside the shader's directory"
                ));
                return None;
            }
            let bytes = match read(&path) {
                Ok(bytes) => bytes,
                Err(error) => {
                    problems.add(format!("{path}: {error}"));
                    return None;
                }
            };
            if let Err(problem) = check_png(&bytes, limits) {
                problems.add(format!("{path}: {problem}"));
                return None;
            }
            AssetContent::File { path, bytes }
        }
        (None, Some(size)) if (1..=1024).contains(&size) => AssetContent::Noise {
            size,
            seed: raw.seed,
        },
        (None, Some(size)) => {
            problems.add(format!("noise of {size} pixels is not 1 to 1024"));
            return None;
        }
        _ => {
            problems.add(format!(
                "asset `{}` needs either `path` or `noise`",
                raw.name
            ));
            return None;
        }
    };
    Some(Asset {
        name: raw.name,
        content,
    })
}

fn check_png(bytes: &[u8], limits: &Limits) -> Result<(), String> {
    if bytes.len() > limits.asset_bytes {
        return Err(format!("larger than {} bytes", limits.asset_bytes));
    }
    let side = |at: usize| {
        let bytes = bytes.get(at..at + 4)?;
        Some(u32::from_be_bytes(bytes.try_into().ok()?))
    };
    if !bytes.starts_with(b"\x89PNG\r\n\x1a\n") || bytes.get(12..16) != Some(b"IHDR") {
        return Err("not a PNG image".into());
    }
    let (Some(width), Some(height)) = (side(16), side(20)) else {
        return Err("not a whole PNG image".into());
    };
    if [width, height]
        .iter()
        .all(|side| (1..=limits.texture_side).contains(side))
    {
        Ok(())
    } else {
        Err(format!(
            "{width}x{height} pixels; at most {0}x{0} are allowed",
            limits.texture_side
        ))
    }
}

/// Where a pass draws, by its `output`. `written` has the feedback buffers of those before it.
fn output(
    name: Option<&str>,
    last: bool,
    feedback: &[Feedback],
    written: &mut [bool],
    problem: &mut dyn FnMut(String),
) -> Output {
    let Some(name) = name else {
        return if last {
            Output::Target
        } else {
            Output::Texture
        };
    };
    let Some(buffer) = feedback.iter().position(|one| one.name == name) else {
        problem(format!("`{name}` is no [[feedback]] buffer"));
        return Output::Texture;
    };
    if last {
        problem("the last pass draws the target, not a feedback buffer".into());
    } else if std::mem::replace(&mut written[buffer], true) {
        problem(format!("`{name}` is already written by an earlier pass"));
    }
    Output::Feedback(buffer)
}

fn own_size(
    output: Output,
    size: &RawSize,
    format: TextureFormat,
    problem: &mut dyn FnMut(String),
) {
    let sized = size.scale.is_some() || size.size.is_some() || size.per_cell.is_some();
    if output != Output::Texture && (sized || format != TextureFormat::default()) {
        problem(
            "the target and feedback buffers have a size and format of their own; \
             only passes that draw a texture set them"
                .into(),
        );
    }
}

/// Checks that another pass can draw the target while the last one does not run. `plain` says
/// which always run and draw a texture like the target.
fn rests(inputs: &[Input], when: &Condition, plain: &[bool], problem: &mut dyn FnMut(String)) {
    let stands_in = inputs.first().is_some_and(
        |input| matches!(input.source, InputSource::Pass(pass) if plain.get(pass) == Some(&true)),
    );
    if !when.0.is_empty() && !stands_in {
        problem(
            "the last pass can have `when` only if its first input is a pass that always runs, \
             in the target's size and format: that one draws the target instead"
                .into(),
        );
    }
}

fn passes(
    raw: Vec<RawPass>,
    parameters: &[Parameter],
    feedback: &[Feedback],
    assets: &[Asset],
    limits: &Limits,
    problems: &mut Problems,
) -> Vec<Pass> {
    let mut sources: BTreeMap<String, InputSource> = Layer::ALL
        .into_iter()
        .map(|layer| (layer.name().to_owned(), InputSource::Layer(layer)))
        .collect();
    let mut declare = |name: &str, source: InputSource, problems: &mut Problems| {
        if !is_identifier(name) {
            problems.add(format!(
                "`{name}` cannot name a texture: use lower-case letters, digits and single underscores"
            ));
        } else if sources.insert(name.to_owned(), source).is_some() {
            problems.add(format!("two textures are named `{name}`"));
        }
    };
    for (index, one) in feedback.iter().enumerate() {
        declare(&one.name, InputSource::Feedback(index), problems);
    }
    for (index, one) in assets.iter().enumerate() {
        declare(&one.name, InputSource::Asset(index), problems);
    }
    let last = raw.len() - 1;
    let plain: Vec<bool> = raw.iter().map(RawPass::is_plain).collect();
    let mut names = Vec::new();
    for (index, one) in raw.iter().enumerate() {
        let name = one.name.clone().unwrap_or_else(|| format!("pass{index}"));
        declare(&name, InputSource::Pass(index), problems);
        names.push(name);
    }
    let mut written = vec![false; feedback.len()];
    raw.into_iter()
        .zip(names)
        .enumerate()
        .map(|(index, (one, name))| {
            let mut problem = |text: String| problems.add(format!("pass `{name}`: {text}"));
            if !is_inside(&one.source) {
                problem(format!(
                    "`{}` is not a file inside the shader's directory",
                    one.source
                ));
            }
            let output = output(
                one.output.as_deref(),
                index == last,
                feedback,
                &mut written,
                &mut problem,
            );
            if one.inputs.len() > limits.inputs {
                problem(format!(
                    "{} inputs are more than the {} allowed",
                    one.inputs.len(),
                    limits.inputs
                ));
            }
            let inputs = inputs(one.inputs, index, &sources, &mut problem);
            let when = condition(&one.when, parameters, &mut problem);
            let raw_size = RawSize {
                scale: one.scale,
                size: one.size,
                per_cell: one.per_cell,
            };
            own_size(output, &raw_size, one.format, &mut problem);
            if index == last {
                rests(&inputs, &when, &plain, &mut problem);
            }
            let mut time = |key: &str, raw: Option<RawDuration>| {
                let raw = raw?;
                if !matches!(output, Output::Feedback(_)) {
                    problem(format!(
                        "only a pass that writes a feedback buffer has `{key}`"
                    ));
                }
                duration(key, raw, parameters, &mut problem)
            };
            let settles = time("settle_ms", one.settle_ms);
            let every = time("every_ms", one.every_ms);
            Pass {
                size: size(&name, &raw_size, limits, problems),
                name,
                source: one.source,
                inputs,
                output,
                format: one.format,
                reach: one.reach,
                warped: one.warped,
                settles,
                every,
                when,
            }
        })
        .collect()
}

fn inputs(
    raw: Vec<RawInput>,
    pass: usize,
    sources: &BTreeMap<String, InputSource>,
    problem: &mut dyn FnMut(String),
) -> Vec<Input> {
    let mut names = BTreeSet::new();
    raw.into_iter()
        .filter_map(|input| {
            let raw = match input {
                RawInput::Name(from) => RawFullInput {
                    from,
                    name: None,
                    filter: Filter::default(),
                    address: Address::default(),
                    mipmaps: false,
                },
                RawInput::Full(full) => full,
            };
            let Some(source) = sources.get(&raw.from).copied() else {
                problem(format!("there is no texture `{}`", raw.from));
                return None;
            };
            if let InputSource::Pass(from) = source
                && from >= pass
            {
                problem(format!(
                    "`{}` is not drawn yet; to read the frame before, use a [[feedback]] buffer",
                    raw.from
                ));
            }
            let name = raw.name.unwrap_or(raw.from);
            if !is_identifier(&name) {
                problem(format!("`{name}` cannot name an input"));
            } else if !names.insert(name.clone()) {
                problem(format!("two inputs are named `{name}`"));
            }
            Some(Input {
                name,
                source,
                filter: raw.filter,
                address: raw.address,
                mipmaps: raw.mipmaps,
            })
        })
        .collect()
}

fn condition(
    raw: &[String],
    parameters: &[Parameter],
    problem: &mut dyn FnMut(String),
) -> Condition {
    let groups = raw.iter().map(|group| {
        let terms = group.split('|').map(str::trim).filter_map(|term| {
            let (name, on) = term
                .strip_prefix('!')
                .map_or((term, true), |name| (name, false));
            let index = parameters.iter().position(|one| one.name == name);
            if index.is_none() {
                problem(format!(
                    "`when` names the parameter `{name}`, which does not exist"
                ));
            }
            Some((index?, on))
        });
        terms.collect()
    });
    Condition(groups.collect())
}

fn duration(
    key: &str,
    raw: RawDuration,
    parameters: &[Parameter],
    problem: &mut dyn FnMut(String),
) -> Option<Duration> {
    let (name, times) = match raw {
        RawDuration::Fixed(ms) if ms >= 0.0 && ms.is_finite() => return Some(Duration::Fixed(ms)),
        RawDuration::Fixed(ms) => {
            problem(format!("`{key}` is {ms}, not a number of milliseconds"));
            return None;
        }
        RawDuration::Parameter(name) => (name, 1.0),
        RawDuration::Times(RawTimes { parameter, times }) => (parameter, times),
    };
    let index = parameters.iter().position(|one| one.name == name);
    if index.is_none() {
        problem(format!(
            "`{key}` names the parameter `{name}`, which does not exist"
        ));
    }
    if !(times >= 0.0 && times.is_finite()) {
        problem(format!("`{key}` takes the parameter {times} times"));
    }
    Some(Duration::Parameter(index?, times))
}
