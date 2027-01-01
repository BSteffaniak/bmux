//! What a user can turn on a shader: typed parameters with ranges, and the uniform block
//! their values are packed into.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use serde::{Deserialize, Serialize};

/// A parameter's value as configuration writes it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum RawValue {
    Bool(bool),
    Integer(i64),
    Number(f64),
    Text(String),
    List(Vec<f64>),
}

impl std::fmt::Display for RawValue {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Bool(value) => write!(formatter, "{value}"),
            Self::Integer(value) => write!(formatter, "{value}"),
            Self::Number(value) => write!(formatter, "{value}"),
            Self::Text(value) => formatter.write_str(value),
            Self::List(values) => write!(formatter, "{values:?}"),
        }
    }
}

impl RawValue {
    /// Reads what somebody typed on a command line.
    #[must_use]
    pub fn parse(text: &str) -> Self {
        let text = text.trim();
        if let Ok(value) = text.parse() {
            return Self::Bool(value);
        }
        if let Ok(value) = text.parse() {
            return Self::Integer(value);
        }
        if let Ok(value) = text.parse() {
            return Self::Number(value);
        }
        let list = text.trim_start_matches('[').trim_end_matches(']');
        if list.contains(',')
            && let Ok(values) = list.split(',').map(|part| part.trim().parse()).collect()
        {
            return Self::List(values);
        }
        Self::Text(text.to_owned())
    }
}

/// A parameter's value, of its parameter's kind and within its range.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Value {
    Float(f32),
    Int(i32),
    Bool(bool),
    /// sRGB red, green, blue and opacity, 0 to 1.
    Color([f32; 4]),
    Vec2([f32; 2]),
    Vec3([f32; 3]),
    Vec4([f32; 4]),
    /// Index into the parameter's choices.
    Choice(u16),
}

impl Value {
    /// Whether a condition on it holds: nonzero, true, or any choice but the first.
    #[must_use]
    pub fn is_on(self) -> bool {
        match self {
            Self::Float(value) => value != 0.0,
            Self::Int(value) => value != 0,
            Self::Bool(value) => value,
            Self::Choice(index) => index != 0,
            Self::Color(value) | Self::Vec4(value) => value.iter().any(|part| *part != 0.0),
            Self::Vec2(value) => value.iter().any(|part| *part != 0.0),
            Self::Vec3(value) => value.iter().any(|part| *part != 0.0),
        }
    }

    /// The value as one number, for warps that follow it.
    #[must_use]
    #[allow(clippy::cast_precision_loss)] // Parameters are small numbers.
    pub fn as_f32(self) -> f32 {
        match self {
            Self::Float(value) => value,
            Self::Int(value) => value as f32,
            Self::Bool(value) => f32::from(u8::from(value)),
            Self::Choice(index) => f32::from(index),
            Self::Color([first, ..])
            | Self::Vec4([first, ..])
            | Self::Vec3([first, ..])
            | Self::Vec2([first, _]) => first,
        }
    }
}

/// What a parameter holds, with its range where it has one.
#[derive(Debug, Clone, PartialEq)]
pub enum ParameterKind {
    Float { min: f32, max: f32, step: f32 },
    Int { min: i32, max: i32, step: i32 },
    Bool,
    Color,
    Vec2 { min: f32, max: f32 },
    Vec3 { min: f32, max: f32 },
    Vec4 { min: f32, max: f32 },
    Choice { choices: Vec<String> },
}

impl ParameterKind {
    /// The name a manifest gives this kind.
    #[must_use]
    pub const fn name(&self) -> &'static str {
        match self {
            Self::Float { .. } => "float",
            Self::Int { .. } => "int",
            Self::Bool => "bool",
            Self::Color => "color",
            Self::Vec2 { .. } => "vec2",
            Self::Vec3 { .. } => "vec3",
            Self::Vec4 { .. } => "vec4",
            Self::Choice { .. } => "enum",
        }
    }

    const fn layout(&self) -> (usize, usize) {
        match self {
            Self::Float { .. } | Self::Int { .. } | Self::Bool | Self::Choice { .. } => (4, 4),
            Self::Vec2 { .. } => (8, 8),
            Self::Vec3 { .. } => (16, 12),
            Self::Color | Self::Vec4 { .. } => (16, 16),
        }
    }

    const fn types(&self) -> (&'static str, &'static str) {
        match self {
            Self::Float { .. } => ("f32", "float"),
            // Booleans and choices are whole numbers: uniforms cannot hold a `bool`.
            Self::Int { .. } | Self::Bool | Self::Choice { .. } => ("i32", "int"),
            Self::Vec2 { .. } => ("vec2<f32>", "vec2"),
            Self::Vec3 { .. } => ("vec3<f32>", "vec3"),
            Self::Color | Self::Vec4 { .. } => ("vec4<f32>", "vec4"),
        }
    }

    /// Reads `raw` as this kind. A number outside the range becomes the nearest one inside.
    ///
    /// # Errors
    ///
    /// Says what was expected when `raw` is something else.
    pub fn read(&self, raw: &RawValue) -> Result<Value, String> {
        let wrong = |expected: &str| Err(format!("`{raw}` is not {expected}"));
        match self {
            Self::Float { min, max, .. } => number(raw).map_or_else(
                || wrong("a number"),
                |value| Ok(Value::Float(value.clamp(*min, *max))),
            ),
            Self::Int { min, max, .. } => match raw {
                RawValue::Integer(value) => Ok(Value::Int(
                    i32::try_from((*value).clamp(i64::from(*min), i64::from(*max))).unwrap_or(*min),
                )),
                _ => wrong("a whole number"),
            },
            Self::Bool => match raw {
                RawValue::Bool(value) => Ok(Value::Bool(*value)),
                RawValue::Integer(value @ (0 | 1)) => Ok(Value::Bool(*value == 1)),
                _ => wrong("true or false"),
            },
            Self::Color => match raw {
                RawValue::Text(text) => color(text),
                RawValue::List(values) if matches!(values.len(), 3 | 4) => {
                    let part = |index: usize| {
                        values
                            .get(index)
                            .map_or(1.0, |value| narrow(*value).clamp(0.0, 1.0))
                    };
                    Some([part(0), part(1), part(2), part(3)])
                }
                _ => None,
            }
            .map_or_else(|| wrong("a colour like #ffb000"), |c| Ok(Value::Color(c))),
            Self::Vec2 { min, max } => vector(raw, *min, *max).map(Value::Vec2),
            Self::Vec3 { min, max } => vector(raw, *min, *max).map(Value::Vec3),
            Self::Vec4 { min, max } => vector(raw, *min, *max).map(Value::Vec4),
            Self::Choice { choices } => {
                let index = match raw {
                    RawValue::Text(text) => choices.iter().position(|choice| choice == text),
                    RawValue::Integer(index) => usize::try_from(*index)
                        .ok()
                        .filter(|index| *index < choices.len()),
                    _ => None,
                };
                index
                    .and_then(|index| u16::try_from(index).ok())
                    .map_or_else(
                        || wrong(&format!("one of {}", choices.join(", "))),
                        |index| Ok(Value::Choice(index)),
                    )
            }
        }
    }

    /// `value` as configuration writes it.
    #[must_use]
    pub fn write(&self, value: Value) -> RawValue {
        let list = |values: &[f32]| RawValue::List(values.iter().map(|v| widen(*v)).collect());
        match (self, value) {
            (_, Value::Float(value)) => RawValue::Number(widen(value)),
            (_, Value::Int(value)) => RawValue::Integer(value.into()),
            (_, Value::Bool(value)) => RawValue::Bool(value),
            (_, Value::Color(value)) => RawValue::Text(hex(value)),
            (_, Value::Vec2(value)) => list(&value),
            (_, Value::Vec3(value)) => list(&value),
            (_, Value::Vec4(value)) => list(&value),
            (Self::Choice { choices }, Value::Choice(index)) => {
                choices.get(usize::from(index)).map_or_else(
                    || RawValue::Integer(index.into()),
                    |choice| RawValue::Text(choice.clone()),
                )
            }
            (_, Value::Choice(index)) => RawValue::Integer(index.into()),
        }
    }
}

#[allow(clippy::cast_possible_truncation)] // Uniforms are 32 bits wide.
const fn narrow(value: f64) -> f32 {
    value as f32
}

/// The shortest decimal that names this `f32`, so that 0.1 is written as 0.1.
fn widen(value: f32) -> f64 {
    value.to_string().parse().unwrap_or_else(|_| value.into())
}

fn number(raw: &RawValue) -> Option<f32> {
    match raw {
        RawValue::Number(value) => Some(narrow(*value)),
        #[allow(clippy::cast_precision_loss)] // Parameters are small numbers.
        RawValue::Integer(value) => Some(*value as f32),
        _ => None,
    }
    .filter(|value| value.is_finite())
}

fn vector<const N: usize>(raw: &RawValue, min: f32, max: f32) -> Result<[f32; N], String> {
    if let RawValue::List(values) = raw
        && values.len() == N
        && values.iter().all(|value| narrow(*value).is_finite())
    {
        let mut out = [0.0; N];
        for (out, value) in out.iter_mut().zip(values) {
            *out = narrow(*value).clamp(min, max);
        }
        return Ok(out);
    }
    Err(format!("`{raw}` is not a list of {N} numbers"))
}

/// `#rgb`, `#rrggbb` or `#rrggbbaa`.
fn color(text: &str) -> Option<[f32; 4]> {
    let digits = text.strip_prefix('#')?;
    if !digits.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    let byte = |at: usize, len: usize| {
        let value = u8::from_str_radix(&digits[at..at + len], 16).ok()?;
        Some(f32::from(if len == 1 { value * 17 } else { value }) / 255.0)
    };
    match digits.len() {
        3 => Some([byte(0, 1)?, byte(1, 1)?, byte(2, 1)?, 1.0]),
        6 => Some([byte(0, 2)?, byte(2, 2)?, byte(4, 2)?, 1.0]),
        8 => Some([byte(0, 2)?, byte(2, 2)?, byte(4, 2)?, byte(6, 2)?]),
        _ => None,
    }
}

fn hex(value: [f32; 4]) -> String {
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Clamped to a byte.
    let byte = |part: f32| (part.clamp(0.0, 1.0) * 255.0).round() as u8;
    let [red, green, blue, alpha] = value.map(byte);
    if alpha == u8::MAX {
        format!("#{red:02x}{green:02x}{blue:02x}")
    } else {
        format!("#{red:02x}{green:02x}{blue:02x}{alpha:02x}")
    }
}

/// One thing a user can turn.
#[derive(Debug, Clone, PartialEq)]
pub struct Parameter {
    /// Also the name in WGSL (`params.NAME`) and GLSL (`NAME`).
    pub name: String,
    pub label: String,
    pub about: String,
    pub group: String,
    pub unit: String,
    pub kind: ParameterKind,
    pub default: Value,
}

/// The values of a shader's parameters, in their order.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ParameterValues(Vec<Value>);

impl ParameterValues {
    #[must_use]
    pub fn defaults(parameters: &[Parameter]) -> Self {
        Self(
            parameters
                .iter()
                .map(|parameter| parameter.default)
                .collect(),
        )
    }

    /// Changes the named values. What cannot be used is left as it was and returned.
    #[must_use]
    pub fn apply(
        &mut self,
        parameters: &[Parameter],
        values: &BTreeMap<String, RawValue>,
    ) -> Vec<String> {
        let mut problems = Vec::new();
        for (name, raw) in values {
            let Some(index) = parameters.iter().position(|one| one.name == *name) else {
                problems.push(format!("there is no parameter `{name}`"));
                continue;
            };
            match parameters[index].kind.read(raw) {
                Ok(value) => self.0[index] = value,
                Err(problem) => problems.push(format!("{name}: {problem}")),
            }
        }
        problems
    }

    #[must_use]
    pub fn get(&self, index: usize) -> Option<Value> {
        self.0.get(index).copied()
    }

    #[must_use]
    pub fn by_name(&self, parameters: &[Parameter], name: &str) -> Option<Value> {
        self.get(parameters.iter().position(|one| one.name == name)?)
    }

    /// The uniform block, in the layout of [`wgsl_struct`] and [`glsl_fields`].
    #[must_use]
    pub fn to_bytes(&self, parameters: &[Parameter]) -> Vec<u8> {
        let (offsets, size) = layout(parameters);
        let mut out = vec![0; size];
        for (value, offset) in self.0.iter().zip(offsets) {
            let whole = |value: i32| ([value.to_ne_bytes(), [0; 4], [0; 4], [0; 4]], 1);
            let floats = |values: &[f32]| {
                let mut words = [[0; 4]; 4];
                for (word, value) in words.iter_mut().zip(values) {
                    *word = value.to_ne_bytes();
                }
                (words, values.len())
            };
            let (words, count) = match value {
                Value::Float(value) => floats(&[*value]),
                Value::Color(value) | Value::Vec4(value) => floats(value),
                Value::Vec2(value) => floats(value),
                Value::Vec3(value) => floats(value),
                Value::Int(value) => whole(*value),
                Value::Bool(value) => whole(i32::from(*value)),
                Value::Choice(index) => whole(i32::from(*index)),
            };
            out[offset..offset + count * 4].copy_from_slice(words[..count].as_flattened());
        }
        out
    }
}

impl ParameterValues {
    /// The block with these values as a WGSL expression.
    pub(crate) fn wgsl(&self, name: &str) -> String {
        let vector = |values: &[f32]| {
            let values: Vec<String> = values.iter().map(|value| format!("{value:?}")).collect();
            format!("vec{}<f32>({})", values.len(), values.join(", "))
        };
        let mut values: Vec<String> = self
            .0
            .iter()
            .map(|value| match value {
                Value::Float(value) => format!("{value:?}"),
                Value::Color(value) | Value::Vec4(value) => vector(value),
                Value::Vec2(value) => vector(value),
                Value::Vec3(value) => vector(value),
                Value::Int(value) => format!("i32({value})"),
                Value::Bool(value) => i32::from(*value).to_string(),
                Value::Choice(index) => index.to_string(),
            })
            .collect();
        if values.is_empty() {
            values.push(vector(&[0.0; 4]));
        }
        format!("{name}({})", values.join(", "))
    }
}

/// Where each parameter lies in the block, and the block's size.
fn layout(parameters: &[Parameter]) -> (Vec<usize>, usize) {
    let mut end: usize = 0;
    let offsets = parameters
        .iter()
        .map(|parameter| {
            let (align, size) = parameter.kind.layout();
            let offset = end.div_ceil(align) * align;
            end = offset + size;
            offset
        })
        .collect();
    (offsets, end.div_ceil(16).max(1) * 16)
}

/// The block as a WGSL struct, and a constant for every choice (`MASK_APERTURE` for the
/// choice `aperture` of `mask`).
pub fn wgsl_struct(name: &str, parameters: &[Parameter]) -> String {
    let mut text = format!("struct {name} {{\n");
    for parameter in parameters {
        let _ = writeln!(
            text,
            "    {}: {},",
            parameter.name,
            parameter.kind.types().0
        );
    }
    if parameters.is_empty() {
        text.push_str("    fx_none: vec4<f32>,\n");
    }
    text.push_str("}\n");
    for (name, index) in choice_constants(parameters) {
        let _ = writeln!(text, "const {name}: i32 = {index};");
    }
    text
}

/// The block's lines in GLSL, and the choices' `#define`s.
#[cfg(feature = "translate")]
pub fn glsl_fields(parameters: &[Parameter]) -> (String, String) {
    let mut fields = String::new();
    for parameter in parameters {
        let _ = writeln!(
            fields,
            "    {} {};",
            parameter.kind.types().1,
            parameter.name
        );
    }
    if parameters.is_empty() {
        fields.push_str("    vec4 fx_none;\n");
    }
    let mut defines = String::new();
    for (name, index) in choice_constants(parameters) {
        let _ = writeln!(defines, "#define {name} {index}");
    }
    (fields, defines)
}

pub fn choice_constants(parameters: &[Parameter]) -> impl Iterator<Item = (String, usize)> {
    parameters.iter().flat_map(|parameter| {
        let choices: &[String] = match &parameter.kind {
            ParameterKind::Choice { choices } => choices,
            _ => &[],
        };
        choices.iter().enumerate().map(|(index, choice)| {
            let name = format!("{}_{choice}", parameter.name)
                .to_ascii_uppercase()
                .replace('-', "_");
            (name, index)
        })
    })
}

#[cfg(all(test, feature = "translate"))]
mod tests {
    use super::*;

    fn parameter(name: &str, kind: ParameterKind, default: Value) -> Parameter {
        Parameter {
            name: name.into(),
            label: name.into(),
            about: String::new(),
            group: String::new(),
            unit: String::new(),
            kind,
            default,
        }
    }

    fn all() -> Vec<Parameter> {
        let (min, max) = (-8.0, 8.0);
        vec![
            parameter(
                "a",
                ParameterKind::Float {
                    min,
                    max,
                    step: 0.1,
                },
                Value::Float(0.5),
            ),
            parameter(
                "b",
                ParameterKind::Vec2 { min, max },
                Value::Vec2([1.0, 2.0]),
            ),
            parameter(
                "c",
                ParameterKind::Vec3 { min, max },
                Value::Vec3([3.0, 4.0, 5.0]),
            ),
            parameter(
                "d",
                ParameterKind::Int {
                    min: -3,
                    max: 9,
                    step: 1,
                },
                Value::Int(-2),
            ),
            parameter("e", ParameterKind::Bool, Value::Bool(true)),
            parameter(
                "f",
                ParameterKind::Color,
                Value::Color([0.2, 0.4, 0.6, 1.0]),
            ),
            parameter(
                "g",
                ParameterKind::Choice {
                    choices: vec!["none".into(), "slot-mask".into()],
                },
                Value::Choice(1),
            ),
            parameter("h", ParameterKind::Vec4 { min, max }, Value::Vec4([6.0; 4])),
        ]
    }

    #[test]
    fn both_languages_lay_parameters_out_where_the_bytes_are() {
        let parameters = all();
        let (offsets, size) = layout(&parameters);
        let members = |module: &naga::Module| {
            module
                .types
                .iter()
                .find_map(|(_, kind)| match &kind.inner {
                    naga::TypeInner::Struct { members, span } => Some((
                        members
                            .iter()
                            .map(|m| m.offset as usize)
                            .collect::<Vec<_>>(),
                        *span as usize,
                    )),
                    _ => None,
                })
                .unwrap()
        };
        let source = format!(
            "{}\n@group(0) @binding(0) var<uniform> p: P;",
            wgsl_struct("P", &parameters)
        );
        let wgsl = naga::front::wgsl::parse_str(&source).unwrap();
        assert_eq!(members(&wgsl), (offsets.clone(), size));
        let (fields, defines) = glsl_fields(&parameters);
        assert_eq!(defines, "#define G_NONE 0\n#define G_SLOT_MASK 1\n");
        let source = format!(
            "#version 450 core\n{defines}layout(set=0,binding=0,std140) uniform P {{\n{fields}}};\nvoid main() {{}}"
        );
        let glsl = naga::front::glsl::Frontend::default()
            .parse(
                &naga::front::glsl::Options::from(naga::ShaderStage::Fragment),
                &source,
            )
            .unwrap();
        assert_eq!(members(&glsl), (offsets.clone(), size));
        let bytes = ParameterValues::defaults(&parameters).to_bytes(&parameters);
        assert_eq!(bytes.len(), size);
        assert_eq!(bytes[offsets[3]..][..4], (-2_i32).to_ne_bytes());
        assert_eq!(bytes[offsets[7]..][..4], 6.0_f32.to_ne_bytes());
    }

    #[test]
    fn values_are_read_clamped_and_written_back() {
        for parameter in all() {
            let raw = parameter.kind.write(parameter.default);
            assert_eq!(parameter.kind.read(&raw), Ok(parameter.default), "{raw}");
            assert_eq!(
                RawValue::parse(&raw.to_string()).to_string(),
                raw.to_string()
            );
        }
        let mut values = ParameterValues::defaults(&all());
        let changes = BTreeMap::from([
            ("a".to_owned(), RawValue::Integer(99)),
            ("f".to_owned(), RawValue::Text("#fb0".into())),
            ("g".to_owned(), RawValue::Text("nope".into())),
            ("x".to_owned(), RawValue::Bool(true)),
        ]);
        let problems = values.apply(&all(), &changes);
        assert_eq!(
            problems,
            [
                "g: `nope` is not one of none, slot-mask",
                "there is no parameter `x`"
            ]
        );
        assert_eq!(values.get(0), Some(Value::Float(8.0)));
        assert_eq!(
            values.by_name(&all(), "f"),
            Some(Value::Color([1.0, 187.0 / 255.0, 0.0, 1.0]))
        );
        assert_eq!(
            all()[0].kind.write(Value::Float(0.1)),
            RawValue::Number(0.1)
        );
    }

    #[test]
    fn colours_that_are_not_ascii_are_refused() {
        assert_eq!(color("#é0"), None);
        assert_eq!(color("fff"), None);
        assert_eq!(color("#ffff"), None);
    }
}
